//! How good the turns were: each turn judged by what became of it, accepted when it answered
//! and the reader neither corrected it, took it back, ran it again nor rated it bad; and the
//! same counted by crab's version, by model, by mode and by project, with the kinds of failure
//! and the latest turns that went wrong, to see what is good and what is bad and whether a
//! change made it better.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::insights::Conversation;
use crate::span::Span;

/// How many of the latest turns that went wrong a report names.
const BAD_TURNS: usize = 25;

/// How many characters of a prompt a bad turn quotes.
const QUOTED: usize = 160;

/// The outcomes that say the reader did not want a turn's result.
const REJECTED: [&str; 5] = ["corrected", "undone", "restored", "retried", "rated_bad"];

/// How good the turns were, in all and by what ran them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Quality {
    /// The turns judged.
    pub turns: Counts,
    /// The same by crab's version, by model, by mode, by effort and by project, the most turns first in each.
    pub groups: Vec<Group>,
    /// How many turns went wrong in each way, the most first.
    pub failure_classes: Vec<ClassTally>,
    /// The latest turns that went wrong, the latest first.
    pub bad_turns: Vec<BadTurn>,
}

/// The counts of a set of turns.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Counts {
    /// Turns.
    pub turns: u32,
    /// Of those, the ones the reader accepted: answered, and not corrected, taken back, run again or rated bad.
    pub accepted: u32,
    /// The ones that ended in failure.
    pub failed: u32,
    /// The ones whose next prompt corrected them.
    pub corrected: u32,
    /// The ones whose files the reader undid or put back.
    pub reverted: u32,
    /// The ones run again.
    pub retried: u32,
    /// The ones the reader rated good.
    pub rated_good: u32,
    /// The ones the reader rated bad.
    pub rated_bad: u32,
    /// Tool calls made in them.
    pub tool_calls: u32,
    /// Of those, the ones that failed.
    pub failed_tools: u32,
    /// What they cost at list prices, in US dollars.
    pub cost_usd: f64,
    /// How long they took, in milliseconds.
    pub millis: u64,
}

/// The counts of the turns that share one value of what ran them.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Group {
    /// What they share: `version`, `model`, `mode`, `effort` or `project`.
    pub dimension: String,
    /// The value they share.
    pub value: String,
    /// Their counts.
    pub counts: Counts,
}

/// How many turns went wrong in one way.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassTally {
    /// The way: `looped`, `tests_failing`, `edit_failures`, `context_overflow`, `provider_error`, `output_limit`, `turn_error`, `stopped_by_reader`, `signed_out`, `corrected`, `reverted` or `rated_bad`.
    pub class: String,
    /// How many turns.
    pub turns: u32,
    /// In how many conversations.
    pub sessions: u32,
}

/// A turn that went wrong.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BadTurn {
    /// The conversation it was in.
    pub session: u64,
    /// What the conversation is called.
    pub title: String,
    /// The turn's id.
    pub turn: String,
    /// The start of its prompt.
    pub prompt: String,
    /// Why it counts as bad: its failure class, or what the reader did to it.
    pub why: Vec<String>,
    /// What the reader said of it, when they rated it.
    pub note: Option<String>,
    /// What the reader wrote next when it corrected the turn.
    #[serde(default)]
    pub correction: Option<String>,
    /// What the agent last wrote in the turn: its answer.
    #[serde(default)]
    pub reply: Option<String>,
    /// When it ended, in milliseconds since the Unix epoch.
    pub ended: u64,
    /// What it cost, in US dollars.
    pub cost_usd: f64,
}

impl Counts {
    /// Counts one turn, accepted or not, from its span, with the outcomes the reader gave it.
    fn add(&mut self, turn: &Span, accepted: bool, outcomes: &HashSet<&str>) {
        self.turns += 1;
        self.accepted += u32::from(accepted);
        self.failed += u32::from(turn.failed());
        self.corrected += u32::from(outcomes.contains("corrected"));
        self.reverted += u32::from(outcomes.contains("undone") || outcomes.contains("restored"));
        self.retried += u32::from(outcomes.contains("retried"));
        self.rated_good += u32::from(outcomes.contains("rated_good"));
        self.rated_bad += u32::from(outcomes.contains("rated_bad"));
        self.tool_calls += turn.number("crab.turn.tools").unwrap_or_default() as u32;
        self.failed_tools += turn.number("crab.turn.failed_tools").unwrap_or_default() as u32;
        self.cost_usd += turn.amount("crab.cost.usd").unwrap_or_default();
        self.millis += turn.millis();
    }
}

