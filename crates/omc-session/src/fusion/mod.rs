//! Fusion: answering a prompt with several models working together inside one turn.
//!
//! With the `fusion` setting on, a planner (the `fast` slot's model, else the conversation's) first rates what the prompt needs of a model. The level's decision table in `policy.json` turns the ratings into a plan: a pattern and the role each model plays. Roles resolve through the slots: the root is the conversation's own model, the cheap model the `routine` slot's, the judge and the critics the `review` slot's, each falling back to the root.
//!
//! - Single: one model runs the turn.
//! - Cascade: the cheap model runs the turn; a tool-less judge scores the request, the diff of the turn's file changes and the final answer, and a score below [`ACCEPTED`] has the root model go on in the same turn to repair it.
//! - Critique: the drafter runs the turn; tool-less critics report blocking and non-blocking issues, and any blocking one has the drafter revise once in the same turn.
//!
//! The client is told the plan and each change of a leg with [`Event::Fusion`]. A planner that cannot be asked or read plans the root model alone; a judge or critic that fails or takes too long accepts the draft, so a review never fails a turn.
//!
//! A leg that runs the turn and ends because its model declined to answer is played again, from where the turn stands, by the `review` slot's model when another provider serves it; the client is told this as one more leg of the same role. The judge and the critics are shown the output of the last commands the turn ran along with the diff and the answer, so that work left unchecked, or checked and failing, weighs against it.

mod policy;
mod replies;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use omc_providers::{ChatModel, Effort, Message, Provider, ToolCall, ToolResult};
use omc_wire::{Event, FusionLeg};

use crate::picker::SessionPicker;
use crate::settings::default_effort;
use crate::shared::Shared;
use crate::slots;
use crate::snapshots::End;
use crate::turn::{Ended, Job, Turn};
use policy::{Pattern, Role, Rule};
use replies::{Critique, Judged};

/// The lowest judge's score a cascade's draft is accepted with.
pub(crate) const ACCEPTED: u8 = 3;

/// The longest the planner is waited for before the root model answers alone.
const PLAN_WAIT: Duration = Duration::from_secs(60);

/// The longest a judge or a critic is waited for before the draft is accepted without it.
const REVIEW_WAIT: Duration = Duration::from_secs(300);

/// The longest one leg that runs the turn with tools may take before it is failed.
const TURN_WAIT: Duration = Duration::from_secs(60 * 60);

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

/// What the client is told of a leg played again on another provider's model after the first declined to answer.
const FALLBACK_NOTE: &str = "fallback after refusal";

/// What is added to a leg's key to key the leg that plays it again after a refusal, above every leg a plan starts with.
const FALLBACK_KEY: usize = 1_000;

/// How far each prompt is planned across several models.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum Level {
    /// The conversation's model answers alone, unplanned.
    #[default]
    Off,
    /// Mostly one model, the cheap one for simple work; code-heavy work is cascaded.
    Standard,
    /// As standard, with hard reasoning and debugging critiqued.
    High,
    /// Most work critiqued by up to two critics or cascaded to the root model.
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
                "Each prompt is rated first: simple work goes to the routine slot's model, and code-heavy work is drafted by it, judged by the review slot's, and repaired by the conversation's model when judged poor"
            }
            Level::High => {
                "As standard, and hard reasoning or debugging is drafted by the conversation's model, checked by a critic from the review slot, and revised once on blocking issues"
            }
            Level::Max => {
                "Most work is drafted by the conversation's model and checked by up to two critics, or drafted by the routine slot's model and repaired by the conversation's"
            }
        }
    }
}

/// A model a role resolved to.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Seat {
    /// The provider that serves it.
    provider: Provider,
    /// Its id with that provider.
    id: String,
    /// The name the client is told: the id, after the provider's id and a `/` when another provider than the conversation's serves it.
    name: String,
}

