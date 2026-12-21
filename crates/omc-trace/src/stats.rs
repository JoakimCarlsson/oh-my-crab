//! Counts over exported span files that show how much work the tool calls wasted: how many calls
//! a reply makes, how often the shell stands in for a file tool, how many bash calls were
//! refused, how `edit` fails and how `write` is used. [`from_paths`] reads one or more
//! `.jsonl` files in one streaming pass each, [`Stats`] holds the numbers and [`render`] and
//! [`render_compare`] print them as aligned text, so two exports can be compared before and
//! after a change.
//!
//! Spans are read in the order they were written, and "next" always means the next span of the
//! same session in that order. Cost and token sums cover every chat span, warm-up requests
//! included; the reply, batching and per-turn figures cover the `turn` chats only.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::cost::{CostStats, GAP_LABELS, LENGTH_LABELS, Purpose, Reduced, Request, Tracker};
use crate::simulate::{ModelPrice, SimRow};

/// The names of the tools that only look at files.
const LOOKUPS: [&str; 3] = ["read", "grep", "glob"];

/// The part of a span line the counts need.
#[derive(Deserialize)]
struct Line {
    /// How the span ended: `ok` or anything else.
    #[serde(default)]
    status: String,
    /// Why it failed, when it did.
    #[serde(default)]
    status_message: Option<String>,
    /// The session it belongs to.
    #[serde(default)]
    session: Option<i64>,
    /// What is known about it.
    #[serde(default)]
    attributes: Map<String, Value>,
    /// When it started, in nanoseconds since the epoch.
    #[serde(default)]
    start_time_unix_nano: u64,
    /// When it ended, in nanoseconds since the epoch.
    #[serde(default)]
    end_time_unix_nano: u64,
}

/// Reading attributes of a span line.
impl Line {
    /// The attribute `key` as text, when it is text.
    fn text(&self, key: &str) -> Option<&str> {
        self.attributes.get(key).and_then(Value::as_str)
    }

    /// The attribute `key` as a whole number, or 0.
    fn count(&self, key: &str) -> u64 {
        self.attributes
            .get(key)
            .and_then(Value::as_u64)
            .unwrap_or(0)
    }

    /// Whether a tool span failed: its status is not `ok`, or its exit code is not zero.
    fn tool_failed(&self) -> bool {
        let bad_exit = self
            .attributes
            .get("crab.tool.exit_code")
            .and_then(Value::as_i64)
            .is_some_and(|code| code != 0);
        (!self.status.is_empty() && self.status != "ok") || bad_exit
    }
}

/// The kinds of file work a shell command can do that a file tool does too.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellKind {
    /// `grep`, `egrep`, `fgrep` or `rg`.
    Search,
    /// `sed -n`.
    RangeRead,
    /// `cat`, `head`, `tail`, `less` or `more` given a file.
    FileRead,
    /// `ls`.
    Listing,
}

/// Counts of bash calls by the shell kinds they use.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellCounts {
    /// Calls with a search.
    pub search: u64,
    /// Calls with a `sed -n` range read.
    pub range_read: u64,
    /// Calls with a file read.
    pub file_read: u64,
    /// Calls with a listing.
    pub listing: u64,
    /// Calls with any of the four, each counted once.
    pub any: u64,
}

/// Counting calls by the shell kinds they use.
impl ShellCounts {
    /// Counts one call that uses the kinds in `kinds`; a call with none is not counted.
    fn add(&mut self, kinds: &[ShellKind]) {
        if kinds.is_empty() {
            return;
        }
        self.any += 1;
        for (kind, slot) in [
            (ShellKind::Search, &mut self.search),
            (ShellKind::RangeRead, &mut self.range_read),
            (ShellKind::FileRead, &mut self.file_read),
            (ShellKind::Listing, &mut self.listing),
        ] {
            if kinds.contains(&kind) {
                *slot += 1;
            }
        }
    }
}

/// How many tool calls replies made, and how often lookups came one after the other.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Batching {
    /// Replies with 0, 1, 2, 3, 4 and 5 or more calls.
    pub histogram: [u64; 6],
    /// Replies with at least one call.
    pub replies_with_calls: u64,
    /// Calls made by those replies.
    pub calls: u64,
    /// Mean calls over the replies with at least one.
    pub mean_calls: f64,
    /// Share of those replies with exactly one call, from 0 to 1.
    pub single_share: f64,
    /// Share of those replies with three or more calls, from 0 to 1.
    pub triple_share: f64,
    /// Replies whose only call is a lookup and whose next reply's only call is one too.
    pub serial_lookup_pairs: u64,
}

/// What one tool did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolStats {
    /// The tool's name.
    pub name: String,
    /// Calls.
    pub calls: u64,
    /// Calls that failed.
    pub failures: u64,
    /// Bytes of output.
    pub output_bytes: u64,
    /// Bytes of output before the trace cut it to its kept length, from the mark the cut leaves.
    #[serde(default)]
    pub full_bytes: u64,
    /// Outputs of more than 10,000 bytes.
    #[serde(default)]
    pub over_10k: u64,
    /// Outputs of more than 30,000 bytes.
    #[serde(default)]
    pub over_30k: u64,
    /// Outputs that carry a note of being cut or saved to a file.
    #[serde(default)]
    pub cut_notes: u64,
}

/// Bash calls that did a file tool's work.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BashStats {
    /// Bash calls.
    pub calls: u64,
    /// Calls in which any command starts with one of the kinds.
    pub any_stage: ShellCounts,
    /// Calls whose whole line, after at most one leading `cd`, is one such command.
    pub bare: ShellCounts,
    /// Reads that directly follow a shell read of the same file.
    pub reads_after_shell_read: u64,
}

/// Bash calls that were turned away.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Refusals {
    /// Calls whose output starts with `Not run`.
    pub total: u64,
    /// Refusals of shell edits, by the way the text names them.
    pub shell_edits: BTreeMap<String, u64>,
    /// Refusals of reads, listings and searches.
    pub lookups: u64,
    /// Lookup refusals that were a batch refusal.
    pub lookup_batches: u64,
    /// Lookup refusals whose next turn reply made at least as many calls as the refusal named.
    pub answered_in_one_reply: u64,
    /// Lookup refusals whose next turn reply made fewer calls than the refusal named.
    pub answered_one_at_a_time: u64,
    /// Refusals per 100 bash calls.
    pub per_100_bash: f64,
    /// Refusals whose next tool span is another refused bash call.
    pub after_refusal: u64,
}

/// What `edit` did and how it failed.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EditStats {
    /// Calls.
    pub calls: u64,
    /// Calls that failed.
    pub failures: u64,
    /// Failures for want of a tag.
    pub missing_tag: u64,
    /// Failures because the file changed since the tag.
    pub stale_tag: u64,
    /// Stale-tag failures that cited tag `0000`.
    pub stale_tag_0000: u64,
    /// Failures citing a tag that was never given for the file.
    pub unknown_tag: u64,
    /// Unknown-tag failures that cited tag `0000`.
    pub unknown_tag_0000: u64,
    /// Failures from overlapping operations.
    pub overlap: u64,
    /// Failures because a line did not contain the text.
    pub text_not_found: u64,
    /// Failures of any other cause.
    pub other: u64,
    /// Calls with 1, 2, 3, 4, 5 and 6 or more operations.
    pub ops_histogram: [u64; 6],
    /// Calls that cited tag `0000`, failed or not.
    pub tag_0000_citations: u64,
}

/// What `write` did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteStats {
    /// Calls.
    pub calls: u64,
    /// Calls whose output starts with `Overwrote`.
    pub overwrote: u64,
    /// Calls whose output starts with `Created`.
    pub created: u64,
    /// Results that hint to use `edit` next time.
    pub rewrite_hints: u64,
}

/// Everything counted over one or more span files.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Stats {
    /// Distinct sessions seen.
    pub sessions: u64,
    /// Chat spans with purpose `turn`.
    pub turn_replies: u64,
    /// Chat spans with purpose `warm`.
    pub warm_replies: u64,
    /// Cost of all chat spans, in US dollars.
    pub cost_usd: f64,
    /// Input tokens of all chat spans.
    pub input_tokens: u64,
    /// Output tokens of all chat spans.
    pub output_tokens: u64,
    /// Cache-read tokens of all chat spans.
    pub cache_read_tokens: u64,
    /// Cache-write tokens of all chat spans.
    pub cache_write_tokens: u64,
    /// Median of input, cache-read and cache-write tokens over the turn chats.
    pub turn_tokens_median: u64,
    /// 90th percentile of the same.
    pub turn_tokens_p90: u64,
    /// How many calls replies made.
    pub batching: Batching,
    /// Every tool, most called first.
    pub tools: Vec<ToolStats>,
    /// Bash as a file tool.
    pub bash: BashStats,
    /// Refused bash calls.
    pub refusals: Refusals,
    /// The edit tool.
    pub edit: EditStats,
    /// The write tool.
    pub write: WriteStats,
    /// The nudges the harness added to results.
    pub tips: Tips,
    /// What the requests cost and why.
    #[serde(default)]
    pub cost: CostStats,
}

/// What the collector remembers of a tool span, for the span after it.
#[derive(Default)]
struct LastTool {
    /// Whether it was a bash call that was refused.
    refused_bash: bool,
    /// The files a bash call read through the shell.
    shell_reads: Vec<String>,
    /// How many calls the lookup refusal of a bash call named.
    lookup_named: Option<usize>,
}

/// What the collector remembers of a session.
#[derive(Default)]
struct SessionState {
    /// Whether the last turn reply's only call was a lookup.
    prev_single_lookup: bool,
    /// The calls named by lookup refusals still waiting for the next turn reply.
    pending_lookups: Vec<usize>,
    /// The last tool span.
    last_tool: Option<LastTool>,
}

