//! Fusion: answering a prompt with several models working together inside one turn.
//!
//! With the `fusion` setting on, a planner (the `fast` slot's model, else the conversation's) first rates what the prompt needs of a model, shown the last few requests, the answer before this prompt and the previous plan's rule, and says whether the task shifted; within a task a rating that falls never moves the work to a weaker model. The level's rules in the policy table turn the ratings into a plan: a pattern, and for each role a tier of model and the effort it thinks at. Roles are staffed from the conversation provider's pool by tier ([`crate::recommended`]); the root is the conversation's own model, and a `routine` or `review` slot the reader set pins the drafter, or the judge and first critic. A plan is kept from one prompt to the next unless the task shifted or a rating rose by two or more; a long conversation whose cache is still warm moves to a weaker drafter only when that costs less: the weaker model is sent the whole history uncached, so when its price for that is above what the last drafter pays to read it from its cache over the turn's expected requests, the last drafter answers alone instead. And every model is checked before it is given a role: one that cannot be used or fails half its recent requests is replaced by the next of its tier, else the plan falls back to one healthy model.
//!
//! - Single: one model runs the turn.
//! - Cascade: the drafter runs the turn; a tool-less judge scores the request, the diff of the turn's file changes and the final answer, and a score below [`ACCEPTED`] has the repairer go on in the same turn to repair it.
//! - Critique: the drafter runs the turn; tool-less critics report blocking and non-blocking issues, and any blocking one has the drafter revise once in the same turn.
//!
//! The client is told the plan, the rule it came from and each change of a leg with [`Event::Fusion`]. A planner that cannot be asked or read plans the root model alone; a judge or critic that fails or takes too long accepts the draft, so a review never fails a turn.
//!
//! A leg that runs the turn and ends because its model declined to answer is played again, from where the turn stands, by the `review` slot's model when another provider serves it; the client is told this as one more leg of the same role. The judge and the critics are shown the output of the last commands the turn ran along with the diff and the answer, so that work left unchecked, or checked and failing, weighs against it.

mod memory;
mod policy;
mod replies;
mod staff;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use omc_providers::{ChatModel, Effort, Message, Provider, ToolCall, ToolResult};
use omc_wire::{Event, FusionLeg, SlotSource};

pub(crate) use memory::{Memory, PLAN_FACT, health_file};

use crate::picker::SessionPicker;
use crate::recommended::{self, PoolModel, split};
use crate::shared::Shared;
use crate::slots;
use crate::snapshots::End;
use crate::turn::{Ended, Job, OVERTIME, Turn};
use policy::{FALLBACK_RULE, Pattern, Rule};
use replies::{Critique, Judged};
use staff::{Bench, Crew, Seat};

/// The lowest judge's score a cascade's draft is accepted with.
pub(crate) const ACCEPTED: u8 = 3;

/// The longest the planner is waited for before the root model answers alone.
const PLAN_WAIT: Duration = Duration::from_secs(60);

/// The longest a judge or a critic is waited for before the draft is accepted without it.
const REVIEW_WAIT: Duration = Duration::from_secs(300);

/// The most characters of the turn's diff a reviewer is shown.
const DIFF_CHARS: usize = 60_000;

/// The most characters of the final answer a reviewer is shown.
const ANSWER_CHARS: usize = 20_000;

/// The tools whose results a reviewer is shown as the commands the turn ran.
const COMMAND_TOOLS: [&str; 2] = ["bash", "eval"];

/// How many of the turn's last command results a reviewer is shown.
const COMMANDS_SHOWN: usize = 3;

/// The most characters of one command's output a reviewer is shown, from its end.
const COMMAND_CHARS: usize = 2_000;

/// The most characters of the command a reviewer is shown before its output.
const COMMAND_LINE_CHARS: usize = 300;

/// How many of the reader's earlier requests the planner is shown.
const RECENT: usize = 3;

/// The most characters of each earlier request the planner is shown.
const RECENT_CHARS: usize = 600;

/// The most characters of the answer before the request the planner is shown.
const LAST_ANSWER_CHARS: usize = 1_500;

/// How many tokens the conversation must hold for a move to a weaker model to be weighed against its cost while its cache is warm: above what a new conversation's first request sends.
const LONG_CONTEXT: u64 = 30_000;

/// The variable that names a file each plan is appended to as one line of JSON, for measuring how the planner rates requests and which rules fire; unset, nothing is written.
pub const TRACE_VARIABLE: &str = "OMC_FUSION_TRACE";

/// What starts the messages Fusion adds to a turn to have a model repair or revise, which are not the reader's requests.
const REVIEW_TAG: &str = "<fusion-review>";

/// What the client is told of a leg played again on another model after the first declined to answer.
const FALLBACK_NOTE: &str = "fallback after refusal";

/// What the client is told of a leg the conversation's model goes on with after a weaker model ran past the time [`Memory::handover_after`] gives.
const HANDOVER_NOTE: &str = "handed over after running long";

/// What a model that declined to answer is told it goes on with, once the model playing in its place has moved the turn past the step it declined.
const HANDED_BACK: &str = "handed back after the step it declined";

/// How long a model playing a leg in place of one that declined to answer plays before the leg goes back to that one, at first; each time it declines again, the stretch doubles.
const RESCUE_STRETCH: Duration = Duration::from_secs(120);

/// What a reviewer is shown for the diff of a turn that changed no files.
const NO_CHANGES: &str = "(no files were changed)";

/// What a reviewer is shown for the commands of a turn that ran none.
const NO_COMMANDS: &str = "(no commands were run in this turn)";

/// What is added to a leg's key to key the leg that plays it again after a refusal, above every leg a plan starts with.
const FALLBACK_KEY: usize = 1_000;

