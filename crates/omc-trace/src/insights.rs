//! How the conversations of a project went, worked out from their spans: what the agents did
//! and how long it took, what it cost, which commands keep failing, where an agent went round in
//! circles, which instructions the reader keeps typing again, which errors end turns, which
//! questions the reader always answers the same way and which turns the reader took back; each
//! finding with what to ask an agent so it is fixed for good. Nothing here asks a model; every
//! figure comes from the spans.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::span::Span;

/// How many times a command must fail, over every conversation, to be a finding.
const FAILING_TIMES: u32 = 3;

/// How many times in one turn the same command or the edits of one file must fail to count as going round in circles.
const RETRY_TIMES: u32 = 3;

/// How many conversations an instruction must be typed in to count as repeated.
const PROMPT_SESSIONS: usize = 3;

/// How long an instruction must be, in characters, to count; shorter ones are nudges such as "continue".
const PROMPT_LENGTH: usize = 24;

/// How many times a turn must end with the same error to be a finding.
const ERROR_TIMES: u32 = 2;

/// How many times the reader must allow the same kind of call to be asked about it no more.
const ALLOWED_TIMES: u32 = 3;

/// How many turns the reader must take back for it to be a finding.
const REVERTED_TIMES: u32 = 2;

/// How long a command must take on average, in milliseconds, over at least [`SLOW_RUNS`] runs, to be a finding.
const SLOW_MILLIS: u64 = 60_000;

/// How many runs a slow command needs to be a finding.
const SLOW_RUNS: u32 = 3;

/// How many characters of evidence a finding quotes at most.
const QUOTE: usize = 200;

/// How many of the costliest conversations, and of the slowest calls, a report names.
const NAMED_TOP: usize = 5;

/// How many conversations a finding names at most.
const NAMED: usize = 5;

/// One conversation as the analysis sees it.
pub struct Conversation<'a> {
    /// The number the program that keeps it knows it by.
    pub number: u64,
    /// What it is called.
    pub title: &'a str,
    /// Its spans, in the order they ended.
    pub spans: &'a [Span],
}

/// How the conversations of a project went.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Report {
    /// How many conversations it covers.
    pub sessions: u32,
    /// How many turns the agents ran.
    pub turns: u32,
    /// How many of those ended in failure.
    pub failed_turns: u32,
    /// How many tools the agents used.
    pub tools: u32,
    /// How many of those failed.
    pub failed_tools: u32,
    /// How many requests went to models.
    pub requests: u32,
    /// How many of those failed and were tried again or given up.
    pub failed_requests: u32,
    /// How long the models took to answer, in milliseconds, summed.
    pub model_millis: u64,
    /// How long the tools took, in milliseconds, summed.
    pub tool_millis: u64,
    /// How many times a conversation was compacted.
    pub compactions: u32,
    /// How many times the reader was asked for permission.
    pub permission_asks: u32,
    /// How many of those the reader refused.
    pub permission_denied: u32,
    /// How many turns the reader took back afterwards: put the files back or undid what it changed.
    pub reverted_turns: u32,
    /// How many test runs the agents made.
    pub test_runs: u32,
    /// How many of those failed.
    pub test_failures: u32,
    /// What the requests cost at list prices, in US dollars, when any were priced.
    pub cost_usd: Option<f64>,
    /// The tools used, by kind, the most used first.
    pub kinds: Vec<KindTally>,
    /// The slowest tool calls, the slowest first.
    pub slowest: Vec<SlowCall>,
    /// What to change, the most pressing first.
    pub findings: Vec<Finding>,
    /// The conversations that cost the most, the costliest first.
    pub costly: Vec<Costly>,
    /// How good the turns were, in all and by what ran them.
    #[serde(default)]
    pub quality: crate::quality::Quality,
}

/// How often the agents used tools of one kind, how often they failed and how long they took.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct KindTally {
    /// The kind: `read`, `edit`, `search`, `execute`, `fetch` or `other`.
    pub kind: String,
    /// How many uses there were.
    pub calls: u32,
    /// How many of them failed.
    pub failed: u32,
    /// How long they took, in milliseconds, summed.
    pub millis: u64,
}

