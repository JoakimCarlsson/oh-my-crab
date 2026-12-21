//! What a turn did, counted as its spans end, and what is written on the turn's own span when
//! it ends: how many requests and tool calls it made and how many failed, what it cost, how its
//! last test run went, and, when it went wrong, the kind of failure it was.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use crate::insights::{command_key, is_test};

/// How many times one step must fail in a turn for the turn to count as going round in circles.
pub(crate) const LOOPED: u32 = 3;

/// The counts of one turn.
#[derive(Default)]
pub(crate) struct Tally {
    /// Requests sent to models.
    requests: u32,
    /// Of those, the ones that failed.
    failed_requests: u32,
    /// Tool calls made.
    tools: u32,
    /// Of those, the ones that failed.
    failed_tools: u32,
    /// Edits that failed.
    failed_edits: u32,
    /// Calls turned down before they ran.
    refused: u32,
    /// Test runs.
    tests: u32,
    /// Whether the last test run passed, once there was one.
    last_test_passed: Option<bool>,
    /// How many times each step failed, by tool and what it worked on.
    failures: HashMap<String, u32>,
    /// What its requests cost at list prices, in US dollars.
    cost: f64,
    /// Whether any request was priced.
    priced: bool,
    /// Compactions in the turn.
    compactions: u32,
    /// Steps that made the context smaller: prunes, shakes and compactions.
    reductions: u32,
    /// How many tokens those steps took out of the context, by their own counts.
    tokens_reduced: u64,
    /// How many times the context was looked at for a reduction that was not worth its cost.
    declined: u32,
}

impl Tally {
    /// Counts a look at the context that found a reduction not worth its cost.
    pub(crate) fn decline(&mut self) {
        self.declined += 1;
    }

    /// Counts a span that ended in the turn, with `attributes`, failed when `error` names how.
    pub(crate) fn count(&mut self, attributes: &Map<String, Value>, error: Option<&str>) {
        let text = |key: &str| attributes.get(key).and_then(Value::as_str);
        match text("gen_ai.operation.name") {
            Some("chat") => {
                self.requests += 1;
                self.failed_requests += u32::from(error.is_some());
                if let Some(cost) = attributes.get("crab.cost.usd").and_then(Value::as_f64) {
                    self.cost += cost;
                    self.priced = true;
                }
            }
            Some("compact") => self.compactions += 1,
            Some("reduce") => {
                let tokens = |key: &str| attributes.get(key).and_then(Value::as_u64).unwrap_or(0);
                self.reductions += 1;
                self.tokens_reduced += tokens("crab.reduce.tokens_before")
                    .saturating_sub(tokens("crab.reduce.tokens_after"));
            }
            Some("execute_tool") => {
                let tool = text("gen_ai.tool.name").unwrap_or_default();
                let target = text("crab.tool.target").unwrap_or_default();
                self.tools += 1;
                if error == Some("refused") {
                    self.refused += 1;
                    return;
                }
                if error.is_some() {
                    self.failed_tools += 1;
                    *self.failures.entry(format!("{tool} {target}")).or_default() += 1;
                    if matches!(tool, "edit" | "write" | "ast_edit") {
                        self.failed_edits += 1;
                    }
                }
                if tool == "bash"
                    && (text("crab.tool.purpose") == Some("test") || runs_tests(target))
                {
                    self.tests += 1;
                    self.last_test_passed = Some(
                        attributes
                            .get("crab.tool.tests_passed")
                            .and_then(Value::as_bool)
                            .unwrap_or(error.is_none()),
                    );
                }
            }
            _ => {}
        }
    }