/// How far each prompt is planned across several models.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Level {
    /// The conversation's model answers alone, unplanned.
    #[default]
    Off,
    /// One cheaper model per prompt, of the tier the prompt calls for: costs less than the conversation's model and solves somewhat less.
    Standard,
    /// The conversation's model answers and one critic checks its work.
    High,
    /// The conversation's model answers and two critics check its work, of another family than its own where the pool has one.
    Max,
}

impl Level {
    /// Every level, in the order offered.
    pub(crate) const ALL: [Level; 4] = [Level::Off, Level::Standard, Level::High, Level::Max];

    /// The value the setting takes for the level.
    pub(crate) fn value(self) -> &'static str {
        match self {
            Level::Off => "off",
            Level::Standard => "standard",
            Level::High => "high",
            Level::Max => "max",
        }
    }

    /// The level the setting's `value` names; nothing for another value.
    pub(crate) fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|level| level.value() == value)
    }

    /// What the level does, as the setting's pick describes it.
    pub(crate) fn description(self) -> &'static str {
        match self {
            Level::Off => "Every prompt is answered by the conversation's own model alone",
            Level::Standard => {
                "The economy level. Each prompt is rated first and answered by exactly one model: a mid one for nearly all work, a small one for trivial work, the conversation's own for the hardest reasoning or debugging. Costs about a quarter less than the conversation's model alone and solves slightly fewer tasks"
            }
            Level::High => {
                "The conversation's model answers, as with fusion off, and one critic checks work that changed files or ran commands: the model revises once when the critic finds a blocking issue"
            }
            Level::Max => {
                "As high with two critics: the most thorough level, and the slowest and most expensive"
            }
        }
    }
}

/// What the client is told of the plan besides its legs.
#[derive(Clone, Debug)]
struct Label {
    /// The id of the rule the plan came from.
    rule: String,
    /// The level it was planned at.
    level: Level,
    /// Whether it is the previous prompt's plan, kept.
    sticky: bool,
}

/// The plan's legs as the client is told them.
struct Board {
    /// The conversation, which tells the client.
    shared: Arc<Shared>,
    /// The plan's pattern.
    pattern: &'static str,
    /// The rule, level and stickiness of the plan.
    label: Label,
    /// Every leg, in the order the client is told them.
    legs: Vec<FusionLeg>,
    /// The key of each leg of `legs`: its place in the plan, or [`FALLBACK_KEY`] after the key of the leg it plays again.
    keys: Vec<usize>,
}

/// The leg of `role` played by `seat` in `state`, as the client is told it.
fn told_leg(role: &str, seat: &Seat, state: &str, note: Option<String>) -> FusionLeg {
    FusionLeg {
        role: role.to_owned(),
        model: seat.name.clone(),
        state: state.to_owned(),
        note,
        effort: seat.effort.map(|effort| effort.as_str().to_owned()),
    }
}

impl Board {
    /// The legs of `pattern`, each played by `role` on the seat given, all pending, labelled `label`, told to the client.
    fn new(shared: Arc<Shared>, pattern: Pattern, label: Label, legs: &[(&str, &Seat)]) -> Self {
        let board = Self {
            shared,
            pattern: pattern.name(),
            label,
            legs: legs
                .iter()
                .map(|(role, seat)| told_leg(role, seat, "pending", None))
                .collect(),
            keys: (0..legs.len()).collect(),
        };
        board.tell();
        board
    }

    /// Tells the client every leg as it stands.
    fn tell(&self) {
        self.shared.say(Event::Fusion {
            pattern: self.pattern.to_owned(),
            legs: self.legs.clone(),
            rule: Some(self.label.rule.clone()),
            level: Some(self.label.level.value().to_owned()),
            sticky: self.label.sticky,
        });
    }

    /// Moves the leg keyed `key` to `state`, with `note` when there is one, and tells the client.
    fn set(&mut self, key: usize, state: &str, note: Option<String>) {
        let found = self.keys.iter().position(|kept| *kept == key);
        if let Some(leg) = found.and_then(|at| self.legs.get_mut(at)) {
            leg.state = state.to_owned();
            leg.note = note;
        }
        self.tell();
    }

    /// Adds, right after the leg keyed `key`, a running leg of the same role played by `seat` for the reason `note` gives, tells the client, and returns the new leg's key.
    fn add_fallback(&mut self, key: usize, seat: &Seat, note: &str) -> usize {
        let at = self
            .keys
            .iter()
            .position(|kept| *kept == key)
            .unwrap_or(self.legs.len().saturating_sub(1));
        let role = self
            .legs
            .get(at)
            .map_or_else(String::new, |leg| leg.role.clone());
        let added = FALLBACK_KEY + key;
        let place = (at + 1).min(self.legs.len());
        self.legs.insert(
            place,
            told_leg(&role, seat, "running", Some(note.to_owned())),
        );
        self.keys.insert(place, added);
        self.tell();
        added
    }

    /// Moves every leg of the plan keyed `from` or later that is still pending to skipped, telling the client once.
    fn skip_rest(&mut self, from: usize) {
        for (leg, key) in self.legs.iter_mut().zip(&self.keys) {
            if (from..FALLBACK_KEY).contains(key) && leg.state == "pending" {
                leg.state = "skipped".to_owned();
            }
        }
        self.tell();
    }
}

