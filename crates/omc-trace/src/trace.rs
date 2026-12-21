//! The spans of one conversation as it runs: the turn under way is held open, and every span
//! ends up as a line of the file beside the conversation's saved history.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde_json::{Map, Value, json};

use crate::ids::{span_id, trace_id};
use crate::span::{Span, Status, now_nanos};

/// The file the spans of the conversation saved in `history` go to: beside it, `<id>.spans.jsonl`
/// for `<id>.jsonl`.
pub fn spans_path(history: &Path) -> PathBuf {
    history.with_extension("spans.jsonl")
}

/// How many characters of a prompt its turn's span keeps: enough to hold what was asked, and
/// to tell an instruction typed again from another.
pub const PROMPT_KEPT: usize = 4_000;

/// How many characters of a text a span keeps at most: what the model wrote or thought, a
/// tool call's arguments, what it printed.
pub const TEXT_KEPT: usize = 4_000;

/// Puts `text` in `attributes` under `key`, cut to [`TEXT_KEPT`] characters with a mark that
/// says how much was left out; an empty text is left out.
pub fn kept_text(attributes: &mut Map<String, Value>, key: &str, text: &str) {
    if text.trim().is_empty() {
        return;
    }
    let count = text.chars().count();
    let kept = if count > TEXT_KEPT {
        let head: String = text.chars().take(TEXT_KEPT).collect();
        format!("{head}… [{} more characters]", count - TEXT_KEPT)
    } else {
        text.to_owned()
    };
    attributes.insert(key.into(), json!(kept));
}

/// How a turn ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Ending {
    /// The agent answered.
    Done,
    /// The turn failed for this reason.
    Failed(String),
    /// The turn failed for this reason in a way that passes with time, and its prompt was kept to try again.
    Unanswered(String),
    /// The turn's task stopped unexpectedly, for this reason.
    Crashed(String),
    /// The account needs signing in again.
    SignedOut,
    /// The turn handed the conversation over to a new one.
    HandedOff,
    /// The reader stopped it.
    Cancelled,
}

impl Ending {
    /// The ending's name, as `crab.turn.outcome` holds it.
    fn name(&self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Failed(_) => "failed",
            Self::Unanswered(_) => "unanswered",
            Self::Crashed(_) => "crashed",
            Self::SignedOut => "signed_out",
            Self::HandedOff => "handed_off",
            Self::Cancelled => "cancelled",
        }
    }

    /// Why the turn failed, when it did.
    fn reason(&self) -> Option<&str> {
        match self {
            Self::Failed(reason) | Self::Unanswered(reason) | Self::Crashed(reason) => Some(reason),
            _ => None,
        }
    }
}

/// The turn under way: its trace and span, when it started and what is known of it.
struct Open {
    /// The turn's trace.
    trace_id: String,
    /// The turn's own span.
    span_id: String,
    /// When it started, in nanoseconds since the Unix epoch.
    start: u64,
    /// What is known of it so far.
    attributes: Map<String, Value>,
    /// What it did so far.
    tally: crate::tally::Tally,
}

/// What a [`Trace`] holds.
#[derive(Default)]
struct Inner {
    /// The file spans go to, while the conversation is saved.
    path: Option<PathBuf>,
    /// The saved history the spans belong to. A history that does not exist yet is waited for, since a conversation creates its file when it first saves; once it has been seen and is gone, it was deleted, and its spans are no longer written, so that a conversation deleted while something of it still runs does not get its trace file back.
    history: Option<PathBuf>,
    /// Whether the history file has been seen to exist since it was attached.
    existed: bool,
    /// The turn under way, when there is one.
    turn: Option<Open>,
    /// The id of the turn begun last, which a retry asks to run again.
    last_turn: Option<String>,
}

/// The spans of one conversation: written as they end to the file the conversation's spans
/// are kept in, and to nowhere while it is not saved.
#[derive(Default)]
pub struct Trace {
    /// The file and the turn under way.
    inner: Mutex<Inner>,
}

impl Trace {
    /// A trace that writes nowhere until it is attached.
    pub fn new() -> Self {
        Self::default()
    }

    /// Writes the spans that end from now on to the file beside the saved history `history`, or
    /// to nowhere when there is none.
    pub fn attach(&self, history: Option<&Path>) {
        let mut inner = self.lock();
        inner.path = history.map(spans_path);
        inner.history = history.map(Path::to_path_buf);
        inner.existed = false;
    }