/// Collects spans one at a time and works out the [`Stats`].
#[derive(Default)]
pub struct Collector {
    /// The figures so far.
    stats: Stats,
    /// Per-session memory.
    states: HashMap<i64, SessionState>,
    /// Sessions seen.
    sessions: HashSet<i64>,
    /// Input, cache-read and cache-write tokens of each turn chat.
    turn_tokens: Vec<u64>,
    /// Tools by name.
    tools: HashMap<String, ToolStats>,
    /// Cost, chains, cache and reductions.
    tracker: Tracker,
}

/// Counting what the spans show.
impl Collector {
    /// A collector with nothing counted.
    pub fn new() -> Self {
        Self::default()
    }

    /// A collector that also replays every conversation chain under each of `ceilings`, with the
    /// model `prices`.
    pub fn simulating(prices: &[ModelPrice], ceilings: &[u64]) -> Self {
        Self {
            tracker: Tracker::simulating(prices, ceilings),
            ..Self::default()
        }
    }

    /// Counts the span on one JSON line; a line that is not a span is left out.
    pub fn add_line(&mut self, line: &str) {
        let Ok(span) = serde_json::from_str::<Line>(line) else {
            return;
        };
        let session = span.session.unwrap_or(0);
        self.sessions.insert(session);
        match span.text("gen_ai.operation.name") {
            Some("chat") => self.add_chat(session, &span),
            Some("execute_tool") => self.add_tool(session, &span),
            Some("compact") => self.tracker.add_compact_span(),
            Some("invoke_agent") => self
                .tracker
                .add_declined(span.count("crab.turn.declined_reductions")),
            Some("reduce") => self.tracker.add_reduction(&Reduced {
                kind: span.text("crab.reduce.kind").unwrap_or("other"),
                cause: span.text("crab.reduce.cause"),
                before: span.count("crab.reduce.tokens_before"),
                after: span.count("crab.reduce.tokens_after"),
                saving: span
                    .attributes
                    .get("crab.reduce.predicted_saving")
                    .and_then(Value::as_f64),
                cost: span
                    .attributes
                    .get("crab.reduce.predicted_cost")
                    .and_then(Value::as_f64),
                growth: span
                    .attributes
                    .get("crab.reduce.growth_tokens")
                    .and_then(Value::as_u64),
            }),
            _ => {}
        }
    }

    /// Counts a chat span of `session`.
    fn add_chat(&mut self, session: i64, span: &Line) {
        let stats = &mut self.stats;
        let cost = span
            .attributes
            .get("crab.cost.usd")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        stats.cost_usd += cost;
        let input = span.count("gen_ai.usage.input_tokens");
        let read = span.count("crab.usage.cache_read_tokens");
        let write = span.count("crab.usage.cache_write_tokens");
        stats.input_tokens += input;
        stats.output_tokens += span.count("gen_ai.usage.output_tokens");
        stats.cache_read_tokens += read;
        stats.cache_write_tokens += write;
        self.tracker.add(&Request {
            session,
            model: span.text("gen_ai.request.model").unwrap_or(""),
            purpose: match span.text("crab.request.purpose") {
                Some("turn") => Purpose::Turn,
                Some("warm") => Purpose::Warm,
                _ => Purpose::Other,
            },
            identity: span
                .text("crab.subagent.id")
                .or_else(|| span.text("crab.warm.conversation")),
            start: span.start_time_unix_nano,
            end: span.end_time_unix_nano,
            input,
            output: span.count("gen_ai.usage.output_tokens"),
            read,
            write,
            cost,
        });
        match span.text("crab.request.purpose") {
            Some("warm") => {
                stats.warm_replies += 1;
                return;
            }
            Some("turn") => {}
            _ => return,
        }
        stats.turn_replies += 1;
        self.turn_tokens.push(input + read + write);
        let calls: Vec<&str> = span
            .attributes
            .get("crab.reply.tool_calls")
            .and_then(Value::as_array)
            .map(|names| names.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let batching = &mut stats.batching;
        batching.histogram[calls.len().min(5)] += 1;
        if !calls.is_empty() {
            batching.replies_with_calls += 1;
            batching.calls += calls.len() as u64;
        }
        let single_lookup = calls.len() == 1 && LOOKUPS.contains(&calls[0]);
        let state = self.states.entry(session).or_default();
        if single_lookup && state.prev_single_lookup {
            batching.serial_lookup_pairs += 1;
        }
        state.prev_single_lookup = single_lookup;
        for named in std::mem::take(&mut state.pending_lookups) {
            if calls.len() >= named {
                stats.refusals.answered_in_one_reply += 1;
            } else {
                stats.refusals.answered_one_at_a_time += 1;
            }
        }
    }

    /// Counts a tool span of `session`.
    fn add_tool(&mut self, session: i64, span: &Line) {
        let name = span.text("gen_ai.tool.name").unwrap_or("");
        let output = span.text("crab.tool.output").unwrap_or("");
        let failed = span.tool_failed();
        if !self.tools.contains_key(name) {
            self.tools.insert(
                name.to_string(),
                ToolStats {
                    name: name.to_string(),
                    ..ToolStats::default()
                },
            );
        }
        if let Some(entry) = self.tools.get_mut(name) {
            entry.calls += 1;
            entry.output_bytes += output.len() as u64;
            let full = full_len(output);
            entry.full_bytes += full;
            entry.over_10k += u64::from(full > 10_000);
            entry.over_30k += u64::from(full > 30_000);
            entry.cut_notes += u64::from(has_cut_note(output));
            if failed {
                entry.failures += 1;
            }
        }
        self.count_tips(name, output);
        let previous = self.states.entry(session).or_default().last_tool.take();
        let mut current = LastTool::default();
        match name {
            "bash" => self.count_bash(span, output, previous.as_ref(), &mut current),
            "read" => {
                if let Some(last) = &previous {
                    let target = span.text("crab.tool.target").unwrap_or("");
                    if last.shell_reads.iter().any(|path| same_path(path, target)) {
                        self.stats.bash.reads_after_shell_read += 1;
                    }
                }
            }
            "edit" => self.count_edit(span, output, failed),
            "write" => {
                let write = &mut self.stats.write;
                write.calls += 1;
                if output.starts_with("Overwrote") {
                    write.overwrote += 1;
                } else if output.starts_with("Created") {
                    write.created += 1;
                }
            }
            _ => {}
        }
        let state = self.states.entry(session).or_default();
        if let Some(named) = current.lookup_named {
            state.pending_lookups.push(named);
        }
        state.last_tool = Some(current);
    }

    /// Counts the tips in the `output` of a call of `tool`: a bash tip by the tool it names, the
    /// lookup-streak nudge in any tool, and a rewrite hint in a write.
    fn count_tips(&mut self, tool: &str, output: &str) {
        let tips = &mut self.stats.tips;
        if tool == "bash"
            && let Some(start) = output.find("[tip: ")
        {
            let tip = &output[start..];
            let named = ["read", "grep", "glob"]
                .into_iter()
                .filter_map(|name| tip.find(&format!("`{name}`")).map(|at| (at, name)))
                .min();
            match named {
                Some((_, "read")) => tips.read += 1,
                Some((_, "grep")) => tips.grep += 1,
                Some((_, "glob")) => tips.glob += 1,
                _ => {}
            }
        }
        if output.contains("replies in a row made one lookup each") {
            tips.lookup_streak += 1;
        }
        if tool == "write" && output.contains("next time") && output.contains("edit") {
            self.stats.write.rewrite_hints += 1;
        }
    }

    /// Counts a bash call and notes in `current` what the next span needs to know of it;
    /// `previous` is the tool span before it in the session.
    fn count_bash(
        &mut self,
        span: &Line,
        output: &str,
        previous: Option<&LastTool>,
        current: &mut LastTool,
    ) {
        let command = span.text("crab.tool.target").unwrap_or("");
        let bash = &mut self.stats.bash;
        bash.calls += 1;
        let commands = split_commands(command);
        let mut kinds: Vec<ShellKind> = Vec::new();
        for stages in &commands {
            let Some(first) = stages.first() else {
                continue;
            };
            if let Some(kind) = stage_kind(first) {
                if !kinds.contains(&kind) {
                    kinds.push(kind);
                }
                if matches!(kind, ShellKind::FileRead | ShellKind::RangeRead)
                    && let Some(path) = stage_file(first)
                {
                    current.shell_reads.push(path.to_string());
                }
            }
        }
        bash.any_stage.add(&kinds);
        let rest = match commands.split_first() {
            Some((head, tail)) if !tail.is_empty() && is_cd(head) => tail,
            _ => &commands[..],
        };
        if let [stages] = rest
            && let [only] = stages.as_slice()
            && let Some(kind) = stage_kind(only)
        {
            bash.bare.add(&[kind]);
        }
        if output.starts_with("Not run") {
            let refusals = &mut self.stats.refusals;
            refusals.total += 1;
            current.refused_bash = true;
            if previous.is_some_and(|last| last.refused_bash) {
                refusals.after_refusal += 1;
            }
            if output.contains("nothing on this line ran") {
                *refusals
                    .shell_edits
                    .entry(refusal_kind(output))
                    .or_insert(0) += 1;
            } else {
                refusals.lookups += 1;
                if output.contains("every command on this line only reads files") {
                    refusals.lookup_batches += 1;
                }
                current.lookup_named = Some(calls_named(output));
            }
        }
    }

    /// Counts an edit call that ended with `output` and, when `failed`, why.
    fn count_edit(&mut self, span: &Line, output: &str, failed: bool) {
        let arguments = span.text("crab.tool.arguments").unwrap_or("");
        let (ops, cited) = edit_shape(arguments);
        let edit = &mut self.stats.edit;
        edit.calls += 1;
        if ops > 0 {
            edit.ops_histogram[ops.min(6) - 1] += 1;
        }
        if cited {
            edit.tag_0000_citations += 1;
        }
        if !failed {
            return;
        }
        edit.failures += 1;
        let message = span
            .status_message
            .as_deref()
            .filter(|text| !text.is_empty())
            .unwrap_or(output);
        if message.contains("needs the tag") {
            edit.missing_tag += 1;
        } else if message.contains("has changed since it was read") {
            edit.stale_tag += 1;
            if message.contains("\"0000\"") {
                edit.stale_tag_0000 += 1;
            }
        } else if message.contains("was never given for this file") {
            edit.unknown_tag += 1;
            if message.contains("\"0000\"") {
                edit.unknown_tag_0000 += 1;
            }
        } else if message.contains("overlap") {
            edit.overlap += 1;
        } else if message.contains("does not contain") {
            edit.text_not_found += 1;
        } else {
            edit.other += 1;
        }
    }

    /// The figures over every line added.
    pub fn finish(mut self) -> Stats {
        let mut stats = std::mem::take(&mut self.stats);
        stats.sessions = self.sessions.len() as u64;
        self.turn_tokens.sort_unstable();
        stats.turn_tokens_median = percentile(&self.turn_tokens, 0.5);
        stats.turn_tokens_p90 = percentile(&self.turn_tokens, 0.9);
        let batching = &mut stats.batching;
        if batching.replies_with_calls > 0 {
            let with_calls = batching.replies_with_calls as f64;
            batching.mean_calls = batching.calls as f64 / with_calls;
            batching.single_share = batching.histogram[1] as f64 / with_calls;
            let three_plus: u64 = batching.histogram[3..].iter().sum();
            batching.triple_share = three_plus as f64 / with_calls;
        }
        let mut tools: Vec<ToolStats> = self.tools.into_values().collect();
        tools.sort_by(|a, b| b.calls.cmp(&a.calls).then_with(|| a.name.cmp(&b.name)));
        stats.tools = tools;
        stats.refusals.per_100_bash = percent(stats.refusals.total, stats.bash.calls);
        stats.cost = self.tracker.finish();
        stats
    }
}

/// The value at rank `p` (from 0 to 1, nearest rank) of the sorted `values`, or 0 when empty.
fn percentile(values: &[u64], p: f64) -> u64 {
    if values.is_empty() {
        return 0;
    }
    let rank = ((values.len() as f64 * p).ceil() as usize).clamp(1, values.len());
    values[rank - 1]
}

/// How many calls a lookup refusal names: the occurrences of the `read` and `grep` call
/// examples plus each "and again with", or the N of "Send all N calls" when none are shown;
/// at least 1.
fn calls_named(output: &str) -> usize {
    let shown = output.matches("`read` with {").count()
        + output.matches("`grep` with {").count()
        + output.matches("and again with").count();
    if shown > 0 {
        return shown;
    }
    output
        .split_once("Send all ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(1)
        .max(1)
}

/// Nudges the harness added to results, counted by kind.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tips {
    /// Bash results whose tip names `read`.
    pub read: u64,
    /// Bash results whose tip names `grep`.
    pub grep: u64,
    /// Bash results whose tip names `glob`.
    pub glob: u64,
    /// Results of any tool that say replies in a row made one lookup each.
    pub lookup_streak: u64,
}

/// The way a refusal text names the shell edit it turned away: the words in parentheses after
/// "through the shell", without backticks; `other` when the text has none.
fn refusal_kind(output: &str) -> String {
    /// The text a refusal puts before the parenthesised kind of shell edit.
    const MARK: &str = "through the shell (";
    let Some(start) = output.find(MARK) else {
        return "other".to_string();
    };
    let rest = &output[start + MARK.len()..];
    let end = rest
        .find("), which")
        .or_else(|| rest.find(')'))
        .unwrap_or(rest.len());
    rest[..end].replace('`', "")
}

/// How many operations an edit call's arguments hold and whether any file cites tag `0000`.
/// Arguments that were cut short and do not parse are scanned as text instead.
fn edit_shape(arguments: &str) -> (usize, bool) {
    if let Ok(Value::Object(root)) = serde_json::from_str::<Value>(arguments) {
        let files = root.get("files").and_then(Value::as_array);
        let mut ops = 0;
        let mut cited = false;
        for file in files.into_iter().flatten() {
            ops += file
                .get("ops")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            cited |= file.get("tag").and_then(Value::as_str) == Some("0000");
        }
        return (ops, cited);
    }
    (
        arguments.matches("\"op\":\"").count(),
        arguments.contains("\"tag\":\"0000\""),
    )
}

/// Whether a read `target` (a path, possibly with a `:from-to` range) names the file `path`,
/// allowing one of them to be relative to a directory the other spells out.
fn same_path(path: &str, target: &str) -> bool {
    let target = match target.rsplit_once(':') {
        Some((file, range))
            if range
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b'-' || b == b',') =>
        {
            file
        }
        _ => target,
    };
    let a = path.trim_start_matches("./");
    let b = target.trim_start_matches("./");
    if a.is_empty() || b.is_empty() {
        return false;
    }
    a == b
        || a.strip_suffix(b).is_some_and(|rest| rest.ends_with('/'))
        || b.strip_suffix(a).is_some_and(|rest| rest.ends_with('/'))
}