/// Answers the prompt of `job` with `turn` as the `fusion` setting plans it; a job that is not a prompt runs as it would without it, and so does a prompt of a conversation with fusion off, except that a refusal is still played again by other models.
pub(crate) async fn answer(turn: Turn, job: Job) -> Ended {
    let level = turn.shared.fusion();
    let Job::Prompt(prompt, _) = &job else {
        return turn.run_alone(job).await;
    };
    let request = prompt.clone();
    let picker = SessionPicker {
        shared: turn.shared.clone(),
        provider: turn.provider,
        effort: turn.shared.effort_now(),
    };
    if level == Level::Off {
        return alone(turn, job, &picker).await;
    }
    let bench = bench(&picker, &turn).await;
    let (rule, sticky) = plan(&picker, &bench, level, &request, &turn.history).await;
    let crew = bench.staff(&rule);
    let label = Label {
        rule: crew.rule.clone(),
        level,
        sticky,
    };
    match (crew.pattern, crew.judge.clone(), crew.repairer.clone()) {
        (Pattern::Cascade, Some(judge), Some(repairer)) => {
            cascade(
                turn,
                job,
                &picker,
                &crew,
                label,
                [&judge, &repairer],
                &request,
            )
            .await
        }
        (Pattern::Check, _, Some(checker)) => {
            check(turn, job, &picker, &crew, label, &checker, &request).await
        }
        (Pattern::Critique, _, _) if !crew.critics.is_empty() => {
            critique(turn, job, &picker, &crew, label, &request).await
        }
        _ => single(turn, job, &picker, &crew.drafter, label).await,
    }
}

/// What a plan of `turn`'s conversation is staffed from: its own model at its effort, the provider's pool without the models that cannot be used, the models the reader pinned to the `routine` and `review` slots, and each model's health.
async fn bench(picker: &SessionPicker, turn: &Turn) -> Bench {
    let shared = &turn.shared;
    let entries = recommended::bundled().pool(turn.provider.def().id);
    let root = Seat::new(turn.provider, turn.model.clone(), turn.provider, entries)
        .thinking(None, picker.effort);
    let routine = pinned(picker, slots::ROUTINE, entries).await;
    let review = pinned(picker, slots::REVIEW, entries).await;
    let given = |seat: &Seat| {
        seat.same(&root)
            || routine.as_ref().is_some_and(|pin| pin.same(seat))
            || review.as_ref().is_some_and(|pin| pin.same(seat))
    };
    let pool: Vec<Seat> = pooled(entries, turn.provider)
        .into_iter()
        .filter(|seat| given(seat) || usable(shared, turn.provider, seat))
        .collect();
    let mut sick = HashSet::new();
    let mut errors = HashMap::new();
    let seats = pool
        .iter()
        .chain(routine.iter())
        .chain(review.iter())
        .chain(std::iter::once(&root));
    for seat in seats {
        if let Some(rate) = shared.fusion_memory.error_rate(&seat.name) {
            errors.insert(seat.name.clone(), rate);
            if rate >= memory::SICK_RATE {
                sick.insert(seat.name.clone());
            }
        }
    }
    Bench {
        root,
        pool,
        routine,
        review,
        sick,
        errors,
    }
}

/// The models of the pool `entries`, of a conversation of the provider `own`, in order; an entry that names no provider is left out.
fn pooled(entries: &[PoolModel], own: Provider) -> Vec<Seat> {
    entries
        .iter()
        .filter_map(|entry| {
            let (provider, model) = split(&entry.model)?;
            let provider = Provider::from_id(provider)?;
            Some(Seat::new(provider, model.to_owned(), own, entries))
        })
        .collect()
}

/// The model the reader set for `slot` in a slots file or the environment, described by its entry of `pool` when it has one; nothing when the slot is left to a recommendation or the conversation's model, or its model cannot be used.
async fn pinned(picker: &SessionPicker, slot: &str, pool: &[PoolModel]) -> Option<Seat> {
    let source = picker.shared.slot_layers().effective(slot).source;
    if !matches!(
        source,
        Some(SlotSource::User | SlotSource::Project | SlotSource::Environment)
    ) {
        return None;
    }
    match picker.slot(slot).await {
        Ok(Some((provider, id, _))) => Some(Seat::new(provider, id, picker.provider, pool)),
        _ => None,
    }
}

/// Whether the reader can use the model of `seat` in a conversation of the provider `own`: one the provider listed, or, when it listed none or `seat` is of another provider the reader is signed in to, one the model catalog knows.
#[cfg(not(test))]
fn usable(shared: &Shared, own: Provider, seat: &Seat) -> bool {
    if seat.provider == own {
        let listed = shared.models_listed();
        if !listed.is_empty() {
            let wanted = seat.id.to_ascii_lowercase();
            return listed
                .iter()
                .any(|id| id.to_ascii_lowercase().starts_with(&wanted));
        }
    } else if !shared.usable_providers().contains(&seat.provider) {
        return false;
    }
    omc_providers::model_info(seat.provider, &seat.id).is_some()
}

/// Whether the reader can use the model of `seat`: in tests, whether a scripted model answers its id.
#[cfg(test)]
fn usable(shared: &Shared, _own: Provider, seat: &Seat) -> bool {
    shared
        .named_models
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains_key(&seat.id)
}