impl Seat {
    /// The model served by `provider` as `id`, named against the conversation's provider `own`.
    fn new(provider: Provider, id: String, own: Provider) -> Self {
        let name = if provider == own {
            id.clone()
        } else {
            format!("{}/{id}", provider.def().id)
        };
        Self { provider, id, name }
    }

    /// The effort the seat's model thinks at when `wanted` is asked: `wanted` when it takes it, else its default; nothing when it takes none.
    fn effort(&self, wanted: Effort) -> Option<Effort> {
        let efforts = omc_providers::efforts(self.provider, &self.id);
        if efforts.contains(&wanted) {
            Some(wanted)
        } else {
            default_effort(&efforts)
        }
    }
}

/// The plan's legs as the client is told them.
struct Board {
    /// The conversation, which tells the client.
    shared: Arc<Shared>,
    /// The plan's pattern.
    pattern: &'static str,
    /// Every leg, in the order the client is told them.
    legs: Vec<FusionLeg>,
    /// The key of each leg of `legs`: its place in the plan, or [`FALLBACK_KEY`] after the key of the leg it plays again.
    keys: Vec<usize>,
}

impl Board {
    /// The legs of `pattern`, each played by `role` on the seat given, all pending, told to the client.
    fn new(shared: Arc<Shared>, pattern: Pattern, legs: &[(&str, &Seat)]) -> Self {
        let board = Self {
            shared,
            pattern: pattern.name(),
            legs: legs
                .iter()
                .map(|(role, seat)| FusionLeg {
                    role: (*role).to_owned(),
                    model: seat.name.clone(),
                    state: "pending".to_owned(),
                    note: None,
                })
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

    /// Adds, right after the leg keyed `key`, a running leg of the same role played by `seat` after that one's model declined to answer, tells the client, and returns the new leg's key.
    fn add_fallback(&mut self, key: usize, seat: &Seat) -> usize {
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
            FusionLeg {
                role,
                model: seat.name.clone(),
                state: "running".to_owned(),
                note: Some(FALLBACK_NOTE.to_owned()),
            },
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

/// Answers the prompt of `job` with `turn` as the `fusion` setting plans it; a job that is not a prompt, or a conversation with fusion off, runs as it would without it.
pub(crate) async fn answer(turn: Turn, job: Job) -> Ended {
    let level = turn.shared.fusion();
    let Job::Prompt(prompt, _) = &job else {
        return turn.run_alone(job).await;
    };
    if level == Level::Off {
        return turn.run_alone(job).await;
    }
    let request = prompt.clone();
    let picker = SessionPicker {
        shared: turn.shared.clone(),
        provider: turn.provider,
        effort: turn.shared.effort_now(),
    };
    let root = Seat::new(turn.provider, turn.model.clone(), turn.provider);
    let rule = plan(&picker, &root, level, &request).await;
    match rule.pattern {
        Pattern::Single => single(turn, job, &picker, &root, &rule).await,
        Pattern::Cascade => cascade(turn, job, &picker, &root, &rule, &request).await,
        Pattern::Critique => critique(turn, job, &picker, &root, &rule, &request).await,
    }
}

/// The plan `level` makes for `request`, rated by the `fast` slot's model, else by `root`; the root model alone when the rating cannot be had or read.
async fn plan(picker: &SessionPicker, root: &Seat, level: Level, request: &str) -> Rule {
    let rater = match picker.slot(slots::FAST).await {
        Ok(Some((provider, id, _))) => Seat::new(provider, id, root.provider),
        _ => root.clone(),
    };
    let Ok(model) = asker(picker, &rater).await else {
        return Rule::single_root();
    };
    let asked = omc_agent::ask_once(
        model.as_ref(),
        rater.effort(Effort::Low),
        replies::PLANNER,
        format!("<request>\n{}\n</request>", request.trim()),
    );
    let scores = match tokio::time::timeout(PLAN_WAIT, asked).await {
        Ok(Ok(text)) => replies::planned(&text),
        _ => None,
    };
    scores
        .zip(policy::shipped().ok())
        .and_then(|(scores, policy)| policy.choose(level, &scores).cloned())
        .unwrap_or_else(Rule::single_root)
}

/// The model `role` resolves to: the conversation's own for the root, the `routine` slot's for the cheap model, the `review` slot's for a judge or critic, each falling back to `root` when the slot sets none or its model cannot be used.
async fn seat(picker: &SessionPicker, root: &Seat, role: Role) -> Seat {
    let slot = match role {
        Role::Root => return root.clone(),
        Role::Cheap => slots::ROUTINE,
        Role::Judge | Role::Critic => slots::REVIEW,
    };
    match picker.slot(slot).await {
        Ok(Some((provider, id, _))) => Seat::new(provider, id, root.provider),
        _ => root.clone(),
    }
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

/// Runs `job` as one leg on the model of `seat`, from `turn` as it stands, thinking at `effort` when one is given; a leg that runs past [`TURN_WAIT`] fails.
async fn leg(turn: &Turn, seat: &Seat, job: Job, effort: Option<Effort>) -> Ended {
    let mut leg = turn.clone();
    leg.provider = seat.provider;
    leg.model.clone_from(&seat.id);
    leg.leg.effort = effort;
    match tokio::time::timeout(TURN_WAIT, leg.run_alone(job)).await {
        Ok(ended) => ended,
        Err(_) => Ended::Failed(format!(
            "{} took longer than {} minutes",
            seat.name,
            TURN_WAIT.as_secs() / 60
        )),
    }
}

/// Runs `job` as the leg keyed `key` of `board` on the model of `seat`, from `turn` as it stands, thinking at `effort` when one is given, telling the client the leg as it goes.
///
/// When the model declines to answer, the turn goes on from where it stood, kept prompt and finished steps included, on the `review` slot's model at high effort when another provider than `seat`'s serves it, told to the client as a leg of the same role after this one; without such a model the refusal ends the leg as it would without fusion.
async fn play(
    turn: &Turn,
    picker: &SessionPicker,
    board: &mut Board,
    key: usize,
    seat: &Seat,
    job: Job,
    effort: Option<Effort>,
) -> Ended {
    board.set(key, "running", None);
    let ended = leg(turn, seat, job, effort).await;
    board.set(key, settled(&ended), None);
    let Ended::Unanswered(reason, history) = ended else {
        return ended;
    };
    let rescuer = if refused(&reason) {
        rescuer(picker, seat).await
    } else {
        None
    };
    let Some(rescuer) = rescuer else {
        return Ended::Unanswered(reason, history);
    };
    let added = board.add_fallback(key, &rescuer);
    let mut next = turn.clone();
    next.history = history;
    let rescued = leg(&next, &rescuer, Job::Resume, rescuer.effort(Effort::High)).await;
    board.set(added, settled(&rescued), Some(FALLBACK_NOTE.to_owned()));
    rescued
}

/// Whether a leg that failed for `reason` failed because its model declined to answer.
fn refused(reason: &str) -> bool {
    reason.contains(omc_providers::REFUSAL)
}

/// The model that plays a leg again after the model of `seat` declined to answer: the `review` slot's, when it sets one that another provider than `seat`'s serves; nothing otherwise.
async fn rescuer(picker: &SessionPicker, seat: &Seat) -> Option<Seat> {
    match picker.slot(slots::REVIEW).await {
        Ok(Some((provider, id, _))) if provider != seat.provider => {
            Some(Seat::new(provider, id, picker.provider))
        }
        _ => None,
    }
}

/// Runs the turn on the drafter of `rule` alone, telling the client the leg as it goes; the conversation's own model keeps its effort, another drafts at medium effort.
async fn single(turn: Turn, job: Job, picker: &SessionPicker, root: &Seat, rule: &Rule) -> Ended {
    let solver = seat(picker, root, rule.drafter).await;
    let mut board = Board::new(turn.shared.clone(), Pattern::Single, &[("solver", &solver)]);
    let effort = (solver != *root)
        .then(|| solver.effort(Effort::Medium))
        .flatten();
    play(&turn, picker, &mut board, 0, &solver, job, effort).await
}

/// Runs a cascade: the cheap drafter answers, the judge scores it, and the repairer goes on in the same turn when the score is below [`ACCEPTED`].
async fn cascade(
    turn: Turn,
    job: Job,
    picker: &SessionPicker,
    root: &Seat,
    rule: &Rule,
    request: &str,
) -> Ended {
    let drafter = seat(picker, root, rule.drafter).await;
    let judge = seat(picker, root, rule.judge.unwrap_or(Role::Judge)).await;
    let repairer = seat(picker, root, rule.repairer.unwrap_or(Role::Root)).await;
    let mut board = Board::new(
        turn.shared.clone(),
        Pattern::Cascade,
        &[
            ("drafter", &drafter),
            ("judge", &judge),
            ("repairer", &repairer),
        ],
    );
    let start = turn.history.len();
    let effort = drafter.effort(Effort::Medium);
    let drafted = play(&turn, picker, &mut board, 0, &drafter, job, effort).await;
    let Ended::Done(history) = drafted else {
        board.skip_rest(1);
        return drafted;
    };
    board.set(1, "running", None);
    let material = material(&turn, request, &history[start..]).await;
    let verdict = review(picker, &judge, replies::JUDGE, material, replies::judged).await;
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
    let effort = repairer.effort(Effort::High);
    play(&next, picker, &mut board, 2, &repairer, notice, effort).await
}

/// Runs a critique: the drafter answers, the critics look for issues side by side, and the drafter revises once in the same turn when any reports a blocking one.
async fn critique(
    turn: Turn,
    job: Job,
    picker: &SessionPicker,
    root: &Seat,
    rule: &Rule,
    request: &str,
) -> Ended {
    let drafter = seat(picker, root, rule.drafter).await;
    let critics = critics(picker, root, &rule.critics).await;
    let mut legs: Vec<(&str, &Seat)> = vec![("drafter", &drafter)];
    legs.extend(critics.iter().map(|critic| ("critic", critic)));
    legs.push(("repairer", &drafter));
    let mut board = Board::new(turn.shared.clone(), Pattern::Critique, &legs);
    let revising = legs.len() - 1;
    let start = turn.history.len();
    let effort = drafter.effort(Effort::Medium);
    let drafted = play(&turn, picker, &mut board, 0, &drafter, job, effort).await;
    let Ended::Done(history) = drafted else {
        board.skip_rest(1);
        return drafted;
    };
    for at in 1..revising {
        board.set(at, "running", None);
    }
    let material = material(&turn, request, &history[start..]).await;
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
    let effort = drafter.effort(Effort::High);
    play(
        &next, picker, &mut board, revising, &drafter, notice, effort,
    )
    .await
}

/// The models `roles` resolve to as critics, each once, those of another provider than the root's first, at most as many as `roles`.
async fn critics(picker: &SessionPicker, root: &Seat, roles: &[Role]) -> Vec<Seat> {
    let mut found: Vec<Seat> = Vec::new();
    for role in roles {
        let critic = seat(picker, root, *role).await;
        if !found.contains(&critic) {
            found.push(critic);
        }
    }
    found.sort_by_key(|critic| critic.provider == root.provider);
    found.truncate(roles.len().max(1));
    found
}

/// Asks the model of `seat`, without tools and at high effort, with `system` about `material`, and reads its reply with `read`, within [`REVIEW_WAIT`].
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
    let asked = omc_agent::ask_once(model.as_ref(), seat.effort(Effort::High), system, material);
    match tokio::time::timeout(REVIEW_WAIT, asked).await {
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
        return "(no commands were run in this turn)".to_owned();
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
        return "(no files were changed)".to_owned();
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
