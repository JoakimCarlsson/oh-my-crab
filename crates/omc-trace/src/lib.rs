//! What crab conversations did, kept as spans in the shape the OpenTelemetry conventions for
//! generative AI give them: a span for each turn (`invoke_agent`), each model request (`chat`)
//! and each tool call (`execute_tool`), with the compactions, the permission questions and
//! what became of a turn afterwards beside them.
//!
//! A [`Trace`] writes the spans of one conversation, one JSON object a line, to a file beside
//! its saved history, as each span ends. [`read`] reads such a file back, and [`insights`]
//! works out from the spans of many conversations what keeps going wrong in them.
/// What requests cost, by model, purpose and context size, and why: chains, cache misses and reductions.
pub mod cost;
/// A what-if replay of recorded conversations under a context ceiling.
pub mod simulate;

mod ids;
pub mod insights;
pub mod quality;
mod span;
/// Counts over exported span files that show how much work the tool calls wasted.
pub mod stats;
mod tally;
mod trace;

pub use span::{Span, Status, now_nanos, read};
pub use tally::{is_correction, runs_tests, tests_failed_in};
pub use trace::{Ending, PROMPT_KEPT, TEXT_KEPT, Trace, kept_text, spans_path};
