//! What crab conversations did, kept as spans in the shape the OpenTelemetry conventions for
//! generative AI give them: a span for each turn (`invoke_agent`), each model request (`chat`)
//! and each tool call (`execute_tool`), with the compactions, the permission questions and
//! what became of a turn afterwards beside them.
//!
//! A [`Trace`] writes the spans of one conversation, one JSON object a line, to a file beside
//! its saved history, as each span ends. [`read`] reads such a file back, and [`insights`]
//! works out from the spans of many conversations what keeps going wrong in them.

mod ids;
pub mod insights;
pub mod quality;
mod span;
mod tally;
mod trace;

pub use span::{Span, Status, now_nanos, read};
pub use tally::{is_correction, runs_tests, tests_failed_in};
pub use trace::{Ending, PROMPT_KEPT, TEXT_KEPT, Trace, kept_text, spans_path};
