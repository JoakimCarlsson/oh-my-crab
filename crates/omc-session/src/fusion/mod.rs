//! Fusion: answering a prompt with several models working together inside one turn.
//!
//! With the `fusion` setting on, a planner (the `fast` slot's model, else the conversation's) first rates what the prompt needs of a model. The level's decision table in `policy.json` turns the ratings into a plan: a pattern and the role each model plays. Roles resolve through the slots: the root is the conversation's own model, the cheap model the `routine` slot's, the judge and the critics the `review` slot's, each falling back to the root.
//!
//! - Single: one model runs the turn.
//! - Cascade: the cheap model runs the turn; a tool-less judge scores the request, the diff of the turn's file changes and the final answer, and a score below [`ACCEPTED`] has the root model go on in the same turn to repair it.
//! - Critique: the drafter runs the turn; tool-less critics report blocking and non-blocking issues, and any blocking one has the drafter revise once in the same turn.
//!
//! The client is told the plan and each change of a leg with [`Event::Fusion`]. A planner that cannot be asked or read plans the root model alone; a judge or critic that fails or takes too long accepts the draft, so a review never fails a turn.

mod policy;
mod replies;
#[cfg(test)]
mod tests;

use std::sync::Arc;
use std::time::Duration;

use omc_providers::{ChatModel, Effort, Message, Provider};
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
    /// Every leg.
    legs: Vec<FusionLeg>,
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

    /// Moves leg `at` to `state`, with `note` when there is one, and tells the client.
    fn set(&mut self, at: usize, state: &str, note: Option<String>) {
        if let Some(leg) = self.legs.get_mut(at) {
            leg.state = state.to_owned();
            leg.note = note;
        }
        self.tell();
    }

    /// Moves every leg from `from` on that is still pending to skipped, telling the client once.
    fn skip_rest(&mut self, from: usize) {
        for leg in self.legs.iter_mut().skip(from) {
            if leg.state == "pending" {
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

/// Runs the turn on the drafter of `rule` alone, telling the client the leg as it goes; the conversation's own model keeps its effort, another drafts at medium effort.
async fn single(turn: Turn, job: Job, picker: &SessionPicker, root: &Seat, rule: &Rule) -> Ended {
    let solver = seat(picker, root, rule.drafter).await;
    let mut board = Board::new(turn.shared.clone(), Pattern::Single, &[("solver", &solver)]);
    board.set(0, "running", None);
    let effort = (solver != *root)
        .then(|| solver.effort(Effort::Medium))
        .flatten();
    let ended = leg(&turn, &solver, job, effort).await;
    board.set(0, settled(&ended), None);
    ended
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
    board.set(0, "running", None);
    let drafted = leg(&turn, &drafter, job, drafter.effort(Effort::Medium)).await;
    board.set(0, settled(&drafted), None);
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
    board.set(2, "running", None);
    let mut next = turn;
    next.history = history;
    let repaired = leg(
        &next,
        &repairer,
        Job::Follow(repair_notice(&judged)),
        repairer.effort(Effort::High),
    )
    .await;
    board.set(2, settled(&repaired), None);
    repaired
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
    board.set(0, "running", None);
    let drafted = leg(&turn, &drafter, job, drafter.effort(Effort::Medium)).await;
    board.set(0, settled(&drafted), None);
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
    board.set(revising, "running", None);
    let mut next = turn;
    next.history = history;
    let revised = leg(
        &next,
        &drafter,
        Job::Follow(revise_notice(&blocking)),
        drafter.effort(Effort::High),
    )
    .await;
    board.set(revising, settled(&revised), None);
    revised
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

/// What a reviewer is shown of the turn of `turn` that answered `request` with the messages `added`: the request, the diff of the files it changed and its final answer.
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
        "<request>\n{}\n</request>\n\n<diff>\n{}\n</diff>\n\n<answer>\n{answer}\n</answer>",
        request.trim(),
        diff(turn).await
    )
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
