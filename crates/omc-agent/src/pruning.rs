//! Pruning: leaving tool outputs the model no longer needs out of its context, without asking a model for anything.
//!
//! A pruning never deletes messages. It appends a [`Pruning`] to the history that names the outputs to leave out; from then on the model is given a short note in place of each, which says how to read it again with `recall`. Two kinds of output are left out, when a reduction is made:
//!
//! - **Out-of-date reads:** every read a later read of the same file covers, and every read of a file a later `edit` or `write` changed: see [`staleness`].
//! - **Old outputs:** large tool outputs older than the most recent ones.
//!
//! A pruning also leaves out the images of every tool result and prompt but the most recent ones, whose text stays with a note where the images were.

use std::collections::HashSet;

use omc_providers::{Elided, Elision, ImagesDropped, Message, Pruning, ToolResult};

use crate::compaction::{elision_note, elisions, hidden, live, result_tokens};
use crate::staleness;

/// How many of the most recent images a reduction keeps in what the model is given; the images before them are left out.
const KEEP_IMAGES: usize = 3;

/// About how many tokens of the most recent tool outputs are never left out as old; a fifth of the trigger of a reduction at the most.
const PROTECT_TOKENS: u64 = 40_000;

/// The fewest tokens an old output must take to be left out.
const MIN_OUTPUT_TOKENS: u64 = 50;

/// The tools whose outputs are never left out as old: instructions, notes and the plan the model works from.
pub(crate) const KEPT_TOOLS: [&str; 4] =
    ["skill", "context_notes", "todo", crate::plans::EXIT_PLAN];

/// One tool output in the history that may be left out.
struct Candidate<'h> {
    /// The position of the tool results it is one of.
    at: usize,
    /// The output.
    result: &'h ToolResult,
}

impl Candidate<'_> {
    /// About how many tokens leaving the output out for `reason` saves; none when its note is no shorter than it.
    fn savings(&self, reason: Elision) -> u64 {
        let note = (elision_note(self.result, reason).len() as u64).div_ceil(4);
        result_tokens(self.result).saturating_sub(note)
    }

    /// The record that leaves the output out for `reason`.
    fn elide(&self, reason: Elision) -> Elided {
        Elided {
            at: self.at,
            call_id: self.result.call_id.clone(),
            reason,
        }
    }
}

/// The tool outputs among the messages the model is given in `history` that have not been left out yet, oldest first, each with the call it answers.
fn outputs(history: &[Message]) -> Vec<Candidate<'_>> {
    let elided = elisions(history);
    live(history)
        .into_iter()
        .filter_map(|at| match &history[at] {
            Message::ToolResults(results) => Some((at, results)),
            _ => None,
        })
        .flat_map(|(at, results)| results.iter().map(move |result| Candidate { at, result }))
        .filter(|candidate| {
            !elided.contains_key(&(candidate.at, candidate.result.call_id.as_str()))
        })
        .collect()
}

/// Whether the model has seen the message at `at` in `history`: a reply came after it.
pub(crate) fn seen(history: &[Message], at: usize) -> bool {
    history[at + 1..]
        .iter()
        .any(|message| matches!(message, Message::Assistant(_)))
}

