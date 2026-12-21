//! Which tools are hidden from the tool list until the model looks them up.
//!
//! A hidden tool stays in the [`crate::Registry`] and runs like any other when
//! it is called, its arguments checked against its schema, approved and shown
//! to the hooks. Only its description and schema are left out of the tool list
//! sent with each request: the lookup tool names every hidden tool with a
//! one-line summary, and returns the description and schema of the ones the
//! model asks for. The tool list and the lookup tool's description are made
//! once, so the prefix the provider caches does not change when a tool is
//! looked up.
//!
//! The tools of tool servers are hidden by their weight: when their
//! descriptions and schemas together pass [`MCP_SPEC_BUDGET`] tokens, all of
//! them are hidden, unless [`DEFERRED_VARIABLE`] says otherwise.

use std::io::Write;

use serde_json::Value;

use crate::Tool;

/// The prefix of the name of every tool of a tool server, `mcp__<server>__<tool>`.
pub const MCP_PREFIX: &str = "mcp__";

/// The most tokens the descriptions and schemas of all tool-server tools of a conversation may weigh before they are hidden until looked up.
pub const MCP_SPEC_BUDGET: usize = 8_000;

/// The environment variable that says which tools are hidden until looked up.
pub const DEFERRED_VARIABLE: &str = "OMC_DEFERRED_TOOLS";

/// The built-in tools hidden until looked up when [`DEFERRED_VARIABLE`] does not say: ones most turns never call, or whose description is long for how rarely they are used.
pub const DEFAULT_DEFERRED: &[&str] = &[
    "agent_*",
    "ast_edit",
    "ast_grep",
    "debug",
    "eval",
    "github",
    "lsp",
    "mcp_resources",
    "memory_edit",
];

/// The word in [`DEFERRED_VARIABLE`] that stands for [`DEFAULT_DEFERRED`].
const DEFAULT_WORD: &str = "default";

/// The tools that are never hidden: the lookup tool itself and the ones the agent loop answers or needs to end a turn or a mode.
const NEVER_DEFERRED: &[&str] = &[crate::tools::LOAD_TOOLS, "exit_plan_mode", "submit_result"];

/// Which tools are hidden until looked up, by name or by a name prefix ending in `*`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Deferral {
    /// Whether tool-server tools are hidden when they weigh more than [`MCP_SPEC_BUDGET`]; true only when [`DEFERRED_VARIABLE`] is not set.
    budgeted: bool,
    /// The names, and the prefixes with their `*`.
    patterns: Vec<String>,
}

impl Default for Deferral {
    /// The built-in tools of [`DEFAULT_DEFERRED`].
    fn default() -> Self {
        Self::parse(None)
    }
}

impl Deferral {
    /// Hides no tool.
    pub fn none() -> Self {
        Self {
            budgeted: false,
            patterns: Vec::new(),
        }
    }

    /// The tools [`DEFERRED_VARIABLE`] names, as [`Deferral::parse`] reads it.
    pub fn from_env() -> Self {
        Self::parse(std::env::var(DEFERRED_VARIABLE).ok().as_deref())
    }

    /// The tools `value`, the text of [`DEFERRED_VARIABLE`], names: comma-separated tool names, name prefixes ending in `*` such as `mcp__*`, and `default` for [`DEFAULT_DEFERRED`]. Nothing gives the default; an empty or blank value, `0`, `none`, `off`, `false` or `no` hides no tool.
    pub fn parse(value: Option<&str>) -> Self {
        let Some(value) = value else {
            return Self::defaults();
        };
        let off = value.trim().to_ascii_lowercase();
        if matches!(off.as_str(), "" | "0" | "none" | "off" | "false" | "no") {
            return Self::none();
        }
        let mut patterns: Vec<String> = Vec::new();
        for entry in value
            .split(',')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
        {
            if entry.eq_ignore_ascii_case(DEFAULT_WORD) {
                patterns.extend(DEFAULT_DEFERRED.iter().map(|name| (*name).to_owned()));
            } else {
                patterns.push(entry.to_owned());
            }
        }
        Self {
            budgeted: false,
            patterns,
        }
    }

    /// The tools of [`DEFAULT_DEFERRED`], with the tool-server tools hidden by weight.
    fn defaults() -> Self {
        Self {
            budgeted: true,
            patterns: DEFAULT_DEFERRED
                .iter()
                .map(|name| (*name).to_owned())
                .collect(),
        }
    }

    /// The most tokens the specifications of the tool-server tools on the tool list may weigh together, as [`spec_tokens`] counts them, when they are hidden for their weight: only when [`DEFERRED_VARIABLE`] is not set; whole servers, the heaviest first, are hidden until they fit.
    pub fn budget(&self) -> Option<usize> {
        self.budgeted.then_some(MCP_SPEC_BUDGET)
    }