/// One slow tool call.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlowCall {
    /// The tool.
    pub tool: String,
    /// What it worked on.
    pub target: String,
    /// How long it took, in milliseconds.
    pub millis: u64,
    /// The conversation it was in.
    pub session: u64,
}

/// Something that keeps going wrong or keeps being repeated, with what to do about it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    /// What kind of finding it is: `failing_command`, `retries`, `repeated_prompt`, `turn_errors`, `always_allowed`, `reverted_turns` or `slow_command`.
    pub kind: String,
    /// How pressing it is, from 1 (worth a look) to 3 (costing every session).
    pub severity: u8,
    /// What was found, in a line.
    pub title: String,
    /// The evidence: the error it ends with, the words repeated.
    pub detail: String,
    /// The conversations it was seen in, the most affected first.
    pub sessions: Vec<Seen>,
    /// What to ask an agent so it is fixed for good.
    pub prompt: String,
}

/// A conversation a finding was seen in.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seen {
    /// The conversation's number.
    pub session: u64,
    /// What it is called.
    pub title: String,
    /// How many times it was seen there.
    pub count: u32,
}

/// What one conversation cost.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Costly {
    /// The conversation's number.
    pub session: u64,
    /// What it is called.
    pub title: String,
    /// What it cost, in US dollars.
    pub cost_usd: f64,
    /// How many turns it had.
    pub turns: u32,
}

/// The kind a tool is counted under.
fn kind_of(tool: &str) -> &'static str {
    match tool {
        "read" | "skill" => "read",
        "edit" | "write" | "ast_edit" => "edit",
        "grep" | "glob" | "ast_grep" | "lsp" | "web_search" => "search",
        "bash" | "eval" => "execute",
        "fetch" => "fetch",
        _ => "other",
    }
}

/// `target` without the note the harness adds after it in brackets, such as why an edit was
/// turned down, so the same file or command is one target however it went.
fn bare_target(target: &str) -> &str {
    target.split(" [").next().unwrap_or(target).trim()
}

/// The program and first word of a command line, which tell runs of the same command apart
/// from runs of others: setting variables, changing folder and `&&` before it left out, so
/// `cd crates && CARGO_TARGET_DIR=build cargo test -p x` is `cargo test`.
pub(crate) fn command_key(command: &str) -> Option<String> {
    let last = command.rsplit("&&").next().unwrap_or(command);
    let words: Vec<&str> = last
        .split_whitespace()
        .skip_while(|word| word.contains('=') && !word.starts_with('-'))
        .collect();
    let program = *words.first()?;
    if program == "cd" {
        return None;
    }
    let program = program.rsplit('/').next().unwrap_or(program);
    match words.get(1).filter(|word| !word.starts_with('-')) {
        Some(sub) => Some(format!("{program} {sub}")),
        None => Some(program.to_owned()),
    }
}

/// Whether the command known as `key` runs tests.
pub(crate) fn is_test(key: &str) -> bool {
    key.split_whitespace()
        .any(|word| word == "test" || word == "pytest" || word == "jest" || word == "vitest")
}

/// `text` on one line, cut to [`QUOTE`] characters.
fn quoted(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(QUOTE) {
        Some((cut, _)) => format!("{}…", &flat[..cut]),
        None => flat,
    }
}

