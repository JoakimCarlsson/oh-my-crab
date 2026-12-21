//! Which `read` outputs of a history are out of date: those a later read of the same file covers, and those of a file a later `edit` or `write` changed.
//!
//! Between reductions only a read made again with the very same arguments counts, since leaving anything else out rewrites the provider's prompt cache. When a reduction runs anyway the cache is rewritten regardless, so every read that has nothing left to say is left out with it.

use std::collections::{HashMap, HashSet};

use omc_providers::{Elision, Message, ToolCall};
use omc_tools::{READ_CONTINUES, READ_LINE_CUT, READ_PAGE_CUT};

use crate::compaction::{elisions, live};
use crate::pruning::seen;

/// The lines of a file a `read` asked for, as far as one read can stand in for another.
#[derive(Debug, PartialEq)]
enum Lines {
    /// No selector: the whole text, or an outline of it when the file is code.
    Bare,
    /// These stretches, each from its first line to its last, both 1-indexed and inclusive, or to the end when there is none.
    Spans(Vec<(usize, Option<usize>)>),
    /// Something no other read stands in for: the last lines of a file, the raw text of a page, the conflicts of a file.
    Other,
}

/// What one `read` call asked for.
#[derive(Debug, PartialEq)]
struct Reading<'h> {
    /// The file or address, without its selector.
    file: &'h str,
    /// The lines of it.
    lines: Lines,
    /// The call's arguments in a form two calls compare equal in when they read the same thing.
    exact: String,
    /// Whether the read's output holds everything it asked for; a read made later covers another by its arguments only when it does.
    complete: bool,
}

impl Reading<'_> {
    /// Whether this read, made later, leaves nothing in `earlier` the model needs: it is the same read, or it is of the same file and asks for every line `earlier` did, a bare read counting as asking for the whole file only when it is the first line to the end.
    fn covers(&self, earlier: &Reading<'_>) -> bool {
        if self.file != earlier.file {
            return false;
        }
        if self.exact == earlier.exact {
            return true;
        }
        if !self.complete {
            return false;
        }
        let Lines::Spans(later) = &self.lines else {
            return false;
        };
        match &earlier.lines {
            Lines::Bare => later
                .iter()
                .any(|&(first, last)| first <= 1 && last.is_none()),
            Lines::Spans(wanted) => wanted.iter().all(|&(first, last)| {
                later.iter().any(|&(from, to)| {
                    from <= first && to.is_none_or(|to| last.is_some_and(|last| last <= to))
                })
            }),
            Lines::Other => false,
        }
    }
}

/// The read `call` makes; nothing when it is not one that names a path.
fn reading(call: &ToolCall) -> Option<Reading<'_>> {
    let path = call.arguments["path"].as_str()?;
    let exact = ["path", "offset", "limit"]
        .map(|field| call.arguments[field].to_string())
        .join("\u{0}");
    let windowed = !call.arguments["offset"].is_null() || !call.arguments["limit"].is_null();
    let (file, selector) = match path.rsplit_once(':') {
        Some((file, selector))
            if !file.is_empty() && !path.contains("://") && is_selector(selector) =>
        {
            (file, Some(selector))
        }
        _ => (path, None),
    };
    let lines = match (selector, windowed) {
        (None, false) => Lines::Bare,
        (None, true) => {
            window(&call.arguments).map_or(Lines::Other, |span| Lines::Spans(vec![span]))
        }
        (Some(selector), false) => spans(selector).map_or(Lines::Other, Lines::Spans),
        (Some(_), true) => Lines::Other,
    };
    Some(Reading {
        file,
        lines,
        exact,
        complete: true,
    })
}

/// Whether `text` could be the selector after the `:` of a path: digits, signs, commas and lowercase words such as `raw`, `full` and `conflicts`.
fn is_selector(text: &str) -> bool {
    !text.is_empty()
        && text.bytes().all(|byte| {
            byte.is_ascii_digit() || byte.is_ascii_lowercase() || b"-+, ".contains(&byte)
        })
}

/// The stretch the `offset` and `limit` arguments in `arguments` ask for.
fn window(arguments: &serde_json::Value) -> Option<(usize, Option<usize>)> {
    let number = |field: &str| match &arguments[field] {
        serde_json::Value::Null => Some(None),
        value => value.as_u64().map(|number| Some(number as usize)),
    };
    let first = number("offset")?.unwrap_or(1).max(1);
    let last = number("limit")?.map(|count| first.saturating_add(count.max(1) - 1));
    Some((first, last))
}

