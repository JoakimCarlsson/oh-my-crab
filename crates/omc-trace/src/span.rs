//! One span as it is written and read: its place in a trace, when it ran, how it ended and its
//! attributes.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// How a span ended.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Nothing was said about how it went.
    #[default]
    Unset,
    /// It went as it should.
    Ok,
    /// It failed.
    Error,
}

/// A span: one thing a conversation did, from when it started to when it ended.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Span {
    /// The trace it belongs to: one turn and everything done in it.
    pub trace_id: String,
    /// Its own id.
    pub span_id: String,
    /// The span it was done in, when it was done in one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_span_id: Option<String>,
    /// What it was, such as `chat claude-sonnet-5-5` or `execute_tool bash`.
    pub name: String,
    /// When it started, in nanoseconds since the Unix epoch.
    pub start_time_unix_nano: u64,
    /// When it ended, in nanoseconds since the Unix epoch.
    pub end_time_unix_nano: u64,
    /// How it ended.
    #[serde(default)]
    pub status: Status,
    /// Why it failed, when it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_message: Option<String>,
    /// What is known about it, by the names the conventions give.
    #[serde(default)]
    pub attributes: Map<String, Value>,
}

impl Span {
    /// The attribute `key` as text, when it is text.
    pub fn text(&self, key: &str) -> Option<&str> {
        self.attributes.get(key).and_then(Value::as_str)
    }

    /// The attribute `key` as a whole number, when it is one.
    pub fn number(&self, key: &str) -> Option<i64> {
        self.attributes.get(key).and_then(Value::as_i64)
    }

    /// The attribute `key` as a number with a fraction, when it is a number.
    pub fn amount(&self, key: &str) -> Option<f64> {
        self.attributes.get(key).and_then(Value::as_f64)
    }

    /// The operation it was, as `gen_ai.operation.name` says, else its name.
    pub fn operation(&self) -> &str {
        self.text("gen_ai.operation.name").unwrap_or(&self.name)
    }

    /// How long it ran, in milliseconds.
    pub fn millis(&self) -> u64 {
        self.end_time_unix_nano
            .saturating_sub(self.start_time_unix_nano)
            / 1_000_000
    }

    /// Whether it failed.
    pub fn failed(&self) -> bool {
        self.status == Status::Error
    }
}

/// The time now, in nanoseconds since the Unix epoch.
pub fn now_nanos() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos() as u64)
}

/// The spans of the file at `path`, in the order they ended; lines that are not spans are left
/// out, and a missing file has none.
pub fn read(path: &Path) -> Vec<Span> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}