/// The pruning that makes room in a context of `history` that is looked at for a reduction at `trigger` tokens when that is known: every read that is out of date, as [`staleness::out_of_date`] finds them, and every old output of at least [`MIN_OUTPUT_TOKENS`] tokens that the model has seen, outside the most recent [`protect_tokens`] of tool output and not from one of [`KEPT_TOOLS`], and the images but the most recent. A read that a later read covers is kept when that later read is itself left out as old, since leaving out both would leave no copy. Nothing when there is nothing to leave out.
pub(crate) fn prune(history: &[Message], trigger: Option<u64>) -> Option<Pruning> {
    let candidates = outputs(history);
    let out_of_date = staleness::out_of_date(history);
    let protect = protect_tokens(trigger);
    let mut protected = 0;
    let mut elided: Vec<Elided> = Vec::new();
    let mut old: HashSet<(usize, &str)> = HashSet::new();
    for candidate in candidates.iter().rev() {
        let id = (candidate.at, candidate.result.call_id.as_str());
        let tokens = result_tokens(candidate.result);
        let reason = match out_of_date.get(&id) {
            Some(stale) if stale.by.is_some_and(|by| old.contains(&by)) => continue,
            Some(stale) => stale.reason,
            None if protected < protect
                || !seen(history, candidate.at)
                || KEPT_TOOLS.contains(&candidate.result.name.as_str()) =>
            {
                protected += tokens;
                continue;
            }
            None if tokens < MIN_OUTPUT_TOKENS => continue,
            None => Elision::Old,
        };
        if candidate.savings(reason) > 0 {
            if reason == Elision::Old {
                old.insert(id);
            }
            elided.push(candidate.elide(reason));
        }
    }
    elided.sort_by_key(|elided| elided.at);
    let mut images = old_images(history);
    images.retain(|dropped| {
        !elided
            .iter()
            .any(|elided| elided.at == dropped.at && elided.call_id == dropped.call_id)
    });
    (!elided.is_empty() || !images.is_empty()).then_some(Pruning {
        elided,
        images,
        ..Pruning::default()
    })
}

/// The images in the messages the model is given in `history` that a reduction leaves out: every tool result's and prompt's images that are not left out already, except those of the most recent ones that hold [`KEEP_IMAGES`] images between them, so that a conversation that took many screenshots does not carry them all into every later request.
fn old_images(history: &[Message]) -> Vec<ImagesDropped> {
    let hidden = hidden(history);
    let mut kept = 0usize;
    let mut dropped = Vec::new();
    for at in live(history).into_iter().rev() {
        let held: Vec<(&str, usize)> = match &history[at] {
            Message::ToolResults(results) => results
                .iter()
                .rev()
                .map(|result| (result.call_id.as_str(), result.images.len()))
                .collect(),
            Message::Images(images) => vec![("", images.len())],
            _ => continue,
        };
        for (call_id, count) in held {
            let id = (at, call_id);
            if count == 0 || hidden.elided.contains_key(&id) || hidden.images.contains(&id) {
                continue;
            }
            if kept >= KEEP_IMAGES {
                dropped.push(ImagesDropped {
                    at,
                    call_id: call_id.to_owned(),
                });
            } else {
                kept += count;
            }
        }
    }
    dropped.reverse();
    dropped
}

/// About how many tokens of the most recent tool outputs a pruning of a context reduced at `trigger` tokens never leaves out as old: [`PROTECT_TOKENS`], or a fifth of the trigger when that is less.
fn protect_tokens(trigger: Option<u64>) -> u64 {
    trigger.map_or(PROTECT_TOKENS, |trigger| PROTECT_TOKENS.min(trigger / 5))
}

#[cfg(test)]
/// Tests for choosing the tool outputs to leave out.
mod tests {
    use omc_providers::{Reply, ToolCall};
    use serde_json::{Value, json};

    use super::*;
    use crate::compaction::context;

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

    /// The result of the call `id` to `name`, about `tokens` tokens long.
    fn output(id: &str, name: &str, tokens: usize) -> Message {
        Message::ToolResults(vec![ToolResult {
            call_id: id.to_owned(),
            name: name.to_owned(),
            text: "x".repeat(tokens * 4),
            is_error: false,
            images: Vec::new(),
        }])
    }

    /// A reply with text only.
    fn answer() -> Message {
        Message::Assistant(Reply {
            text: "ok".into(),
            ..Reply::default()
        })
    }

    /// A read of the same path made again leaves the first one out before the next request, while the suffix after it is small.
    #[test]
    fn a_read_made_again_is_left_out() {
        let mut history = vec![
            Message::User("go".into()),
            call("a", "read", json!({"path": "src/lib.rs"})),
            output("a", "read", 500),
            call("b", "read", json!({"path": "src/lib.rs"})),
            output("b", "read", 500),
        ];
        let pruning = prune(&history, None).expect("the first read is out of date");
        assert_eq!(
            pruning.elided,
            [Elided {
                at: 2,
                call_id: "a".into(),
                reason: Elision::Superseded
            }]
        );
        history.push(Message::Pruning(pruning));
        let Message::ToolResults(results) = &context(&history)[2] else {
            panic!("not tool results");
        };
        assert!(
            results[0].text.contains("call_id \"a\""),
            "{}",
            results[0].text
        );
        assert_eq!(prune(&history, None), None, "it is left out once");
    }

