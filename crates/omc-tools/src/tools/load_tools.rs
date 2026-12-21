//! The `load_tools` tool: hands the model the description and schema of tools hidden from its tool list.

use async_trait::async_trait;
use omc_context::render;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::tool::parse_args;
use crate::{MCP_PREFIX, Registry, Tool, ToolError, ToolOutput, server_of};

/// The name the model calls the tool by.
pub const LOAD_TOOLS: &str = "load_tools";

/// The most characters of a hidden tool's summary.
const SUMMARY_LIMIT: usize = 160;

/// The most characters of the summary of a hidden tool-server tool, which a server may have dozens of.
const SERVER_SUMMARY_LIMIT: usize = 100;

/// What the model is told about the tool, before the hidden tools are listed.
const PROMPT: &str = include_str!("../prompts/load_tools.md");

/// One hidden tool, as the lookup hands it over.
#[derive(Clone, Debug, PartialEq)]
struct Hidden {
    /// The name the model calls it by.
    name: &'static str,
    /// Its whole description.
    description: String,
    /// The JSON schema of its arguments.
    schema: Value,
}

/// Arguments of a `load_tools` call.
#[derive(Deserialize)]
struct Args {
    /// The hidden tools to load.
    names: Vec<String>,
}

/// Hands the model the description and schema of tools hidden from its tool list, so that it can call them.
pub struct LoadTools {
    /// The hidden tools, in name order.
    hidden: Vec<Hidden>,
    /// What the model is told, with every hidden tool named and summed up in a line.
    description: String,
}

impl LoadTools {
    /// The tool for the tools of `registry` that are hidden until looked up.
    pub fn listing(registry: &Registry) -> Self {
        let hidden: Vec<Hidden> = registry
            .iter()
            .filter(|tool| registry.is_deferred(tool.name()))
            .map(|tool| Hidden {
                name: tool.name(),
                description: tool.description().to_owned(),
                schema: tool.schema(),
            })
            .collect();
        let description = render(PROMPT, &[("tools", listed(&hidden).as_str())]);
        Self {
            hidden,
            description,
        }
    }

    /// The text the model reads for the hidden tool `tool`: its name, description and schema.
    fn shown(tool: &Hidden) -> String {
        spec_text(tool.name, &tool.description, &tool.schema)
    }
}

/// The text `load_tools` gives for a tool called `name` with `description` and `schema`: the tool's name, description and parameters, as the model reads them.
pub fn spec_text(name: &str, description: &str, schema: &Value) -> String {
    let schema = serde_json::to_string(schema).unwrap_or_else(|_| "{}".to_owned());
    format!(
        "<tool name=\"{name}\">\n<description>\n{}\n</description>\n<parameters>{schema}</parameters>\n</tool>",
        description.trim()
    )
}

/// The first sentence of `description`, on one line, cut to [`SUMMARY_LIMIT`] characters.
pub fn one_line_summary(description: &str) -> String {
    summary(description, SUMMARY_LIMIT)
}

/// The first sentence of `description`, on one line, cut to `limit` characters.
fn summary(description: &str, limit: usize) -> String {
    let line = description
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let end = line.find(". ").map_or(line.len(), |at| at + 1);
    line[..end].chars().take(limit).collect()
}

/// Whether `asked`, a name or a prefix ending in `*`, names the tool called `name`.
fn matches_name(asked: &str, name: &str) -> bool {
    match asked.strip_suffix('*') {
        Some(prefix) => name.starts_with(prefix),
        None => asked == name,
    }
}