/// The plan `level` makes for `request` after `history`, rated by the `fast` slot's model, else by the root model of `bench`, and whether it is the previous prompt's plan, or its drafter, kept; the root model alone when the rating cannot be had or read.
async fn plan(
    picker: &SessionPicker,
    bench: &Bench,
    level: Level,
    request: &str,
    history: &[Message],
) -> (Rule, bool) {
    let root = &bench.root;
    let memory = &picker.shared.fusion_memory;
    let alone = || (Rule::single_root(FALLBACK_RULE), false);
    let Ok(policy) = memory.policy() else {
        return alone();
    };
    let rater = match picker.slot(slots::FAST).await {
        Ok(Some((provider, id, _))) => Seat::new(provider, id, root.provider, &[]),
        _ => root.clone(),
    };
    let Ok(model) = asker(picker, &rater).await else {
        return alone();
    };
    let previous = memory.last().filter(|last| last.level == level);
    let asked = omc_agent::ask_once(
        model.as_ref(),
        rater.thinking(Some(Effort::Low), None).effort,
        replies::PLANNER,
        rater_input(
            request,
            history,
            previous.as_ref().map(|last| last.rule.id.as_str()),
        ),
    );
    let reply = tokio::time::timeout(PLAN_WAIT, asked).await;
    memory.record(&rater.name, matches!(reply, Ok(Ok(_))));
    let rating = match reply {
        Ok(Ok(text)) => replies::rated(&text),
        _ => None,
    };
    let Some(rating) = rating else {
        return alone();
    };
    let Some(chosen) = policy.choose(level, &rating.scores) else {
        return alone();
    };
    let hold = previous.as_ref().is_some_and(|last| {
        memory.warm()
            && context_tokens(history) >= LONG_CONTEXT
            && switch_costs_more(
                &bench.staff(&last.rule).drafter,
                &bench.staff(chosen).drafter,
                rating.scores.tool_use,
            )
    });
    let settled = memory.settle(chosen, &rating, level, &root.name, hold);
    picker.shared.save_fact(PLAN_FACT, &memory.saved());
    trace(level, &rating, &chosen.id, &settled);
    settled
}

/// Appends the plan made at `level` to the file [`TRACE_VARIABLE`] names, as one line of JSON: the level, the scores and shift of `rating`, the id of the rule the table chose as `chosen`, and from `settled` the id of the rule answered with and whether it was kept. Does nothing when the variable is unset or empty; a file that cannot be written is reported on standard error and the turn goes on.
fn trace(level: Level, rating: &replies::Rating, chosen: &str, settled: &(Rule, bool)) {
    let Some(path) = std::env::var_os(TRACE_VARIABLE).filter(|path| !path.is_empty()) else {
        return;
    };
    let line = serde_json::json!({
        "level": level.value(),
        "scores": rating.scores,
        "shift": rating.shift,
        "chosen": chosen,
        "rule": settled.0.id,
        "sticky": settled.1,
    });
    let written = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut file| writeln!(file, "{line}"));
    if let Err(error) = written {
        eprintln!(
            "cannot write the fusion trace to {}: {error}",
            std::path::Path::new(&path).display()
        );
    }
}

/// Whether moving a conversation whose cache is warm from the drafter `kept` to the weaker drafter `chosen` costs more for its history than staying, over the requests a turn rated `tool_use` is expected to take, two for the lowest rating and twice as many for each step above it: `kept` reads the history from its cache each time, while `chosen` writes it to its cache once and reads it after. False when `chosen` is not of a lower tier, or a price is not known.
fn switch_costs_more(kept: &Seat, chosen: &Seat, tool_use: u8) -> bool {
    if chosen.tier >= kept.tier {
        return false;
    }
    let staying = omc_providers::pricing(kept.provider, &kept.id);
    let moving = omc_providers::pricing(chosen.provider, &chosen.id);
    let (Some(staying), Some(moving)) = (staying, moving) else {
        return false;
    };
    let requests = f64::from(1u32 << tool_use.min(policy::HIGHEST));
    requests * staying.cache_read < moving.cache_write + (requests - 1.0) * moving.cache_read
}

/// How many tokens the conversation of `history` held at its last request, with that request's reply, as the provider counted them; zero when no request was counted since the last compaction, after which the cache holds nothing of it.
fn context_tokens(history: &[Message]) -> u64 {
    history
        .iter()
        .rev()
        .take_while(|message| !matches!(message, Message::Compaction(_)))
        .find_map(|message| match message {
            Message::Assistant(reply) => reply.tokens,
            _ => None,
        })
        .map_or(0, |tokens| tokens.context() + tokens.output)
}

/// What the planner is shown: the id of the previous plan, or `none`, the reader's last [`RECENT`] requests in `history` before this one, oldest first and each cut to [`RECENT_CHARS`] characters, the last answer in `history` cut to [`LAST_ANSWER_CHARS`] characters, and `request`.
fn rater_input(request: &str, history: &[Message], previous: Option<&str>) -> String {
    let mut recent: Vec<String> = history
        .iter()
        .rev()
        .filter_map(|message| match message {
            Message::User(text) if !text.trim_start().starts_with(REVIEW_TAG) => Some(text.trim()),
            _ => None,
        })
        .take(RECENT)
        .map(|text| format!("<message>\n{}\n</message>", clip(text, RECENT_CHARS)))
        .collect();
    recent.reverse();
    let recent = if recent.is_empty() {
        "(none)".to_owned()
    } else {
        recent.join("\n")
    };
    let answer = history
        .iter()
        .rev()
        .find_map(|message| match message {
            Message::Assistant(reply) if !reply.text.trim().is_empty() => {
                Some(clip(reply.text.trim(), LAST_ANSWER_CHARS))
            }
            _ => None,
        })
        .unwrap_or_else(|| "(none)".to_owned());
    format!(
        "<previous-plan>{}</previous-plan>\n\n<recent-requests>\n{recent}\n</recent-requests>\n\n<last-answer>\n{answer}\n</last-answer>\n\n<request>\n{}\n</request>",
        previous.unwrap_or("none"),
        request.trim()
    )
}

/// At most the first `most` characters of `text`, with a note that the rest was cut when it was.
fn clip(text: &str, most: usize) -> String {
    if text.chars().count() <= most {
        return text.to_owned();
    }
    let kept: String = text.chars().take(most).collect();
    format!("{kept} (cut)")
}