/// The stretches a selector such as `5-16,960-973`, `40+20` or `50` names; nothing when it names anything else, such as the last lines of a file.
fn spans(selector: &str) -> Option<Vec<(usize, Option<usize>)>> {
    selector
        .split(',')
        .map(|part| {
            let part = part.trim();
            if let Some((first, count)) = part.split_once('+') {
                let first = number(first)?;
                return Some((first, Some(first.saturating_add(number(count)? - 1))));
            }
            if let Some((first, last)) = part.split_once('-') {
                let first = number(first)?;
                if last.is_empty() {
                    return Some((first, None));
                }
                let last = number(last)?;
                return (last >= first).then_some((first, Some(last)));
            }
            Some((number(part)?, None))
        })
        .collect()
}

/// A positive decimal number made of ASCII digits only.
fn number(text: &str) -> Option<usize> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|value| *value > 0)
}

/// The files `call`, a call to `edit` or `write`, changes.
fn changed(call: &ToolCall) -> Vec<&str> {
    match call.name.as_str() {
        "write" => call.arguments["path"].as_str().into_iter().collect(),
        "edit" => call.arguments["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|section| section["path"].as_str())
            .collect(),
        _ => Vec::new(),
    }
}

/// Why a read is out of date, and the read that makes it so.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Stale<'h> {
    /// [`Elision::Superseded`] when the same read was made again, [`Elision::Covered`] when a later read of the file returned every line it did, and [`Elision::Changed`] when a later `edit` or `write` changed the file.
    pub(crate) reason: Elision,
    /// The position and call id of the later read that covers it; nothing when the file was changed.
    pub(crate) by: Option<(usize, &'h str)>,
}

/// A later read that may cover earlier ones, with the position of its tool results and the id of its call.
type Covering<'h> = (Reading<'h>, (usize, &'h str));

/// Whether the output `text` of a read holds less than the read asked for: it ends in the note that says where to go on, a line in it was cut, or it is a page of which only the start was fetched.
fn incomplete(text: &str) -> bool {
    text.contains(READ_CONTINUES)
        || text.contains(READ_LINE_CUT)
        || (text.starts_with("[url ")
            && text
                .lines()
                .next()
                .is_some_and(|header| header.contains(READ_PAGE_CUT)))
}

/// The successful `read` outputs among the messages the model is given in `history`, not left out yet and seen by the model, that are out of date: a later successful read of the same file covers them, or a later successful `edit` or `write` changed the file. Each is named by the position of its tool results and the id of its call.
///
/// A later read covers an earlier one only for the lines it returned: one whose output was cut covers nothing but the same read made again.
pub(crate) fn out_of_date(history: &[Message]) -> HashMap<(usize, &str), Stale<'_>> {
    let live = live(history);
    let elided = elisions(history);
    let calls: HashMap<&str, &ToolCall> = live
        .iter()
        .filter_map(|&at| match &history[at] {
            Message::Assistant(reply) => Some(&reply.tool_calls),
            _ => None,
        })
        .flatten()
        .filter(|call| matches!(call.name.as_str(), "read" | "edit" | "write"))
        .map(|call| (call.id.as_str(), call))
        .collect();
    let mut covering: HashMap<&str, Vec<Covering<'_>>> = HashMap::new();
    let mut rewritten: HashSet<&str> = HashSet::new();
    let mut stale = HashMap::new();
    for &at in live.iter().rev() {
        let Message::ToolResults(results) = &history[at] else {
            continue;
        };
        for result in results.iter().rev() {
            let Some(call) = calls.get(result.call_id.as_str()) else {
                continue;
            };
            if result.is_error {
                continue;
            }
            if call.name != "read" {
                rewritten.extend(changed(call));
                continue;
            }
            if elided.contains_key(&(at, result.call_id.as_str())) {
                continue;
            }
            let Some(mut read) = reading(call) else {
                continue;
            };
            read.complete = !incomplete(&result.text);
            let id = (at, result.call_id.as_str());
            let covered = covering
                .get(read.file)
                .and_then(|later| later.iter().find(|(later, _)| later.covers(&read)));
            let verdict = match covered {
                Some((later, by)) => Some(Stale {
                    reason: if later.exact == read.exact {
                        Elision::Superseded
                    } else {
                        Elision::Covered
                    },
                    by: Some(*by),
                }),
                None if rewritten.contains(read.file) => Some(Stale {
                    reason: Elision::Changed,
                    by: None,
                }),
                None => None,
            };
            match verdict {
                Some(verdict) if seen(history, at) => {
                    stale.insert(id, verdict);
                }
                _ => covering.entry(read.file).or_default().push((read, id)),
            }
        }
    }
    stale
}

#[cfg(test)]
/// Tests for finding the reads that are out of date.
mod tests {
    use omc_providers::{Reply, ToolResult};
    use serde_json::{Value, json};

    use super::*;

    /// A reply that calls `name` with `arguments` under the id `id`.
    fn call(id: &str, name: &str, arguments: Value) -> Message {
        Message::Assistant(Reply {
            tool_calls: vec![ToolCall {
                id: id.to_owned(),
                name: name.to_owned(),
                arguments,
            }],
            ..Reply::default()
        })
    }

    /// The result of the call `id` to `name`, ending in `note` when there is one.
    fn output(id: &str, name: &str, note: Option<&str>) -> Message {
        let mut text = "x".repeat(2_000);
        if let Some(note) = note {
            text.push('\n');
            text.push_str(note);
        }
        Message::ToolResults(vec![ToolResult {
            call_id: id.to_owned(),
            name: name.to_owned(),
            text,
            is_error: false,
            images: Vec::new(),
        }])
    }

    /// A conversation of the reads and changes in `steps`, each a call id, a tool and its arguments, with a final answer so that every output was seen, where the outputs of the ids in `cut` end in `note`; the ids that are out of date and why, in order.
    fn verdicts(steps: &[(&str, &str, Value)], cut: &[&str], note: &str) -> Vec<(String, Elision)> {
        let mut history = vec![Message::User("go".into())];
        for (id, name, arguments) in steps {
            history.push(call(id, name, arguments.clone()));
            history.push(output(id, name, cut.contains(id).then_some(note)));
        }
        history.push(Message::Assistant(Reply::default()));
        let mut found: Vec<(usize, String, Elision)> = out_of_date(&history)
            .into_iter()
            .map(|((at, id), stale)| (at, id.to_owned(), stale.reason))
            .collect();
        found.sort_by_key(|(at, _, _)| *at);
        found
            .into_iter()
            .map(|(_, id, reason)| (id, reason))
            .collect()
    }

    /// The ids that are out of date in the conversation of `steps`, none of whose outputs was cut.
    fn stale(steps: &[(&str, &str, Value)]) -> Vec<String> {
        verdicts(steps, &[], "")
            .into_iter()
            .map(|(id, _)| id)
            .collect()
    }

    /// A read of a range that a later read of a wider range covers is out of date, and a later read of a different or only overlapping range leaves it be.
    #[test]
    fn a_covered_range_is_out_of_date() {
        let steps = [
            ("a", "read", json!({"path": "f.rs:10-20"})),
            ("b", "read", json!({"path": "g.rs:10-20"})),
            ("c", "read", json!({"path": "f.rs:5-30"})),
            ("d", "read", json!({"path": "g.rs:15-40"})),
        ];
        assert_eq!(stale(&steps), ["a"]);
    }

    /// A read of the rest of a file covers the earlier reads of ranges inside it, and a bare read, which may be an outline, covers nothing but itself.
    #[test]
    fn open_ranges_cover_and_bare_reads_do_not() {
        let covered = [
            ("a", "read", json!({"path": "f.rs:10-20"})),
            ("b", "read", json!({"path": "f.rs:100-"})),
            ("c", "read", json!({"path": "f.rs:1-"})),
        ];
        assert_eq!(stale(&covered), ["a", "b"]);
        let outline = [
            ("a", "read", json!({"path": "f.rs:10-20"})),
            ("b", "read", json!({"path": "f.rs"})),
        ];
        assert!(stale(&outline).is_empty());
        let outlines = [
            ("a", "read", json!({"path": "f.rs"})),
            ("b", "read", json!({"path": "f.rs:1-"})),
        ];
        assert_eq!(stale(&outlines), ["a"]);
    }

    /// A read made before an `edit` or a `write` of its file is out of date; one made after it, or of another file, is not.
    #[test]
    fn a_later_change_makes_a_read_out_of_date() {
        let steps = [
            ("a", "read", json!({"path": "f.rs:1-50"})),
            ("b", "read", json!({"path": "g.rs"})),
            (
                "c",
                "edit",
                json!({"files": [{"path": "f.rs", "tag": "1A2B", "ops": []}]}),
            ),
            ("d", "read", json!({"path": "f.rs:1-50"})),
            ("e", "write", json!({"path": "g.rs", "content": "x"})),
        ];
        assert_eq!(stale(&steps), ["a", "b"]);
    }

    /// Windows given as `offset` and `limit` count as ranges, and reads of the last lines of a file are only ever the same read.
    #[test]
    fn windows_count_and_last_lines_do_not() {
        let steps = [
            (
                "a",
                "read",
                json!({"path": "f.rs", "offset": 10, "limit": 5}),
            ),
            ("b", "read", json!({"path": "f.rs:1-100"})),
            ("c", "read", json!({"path": "g.rs:-20"})),
            ("d", "read", json!({"path": "g.rs:1-"})),
        ];
        assert_eq!(stale(&steps), ["a"]);
    }

    /// A failed read or edit makes nothing out of date.
    #[test]
    fn failures_change_nothing() {
        let mut history = vec![
            Message::User("go".into()),
            call("a", "read", json!({"path": "f.rs:1-9"})),
            output("a", "read", None),
            call("b", "read", json!({"path": "f.rs:1-90"})),
            output("b", "read", None),
            Message::Assistant(Reply::default()),
        ];
        if let Message::ToolResults(results) = &mut history[4] {
            results[0].is_error = true;
        }
        assert!(out_of_date(&history).is_empty());
    }

    /// Selectors are told from file names that hold a colon.
    #[test]
    fn selectors_are_parsed() {
        let call = |path: &str| ToolCall {
            id: "a".into(),
            name: "read".into(),
            arguments: json!({"path": path}),
        };
        let spans = call("src/lib.rs:5-16,960-973");
        let read = reading(&spans).unwrap();
        assert_eq!(read.file, "src/lib.rs");
        assert_eq!(
            read.lines,
            Lines::Spans(vec![(5, Some(16)), (960, Some(973))])
        );
        assert_eq!(
            reading(&call("src/lib.rs:40+20")).unwrap().lines,
            Lines::Spans(vec![(40, Some(59))])
        );
        assert_eq!(
            reading(&call("a.rs:7")).unwrap().lines,
            Lines::Spans(vec![(7, None)])
        );
        assert_eq!(
            reading(&call("http://host:8080")).unwrap().lines,
            Lines::Bare
        );
        assert_eq!(reading(&call("page.html:raw")).unwrap().lines, Lines::Other);
        assert_eq!(reading(&call("a.rs")).unwrap().lines, Lines::Bare);
    }

    /// A later read whose output was cut at the line limit, had a line clipped, or fetched only the start of a page covers nothing but the same read made again; an outline, a bare read, covers nothing either.
    #[test]
    fn a_cut_read_covers_only_itself() {
        let steps = [
            ("a", "read", json!({"path": "f.rs:10-20"})),
            ("b", "read", json!({"path": "f.rs:1-"})),
        ];
        let continues = format!("{READ_CONTINUES}f.rs:2001]");
        let clipped = format!("7\tlong{READ_LINE_CUT}");
        for note in [continues.as_str(), clipped.as_str()] {
            assert!(verdicts(&steps, &["b"], note).is_empty(), "{note}");
        }
        assert_eq!(verdicts(&steps, &[], "").len(), 1);
        let again = [
            ("a", "read", json!({"path": "f.rs:1-"})),
            ("b", "read", json!({"path": "f.rs:1-"})),
        ];
        assert_eq!(
            verdicts(&again, &["b"], &continues),
            [("a".to_owned(), Elision::Superseded)]
        );
        let header = format!("[url https://x.test/p, text/html, {READ_PAGE_CUT}10 MB]");
        assert!(incomplete(&header));
        assert!(!incomplete("[url https://x.test/p, text/html]\n1\tx"));
    }

    /// An outline is what a bare read of a large code file returns: it covers no range read, and a bare read is covered by nothing but the same bare read or a read from the first line to the end.
    #[test]
    fn an_outline_covers_nothing() {
        let steps = [
            ("a", "read", json!({"path": "big.rs:100-140"})),
            ("b", "read", json!({"path": "big.rs"})),
        ];
        assert!(verdicts(&steps, &[], "").is_empty());
        let again = [
            ("a", "read", json!({"path": "big.rs"})),
            ("b", "read", json!({"path": "big.rs"})),
        ];
        assert_eq!(
            verdicts(&again, &[], ""),
            [("a".to_owned(), Elision::Superseded)]
        );
    }

    /// A read says why it is out of date: the same read made again, a wider read, or a change to the file; and a wider read that is itself out of date because the file changed after it covers nothing.
    #[test]
    fn the_reason_tells_how_it_is_out_of_date() {
        let steps = [
            ("a", "read", json!({"path": "f.rs:1-9"})),
            ("b", "read", json!({"path": "f.rs:1-9"})),
            ("c", "read", json!({"path": "f.rs:1-50"})),
            ("d", "read", json!({"path": "g.rs"})),
            ("e", "write", json!({"path": "g.rs", "content": "x"})),
        ];
        assert_eq!(
            verdicts(&steps, &[], ""),
            [
                ("a".to_owned(), Elision::Covered),
                ("b".to_owned(), Elision::Covered),
                ("d".to_owned(), Elision::Changed),
            ]
        );
    }

    /// Reasons saved by earlier builds still load, and the new ones are written as words.
    #[test]
    fn elision_reasons_round_trip() {
        let old: Elision = serde_json::from_str("\"superseded\"").unwrap();
        assert_eq!(old, Elision::Superseded);
        for reason in [Elision::Covered, Elision::Changed] {
            let written = serde_json::to_string(&reason).unwrap();
            assert_eq!(serde_json::from_str::<Elision>(&written).unwrap(), reason);
        }
        assert_eq!(
            serde_json::to_string(&Elision::Covered).unwrap(),
            "\"covered\""
        );
    }
}