/// The lines that name every tool of `hidden` with a summary: the built-in ones first, one line each, then each tool server's tools under a heading with the name that loads them all at once.
fn listed(hidden: &[Hidden]) -> String {
    let mut lines: Vec<String> = hidden
        .iter()
        .filter(|tool| server_of(tool.name).is_none())
        .map(|tool| format!("- `{}`: {}", tool.name, one_line_summary(&tool.description)))
        .collect();
    let mut servers: Vec<&str> = Vec::new();
    for server in hidden.iter().filter_map(|tool| server_of(tool.name)) {
        if !servers.contains(&server) {
            servers.push(server);
        }
    }
    for server in servers {
        let tools: Vec<&Hidden> = hidden
            .iter()
            .filter(|tool| server_of(tool.name) == Some(server))
            .collect();
        lines.push(format!(
            "\nTool server `{server}`, {} tool{}; `{MCP_PREFIX}{server}__*` loads them all:",
            tools.len(),
            if tools.len() == 1 { "" } else { "s" }
        ));
        lines.extend(tools.iter().map(|tool| {
            format!(
                "- `{}`: {}",
                tool.name,
                summary(&tool.description, SERVER_SUMMARY_LIMIT)
            )
        }));
    }
    lines.join("\n")
}

#[async_trait]
impl Tool for LoadTools {
    /// Returns `load_tools`.
    fn name(&self) -> &'static str {
        LOAD_TOOLS
    }

    /// Describes the tool and names every hidden tool with a one-line summary.
    fn description(&self) -> &str {
        &self.description
    }

    /// Returns the argument schema.
    fn schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "names": {
                    "type": "array",
                    "items": { "type": "string" },
                    "minItems": 1,
                    "description": "The hidden tools to load, by name. A name ending in `*`, such as `mcp__server__*`, loads every hidden tool that starts with it."
                }
            },
            "required": ["names"]
        })
    }

    /// Looking a tool up changes nothing.
    fn read_only(&self) -> bool {
        true
    }

    /// Names the tools looked up.
    fn describe(&self, args: &Value) -> String {
        args["names"]
            .as_array()
            .map(|names| {
                names
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default()
    }

    /// Returns the description and schema of each hidden tool named, noting the names that are not hidden tools.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::InvalidArguments`] when the arguments do not fit, and [`ToolError::Failed`], listing the hidden tools, when none of the names is one.
    async fn call(&self, args: Value) -> Result<ToolOutput, ToolError> {
        let args: Args = parse_args(args)?;
        let mut found: Vec<&Hidden> = Vec::new();
        let mut missing: Vec<&str> = Vec::new();
        for name in &args.names {
            let name = name.trim();
            let mut matched = false;
            for tool in self
                .hidden
                .iter()
                .filter(|tool| matches_name(name, tool.name))
            {
                matched = true;
                if !found.iter().any(|known| known.name == tool.name) {
                    found.push(tool);
                }
            }
            if !matched {
                missing.push(name);
            }
        }
        let known = || {
            self.hidden
                .iter()
                .map(|tool| format!("`{}`", tool.name))
                .collect::<Vec<_>>()
                .join(", ")
        };
        if found.is_empty() {
            return Err(ToolError::Failed(format!(
                "none of these is a hidden tool; the hidden tools are: {}. A tool on your tool list needs no loading.",
                known()
            )));
        }
        let mut parts: Vec<String> = found.iter().map(|tool| Self::shown(tool)).collect();
        if !missing.is_empty() {
            parts.push(format!(
                "Not hidden tools, so not loaded: {}. The hidden tools are: {}.",
                missing
                    .iter()
                    .map(|name| format!("`{name}`"))
                    .collect::<Vec<_>>()
                    .join(", "),
                known()
            ));
        }
        let names: Vec<String> = found
            .iter()
            .map(|tool| format!("`{}`", tool.name))
            .collect();
        parts.push(format!(
            "Loaded {}. Call them by name, like the tools on your list, with arguments that fit the parameters above.",
            names.join(", ")
        ));
        Ok(ToolOutput::new(parts.join("\n\n")))
    }
}

#[cfg(test)]
/// Tests for looking hidden tools up.
mod tests {
    use super::*;
    use crate::Deferral;

    /// A registry of the built-in tools with `ast_grep` and `ast_edit` hidden, working in the scratch directory `name`, which no other test may share.
    fn registry(name: &str) -> Registry {
        let mut registry = Registry::builtin(crate::testutil::scratch(name)).unwrap();
        registry.defer(&Deferral::parse(Some("ast_*")));
        registry.fitted()
    }

    /// The description names every hidden tool with its first sentence, and only those.
    #[test]
    fn lists_the_hidden_tools_in_a_line_each() {
        let registry = registry("load-tools-list");
        let lookup = registry.get(LOAD_TOOLS).unwrap();
        let description = lookup.description();
        assert!(description.contains("- `ast_edit`: Rewrite code by syntax tree across files"));
        assert!(description.contains("- `ast_grep`: Search code by syntax tree"));
        assert!(!description.contains("`grep`:"));
    }

    /// Looking a tool up gives its description and schema; a name that is not hidden is noted, and a call naming none fails listing the hidden tools.
    #[tokio::test]
    async fn hands_over_description_and_schema() {
        let registry = registry("load-tools-hand-over");
        let lookup = registry.get(LOAD_TOOLS).unwrap();
        let text = lookup
            .call(json!({"names": ["ast_grep", "read", "ast_grep"]}))
            .await
            .unwrap()
            .text;
        assert_eq!(text.matches("<tool name=\"ast_grep\">").count(), 1);
        assert!(text.contains("\"pattern\""), "{text}");
        assert!(
            text.contains("Not hidden tools, so not loaded: `read`"),
            "{text}"
        );
        let failed = lookup.call(json!({"names": ["read"]})).await.unwrap_err();
        assert!(
            failed.to_string().contains("`ast_edit`, `ast_grep`"),
            "{failed}"
        );
    }

    /// A summary is the first sentence of the first line, cut short.
    #[test]
    fn summaries_are_one_sentence() {
        assert_eq!(
            one_line_summary("\nDoes a thing. And more.\nNext"),
            "Does a thing."
        );
        assert_eq!(
            one_line_summary(&"x".repeat(400)).chars().count(),
            SUMMARY_LIMIT
        );
    }

    /// A registry of two tool servers' tools, all hidden, with `big` as the description of the only tool of the second.
    fn served(big: &str) -> Registry {
        let mut registry = Registry::new();
        for (name, description) in [
            ("mcp__alpha__one", "Does one. More.".to_owned()),
            ("mcp__alpha__two", "Does two.".to_owned()),
            ("mcp__beta__only", big.to_owned()),
        ] {
            registry.register(crate::testutil::Served { name, description });
        }
        registry.defer(&Deferral::parse(Some("mcp__*")));
        registry.fitted()
    }

    /// The tools of a server are listed under a heading with the name that loads them all, with summaries cut at a hundred characters.
    #[test]
    fn groups_server_tools_under_their_server() {
        let registry = served(&"y".repeat(300));
        let description = registry.get(LOAD_TOOLS).unwrap().description();
        assert!(
            description.contains("Tool server `alpha`, 2 tools; `mcp__alpha__*` loads them all:\n- `mcp__alpha__one`: Does one.\n- `mcp__alpha__two`: Does two."),
            "{description}"
        );
        assert!(description.contains("Tool server `beta`, 1 tool;"));
        assert!(description.contains(&format!("- `mcp__beta__only`: {}\n", "y".repeat(100))));
        assert!(!description.contains(&"y".repeat(101)));
    }

    /// A name ending in `*` loads every hidden tool that starts with it, once, beside names given whole.
    #[tokio::test]
    async fn a_server_pattern_loads_all_its_tools() {
        let registry = served("Big.");
        let lookup = registry.get(LOAD_TOOLS).unwrap();
        let text = lookup
            .call(json!({"names": ["mcp__alpha__*", "mcp__alpha__two", "mcp__gamma__*"]}))
            .await
            .unwrap()
            .text;
        assert_eq!(text.matches("<tool name=\"mcp__alpha__one\">").count(), 1);
        assert_eq!(text.matches("<tool name=\"mcp__alpha__two\">").count(), 1);
        assert!(!text.contains("<tool name=\"mcp__beta__only\">"));
        assert!(
            text.contains("Not hidden tools, so not loaded: `mcp__gamma__*`"),
            "{text}"
        );
    }
}