/// The model of `seat` to ask without tools, its requests counted toward the conversation's spend.
///
/// # Errors
///
/// Says why the model cannot be had.
async fn asker(picker: &SessionPicker, seat: &Seat) -> Result<Arc<dyn ChatModel>, String> {
    picker
        .locate(&seat.name)
        .await
        .map(|(_, _, picked)| picked.model)
}

/// Answers the prompt of `job` with the conversation's own model alone, unplanned and with no `Fusion` event, as a conversation with fusion off does. When the model declines to answer, the turn goes on with each model [`rescuers`] gives until one answers, and the client is told each change of model as a [`Event::ModelFallback`] of the `main` slot.
async fn alone(turn: Turn, job: Job, picker: &SessionPicker) -> Ended {
    let seat = Seat::new(turn.provider, turn.model.clone(), turn.provider, &[]);
    let ended = turn.clone().run_alone(job).await;
    if !matches!(&ended, Ended::Unanswered(reason, _) if refused(reason)) {
        return ended;
    }
    let shared = turn.shared.clone();
    let mut from = seat.name.clone();
    let mut told = |change: Change<'_>| {
        if let Change::Starts(rescuer, reason) = change {
            shared.say(Event::ModelFallback {
                slot: slots::MAIN.to_owned(),
                from: std::mem::replace(&mut from, rescuer.name.clone()),
                to: rescuer.name.clone(),
                reason: reason.to_owned(),
            });
        }
    };
    rescue(&turn, picker, &seat, ended, &mut told).await
}

/// Runs `job` as one leg on the model of `seat`, from `turn` as it stands, thinking at `effort` when one is given, and notes when it ended. The leg runs until it ends or the reader stops it, or, when `until` is given, until the first step after that time, where it ends unanswered with [`OVERTIME`].
async fn leg(
    turn: &Turn,
    seat: &Seat,
    job: Job,
    effort: Option<Effort>,
    until: Option<Instant>,
) -> Ended {
    let mut leg = turn.clone();
    leg.provider = seat.provider;
    leg.model.clone_from(&seat.id);
    leg.leg.effort = effort;
    leg.leg.until = until;
    let ended = leg.run_alone(job).await;
    turn.shared.fusion_memory.touch();
    ended
}

/// What [`rescue`] tells its caller as it goes.
enum Change<'a> {
    /// This model starts playing the leg again, after the one before declined for this reason.
    Starts(&'a Seat, &'a str),
    /// The model that last started ended the leg so.
    Ends(&'a Ended),
}

