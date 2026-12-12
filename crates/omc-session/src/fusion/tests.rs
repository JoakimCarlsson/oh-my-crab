//! Tests of fusion: the shipped table, reading the planner's, judge's and critics' replies, and the patterns run end to end with scripted models.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use omc_context::{Discovered, Locations};
use omc_providers::{
    ChatModel, Message, Provider, ProviderError, REFUSAL, Reply, Request, Sink, ToolCall,
};
use omc_tools::Registry;
use omc_wire::{Event, FusionLeg, SlotScope};
use tokio::sync::mpsc::UnboundedReceiver;

use super::policy::{Pattern, Policy, Role, Scores, shipped};
use super::replies::{CRITIC, Critique, JUDGE, critiqued, judged, planned};
use super::{ACCEPTED, Level};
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
    let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../build/tests/omc-session/fusion")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let (out, events) = tokio::sync::mpsc::unbounded_channel();
    let shared = Shared::new(out);
    let ids = ["m", "cheap", "judge", "fast"];
    shared.open(
        Provider::Claude,
        ids.iter().map(|id| (*id).to_owned()).collect(),
        "m".into(),
        Mode::Yolo,
    );
    shared.set_fusion(level);
    let files = SlotFiles {
        user: Some(dir.join("slots.json")),
        project: None,
    };
    for (slot, model) in [
        (slots::ROUTINE, "cheap"),
        (slots::REVIEW, review),
        (slots::FAST, "fast"),
    ] {
        files
            .set_slot(
                SlotScope::User,
                slot,
                None,
                Some(model.to_owned()),
                Vec::new(),
            )
            .unwrap();
    }
    shared.set_slot_files(files);
    let given: [(&str, &Arc<Script>); 4] = [
        ("m", &models.root),
        ("cheap", &models.cheap),
        ("judge", &models.judge),
        ("fast", &models.fast),
    ];
    shared.named_models.lock().unwrap().extend(
        given
            .into_iter()
            .map(|(id, model)| (id.to_owned(), model.clone() as Arc<dyn ChatModel>)),
    );
    let turn = Turn {
        provider: Provider::Claude,
        model: "m".into(),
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

/// The legs of the last `Fusion` event among `events`, with its pattern; nothing when none was sent.
fn last_fusion(events: &mut UnboundedReceiver<Event>) -> Option<(String, Vec<FusionLeg>)> {
    let mut last = None;
    while let Ok(event) = events.try_recv() {
        if let Event::Fusion { pattern, legs } = event {
            last = Some((pattern, legs));
        }
    }
    last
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

/// The shipped table parses and passes its checks, and a table breaking each check is refused.
#[test]
fn the_shipped_policy_is_valid() {
    shipped().unwrap();
    let broken = [
        r#"{"standard":[],"high":[{"pattern":"single","drafter":"root"}],"max":[{"pattern":"single","drafter":"root"}]}"#,
        r#"{"standard":[{"at_least":{"reasoning":3},"pattern":"single","drafter":"root"}],"high":[{"pattern":"single","drafter":"root"}],"max":[{"pattern":"single","drafter":"root"}]}"#,
        r#"{"standard":[{"pattern":"cascade","drafter":"cheap","judge":"judge"}],"high":[{"pattern":"single","drafter":"root"}],"max":[{"pattern":"single","drafter":"root"}]}"#,
        r#"{"standard":[{"pattern":"critique","drafter":"root","critics":["critic","critic","root"]}],"high":[{"pattern":"single","drafter":"root"}],"max":[{"pattern":"single","drafter":"root"}]}"#,
        r#"{"standard":[{"at_least":{"reasoning":9},"pattern":"single","drafter":"root"},{"pattern":"single","drafter":"root"}],"high":[{"pattern":"single","drafter":"root"}],"max":[{"pattern":"single","drafter":"root"}]}"#,
        r#"{"standard":[{"at_least":{"speed":3},"pattern":"single","drafter":"root"},{"pattern":"single","drafter":"root"}],"high":[{"pattern":"single","drafter":"root"}],"max":[{"pattern":"single","drafter":"root"}]}"#,
    ];
    for text in broken {
        assert!(Policy::parse(text).is_err(), "accepted: {text}");
    }
}

/// The shipped table sends simple work to the cheap model alone, code-heavy work through a cascade, and hard reasoning at high through a critique, with two critics at max.
#[test]
fn the_shipped_policy_plans_sensibly() {
    let policy = shipped().unwrap();
    let scores = |reasoning, code_generation, debugging, tool_use| Scores {
        reasoning,
        code_generation,
        debugging,
        tool_use,
    };
    let trivial = scores(1, 1, 1, 1);
    let chosen = policy.choose(Level::Standard, &trivial).unwrap();
    assert_eq!(
        (chosen.pattern, chosen.drafter),
        (Pattern::Single, Role::Cheap)
    );
    let coding = scores(2, 5, 1, 3);
    let chosen = policy.choose(Level::Standard, &coding).unwrap();
    assert_eq!(chosen.pattern, Pattern::Cascade);
    assert_eq!(chosen.repairer, Some(Role::Root));
    let thinking = scores(5, 2, 2, 2);
    assert_eq!(
        policy.choose(Level::High, &thinking).unwrap().pattern,
        Pattern::Critique
    );
    assert_eq!(
        policy.choose(Level::Max, &thinking).unwrap().critics.len(),
        2
    );
    assert!(policy.choose(Level::Off, &thinking).is_none());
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
    let Ended::Done(history) = turn.run(Job::Prompt("add a flag".into(), Vec::new())).await else {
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
    let (turn, _shared, mut events) = conversation("cascade-accept", Level::Standard, &models);
    let Ended::Done(history) = turn.run(Job::Prompt("add a flag".into(), Vec::new())).await else {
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
    let (turn, _shared, mut events) = conversation("cascade-escalate", Level::Standard, &models);
    let Ended::Done(history) = turn.run(Job::Prompt("add a flag".into(), Vec::new())).await else {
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
    let Ended::Done(history) = turn.run(Job::Prompt("design it".into(), Vec::new())).await else {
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
    let Ended::Done(history) = turn.run(Job::Prompt("design it".into(), Vec::new())).await else {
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
    let Ended::Done(history) = turn.run(Job::Prompt("hi".into(), Vec::new())).await else {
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
        .run(Job::Prompt("fix the parser".into(), Vec::new()))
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
        reviewed_by("refused-repairer", Level::Standard, &models, "openai/judge");
    let Ended::Done(history) = turn.run(Job::Prompt("add a flag".into(), Vec::new())).await else {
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
    let Ended::Unanswered(reason, history) =
        turn.run(Job::Prompt("fix it".into(), Vec::new())).await
    else {
        panic!("the refusal did not end the turn unanswered");
    };
    assert!(reason.contains(REFUSAL), "{reason}");
    assert!(matches!(history.last(), Some(Message::User(text)) if text.ends_with("fix it")));
    assert_eq!(models.judge.asked(), 0);
    let (_, legs) = last_fusion(&mut events).unwrap();
    assert_eq!(states(&legs), [("solver", "m", "failed")]);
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
    let (turn, _shared, _events) = conversation("judge-commands", Level::Standard, &models);
    let Ended::Done(_) = turn.run(Job::Prompt("add a flag".into(), Vec::new())).await else {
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
    let Ended::Done(_) = turn.run(Job::Prompt("design it".into(), Vec::new())).await else {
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