/// Splits a shell line into commands at `;`, `&&`, `||` and newlines, and each command into
/// stages at `|`. Single and double quotes and backslash escapes keep their text together.
/// Limits: no parsing of `$(...)`, backticks, subshells, braces, `&` or `|&`; after a
/// here-document marker (`<<`) the line ends at the next newline, so the document body is
/// dropped; empty commands and stages are dropped.
pub fn split_commands(line: &str) -> Vec<Vec<&str>> {
    let bytes = line.as_bytes();
    let mut commands: Vec<Vec<&str>> = Vec::new();
    let mut stages: Vec<&str> = Vec::new();
    let mut start = 0;
    let mut quote: Option<u8> = None;
    let mut heredoc = false;
    let mut stopped = false;
    let mut i = 0;
    while i < bytes.len() {
        let byte = bytes[i];
        if let Some(open) = quote {
            if byte == b'\\' && open == b'"' {
                i += 1;
            } else if byte == open {
                quote = None;
            }
            i += 1;
            continue;
        }
        match byte {
            b'\\' => i += 1,
            b'\'' | b'"' => quote = Some(byte),
            b'<' if bytes.get(i + 1) == Some(&b'<') => {
                heredoc = true;
                i += 1;
            }
            b'\n' | b';' => {
                push_stage(&mut stages, &line[start..i]);
                commands.push(std::mem::take(&mut stages));
                start = i + 1;
                if heredoc && byte == b'\n' {
                    stopped = true;
                    break;
                }
            }
            b'&' | b'|' if bytes.get(i + 1) == Some(&byte) => {
                push_stage(&mut stages, &line[start..i]);
                commands.push(std::mem::take(&mut stages));
                i += 1;
                start = i + 1;
            }
            b'|' => {
                push_stage(&mut stages, &line[start..i]);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    if !stopped {
        push_stage(&mut stages, &line[start..]);
    }
    commands.push(stages);
    commands.retain(|stages| !stages.is_empty());
    commands
}

/// Adds `text`, trimmed, to `stages` unless it is empty.
fn push_stage<'a>(stages: &mut Vec<&'a str>, text: &'a str) {
    let text = text.trim();
    if !text.is_empty() {
        stages.push(text);
    }
}

/// The words of a stage after leading `NAME=value` assignments.
fn words(stage: &str) -> Vec<&str> {
    let mut words: Vec<&str> = stage.split_whitespace().collect();
    let assignments = words
        .iter()
        .take_while(|word| {
            word.split_once('=').is_some_and(|(name, _)| {
                !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            })
        })
        .count();
    words.drain(..assignments);
    words
}

/// Whether a word is an option rather than an argument.
fn is_flag(word: &str) -> bool {
    word.starts_with('-') && word.len() > 1
}

/// Whether a word is a redirection or a pipe fragment, not an argument.
fn is_redirect(word: &str) -> bool {
    word.contains('>') || word.starts_with('<') || word.starts_with('|')
}

/// A command word without its directory.
fn base_name(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

/// The file a stage names: its last argument that is not an option, a redirection or the value
/// of `-n`/`-c` of `head` and `tail`. For `sed` the first such argument is the script, so a file
/// needs a second one.
fn stage_file(stage: &str) -> Option<&str> {
    let words = words(stage);
    let name = base_name(words.first()?);
    let mut arguments: Vec<&str> = Vec::new();
    let mut skip = false;
    for word in &words[1..] {
        if skip {
            skip = false;
        } else if (*word == "-n" || *word == "-c") && matches!(name, "head" | "tail") {
            skip = true;
        } else if !is_flag(word) && !is_redirect(word) {
            arguments.push(word);
        }
    }
    if name == "sed" && arguments.len() < 2 {
        return None;
    }
    let file = arguments.last()?;
    Some(file.trim_matches(|c| c == '\'' || c == '"'))
}

/// The kind of file work a stage does, when it is one.
pub fn stage_kind(stage: &str) -> Option<ShellKind> {
    let words = words(stage);
    let name = base_name(words.first()?);
    match name {
        "grep" | "egrep" | "fgrep" | "rg" => Some(ShellKind::Search),
        "ls" => Some(ShellKind::Listing),
        "sed" => words[1..]
            .iter()
            .any(|w| {
                w.starts_with('-') && !w.starts_with("--") && w.contains('n') && !w.contains('i')
            })
            .then_some(ShellKind::RangeRead),
        "cat" | "head" | "tail" | "less" | "more" => {
            (!stage.contains("<<") && stage_file(stage).is_some()).then_some(ShellKind::FileRead)
        }
        _ => None,
    }
}

/// Whether a command, given as its stages, is a lone `cd`.
fn is_cd(stages: &[&str]) -> bool {
    matches!(stages, [only] if words(only).first() == Some(&"cd"))
}

/// Reads the spans of the files at `paths`, one pass over each, and counts them together.
///
/// # Errors
///
/// Returns the error of the first file that cannot be opened or read.
pub fn from_paths<P: AsRef<Path>>(paths: &[P]) -> io::Result<Stats> {
    let mut collector = Collector::new();
    for path in paths {
        feed(&mut collector, BufReader::new(File::open(path)?))?;
    }
    Ok(collector.finish())
}

/// Reads the spans of the files at `paths` twice: once to derive each model's prices, then to
/// count them with every conversation chain replayed under each of `ceilings` (see
/// [`crate::simulate`]); the figures are those of [`from_paths`] with the replay in
/// `cost.simulation`.
///
/// # Errors
///
/// Returns the error of the first file that cannot be opened or read.
pub fn simulate_paths<P: AsRef<Path>>(paths: &[P], ceilings: &[u64]) -> io::Result<Stats> {
    let first = from_paths(paths)?;
    let mut collector = Collector::simulating(&first.cost.prices, ceilings);
    for path in paths {
        feed(&mut collector, BufReader::new(File::open(path)?))?;
    }
    Ok(collector.finish())
}

/// Reads the span lines of `reader` and counts them.
///
/// # Errors
///
/// Returns the error of the first failed read.
pub fn from_reader<R: BufRead>(reader: R) -> io::Result<Stats> {
    let mut collector = Collector::new();
    feed(&mut collector, reader)?;
    Ok(collector.finish())
}

/// Adds every line of `reader` to `collector`, reusing one buffer for the lines.
fn feed<R: BufRead>(collector: &mut Collector, mut reader: R) -> io::Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
        collector.add_line(line.trim_end());
    }
}

/// `part` over `whole` as a percentage, or 0 when `whole` is 0.
fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 * 100.0 / whole as f64
    }
}

