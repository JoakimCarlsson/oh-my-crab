//! Tests of fusion: the shipped table, staffing plans from the pool, stickiness and health, reading the planner's, judge's and critics' replies, and the patterns run end to end with scripted models.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use omc_context::{Discovered, Locations};
use omc_providers::{
    ChatModel, Effort, Message, Provider, ProviderError, REFUSAL, Reply, Request, Sink, Tokens,
    ToolCall,
};
use omc_tools::Registry;
use omc_wire::{Event, FusionLeg, SlotScope};
use tokio::sync::mpsc::UnboundedReceiver;

use super::memory::Memory;
use super::policy::{HELD_RULE, Part, Pattern, Policy, Rank, Rule, Scores, shipped};
use super::replies::{CRITIC, Critique, JUDGE, Rating, critiqued, judged, planned, rated};
use super::staff::{Bench, DEGRADED_RULE, Seat};
use super::{ACCEPTED, Level};
use crate::recommended::Tier;
use crate::settings::Mode;
use crate::shared::Shared;
use crate::slots::{self, SlotFiles};
use crate::turn::{Ended, Job, Leg, Turn};

/// A model that answers each request with the next of its scripted replies, or `done` once they run out, and keeps the system prompt and the last message of the reader's of every request. A reply of [`REFUSE`] declines to answer, and one starting with [`BASH`] calls the `bash` tool with the rest as its command.
struct Script {
    /// The replies still to give.
    replies: Mutex<VecDeque<String>>,
    /// What each request carried: its system prompt and the reader's last message.
    seen: Mutex<Vec<(String, String)>>,
}

impl Script {
    /// A model giving `replies` in order.
    fn new(replies: &[&str]) -> Arc<Self> {
        Arc::new(Self {
            replies: Mutex::new(replies.iter().map(|reply| (*reply).to_owned()).collect()),
            seen: Mutex::new(Vec::new()),
        })
    }

    /// The reader's last message of each request it was sent.
    fn prompts(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|(_, prompt)| prompt.clone())
            .collect()
    }

    /// How many requests it was sent.
    fn asked(&self) -> usize {
        self.seen.lock().unwrap().len()
    }

    /// The system prompt of each request it was sent.
    fn systems(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .map(|(system, _)| system.clone())
            .collect()
    }
}

#[async_trait]
impl ChatModel for Script {
    /// Keeps what `request` carried and gives the next reply: a refusal for [`REFUSE`], a `bash` call for a reply starting with [`BASH`], else the reply's text.
    async fn complete(
        &self,
        request: Request<'_>,
        _: &mut dyn Sink,
    ) -> Result<Reply, ProviderError> {
        let prompt = request
            .messages
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::User(text) => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_default();
        self.seen
            .lock()
            .unwrap()
            .push((request.system.to_owned(), prompt));
        let text = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| "done".to_owned());
        if text == REFUSE {
            return Err(ProviderError::Stream(REFUSAL.to_owned()));
        }
        if let Some(command) = text.strip_prefix(BASH) {
            return Ok(Reply {
                tool_calls: vec![ToolCall {
                    id: format!("call-{}", self.asked()),
                    name: "bash".to_owned(),
                    arguments: serde_json::json!({ "command": command }),
                }],
                ..Reply::default()
            });
        }
        Ok(Reply {
            text,
            ..Reply::default()
        })
    }
}

/// The scripted reply that declines to answer, as a provider does when it refuses a request.
const REFUSE: &str = "!refuse";

/// What starts a scripted reply that runs the rest as a `bash` command.
const BASH: &str = "!bash ";

/// The scripted models of one test: the conversation's own `m`, the cheap `cheap`, the reviewer `judge` and the planner `fast`.
struct Models {
    /// The conversation's own model.
    root: Arc<Script>,
    /// The `routine` slot's model.
    cheap: Arc<Script>,
    /// The `review` slot's model.
    judge: Arc<Script>,
    /// The `fast` slot's model, which plans.
    fast: Arc<Script>,
}

/// A conversation open on Claude's model `m` at fusion `level`, its slots kept in a scratch folder `name` setting `routine` to `cheap`, `review` to `judge` and `fast` to `fast`, each id answered by the matching model of `models`; with the turn to run in it and the events it sends.
fn conversation(
    name: &str,
    level: Level,
    models: &Models,
) -> (Turn, Arc<Shared>, UnboundedReceiver<Event>) {
    reviewed_by(name, level, models, "judge")
}

/// A conversation as [`conversation`] opens it, with the `review` slot set to `review`, such as `openai/judge` to have another provider serve the reviewer, which the model `judge` of `models` answers.
fn reviewed_by(
    name: &str,
    level: Level,
    models: &Models,
    review: &str,
) -> (Turn, Arc<Shared>, UnboundedReceiver<Event>) {
    opened(
        name,
        level,
        "m",
        &[
            (slots::ROUTINE, "cheap"),
            (slots::REVIEW, review),
            (slots::FAST, "fast"),
        ],
        &[
            ("m", &models.root),
            ("cheap", &models.cheap),
            ("judge", &models.judge),
            ("fast", &models.fast),
        ],
    )
}

/// The table the conversations of these tests plan with, kept apart from the shipped one so that tuning the shipped table does not change what the tests of the patterns run: it cascades code-heavy work and critiques hard reasoning at high.
const TEST_POLICY: &str = include_str!("tests_policy.json");

/// [`TEST_POLICY`], parsed.
fn fixture() -> Policy {
    Policy::parse(TEST_POLICY).unwrap()
}

/// A conversation open on Claude's model `root` at fusion `level`, planning with [`TEST_POLICY`] as its project's policy file, its slots kept in a scratch folder `name` with each slot of `pins` set to its model in the user's file, and each id of `given` answered by its scripted model; with the turn to run in it and the events it sends.
fn opened(
    name: &str,
    level: Level,
    root: &str,
    pins: &[(&str, &str)],
    given: &[(&str, &Arc<Script>)],
) -> (Turn, Arc<Shared>, UnboundedReceiver<Event>) {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../build/tests/omc-session/fusion")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (out, events) = tokio::sync::mpsc::unbounded_channel();
    let shared = Shared::new(out);
    shared.open(
        Provider::Claude,
        given.iter().map(|(id, _)| (*id).to_owned()).collect(),
        root.into(),
        Mode::Yolo,
    );
    shared.set_fusion(level);
    std::fs::create_dir_all(dir.join(".oh-my-crab")).unwrap();
    std::fs::write(dir.join(".oh-my-crab/fusion-policy.json"), TEST_POLICY).unwrap();
    assert!(
        shared
            .fusion_memory
            .load_policy(None, Some(&dir))
            .is_empty()
    );
    let files = SlotFiles {
        user: Some(dir.join("slots.json")),
        project: None,
    };
    for (slot, model) in pins {
        files
            .set_slot(
                SlotScope::User,
                slot,
                None,
                Some((*model).to_owned()),
                Vec::new(),
            )
            .unwrap();
    }
    shared.set_slot_files(files);
    shared.named_models.lock().unwrap().extend(
        given
            .iter()
            .map(|(id, model)| ((*id).to_owned(), (*model).clone() as Arc<dyn ChatModel>)),
    );
    let turn = Turn {
        provider: Provider::Claude,
        model: root.into(),
        base: Arc::new(Registry::builtin(&dir).unwrap()),
        denied: Arc::new(Vec::new()),
        discovered: Arc::new(Discovered::default()),
        disabled: Arc::new(Vec::new()),
        locations: Arc::new(Locations {
            directory: dir.clone(),
            root: None,
            home: None,
            claude: None,
            codex: None,
            crab: None,
            project: true,
        }),
        shared: shared.clone(),
        history: Vec::new(),
        scribe: None,
        isolation: None,
        hooks: None,
        leg: Leg::default(),
    };
    (turn, shared, events)
}