/// Plays again a leg that `ended` with the model of `seat` declining to answer: the turn goes on from where it stood, kept prompt and finished steps included, on each model [`rescuers`] gives in turn, at high effort, until one answers. That one plays for [`RESCUE_STRETCH`] and then hands the leg back to the model of `seat` at its next step, since a model declines a step, not the whole task, and the conversation's model is the one the reader chose; when that one declines again, the model that answered last goes on for twice as long. `told` is told each start and end. Gives how the leg ended at last: as `ended` when it was no refusal or there is no other model, and the refusal when every model declines.
async fn rescue(
    turn: &Turn,
    picker: &SessionPicker,
    seat: &Seat,
    mut ended: Ended,
    told: &mut (dyn FnMut(Change<'_>) + Send),
) -> Ended {
    let rescuers = rescuers(picker, seat).await;
    let mut first = 0;
    let mut stretch = RESCUE_STRETCH;
    loop {
        if !matches!(&ended, Ended::Unanswered(reason, _) if refused(reason)) {
            return ended;
        }
        let mut answered = None;
        for (at, rescuer) in rescuers.iter().enumerate().skip(first) {
            let Ended::Unanswered(reason, history) = ended else {
                return ended;
            };
            let rescuer = rescuer.clone().thinking(Some(Effort::High), None);
            told(Change::Starts(&rescuer, &reason));
            let mut next = turn.clone();
            next.history = history;
            let until = Some(Instant::now() + stretch);
            ended = leg(&next, &rescuer, Job::Resume, rescuer.effort, until).await;
            note_outcome(picker, &rescuer, &ended);
            told(Change::Ends(&ended));
            if !matches!(&ended, Ended::Unanswered(reason, _) if refused(reason)) {
                answered = Some(at);
                break;
            }
        }
        let Some(at) = answered else {
            return ended;
        };
        let Ended::Unanswered(reason, history) = ended else {
            return ended;
        };
        if !reason.contains(OVERTIME) {
            return Ended::Unanswered(reason, history);
        }
        told(Change::Starts(seat, HANDED_BACK));
        let mut next = turn.clone();
        next.history = history;
        ended = leg(&next, seat, Job::Resume, seat.effort, None).await;
        note_outcome(picker, seat, &ended);
        told(Change::Ends(&ended));
        first = at;
        stretch *= 2;
    }
}

/// The conversation's own model when it is of a higher tier than the model of `seat`, thinking at the conversation's effort: the model a leg of `seat` that runs long is handed to. Nothing when `seat` is that model or one as capable.
fn stronger(turn: &Turn, picker: &SessionPicker, seat: &Seat) -> Option<Seat> {
    let entries = recommended::bundled().pool(turn.provider.def().id);
    let root = Seat::new(turn.provider, turn.model.clone(), turn.provider, entries);
    (!root.same(seat) && root.tier > seat.tier).then(|| root.thinking(None, picker.effort))
}

/// Runs `job` as the leg keyed `key` of `board` on the model of `seat` at its effort, from `turn` as it stands, telling the client the leg as it goes and recording how the model's request went.
///
/// A leg of a model weaker than the conversation's that is still running after the time [`Memory::handover_after`] gives is harder than it was rated: it stops at its next step and the conversation's model goes on from there, told to the client as a leg of the same role noted [`HANDOVER_NOTE`]. When a model declines to answer, [`rescue`] plays the leg again on other models, each told as a leg of the same role noted [`FALLBACK_NOTE`].
async fn play(
    turn: &Turn,
    picker: &SessionPicker,
    board: &mut Board,
    key: usize,
    seat: &Seat,
    job: Job,
) -> Ended {
    board.set(key, "running", None);
    let wait = picker.shared.fusion_memory.handover_after();
    let root = wait.and_then(|_| stronger(turn, picker, seat));
    let until = root.as_ref().and(wait).map(|wait| Instant::now() + wait);
    let mut ended = leg(turn, seat, job, seat.effort, until).await;
    note_outcome(picker, seat, &ended);
    let mut last = key;
    let mut playing = seat.clone();
    ended = match (ended, root) {
        (Ended::Unanswered(reason, history), Some(root)) if reason.contains(OVERTIME) => {
            board.set(key, "done", Some(HANDOVER_NOTE.to_owned()));
            last = board.add_fallback(key, &root, HANDOVER_NOTE);
            let mut next = turn.clone();
            next.history = history;
            let handed = leg(&next, &root, Job::Resume, root.effort, None).await;
            note_outcome(picker, &root, &handed);
            board.set(last, settled(&handed), Some(HANDOVER_NOTE.to_owned()));
            playing = root;
            handed
        }
        (ended, _) => {
            board.set(key, settled(&ended), None);
            ended
        }
    };
    let mut note = FALLBACK_NOTE;
    let mut told = |change: Change<'_>| match change {
        Change::Starts(rescuer, reason) => {
            note = if reason == HANDED_BACK {
                HANDED_BACK
            } else {
                FALLBACK_NOTE
            };
            last = board.add_fallback(last, rescuer, note);
        }
        Change::Ends(ended) => board.set(last, settled(ended), Some(note.to_owned())),
    };
    rescue(turn, picker, &playing, ended, &mut told).await
}

/// Records for the model of `seat` whether the leg that `ended` so went through; a refusal or a leg handed over for running long says nothing of the model's health and is not recorded.
fn note_outcome(picker: &SessionPicker, seat: &Seat, ended: &Ended) {
    let ok = match ended {
        Ended::Done(_) | Ended::HandedOff(_) => true,
        Ended::Unanswered(reason, _) if refused(reason) || reason.contains(OVERTIME) => return,
        _ => false,
    };
    picker.shared.fusion_memory.record(&seat.name, ok);
}

/// Whether a leg that failed for `reason` failed because its model declined to answer.
fn refused(reason: &str) -> bool {
    reason.contains(omc_providers::REFUSAL)
}

/// The models that play a leg again, in order, after the model of `seat` declined to answer: the `review` slot's, when it sets one that another provider than `seat`'s serves, then every other usable model of the conversation provider's pool, the most capable tier first, since models of one provider do not all decline the same requests.
async fn rescuers(picker: &SessionPicker, seat: &Seat) -> Vec<Seat> {
    let mut found = Vec::new();
    if let Ok(Some((provider, id, _))) = picker.slot(slots::REVIEW).await
        && provider != seat.provider
    {
        found.push(Seat::new(provider, id, picker.provider, &[]));
    }
    let entries = recommended::bundled().pool(picker.provider.def().id);
    let mut pool: Vec<Seat> = pooled(entries, picker.provider)
        .into_iter()
        .filter(|other| !other.same(seat) && usable(&picker.shared, picker.provider, other))
        .collect();
    pool.sort_by_key(|other| std::cmp::Reverse(other.tier));
    for other in pool {
        if !found.iter().any(|kept| kept.same(&other)) {
            found.push(other);
        }
    }
    found
}

/// Runs the turn on `solver` alone, telling the client the leg, labelled `label`, as it goes.
async fn single(
    turn: Turn,
    job: Job,
    picker: &SessionPicker,
    solver: &Seat,
    label: Label,
) -> Ended {
    let mut board = Board::new(
        turn.shared.clone(),
        Pattern::Single,
        label,
        &[("solver", solver)],
    );
    play(&turn, picker, &mut board, 0, solver, job).await
}

/// Runs a cascade of `crew`: its drafter answers, the judge scores it, and the repairer goes on in the same turn when the score is below [`ACCEPTED`].
async fn cascade(
    turn: Turn,
    job: Job,
    picker: &SessionPicker,
    crew: &Crew,
    label: Label,
    [judge, repairer]: [&Seat; 2],
    request: &str,
) -> Ended {
    let drafter = &crew.drafter;
    let mut board = Board::new(
        turn.shared.clone(),
        Pattern::Cascade,
        label,
        &[
            ("drafter", drafter),
            ("judge", judge),
            ("repairer", repairer),
        ],
    );
    let start = turn.history.len();
    let drafted = play(&turn, picker, &mut board, 0, drafter, job).await;
    let Ended::Done(history) = drafted else {
        board.skip_rest(1);
        return drafted;
    };
    let material = material(&turn, request, &history[start..]).await;
    if !reviewable(&material) {
        board.skip_rest(1);
        return Ended::Done(history);
    }
    board.set(1, "running", None);
    let verdict = review(picker, judge, replies::JUDGE, material, replies::judged).await;
    let judged = match verdict {
        Ok(judged) => judged,
        Err(reason) => {
            board.set(1, "failed", Some(reason));
            board.skip_rest(2);
            return Ended::Done(history);
        }
    };
    board.set(1, "done", Some(format!("score {}/5", judged.score)));
    if judged.score >= ACCEPTED {
        board.skip_rest(2);
        return Ended::Done(history);
    }
    let mut next = turn;
    next.history = history;
    let notice = Job::Follow(repair_notice(&judged));
    play(&next, picker, &mut board, 2, repairer, notice).await
}

/// Runs a check of `crew`: its drafter answers; when the turn changed files or ran commands, `checker` judges the work, and when it scores below [`ACCEPTED`] the checker answers the request itself from a fresh start, the drafter's work left in the files but not in its context.
async fn check(
    turn: Turn,
    job: Job,
    picker: &SessionPicker,
    crew: &Crew,
    label: Label,
    checker: &Seat,
    request: &str,
) -> Ended {
    let drafter = &crew.drafter;
    let mut board = Board::new(
        turn.shared.clone(),
        Pattern::Check,
        label,
        &[
            ("drafter", drafter),
            ("judge", checker),
            ("repairer", checker),
        ],
    );
    let start = turn.history.len();
    let fresh = turn.clone();
    let restart = match &job {
        Job::Prompt(text, files) => Job::Prompt(text.clone(), files.clone()),
        _ => Job::Resume,
    };
    let drafted = play(&turn, picker, &mut board, 0, drafter, job).await;
    let Ended::Done(history) = drafted else {
        board.skip_rest(1);
        return drafted;
    };
    let material = material(&turn, request, &history[start..]).await;
    if !reviewable(&material) {
        board.skip_rest(1);
        return Ended::Done(history);
    }
    board.set(1, "running", None);
    let judged = match review(picker, checker, replies::JUDGE, material, replies::judged).await {
        Ok(judged) => judged,
        Err(reason) => {
            board.set(1, "failed", Some(reason));
            board.skip_rest(2);
            return Ended::Done(history);
        }
    };
    board.set(1, "done", Some(format!("score {}/5", judged.score)));
    if judged.score >= ACCEPTED {
        board.skip_rest(2);
        return Ended::Done(history);
    }
    play(&fresh, picker, &mut board, 2, checker, restart).await
}

/// Runs a critique of `crew`: its drafter answers, the critics look for issues side by side, and the drafter revises once in the same turn when any reports a blocking one.
async fn critique(
    turn: Turn,
    job: Job,
    picker: &SessionPicker,
    crew: &Crew,
    label: Label,
    request: &str,
) -> Ended {
    let drafter = &crew.drafter;
    let critics = &crew.critics;
    let reviser = drafter.thinking(Some(Effort::High), drafter.effort);
    let mut legs: Vec<(&str, &Seat)> = vec![("drafter", drafter)];
    legs.extend(critics.iter().map(|critic| ("critic", critic)));
    legs.push(("repairer", &reviser));
    let mut board = Board::new(turn.shared.clone(), Pattern::Critique, label, &legs);
    let revising = legs.len() - 1;
    let start = turn.history.len();
    let drafted = play(&turn, picker, &mut board, 0, drafter, job).await;
    let Ended::Done(history) = drafted else {
        board.skip_rest(1);
        return drafted;
    };
    let material = material(&turn, request, &history[start..]).await;
    if !reviewable(&material) {
        board.skip_rest(1);
        return Ended::Done(history);
    }
    for at in 1..revising {
        board.set(at, "running", None);
    }
    let asked = critics.iter().map(|critic| {
        review(
            picker,
            critic,
            replies::CRITIC,
            material.clone(),
            replies::critiqued,
        )
    });
    let found = futures_util::future::join_all(asked).await;
    let mut blocking = Vec::new();
    for (at, critique) in found.into_iter().enumerate() {
        match critique {
            Ok(critique) => {
                board.set(1 + at, "done", Some(tally(&critique)));
                blocking.extend(critique.blocking);
            }
            Err(reason) => board.set(1 + at, "failed", Some(reason)),
        }
    }
    if blocking.is_empty() {
        board.skip_rest(revising);
        return Ended::Done(history);
    }
    let mut next = turn;
    next.history = history;
    let notice = Job::Follow(revise_notice(&blocking));
    play(&next, picker, &mut board, revising, &reviser, notice).await
}

/// Asks the model of `seat`, without tools and at its effort, with `system` about `material`, and reads its reply with `read`, within [`REVIEW_WAIT`]; whether the request went through is recorded for the model.
///
/// # Errors
///
/// Says why there is no reading: the model cannot be had, the request failed or took too long, or the reply could not be read.
async fn review<T>(
    picker: &SessionPicker,
    seat: &Seat,
    system: &str,
    material: String,
    read: fn(&str) -> Option<T>,
) -> Result<T, String> {
    let model = asker(picker, seat).await?;
    let asked = omc_agent::ask_once(model.as_ref(), seat.effort, system, material);
    let replied = tokio::time::timeout(REVIEW_WAIT, asked).await;
    picker
        .shared
        .fusion_memory
        .record(&seat.name, matches!(replied, Ok(Ok(_))));
    match replied {
        Err(_) => Err(format!("no reply within {} seconds", REVIEW_WAIT.as_secs())),
        Ok(Err(error)) => Err(error.to_string()),
        Ok(Ok(text)) => read(&text).ok_or_else(|| "the reply could not be read".to_owned()),
    }
}

/// The state a leg that ended as `ended` is told in.
fn settled(ended: &Ended) -> &'static str {
    match ended {
        Ended::Done(_) | Ended::HandedOff(_) => "done",
        _ => "failed",
    }
}

