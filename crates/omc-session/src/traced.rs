//! The check that writes every tool call of a turn to the conversation's trace as an
//! `execute_tool` span: which tool, what it worked on, how long it took and how it ended, with
//! the exit code of a command, the skill a call loaded and the instruction files handed over
//! with its result; and every compaction as a `compact` span.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use omc_agent::{CompactTrigger, Followed, Hooks, Reduction, Screened};
use omc_providers::ToolCall;
use serde_json::{Map, Value, json};

/// How many characters of what a failed call printed its span keeps.
const KEPT_ERROR: usize = 1_000;

/// What a result begins with when the call was turned down before it ran.
const REFUSED: &str = "Not run";

/// The checks that write the tool calls of one agent to the conversation's trace.
pub(crate) struct Traced {
    /// Where the spans go.
    trace: Arc<omc_trace::Trace>,
    /// When each call still running started, by call id.
    started: Mutex<HashMap<String, u64>>,
    /// The subagent the calls are of, when they are not the main agent's: its id and kind.
    subagent: Option<(String, String)>,
}

impl Traced {
    /// The checks for the main agent, writing to `trace`.
    pub(crate) fn new(trace: Arc<omc_trace::Trace>) -> Self {
        Self {
            trace,
            started: Mutex::new(HashMap::new()),
            subagent: None,
        }
    }

    /// When the call `id` started, as noted before it ran, or now when it was not.
    fn start_of(&self, id: &str) -> u64 {
        self.started
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id)
            .unwrap_or_else(omc_trace::now_nanos)
    }

    /// The attributes of `call`, made with `arguments`: its tool and id, what it worked on, and
    /// the subagent it was made by.
    fn attributes(&self, call: &ToolCall, arguments: &Value) -> Map<String, Value> {
        let mut attributes = Map::new();
        attributes.insert("gen_ai.operation.name".into(), json!("execute_tool"));
        attributes.insert("gen_ai.tool.name".into(), json!(call.name));
        attributes.insert("gen_ai.tool.call.id".into(), json!(call.id));
        if let Some(target) = target(&call.name, arguments) {
            attributes.insert("crab.tool.target".into(), json!(target));
        }
        omc_trace::kept_text(
            &mut attributes,
            "crab.tool.arguments",
            &arguments.to_string(),
        );
        if call.name == "skill"
            && let Some(name) = arguments.get("name").and_then(Value::as_str)
        {
            attributes.insert("crab.skill.name".into(), json!(name));
        }
        self.mark_subagent(&mut attributes);
        attributes
    }

    /// Adds the id and kind of the subagent these checks belong to, when they are not the main agent's, to `attributes`.
    fn mark_subagent(&self, attributes: &mut Map<String, Value>) {
        if let Some((id, kind)) = &self.subagent {
            attributes.insert("crab.subagent.id".into(), json!(id));
            attributes.insert("crab.subagent.kind".into(), json!(kind));
        }
    }
}

/// What a call of `tool` with `arguments` worked on, in a few words: its command, file, query,
/// site or name.
fn target(tool: &str, arguments: &Value) -> Option<String> {
    let first = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| arguments.get(*key).and_then(Value::as_str))
            .map(str::to_owned)
    };
    match tool {
        "bash" => first(&["command"]),
        "skill" => first(&["name"]),
        _ => first(&["path", "pattern", "query", "url", "file", "name", "command"]),
    }
}

/// The exit code a command's output starts with, as `bash` writes it: `exit code: N`.
fn exit_code(output: &str) -> Option<i64> {
    output
        .lines()
        .find_map(|line| line.trim().strip_prefix("exit code: "))
        .and_then(|code| code.trim().parse().ok())
}

/// The instruction files a result hands over, as the `<file path="…">` lines of its
/// `<path-rules>` block name them.
fn rules_loaded(output: &str) -> Vec<String> {
    let Some(block) = output.split("<path-rules>").nth(1) else {
        return Vec::new();
    };
    block
        .split("<file path=\"")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .map(str::to_owned)
        .collect()
}

/// `text` cut to [`KEPT_ERROR`] characters.
fn kept(text: &str) -> String {
    text.chars().take(KEPT_ERROR).collect()
}

#[async_trait]
impl Hooks for Traced {
    /// Notes when `call` started; it is never stopped or changed.
    async fn before_tool(&self, call: &ToolCall, _arguments: &Value) -> Screened {
        self.started
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(call.id.clone(), omc_trace::now_nanos());
        Screened::default()
    }

    /// Writes `call`'s span: a command that exited with a code other than nought, a test run
    /// whose output says tests failed or did not build whatever its exit code, or a call turned
    /// down before it ran, counts as failed; a test run says whether it passed.
    async fn after_tool(&self, call: &ToolCall, arguments: &Value, output: &str) -> Followed {
        let start = self.start_of(&call.id);
        let mut attributes = self.attributes(call, arguments);
        let exit = (call.name == "bash").then(|| exit_code(output)).flatten();
        if let Some(code) = exit {
            attributes.insert("crab.tool.exit_code".into(), json!(code));
        }
        let declared = call.name == "bash" && arguments.get("tests") == Some(&json!(true));
        let guessed = !declared
            && call.name == "bash"
            && target(&call.name, arguments).is_some_and(|command| omc_trace::runs_tests(&command));
        let tests_failed = guessed && omc_trace::tests_failed_in(output);
        if declared || guessed {
            attributes.insert("crab.tool.purpose".into(), json!("test"));
            attributes.insert(
                "crab.tool.tests_detected".into(),
                json!(if declared { "declared" } else { "guessed" }),
            );
            attributes.insert(
                "crab.tool.tests_passed".into(),
                json!(!tests_failed && exit.is_none_or(|code| code == 0)),
            );
        }
        omc_trace::kept_text(&mut attributes, "crab.tool.output", output);
        let rules = rules_loaded(output);
        if !rules.is_empty() {
            attributes.insert("crab.rules.loaded".into(), json!(rules));
        }
        let error = if output.trim_start().starts_with(REFUSED) {
            Some(("refused", kept(output)))
        } else if exit.is_some_and(|code| code != 0) {
            Some(("exit_code", kept(output)))
        } else if tests_failed {
            Some(("tests_failed", kept(output)))
        } else {
            None
        };
        self.trace.record(
            &format!("execute_tool {}", call.name),
            start,
            attributes,
            error.as_ref().map(|(kind, text)| (*kind, text.as_str())),
        );
        Followed::default()
    }