/// The last `Fusion` event among `events`; nothing when none was sent.
fn last_event(events: &mut UnboundedReceiver<Event>) -> Option<Event> {
    let mut last = None;
    while let Ok(event) = events.try_recv() {
        if matches!(event, Event::Fusion { .. }) {
            last = Some(event);
        }
    }
    last
}

/// The legs of the last `Fusion` event among `events`, with its pattern; nothing when none was sent.
fn last_fusion(events: &mut UnboundedReceiver<Event>) -> Option<(String, Vec<FusionLeg>)> {
    match last_event(events)? {
        Event::Fusion { pattern, legs, .. } => Some((pattern, legs)),
        _ => None,
    }
}

/// Each leg of `legs` as its role, model and state.
fn states(legs: &[FusionLeg]) -> Vec<(&str, &str, &str)> {
    legs.iter()
        .map(|leg| (leg.role.as_str(), leg.model.as_str(), leg.state.as_str()))
        .collect()
}

/// The text of the last reply in `history`.
fn last_reply(history: &[Message]) -> String {
    history
        .iter()
        .rev()
        .find_map(|message| match message {
            Message::Assistant(reply) => Some(reply.text.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

/// A planner reply rating code generation high and the rest low.
const CODE_HEAVY: &str = "Sure:\n```json\n{\"reasoning\": 2, \"code_generation\": 5, \"debugging\": 1, \"tool_use\": 3}\n```";

/// A planner reply rating reasoning high.
const HARD_THINKING: &str =
    "{\"reasoning\":5,\"code_generation\":2,\"debugging\":2,\"tool_use\":2}";

/// A minimal valid table in which `standard` is the standard level's rules, written as JSON.
fn table_with_standard(standard: &str) -> String {
    format!(
        r#"{{"version":1,"standard":{standard},"high":[{{"id":"h","pattern":"single","drafter":{{"tier":"root"}}}}],"max":[{{"id":"x","pattern":"single","drafter":{{"tier":"root"}}}}]}}"#
    )
}

/// The shipped table parses and passes its checks, a small valid table parses, and a table breaking each check is refused: a wrong version, a level without rules or without a default rule last, a cascade without a repairer, too many critics for the level, a bound that is no score, an unknown need, tier or role, a standard rule that is not single, an effort that is no effort, a rule without an id, and two rules sharing an id.
#[test]
fn policies_are_validated() {
    shipped().unwrap();
    let single = r#"{"id":"s","pattern":"single","drafter":{"tier":"small","effort":"low"}}"#;
    Policy::parse(&table_with_standard(&format!("[{single}]"))).unwrap();
    let broken = [
        table_with_standard(&format!("[{single}]")).replace("\"version\":1", "\"version\":2"),
        table_with_standard("[]"),
        table_with_standard(
            r#"[{"id":"s","at_least":{"reasoning":3},"pattern":"single","drafter":{"tier":"root"}}]"#,
        ),
        table_with_standard(
            r#"[{"id":"c","pattern":"cascade","drafter":{"tier":"mid"},"judge":{"tier":"frontier"}}]"#,
        ),
        table_with_standard(
            r#"[{"id":"c","pattern":"critique","drafter":{"tier":"root"},"critics":[{"tier":"mid"}]}]"#,
        ),
        table_with_standard(&format!(
            r#"[{{"id":"b","at_least":{{"reasoning":9}},"pattern":"single","drafter":{{"tier":"root"}}}},{single}]"#
        )),
        table_with_standard(&format!(
            r#"[{{"id":"b","at_least":{{"speed":3}},"pattern":"single","drafter":{{"tier":"root"}}}},{single}]"#
        )),
        table_with_standard(r#"[{"id":"s","pattern":"single","drafter":{"tier":"huge"}}]"#),
        table_with_standard(
            r#"[{"id":"s","pattern":"single","drafter":{"tier":"root"},"oracle":{"tier":"root"}}]"#,
        ),
        table_with_standard(r#"[{"id":"s","pattern":"single","drafter":{"tier":"root","effort":"hard"}}]"#),
        table_with_standard(r#"[{"id":" ","pattern":"single","drafter":{"tier":"root"}}]"#),
        table_with_standard(r#"[{"id":"h","pattern":"single","drafter":{"tier":"root"}}]"#),
        r#"{"version":1,"standard":[{"id":"s","pattern":"single","drafter":{"tier":"root"}}],"high":[{"id":"h","pattern":"single","drafter":{"tier":"root"}}],"max":[{"id":"x","pattern":"critique","drafter":{"tier":"root"},"critics":[{"tier":"mid"},{"tier":"mid"},{"tier":"mid"},{"tier":"mid"}]}]}"#.to_owned(),
        r#"{"version":1,"standard":[{"id":"s","pattern":"single","drafter":{"tier":"root"}}],"high":[{"id":"h","pattern":"critique","drafter":{"tier":"root"},"critics":[{"tier":"mid"},{"tier":"mid"},{"tier":"mid"}]}],"max":[{"id":"x","pattern":"single","drafter":{"tier":"root"}}]}"#.to_owned(),
    ];
    for text in &broken {
        assert!(Policy::parse(text).is_err(), "accepted: {text}");
    }
}

/// Every score at the standard level plans exactly one model, of the tier the scores call for.
#[test]
fn standard_always_plans_one_model() {
    let policy = shipped().unwrap();
    let range = 1..=5;
    for reasoning in range.clone() {
        for code_generation in range.clone() {
            for debugging in range.clone() {
                for tool_use in range.clone() {
                    let scores = Scores {
                        reasoning,
                        code_generation,
                        debugging,
                        tool_use,
                    };
                    let rule = policy.choose(Level::Standard, &scores).unwrap();
                    assert_eq!(rule.pattern, Pattern::Single, "{scores:?}");
                    assert!(rule.id.starts_with("standard."), "{}", rule.id);
                }
            }
        }
    }
    let tier = |reasoning, code_generation| {
        let scores = Scores {
            reasoning,
            code_generation,
            debugging: 1,
            tool_use: 1,
        };
        let rule = policy.choose(Level::Standard, &scores).unwrap();
        (rule.id.clone(), rule.drafter.tier)
    };
    assert_eq!(tier(1, 1), ("standard.trivial".to_owned(), Rank::Small));
    assert_eq!(tier(3, 3), ("standard.default".to_owned(), Rank::Mid));
    assert_eq!(
        tier(5, 2),
        ("standard.hard-reasoning".to_owned(), Rank::Root)
    );
}

/// The shipped table has the conversation's model draft at high and at max whatever the scores, critiqued by one critic at high and by two at max, and plans nothing for off.
#[test]
fn the_shipped_policy_plans_sensibly() {
    let policy = shipped().unwrap();
    let scores = |reasoning, code_generation, debugging, tool_use| Scores {
        reasoning,
        code_generation,
        debugging,
        tool_use,
    };
    for rated in [scores(1, 1, 1, 1), scores(2, 5, 1, 3), scores(5, 2, 5, 5)] {
        let high = policy.choose(Level::High, &rated).unwrap();
        assert_eq!(high.id, "high.default");
        assert_eq!(
            (high.pattern, high.drafter.tier, high.critics.len()),
            (Pattern::Critique, Rank::Root, 1)
        );
        assert_eq!(high.critics[0].effort(), Some(Effort::High));
        let max = policy.choose(Level::Max, &rated).unwrap();
        assert_eq!(max.id, "max.default");
        assert_eq!(
            (max.pattern, max.drafter.tier, max.critics.len()),
            (Pattern::Critique, Rank::Root, 2)
        );
        assert!(policy.choose(Level::Off, &rated).is_none());
    }
}

/// A seat for the model `id` of `provider` made by `family`, of `tier` and `cost`, named as the conversation's provider names it when it is Copilot.
fn seat(provider: Provider, id: &str, family: &str, tier: Tier, cost: u32) -> Seat {
    Seat {
        provider,
        id: id.to_owned(),
        name: id.to_owned(),
        family: family.to_owned(),
        tier,
        cost,
        effort: None,
    }
}

/// A bench of a Copilot conversation on Claude Opus, with a pool mixing Anthropic and OpenAI models of every tier, nothing pinned and every model healthy.
fn mixed_bench() -> Bench {
    let copilot = |id: &str, family: &str, tier: Tier, cost: u32| {
        seat(Provider::Copilot, id, family, tier, cost)
    };
    Bench {
        root: copilot("claude-opus-5.5", "anthropic", Tier::Frontier, 5),
        pool: vec![
            copilot("claude-haiku-5.5", "anthropic", Tier::Small, 1),
            copilot("gpt-6-luna", "openai", Tier::Small, 1),
            copilot("claude-sonnet-5.5", "anthropic", Tier::Mid, 3),
            copilot("gpt-6.1-terra", "openai", Tier::Mid, 3),
            copilot("claude-opus-5.5", "anthropic", Tier::Frontier, 5),
            copilot("gpt-6.1-sol", "openai", Tier::Frontier, 6),
        ],
        routine: None,
        review: None,
        sick: HashSet::new(),
        errors: HashMap::new(),
    }
}

/// The names of the critics `bench` staffs for the max rule of [`TEST_POLICY`] for hard reasoning, which asks for three.
fn max_critics(bench: &Bench) -> Vec<String> {
    let policy = fixture();
    let thinking = Scores {
        reasoning: 5,
        code_generation: 2,
        debugging: 2,
        tool_use: 2,
    };
    let rule = policy.choose(Level::Max, &thinking).unwrap();
    bench
        .staff(rule)
        .critics
        .iter()
        .map(|critic| critic.name.clone())
        .collect()
}

/// At max on a pool mixing families, the conversation's model drafts and three distinct critics of the other family review it, the frontier one first; on a pool of one family, the critics are the provider's other models, never the drafter.
#[test]
fn max_staffs_three_critics_of_another_family() {
    let bench = mixed_bench();
    assert_eq!(
        max_critics(&bench),
        ["gpt-6.1-sol", "gpt-6.1-terra", "gpt-6-luna"]
    );
    let claude =
        |id: &str, tier: Tier, cost: u32| seat(Provider::Claude, id, "anthropic", tier, cost);
    let single_family = Bench {
        root: claude("claude-opus-5-5", Tier::Frontier, 5),
        pool: vec![
            claude("claude-haiku-5-5", Tier::Small, 1),
            claude("claude-sonnet-5-5", Tier::Mid, 3),
            claude("claude-opus-5-5", Tier::Frontier, 5),
        ],
        ..mixed_bench()
    };
    assert_eq!(
        max_critics(&single_family),
        ["claude-sonnet-5-5", "claude-haiku-5-5"]
    );
    let alone = Bench {
        pool: Vec::new(),
        ..single_family
    };
    assert_eq!(max_critics(&alone), ["claude-opus-5-5"]);
}

/// A rule asking for the mid tier at medium effort as drafter and a frontier judge.
fn cascade_rule() -> Rule {
    Rule {
        pattern: Pattern::Cascade,
        drafter: Part::new(Rank::Mid, Some(Effort::Medium)),
        judge: Some(Part::new(Rank::Frontier, Some(Effort::High))),
        repairer: Some(Part::new(Rank::Root, Some(Effort::High))),
        ..Rule::single_root("test.cascade")
    }
}

/// A sick model is replaced by the next healthy one of its tier; when no model of a tier the plan needs is healthy, the plan falls back to one model, the conversation's own when it is healthy, else the healthy one of the highest tier with the lowest error rate.
#[test]
fn health_replaces_and_degrades() {
    let mut bench = mixed_bench();
    let crew = bench.staff(&cascade_rule());
    assert_eq!(crew.drafter.name, "claude-sonnet-5.5");
    bench.sick.insert("claude-sonnet-5.5".to_owned());
    let crew = bench.staff(&cascade_rule());
    assert_eq!(
        (crew.rule.as_str(), crew.drafter.name.as_str()),
        ("test.cascade", "gpt-6.1-terra")
    );
    bench.sick.insert("gpt-6.1-terra".to_owned());
    let crew = bench.staff(&cascade_rule());
    assert_eq!(crew.rule, DEGRADED_RULE);
    assert_eq!(crew.pattern, Pattern::Single);
    assert_eq!(crew.drafter.name, "claude-opus-5.5");
    bench.sick.insert("claude-opus-5.5".to_owned());
    bench.errors.insert("gpt-6.1-sol".to_owned(), 0.4);
    bench.errors.insert("claude-haiku-5.5".to_owned(), 0.0);
    assert_eq!(bench.ranked().name, "gpt-6.1-sol");
    bench.sick.insert("gpt-6.1-sol".to_owned());
    assert_eq!(bench.ranked().name, "claude-haiku-5.5");
}

/// A model the reader set for the `routine` slot drafts in place of the pool's, and one set for `review` judges and is the first critic.
#[test]
fn user_slots_pin_roles() {
    let pinned = seat(Provider::Copilot, "my-drafter", "acme", Tier::Small, 1);
    let reviewer = seat(Provider::Copilot, "my-reviewer", "acme", Tier::Small, 1);
    let bench = Bench {
        routine: Some(pinned),
        review: Some(reviewer),
        ..mixed_bench()
    };
    let crew = bench.staff(&cascade_rule());
    assert_eq!(crew.drafter.name, "my-drafter");
    assert_eq!(
        crew.judge.map(|judge| judge.name).as_deref(),
        Some("my-reviewer")
    );
    assert_eq!(max_critics(&bench)[0], "my-reviewer");
}

/// The last plan is kept when the task did not shift and no rating rose by two, however far the ratings fell, and replaced when the task shifts, a rating rises by two, or the level changes.
#[test]
fn plans_stick_until_the_task_changes() {
    let policy = fixture();
    let memory = Memory::default();
    let rating = |reasoning, shift| Rating {
        scores: Scores {
            reasoning,
            code_generation: 3,
            debugging: 2,
            tool_use: 2,
        },
        shift,
    };
    let settle = |rating: Rating, level: Level| {
        let chosen = policy.choose(level, &rating.scores).unwrap();
        let (rule, sticky) = memory.settle(chosen, &rating, level, "m", false);
        (rule.id, sticky)
    };
    assert_eq!(
        settle(rating(4, false), Level::High),
        ("high.reasoning-critique".to_owned(), false)
    );
    assert_eq!(
        settle(rating(3, false), Level::High),
        ("high.reasoning-critique".to_owned(), true)
    );
    assert_eq!(
        settle(rating(3, true), Level::High),
        ("high.default".to_owned(), false)
    );
    assert_eq!(
        settle(rating(5, false), Level::High),
        ("high.reasoning-critique".to_owned(), false)
    );
    assert_eq!(
        settle(rating(1, false), Level::High),
        ("high.reasoning-critique".to_owned(), true)
    );
    assert_eq!(
        settle(rating(5, false), Level::Max),
        ("max.reasoning-critique3".to_owned(), false)
    );
}

/// A user's policy file replaces the shipped table when it is valid and the project's wins over it; one that is not valid is ignored with a warning.
#[test]
fn policy_files_override_the_shipped_table() {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../build/tests/omc-session/fusion/policy-files");
    let _ = std::fs::remove_dir_all(&dir);
    let config = dir.join("config");
    let project = dir.join("project");
    std::fs::create_dir_all(config.join("oh-my-crab")).unwrap();
    std::fs::create_dir_all(project.join(".oh-my-crab")).unwrap();
    let user = table_with_standard(
        r#"[{"id":"user.only","pattern":"single","drafter":{"tier":"small"}}]"#,
    );
    std::fs::write(config.join("oh-my-crab/fusion-policy.json"), &user).unwrap();
    let memory = Memory::default();
    assert!(memory.load_policy(Some(&config), None).is_empty());
    let scores = Scores {
        reasoning: 5,
        code_generation: 5,
        debugging: 5,
        tool_use: 5,
    };
    let chosen = |memory: &Memory| {
        memory
            .policy()
            .unwrap()
            .choose(Level::Standard, &scores)
            .unwrap()
            .id
            .clone()
    };
    assert_eq!(chosen(&memory), "user.only");
    let own = table_with_standard(
        r#"[{"id":"project.only","pattern":"single","drafter":{"tier":"mid"}}]"#,
    );
    std::fs::write(project.join(".oh-my-crab/fusion-policy.json"), &own).unwrap();
    assert!(memory.load_policy(Some(&config), Some(&project)).is_empty());
    assert_eq!(chosen(&memory), "project.only");
    std::fs::write(
        project.join(".oh-my-crab/fusion-policy.json"),
        "{\"version\":1}",
    )
    .unwrap();
    std::fs::write(config.join("oh-my-crab/fusion-policy.json"), "not json").unwrap();
    let warnings = memory.load_policy(Some(&config), Some(&project));
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(warnings[0].contains("is not valid"), "{warnings:?}");
    assert_eq!(chosen(&memory), "standard.hard-reasoning");
}

/// The planner's reply is read with the shift flag, which defaults to no shift.
#[test]
fn planner_replies_carry_the_shift() {
    let reply = r#"{"reasoning":1,"code_generation":2,"debugging":3,"tool_use":4,"shift":"yes"}"#;
    assert!(rated(reply).unwrap().shift);
    assert!(!rated(HARD_THINKING).unwrap().shift);
}

/// The planner's reply is read from bare JSON, fenced JSON in prose, strings and fractions held to the score range; a reply missing a need or holding no object reads as nothing.
#[test]
fn planner_replies_are_read_leniently() {
    let bare = planned(r#"{"reasoning":1,"code_generation":2,"debugging":3,"tool_use":4}"#);
    assert_eq!(
        bare,
        Some(Scores {
            reasoning: 1,
            code_generation: 2,
            debugging: 3,
            tool_use: 4
        })
    );
    assert_eq!(
        planned(CODE_HEAVY).map(|scores| scores.code_generation),
        Some(5)
    );
    let loose = planned(
        r#"I think {"reasoning":"4","code_generation":9,"debugging":0.4,"tool_use":2.6} fits."#,
    );
    assert_eq!(
        loose,
        Some(Scores {
            reasoning: 4,
            code_generation: 5,
            debugging: 1,
            tool_use: 3
        })
    );
    assert_eq!(planned(r#"{"reasoning":3,"code_generation":3}"#), None);
    assert_eq!(planned("routine"), None);
    assert_eq!(planned("{not json} {\"x\": }"), None);
    assert_eq!(planned(""), None);
}

/// The judge's score and the critics' findings are read the same way, and garbage reads as nothing.
#[test]
fn review_replies_are_read() {
    let verdict = judged("```json\n{\"score\": \"2/5\", \"reasons\": [\"no test\"]}\n```").unwrap();
    assert_eq!(
        (verdict.score, verdict.reasons),
        (2, vec!["no test".to_owned()])
    );
    assert_eq!(judged("looks fine"), None);
    assert_eq!(
        critiqued(r#"{"blocking":["off by one"],"non_blocking":[]}"#),
        Some(Critique {
            blocking: vec!["off by one".to_owned()],
            non_blocking: Vec::new()
        })
    );
    assert_eq!(critiqued(r#"{"verdict":"ok"}"#), None);
}

/// With fusion off nothing is planned: the planner is never asked, no `Fusion` event is sent, and the conversation's model answers.
#[tokio::test]
async fn fusion_off_asks_no_planner() {
    let models = Models {
        root: Script::new(&["answered"]),
        cheap: Script::new(&[]),
        judge: Script::new(&[]),
        fast: Script::new(&[CODE_HEAVY]),
    };
    let (turn, _shared, mut events) = conversation("off", Level::Off, &models);
    let Ended::Done(history) = turn
        .run(Job::Prompt("add a flag".into(), Default::default()))
        .await
    else {
        panic!("the turn failed");
    };
    assert_eq!(last_reply(&history), "answered");
    assert_eq!(models.fast.asked(), 0);
    assert_eq!(models.cheap.asked(), 0);
    assert!(last_fusion(&mut events).is_none());
}

/// A cascade whose judge scores the cheap draft at least [`ACCEPTED`] keeps it: the conversation's model is never asked and the repairer is skipped.
#[tokio::test]
async fn a_cascade_accepts_a_good_score() {
    let models = Models {
        root: Script::new(&[]),
        cheap: Script::new(&["added the flag"]),
        judge: Script::new(&[&format!("{{\"score\":{ACCEPTED},\"reasons\":[\"fine\"]}}")]),
        fast: Script::new(&[CODE_HEAVY]),
    };
    let (turn, _shared, mut events) = conversation("cascade-accept", Level::High, &models);
    let Ended::Done(history) = turn
        .run(Job::Prompt("add a flag".into(), Default::default()))
        .await
    else {
        panic!("the turn failed");
    };
    assert_eq!(last_reply(&history), "added the flag");
    assert_eq!(models.root.asked(), 0);
    assert!(models.judge.prompts()[0].contains("add a flag"));
    assert!(models.judge.prompts()[0].contains("added the flag"));
    let (pattern, legs) = last_fusion(&mut events).unwrap();
    assert_eq!(pattern, "cascade");
    assert_eq!(
        states(&legs),
        [
            ("drafter", "cheap", "done"),
            ("judge", "judge", "done"),
            ("repairer", "m", "skipped")
        ]
    );
    assert_eq!(legs[1].note.as_deref(), Some("score 3/5"));
}

/// A cascade whose judge scores the draft below [`ACCEPTED`] has the conversation's model go on in the same turn, told the judge's findings, and its reply ends the turn.
#[tokio::test]
async fn a_cascade_escalates_a_poor_score() {
    let models = Models {
        root: Script::new(&["repaired"]),
        cheap: Script::new(&["half done"]),
        judge: Script::new(&["{\"score\":2,\"reasons\":[\"the flag is never read\"]}"]),
        fast: Script::new(&[CODE_HEAVY]),
    };
    let (turn, _shared, mut events) = conversation("cascade-escalate", Level::High, &models);
    let Ended::Done(history) = turn
        .run(Job::Prompt("add a flag".into(), Default::default()))
        .await
    else {
        panic!("the turn failed");
    };
    assert_eq!(last_reply(&history), "repaired");
    let asked = models.root.prompts();
    assert_eq!(asked.len(), 1);
    assert!(asked[0].contains("the flag is never read"));
    assert!(
        history.iter().any(
            |message| matches!(message, Message::Assistant(reply) if reply.text == "half done")
        )
    );
    let (_, legs) = last_fusion(&mut events).unwrap();
    assert_eq!(
        states(&legs),
        [
            ("drafter", "cheap", "done"),
            ("judge", "judge", "done"),
            ("repairer", "m", "done")
        ]
    );
}

/// A critique whose critic reports only non-blocking issues keeps the draft; one reporting a blocking issue has the drafter revise once, told the issue.
#[tokio::test]
async fn a_critique_revises_only_on_blocking_issues() {
    let models = Models {
        root: Script::new(&["drafted"]),
        cheap: Script::new(&[]),
        judge: Script::new(&["{\"blocking\":[],\"non_blocking\":[\"could log more\"]}"]),
        fast: Script::new(&[HARD_THINKING]),
    };
    let (turn, _shared, mut events) = conversation("critique-keep", Level::High, &models);
    let Ended::Done(history) = turn
        .run(Job::Prompt("design it".into(), Default::default()))
        .await
    else {
        panic!("the turn failed");
    };
    assert_eq!(last_reply(&history), "drafted");
    assert_eq!(models.root.asked(), 1);
    let (pattern, legs) = last_fusion(&mut events).unwrap();
    assert_eq!(pattern, "critique");
    assert_eq!(
        states(&legs),
        [
            ("drafter", "m", "done"),
            ("critic", "judge", "done"),
            ("repairer", "m", "skipped")
        ]
    );
    let models = Models {
        root: Script::new(&["drafted", "revised"]),
        cheap: Script::new(&[]),
        judge: Script::new(&[
            "{\"blocking\":[\"the lock is never released\"],\"non_blocking\":[]}",
        ]),
        fast: Script::new(&[HARD_THINKING]),
    };
    let (turn, _shared, mut events) = conversation("critique-revise", Level::High, &models);
    let Ended::Done(history) = turn
        .run(Job::Prompt("design it".into(), Default::default()))
        .await
    else {
        panic!("the turn failed");
    };
    assert_eq!(last_reply(&history), "revised");
    let asked = models.root.prompts();
    assert_eq!(asked.len(), 2);
    assert!(asked[1].contains("the lock is never released"));
    let (_, legs) = last_fusion(&mut events).unwrap();
    assert_eq!(legs[2].state, "done");
    assert_eq!(legs[1].note.as_deref(), Some("1 blocking, 0 non-blocking"));
}

/// A planner reply that cannot be read plans the conversation's model alone.
#[tokio::test]
async fn an_unreadable_plan_answers_with_the_root_model() {
    let models = Models {
        root: Script::new(&["answered"]),
        cheap: Script::new(&[]),
        judge: Script::new(&[]),
        fast: Script::new(&["no idea"]),
    };
    let (turn, _shared, mut events) = conversation("garbage", Level::Max, &models);
    let Ended::Done(history) = turn.run(Job::Prompt("hi".into(), Default::default())).await else {
        panic!("the turn failed");
    };
    assert_eq!(last_reply(&history), "answered");
    assert_eq!(models.fast.asked(), 1);
    let (pattern, legs) = last_fusion(&mut events).unwrap();
    assert_eq!(pattern, "single");
    assert_eq!(states(&legs), [("solver", "m", "done")]);
}

/// Each leg of `legs` as its role, model, state and note.
fn noted(legs: &[FusionLeg]) -> Vec<(&str, &str, &str, Option<&str>)> {
    legs.iter()
        .map(|leg| {
            (
                leg.role.as_str(),
                leg.model.as_str(),
                leg.state.as_str(),
                leg.note.as_deref(),
            )
        })
        .collect()
}

/// A solver whose model declines to answer is played again by the `review` slot's model of another provider, which goes on with the same turn, prompt included, and whose answer ends it; the client is told both legs.
#[tokio::test]
async fn a_refused_solver_falls_back_to_another_provider() {
    let models = Models {
        root: Script::new(&[REFUSE]),
        cheap: Script::new(&[]),
        judge: Script::new(&["rescued"]),
        fast: Script::new(&["no idea"]),
    };
    let (turn, _shared, mut events) =
        reviewed_by("refused-solver", Level::Max, &models, "openai/judge");
    let Ended::Done(history) = turn
        .run(Job::Prompt("fix the parser".into(), Default::default()))
        .await
    else {
        panic!("the turn failed");
    };
    assert_eq!(last_reply(&history), "rescued");
    assert_eq!(models.root.asked(), 1);
    assert!(models.judge.prompts()[0].contains("fix the parser"));
    let (pattern, legs) = last_fusion(&mut events).unwrap();
    assert_eq!(pattern, "single");
    assert_eq!(
        noted(&legs),
        [
            ("solver", "m", "failed", None),
            (
                "solver",
                "openai/judge",
                "done",
                Some("fallback after refusal")
            )
        ]
    );
}

/// A cascade whose repairer declines to answer is repaired by the `review` slot's model of another provider, which goes on after the judge's findings; the fallback leg follows the repairer's.
#[tokio::test]
async fn a_refused_repairer_falls_back_to_another_provider() {
    let models = Models {
        root: Script::new(&[REFUSE]),
        cheap: Script::new(&["half done"]),
        judge: Script::new(&[
            "{\"score\":1,\"reasons\":[\"nothing was tested\"]}",
            "repaired elsewhere",
        ]),
        fast: Script::new(&[CODE_HEAVY]),
    };
    let (turn, _shared, mut events) =
        reviewed_by("refused-repairer", Level::High, &models, "openai/judge");
    let Ended::Done(history) = turn
        .run(Job::Prompt("add a flag".into(), Default::default()))
        .await
    else {
        panic!("the turn failed");
    };
    assert_eq!(last_reply(&history), "repaired elsewhere");
    assert!(models.judge.prompts()[1].contains("nothing was tested"));
    let (_, legs) = last_fusion(&mut events).unwrap();
    assert_eq!(
        noted(&legs),
        [
            ("drafter", "cheap", "done", None),
            ("judge", "openai/judge", "done", Some("score 1/5")),
            ("repairer", "m", "failed", None),
            (
                "repairer",
                "openai/judge",
                "done",
                Some("fallback after refusal")
            )
        ]
    );
}

/// Without a `review` model of another provider a refusal ends the turn as it would without fusion, keeping its prompt, and no fallback leg is told.
#[tokio::test]
async fn a_refusal_without_another_provider_ends_the_turn() {
    let models = Models {
        root: Script::new(&[REFUSE]),
        cheap: Script::new(&[]),
        judge: Script::new(&[]),
        fast: Script::new(&["no idea"]),
    };
    let (turn, _shared, mut events) = conversation("refused-alone", Level::Max, &models);
    let Ended::Unanswered(reason, history) = turn
        .run(Job::Prompt("fix it".into(), Default::default()))
        .await
    else {
        panic!("the refusal did not end the turn unanswered");
    };
    assert!(reason.contains(REFUSAL), "{reason}");
    assert!(matches!(history.last(), Some(Message::User(text)) if text.ends_with("fix it")));
    assert_eq!(models.judge.asked(), 0);
    let (_, legs) = last_fusion(&mut events).unwrap();
    assert_eq!(states(&legs), [("solver", "m", "failed")]);
}

/// A refusal by the conversation's model is played again by the other models of the provider's pool, the most capable first, until one answers: here the mid model declines too and the small one answers.
#[tokio::test]
async fn a_refusal_falls_back_through_the_pool() {
    let opus = Script::new(&[REFUSE]);
    let sonnet = Script::new(&[REFUSE]);
    let haiku = Script::new(&["answered"]);
    let fast = Script::new(&[HARD_THINKING]);
    let (turn, _shared, mut events) = opened(
        "refused-pool",
        Level::Standard,
        "claude-opus-5-5",
        &[(slots::FAST, "fast")],
        &[
            ("claude-opus-5-5", &opus),
            ("claude-sonnet-5-5", &sonnet),
            ("claude-haiku-5-5", &haiku),
            ("fast", &fast),
        ],
    );
    let Ended::Done(history) = turn
        .run(Job::Prompt("find it".into(), Default::default()))
        .await
    else {
        panic!("the turn failed");
    };
    assert_eq!(last_reply(&history), "answered");
    let (_, legs) = last_fusion(&mut events).unwrap();
    assert_eq!(
        states(&legs),
        [
            ("solver", "claude-opus-5-5", "failed"),
            ("solver", "claude-sonnet-5-5", "failed"),
            ("solver", "claude-haiku-5-5", "done")
        ]
    );
}

/// With fusion off a refusal by the conversation's model is still played again by another model of the pool: the client is told the change of model as a fallback of the `main` slot, and no `Fusion` event is sent.
#[tokio::test]
async fn a_refusal_is_rescued_with_fusion_off() {
    let opus = Script::new(&[REFUSE]);
    let sonnet = Script::new(&["answered"]);
    let (turn, _shared, mut events) = opened(
        "off-refused",
        Level::Off,
        "claude-opus-5-5",
        &[],
        &[("claude-opus-5-5", &opus), ("claude-sonnet-5-5", &sonnet)],
    );
    let Ended::Done(history) = turn
        .run(Job::Prompt("find it".into(), Default::default()))
        .await
    else {
        panic!("the turn failed");
    };
    assert_eq!(last_reply(&history), "answered");
    let mut changes = Vec::new();
    while let Ok(event) = events.try_recv() {
        match event {
            Event::ModelFallback { slot, from, to, .. } => changes.push((slot, from, to)),
            Event::Fusion { .. } => panic!("a Fusion event was sent with fusion off"),
            _ => {}
        }
    }
    assert_eq!(
        changes,
        [(
            "main".to_owned(),
            "claude-opus-5-5".to_owned(),
            "claude-sonnet-5-5".to_owned()
        )]
    );
}

/// A leg of a model weaker than the conversation's that runs past its time stops at its next step, and the conversation's model goes on with the turn: the client is told both legs, noted as handed over, and the weaker model is asked nothing after its time.
#[tokio::test]
async fn a_long_leg_is_handed_to_the_conversations_model() {
    let opus = Script::new(&["finished"]);
    let sonnet = Script::new(&["never asked"]);
    let fast = Script::new(&[JITTER]);
    let (turn, shared, mut events) = opened(
        "handover",
        Level::Standard,
        "claude-opus-5-5",
        &[(slots::FAST, "fast")],
        &[
            ("claude-opus-5-5", &opus),
            ("claude-sonnet-5-5", &sonnet),
            ("fast", &fast),
        ],
    );
    shared.fusion_memory.set_handover(std::time::Duration::ZERO);
    let Ended::Done(history) = turn
        .run(Job::Prompt("build it".into(), Default::default()))
        .await
    else {
        panic!("the turn failed");
    };
    assert_eq!(last_reply(&history), "finished");
    assert_eq!(sonnet.asked(), 0);
    assert!(opus.prompts()[0].contains("build it"));
    let (_, legs) = last_fusion(&mut events).unwrap();
    assert_eq!(
        noted(&legs),
        [
            (
                "solver",
                "claude-sonnet-5-5",
                "done",
                Some("handed over after running long")
            ),
            (
                "solver",
                "claude-opus-5-5",
                "done",
                Some("handed over after running long")
            )
        ]
    );
}

/// Only a turn that changed a file or ran a command, or whose changes cannot be told, is reviewed.
#[test]
fn only_work_is_reviewed() {
    let shown = |diff: &str, commands: &str| {
        format!("<diff>\n{diff}\n</diff>\n\n<commands>\n{commands}\n</commands>")
    };
    let no_changes = "(no files were changed)";
    let no_commands = "(no commands were run in this turn)";
    assert!(!super::reviewable(&shown(no_changes, no_commands)));
    assert!(super::reviewable(&shown(
        "--- a.rs (modified)",
        no_commands
    )));
    assert!(super::reviewable(&shown(no_changes, "$ make test\nok")));
    assert!(super::reviewable(&shown(
        "(the file changes cannot be told: no files were kept before the turn)",
        no_commands
    )));
}

/// The judge of a cascade is told to weigh the commands the turn ran and is shown the last of them with their output, never more than three.
#[tokio::test]
async fn the_judge_is_shown_the_commands_the_turn_ran() {
    let models = Models {
        root: Script::new(&[]),
        cheap: Script::new(&[
            "!bash echo first-check",
            "!bash echo second-check",
            "!bash echo third-check",
            "!bash echo fourth-check && exit 3",
            "added the flag",
        ]),
        judge: Script::new(&["{\"score\":4,\"reasons\":[]}"]),
        fast: Script::new(&[CODE_HEAVY]),
    };
    let (turn, _shared, _events) = conversation("judge-commands", Level::High, &models);
    let Ended::Done(_) = turn
        .run(Job::Prompt("add a flag".into(), Default::default()))
        .await
    else {
        panic!("the turn failed");
    };
    assert_eq!(models.judge.systems(), [JUDGE]);
    assert!(JUDGE.contains("commands") && JUDGE.contains("was not"));
    let shown = &models.judge.prompts()[0];
    assert!(shown.contains("<commands>"), "{shown}");
    assert!(!shown.contains("first-check"), "{shown}");
    for seen in [
        "$ echo second-check",
        "third-check",
        "$ echo fourth-check && exit 3",
    ] {
        assert!(shown.contains(seen), "{seen} missing from {shown}");
    }
}

/// A critic is told failing checks may block and is shown the commands the turn ran; a turn that ran none is shown so.
#[tokio::test]
async fn critics_are_shown_the_commands_the_turn_ran() {
    let models = Models {
        root: Script::new(&["!bash echo critic-evidence", "drafted"]),
        cheap: Script::new(&[]),
        judge: Script::new(&["{\"blocking\":[],\"non_blocking\":[]}"]),
        fast: Script::new(&[HARD_THINKING]),
    };
    let (turn, _shared, _events) = conversation("critic-commands", Level::High, &models);
    let Ended::Done(_) = turn
        .run(Job::Prompt("design it".into(), Default::default()))
        .await
    else {
        panic!("the turn failed");
    };
    assert_eq!(models.judge.systems(), [CRITIC]);
    assert!(CRITIC.contains("failed and was left failing"));
    let shown = &models.judge.prompts()[0];
    assert!(
        shown.contains("$ echo critic-evidence\nexit code: 0")
            && shown.contains("\ncritic-evidence\n"),
        "{shown}"
    );
    assert_eq!(super::commands(&[]), "(no commands were run in this turn)");
}

/// The rule, level and effort of each leg in the last `Fusion` event among `events`.
fn labels(
    events: &mut UnboundedReceiver<Event>,
) -> (Option<String>, Option<String>, bool, Vec<FusionLeg>) {
    match last_event(events) {
        Some(Event::Fusion {
            legs,
            rule,
            level,
            sticky,
            ..
        }) => (rule, level, sticky, legs),
        other => panic!("no Fusion event: {other:?}"),
    }
}

/// A planner reply rating reasoning fairly high, as a hard design question is rated.
const THINKING: &str = "{\"reasoning\":4,\"code_generation\":3,\"debugging\":2,\"tool_use\":2}";

/// A planner reply rating reasoning one lower than [`THINKING`], the task unchanged.
const JITTER: &str =
    "{\"reasoning\":3,\"code_generation\":3,\"debugging\":2,\"tool_use\":2,\"shift\":false}";

/// A critic's reply that finds nothing.
const CLEAN: &str = "{\"blocking\":[],\"non_blocking\":[]}";

/// The planner is shown the reader's last requests, cut short and without Fusion's own notices, the last answer and the previous plan's rule; a second prompt rated a little differently keeps the first plan and is told as sticky.
#[tokio::test]
async fn the_planner_is_shown_recent_requests_and_the_previous_plan() {
    let models = Models {
        root: Script::new(&["one", "two"]),
        cheap: Script::new(&[]),
        judge: Script::new(&[CLEAN, CLEAN]),
        fast: Script::new(&[THINKING, JITTER]),
    };
    let (mut turn, _shared, mut events) = conversation("rater-input", Level::High, &models);
    turn.history = vec![
        Message::User("first ask about the parser".into()),
        Message::Assistant(Reply {
            text: "ok".into(),
            ..Reply::default()
        }),
        Message::User("<fusion-review>\nnot a request".into()),
        Message::User("y".repeat(2_000)),
    ];
    let again = turn.clone();
    let Ended::Done(_) = turn
        .run(Job::Prompt("design it".into(), Default::default()))
        .await
    else {
        panic!("the turn failed");
    };
    let shown = models.fast.prompts();
    assert!(
        shown[0].contains("first ask about the parser"),
        "{}",
        shown[0]
    );
    assert!(
        shown[0].contains("<previous-plan>none</previous-plan>"),
        "{}",
        shown[0]
    );
    assert!(!shown[0].contains("not a request"), "{}", shown[0]);
    assert!(
        shown[0].contains("<last-answer>\nok\n</last-answer>"),
        "{}",
        shown[0]
    );
    assert!(shown[0].contains(" (cut)") && !shown[0].contains(&"y".repeat(601)));
    assert!(shown[0].contains("<request>\ndesign it\n</request>"));
    let (rule, level, sticky, _) = labels(&mut events);
    assert_eq!(
        (rule.as_deref(), level.as_deref(), sticky),
        (Some("high.reasoning-critique"), Some("high"), false)
    );
    let Ended::Done(_) = again
        .run(Job::Prompt("and the lexer".into(), Default::default()))
        .await
    else {
        panic!("the turn failed");
    };
    let shown = models.fast.prompts();
    assert!(
        shown[1].contains("<previous-plan>high.reasoning-critique</previous-plan>"),
        "{}",
        shown[1]
    );
    let (rule, _, sticky, legs) = labels(&mut events);
    assert_eq!(
        (rule.as_deref(), sticky),
        (Some("high.reasoning-critique"), true)
    );
    assert_eq!(states(&legs)[0], ("drafter", "m", "done"));
}

/// With nothing pinned, roles are staffed from the provider's pool by tier, and the event tells the rule that fired, the level and each leg's effort as the table sets it.
#[tokio::test]
async fn the_event_tells_the_rule_level_and_efforts() {
    let opus = Script::new(&["{\"score\":4,\"reasons\":[]}"]);
    let sonnet = Script::new(&["drafted"]);
    let fast = Script::new(&[CODE_HEAVY]);
    let (turn, _shared, mut events) = opened(
        "event-labels",
        Level::High,
        "claude-opus-5-5",
        &[(slots::FAST, "fast")],
        &[
            ("claude-opus-5-5", &opus),
            ("claude-sonnet-5-5", &sonnet),
            ("fast", &fast),
        ],
    );
    let Ended::Done(history) = turn
        .run(Job::Prompt("add a flag".into(), Default::default()))
        .await
    else {
        panic!("the turn failed");
    };
    assert_eq!(last_reply(&history), "drafted");
    let (rule, level, sticky, legs) = labels(&mut events);
    assert_eq!(
        (rule.as_deref(), level.as_deref(), sticky),
        (Some("high.codegen-cascade"), Some("high"), false)
    );
    let told: Vec<(&str, &str, Option<&str>)> = legs
        .iter()
        .map(|leg| (leg.role.as_str(), leg.model.as_str(), leg.effort.as_deref()))
        .collect();
    assert_eq!(
        told,
        [
            ("drafter", "claude-sonnet-5-5", Some("medium")),
            ("judge", "claude-opus-5-5", Some("high")),
            ("repairer", "claude-opus-5-5", Some("high"))
        ]
    );
    let wire = serde_json::to_string(&last_event_of(legs, rule)).unwrap();
    assert!(
        wire.contains("\"rule\":\"high.codegen-cascade\"")
            && wire.contains("\"effort\":\"medium\""),
        "{wire}"
    );
}

/// A `Fusion` event with `legs` and `rule` at the high level, as the client reads it.
fn last_event_of(legs: Vec<FusionLeg>, rule: Option<String>) -> Event {
    Event::Fusion {
        pattern: "cascade".into(),
        legs,
        rule,
        level: Some("high".into()),
        sticky: false,
    }
}

/// A pinned model that failed half its recent requests is not given its role; with no other model of its tier usable, the plan falls back to the conversation's model alone and is told as `health.single`.
#[tokio::test]
async fn an_erroring_model_degrades_the_plan() {
    let models = Models {
        root: Script::new(&["answered"]),
        cheap: Script::new(&[]),
        judge: Script::new(&[]),
        fast: Script::new(&[JITTER]),
    };
    let (turn, shared, mut events) = conversation("health", Level::Standard, &models);
    shared.fusion_memory.record("cheap", true);
    shared.fusion_memory.record("cheap", false);
    let Ended::Done(history) = turn
        .run(Job::Prompt("tidy it".into(), Default::default()))
        .await
    else {
        panic!("the turn failed");
    };
    assert_eq!(last_reply(&history), "answered");
    assert_eq!(models.cheap.asked(), 0);
    let (rule, _, _, legs) = labels(&mut events);
    assert_eq!(rule.as_deref(), Some(DEGRADED_RULE));
    assert_eq!(states(&legs), [("solver", "m", "done")]);
}

/// A scratch folder named `name` under the workspace's `build/tests`, emptied first.
fn scratch(name: &str) -> std::path::PathBuf {
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../build/tests/omc-session/fusion-persist")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// The last plan saved with a conversation is taken back when the conversation is opened again, so the next prompt keeps it; a saved plan whose rule the table no longer has is dropped.
#[test]
fn a_restart_keeps_the_sticky_plan() {
    let policy = shipped().unwrap();
    let rating = |reasoning| Rating {
        scores: Scores {
            reasoning,
            code_generation: 3,
            debugging: 2,
            tool_use: 2,
        },
        shift: false,
    };
    let path = scratch("sticky").join("conversation.jsonl");
    {
        let (journal, _) = omc_agent::Journal::open(&path, None).unwrap();
        let memory = Memory::default();
        let first = rating(5);
        let chosen = policy.choose(Level::Standard, &first.scores).unwrap();
        memory.settle(chosen, &first, Level::Standard, "m", false);
        journal
            .save_fact(super::PLAN_FACT, &memory.saved())
            .unwrap();
    }
    let (journal, _) = omc_agent::Journal::open(&path, None).unwrap();
    let memory = Memory::default();
    memory.restore(journal.fact(super::PLAN_FACT));
    let kept = memory.last().unwrap();
    assert_eq!(kept.rule.id, "standard.hard-reasoning");
    assert_eq!(kept.level, Level::Standard);
    assert_eq!(kept.root, "m");
    assert_eq!(kept.scores.reasoning, 5);
    let next = rating(4);
    let chosen = policy.choose(Level::Standard, &next.scores).unwrap();
    let (rule, sticky) = memory.settle(chosen, &next, Level::Standard, "m", false);
    assert_eq!(
        (rule.id.as_str(), sticky),
        ("standard.hard-reasoning", true)
    );
    memory.restore(Some(serde_json::json!({
        "rule": "gone",
        "level": "standard",
        "root": "m",
        "scores": kept.scores,
    })));
    assert!(memory.last().is_none());
}

/// A planner reply rating everything low and saying the task shifted, as an unrelated easy question is rated.
const EASY_SHIFT: &str =
    "{\"reasoning\":1,\"code_generation\":1,\"debugging\":1,\"tool_use\":1,\"shift\":true}";

/// When taking a new plan would cost more than keeping the last drafter, the last plan's drafter answers alone and is remembered, so the next low rating of the same task keeps it; without that, the new plan is taken.
#[test]
fn a_held_plan_keeps_the_last_drafter() {
    let policy = shipped().unwrap();
    let memory = Memory::default();
    let hard = rated(HARD_THINKING).unwrap();
    let easy = rated(EASY_SHIFT).unwrap();
    let settle = |rating: &Rating, hold: bool| {
        let chosen = policy.choose(Level::Standard, &rating.scores).unwrap();
        memory.settle(chosen, rating, Level::Standard, "m", hold)
    };
    assert_eq!(settle(&hard, true).0.id, "standard.hard-reasoning");
    let (held, sticky) = settle(&easy, true);
    assert_eq!((held.id.as_str(), sticky), (HELD_RULE, true));
    assert_eq!(held.drafter, Part::new(Rank::Root, None));
    let again = Rating {
        shift: false,
        ..easy
    };
    assert_eq!(settle(&again, false).0.id, HELD_RULE);
    assert_eq!(settle(&easy, false).0.id, "standard.trivial");
}

/// A planner reply rating an unrelated piece of routine work, the task shifted.
const ROUTINE_SHIFT: &str =
    "{\"reasoning\":3,\"code_generation\":3,\"debugging\":2,\"tool_use\":2,\"shift\":true}";

/// The rule and the solver of the second prompt of a conversation on Opus that already holds many tokens, whose first prompt Opus answered a moment ago after a hard rating, when the planner answers the second with `rating` and the pool also has `other`; and how often `other` was asked. The scratch folder is `name`.
async fn after_hard_work(name: &str, other: &str, rating: &str) -> (Option<String>, String, usize) {
    let opus = Script::new(&["thought through", "answered"]);
    let cheaper = Script::new(&[]);
    let fast = Script::new(&[HARD_THINKING, rating]);
    let (mut turn, _shared, mut events) = opened(
        name,
        Level::Standard,
        "claude-opus-5-5",
        &[(slots::FAST, "fast")],
        &[
            ("claude-opus-5-5", &opus),
            (other, &cheaper),
            ("fast", &fast),
        ],
    );
    turn.history = vec![
        Message::User("design the cache".into()),
        Message::Assistant(Reply {
            text: "designed".into(),
            tokens: Some(Tokens {
                cache_read: 120_000,
                ..Tokens::default()
            }),
            ..Reply::default()
        }),
    ];
    let again = turn.clone();
    let Ended::Done(_) = turn
        .run(Job::Prompt(
            "now prove it correct".into(),
            Default::default(),
        ))
        .await
    else {
        panic!("the turn failed");
    };
    let (rule, _, _, _) = labels(&mut events);
    assert_eq!(rule.as_deref(), Some("standard.hard-reasoning"));
    let Ended::Done(_) = again
        .run(Job::Prompt(
            "something else entirely".into(),
            Default::default(),
        ))
        .await
    else {
        panic!("the turn failed");
    };
    let (rule, _, _, legs) = labels(&mut events);
    (rule, legs[0].model.clone(), cheaper.asked())
}

/// A long, warm conversation moves to the small model for light work, since sending it the history fresh costs less than the strong model reading it from its cache.
#[tokio::test]
async fn light_work_after_hard_work_moves_to_the_small_model() {
    let (rule, solver, asked) = after_hard_work("moved", "claude-haiku-5-5", EASY_SHIFT).await;
    assert_eq!(rule.as_deref(), Some("standard.trivial"));
    assert_eq!((solver.as_str(), asked), ("claude-haiku-5-5", 1));
}

/// A long, warm conversation is not moved to a mid model for a few requests of routine work, since sending it the history fresh costs more than the strong model reading it from its cache: the last drafter answers alone and the client is told the held plan.
#[tokio::test]
async fn a_switch_that_costs_more_is_held_back() {
    let (rule, solver, asked) = after_hard_work("held", "claude-sonnet-5-5", ROUTINE_SHIFT).await;
    assert_eq!(rule.as_deref(), Some(HELD_RULE));
    assert_eq!((solver.as_str(), asked), ("claude-opus-5-5", 0));
}

/// Each model's recent outcomes are saved after each one, the latest ten of each, without leaving a temporary file, and read back by a memory loaded from the same file.
#[test]
fn health_survives_a_reload() {
    let path = scratch("health").join("fusion-health.json");
    let memory = Memory::default();
    memory.load_health(path.clone());
    memory.record("flaky", false);
    memory.record("flaky", false);
    memory.record("fine", true);
    let reloaded = Memory::default();
    reloaded.load_health(path.clone());
    assert_eq!(reloaded.error_rate("flaky"), Some(1.0));
    assert_eq!(reloaded.error_rate("fine"), None);
    for _ in 0..12 {
        reloaded.record("fine", true);
    }
    let saved: HashMap<String, Vec<serde_json::Value>> =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    assert_eq!(saved["fine"].len(), 10);
    assert_eq!(saved["flaky"].len(), 2);
    let left = std::fs::read_dir(path.parent().unwrap()).unwrap().count();
    assert_eq!(left, 1);
}

/// Outcomes saved more than an hour ago are dropped when the file is read back.
#[test]
fn stale_outcomes_are_dropped() {
    let path = scratch("stale").join("fusion-health.json");
    let memory = Memory::default();
    memory.load_health(path.clone());
    let old = super::memory::now() - super::memory::HEALTH_TTL - 60;
    memory.record_at("old", false, old);
    memory.record_at("old", false, old);
    memory.record_at("mixed", false, old);
    memory.record_at("mixed", false, old);
    memory.record("mixed", true);
    memory.record("mixed", true);
    assert_eq!(memory.error_rate("old"), Some(1.0));
    let reloaded = Memory::default();
    reloaded.load_health(path);
    assert_eq!(reloaded.error_rate("old"), None);
    assert_eq!(reloaded.error_rate("mixed"), Some(0.0));
}

/// A health file that is not valid is ignored: the outcomes start empty and the next one replaces it.
#[test]
fn a_corrupt_health_file_is_ignored() {
    let path = scratch("corrupt").join("fusion-health.json");
    std::fs::write(&path, "{ not json").unwrap();
    let memory = Memory::default();
    memory.load_health(path.clone());
    assert_eq!(memory.error_rate("any"), None);
    memory.record("any", true);
    memory.record("any", false);
    let reloaded = Memory::default();
    reloaded.load_health(path);
    assert_eq!(reloaded.error_rate("any"), Some(0.5));
}