    /// The kind of failure a turn that ended as `outcome`, for `reason` when it failed, was:
    /// nothing when it answered with nothing gone wrong.
    pub(crate) fn failure_class(
        &self,
        outcome: &str,
        reason: Option<&str>,
    ) -> Option<&'static str> {
        if let Some(reason) = reason {
            let lower = reason.to_lowercase();
            return Some(
                if [
                    "context",
                    "too long",
                    "too many tokens",
                    "prompt is too long",
                ]
                .iter()
                .any(|word| lower.contains(word))
                {
                    "context_overflow"
                } else if [
                    "overloaded",
                    "rate limit",
                    "429",
                    "529",
                    "timed out",
                    "timeout",
                    "connection",
                    "unavailable",
                    "500",
                    "502",
                    "503",
                ]
                .iter()
                .any(|word| lower.contains(word))
                {
                    "provider_error"
                } else if lower.contains("output limit") || lower.contains("max_tokens") {
                    "output_limit"
                } else {
                    "turn_error"
                },
            );
        }
        match outcome {
            "cancelled" => Some("stopped_by_reader"),
            "signed_out" => Some("signed_out"),
            _ if self.failures.values().any(|times| *times >= LOOPED) => Some("looped"),
            _ if self.last_test_passed == Some(false) => Some("tests_failing"),
            _ if self.failed_edits >= 2 => Some("edit_failures"),
            _ => None,
        }
    }

    /// Writes the counts on the turn's `attributes`, with the kind of failure it was when it
    /// ended as `outcome`, for `reason` when it failed.
    pub(crate) fn settle(
        &self,
        attributes: &mut Map<String, Value>,
        outcome: &str,
        reason: Option<&str>,
    ) {
        attributes.insert("crab.turn.requests".into(), json!(self.requests));
        attributes.insert(
            "crab.turn.failed_requests".into(),
            json!(self.failed_requests),
        );
        attributes.insert("crab.turn.tools".into(), json!(self.tools));
        attributes.insert("crab.turn.failed_tools".into(), json!(self.failed_tools));
        attributes.insert("crab.turn.failed_edits".into(), json!(self.failed_edits));
        attributes.insert("crab.turn.refused".into(), json!(self.refused));
        attributes.insert("crab.turn.tests".into(), json!(self.tests));
        attributes.insert("crab.turn.compactions".into(), json!(self.compactions));
        attributes.insert("crab.turn.reductions".into(), json!(self.reductions));
        attributes.insert(
            "crab.turn.tokens_reduced".into(),
            json!(self.tokens_reduced),
        );
        attributes.insert("crab.turn.declined_reductions".into(), json!(self.declined));
        if let Some(passed) = self.last_test_passed {
            attributes.insert("crab.turn.tests_passed".into(), json!(passed));
        }
        if self.priced {
            attributes.insert("crab.cost.usd".into(), json!(self.cost));
        }
        if let Some(class) = self.failure_class(outcome, reason) {
            attributes.insert("crab.turn.failure_class".into(), json!(class));
        }
    }
}

/// Whether `prompt`, the reader's next words after a turn, says the turn got something wrong:
/// it opens by saying no, wrong, not what was asked, that something was missed, or that it
/// still does not work.
/// Whether the command line `command` runs tests: its program and first word, without the
/// folder change and variables set before it, are a test runner's, such as `cargo test`.
pub fn runs_tests(command: &str) -> bool {
    command_key(command).is_some_and(|key| is_test(&key))
}

/// Whether what a test run printed, `output`, says tests failed or could not be built, whatever
/// its exit code, which a pipe such as `cargo test | tail` hides: a failed test summary, a
/// compiler error, a count of failures above nought, or a failing package.
pub fn tests_failed_in(output: &str) -> bool {
    output.lines().any(|line| {
        let line = line.trim();
        let lower = line.to_lowercase();
        if lower.contains("test result: failed")
            || lower.starts_with("error[")
            || lower.starts_with("error: ")
            || line.starts_with("FAIL")
            || line.starts_with("--- FAIL")
        {
            return true;
        }
        let words: Vec<&str> = lower
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .collect();
        words
            .windows(2)
            .any(|pair| pair[1] == "failed" && pair[0].parse::<u64>().is_ok_and(|count| count > 0))
    })
}

