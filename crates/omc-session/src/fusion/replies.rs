//! What the planner, the judge and the critics are told, and how their replies are read.
//!
//! Each is asked for a small JSON object. Models wrap such objects in prose or code fences, write numbers as strings or fractions, and sometimes answer with something else entirely, so the object is looked for anywhere in the reply and read leniently; a reply that still cannot be read gives nothing, and the caller falls back.

use serde_json::Value;

use super::policy::{HIGHEST, LOWEST, Need, Scores};

/// What the planner is told it does.
pub(crate) const PLANNER: &str = "You plan how a coding agent answers a request. You are given \
the id of the plan the previous request was answered with, the last few requests of the \
conversation, oldest first, the agent's last answer, and the request to plan. Rate how hard the \
request is in each capability, from 1 to 5: reasoning (design, tradeoffs, proofs, thinking a \
problem through), code_generation (writing or changing code), debugging (finding why something \
fails), tool_use (searches, commands and edits across the project). Rate difficulty, not how \
much of the request the capability is: 1 none needed; 2 simple; 3 ordinary work a competent \
engineer does without trouble, which is most requests; 4 hard; 5 only what most engineers \
would struggle with, such as a subtle concurrency or distributed-systems bug, a proof, a novel \
algorithm or a design whose mistakes are costly and hard to see. Planning or talking through \
how to build an ordinary feature, a refactor, a rewrite of a job or a schema change is \
reasoning 3, however much of the request it is, and so is a request to discuss before \
building. A question about the code needs little code_generation; a one-line fix needs little \
of anything. Read the request against the recent requests and the \
last answer, never alone: a short message is usually part of the task before it. A follow-up \
such as \"go on\", \"also do X\" or \"show me the results\", a question about the last answer \
such as \"why not Y?\", and a complaint or correction such as \"that is wrong\" or \"why did \
you do that?\" all go on with the same task and need what that task needs; a complaint about \
the agent's work asks for that work to be redone, so rate it at least as high as the work. \
Rate low only what any model could answer from the conversation alone, without tools. Say \
whether the request starts a different task from the previous requests with shift: true only \
for a new, unrelated task, false when it goes on with, asks about or reacts to the same one or \
there were none. Reply with only a JSON object and nothing else, for example \
{\"reasoning\":2,\"code_generation\":4,\"debugging\":1,\"tool_use\":3,\"shift\":false}.";

/// What the judge of a cascade is told it does.
pub(crate) const JUDGE: &str = "You judge the work a coding agent did in one turn against what \
the user asked. You are given the request, the diff of the files the turn changed, the last \
commands the agent ran with the end of their output, and the agent's final answer. Score it: 5 \
complete and correct; 4 correct with trivial gaps; 3 acceptable, minor issues only; 2 a real \
bug, a missing part of the request or broken behaviour; 1 wrong or not done. Weigh the \
commands as evidence: when the work could have been checked (built, tested or run) and was not, \
score one lower than you otherwise would; when a check failed and the answer neither fixes nor \
explains it, score at most 2; when the checks that matter pass and the diff does what was \
asked, accept it with 3 or more. Hold the work to every explicit requirement of the request, to \
the letter: a count, a name, a path, a format, a limit. When the answer itself says a \
requirement was skipped, worked around, met only in spirit, or met by a margin so thin that it \
may not hold when run again, score at most 2 and name the requirement. Ignore style and naming. \
Reply with only a JSON object and nothing else: \
{\"score\":<1-5>,\"reasons\":[\"short reason\", ...]}.";

/// What a critic of a critique is told it does.
pub(crate) const CRITIC: &str = "You review the work a coding agent did in one turn, read-only. \
You are given the user's request, the diff of the files the turn changed, the last commands the \
agent ran with the end of their output, and the agent's final answer. Report only real issues: \
blocking ones (a bug, wrong behaviour, a missing part of the request, a broken test or build, a \
check among the commands that failed and was left failing, a security hole, an answer that is \
wrong) and non-blocking ones (minor but real correctness or robustness concerns, such as work \
that was never checked). Cite the failing command when you report one. Never report style, \
naming, formatting, comments or taste. Reply with only a JSON object and nothing else: \
{\"blocking\":[\"issue\", ...],\"non_blocking\":[\"issue\", ...]}; use empty lists when there is \
nothing to report.";

