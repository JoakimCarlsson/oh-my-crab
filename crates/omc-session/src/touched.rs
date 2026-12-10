//! A short block, after each batch of calls that changed files, naming every file the agent changed in the turn and what the language service says is wrong in them now, so that the model sees the state of its work without asking for it.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use omc_agent::{Batched, Followed, Hooks, Screened};
use omc_providers::{ToolCall, ToolResult};
use omc_tools::{Diagnostic, Languages, Registry, Severity, Subject};
use serde_json::Value;

/// How many problems the block lists at most; the rest are only counted.
const MAX_LISTED: usize = 12;

/// What the block has seen so far in one agent's turn.
#[derive(Default)]
struct Seen {
    /// The files changed, in the order they were first changed.
    files: Vec<PathBuf>,
    /// The block last shown, so that an unchanged one is not shown again.
    shown: Option<String>,
}

/// The checks that keep the model told which files it changed and what is wrong in them.
pub(crate) struct Touched {
    /// The tools, asked which files a call touches.
    tools: Arc<Registry>,
    /// The language service asked about the files.
    languages: Languages,
    /// The folder paths are shown relative to.
    directory: PathBuf,
    /// What was seen so far.
    seen: Mutex<Seen>,
}

impl Touched {
    /// The checks for an agent whose calls are those of `tools`, asking `languages` about the files, with paths shown relative to `directory`.
    pub(crate) fn new(tools: Arc<Registry>, languages: Languages, directory: PathBuf) -> Self {
        Self {
            tools,
            languages,
            directory,
            seen: Mutex::default(),
        }
    }

    /// The files a successful call of `call` with `arguments`, of a tool that may change something, changed or may have changed.
    fn changed(&self, call: &ToolCall, arguments: &Value) -> Vec<PathBuf> {
        let Some(tool) = self.tools.get(&call.name) else {
            return Vec::new();
        };
        if tool.read_only() {
            return Vec::new();
        }
        match tool.subject(arguments) {
            Subject::Files(files) => files.into_iter().filter(|file| file.is_file()).collect(),
            Subject::Tree(path) if path.is_file() => vec![path],
            _ => Vec::new(),
        }
    }

    /// `path` as shown to the model: relative to the work folder when it is inside it.
    fn shown<'p>(&self, path: &'p Path) -> std::borrow::Cow<'p, str> {
        path.strip_prefix(&self.directory)
            .unwrap_or(path)
            .to_string_lossy()
    }

    /// The block for `files`, with the errors and warnings among `found`.
    fn block(&self, files: &[PathBuf], mut found: Vec<Diagnostic>) -> String {
        found.retain(|found| found.severity <= Severity::Warning);
        found.sort_by(|a, b| (a.severity, &a.path, a.line).cmp(&(b.severity, &b.path, b.line)));
        let mut lines = vec!["<touched-files>".to_owned()];
        for file in files {
            let errors = found
                .iter()
                .filter(|found| &found.path == file && found.severity == Severity::Error)
                .count();
            let warnings = found
                .iter()
                .filter(|found| &found.path == file && found.severity == Severity::Warning)
                .count();
            let state = match (errors, warnings) {
                (0, 0) => "clean".to_owned(),
                _ => format!(
                    "{errors} error{}, {warnings} warning{}",
                    if errors == 1 { "" } else { "s" },
                    if warnings == 1 { "" } else { "s" }
                ),
            };
            lines.push(format!("{}: {state}", self.shown(file)));
        }
        for found in found.iter().take(MAX_LISTED) {
            lines.push(format!(
                "  {}:{}:{} {}: {}",
                self.shown(&found.path),
                found.line,
                found.column,
                found.severity.as_str(),
                found.message.lines().next().unwrap_or_default()
            ));
        }
        if found.len() > MAX_LISTED {
            lines.push(format!("  … {} more", found.len() - MAX_LISTED));
        }
        lines.push("</touched-files>".to_owned());
        lines.join("\n")
    }
}

#[async_trait]
impl Hooks for Touched {
    /// Lets every call through as it is.
    async fn before_tool(&self, _call: &ToolCall, _arguments: &Value) -> Screened {
        Screened::default()
    }

    /// Adds nothing to a single result.
    async fn after_tool(&self, _call: &ToolCall, _arguments: &Value, _output: &str) -> Followed {
        Followed::default()
    }

    /// Notes the files the successful calls among `calls` changed and, when any did, adds the block of every file changed in the turn after the results, unless it reads as the last one shown.
    async fn after_batch(&self, calls: &[ToolCall], results: &[ToolResult]) -> Batched {
        let mut fresh = false;
        let files = {
            let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
            for call in calls {
                let ok = results
                    .iter()
                    .any(|result| result.call_id == call.id && !result.is_error);
                if !ok {
                    continue;
                }
                let Ok(arguments) = self.tools.prepared(&call.name, call.arguments.clone()) else {
                    continue;
                };
                for file in self.changed(call, &arguments.1) {
                    fresh = true;
                    if !seen.files.contains(&file) {
                        seen.files.push(file);
                    }
                }
            }
            seen.files.clone()
        };
        if !fresh {
            return Batched::default();
        }
        let found = match self.languages.get() {
            Some(service) => service.diagnostics(&files, Duration::ZERO).await,
            None => Vec::new(),
        };
        let block = self.block(&files, found);
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.shown.as_deref() == Some(block.as_str()) {
            return Batched::default();
        }
        seen.shown = Some(block.clone());
        Batched {
            note: Some(block),
            ..Batched::default()
        }
    }

    /// Never keeps a turn going.
    async fn stop(&self, _answer: &str, _again: bool) -> Option<String> {
        None
    }

    /// The same checks for a subagent, which starts having changed nothing.
    fn for_subagent(&self, _id: &str, _kind: &str) -> Arc<dyn Hooks> {
        Arc::new(Self::new(
            self.tools.clone(),
            self.languages.clone(),
            self.directory.clone(),
        ))
    }
}