pub fn is_correction(prompt: &str) -> bool {
    let start: String = prompt
        .trim()
        .chars()
        .take(80)
        .collect::<String>()
        .to_lowercase();
    const OPENINGS: [&str; 21] = [
        "no,",
        "no.",
        "no ",
        "nope",
        "wrong",
        "that's wrong",
        "thats wrong",
        "that is wrong",
        "that's not",
        "thats not",
        "this is wrong",
        "not what i",
        "you didn't",
        "you did not",
        "you forgot",
        "you skipped",
        "you missed",
        "why did you",
        "undo",
        "revert",
        "wtf",
    ];
    const ANYWHERE: [&str; 7] = [
        "still broken",
        "still doesn't",
        "still does not",
        "doesn't work",
        "does not work",
        "didn't work",
        "not working",
    ];
    start == "no"
        || OPENINGS.iter().any(|opening| start.starts_with(opening))
        || ANYWHERE.iter().any(|words| start.contains(words))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tool call's attributes.
    fn tool(tool: &str, target: &str) -> Map<String, Value> {
        let mut attributes = Map::new();
        attributes.insert("gen_ai.operation.name".into(), json!("execute_tool"));
        attributes.insert("gen_ai.tool.name".into(), json!(tool));
        attributes.insert("crab.tool.target".into(), json!(target));
        attributes
    }

    /// A turn is classed by its error first, then by going round in circles, by tests still
    /// failing at its end and by failed edits; a clean turn has no class.
    #[test]
    fn classes_failures() {
        let mut tally = Tally::default();
        tally.count(&tool("bash", "cargo test"), Some("exit_code"));
        assert_eq!(tally.failure_class("done", None), Some("tests_failing"));
        tally.count(&tool("bash", "cargo test"), None);
        assert_eq!(tally.failure_class("done", None), None);
        for _ in 0..3 {
            tally.count(&tool("edit", "src/a.rs"), Some("tool_error"));
        }
        assert_eq!(tally.failure_class("done", None), Some("looped"));
        assert_eq!(
            tally.failure_class("failed", Some("prompt is too long")),
            Some("context_overflow")
        );
        assert_eq!(
            tally.failure_class("failed", Some("529 overloaded")),
            Some("provider_error")
        );
        let mut attributes = Map::new();
        tally.settle(&mut attributes, "done", None);
        assert_eq!(attributes["crab.turn.tests"], json!(2));
        assert_eq!(attributes["crab.turn.tests_passed"], json!(true));
        assert_eq!(attributes["crab.turn.failed_edits"], json!(3));
    }

    /// Failed test runs are told from their output whatever the exit code, and passing runs
    /// that print a count of nought failures are not.
    #[test]
    fn tells_failed_test_runs() {
        assert!(tests_failed_in(
            "running 3 tests\ntest result: FAILED. 2 passed; 1 failed"
        ));
        assert!(tests_failed_in(
            "error: could not find `Cargo.toml` in `/x` or any parent"
        ));
        assert!(tests_failed_in("error[E0425]: cannot find value `x`"));
        assert!(tests_failed_in("=== 2 failed, 10 passed in 0.3s ==="));
        assert!(tests_failed_in("--- FAIL: TestX (0.00s)\nFAIL"));
        assert!(!tests_failed_in(
            "test result: ok. 5 passed; 0 failed; 0 ignored"
        ));
        assert!(!tests_failed_in("ok  \tgithub.com/x/y\t0.2s"));
        assert!(runs_tests("cd crates && cargo test -p x 2>&1 | tail -n 40"));
        assert!(!runs_tests("cargo build"));
        let mut tally = Tally::default();
        let mut attributes = tool("bash", "cargo test 2>&1 | tail");
        attributes.insert("crab.tool.tests_passed".into(), json!(false));
        tally.count(&attributes, Some("tests_failed"));
        assert_eq!(tally.failure_class("done", None), Some("tests_failing"));
    }

    #[test]
    fn tells_corrections() {
        for said in [
            "No, use the other file",
            "that's wrong",
            "You skipped the tests",
            "it still doesn't build",
            "wtf?",
        ] {
            assert!(is_correction(said), "{said}");
        }
        for said in [
            "Now add a test",
            "Nothing else to do, thanks",
            "Notice the bug in x",
            "Stopwatch feature please",
        ] {
            assert!(!is_correction(said), "{said}");
        }
    }

    /// Looks at the context that found a reduction not worth its cost are counted on the turn as declined, and `reduce` spans as reductions with the tokens they took out.
    #[test]
    fn counts_declined_looks_and_reductions() {
        let mut tally = Tally::default();
        tally.decline();
        tally.decline();
        let mut attributes = Map::new();
        attributes.insert("gen_ai.operation.name".into(), json!("reduce"));
        attributes.insert("crab.reduce.tokens_before".into(), json!(150_000));
        attributes.insert("crab.reduce.tokens_after".into(), json!(50_000));
        tally.count(&attributes, None);
        let mut turn = Map::new();
        tally.settle(&mut turn, "done", None);
        assert_eq!(turn["crab.turn.declined_reductions"], json!(2));
        assert_eq!(turn["crab.turn.reductions"], json!(1));
        assert_eq!(turn["crab.turn.tokens_reduced"], json!(100_000));
    }
}