    /// The same deferral leaving the tool called `name` on the tool list, when it is one of the default set: nothing changes when [`DEFERRED_VARIABLE`] named the tools, since what it says is what the reader asked for.
    pub fn keeping(mut self, name: &str) -> Self {
        if self.budgeted {
            self.patterns.retain(|pattern| pattern != name);
        }
        self
    }

    /// Whether the tool called `name` is hidden until looked up.
    pub fn defers(&self, name: &str) -> bool {
        !NEVER_DEFERRED.contains(&name)
            && self
                .patterns
                .iter()
                .any(|pattern| match pattern.strip_suffix('*') {
                    Some(prefix) => name.starts_with(prefix),
                    None => pattern == name,
                })
    }
}

/// Counts the bytes written to it and keeps none.
struct Counter(usize);

impl Write for Counter {
    /// Counts `bytes` as written.
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 += bytes.len();
        Ok(bytes.len())
    }

    /// Does nothing.
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The bytes `schema` takes as compact JSON.
pub fn schema_bytes(schema: &Value) -> usize {
    let mut counter = Counter(0);
    let _ = serde_json::to_writer(&mut counter, schema);
    counter.0
}

/// The tool-server `name` belongs to, from `mcp__<server>__<tool>`; nothing for any other tool.
pub fn server_of(name: &str) -> Option<&str> {
    name.strip_prefix(MCP_PREFIX)?
        .split_once("__")
        .map(|(server, _)| server)
}

/// The estimated tokens the specification of `tool` takes in each request: its name and description at four bytes a token and its schema, which JSON takes more tokens for, at three.
pub fn spec_tokens(tool: &dyn Tool) -> usize {
    (tool.name().len() + tool.description().len()).div_ceil(4)
        + schema_bytes(&tool.schema()).div_ceil(3)
}

#[cfg(test)]
/// Tests for reading which tools are hidden.
mod tests {
    use super::*;

    /// Nothing set hides the default tools; names, prefixes and `default` combine; the words that turn a switch off hide nothing; the lookup tool is never hidden.
    #[test]
    fn reads_the_variable() {
        let unset = Deferral::parse(None);
        assert!(unset.defers("debug") && unset.defers("ast_grep"));
        assert!(!unset.defers("read") && !unset.defers("mcp__github__get_issue"));
        let mixed = Deferral::parse(Some(" default , mcp__* ,lsp"));
        assert!(mixed.defers("debug") && mixed.defers("lsp"));
        assert!(mixed.defers("mcp__github__get_issue") && !mixed.defers("mcp_resources_x"));
        let only = Deferral::parse(Some("web_search"));
        assert!(only.defers("web_search") && !only.defers("debug"));
        for off in ["", " ", "0", "none", "OFF", "false", "no"] {
            assert!(!Deferral::parse(Some(off)).defers("debug"), "{off:?}");
        }
        assert!(!Deferral::parse(Some("*")).defers(crate::tools::LOAD_TOOLS));
        assert!(Deferral::parse(Some("*")).defers("bash"));
    }

    /// A specification weighs its name and description at four bytes a token and its compact schema at three, which JSON takes more tokens for; only the default reading of the variable has a budget for tool-server tools; `keeping` takes a tool out of the default set and leaves a set the variable named alone.
    #[test]
    fn weighs_specifications_and_applies_the_budget() {
        let tool = crate::testutil::Served {
            name: "mcp__s__t",
            description: "d".repeat(100),
        };
        let schema = r#"{"properties":{"x":{"type":"string"}},"type":"object"}"#;
        assert_eq!(schema_bytes(&tool.schema()), schema.len());
        assert_eq!(
            spec_tokens(&tool),
            (9 + 100usize).div_ceil(4) + schema.len().div_ceil(3)
        );
        assert_eq!(Deferral::parse(None).budget(), Some(MCP_SPEC_BUDGET));
        for set in ["default", "none", "mcp__x"] {
            assert_eq!(Deferral::parse(Some(set)).budget(), None, "{set}");
        }
        assert!(!Deferral::parse(None).keeping("lsp").defers("lsp"));
        assert!(Deferral::parse(None).keeping("lsp").defers("debug"));
        assert!(Deferral::parse(Some("lsp")).keeping("lsp").defers("lsp"));
    }

    /// The server of a tool-server tool is the part of its name between the prefix and the next double underscore.
    #[test]
    fn names_the_server_of_a_tool() {
        assert_eq!(server_of("mcp__browser__click"), Some("browser"));
        assert_eq!(server_of("mcp_resources"), None);
        assert_eq!(server_of("read"), None);
    }
}