    /// Whether spans are written anywhere.
    pub fn is_attached(&self) -> bool {
        self.lock().path.is_some()
    }

    /// Starts the turn `turn`, the id the client knows it by, for `prompt`, of which the first
    /// [`PROMPT_KEPT`] characters are kept, with `context`: what runs it, such as crab's version,
    /// the model and its settings. A turn still open is ended as stopped first, and when
    /// `prompt` opens by saying the turn before got something wrong, that turn is marked
    /// `corrected`.
    pub fn begin_turn(&self, turn: &str, prompt: &str, context: Map<String, Value>) {
        if self.lock().turn.is_some() {
            self.end_turn(Ending::Cancelled);
        }
        if crate::tally::is_correction(prompt) {
            let last = self.lock().last_turn.clone();
            if let Some(turn) = last {
                let mut said = Map::new();
                kept_text(&mut said, "crab.correction.text", prompt);
                self.outcome_with(&turn, "corrected", said);
            }
        }
        let mut attributes = context;
        attributes.insert("gen_ai.operation.name".into(), json!("invoke_agent"));
        attributes.insert("crab.turn.id".into(), json!(turn));
        attributes.insert("crab.prompt.chars".into(), json!(prompt.chars().count()));
        attributes.insert(
            "crab.prompt.text".into(),
            json!(prompt.chars().take(PROMPT_KEPT).collect::<String>()),
        );
        let mut inner = self.lock();
        inner.last_turn = Some(turn.to_owned());
        inner.turn = Some(Open {
            trace_id: trace_id(),
            span_id: span_id(),
            start: now_nanos(),
            attributes,
            tally: crate::tally::Tally::default(),
        });
    }

    /// Ends the turn under way as `ending` says and writes its span; nothing happens without one.
    pub fn end_turn(&self, ending: Ending) {
        let mut inner = self.lock();
        let Some(mut open) = inner.turn.take() else {
            return;
        };
        open.attributes
            .insert("crab.turn.outcome".into(), json!(ending.name()));
        let failed = ending.reason().map(str::to_owned);
        if failed.is_some() {
            open.attributes
                .insert("error.type".into(), json!(ending.name()));
        }
        open.tally
            .settle(&mut open.attributes, ending.name(), failed.as_deref());
        let span = Span {
            trace_id: open.trace_id,
            span_id: open.span_id,
            parent_span_id: None,
            name: "invoke_agent".into(),
            start_time_unix_nano: open.start,
            end_time_unix_nano: now_nanos(),
            status: if failed.is_some() {
                Status::Error
            } else {
                Status::Ok
            },
            status_message: failed,
            attributes: open.attributes,
        };
        write(&mut inner, &span);
    }

    /// Writes a span named `name` that started at `start` and ends now, in the turn under way, or
    /// on its own without one, with `attributes`; it failed with `error`, its type and message,
    /// when one is given.
    pub fn record(
        &self,
        name: &str,
        start: u64,
        attributes: Map<String, Value>,
        error: Option<(&str, &str)>,
    ) {
        let mut inner = self.lock();
        let (trace, parent) = match &mut inner.turn {
            Some(open) => {
                open.tally.count(&attributes, error.map(|(kind, _)| kind));
                (open.trace_id.clone(), Some(open.span_id.clone()))
            }
            None => (trace_id(), None),
        };
        let mut attributes = attributes;
        if let Some((kind, _)) = error {
            attributes.insert("error.type".into(), json!(kind));
        }
        let span = Span {
            trace_id: trace,
            span_id: span_id(),
            parent_span_id: parent,
            name: name.to_owned(),
            start_time_unix_nano: start,
            end_time_unix_nano: now_nanos().max(start),
            status: if error.is_some() {
                Status::Error
            } else {
                Status::Ok
            },
            status_message: error.map(|(_, message)| message.to_owned()),
            attributes,
        };
        write(&mut inner, &span);
    }

    /// Counts one look at the context in the turn under way that found a reduction not worth its cost, so that nothing was done and no span was written; does nothing without a turn.
    pub fn declined(&self) {
        if let Some(open) = &mut self.lock().turn {
            open.tally.decline();
        }
    }

    /// Adds `attributes` to the span of the turn under way, replacing the ones it has under the same keys; does nothing without a turn.
    pub fn annotate_turn(&self, attributes: Map<String, Value>) {
        if let Some(open) = &mut self.lock().turn {
            open.attributes.extend(attributes);
        }
    }