/// Whole tokens as thousands with one decimal, such as `203.4k`.
fn thousands(tokens: u64) -> String {
    format!("{:.1}k", tokens as f64 / 1000.0)
}

/// The length of a tool output before the trace cut it: its own length, plus the characters the
/// mark `… [N more characters]` at its end says were left out.
fn full_len(output: &str) -> u64 {
    let len = output.len() as u64;
    let Some(body) = output.strip_suffix(" more characters]") else {
        return len;
    };
    let Some(at) = body.rfind("… [") else {
        return len;
    };
    body[at + "… [".len()..]
        .parse::<u64>()
        .map_or(len, |more| len + more)
}

/// The phrases with which a tool says it cut an output or saved the whole of it to a file.
const CUT_NOTES: [&str; 7] = [
    "truncated",
    "results cut at",
    "report cut",
    "more lines remain",
    "the whole output is in",
    "lines left out",
    "bytes in all",
];

/// Whether `output` carries a note that it was cut or saved to a file. The trace keeps only the
/// start of a long output, so a note near its end is not seen.
fn has_cut_note(output: &str) -> bool {
    CUT_NOTES.iter().any(|note| output.contains(note))
}

/// The text of the figures, one section per group, aligned.
pub fn render(stats: &Stats) -> String {
    let mut out = String::new();
    let b = &stats.batching;
    let _ = writeln!(out, "Totals");
    let _ = writeln!(out, "  sessions            {}", stats.sessions);
    let _ = writeln!(out, "  turn replies        {}", stats.turn_replies);
    let _ = writeln!(out, "  warm replies        {}", stats.warm_replies);
    let _ = writeln!(out, "  cost (usd)          {:.2}", stats.cost_usd);
    let _ = writeln!(out, "  input tokens        {}", stats.input_tokens);
    let _ = writeln!(out, "  output tokens       {}", stats.output_tokens);
    let _ = writeln!(out, "  cache read tokens   {}", stats.cache_read_tokens);
    let _ = writeln!(out, "  cache write tokens  {}", stats.cache_write_tokens);
    let _ = writeln!(
        out,
        "  tokens per turn     median {}  p90 {}",
        stats.turn_tokens_median, stats.turn_tokens_p90
    );
    let _ = writeln!(out, "\nBatching (tool calls per turn reply)");
    for (label, count) in ["0", "1", "2", "3", "4", "5+"].iter().zip(b.histogram) {
        let _ = writeln!(out, "  {label:<3}{count:>8}");
    }
    let _ = writeln!(
        out,
        "  mean calls per reply with calls  {:.2}",
        b.mean_calls
    );
    let _ = writeln!(
        out,
        "  exactly one call                 {:.1}%",
        b.single_share * 100.0
    );
    let _ = writeln!(
        out,
        "  three or more calls              {:.1}%",
        b.triple_share * 100.0
    );
    let _ = writeln!(
        out,
        "  serial lookup pairs              {}",
        b.serial_lookup_pairs
    );
    let _ = writeln!(out, "\nTools");
    let width = stats
        .tools
        .iter()
        .map(|t| t.name.len())
        .max()
        .unwrap_or(0)
        .max(6)
        + 2;
    let _ = writeln!(
        out,
        "  {:<width$}{:>8}{:>10}{:>14}{:>14}{:>8}{:>8}{:>6}",
        "tool", "calls", "failures", "output bytes", "full bytes", ">10k", ">30k", "cut"
    );
    for tool in &stats.tools {
        let name = if tool.name.is_empty() {
            "(none)"
        } else {
            &tool.name
        };
        let _ = writeln!(
            out,
            "  {:<width$}{:>8}{:>10}{:>14}{:>14}{:>8}{:>8}{:>6}",
            name,
            tool.calls,
            tool.failures,
            tool.output_bytes,
            tool.full_bytes,
            tool.over_10k,
            tool.over_30k,
            tool.cut_notes
        );
    }
    let bash = &stats.bash;
    let _ = writeln!(out, "\nBash as a file tool ({} calls)", bash.calls);
    let _ = writeln!(
        out,
        "  {:<18}{:>8}{:>8}{:>10}{:>8}",
        "", "any", "%", "bare", "%"
    );
    let rows = [
        ("shell search", bash.any_stage.search, bash.bare.search),
        (
            "shell range read",
            bash.any_stage.range_read,
            bash.bare.range_read,
        ),
        (
            "shell file read",
            bash.any_stage.file_read,
            bash.bare.file_read,
        ),
        ("shell listing", bash.any_stage.listing, bash.bare.listing),
        ("any of these", bash.any_stage.any, bash.bare.any),
    ];
    for (label, any, bare) in rows {
        let _ = writeln!(
            out,
            "  {:<18}{:>8}{:>7.1}%{:>10}{:>7.1}%",
            label,
            any,
            percent(any, bash.calls),
            bare,
            percent(bare, bash.calls)
        );
    }
    let _ = writeln!(
        out,
        "  reads right after a shell read of that file  {}",
        bash.reads_after_shell_read
    );
    let r = &stats.refusals;
    let _ = writeln!(out, "\nRefused bash calls");
    let _ = writeln!(out, "  total                 {}", r.total);
    let _ = writeln!(out, "  per 100 bash calls    {:.1}", r.per_100_bash);
    let _ = writeln!(out, "  after a refusal       {}", r.after_refusal);
    let _ = writeln!(out, "  read/list/search      {}", r.lookups);
    let _ = writeln!(out, "    batches           {}", r.lookup_batches);
    let _ = writeln!(
        out,
        "    answered in one reply        {}",
        r.answered_in_one_reply
    );
    let _ = writeln!(
        out,
        "    answered one call at a time  {}",
        r.answered_one_at_a_time
    );
    let _ = writeln!(
        out,
        "  shell edits           {}",
        r.shell_edits.values().sum::<u64>()
    );
    for (kind, count) in &r.shell_edits {
        let _ = writeln!(out, "    {kind:<42}{count:>6}");
    }
    let e = &stats.edit;
    let _ = writeln!(out, "\nEdit");
    let _ = writeln!(out, "  calls                 {}", e.calls);
    let _ = writeln!(
        out,
        "  failures              {} ({:.1}%)",
        e.failures,
        percent(e.failures, e.calls)
    );
    let _ = writeln!(out, "    missing tag         {}", e.missing_tag);
    let _ = writeln!(
        out,
        "    stale tag           {} (cited 0000: {})",
        e.stale_tag, e.stale_tag_0000
    );
    let _ = writeln!(
        out,
        "    unknown tag         {} (cited 0000: {})",
        e.unknown_tag, e.unknown_tag_0000
    );
    let _ = writeln!(out, "    overlap             {}", e.overlap);
    let _ = writeln!(out, "    text not found      {}", e.text_not_found);
    let _ = writeln!(out, "    other               {}", e.other);
    let _ = writeln!(out, "  calls citing tag 0000 {}", e.tag_0000_citations);
    let ops: Vec<String> = ["1", "2", "3", "4", "5", "6+"]
        .iter()
        .zip(e.ops_histogram)
        .map(|(label, count)| format!("{label}:{count}"))
        .collect();
    let _ = writeln!(out, "  operations per call   {}", ops.join("  "));
    let w = &stats.write;
    let _ = writeln!(out, "\nWrite");
    let _ = writeln!(out, "  calls                 {}", w.calls);
    let _ = writeln!(
        out,
        "  overwrote             {} ({:.1}%)",
        w.overwrote,
        percent(w.overwrote, w.calls)
    );
    let _ = writeln!(
        out,
        "  created               {} ({:.1}%)",
        w.created,
        percent(w.created, w.calls)
    );
    let _ = writeln!(out, "  rewrite hints         {}", w.rewrite_hints);
    let t = &stats.tips;
    let _ = writeln!(out, "\nTips");
    let _ = writeln!(
        out,
        "  bash tips             read {}  grep {}  glob {}",
        t.read, t.grep, t.glob
    );
    let _ = writeln!(out, "  lookup streak tips    {}", t.lookup_streak);
    render_cost(&mut out, stats);
    out
}