/// The last folder of `path`, which names a project well enough to tell them apart.
fn project_name(path: &str) -> String {
    path.trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(path)
        .to_owned()
}

/// Judges every turn of `conversations`.
pub fn judge(conversations: &[Conversation<'_>]) -> Quality {
    let mut quality = Quality::default();
    let mut groups: BTreeMap<(&'static str, String), Counts> = BTreeMap::new();
    let mut classes: BTreeMap<String, (u32, HashSet<u64>)> = BTreeMap::new();
    let mut bad: Vec<BadTurn> = Vec::new();
    for conversation in conversations {
        let mut outcomes: HashMap<&str, HashSet<&str>> = HashMap::new();
        let mut notes: HashMap<&str, &str> = HashMap::new();
        let mut corrections: HashMap<&str, &str> = HashMap::new();
        let mut replies: HashMap<&str, &str> = HashMap::new();
        for span in conversation.spans {
            if span.operation() == "turn_outcome"
                && let (Some(turn), Some(what)) =
                    (span.text("crab.turn.id"), span.text("crab.outcome"))
            {
                outcomes.entry(turn).or_default().insert(what);
                if let Some(note) = span.text("crab.feedback.note") {
                    notes.insert(turn, note);
                }
                if let Some(said) = span.text("crab.correction.text") {
                    corrections.insert(turn, said);
                }
            }
            if span.operation() == "chat"
                && let Some(text) = span.text("crab.reply.text")
            {
                replies.insert(span.trace_id.as_str(), text);
            }
        }
        let none = HashSet::new();
        for turn in conversation
            .spans
            .iter()
            .filter(|span| span.operation() == "invoke_agent")
        {
            let id = turn.text("crab.turn.id").unwrap_or_default();
            let given = outcomes.get(id).unwrap_or(&none);
            let answered = turn.text("crab.turn.outcome") == Some("done");
            let rejected: Vec<&str> = REJECTED
                .iter()
                .copied()
                .filter(|what| given.contains(what))
                .collect();
            let accepted = answered && rejected.is_empty();
            quality.turns.add(turn, accepted, given);
            for (dimension, key) in [
                ("version", "crab.version"),
                ("model", "gen_ai.request.model"),
                ("mode", "crab.mode"),
                ("effort", "crab.effort"),
                ("project", "crab.project"),
            ] {
                let value = match turn.text(key) {
                    Some(value) if dimension == "project" => project_name(value),
                    Some(value) => value.to_owned(),
                    None => continue,
                };
                groups
                    .entry((dimension, value))
                    .or_default()
                    .add(turn, accepted, given);
            }
            let mut why: Vec<String> = Vec::new();
            if let Some(class) = turn.text("crab.turn.failure_class") {
                why.push(class.to_owned());
            }
            for what in &rejected {
                let class = match *what {
                    "undone" | "restored" => "reverted",
                    other => other,
                };
                if !why.iter().any(|held| held == class) {
                    why.push(class.to_owned());
                }
            }
            for class in &why {
                let entry = classes.entry(class.clone()).or_default();
                entry.0 += 1;
                entry.1.insert(conversation.number);
            }
            if !why.is_empty() {
                bad.push(BadTurn {
                    session: conversation.number,
                    title: conversation.title.to_owned(),
                    turn: id.to_owned(),
                    prompt: turn
                        .text("crab.prompt.text")
                        .unwrap_or_default()
                        .chars()
                        .take(QUOTED)
                        .collect(),
                    why,
                    note: notes.get(id).map(|note| (*note).to_owned()),
                    correction: corrections.get(id).map(|said| (*said).to_owned()),
                    reply: replies
                        .get(turn.trace_id.as_str())
                        .map(|text| (*text).to_owned()),
                    ended: turn.end_time_unix_nano / 1_000_000,
                    cost_usd: turn.amount("crab.cost.usd").unwrap_or_default(),
                });
            }
        }
    }
    let mut groups: Vec<Group> = groups
        .into_iter()
        .map(|((dimension, value), counts)| Group {
            dimension: dimension.to_owned(),
            value,
            counts,
        })
        .collect();
    groups.sort_by(|a, b| {
        a.dimension
            .cmp(&b.dimension)
            .then(b.counts.turns.cmp(&a.counts.turns))
    });
    quality.groups = groups;
    let mut classes: Vec<ClassTally> = classes
        .into_iter()
        .map(|(class, (turns, sessions))| ClassTally {
            class,
            turns,
            sessions: sessions.len() as u32,
        })
        .collect();
    classes.sort_by_key(|class| std::cmp::Reverse(class.turns));
    quality.failure_classes = classes;
    bad.sort_by_key(|turn| std::cmp::Reverse(turn.ended));
    bad.truncate(BAD_TURNS);
    quality.bad_turns = bad;
    quality
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, Value, json};

    use super::*;
    use crate::span::Status;

    /// A span of `operation` with `pairs` as attributes, failed when `failed`.
    fn span(operation: &str, pairs: &[(&str, Value)], failed: bool) -> Span {
        let mut attributes = Map::new();
        attributes.insert("gen_ai.operation.name".into(), json!(operation));
        for (key, value) in pairs {
            attributes.insert((*key).into(), value.clone());
        }
        Span {
            name: operation.into(),
            end_time_unix_nano: 2_000_000_000,
            status: if failed { Status::Error } else { Status::Ok },
            attributes,
            ..Span::default()
        }
    }

    /// A turn `id` that ended as `outcome`, run by crab `version` with `model`.
    fn turn(id: &str, outcome: &str, version: &str, model: &str, class: Option<&str>) -> Span {
        let mut pairs = vec![
            ("crab.turn.id", json!(id)),
            ("crab.turn.outcome", json!(outcome)),
            ("crab.version", json!(version)),
            ("gen_ai.request.model", json!(model)),
            ("crab.project", json!("/work/app")),
            ("crab.turn.tools", json!(4)),
            ("crab.cost.usd", json!(0.5)),
            ("crab.prompt.text", json!(format!("do {id}"))),
        ];
        if let Some(class) = class {
            pairs.push(("crab.turn.failure_class", json!(class)));
        }
        span("invoke_agent", &pairs, outcome == "failed")
    }

    /// What the reader did to turn `id`.
    fn outcome(id: &str, what: &str) -> Span {
        span(
            "turn_outcome",
            &[("crab.turn.id", json!(id)), ("crab.outcome", json!(what))],
            false,
        )
    }

    /// Turns are accepted only when they answered and the reader did not push back; the counts
    /// split by version and model, failure kinds are tallied and bad turns are named.
    #[test]
    fn judges_turns() {
        let spans = vec![
            turn("t1", "done", "0.1.11", "sonnet", None),
            turn("t2", "done", "0.1.11", "sonnet", None),
            outcome("t2", "corrected"),
            turn("t3", "failed", "0.1.12", "opus", Some("provider_error")),
            turn("t4", "done", "0.1.12", "opus", Some("tests_failing")),
            outcome("t4", "undone"),
            turn("t5", "done", "0.1.12", "opus", None),
            outcome("t5", "rated_good"),
        ];
        let conversations = [Conversation {
            number: 1,
            title: "One",
            spans: &spans,
        }];
        let quality = judge(&conversations);
        assert_eq!(quality.turns.turns, 5);
        assert_eq!(quality.turns.accepted, 2);
        assert_eq!(
            (
                quality.turns.corrected,
                quality.turns.reverted,
                quality.turns.rated_good
            ),
            (1, 1, 1)
        );
        assert_eq!(quality.turns.tool_calls, 20);
        let version = |value: &str| {
            quality
                .groups
                .iter()
                .find(|group| group.dimension == "version" && group.value == value)
                .map(|group| (group.counts.turns, group.counts.accepted))
        };
        assert_eq!(version("0.1.11"), Some((2, 1)));
        assert_eq!(version("0.1.12"), Some((3, 1)));
        assert!(
            quality
                .groups
                .iter()
                .any(|group| group.dimension == "project" && group.value == "app")
        );
        let class = |name: &str| {
            quality
                .failure_classes
                .iter()
                .find(|class| class.class == name)
                .map(|class| class.turns)
        };
        assert_eq!(class("corrected"), Some(1));
        assert_eq!(class("tests_failing"), Some(1));
        assert_eq!(class("reverted"), Some(1));
        assert_eq!(quality.bad_turns.len(), 3);
        let t4 = quality
            .bad_turns
            .iter()
            .find(|turn| turn.turn == "t4")
            .unwrap();
        assert_eq!(t4.why, vec!["tests_failing", "reverted"]);
    }
}
