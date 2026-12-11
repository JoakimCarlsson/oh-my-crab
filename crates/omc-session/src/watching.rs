//! The lines watched background commands print that their patterns match, handed to the agent after each batch of calls while a turn runs, so that it hears of them without polling.

use std::sync::Arc;

use async_trait::async_trait;
use omc_agent::{Batched, Followed, Hooks, Screened};
use omc_providers::{ToolCall, ToolResult};
use omc_tools::Jobs;
use serde_json::Value;

/// The checks that pass on watched lines.
pub(crate) struct Watching {
    /// The conversation's background runs.
    jobs: Arc<Jobs>,
}

impl Watching {
    /// The checks for the runs of `jobs`.
    pub(crate) fn new(jobs: Arc<Jobs>) -> Self {
        Self { jobs }
    }
}

#[async_trait]
impl Hooks for Watching {
    /// Lets every call through as it is.
    async fn before_tool(&self, _call: &ToolCall, _arguments: &Value) -> Screened {
        Screened::default()
    }

    /// Adds nothing to a single result.
    async fn after_tool(&self, _call: &ToolCall, _arguments: &Value, _output: &str) -> Followed {
        Followed::default()
    }

    /// Adds the watched lines printed since they were last reported after the batch's results.
    async fn after_batch(&self, _calls: &[ToolCall], _results: &[ToolResult]) -> Batched {
        let watched = self.jobs.take_watched();
        if watched.is_empty() {
            return Batched::default();
        }
        Batched {
            note: Some(crate::wake::watched_notice(&watched)),
            ..Batched::default()
        }
    }

    /// Never keeps a turn going.
    async fn stop(&self, _answer: &str, _again: bool) -> Option<String> {
        None
    }

    /// The same checks for a subagent, which shares the conversation's runs.
    fn for_subagent(&self, _id: &str, _kind: &str) -> Arc<dyn Hooks> {
        Arc::new(Self::new(self.jobs.clone()))
    }
}