/// Writes the sections on what the requests cost: by model and purpose, the conversations, the
/// context sizes, the cache misses and the reductions.
fn render_cost(out: &mut String, stats: &Stats) {
    let cost = &stats.cost;
    let _ = writeln!(
        out,
        "\nCost by model (recorded in the trace; no prices are inferred)"
    );
    let width = cost
        .models
        .iter()
        .map(|m| m.model.len())
        .max()
        .unwrap_or(0)
        .max(5)
        + 2;
    let _ = writeln!(
        out,
        "  {:<width$}{:>8}{:>12}{:>12}{:>14}{:>14}{:>11}{:>11}{:>10}{:>8}",
        "model",
        "requests",
        "input",
        "output",
        "cache read",
        "cache write",
        "cost",
        "turn cost",
        "warm cost",
        "warm n"
    );
    for m in &cost.models {
        let name = if m.model.is_empty() {
            "(none)"
        } else {
            &m.model
        };
        let _ = writeln!(
            out,
            "  {:<width$}{:>8}{:>12}{:>12}{:>14}{:>14}{:>11.2}{:>11.2}{:>10.2}{:>8}",
            name,
            m.requests,
            m.input_tokens,
            m.output_tokens,
            m.cache_read_tokens,
            m.cache_write_tokens,
            m.cost_usd,
            m.turn.cost_usd,
            m.warm.cost_usd,
            m.warm.requests
        );
    }
    let _ = writeln!(out, "\nCost by purpose");
    for (label, split) in [
        ("turn", &cost.turn),
        ("warm", &cost.warm),
        ("other", &cost.other),
    ] {
        let _ = writeln!(
            out,
            "  {label:<8}{:>8} requests{:>12.2} usd{:>7.1}%",
            split.requests,
            split.cost_usd,
            if stats.cost_usd > 0.0 {
                split.cost_usd * 100.0 / stats.cost_usd
            } else {
                0.0
            }
        );
    }
    let _ = writeln!(
        out,
        "  per session   mean {:.2}  median {:.2} usd",
        cost.session_mean_usd, cost.session_median_usd
    );
    render_chains(out, cost);
    render_context(out, stats);
    render_cache(out, cost);
    render_reductions(out, stats);
    render_simulation(out, stats);
}

/// Writes the section on conversations: how many, how long, and where their contexts start and
/// peak.
fn render_chains(out: &mut String, cost: &CostStats) {
    let c = &cost.chains;
    let _ = writeln!(
        out,
        "\nConversations (chains of requests; {} named in the trace, {} rebuilt by the cache rule)",
        c.identified,
        c.count - c.identified
    );
    let _ = writeln!(out, "  chains                {}", c.count);
    let lengths: Vec<String> = LENGTH_LABELS
        .iter()
        .zip(c.lengths)
        .map(|(label, n)| format!("{label}:{n}"))
        .collect();
    let _ = writeln!(out, "  length                {}", lengths.join("  "));
    let _ = writeln!(out, "  longest               {} requests", c.longest);
    let _ = writeln!(
        out,
        "  start context         mean {}  median {}",
        thousands(c.start_mean),
        thousands(c.start_median)
    );
    let _ = writeln!(
        out,
        "  peak context          mean {}  median {}  max {}",
        thousands(c.peak_mean),
        thousands(c.peak_median),
        thousands(c.peak_max)
    );
}

/// Writes the section on the size of the contexts and the share of requests and cost in each
/// band.
fn render_context(out: &mut String, stats: &Stats) {
    let context = &stats.cost.context;
    let _ = writeln!(
        out,
        "\nContext per request (input + cache read + cache write)"
    );
    let _ = writeln!(
        out,
        "  median {}  p90 {}  max {}  growth per reply (median) {}",
        thousands(context.median),
        thousands(context.p90),
        thousands(context.max),
        thousands(context.median_growth)
    );
    let requests: u64 = context.bands.iter().map(|b| b.requests).sum();
    let total: f64 = context.bands.iter().map(|b| b.cost_usd).sum();
    let _ = writeln!(
        out,
        "  {:<10}{:>10}{:>9}{:>12}{:>9}",
        "band", "requests", "%", "cost", "%"
    );
    for band in &context.bands {
        let share = if total > 0.0 {
            band.cost_usd * 100.0 / total
        } else {
            0.0
        };
        let _ = writeln!(
            out,
            "  {:<10}{:>10}{:>8.1}%{:>12.2}{:>8.1}%",
            band.label,
            band.requests,
            percent(band.requests, requests),
            band.cost_usd,
            share
        );
    }
}

/// Writes the section on cache misses, partial rewrites and warm-up requests.
fn render_cache(out: &mut String, cost: &CostStats) {
    let c = &cost.cache;
    let _ = writeln!(
        out,
        "\nCache misses (read under half the previous context of the chain)"
    );
    let _ = writeln!(out, "  requests judged       {}", c.judged);
    let _ = writeln!(
        out,
        "  misses                {} ({:.1}%), {} of them warm-ups",
        c.misses,
        percent(c.misses, c.judged),
        c.warm_misses
    );
    let _ = writeln!(out, "  tokens written        {}", c.miss_write_tokens);
    let _ = writeln!(out, "  recorded cost         {:.2} usd", c.miss_cost_usd);
    let _ = writeln!(out, "  idle gap before       misses      hits");
    for (index, label) in GAP_LABELS.iter().enumerate() {
        let _ = writeln!(
            out,
            "    {label:<18}{:>8}{:>10}",
            c.miss_gaps[index], c.hit_gaps[index]
        );
    }
    let _ = writeln!(
        out,
        "  partial rewrites      {} ({} without a gap, writing {} tokens for {:.2} usd)",
        c.partial_rewrites, c.partial_rewrites_no_gap, c.partial_write_tokens, c.partial_cost_usd
    );
    let _ = writeln!(
        out,
        "  warm requests         {} costing {:.2} usd",
        cost.warm.requests, cost.warm.cost_usd
    );
    for m in cost.models.iter().filter(|m| m.warm.requests > 0) {
        let _ = writeln!(
            out,
            "    {:<28}{:>8}{:>10.2} usd",
            m.model, m.warm.requests, m.warm.cost_usd
        );
    }
}

/// Writes the section on the steps that made a context smaller.
fn render_reductions(out: &mut String, stats: &Stats) {
    let r = &stats.cost.reductions;
    let _ = writeln!(out, "\nReductions");
    let _ = writeln!(
        out,
        "  recorded              {}",
        r.recorded.iter().map(|k| k.count).sum::<u64>()
    );
    for kind in &r.recorded {
        let _ = writeln!(
            out,
            "    {:<10}{:>8}   tokens before {}  after {}  (mean {} → {})",
            kind.kind,
            kind.count,
            kind.tokens_before,
            kind.tokens_after,
            thousands(kind.tokens_before.checked_div(kind.count).unwrap_or(0)),
            thousands(kind.tokens_after.checked_div(kind.count).unwrap_or(0))
        );
        if kind.predicted > 0 {
            let _ = writeln!(
                out,
                "              expected saving {:.1}M token-reads, cost {:.1}M ({} spans), growth {} a reply",
                kind.predicted_saving / 1e6,
                kind.predicted_cost / 1e6,
                kind.predicted,
                thousands(
                    kind.growth_tokens
                        .checked_div(kind.growth_spans)
                        .unwrap_or(0)
                )
            );
        }
    }
    if !r.causes.is_empty() {
        let causes: Vec<String> = r.causes.iter().map(|(c, n)| format!("{c}:{n}")).collect();
        let _ = writeln!(out, "  by cause              {}", causes.join("  "));
    }
    let _ = writeln!(
        out,
        "  weighed and declined  {} (the gate found a reduction would not pay)",
        r.declined
    );
    let _ = writeln!(out, "  compact spans         {}", r.compact_spans);
    let _ = writeln!(
        out,
        "  falls of over 20%     {}   tokens before {}  after {}",
        r.inferred, r.inferred_before, r.inferred_after
    );
    let tools: u64 = stats.tools.iter().map(|t| t.calls).sum();
    let over_10k: u64 = stats.tools.iter().map(|t| t.over_10k).sum();
    let over_30k: u64 = stats.tools.iter().map(|t| t.over_30k).sum();
    let notes: u64 = stats.tools.iter().map(|t| t.cut_notes).sum();
    let _ = writeln!(out, "\nTool output weight");
    let _ = writeln!(
        out,
        "  outputs over 10k bytes {}  over 30k bytes {}  with a cut or spill note {}  (of {} calls)",
        over_10k, over_30k, notes, tools
    );
}