/// `words` with case and spacing evened out, so the same instruction typed twice matches.
fn even(words: &str) -> String {
    words
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// How pressing a finding seen `times` times over `sessions` conversations is.
fn severity(times: u32, sessions: usize) -> u8 {
    match (times, sessions) {
        (times, sessions) if times >= 10 || sessions >= 5 => 3,
        (times, sessions) if times >= 5 || sessions >= 3 => 2,
        _ => 1,
    }
}

/// How many times something was seen in each conversation, by number.
type Counts = BTreeMap<u64, u32>;

/// Notes one sighting in conversation `session`.
fn note(counts: &mut Counts, session: u64) {
    *counts.entry(session).or_default() += 1;
}

/// The conversations of `counts` named for a finding, the most affected first.
fn named(counts: &Counts, titles: &HashMap<u64, &str>) -> Vec<Seen> {
    let mut seen: Vec<Seen> = counts
        .iter()
        .map(|(session, count)| Seen {
            session: *session,
            title: titles.get(session).copied().unwrap_or_default().to_owned(),
            count: *count,
        })
        .collect();
    seen.sort_by(|a, b| b.count.cmp(&a.count).then(b.session.cmp(&a.session)));
    seen.truncate(NAMED);
    seen
}

/// `n` with `one` or `many` after it, as English counts.
fn counted(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// What one tool call said about itself.
struct Call<'a> {
    /// The tool.
    tool: &'a str,
    /// What it worked on.
    target: &'a str,
    /// The exit code of a command, when it was one.
    exit: Option<i64>,
    /// Why it failed, as `error.type` says, when it did.
    error: Option<&'a str>,
    /// What it failed with.
    message: Option<&'a str>,
}

impl<'a> Call<'a> {
    /// The call `span` records, when it records a tool call.
    fn of(span: &'a Span) -> Option<Self> {
        (span.operation() == "execute_tool").then(|| Self {
            tool: span.text("gen_ai.tool.name").unwrap_or("?"),
            target: bare_target(span.text("crab.tool.target").unwrap_or_default()),
            exit: span.number("crab.tool.exit_code"),
            error: span.text("error.type"),
            message: span.status_message.as_deref(),
        })
    }

    /// Whether it failed in a way worth counting: not turned down before it ran.
    fn failed(&self) -> bool {
        self.error.is_some_and(|kind| kind != "refused")
    }
}

/// The line of `output` that says best why a command failed: the first that speaks of an
/// error, else its last line.
fn error_line(output: &str) -> String {
    let lines: Vec<&str> = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    lines
        .iter()
        .find(|line| {
            let lower = line.to_lowercase();
            lower.contains("error") || lower.contains("failed") || lower.contains("not found")
        })
        .or(lines.last())
        .map(|line| quoted(line))
        .unwrap_or_default()
}

/// Works out how `conversations` went.
pub fn analyse(conversations: &[Conversation<'_>]) -> Report {
    let titles: HashMap<u64, &str> = conversations
        .iter()
        .map(|seen| (seen.number, seen.title))
        .collect();
    let mut report = Report {
        sessions: conversations.len() as u32,
        ..Report::default()
    };
    let mut kinds: BTreeMap<&'static str, KindTally> = BTreeMap::new();
    let mut failing: BTreeMap<String, (Counts, String)> = BTreeMap::new();
    let mut retries: BTreeMap<String, Counts> = BTreeMap::new();
    let mut prompts: BTreeMap<String, (Counts, String)> = BTreeMap::new();
    let mut errors: BTreeMap<String, Counts> = BTreeMap::new();
    let mut allowed: BTreeMap<String, Counts> = BTreeMap::new();
    let mut reverted: Counts = Counts::new();
    let mut slow: BTreeMap<String, (Counts, u64, u32)> = BTreeMap::new();
    let mut slowest: Vec<SlowCall> = Vec::new();
    let mut costly: Vec<Costly> = Vec::new();
    let mut cost_seen = false;
    let mut total_cost = 0.0;
    for conversation in conversations {
        let number = conversation.number;
        let mut cost = 0.0;
        let mut turns = 0;
        let mut repeated: HashMap<(&str, &str, &str), u32> = HashMap::new();
        let mut undone: HashSet<&str> = HashSet::new();
        for span in conversation.spans {
            match span.operation() {
                "invoke_agent" => {
                    turns += 1;
                    if span.failed() {
                        report.failed_turns += 1;
                        let reason = span.status_message.as_deref().unwrap_or("failed");
                        note(
                            errors
                                .entry(quoted(reason.lines().next().unwrap_or(reason)))
                                .or_default(),
                            number,
                        );
                    }
                    if let Some(prompt) = span.text("crab.prompt.text")
                        && prompt.chars().count() >= PROMPT_LENGTH
                    {
                        let entry = prompts.entry(even(prompt)).or_default();
                        note(&mut entry.0, number);
                        entry.1 = prompt.to_owned();
                    }
                }
                "chat" => {
                    report.requests += 1;
                    report.model_millis += span.millis();
                    report.failed_requests += u32::from(span.failed());
                    if let Some(usd) = span.amount("crab.cost.usd") {
                        cost += usd;
                        cost_seen = true;
                    }
                }
                "compact" => report.compactions += 1,
                "permission" => {
                    report.permission_asks += 1;
                    let decision = span.text("crab.permission.decision").unwrap_or_default();
                    if decision == "deny" {
                        report.permission_denied += 1;
                    } else if let Some(asked) = span.text("crab.permission.summary") {
                        let tool = span.text("crab.permission.tool").unwrap_or("?");
                        let what = match tool {
                            "bash" => command_key(asked).unwrap_or_else(|| quoted(asked)),
                            _ => tool.to_owned(),
                        };
                        note(allowed.entry(format!("{tool}:{what}")).or_default(), number);
                    }
                }
                "turn_outcome" => {
                    if matches!(span.text("crab.outcome"), Some("restored" | "undone"))
                        && let Some(turn) = span.text("crab.turn.id")
                        && undone.insert(turn)
                    {
                        report.reverted_turns += 1;
                        note(&mut reverted, number);
                    }
                }
                _ => {}
            }
            let Some(call) = Call::of(span) else {
                continue;
            };
            let failed = call.failed();
            let millis = span.millis();
            report.tools += 1;
            report.failed_tools += u32::from(failed);
            report.tool_millis += millis;
            let kind = kind_of(call.tool);
            let tally = kinds.entry(kind).or_insert_with(|| KindTally {
                kind: kind.to_owned(),
                ..KindTally::default()
            });
            tally.calls += 1;
            tally.failed += u32::from(failed);
            tally.millis += millis;
            slowest.push(SlowCall {
                tool: call.tool.to_owned(),
                target: quoted(call.target),
                millis,
                session: number,
            });
            if kind == "execute"
                && let Some(key) = command_key(call.target)
            {
                if is_test(&key) || span.text("crab.tool.purpose") == Some("test") {
                    report.test_runs += 1;
                    report.test_failures += u32::from(failed);
                }
                let entry = slow.entry(key.clone()).or_default();
                note(&mut entry.0, number);
                entry.1 += millis;
                entry.2 += 1;
                if failed {
                    let entry = failing.entry(key).or_default();
                    note(&mut entry.0, number);
                    if let Some(message) = call.message {
                        entry.1 = error_line(message);
                    }
                }
            }
            if failed && matches!(kind, "execute" | "edit") && !call.target.is_empty() {
                *repeated
                    .entry((span.trace_id.as_str(), kind, call.target))
                    .or_default() += 1;
            }
            let _ = call.exit;
        }
        report.turns += turns;
        let mut looped: HashSet<(&str, &str)> = HashSet::new();
        for ((_, kind, target), times) in repeated {
            if times >= RETRY_TIMES && looped.insert((kind, target)) {
                let what = match kind {
                    "execute" => command_key(target).unwrap_or_else(|| quoted(target)),
                    _ => quoted(target),
                };
                note(retries.entry(format!("{kind}:{what}")).or_default(), number);
            }
        }
        if cost > 0.0 {
            total_cost += cost;
            costly.push(Costly {
                session: number,
                title: conversation.title.to_owned(),
                cost_usd: cost,
                turns,
            });
        }
    }
    let mut findings = Vec::new();
    for (key, (counts, last)) in failing {
        let times: u32 = counts.values().sum();
        if times < FAILING_TIMES && counts.len() < 2 {
            continue;
        }
        findings.push(Finding {
            kind: "failing_command".into(),
            severity: severity(times, counts.len()),
            title: format!("`{key}` failed {times} times in {}", counted(counts.len(), "session", "sessions")),
            detail: last.clone(),
            sessions: named(&counts, &titles),
            prompt: format!(
                "Agents in this project keep failing to run `{key}` ({times} failures across {}). The last failure said: {last}\n\nFind out why it fails here. Fix the cause if it is in the project; otherwise write down in AGENTS.md how to run it so it works, so later sessions get it right the first time.",
                counted(counts.len(), "session", "sessions")
            ),
        });
    }
    for (key, counts) in retries {
        let (kind, what) = key.split_once(':').unwrap_or(("", key.as_str()));
        let step = if kind == "edit" {
            format!("Edits of `{what}`")
        } else {
            format!("`{what}`")
        };
        findings.push(Finding {
            kind: "retries".into(),
            severity: severity(counts.values().sum(), counts.len()),
            title: format!("{step} failed {RETRY_TIMES} or more times in one turn, in {}", counted(counts.len(), "session", "sessions")),
            detail: "Failing at one step again and again usually means the agent is missing a fact about the project.".into(),
            sessions: named(&counts, &titles),
            prompt: format!(
                "In earlier sessions, {} kept failing within a single turn before the agent got past it. Look at why that step is hard to get right in this project, and add what an agent needs to know to AGENTS.md, or fix what makes it fragile.",
                step.to_lowercase()
            ),
        });
    }
    for (counts, words) in prompts.into_values() {
        if counts.len() < PROMPT_SESSIONS {
            continue;
        }
        findings.push(Finding {
            kind: "repeated_prompt".into(),
            severity: severity(counts.values().sum(), counts.len()),
            title: format!("You typed the same instruction in {} sessions", counts.len()),
            detail: quoted(&words),
            sessions: named(&counts, &titles),
            prompt: format!(
                "I keep giving agents this same instruction in new sessions:\n\n{words}\n\nMake it part of the project so I never have to say it again: a rule in AGENTS.md if it is a standing rule, or a skill if it is a procedure. Show me what you wrote."
            ),
        });
    }
    for (error, counts) in errors {
        let times: u32 = counts.values().sum();
        if times < ERROR_TIMES {
            continue;
        }
        findings.push(Finding {
            kind: "turn_errors".into(),
            severity: severity(times, counts.len()),
            title: format!("{times} turns ended with the same error"),
            detail: error.clone(),
            sessions: named(&counts, &titles),
            prompt: format!(
                "Turns in this project keep ending with this error: {error}\n\nFind what causes it and fix it, or tell me what I need to change in my setup."
            ),
        });
    }
    for (key, counts) in allowed {
        let times: u32 = counts.values().sum();
        if times < ALLOWED_TIMES {
            continue;
        }
        let (tool, what) = key.split_once(':').unwrap_or(("", key.as_str()));
        findings.push(Finding {
            kind: "always_allowed".into(),
            severity: 1,
            title: format!("You allowed `{what}` {times} times when asked"),
            detail: format!("Every question about `{tool}` calls like this was answered yes."),
            sessions: named(&counts, &titles),
            prompt: format!(
                "I keep allowing `{what}` ({tool}) whenever an agent asks. Add a permission rule for this project so it runs without asking, scoped as narrowly as makes sense, and tell me what you added."
            ),
        });
    }
    let times: u32 = reverted.values().sum();
    if times >= REVERTED_TIMES {
        findings.push(Finding {
            kind: "reverted_turns".into(),
            severity: severity(times, reverted.len()),
            title: format!("You took back {}", counted(times as usize, "turn", "turns")),
            detail: "Putting the files back or undoing a turn means its result was not wanted.".into(),
            sessions: named(&reverted, &titles),
            prompt: "In earlier sessions I undid what the agent changed in several turns. Look at what those turns did and what I asked for, find what the agent keeps getting wrong in this project, and write down in AGENTS.md what it should do instead.".into(),
        });
    }
    for (key, (counts, millis, runs)) in slow {
        let average = millis / u64::from(runs.max(1));
        if runs < SLOW_RUNS || average < SLOW_MILLIS {
            continue;
        }
        findings.push(Finding {
            kind: "slow_command".into(),
            severity: if average >= 5 * SLOW_MILLIS { 2 } else { 1 },
            title: format!("`{key}` takes {}s on average over {runs} runs", average / 1000),
            detail: format!("{}s spent on it in all.", millis / 1000),
            sessions: named(&counts, &titles),
            prompt: format!(
                "`{key}` takes about {}s each time agents run it in this project. Find a faster way to get the same answer (a narrower target, a cached build, a filter) and write it down in AGENTS.md so agents use it.",
                average / 1000
            ),
        });
    }
    findings.sort_by(|a, b| {
        b.severity
            .cmp(&a.severity)
            .then_with(|| b.sessions.len().cmp(&a.sessions.len()))
    });
    report.findings = findings;
    let mut kinds: Vec<KindTally> = kinds.into_values().collect();
    kinds.sort_by_key(|kind| std::cmp::Reverse(kind.calls));
    report.kinds = kinds;
    slowest.sort_by_key(|call| std::cmp::Reverse(call.millis));
    slowest.truncate(NAMED_TOP);
    report.slowest = slowest;
    report.cost_usd = cost_seen.then_some(total_cost);
    costly.sort_by(|a, b| b.cost_usd.total_cmp(&a.cost_usd));
    costly.truncate(NAMED_TOP);
    report.costly = costly;
    report.quality = crate::quality::judge(conversations);
    report
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, Value, json};

    use super::*;
    use crate::span::Status;

    /// A span of `operation` in trace `trace`, `millis` long, with `pairs` as attributes and `error` as its message.
    fn span(
        trace: &str,
        operation: &str,
        millis: u64,
        pairs: &[(&str, Value)],
        error: Option<&str>,
    ) -> Span {
        let mut attributes = Map::new();
        attributes.insert("gen_ai.operation.name".into(), json!(operation));
        for (key, value) in pairs {
            attributes.insert((*key).into(), value.clone());
        }
        Span {
            trace_id: trace.into(),
            span_id: "s".into(),
            parent_span_id: None,
            name: operation.into(),
            start_time_unix_nano: 0,
            end_time_unix_nano: millis * 1_000_000,
            status: if error.is_some() {
                Status::Error
            } else {
                Status::Ok
            },
            status_message: error.map(str::to_owned),
            attributes,
        }
    }

    /// A tool call of `tool` on `target`, failing with `error` when given.
    fn tool(trace: &str, tool: &str, target: &str, error: Option<(&str, &str)>) -> Span {
        let mut pairs = vec![
            ("gen_ai.tool.name", json!(tool)),
            ("crab.tool.target", json!(target)),
        ];
        if let Some((kind, _)) = error {
            pairs.push(("error.type", json!(kind)));
        }
        span(
            trace,
            "execute_tool",
            10,
            &pairs,
            error.map(|(_, message)| message),
        )
    }

    /// The key of a command leaves out the folder change and the variables set before it.
    #[test]
    fn commands_are_known_by_program_and_verb() {
        assert_eq!(
            command_key("cd crates && CARGO_TARGET_DIR=build cargo test -p x").as_deref(),
            Some("cargo test")
        );
        assert_eq!(command_key("/usr/bin/make -j4").as_deref(), Some("make"));
        assert_eq!(command_key("cd somewhere"), None);
    }

    /// Each kind of finding is found from the spans, and the totals count every turn, request,
    /// tool, test run, question and turn taken back.
    #[test]
    fn finds_what_keeps_going_wrong() {
        let rule = "Always run make lint before you say you are done with a change";
        let failing = Some(("exit_code", "Compiling\nerror: linker `cc` not found\n"));
        let first = vec![
            span(
                "a",
                "invoke_agent",
                900,
                &[("crab.prompt.text", json!(rule))],
                None,
            ),
            span("a", "chat", 300, &[("crab.cost.usd", json!(2.0))], None),
            tool("a", "bash", "cargo test -p core", failing),
            tool(
                "a",
                "edit",
                "src/lib.rs [will be rejected: stale]",
                Some(("tool_error", "stale tag")),
            ),
            tool("a", "edit", "src/lib.rs", Some(("tool_error", "stale tag"))),
            tool("a", "edit", "src/lib.rs", Some(("tool_error", "stale tag"))),
            span(
                "a",
                "invoke_agent",
                900,
                &[],
                Some("the model is overloaded"),
            ),
            span(
                "p",
                "permission",
                5,
                &[
                    ("crab.permission.tool", json!("bash")),
                    ("crab.permission.summary", json!("npm install")),
                    ("crab.permission.decision", json!("allow_once")),
                ],
                None,
            ),
            span(
                "p",
                "permission",
                5,
                &[
                    ("crab.permission.tool", json!("bash")),
                    ("crab.permission.summary", json!("npm install x")),
                    ("crab.permission.decision", json!("allow_once")),
                ],
                None,
            ),
            span(
                "o",
                "turn_outcome",
                0,
                &[
                    ("crab.turn.id", json!("t1")),
                    ("crab.outcome", json!("undone")),
                ],
                None,
            ),
        ];
        let second = vec![
            span(
                "b",
                "invoke_agent",
                900,
                &[("crab.prompt.text", json!(rule))],
                Some("the model is overloaded"),
            ),
            span(
                "b",
                "chat",
                300,
                &[("crab.cost.usd", json!(0.5))],
                Some("overloaded"),
            ),
            tool(
                "b",
                "bash",
                "CARGO_TARGET_DIR=build cargo test",
                Some(("exit_code", "error: linker `cc` not found")),
            ),
            span(
                "p",
                "permission",
                5,
                &[
                    ("crab.permission.tool", json!("bash")),
                    ("crab.permission.summary", json!("npm install")),
                    ("crab.permission.decision", json!("allow_always")),
                ],
                None,
            ),
            span(
                "o",
                "turn_outcome",
                0,
                &[
                    ("crab.turn.id", json!("t9")),
                    ("crab.outcome", json!("restored")),
                ],
                None,
            ),
        ];
        let third = vec![
            span(
                "c",
                "invoke_agent",
                100,
                &[("crab.prompt.text", json!(rule.to_uppercase()))],
                None,
            ),
            tool("c", "read", "README.md", None),
            tool("c", "bash", "rm -rf /", Some(("refused", "Not run"))),
        ];
        let conversations = [
            Conversation {
                number: 1,
                title: "One",
                spans: &first,
            },
            Conversation {
                number: 2,
                title: "Two",
                spans: &second,
            },
            Conversation {
                number: 3,
                title: "Three",
                spans: &third,
            },
        ];
        let report = analyse(&conversations);
        assert_eq!(
            (report.sessions, report.turns, report.failed_turns),
            (3, 4, 2)
        );
        assert_eq!((report.tools, report.failed_tools), (7, 5));
        assert_eq!(
            (report.requests, report.failed_requests, report.model_millis),
            (2, 1, 600)
        );
        assert_eq!((report.test_runs, report.test_failures), (2, 2));
        assert_eq!((report.permission_asks, report.reverted_turns), (3, 2));
        assert_eq!(report.cost_usd, Some(2.5));
        assert_eq!(report.costly[0].session, 1);
        let kinds: Vec<&str> = report
            .findings
            .iter()
            .map(|finding| finding.kind.as_str())
            .collect();
        for kind in [
            "failing_command",
            "retries",
            "repeated_prompt",
            "turn_errors",
            "always_allowed",
            "reverted_turns",
        ] {
            assert!(kinds.contains(&kind), "{kind} missing from {kinds:?}");
        }
        let failing = report
            .findings
            .iter()
            .find(|finding| finding.kind == "failing_command")
            .unwrap();
        assert_eq!(failing.title, "`cargo test` failed 2 times in 2 sessions");
        assert_eq!(failing.detail, "error: linker `cc` not found");
        let allowed = report
            .findings
            .iter()
            .find(|finding| finding.kind == "always_allowed")
            .unwrap();
        assert!(allowed.title.contains("`npm install`"), "{}", allowed.title);
    }
}