/// The planner's reading of a request: what it needs, and whether it starts another task.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Rating {
    /// What the request needs of a model.
    pub(crate) scores: Scores,
    /// Whether the request starts a different task from the ones before it.
    pub(crate) shift: bool,
}

/// The judge's verdict on a draft.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Judged {
    /// The score, from [`LOWEST`] to [`HIGHEST`].
    pub(crate) score: u8,
    /// Why, in short.
    pub(crate) reasons: Vec<String>,
}

/// A critic's findings on a draft.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Critique {
    /// The issues that must be fixed.
    pub(crate) blocking: Vec<String>,
    /// The issues worth knowing that need not hold the answer back.
    pub(crate) non_blocking: Vec<String>,
}

/// The first JSON object in `text` that parses, looked for from each `{` to each later `}`, widest first.
fn object(text: &str) -> Option<serde_json::Map<String, Value>> {
    let opens = text.match_indices('{').map(|(at, _)| at);
    let closes: Vec<usize> = text.match_indices('}').map(|(at, _)| at).collect();
    for open in opens {
        for close in closes.iter().rev().filter(|close| **close > open) {
            if let Ok(Value::Object(found)) = serde_json::from_str(&text[open..=*close]) {
                return Some(found);
            }
        }
    }
    None
}

/// The score `value` holds, as a number or a string of one, rounded and held between [`LOWEST`] and [`HIGHEST`]; nothing when it holds no number.
fn score(value: &Value) -> Option<u8> {
    let number = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().split('/').next()?.trim().parse().ok()?,
        _ => return None,
    };
    if !number.is_finite() {
        return None;
    }
    let rounded = number.round().clamp(f64::from(LOWEST), f64::from(HIGHEST));
    u8::try_from(rounded as i64).ok()
}

/// The texts `value` lists, or the one text it is; empty for anything else.
fn texts(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.trim().to_owned()),
                Value::Null => None,
                other => Some(other.to_string()),
            })
            .filter(|text| !text.is_empty())
            .collect(),
        Some(Value::String(text)) if !text.trim().is_empty() => vec![text.trim().to_owned()],
        _ => Vec::new(),
    }
}

/// The scores the planner's reply `text` gives every need; nothing when one is missing or the reply holds no object.
#[cfg(test)]
pub(crate) fn planned(text: &str) -> Option<Scores> {
    rated(text).map(|rating| rating.scores)
}

/// The rating the planner's reply `text` gives: a score for every need and whether the task shifted, read as `true`, `"true"`, `"yes"` or a nonzero number, and as no shift when it is missing; nothing when a score is missing or the reply holds no object.
pub(crate) fn rated(text: &str) -> Option<Rating> {
    let found = object(text)?;
    let of = |need: Need| found.get(need.key()).and_then(score);
    let shift = match found.get("shift") {
        Some(Value::Bool(shift)) => *shift,
        Some(Value::String(text)) => {
            matches!(text.trim().to_ascii_lowercase().as_str(), "true" | "yes")
        }
        Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0),
        _ => false,
    };
    Some(Rating {
        scores: Scores {
            reasoning: of(Need::Reasoning)?,
            code_generation: of(Need::CodeGeneration)?,
            debugging: of(Need::Debugging)?,
            tool_use: of(Need::ToolUse)?,
        },
        shift,
    })
}

/// The verdict the judge's reply `text` gives; nothing when it holds no score.
pub(crate) fn judged(text: &str) -> Option<Judged> {
    let found = object(text)?;
    Some(Judged {
        score: found.get("score").and_then(score)?,
        reasons: texts(found.get("reasons").or_else(|| found.get("reason"))),
    })
}

/// The findings a critic's reply `text` gives; nothing when it holds no object naming either list.
pub(crate) fn critiqued(text: &str) -> Option<Critique> {
    let found = object(text)?;
    if !found.contains_key("blocking") && !found.contains_key("non_blocking") {
        return None;
    }
    Some(Critique {
        blocking: texts(found.get("blocking")),
        non_blocking: texts(found.get("non_blocking")),
    })
}