    /// Writes `call`'s span as failed with `error`.
    async fn after_tool_failed(
        &self,
        call: &ToolCall,
        arguments: &Value,
        error: &str,
        _took: Duration,
    ) -> Followed {
        let start = self.start_of(&call.id);
        let mut attributes = self.attributes(call, arguments);
        omc_trace::kept_text(&mut attributes, "crab.tool.output", error);
        let kind = if error.trim_start().starts_with(REFUSED) {
            "refused"
        } else {
            "tool_error"
        };
        self.trace.record(
            &format!("execute_tool {}", call.name),
            start,
            attributes,
            Some((kind, &kept(error))),
        );
        Followed::default()
    }

    /// Writes a `compact` span for a compaction `trigger` started, of the main agent or of the subagent these checks belong to.
    async fn after_compact(&self, trigger: CompactTrigger, summary: &str) {
        let mut attributes = Map::new();
        attributes.insert("gen_ai.operation.name".into(), json!("compact"));
        attributes.insert("crab.compact.trigger".into(), json!(trigger.name()));
        attributes.insert(
            "crab.compact.summary_chars".into(),
            json!(summary.chars().count()),
        );
        attributes.insert(
            "crab.compact.summary_tokens".into(),
            json!((summary.len() as u64).div_ceil(4)),
        );
        self.mark_subagent(&mut attributes);
        self.trace
            .record("compact", omc_trace::now_nanos(), attributes, None);
    }

    /// Writes a `reduce <kind>` span for a step that made the context smaller: how large the request was before and after, the size at which it was looked at, what the reduction was expected to save and cost, and what the step left out.
    fn reduced(&self, reduction: &Reduction) {
        let mut attributes = Map::new();
        attributes.insert("gen_ai.operation.name".into(), json!("reduce"));
        attributes.insert("crab.reduce.kind".into(), json!(reduction.kind.name()));
        attributes.insert("crab.reduce.cause".into(), json!(reduction.cause));
        attributes.insert(
            "crab.reduce.tokens_before".into(),
            json!(reduction.tokens_before),
        );
        attributes.insert(
            "crab.reduce.tokens_after".into(),
            json!(reduction.tokens_after),
        );
        if let Some(trigger) = reduction.trigger {
            attributes.insert("crab.reduce.trigger_tokens".into(), json!(trigger));
        }
        if let Some(forecast) = reduction.forecast {
            attributes.insert(
                "crab.reduce.predicted_saving".into(),
                json!(forecast.saving),
            );
            attributes.insert("crab.reduce.predicted_cost".into(), json!(forecast.cost));
            attributes.insert("crab.reduce.growth_tokens".into(), json!(forecast.growth));
        }
        attributes.insert("crab.reduce.elided".into(), json!(reduction.elided));
        attributes.insert("crab.reduce.excised".into(), json!(reduction.excised));
        if let Some(replies) = reduction.replies_since_previous {
            attributes.insert("crab.reduce.replies_since_previous".into(), json!(replies));
        }
        if let Some(tokens) = reduction.summary_tokens {
            attributes.insert("crab.reduce.summary_tokens".into(), json!(tokens));
        }
        self.mark_subagent(&mut attributes);
        self.trace.record(
            &format!("reduce {}", reduction.kind.name()),
            omc_trace::now_nanos(),
            attributes,
            None,
        );
    }

    /// Counts the look at the context that found a reduction not worth its cost on the turn.
    fn declined(&self) {
        self.trace.declined();
    }

    /// Never keeps a turn going.
    async fn stop(&self, _answer: &str, _again: bool) -> Option<String> {
        None
    }

    /// The same checks for the subagent `id` of the kind `kind`, whose calls say so.
    fn for_subagent(&self, id: &str, kind: &str) -> Arc<dyn Hooks> {
        Arc::new(Self {
            trace: self.trace.clone(),
            started: Mutex::new(HashMap::new()),
            subagent: Some((id.to_owned(), kind.to_owned())),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The exit code and the instruction files are read from what a call printed.
    #[test]
    fn reads_exit_codes_and_rules() {
        assert_eq!(exit_code("exit code: 101\nerror: x"), Some(101));
        assert_eq!(exit_code("ok"), None);
        let output = "done\n<path-rules>\n<file path=\"/a/AGENTS.md\">\nx\n</file>\n<file path=\"/a/b/AGENTS.md\">\n</path-rules>";
        assert_eq!(rules_loaded(output), vec!["/a/AGENTS.md", "/a/b/AGENTS.md"]);
        assert_eq!(
            target("bash", &json!({"command": "cargo test"})).as_deref(),
            Some("cargo test")
        );
    }
}