/// Writes the ceiling replay: what it assumes, the prices it used, the sensitivity over the
/// ceilings when there are several, and the model and chain figures of the main ceiling.
fn render_simulation(out: &mut String, stats: &Stats) {
    let rows = &stats.cost.simulation;
    let Some(main) = rows
        .iter()
        .find(|row| row.ceiling == 200_000)
        .or_else(|| rows.first())
    else {
        return;
    };
    let _ = writeln!(out, "\nCeiling simulation (A MODEL, NOT A MEASUREMENT)");
    let _ = writeln!(
        out,
        "  Every conversation chain is replayed request by request under the harness's reduction gate"
    );
    let _ = writeln!(
        out,
        "  on its recorded context sizes. It assumes the conversation would have continued the same way"
    );
    let _ = writeln!(
        out,
        "  after a reduction: the same replies, tool outputs, growth and cache misses."
    );
    let _ = writeln!(
        out,
        "  A reduction leaves prefix + 4,500 + 20,000 tokens, and is charged its rewrite at the write"
    );
    let _ = writeln!(
        out,
        "  price, one read of the context before it and a 3,000-token summary at the write price."
    );
    let _ = writeln!(
        out,
        "  The window is assumed to be 1,000,000 tokens, so a context is reduced at 850k whatever it costs."
    );
    let width = stats
        .cost
        .prices
        .iter()
        .map(|p| p.model.len())
        .max()
        .unwrap_or(0)
        .max(5)
        + 2;
    let _ = writeln!(
        out,
        "  prices derived from the spans, usd per million tokens"
    );
    let _ = writeln!(
        out,
        "    {:<width$}{:>10}{:>10}{:>8}  source",
        "model", "read", "write", "ratio"
    );
    for p in &stats.cost.prices {
        let ratio = if p.read > 0.0 { p.write / p.read } else { 0.0 };
        let _ = writeln!(
            out,
            "    {:<width$}{:>10.3}{:>10.3}{:>8.1}  {}",
            p.model,
            p.read * 1e6,
            p.write * 1e6,
            ratio,
            p.source
        );
    }
    if rows.len() > 1 {
        let _ = writeln!(out, "\n  Sensitivity to the ceiling");
        let _ = writeln!(
            out,
            "    {:<9}{:>12}{:>12}{:>11}{:>8}{:>12}{:>10}",
            "ceiling", "recorded", "simulated", "saving", "%", "reductions", "declined"
        );
        for row in rows {
            render_sim_row(out, row);
        }
    }
    let _ = writeln!(
        out,
        "\n  Cold reductions (the request was a cache miss, so only the summary cost; included above)"
    );
    for row in rows {
        let _ = writeln!(
            out,
            "    {:<9}{:>6} of {:>6} reductions, expected gain {:>9.2}",
            thousands(row.ceiling),
            row.cold_reductions,
            row.reductions,
            row.cold_saving_usd
        );
    }
    let _ = writeln!(
        out,
        "    Only summaries are modelled: the lossless leaving out of old tool outputs is not, and the"
    );
    let _ = writeln!(
        out,
        "    trace does not say whether a request is in the middle of a turn, which the harness never"
    );
    let _ = writeln!(
        out,
        "    summarizes at a cache miss. A summary costs the summarizing model's input and output prices."
    );
    let _ = writeln!(out, "\n  Ceiling {}", thousands(main.ceiling));
    if rows.len() == 1 {
        let _ = writeln!(
            out,
            "    {:<9}{:>12}{:>12}{:>11}{:>8}{:>12}{:>10}",
            "ceiling", "recorded", "simulated", "saving", "%", "reductions", "declined"
        );
        render_sim_row(out, main);
    }
    let _ = writeln!(
        out,
        "    requests left as recorded for want of a price: {}",
        main.unpriced_requests
    );
    let _ = writeln!(
        out,
        "    {:<width$}{:>12}{:>12}{:>11}",
        "model", "recorded", "simulated", "saving"
    );
    for m in &main.models {
        let _ = writeln!(
            out,
            "    {:<width$}{:>12.2}{:>12.2}{:>11.2}",
            m.model,
            m.recorded_usd,
            m.simulated_usd,
            m.recorded_usd - m.simulated_usd
        );
    }
    let _ = writeln!(out, "    the ten dearest chains");
    let _ = writeln!(
        out,
        "    {:<width$}{:<10}{:>7}{:>11}{:>11}{:>11}{:>11}{:>6}",
        "model", "name", "reqs", "recorded", "simulated", "peak rec", "peak sim", "cuts"
    );
    for c in &main.chains {
        let _ = writeln!(
            out,
            "    {:<width$}{:<10}{:>7}{:>11.2}{:>11.2}{:>11}{:>11}{:>6}",
            c.model,
            c.name.as_deref().unwrap_or("-"),
            c.requests,
            c.recorded_usd,
            c.simulated_usd,
            thousands(c.recorded_peak),
            thousands(c.simulated_peak),
            c.reductions
        );
    }
}

/// Writes one line of the ceiling table for `row`.
fn render_sim_row(out: &mut String, row: &SimRow) {
    let _ = writeln!(
        out,
        "    {:<9}{:>12.2}{:>12.2}{:>11.2}{:>7.1}%{:>12}{:>10}",
        thousands(row.ceiling),
        row.recorded_usd,
        row.simulated_usd,
        row.saving_usd(),
        row.saving_percent(),
        row.reductions,
        row.declined
    );
}

/// The headline figures of `stats` as label and value, in the order the comparison shows them.
pub fn headline(stats: &Stats) -> Vec<(&'static str, f64)> {
    let bash = stats.bash.calls;
    let per_bash = |n: u64| percent(n, bash);
    let replies = stats.turn_replies;
    let per_session_of = |n: u64| {
        if stats.sessions == 0 {
            0.0
        } else {
            n as f64 / stats.sessions as f64
        }
    };
    let per_session = per_session_of(replies);
    let total_calls: u64 = stats.tools.iter().map(|t| t.calls).sum();
    let per_reply = |n: u64| {
        if replies == 0 {
            0.0
        } else {
            n as f64 / replies as f64
        }
    };
    let bands = &stats.cost.context.bands;
    let band_cost: f64 = bands.iter().map(|b| b.cost_usd).sum();
    let above_200k: f64 = bands.iter().skip(2).map(|b| b.cost_usd).sum();
    let over_10k: u64 = stats.tools.iter().map(|t| t.over_10k).sum();
    vec![
        ("mean calls per reply", stats.batching.mean_calls),
        ("single-call share %", stats.batching.single_share * 100.0),
        (
            "serial lookup pairs /100 replies",
            percent(stats.batching.serial_lookup_pairs, replies),
        ),
        (
            "shell search /100 bash",
            per_bash(stats.bash.any_stage.search),
        ),
        (
            "shell range read /100 bash",
            per_bash(stats.bash.any_stage.range_read),
        ),
        (
            "shell file read /100 bash",
            per_bash(stats.bash.any_stage.file_read),
        ),
        (
            "shell listing /100 bash",
            per_bash(stats.bash.any_stage.listing),
        ),
        ("refusals /100 bash", stats.refusals.per_100_bash),
        ("refusal after refusal", stats.refusals.after_refusal as f64),
        (
            "edit failure rate %",
            percent(stats.edit.failures, stats.edit.calls),
        ),
        ("tag 0000 citations", stats.edit.tag_0000_citations as f64),
        (
            "overwrites /100 writes",
            percent(stats.write.overwrote, stats.write.calls),
        ),
        (
            "lookup refusals /100 bash",
            percent(stats.refusals.lookups, bash),
        ),
        (
            "lookup refusals answered in one reply %",
            percent(
                stats.refusals.answered_in_one_reply,
                stats.refusals.answered_in_one_reply + stats.refusals.answered_one_at_a_time,
            ),
        ),
        (
            "lookup streak tips /100 replies",
            percent(stats.tips.lookup_streak, replies),
        ),
        ("cost (usd)", stats.cost_usd),
        ("turn replies per session", per_session),
        ("tool calls per session", per_session_of(total_calls)),
        (
            "cache-read tokens per session",
            per_session_of(stats.cache_read_tokens),
        ),
        ("cost per session, mean (usd)", stats.cost.session_mean_usd),
        (
            "cost per session, median (usd)",
            stats.cost.session_median_usd,
        ),
        (
            "cache-read tokens per reply",
            per_reply(stats.cache_read_tokens),
        ),
        ("context median (tokens)", stats.cost.context.median as f64),
        ("context p90 (tokens)", stats.cost.context.p90 as f64),
        (
            "cost above 200k context %",
            if band_cost > 0.0 {
                above_200k * 100.0 / band_cost
            } else {
                0.0
            },
        ),
        (
            "cache misses /100 replies",
            percent(stats.cost.cache.misses, replies),
        ),
        (
            "cache-write tokens per reply",
            per_reply(stats.cache_write_tokens),
        ),
        (
            "warm cost share %",
            if stats.cost_usd > 0.0 {
                stats.cost.warm.cost_usd * 100.0 / stats.cost_usd
            } else {
                0.0
            },
        ),
        (
            "reductions per session",
            per_session_of(stats.cost.reductions.total()),
        ),
        (
            "declined reductions per session",
            per_session_of(stats.cost.reductions.declined),
        ),
        (
            "tool outputs over 10k /100 calls",
            percent(over_10k, total_calls),
        ),
    ]
}