    /// Reads of other ranges of a file, and reads that failed, do not make a read out of date.
    #[test]
    fn other_ranges_and_failures_do_not_supersede() {
        let mut failed = output("c", "read", 500);
        if let Message::ToolResults(results) = &mut failed {
            results[0].is_error = true;
        }
        let history = vec![
            Message::User("go".into()),
            call("a", "read", json!({"path": "src/lib.rs"})),
            output("a", "read", 500),
            call("b", "read", json!({"path": "src/lib.rs:1-20"})),
            output("b", "read", 500),
            call("c", "read", json!({"path": "src/lib.rs"})),
            failed,
            answer(),
        ];
        assert_eq!(prune(&history, None), None);
    }

    /// A read of a range is out of date when the same range is read again, and a bare read of a code file, which may be an outline with bodies folded, when the whole text from its first line is read; reads of other ranges, and a bare read before a range, are not.
    #[test]
    fn outlines_and_ranges_supersede_only_what_they_cover() {
        let history = vec![
            Message::User("go".into()),
            call("a", "read", json!({"path": "src/lib.rs:120-180"})),
            output("a", "read", 500),
            call("b", "read", json!({"path": "src/lib.rs"})),
            output("b", "read", 500),
            call("c", "read", json!({"path": "src/lib.rs:1-"})),
            output("c", "read", 500),
            call("d", "read", json!({"path": "src/lib.rs:120-180"})),
            output("d", "read", 500),
            answer(),
        ];
        let ids: Vec<(String, Elision)> = prune(&history, None)
            .expect("the repeated and the covered reads are out of date")
            .elided
            .into_iter()
            .map(|elided| (elided.call_id, elided.reason))
            .collect();
        assert_eq!(
            ids,
            [
                ("a".to_owned(), Elision::Superseded),
                ("b".to_owned(), Elision::Covered)
            ]
        );
    }

    /// A tool result of a screenshot tool holding `count` images.
    fn pictured(id: &str, count: usize) -> Message {
        Message::ToolResults(vec![ToolResult {
            call_id: id.to_owned(),
            name: "browser_screenshot".to_owned(),
            text: "shot".to_owned(),
            is_error: false,
            images: (0..count)
                .map(|_| omc_providers::Image {
                    media_type: "image/png".into(),
                    data: "AAAA".into(),
                })
                .collect(),
        }])
    }

    /// A reduction leaves out the images of all but the most recent three, keeps their text with a note, and leaves what was left out alone the next time.
    #[test]
    fn old_images_are_left_out_but_the_last_three() {
        let mut history = vec![Message::User("go".into())];
        for n in 0..5 {
            history.push(call(&format!("c{n}"), "browser_screenshot", json!({})));
            history.push(pictured(&format!("c{n}"), 1));
        }
        history.push(answer());
        let pruning = prune(&history, None).expect("two images are old");
        assert!(pruning.elided.is_empty());
        let dropped: Vec<&str> = pruning
            .images
            .iter()
            .map(|dropped| dropped.call_id.as_str())
            .collect();
        assert_eq!(dropped, ["c0", "c1"]);
        history.push(Message::Pruning(pruning));
        let shown = context(&history);
        let images: usize = shown
            .iter()
            .map(|message| match message {
                Message::ToolResults(results) => results.iter().map(|r| r.images.len()).sum(),
                _ => 0,
            })
            .sum();
        assert_eq!(images, 3);
        let Message::ToolResults(results) = &shown[2] else {
            panic!("not tool results");
        };
        assert!(
            results[0]
                .text
                .starts_with("shot\n[1 earlier image(s) removed")
        );
        assert_eq!(prune(&history, None), None);
    }

