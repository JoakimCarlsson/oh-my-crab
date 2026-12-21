//! The tool abstraction, its registry and the built-in tools.

mod checkpoint;
mod client;
mod coerce;
mod deferral;
pub mod dependencies;
mod error;
mod host;
mod jobs;
mod language;
mod navigation;
mod notebook;
mod program;
mod registry;
mod sandbox;
pub mod schema;
mod spill;
mod tool;
mod tools;

#[cfg(test)]
mod testutil;

pub use checkpoint::Checkpoint;
pub use client::{CLIENT_WAIT, FileService, TerminalService};
pub use deferral::{
    DEFAULT_DEFERRED, DEFERRED_VARIABLE, Deferral, MCP_PREFIX, MCP_SPEC_BUDGET, schema_bytes,
    server_of, spec_tokens,
};
pub use error::ToolError;
pub use host::{Host, PlanVerdict};
pub use jobs::{
    Feed, Finished, Jobs, Kind as JobKind, Launch, Listed, Look, Status as JobStatus, Stop, Watched,
};
pub use language::{
    DIAGNOSTICS_WAIT, Diagnostic, FORMAT_WAIT, LanguageService, Languages, Severity,
};
pub use navigation::{
    Applied, Chosen, CodeAction, LanguageError, Location, Lookup, Renamed, ServerStatus, Spot,
    Symbol,
};
pub use notebook::{NOTEBOOK_LIMIT, Notebook};
pub use program::find_program;
pub use registry::Registry;
pub use sandbox::Sandbox;
pub use spill::{Spill, read_hint};
pub use tool::{
    Caller, Concurrency, FileChange, Image, NoCaller, Subject, Tool, ToolOutput, marked_lines,
    parse_args, sanitize,
};
pub use tools::{
    AUDIO_FORMATS, Ask, AstEdit, AstGrep, Audio, AudioFormat, Bash, CheckpointTool, ContextNotes,
    DependencyAudit, Edit, Eval, ExitPlanMode, GitHub, Glob, Grep, LOAD_TOOLS, LoadTools, Lsp,
    MAX_AUDIO_BYTES, MemoryEdit, MemorySearch, NewContext, READ_CONTINUES, READ_LINE_CUT,
    READ_PAGE_CUT, Read, Remember, Rewind, SetTitle, Show, Skill, Todo, Wait, WebSearch, Write,
    attached_audio, attached_image, audio_media_type, encoded_image, one_line_summary,
    snapshot_tag, spec_text,
};