/// The headline figures of several exports side by side, the first as the baseline, with the
/// difference of each later one from it. `named` pairs a label for each export with its figures.
pub fn render_compare(named: &[(&str, &Stats)]) -> String {
    let mut out = String::new();
    let columns: Vec<Vec<(&'static str, f64)>> = named.iter().map(|(_, s)| headline(s)).collect();
    let _ = write!(out, "{:<42}", "");
    for (label, _) in named {
        let _ = write!(out, "{:>COLUMN$}", shorten(label));
    }
    for (label, _) in named.iter().skip(1) {
        let _ = write!(out, "{:>COLUMN$}", format!("d {}", shorten(label)));
    }
    out.push('\n');
    let Some(first) = columns.first() else {
        return out;
    };
    for (row, (label, base)) in first.iter().enumerate() {
        let _ = write!(out, "{label:<42}");
        for column in &columns {
            let _ = write!(out, "{:>COLUMN$.2}", column[row].1);
        }
        for column in columns.iter().skip(1) {
            let _ = write!(out, "{:>+COLUMN$.2}", column[row].1 - base);
        }
        out.push('\n');
    }
    out
}

/// The width of a column of the comparison: room for a stem of 20 characters after a `d `.
const COLUMN: usize = 24;

/// The longest stem, in characters, shown whole in a column heading.
const STEM_SHOWN: usize = 20;

/// The name of the file at `label` without its directory and extension, cut from the left to its
/// last 20 characters only when it is longer than that.
fn shorten(label: &str) -> String {
    let stem = Path::new(label)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(label);
    let count = stem.chars().count();
    stem.chars()
        .skip(count.saturating_sub(STEM_SHOWN))
        .collect()
}

#[cfg(test)]
/// Tests of reading span files into statistics and rendering them.
mod tests {
    use super::*;

    /// One chat span line with the calls it made.
    fn chat(session: i64, purpose: &str, calls: &[&str], cost: f64) -> String {
        let names: Vec<String> = calls.iter().map(|c| format!("\"{c}\"")).collect();
        format!(
            r#"{{"status":"ok","session":{session},"attributes":{{"gen_ai.operation.name":"chat","crab.request.purpose":"{purpose}","gen_ai.usage.input_tokens":10,"gen_ai.usage.output_tokens":5,"crab.usage.cache_read_tokens":100,"crab.usage.cache_write_tokens":1,"crab.cost.usd":{cost},"crab.reply.tool_calls":[{}]}}}}"#,
            names.join(",")
        )
    }

    /// One tool span line whose status message is its output.
    fn tool(
        session: i64,
        name: &str,
        target: &str,
        status: &str,
        output: &str,
        args: &str,
    ) -> String {
        let attributes = serde_json::json!({
            "gen_ai.operation.name": "execute_tool",
            "gen_ai.tool.name": name,
            "crab.tool.target": target,
            "crab.tool.output": output,
            "crab.tool.arguments": args,
        });
        serde_json::json!({
            "status": status,
            "session": session,
            "status_message": output,
            "attributes": attributes,
        })
        .to_string()
    }

    /// The stats of the given lines.
    fn run(lines: &[String]) -> Stats {
        from_reader(lines.join("\n").as_bytes()).unwrap()
    }

    /// Totals and batching figures are counted.
    #[test]
    fn totals_and_batching() {
        let stats = run(&[
            chat(1, "turn", &["read"], 1.0),
            chat(1, "turn", &["grep"], 0.5),
            chat(1, "turn", &["read", "edit", "bash"], 0.5),
            chat(2, "turn", &[], 0.0),
            chat(2, "warm", &[], 2.0),
        ]);
        assert_eq!(stats.sessions, 2);
        assert_eq!(stats.turn_replies, 4);
        assert_eq!(stats.warm_replies, 1);
        assert!((stats.cost_usd - 4.0).abs() < 1e-9);
        assert_eq!(stats.cache_read_tokens, 500);
        assert_eq!(stats.turn_tokens_median, 111);
        assert_eq!(stats.batching.histogram, [1, 2, 0, 1, 0, 0]);
        assert_eq!(stats.batching.replies_with_calls, 3);
        assert!((stats.batching.mean_calls - 5.0 / 3.0).abs() < 1e-9);
        assert_eq!(stats.batching.serial_lookup_pairs, 1);
    }

    /// Serial pairs of calls are only counted within one session.
    #[test]
    fn serial_pairs_stay_in_a_session() {
        let stats = run(&[
            chat(1, "turn", &["read"], 0.0),
            chat(2, "turn", &["read"], 0.0),
            chat(1, "turn", &["glob"], 0.0),
        ]);
        assert_eq!(stats.batching.serial_lookup_pairs, 1);
    }

    /// Tool rows count calls, failures and bytes.
    #[test]
    fn tools_count_failures_and_bytes() {
        let stats = run(&[
            tool(1, "bash", "ls", "ok", "abc", "{}"),
            tool(1, "bash", "ls", "error", "de", "{}"),
            tool(1, "read", "a.rs:1-", "ok", "x", "{}"),
        ]);
        assert_eq!(stats.tools[0].name, "bash");
        assert_eq!(stats.tools[0].calls, 2);
        assert_eq!(stats.tools[0].failures, 1);
        assert_eq!(stats.tools[0].output_bytes, 5);
    }

    /// The pipeline splitter keeps quotes and pipes inside words.
    #[test]
    fn splitter_respects_quotes_and_pipes() {
        assert_eq!(
            split_commands("cd x && grep -n 'a;b' f"),
            vec![vec!["cd x"], vec!["grep -n 'a;b' f"]]
        );
        assert_eq!(
            split_commands("cargo test | grep ok"),
            vec![vec!["cargo test", "grep ok"]]
        );
        assert_eq!(
            split_commands("a || b; c\nd"),
            vec![vec!["a"], vec!["b"], vec!["c"], vec!["d"]]
        );
        assert_eq!(
            split_commands("echo \"a && b\""),
            vec![vec!["echo \"a && b\""]]
        );
        assert_eq!(
            split_commands("cat <<EOF > f\nbody; rm\nEOF"),
            vec![vec!["cat <<EOF > f"]]
        );
    }

    /// Stages of a pipeline are classified.
    #[test]
    fn classifies_stages() {
        assert_eq!(stage_kind("rg -n foo src"), Some(ShellKind::Search));
        assert_eq!(stage_kind("sed -n '1,5p' f.rs"), Some(ShellKind::RangeRead));
        assert_eq!(stage_kind("sed -i s/a/b/ f.rs"), None);
        assert_eq!(stage_kind("head -n 5 f.rs"), Some(ShellKind::FileRead));
        assert_eq!(stage_kind("cat"), None);
        assert_eq!(stage_kind("cat <<EOF > f"), None);
        assert_eq!(stage_kind("ls -la"), Some(ShellKind::Listing));
        assert_eq!(stage_kind("FOO=1 /bin/ls"), Some(ShellKind::Listing));
    }

    /// A shell call doing a file tool's work is counted as such.
    #[test]
    fn bash_as_file_tool() {
        let stats = run(&[
            tool(1, "bash", "cd x && grep foo f", "ok", "", "{}"),
            tool(1, "bash", "cargo test | grep ok", "ok", "", "{}"),
            tool(1, "bash", "ls; cat a.rs", "ok", "", "{}"),
            tool(1, "bash", "cargo build", "ok", "", "{}"),
        ]);
        let bash = &stats.bash;
        assert_eq!(bash.calls, 4);
        assert_eq!(bash.any_stage.search, 1);
        assert_eq!(bash.any_stage.listing, 1);
        assert_eq!(bash.any_stage.file_read, 1);
        assert_eq!(bash.any_stage.any, 2);
        assert_eq!(bash.bare.any, 1);
        assert_eq!(bash.bare.search, 1);
    }

    /// A read after a shell read is counted.
    #[test]
    fn read_after_shell_read() {
        let stats = run(&[
            tool(1, "bash", "sed -n '1,9p' src/a.rs", "ok", "", "{}"),
            tool(1, "read", "src/a.rs:1-", "ok", "", "{}"),
            tool(1, "bash", "cat src/b.rs", "ok", "", "{}"),
            tool(1, "read", "src/c.rs", "ok", "", "{}"),
        ]);
        assert_eq!(stats.bash.reads_after_shell_read, 1);
    }

    /// Refusals are counted.
    #[test]
    fn refusals() {
        let edit = "Not run, nothing on this line ran: it edits a file in the working directory through the shell (`sed -i`), which skips";
        let look = "Not run: use grep";
        let stats = run(&[
            tool(1, "bash", "sed -i x f", "ok", edit, "{}"),
            tool(1, "bash", "sed -i x f", "ok", edit, "{}"),
            tool(1, "bash", "cat f", "ok", look, "{}"),
            tool(1, "bash", "true", "ok", "fine", "{}"),
        ]);
        let r = &stats.refusals;
        assert_eq!(r.total, 3);
        assert_eq!(r.shell_edits["sed -i"], 2);
        assert_eq!(r.lookups, 1);
        assert_eq!(r.after_refusal, 2);
        assert!((r.per_100_bash - 75.0).abs() < 1e-9);
    }

    /// Edit causes and shapes are counted.
    #[test]
    fn edit_causes_and_shapes() {
        let two =
            r#"{"files":[{"path":"a","tag":"0000","ops":[{"op":"replace"},{"op":"delete"}]}]}"#;
        let one = r#"{"files":[{"path":"a","tag":"1A2B","ops":[{"op":"replace"}]}]}"#;
        let cut = r#"{"files":[{"tag":"0000","ops":[{"op":"#;
        let stale = "a has changed since it was read (you cited tag \"0000\", it is now 1)";
        let stats = run(&[
            tool(1, "edit", "", "error", stale, two),
            tool(
                1,
                "edit",
                "",
                "error",
                "invalid arguments: a needs the tag",
                one,
            ),
            tool(
                1,
                "edit",
                "",
                "error",
                "a: operations on 1-1 and 1-1 overlap",
                one,
            ),
            tool(
                1,
                "edit",
                "",
                "error",
                "a: line 3 does not contain \"x\"",
                one,
            ),
            tool(1, "edit", "", "error", "boom", cut),
            tool(1, "edit", "", "ok", "done", one),
        ]);
        let e = &stats.edit;
        assert_eq!((e.calls, e.failures), (6, 5));
        assert_eq!((e.stale_tag, e.stale_tag_0000), (1, 1));
        assert_eq!(
            (e.missing_tag, e.overlap, e.text_not_found, e.other),
            (1, 1, 1, 1)
        );
        assert_eq!(e.tag_0000_citations, 2);
        assert_eq!(e.ops_histogram, [4, 1, 0, 0, 0, 0]);
    }

    /// The refusal text of a shell write is recognised.
    #[test]
    fn new_shell_write_refusal_text_is_recognised() {
        let new = "Not run, nothing on this line ran: it writes a file the file tools manage through the shell (`tee`), which skips";
        let stats = run(&[tool(1, "bash", "x", "ok", new, "{}")]);
        assert_eq!(stats.refusals.shell_edits["tee"], 1);
        assert_eq!(stats.refusals.lookups, 0);
    }

    /// Lookup refusals are counted by form and answer.
    #[test]
    fn lookup_refusals_by_form_and_answer() {
        let single = "Not run: it only reads a file. Call `read` with {\"path\":\"a\"} instead.";
        let batch = "Not run: every command on this line only reads files. Call `read` with {\"path\":\"a\"} and again with {\"path\":\"b\"}. Send all 2 calls together in ONE reply";
        let stats = run(&[
            tool(1, "bash", "cat a", "ok", single, "{}"),
            chat(1, "turn", &["read"], 0.0),
            tool(1, "bash", "cat a b", "ok", batch, "{}"),
            chat(1, "turn", &["read"], 0.0),
            tool(1, "bash", "cat a b", "ok", batch, "{}"),
            chat(1, "turn", &["read", "read"], 0.0),
        ]);
        let r = &stats.refusals;
        assert_eq!((r.lookups, r.lookup_batches), (3, 2));
        assert_eq!((r.answered_in_one_reply, r.answered_one_at_a_time), (2, 1));
        assert_eq!(calls_named("Send all 4 calls together"), 4);
    }

    /// An unknown tag falls in its own bucket.
    #[test]
    fn unknown_tag_has_its_own_bucket() {
        let text = "a: tag \"0000\" was never given for this file; tags come from the header";
        let stats = run(&[tool(1, "edit", "", "error", text, "{}")]);
        let e = &stats.edit;
        assert_eq!((e.unknown_tag, e.unknown_tag_0000, e.other), (1, 1, 0));
    }

    /// Tips and hints are counted.
    #[test]
    fn tips_and_hints_are_counted() {
        let stats = run(&[
            tool(
                1,
                "bash",
                "x",
                "ok",
                "out\n[tip: the `grep` tool searches, not `read`]",
                "{}",
            ),
            tool(1, "bash", "x", "ok", "[tip: `glob` finds]", "{}"),
            tool(
                1,
                "read",
                "a",
                "ok",
                "3 replies in a row made one lookup each",
                "{}",
            ),
            tool(
                1,
                "write",
                "a",
                "ok",
                "Overwrote a; next time use edit",
                "{}",
            ),
        ]);
        let t = &stats.tips;
        assert_eq!((t.read, t.grep, t.glob, t.lookup_streak), (0, 1, 1, 1));
        assert_eq!(stats.write.rewrite_hints, 1);
    }

    /// The tool table widens for long names.
    #[test]
    fn tool_table_fits_long_names() {
        let name = "mcp__browser__browser_screenshot";
        let stats = run(&[tool(1, name, "", "ok", "", "{}")]);
        let text = render(&stats);
        let row = text.lines().find(|l| l.contains(name)).unwrap();
        let head = text.lines().find(|l| l.contains("output bytes")).unwrap();
        assert_eq!(row.len(), head.len());
    }

    /// Writes are counted.
    #[test]
    fn writes() {
        let stats = run(&[
            tool(1, "write", "", "ok", "Overwrote a", "{}"),
            tool(1, "write", "", "ok", "Created b", "{}"),
        ]);
        assert_eq!(
            (
                stats.write.calls,
                stats.write.overwrote,
                stats.write.created
            ),
            (2, 1, 1)
        );
    }

    /// The report renders and compares.
    #[test]
    fn renders_and_compares() {
        let stats = run(&[chat(1, "turn", &["read"], 1.0)]);
        let text = render(&stats);
        assert!(text.contains("Batching") && text.contains("100.0%"));
        let both = render_compare(&[("base", &stats), ("new", &stats)]);
        assert!(both.contains("mean calls per reply") && both.contains("+0.00"));
    }

    /// One chat span line with a model, a purpose, an optional subagent id, times in seconds and
    /// tokens.
    fn timed(purpose: &str, sub: Option<&str>, at: (u64, u64), tokens: (u64, u64, u64)) -> String {
        let identity = sub
            .map(|id| format!(r#""crab.subagent.id":"{id}","#))
            .unwrap_or_default();
        format!(
            r#"{{"status":"ok","session":1,"start_time_unix_nano":{},"end_time_unix_nano":{},"attributes":{{{identity}"gen_ai.operation.name":"chat","gen_ai.request.model":"m","crab.request.purpose":"{purpose}","gen_ai.usage.input_tokens":{},"gen_ai.usage.output_tokens":1,"crab.usage.cache_read_tokens":{},"crab.usage.cache_write_tokens":{},"crab.cost.usd":1.0}}}}"#,
            at.0 * 1_000_000_000,
            at.1 * 1_000_000_000,
            tokens.0,
            tokens.1,
            tokens.2
        )
    }

    /// Requests of the span lines are grouped, judged and priced in the report.
    #[test]
    fn cost_sections_follow_the_spans() {
        let stats = run(&[
            timed("turn", None, (0, 1), (4, 0, 100_000)),
            timed("turn", Some("2.1"), (2, 3), (4, 0, 30_000)),
            timed("turn", None, (10, 11), (4, 100_004, 1_000)),
            timed("warm", None, (4_000, 4_001), (4, 0, 101_000)),
        ]);
        assert_eq!(stats.cost.chains.count, 2);
        assert_eq!(stats.cost.chains.identified, 1);
        assert_eq!(stats.cost.cache.misses, 1);
        assert_eq!(stats.cost.cache.warm_misses, 1);
        assert_eq!(stats.cost.warm.requests, 1);
        assert_eq!(stats.cost.models[0].cache_write_tokens, 232_000);
        let text = render(&stats);
        for heading in [
            "Cost by model",
            "Conversations",
            "Context per request",
            "Cache misses",
            "Reductions",
            "Tool output weight",
        ] {
            assert!(text.contains(heading), "{heading}");
        }
    }

    /// Reduce spans are counted by kind with their sizes, and a compaction counts once.
    #[test]
    fn reduce_spans_are_counted() {
        let reduce = |kind: &str, before: u64, after: u64| {
            format!(
                r#"{{"status":"ok","session":1,"attributes":{{"gen_ai.operation.name":"reduce","crab.reduce.kind":"{kind}","crab.reduce.tokens_before":{before},"crab.reduce.tokens_after":{after}}}}}"#
            )
        };
        let compact =
            r#"{"status":"ok","session":1,"attributes":{"gen_ai.operation.name":"compact"}}"#;
        let stats = run(&[
            reduce("prune", 300, 200),
            reduce("compact", 400, 40),
            compact.to_string(),
        ]);
        assert_eq!(stats.cost.reductions.recorded_total(), 2);
        assert_eq!(stats.cost.reductions.total(), 2);
        assert_eq!(stats.cost.reductions.compact_spans, 1);
    }

    /// Outputs over 10k and 30k bytes are counted from the cut mark, with the notes.
    #[test]
    fn output_weight_uses_the_cut_mark() {
        let big = format!("{}… [12000 more characters]", "a".repeat(4000));
        let huge = format!("{}… [40000 more characters]", "a".repeat(4000));
        let stats = run(&[
            tool(1, "bash", "x", "ok", &big, "{}"),
            tool(1, "bash", "x", "ok", &huge, "{}"),
            tool(
                1,
                "bash",
                "x",
                "ok",
                "[stdout truncated: 5 bytes in all]",
                "{}",
            ),
            tool(1, "read", "x", "ok", "small", "{}"),
        ]);
        let bash = &stats.tools[0];
        assert_eq!((bash.over_10k, bash.over_30k, bash.cut_notes), (2, 1, 1));
        assert_eq!(stats.tools[1].over_10k, 0);
        assert_eq!(full_len(&big), big.len() as u64 + 12_000);
    }

    /// The comparison heading shows the file stem, cut from the left only past 20 characters.
    #[test]
    fn compare_heading_shows_the_stem() {
        assert_eq!(shorten("/a/b/line.jsonl"), "line");
        assert_eq!(
            shorten("crab-traces-1797778312.jsonl"),
            "ab-traces-1797778312"
        );
        assert_eq!(shorten("x/exactly-twenty-chars.jsonl").len(), 20);
    }

    /// Reduce spans carry the gate's figures and turn spans the declined weighings.
    #[test]
    fn reductions_carry_the_gates_figures() {
        let reduce = r#"{"status":"ok","session":1,"attributes":{"gen_ai.operation.name":"reduce","crab.reduce.kind":"compact","crab.reduce.cause":"grew","crab.reduce.tokens_before":210000,"crab.reduce.tokens_after":60000,"crab.reduce.predicted_saving":9000000.0,"crab.reduce.predicted_cost":600000.0,"crab.reduce.growth_tokens":1200}}"#;
        let turn = r#"{"status":"ok","session":1,"attributes":{"gen_ai.operation.name":"invoke_agent","crab.turn.declined_reductions":3}}"#;
        let stats = run(&[reduce.to_string(), turn.to_string()]);
        let r = &stats.cost.reductions;
        assert_eq!(r.declined, 3);
        assert_eq!(r.causes["grew"], 1);
        let kind = &r.recorded[0];
        assert_eq!((kind.tokens_before, kind.tokens_after), (210_000, 60_000));
        assert_eq!((kind.predicted, kind.growth_tokens), (1, 1_200));
        assert_eq!(kind.predicted_saving, 9_000_000.0);
        let text = render(&stats);
        assert!(text.contains("weighed and declined  3"));
        assert!(text.contains("expected saving 9.0M"));
    }

    /// A collector that simulates replays a growing chain and reports each ceiling of a sweep.
    #[test]
    fn a_collector_replays_a_chain_under_a_sweep() {
        let mut lines = vec![timed("turn", None, (0, 1), (4, 0, 36_000))];
        let mut context = 36_004;
        for step in 1..90 {
            lines.push(timed(
                "turn",
                None,
                (step * 10, step * 10 + 1),
                (4, context, 4_000),
            ));
            context += 4_004;
        }
        let first = run(&lines);
        assert_eq!(first.cost.prices[0].source, "write");
        let ceilings = crate::simulate::SWEEP;
        let mut collector = Collector::simulating(&first.cost.prices, &ceilings);
        for line in &lines {
            collector.add_line(line);
        }
        let stats = collector.finish();
        let rows = &stats.cost.simulation;
        assert_eq!(rows.len(), 5);
        assert!(rows.iter().all(|row| row.recorded_usd == stats.cost_usd));
        assert!(rows[2].reductions >= 1);
        assert!(rows[2].simulated_usd < rows[2].recorded_usd);
        assert_eq!(rows[2].chains.len(), 1);
        let text = render(&stats);
        assert!(text.contains("Sensitivity to the ceiling"));
        assert!(text.contains("Cold reductions"));
        assert_eq!(rows[2].cold_reductions, 0);
        assert!(text.contains("lossless leaving out of old tool outputs is not"));
    }
}