    /// Writes that the reader did `what` to the turn `turn` after it ended, such as `restored`,
    /// `undone`, `retried` or `corrected`, as a span of its own.
    pub fn outcome(&self, turn: &str, what: &str) {
        self.outcome_with(turn, what, Map::new());
    }

    /// Writes that the reader thought the reply to the turn `turn` `good` or not, with what they
    /// said, `note`, as a `rated_good` or `rated_bad` outcome.
    pub fn feedback(&self, turn: &str, good: bool, note: Option<&str>) {
        let mut attributes = Map::new();
        if let Some(note) = note.filter(|note| !note.trim().is_empty()) {
            attributes.insert("crab.feedback.note".into(), json!(note));
        }
        self.outcome_with(
            turn,
            if good { "rated_good" } else { "rated_bad" },
            attributes,
        );
    }

    /// Writes the outcome `what` of the turn `turn` with `attributes` besides.
    fn outcome_with(&self, turn: &str, what: &str, attributes: Map<String, Value>) {
        let mut attributes = attributes;
        attributes.insert("gen_ai.operation.name".into(), json!("turn_outcome"));
        attributes.insert("crab.turn.id".into(), json!(turn));
        attributes.insert("crab.outcome".into(), json!(what));
        let now = now_nanos();
        let span = Span {
            trace_id: trace_id(),
            span_id: span_id(),
            parent_span_id: None,
            name: "turn_outcome".into(),
            start_time_unix_nano: now,
            end_time_unix_nano: now,
            status: Status::Ok,
            status_message: None,
            attributes,
        };
        write(&mut self.lock(), &span);
    }

    /// Writes that the reader did `what` to the turn begun last, as [`Self::outcome`] does; nothing
    /// without one.
    pub fn outcome_of_last(&self, what: &str) {
        let last = self.lock().last_turn.clone();
        if let Some(turn) = last {
            self.outcome(&turn, what);
        }
    }