    /// A superseded read far back goes with a reduction, even when what else would go saves little.
    #[test]
    fn a_read_far_back_waits_for_a_reduction() {
        let history = vec![
            Message::User("go".into()),
            call("a", "read", json!({"path": "a"})),
            output("a", "read", 500),
            call("b", "read", json!({"path": "a"})),
            output("b", "read", 500),
            call("c", "bash", json!({"command": "make"})),
            output("c", "bash", 9_000),
            answer(),
        ];
        let ids: Vec<String> = prune(&history, None)
            .expect("the superseded read goes with a reduction")
            .elided
            .into_iter()
            .map(|elided| elided.call_id)
            .collect();
        assert_eq!(ids, ["a"], "the bash output saves too little to go too");
    }

    /// Old outputs past the protected recent ones are left out, the recent ones, small ones and skills are kept, and nothing is left out when it saves too little.
    #[test]
    fn prunes_old_outputs_outside_the_recent_ones() {
        let mut history = vec![Message::User("go".into())];
        for (id, name, tokens) in [
            ("s", "skill", 5_000),
            ("tiny", "bash", 40),
            ("old1", "bash", 15_000),
            ("old2", "grep", 15_000),
            ("new1", "bash", 30_000),
            ("new2", "bash", 15_000),
        ] {
            history.push(call(id, name, json!({})));
            history.push(output(id, name, tokens));
        }
        history.push(answer());
        let pruning = prune(&history, None).expect("enough to save");
        let ids: Vec<&str> = pruning
            .elided
            .iter()
            .map(|elided| elided.call_id.as_str())
            .collect();
        assert_eq!(ids, ["old1", "old2"]);
        assert!(pruning.elided.iter().all(|e| e.reason == Elision::Old));
        history.push(Message::Pruning(pruning));
        assert_eq!(prune(&history, None), None, "nothing left worth pruning");
    }

    /// A tool lookup's result is left out like any old output, not kept for its size, and what stands in its place names the schemas that went and says to load them again.
    #[test]
    fn an_old_tool_lookup_is_left_out_with_a_note_that_says_to_load_again() {
        let lookup = Message::ToolResults(vec![ToolResult {
            call_id: "l".into(),
            name: "load_tools".into(),
            text: format!("<tool name=\"lsp\">\n{}\n</tool>", "x".repeat(60_000)),
            is_error: false,
            images: Vec::new(),
        }]);
        let mut history = vec![
            Message::User("go".into()),
            call("l", "load_tools", json!({"names": ["lsp"]})),
            lookup,
        ];
        for (id, tokens) in [("a", 30_000), ("b", 30_000)] {
            history.push(call(id, "bash", json!({})));
            history.push(output(id, "bash", tokens));
        }
        history.push(answer());
        let pruning = prune(&history, None).expect("enough to save");
        let lookup = pruning.elided.iter().find(|e| e.call_id == "l").unwrap();
        let Message::ToolResults(results) = &history[2] else {
            unreachable!("built as tool results");
        };
        assert_eq!(
            elision_note(&results[0], lookup.reason),
            "[The schemas of `lsp` were removed to save room; call load_tools with the same names again before using them.]"
        );
    }

    /// The outputs of the latest batch are never left out before the model has seen them, however large.
    #[test]
    fn unseen_outputs_are_kept() {
        let batch = Message::Assistant(Reply {
            tool_calls: ["b", "c"]
                .map(|id| ToolCall {
                    id: id.to_owned(),
                    name: "bash".to_owned(),
                    arguments: json!({}),
                })
                .to_vec(),
            ..Reply::default()
        });
        let Message::ToolResults(mut results) = output("b", "bash", 45_000) else {
            unreachable!("output builds tool results");
        };
        results.push(ToolResult {
            call_id: "c".into(),
            ..results[0].clone()
        });
        let history = vec![
            Message::User("go".into()),
            call("a", "bash", json!({})),
            output("a", "bash", 30_000),
            batch,
            Message::ToolResults(results),
        ];
        let ids: Vec<String> = prune(&history, None)
            .expect("enough to save")
            .elided
            .into_iter()
            .map(|elided| elided.call_id)
            .collect();
        assert_eq!(ids, ["a"]);
    }