/// The short count of a critic's findings the client is told.
fn tally(critique: &Critique) -> String {
    format!(
        "{} blocking, {} non-blocking",
        critique.blocking.len(),
        critique.non_blocking.len()
    )
}

/// Whether a turn a reviewer would be shown as `material` did anything to review: it changed a file or ran a command, or what it changed cannot be told. An answer that only says something is given as it is.
fn reviewable(material: &str) -> bool {
    !(material.contains(NO_CHANGES) && material.contains(NO_COMMANDS))
}

/// What a reviewer is shown of the turn of `turn` that answered `request` with the messages `added`: the request, the diff of the files it changed, the last commands it ran with their output, and its final answer.
async fn material(turn: &Turn, request: &str, added: &[Message]) -> String {
    let answer: String = added
        .iter()
        .rev()
        .find_map(|message| match message {
            Message::Assistant(reply) if !reply.text.trim().is_empty() => Some(reply.text.trim()),
            _ => None,
        })
        .unwrap_or("(no final answer)")
        .chars()
        .take(ANSWER_CHARS)
        .collect();
    format!(
        "<request>\n{}\n</request>\n\n<diff>\n{}\n</diff>\n\n<commands>\n{}\n</commands>\n\n<answer>\n{answer}\n</answer>",
        request.trim(),
        diff(turn).await,
        commands(added)
    )
}