    /// The trace's state, whoever held it last.
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Adds `span` as a line of the file at `path`, when there is one; a span that cannot be written
/// is dropped, since a trace never stops the conversation it records.
fn write(inner: &mut Inner, span: &Span) {
    let (Some(path), Some(history)) = (inner.path.as_deref(), inner.history.as_deref()) else {
        return;
    };
    if history.exists() {
        inner.existed = true;
    } else if inner.existed {
        return;
    }
    let Ok(line) = serde_json::to_string(span) else {
        return;
    };
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path);
    if let Ok(mut file) = file {
        let _ = writeln!(file, "{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::span::read;

    /// A folder of its own under the build directory for one test, emptied first.
    pub(crate) fn folder(name: &str) -> PathBuf {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../build/omc-trace-tests")
            .join(name);
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("made");
        root
    }

    /// A long text is kept cut with a mark of how much was left out, and an empty one is not kept.
    #[test]
    fn keeps_texts_cut() {
        let mut attributes = Map::new();
        kept_text(&mut attributes, "short", "hello");
        kept_text(&mut attributes, "empty", "  ");
        kept_text(&mut attributes, "long", &"x".repeat(TEXT_KEPT + 10));
        assert_eq!(attributes["short"], json!("hello"));
        assert!(!attributes.contains_key("empty"));
        let long = attributes["long"].as_str().unwrap_or_default();
        assert!(
            long.ends_with("… [10 more characters]"),
            "{}",
            &long[long.len() - 30..]
        );
    }

    /// Attributes added to the turn under way land on its span, replacing earlier ones of the same key, and adding them without a turn does nothing.
    #[test]
    fn annotates_the_turn_under_way() {
        let root = folder("annotated");
        let trace = Trace::new();
        std::fs::write(root.join("a.jsonl"), "").unwrap();
        trace.attach(Some(&root.join("a.jsonl")));
        let mut early = Map::new();
        early.insert("crab.prefix.tokens".into(), json!(1));
        trace.annotate_turn(early);
        let mut context = Map::new();
        context.insert("crab.prefix.tokens".into(), json!(2));
        trace.begin_turn("t-1", "hi", context);
        let mut weights = Map::new();
        weights.insert("crab.prefix.tokens".into(), json!(14_000));
        weights.insert("crab.prefix.mcp_tool_tokens".into(), json!(0));
        trace.annotate_turn(weights);
        trace.end_turn(Ending::Done);
        let spans = read(&root.join("a.spans.jsonl"));
        let turn = spans
            .iter()
            .find(|span| span.name == "invoke_agent")
            .expect("a turn span");
        assert_eq!(turn.number("crab.prefix.tokens"), Some(14_000));
        assert_eq!(turn.number("crab.prefix.mcp_tool_tokens"), Some(0));
    }

    /// A prompt that corrects the turn before marks that turn corrected with the correcting words.
    #[test]
    fn keeps_what_corrected_a_turn() {
        let root = folder("corrected");
        let trace = Trace::new();
        std::fs::write(root.join("c.jsonl"), "").unwrap();
        trace.attach(Some(&root.join("c.jsonl")));
        trace.begin_turn("t-1", "change the test", Map::new());
        trace.end_turn(Ending::Done);
        trace.begin_turn("t-2", "No, fix the code instead", Map::new());
        trace.end_turn(Ending::Done);
        let spans = read(&root.join("c.spans.jsonl"));
        let corrected = spans
            .iter()
            .find(|span| span.text("crab.outcome") == Some("corrected"))
            .expect("a corrected outcome");
        assert_eq!(corrected.text("crab.turn.id"), Some("t-1"));
        assert_eq!(
            corrected.text("crab.correction.text"),
            Some("No, fix the code instead")
        );
    }

    /// The spans of a turn land beside the history, children under the turn, the turn last
    /// with how it ended, and nothing is written while the trace is not attached.
    #[test]
    fn writes_a_turn_and_its_children() {
        let root = folder("turn");
        let history = root.join("abc.jsonl");
        let trace = Trace::new();
        trace.begin_turn("t-0", "hi", Map::new());
        trace.record("chat x", now_nanos(), Map::new(), None);
        trace.end_turn(Ending::Done);
        assert!(!spans_path(&history).exists());
        trace.attach(Some(&history));
        trace.begin_turn("t-1", "fix the build", Map::new());
        let mut attributes = Map::new();
        attributes.insert("gen_ai.operation.name".into(), json!("execute_tool"));
        trace.record(
            "execute_tool bash",
            now_nanos(),
            attributes,
            Some(("exit_code", "exit code: 1")),
        );
        trace.end_turn(Ending::Failed("overloaded".into()));
        trace.outcome("t-1", "undone");
        let spans = read(&root.join("abc.spans.jsonl"));
        assert_eq!(spans.len(), 3);
        let (tool, turn, outcome) = (&spans[0], &spans[1], &spans[2]);
        assert_eq!(tool.parent_span_id.as_deref(), Some(turn.span_id.as_str()));
        assert_eq!(tool.trace_id, turn.trace_id);
        assert!(tool.failed());
        assert_eq!(tool.text("error.type"), Some("exit_code"));
        assert_eq!(turn.text("crab.turn.id"), Some("t-1"));
        assert_eq!(turn.text("crab.turn.outcome"), Some("failed"));
        assert_eq!(turn.status_message.as_deref(), Some("overloaded"));
        assert_eq!(outcome.text("crab.outcome"), Some("undone"));
        assert!(outcome.parent_span_id.is_none());
    }

    /// A span that ends after the history it belongs to was deleted is not written, so the trace file of a deleted conversation does not come back.
    #[test]
    fn a_deleted_history_gets_no_spans_back() {
        let root = folder("deleted");
        let history = root.join("d.jsonl");
        std::fs::write(&history, "").unwrap();
        let trace = Trace::new();
        trace.attach(Some(&history));
        trace.record("chat x", now_nanos(), Map::new(), None);
        assert!(spans_path(&history).exists());
        std::fs::remove_file(&history).unwrap();
        std::fs::remove_file(spans_path(&history)).unwrap();
        trace.record("chat y", now_nanos(), Map::new(), None);
        trace.begin_turn("t-1", "hi", Map::new());
        trace.end_turn(Ending::Done);
        trace.outcome("t-1", "undone");
        assert!(!spans_path(&history).exists());
    }

    /// A trace attached to a history that does not exist yet writes its spans, and stops only once the history has existed and is gone.
    #[test]
    fn spans_of_a_history_not_created_yet_are_written() {
        let root = folder("not-yet");
        let history = root.join("n.jsonl");
        let trace = Trace::new();
        trace.attach(Some(&history));
        trace.record("chat early", now_nanos(), Map::new(), None);
        assert_eq!(read(&spans_path(&history)).len(), 1);
        std::fs::write(&history, "").unwrap();
        trace.record("chat later", now_nanos(), Map::new(), None);
        assert_eq!(read(&spans_path(&history)).len(), 2);
    }
}