    /// The protected tail and the least saving shrink with the trigger, so that a small trigger is not asked for more than a context of that size holds; without a trigger the fixed numbers stand.
    #[test]
    fn the_limits_scale_with_the_trigger() {
        let mut history = vec![Message::User("go".into())];
        for id in ["a", "b", "c"] {
            history.push(call(id, "bash", json!({ "command": id })));
            history.push(output(id, "bash", 3_000));
        }
        history.push(answer());
        assert_eq!(
            prune(&history, None),
            None,
            "too little for the fixed limits"
        );
        let ids: Vec<String> = prune(&history, Some(10_000))
            .expect("enough for a trigger of 10,000")
            .elided
            .into_iter()
            .map(|elided| elided.call_id)
            .collect();
        assert_eq!(ids, ["a", "b"]);
        assert_eq!(protect_tokens(Some(200_000)), 40_000);
    }

    /// A read that a later read covers goes as covered while that later read stays, with a note that says so; when the later read goes as an old output the earlier one is kept, so that one copy is left.
    #[test]
    fn a_read_is_kept_when_the_read_that_covers_it_goes() {
        let history = vec![
            Message::User("go".into()),
            call("a", "read", json!({"path": "f.rs:10-20"})),
            output("a", "read", 500),
            call("b", "read", json!({"path": "f.rs:5-30"})),
            output("b", "read", 3_000),
            call("c", "bash", json!({"command": "make"})),
            output("c", "bash", 3_000),
            answer(),
        ];
        let elided = |pruning: Option<Pruning>| -> Vec<(String, Elision)> {
            pruning
                .expect("something goes")
                .elided
                .into_iter()
                .map(|elided| (elided.call_id, elided.reason))
                .collect()
        };
        assert_eq!(
            elided(prune(&history, Some(10_000))),
            [("b".to_owned(), Elision::Old)]
        );
        assert_eq!(
            elided(prune(&history, None)),
            [("a".to_owned(), Elision::Covered)]
        );
    }

    /// A read of a file that was changed after it goes as changed, with a note that says the line numbers moved.
    #[test]
    fn a_read_before_an_edit_goes_as_changed() {
        let mut history = vec![
            Message::User("go".into()),
            call("a", "read", json!({"path": "f.rs:1-90"})),
            output("a", "read", 500),
            call(
                "e",
                "edit",
                json!({"files": [{"path": "f.rs", "tag": "1A2B", "ops": []}]}),
            ),
            output("e", "edit", 10),
            answer(),
        ];
        let pruning = prune(&history, None).expect("the read is out of date");
        assert_eq!(pruning.elided[0].reason, Elision::Changed);
        history.push(Message::Pruning(pruning));
        let Message::ToolResults(results) = &context(&history)[2] else {
            panic!("not tool results");
        };
        assert!(results[0].text.contains("changed after this read"));
        assert!(results[0].text.contains("line numbers have shifted"));
    }

    /// A screenshot of a tool result can be seen again with `recall`, and the note says so; the images of a prompt cannot, and the note says that.
    #[test]
    fn the_image_notes_say_whether_they_can_be_seen_again() {
        let image = || omc_providers::Image {
            media_type: "image/png".into(),
            data: "AAAA".into(),
        };
        let mut history = vec![Message::User("go".into())];
        history.push(Message::Images(vec![image()]));
        for n in 0..3 {
            history.push(call(&format!("c{n}"), "browser_screenshot", json!({})));
            history.push(pictured(&format!("c{n}"), 1));
        }
        history.push(Message::Images(vec![image()]));
        history.push(answer());
        history.push(call("c9", "browser_screenshot", json!({})));
        history.push(pictured("c9", 1));
        history.push(answer());
        let pruning = prune(&history, None).expect("the oldest images go");
        history.push(Message::Pruning(pruning));
        let shown = context(&history);
        let Message::User(prompt) = &shown[1] else {
            panic!("the prompt's images are not a note");
        };
        assert!(prompt.contains("cannot be shown again"), "{prompt}");
        let Message::ToolResults(results) = &shown[3] else {
            panic!("not tool results");
        };
        assert!(
            results[0].text.contains("call recall with call_id \"c0\""),
            "{}",
            results[0].text
        );
    }
}