/// The last [`COMMANDS_SHOWN`] results among `added` of the tools in [`COMMAND_TOOLS`], oldest first, each as the command that ran, whether the tool reported it failed, and at most the last [`COMMAND_CHARS`] characters of its output; a note saying so when the turn ran none.
fn commands(added: &[Message]) -> String {
    let calls: HashMap<&str, &ToolCall> = added
        .iter()
        .filter_map(|message| match message {
            Message::Assistant(reply) => Some(&reply.tool_calls),
            _ => None,
        })
        .flatten()
        .map(|call| (call.id.as_str(), call))
        .collect();
    let results: Vec<&ToolResult> = added
        .iter()
        .filter_map(|message| match message {
            Message::ToolResults(results) => Some(results),
            _ => None,
        })
        .flatten()
        .filter(|result| COMMAND_TOOLS.contains(&result.name.as_str()))
        .collect();
    if results.is_empty() {
        return NO_COMMANDS.to_owned();
    }
    let skipped = results.len().saturating_sub(COMMANDS_SHOWN);
    results[skipped..]
        .iter()
        .map(|result| shown_command(calls.get(result.call_id.as_str()).copied(), result))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// One command result as a reviewer is shown it: `$ ` and the command `call` ran, or the tool's name when it is not known, a note when the tool reported `result` as failed, then the end of its output.
fn shown_command(call: Option<&ToolCall>, result: &ToolResult) -> String {
    let line: String = call
        .and_then(|call| {
            ["command", "code"]
                .iter()
                .find_map(|key| call.arguments.get(key).and_then(|value| value.as_str()))
        })
        .unwrap_or(&result.name)
        .trim()
        .chars()
        .take(COMMAND_LINE_CHARS)
        .collect();
    let failed = if result.is_error {
        " (the tool reported it failed)"
    } else {
        ""
    };
    format!(
        "$ {line}{failed}\n{}",
        tail(result.text.trim(), COMMAND_CHARS)
    )
}

/// At most the last `most` characters of `text`, after a note that the start was cut when it was.
fn tail(text: &str, most: usize) -> String {
    let count = text.chars().count();
    if count <= most {
        return text.to_owned();
    }
    let kept: String = text.chars().skip(count - most).collect();
    format!("(cut to its last {most} characters)\n{kept}")
}

/// The diff of the files changed since the turn of `turn` started, read from the files kept before it, at most [`DIFF_CHARS`] characters of it.
async fn diff(turn: &Turn) -> String {
    let Some((snapshots, id)) = turn.leg.changes.clone() else {
        return "(the file changes cannot be told: no files were kept before the turn)".to_owned();
    };
    let read = tokio::task::spawn_blocking(move || snapshots.changes(&id, &End::Now)).await;
    let changes = match read {
        Ok(Ok(changes)) => changes,
        Ok(Err(reason)) => return format!("(the file changes cannot be told: {reason})"),
        Err(error) => return format!("(the file changes cannot be told: {error})"),
    };
    if changes.is_empty() {
        return NO_CHANGES.to_owned();
    }
    let mut shown = String::new();
    for change in changes {
        shown.push_str(&format!(
            "--- {} ({})\n{}\n",
            change.path, change.status, change.diff
        ));
        if shown.len() > DIFF_CHARS {
            shown = shown.chars().take(DIFF_CHARS).collect();
            shown.push_str("\n(cut short)");
            break;
        }
    }
    shown
}

/// The message that has the repairer go on after the judge scored the draft as `judged` says.
fn repair_notice(judged: &Judged) -> String {
    format!(
        "<fusion-review>\nA reviewer scored the work of this turn so far {}/5 against the request. Findings:\n{}\n</fusion-review>\n\nRepair what the findings point out, check it, and finish the request in full. Do not redo work that is right.",
        judged.score,
        listed(&judged.reasons)
    )
}

/// The message that has the drafter revise once after critics found the `blocking` issues.
fn revise_notice(blocking: &[String]) -> String {
    format!(
        "<fusion-review>\nReviewers found blocking issues in the work of this turn:\n{}\n</fusion-review>\n\nFix these issues, check the fix, and finish. Change nothing else.",
        listed(blocking)
    )
}

/// `items` as a list of lines, each starting with `- `; a note that none were given when there are none.
fn listed(items: &[String]) -> String {
    if items.is_empty() {
        return "- (no reasons given)".to_owned();
    }
    items
        .iter()
        .map(|item| format!("- {item}"))
        .collect::<Vec<_>>()
        .join("\n")
}
