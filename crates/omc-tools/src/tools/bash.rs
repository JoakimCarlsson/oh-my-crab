//! The `bash` tool: run a shell command with a timeout.
//!
//! Before a command runs, a plain use of the shell whose result a dedicated tool gives exactly is turned away in favour of that tool, and one the tool only comes close to runs with a tip ([`intercept`]). While it runs, the output of known noisy commands is condensed for the model, the raw output staying saved whole ([`condense`]). Both can be switched off.

mod condense;
mod intercept;
mod looking;
mod shell;
mod terminal;

use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use super::capture::{Capture, share_budget};
use crate::tool::parse_args;
use crate::{
    Caller, Feed, JobKind, Jobs, Launch, NoCaller, Sandbox, Subject, Tool, ToolError, ToolOutput,
};
pub(super) use condense::Condenser;
use condense::{Rules, rules_for};
use intercept::Verdict;

/// Timeout in seconds when the caller gives none.
const DEFAULT_TIMEOUT_SECS: u64 = 120;

/// Largest timeout in seconds a caller may ask for.
const MAX_TIMEOUT_SECS: u64 = 600;

/// How long to wait for output pipes to close after the shell has exited.
const DRAIN_GRACE: Duration = Duration::from_secs(1);

/// What the model is told about the tool.
const DESCRIPTION: &str = include_str!("../prompts/bash.md");

/// What the model is told about commands being turned away in favour of dedicated tools, when they are.
const INTERCEPT_NOTE: &str = include_str!("../prompts/bash_intercept.md");

/// What the model is told about condensed output, when output is condensed.
const CONDENSE_NOTE: &str = include_str!("../prompts/bash_condense.md");

/// What the model is told about the `background` flag, when the tool has it.
const BACKGROUND_NOTE: &str = include_str!("../prompts/bash_background.md");

/// The environment variable that, set to `0`, `false`, `off` or `no`, stops output being condensed by default.
const CONDENSE_ENV: &str = "OMC_BASH_CONDENSE";

/// The environment variable that, set to `0`, `false`, `off` or `no`, stops commands being turned away in favour of dedicated tools by default.
const INTERCEPT_ENV: &str = "OMC_BASH_INTERCEPT";

/// Runs shell commands in the working directory.
pub struct Bash {
    /// The directory commands run in.
    sandbox: Sandbox,
    /// Where background commands run, when the tool may start them.
    jobs: Option<Arc<Jobs>>,
    /// Whether the output of known noisy commands is condensed for the model.
    condense: bool,
    /// Whether plain shell uses that a dedicated tool does better are turned away.
    intercept: bool,
    /// How commands are kept from changing anything, when this is the read-only copy for agents marked read-only.
    looking: Option<looking::Mode>,
    /// What the model is told it does.
    description: String,
}

impl Bash {
    /// Creates the tool running commands in the root of `sandbox`, in the foreground only.
    ///
    /// Output is condensed and plain shell uses of dedicated tools are turned away, unless the environment variable `OMC_BASH_CONDENSE` or `OMC_BASH_INTERCEPT` is set to `0`, `false`, `off` or `no`.
    pub fn new(sandbox: Sandbox) -> Self {
        Self {
            sandbox,
            jobs: None,
            condense: switched_on(CONDENSE_ENV),
            intercept: switched_on(INTERCEPT_ENV),
            looking: None,
            description: String::new(),
        }
        .described()
    }

    /// Creates the tool running commands in the root of `sandbox`, which can also start them as background runs in `jobs`, with the same defaults as [`Bash::new`].
    pub fn with_jobs(sandbox: Sandbox, jobs: Arc<Jobs>) -> Self {
        Self {
            jobs: Some(jobs),
            ..Self::new(sandbox)
        }
        .described()
    }

    /// Creates the read-only copy for agents marked read-only, running commands in the root of `sandbox` in the foreground only, with the same defaults as [`Bash::new`]: inside a sandbox where the filesystem is read-only when `bwrap` can make one here, and otherwise only commands made of programs that only look.
    pub fn looking_only(sandbox: Sandbox) -> Self {
        Self {
            looking: Some(looking::mode()),
            ..Self::new(sandbox)
        }
        .described()
    }

    /// The tool condensing the output of known noisy commands for the model when `on`, and showing all output as it is otherwise.
    pub fn condensing(mut self, on: bool) -> Self {
        self.condense = on;
        self.described()
    }

    /// The tool turning away plain shell uses that a dedicated tool does better when `on`, and running every command otherwise.
    pub fn intercepting(mut self, on: bool) -> Self {
        self.intercept = on;
        self.described()
    }

    /// The tool with its description matching what it does.
    /// The tool with its description matching what it does; the read-only copy says which read-only mode it is in instead of saying commands are approved.
    fn described(mut self) -> Self {
        let base = match self.looking {
            Some(_) => DESCRIPTION.replace(" The user is asked to approve each command.", ""),
            None => DESCRIPTION.to_owned(),
        };
        let notes = [
            (true, base.as_str()),
            (
                self.looking == Some(looking::Mode::Sandboxed),
                looking::SANDBOXED_NOTE,
            ),
            (
                self.looking == Some(looking::Mode::Vetted),
                looking::VETTED_NOTE,
            ),
            (self.intercept, INTERCEPT_NOTE),
            (self.condense, CONDENSE_NOTE),
            (self.jobs.is_some(), BACKGROUND_NOTE),
        ];
        let parts: Vec<&str> = notes
            .iter()
            .filter(|(shown, _)| *shown)
            .map(|(_, note)| note.trim())
            .collect();
        self.description = parts.join("\n\n");
        self
    }

    /// The process that runs `command`: inside the read-only sandbox for the copy in sandboxed read-only mode, and in a plain shell otherwise.
    fn command(&self, command: &str) -> Command {
        match self.looking {
            Some(looking::Mode::Sandboxed) => looking::sandboxed(command, self.sandbox.root()),
            _ => shell(command),
        }
    }

    /// Decides whether `command` may run, returning any tip to add to its result.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Failed`], naming the tool and arguments to use instead, when the command is turned away, and saying the shell is read-only, what was refused and why, when the copy in vetted read-only mode finds the command could change something.
    fn screen(&self, command: &str) -> Result<Option<String>, ToolError> {
        if self.looking == Some(looking::Mode::Vetted) {
            looking::vet(command).map_err(ToolError::Failed)?;
        }
        if !self.intercept {
            return Ok(None);
        }
        match intercept::check(command, &self.sandbox) {
            Verdict::Run => Ok(None),
            Verdict::Hint(tip) => Ok(Some(tip)),
            Verdict::Refuse(message) => Err(ToolError::Failed(message)),
        }
    }

    /// The rules condensing the output of `command`, when output is condensed and a filter applies to it.
    fn rules(&self, command: &str) -> Option<Rules> {
        self.condense.then(|| rules_for(command)).flatten()
    }
}

/// Whether the switch in the environment variable `name` is on: it is unless set to `0`, `false`, `off` or `no`.
fn switched_on(name: &str) -> bool {
    std::env::var(name).map_or(true, |value| {
        !matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    })
}

/// Arguments of a `bash` call.
#[derive(Deserialize)]
struct Args {
    /// The command line to run with `bash -c`.
    command: String,
    /// Seconds before the command is killed.
    timeout: Option<u64>,
    /// Whether to start the command in the background and return a handle.
    #[serde(default)]
    background: bool,
    /// A regular expression; the lines of a background command's output it matches are reported as they come.
    watch: Option<String>,
    /// Whether the command runs the project's tests; it then runs with `pipefail`, so its exit code is the first failing command's, and that code says whether the tests passed.
    #[serde(default)]
    tests: bool,
}

/// `command` as it runs: under `pipefail` when it runs the project's `tests`, so a pipe such as `| tail` cannot hide a failing test run's exit code.
fn as_run(command: &str, tests: bool) -> String {
    if tests {
        format!("set -o pipefail\n{command}")
    } else {
        command.to_owned()
    }
}

#[async_trait]
impl Tool for Bash {
    /// Returns `bash`.
    fn name(&self) -> &'static str {
        "bash"
    }

    /// Describes the tool to the model.
    fn description(&self) -> &str {
        &self.description
    }

    /// Returns the argument schema.
    fn schema(&self) -> Value {
        let mut schema = json!({
            "type": "object",
            "properties": {
                "command": { "type": "string", "description": "The command line to run." },
                "timeout": { "type": "integer", "minimum": 1, "description": "Timeout in seconds. Defaults to 120, at most 600; a background command has none unless given." },
                "tests": { "type": "boolean", "description": "Set true when the command runs the project's tests, in any language (cargo test, npm run test:unit, pytest, go test, dotnet test, make check…). It then runs with pipefail, and its exit code records whether the tests passed: never hide it with `|| true` or `; exit 0`." }
            },
            "required": ["command"]
        });
        if self.jobs.is_some() {
            schema["properties"]["background"] = json!({
                "type": "boolean",
                "description": "Start the command in the background and return a handle at once; `wait` returns its result."
            });
            schema["properties"]["watch"] = json!({
                "type": "string",
                "description": "With background: a regular expression, such as `error|panic|listening on`. Each output line it matches is reported to you as it is printed: `wait` returns as soon as one comes, and between tool calls they are shown to you, so you need not poll a dev server, a watch build or a log."
            });
        }
        schema
    }

    /// The read-only copy only looks: in sandboxed mode nothing a command does can change the filesystem, and in vetted mode a command that could is refused before it runs.
    fn read_only(&self) -> bool {
        self.looking.is_some()
    }

    /// Commands can do anything, so they need approval; the read-only copy's cannot change anything, so they need none.
    fn needs_approval(&self) -> bool {
        self.looking.is_none()
    }

    /// Shows the command line.
    fn describe(&self, args: &Value) -> String {
        args["command"].as_str().unwrap_or("?").to_string()
    }

    /// The command line, which permission rules take apart into the commands it runs.
    fn subject(&self, args: &Value) -> Subject {
        Subject::Command(args["command"].as_str().unwrap_or_default().to_owned())
    }

    /// A copy that runs commands in the foreground only, when this one can start background runs.
    fn foreground(&self) -> Option<Arc<dyn Tool>> {
        self.jobs.as_ref().map(|_| {
            Arc::new(
                Bash::new(self.sandbox.clone())
                    .condensing(self.condense)
                    .intercepting(self.intercept),
            ) as Arc<dyn Tool>
        })
    }

    /// The read-only copy for agents marked read-only, with the same output handling, when this is not already that copy.
    fn confined(&self) -> Option<Arc<dyn Tool>> {
        self.looking.is_none().then(|| {
            Arc::new(
                Bash::looking_only(self.sandbox.clone())
                    .condensing(self.condense)
                    .intercepting(self.intercept),
            ) as Arc<dyn Tool>
        })
    }

    /// Runs the call without an id, which only loses the link from a background run to the call that started it.
    async fn call(&self, args: Value) -> Result<ToolOutput, ToolError> {
        self.call_as("", args).await
    }

    /// Runs the call as [`Bash::call_through`] does, with no caller to tell of a terminal.
    async fn call_as(&self, id: &str, args: Value) -> Result<ToolOutput, ToolError> {
        self.call_through(id, args, &NoCaller).await
    }

    /// Runs the command, killing its whole process group on timeout, or starts it in the background under the call `id`; turns it away first when a dedicated tool does the job, and in the read-only copy when it asks for a background run or, in vetted mode, could change something. A foreground command that runs in the client's terminal has `caller` told of the terminal as soon as it exists.
    async fn call_through(
        &self,
        id: &str,
        args: Value,
        caller: &dyn Caller,
    ) -> Result<ToolOutput, ToolError> {
        let args: Args = parse_args(args)?;
        if self.looking.is_some() && args.background {
            return Err(ToolError::Failed(
                "the shell is read-only for this agent: background runs are not allowed".to_owned(),
            ));
        }
        if args.watch.is_some() && !args.background {
            return Err(ToolError::InvalidArguments(
                "watch applies to background commands; set background to true".to_owned(),
            ));
        }
        let tip = self.screen(&args.command)?;
        let rules = self.rules(&args.command);
        if !args.background {
            let seconds = args
                .timeout
                .unwrap_or(DEFAULT_TIMEOUT_SECS)
                .clamp(1, MAX_TIMEOUT_SECS);
            let limit = Duration::from_secs(seconds);
            let line = as_run(&args.command, args.tests);
            let mut output = match self.sandbox.terminals().filter(|_| self.looking.is_none()) {
                Some(terminals) => {
                    terminal::run(terminals, caller, &line, &self.sandbox, limit, rules).await?
                }
                None => run_process(self.command(&line), &self.sandbox, Some(limit), rules).await?,
            };
            if let Some(tip) = tip {
                output.text = format!("{}\n{tip}", output.text);
            }
            return Ok(output);
        }
        let jobs = self.jobs.as_ref().ok_or_else(|| {
            ToolError::Failed("this agent cannot start background runs".to_owned())
        })?;
        let timeout = args
            .timeout
            .map(|seconds| Duration::from_secs(seconds.clamp(1, MAX_TIMEOUT_SECS)));
        let sandbox = self.sandbox.clone();
        let command = as_run(&args.command, args.tests);
        let label: String = command
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(120)
            .collect();
        let feed = match args.watch.as_deref() {
            Some(pattern) => Feed::watching(regex::Regex::new(pattern).map_err(|error| {
                ToolError::InvalidArguments(format!(
                    "watch is not a valid regular expression: {error}"
                ))
            })?),
            None => Feed::new(),
        };
        let work = {
            let command = command.clone();
            let feed = feed.clone();
            async move {
                run(&sandbox, &command, timeout, rules, feed)
                    .await
                    .map(|output| output.text)
                    .map_err(|error| error.to_string())
            }
        };
        let call = Some(id.to_owned()).filter(|id| !id.is_empty());
        let handle = jobs.spawn_with(
            Launch::new(label, call, JobKind::Command).fed_by(feed),
            work,
        );
        let watching = if args.watch.is_some() {
            " Lines matching the watch pattern are reported as they are printed: `wait` returns at the first one."
        } else {
            ""
        };
        Ok(ToolOutput::new(format!(
            "Started in the background as {handle}. Call `wait` to get its result when it ends; `wait` with `action` `output` shows what it printed so far, and `cancel` stops it.{watching}"
        )))
    }
}

/// Kills the process group of a command when dropped, so that a command whose run is cancelled does not outlive it.
struct GroupGuard(Option<u32>);

impl GroupGuard {
    /// Stops the guard from killing anything, once the command has been waited for.
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for GroupGuard {
    /// Kills the group when the guard is still armed.
    fn drop(&mut self) {
        if let Some(pid) = self.0 {
            kill_group(pid);
        }
    }
}

/// Runs `command` in a plain shell in the root of `sandbox`, as [`run_process`] runs a process, writing what it prints to `feed` too.
///
/// # Errors
///
/// Same as [`run_process`].
async fn run(
    sandbox: &Sandbox,
    command: &str,
    limit: Option<Duration>,
    rules: Option<Rules>,
    feed: Feed,
) -> Result<ToolOutput, ToolError> {
    run_process_fed(shell(command), sandbox, limit, rules, Some(feed)).await
}

/// Runs `process`, a shell running a command, in the root of `sandbox`, waiting at most `limit` when there is one, and condensing its output with `rules` when there are any.
///
/// An output stream too long to show, or one condensing left something out of, is saved whole in the sandbox's spill folder, and the report names the file. The command is killed, with its process group, when the returned future is dropped.
///
/// # Errors
///
/// Returns [`ToolError::Io`] when the shell cannot start and
/// [`ToolError::Failed`], carrying the partial output, on timeout.
async fn run_process(
    process: Command,
    sandbox: &Sandbox,
    limit: Option<Duration>,
    rules: Option<Rules>,
) -> Result<ToolOutput, ToolError> {
    run_process_fed(process, sandbox, limit, rules, None).await
}

/// Runs `process` as [`run_process`] does, writing what it prints, both streams as they come, to `feed` too when there is one, so that it can be read while the process runs.
///
/// # Errors
///
/// Same as [`run_process`].
async fn run_process_fed(
    mut process: Command,
    sandbox: &Sandbox,
    limit: Option<Duration>,
    rules: Option<Rules>,
    feed: Option<Feed>,
) -> Result<ToolOutput, ToolError> {
    let mut child = process
        .current_dir(sandbox.root())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let pid = child.id();
    let mut guard = GroupGuard(pid);
    let fresh = |label| {
        let capture = Capture::new(label, sandbox.spill().clone());
        let capture = match &rules {
            Some(rules) => capture.condensed_by(Condenser::new(rules.clone())),
            None => capture,
        };
        Arc::new(Mutex::new(capture))
    };
    let stdout = fresh("stdout");
    let stderr = fresh("stderr");
    let readers = [
        tokio::spawn(capture(child.stdout.take(), stdout.clone(), feed.clone())),
        tokio::spawn(capture(child.stderr.take(), stderr.clone(), feed)),
    ];
    let waited = match limit {
        Some(limit) => tokio::time::timeout(limit, child.wait()).await.ok(),
        None => Some(child.wait().await),
    };
    let status = match waited {
        Some(status) => Some(status?),
        None => {
            if let Some(pid) = pid {
                kill_group(pid);
            }
            let _ = child.wait().await;
            None
        }
    };
    guard.disarm();
    for reader in readers {
        let _ = tokio::time::timeout(DRAIN_GRACE, reader).await;
    }
    let report = format_output(status, &stdout, &stderr);
    match status {
        Some(_) => Ok(ToolOutput::new(report)),
        None => Err(ToolError::Failed(format!(
            "command timed out after {}s and was killed\n{report}",
            limit.unwrap_or_default().as_secs()
        ))),
    }
}

/// Reads `source` to the end into `into`, and into `feed` too when there is one.
async fn capture<R: AsyncRead + Unpin>(
    source: Option<R>,
    into: Arc<Mutex<Capture>>,
    feed: Option<Feed>,
) {
    let Some(mut source) = source else { return };
    let mut chunk = [0u8; 8192];
    while let Ok(read) = source.read(&mut chunk).await {
        if read == 0 {
            break;
        }
        into.lock().unwrap().push(&chunk[..read]);
        if let Some(feed) = &feed {
            feed.push(&chunk[..read]);
        }
    }
}

/// The program and arguments that run `command` in a shell: `bash -c`.
#[cfg(unix)]
fn shell_argv(command: &str) -> (&'static str, Vec<String>) {
    ("bash", vec!["-c".to_owned(), command.to_owned()])
}

/// The program and arguments that run `command` in a shell: `cmd /C`.
#[cfg(windows)]
fn shell_argv(command: &str) -> (&'static str, Vec<String>) {
    ("cmd", vec!["/C".to_owned(), command.to_owned()])
}

/// Builds the command that runs `command` in a shell, in a process group of its own where there are such, so the whole group can be killed.
fn shell(command: &str) -> Command {
    let (program, args) = shell_argv(command);
    let mut shell = Command::new(program);
    shell.args(args);
    #[cfg(unix)]
    shell.process_group(0);
    shell
}

/// Sends SIGKILL to the process group led by `pid`.
#[cfg(unix)]
fn kill_group(pid: u32) {
    let Ok(pgid) = i32::try_from(pid) else { return };
    unsafe {
        libc::kill(-pgid, libc::SIGKILL);
    }
}

/// Kills the process `pid` and every process it started, with `taskkill`.
#[cfg(windows)]
fn kill_group(pid: u32) {
    let _ = std::process::Command::new("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .status();
}

/// Formats the exit status and the captured streams for the model.
fn format_output(
    status: Option<ExitStatus>,
    stdout: &Mutex<Capture>,
    stderr: &Mutex<Capture>,
) -> String {
    let head = match status {
        Some(status) => match status.code() {
            Some(code) => format!("exit code: {code}"),
            None => "terminated by a signal".to_string(),
        },
        None => "no exit code".to_string(),
    };
    report(head, &[stdout, stderr])
}

/// `head`, the line saying how the command ended, followed by each of the `streams` that printed anything, rendered for the model within one budget shared by them.
fn report(mut head: String, streams: &[&Mutex<Capture>]) -> String {
    let demands: Vec<usize> = streams
        .iter()
        .map(|capture| capture.lock().unwrap().demand())
        .collect();
    let budgets = share_budget(&demands);
    for (capture, budget) in streams.iter().zip(budgets) {
        let rendered = capture.lock().unwrap().render(budget);
        if let Some(stream) = rendered {
            head.push('\n');
            head.push_str(&stream);
        }
    }
    head
}

#[cfg(all(test, unix))]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::testutil::scratch;

    /// A sandbox rooted at the scratch directory `name`, saving long output in a scratch directory of its own outside the root.
    fn sandbox(name: &str) -> (Sandbox, std::path::PathBuf) {
        let dir = scratch(name);
        let spill = crate::Spill::new(scratch(&format!("{name}-output")));
        (Sandbox::new(&dir).unwrap().with_spill(spill), dir)
    }

    /// Builds a `bash` tool rooted at the scratch directory `name`.
    fn tool(name: &str) -> (Bash, std::path::PathBuf) {
        let (sandbox, dir) = sandbox(name);
        (Bash::new(sandbox), dir)
    }

    /// The path of the file the result `text` says holds the whole output.
    fn saved_path(text: &str) -> String {
        let (_, rest) = text.split_once("the whole output is in ").unwrap();
        rest.split_once(';').unwrap().0.to_owned()
    }

    /// Stdout, stderr and the exit code are reported, in the working directory.
    #[tokio::test]
    async fn captures_output_and_exit_code() {
        let (tool, dir) = tool("bash-output");
        let out = tool
            .call(json!({ "command": "pwd; echo oops >&2; exit 3" }))
            .await
            .unwrap();
        assert!(out.text.starts_with("exit code: 3"));
        assert!(
            out.text
                .contains(&format!("--- stdout ---\n{}", dir.display()))
        );
        assert!(out.text.contains("--- stderr ---\noops"));
    }

    /// A test run keeps a failing command's exit code through a pipe, and other commands keep
    /// the last command's, as the shell does.
    #[tokio::test]
    async fn a_test_run_keeps_a_failure_through_a_pipe() {
        let (tool, _) = tool("bash-pipefail");
        let tests = tool
            .call(json!({ "command": "false | tail -n 1", "tests": true }))
            .await
            .unwrap();
        assert!(tests.text.starts_with("exit code: 1"), "{}", tests.text);
        let plain = tool
            .call(json!({ "command": "false | tail -n 1" }))
            .await
            .unwrap();
        assert!(plain.text.starts_with("exit code: 0"), "{}", plain.text);
    }

    /// A command past its timeout is killed, including background children.
    #[tokio::test]
    async fn kills_the_process_group_on_timeout() {
        let (tool, _dir) = tool("bash-timeout");
        let started = Instant::now();
        let result = tool
            .call(json!({ "command": "echo started; sleep 30 & sleep 30", "timeout": 1 }))
            .await;
        assert!(started.elapsed() < Duration::from_secs(10));
        let Err(ToolError::Failed(message)) = result else {
            panic!("expected a timeout error");
        };
        assert!(message.contains("timed out after 1s"));
        assert!(message.contains("started"));
    }

    /// Output beyond the cap keeps its start and end, says how long it was, and is saved whole where `read` can open it.
    #[tokio::test]
    async fn truncates_long_output_and_saves_it_whole() {
        let (sandbox, _dir) = sandbox("bash-truncate");
        let tool = Bash::new(sandbox.clone());
        let out = tool
            .call(json!({ "command": "seq 1 50000; echo failed >&2" }))
            .await
            .unwrap();
        assert!(out.text.contains("--- stdout ---\n1\n2\n3\n"));
        assert!(
            out.text
                .contains("49999\n50000\n[stdout truncated: 288894 bytes in all")
        );
        assert!(out.text.contains("--- stderr ---\nfailed"));
        assert!(out.text.len() < 17_500);
        let path = saved_path(&out.text);
        let whole = std::fs::read_to_string(&path).unwrap();
        assert_eq!(whole.lines().count(), 50_000);
        let read = crate::Read::new(sandbox)
            .call(json!({ "path": format!("{path}:-2") }))
            .await
            .unwrap();
        assert!(read.text.contains("50000"));
    }

    /// One budget of 16,000 bytes covers both streams: stderr keeps at least a third when both are long, and each cut names the lines left out and the file with the whole of it.
    #[tokio::test]
    async fn one_budget_covers_both_streams() {
        let (sandbox, _dir) = sandbox("bash-budget");
        let tool = Bash::new(sandbox);
        let out = tool
            .call(json!({ "command": "seq 1 20000; seq 1 20000 | sed 's/^/err /' >&2" }))
            .await
            .unwrap();
        assert!(out.text.len() < 17_500, "{}", out.text.len());
        let (stdout, stderr) = out.text.split_once("--- stderr ---").unwrap();
        assert!(stderr.len() > 5_000, "{}", stderr.len());
        assert!(stdout.contains("20000\n[stdout truncated: "));
        assert!(stderr.contains("err 20000\n[stderr truncated: "));
        assert!(stdout.contains(", lines "));
        assert!(stdout.contains(" left out; the whole output is in "));
        assert!(stderr.contains(" left out; the whole output is in "));
    }

    /// A failing command with long output still shows the end of it, where its error is, and its exit code.
    #[tokio::test]
    async fn a_failing_command_keeps_the_end_of_its_output() {
        let (sandbox, _dir) = sandbox("bash-fail-tail");
        let tool = Bash::new(sandbox);
        let out = tool
            .call(json!({ "command": "seq 1 30000; echo 'error: the build failed' >&2; seq 1 30000 >&2; echo 'error: final cause' >&2; exit 3" }))
            .await
            .unwrap();
        assert!(out.text.starts_with("exit code: 3"));
        assert!(out.text.contains("error: final cause\n[stderr truncated: "));
        assert!(out.text.contains("30000\n[stdout truncated: "));
        assert!(out.text.len() < 17_500);
    }

    /// A background command returns a handle at once, `wait` reports its exit code and output, and a failing command is reported as failed.
    #[tokio::test]
    async fn background_commands_report_through_wait() {
        let dir = scratch("bash-bg");
        let jobs = Arc::new(Jobs::new(|_| {}));
        let tool = Bash::with_jobs(Sandbox::new(&dir).unwrap(), jobs.clone());
        let started = Instant::now();
        let out = tool
            .call(json!({ "command": "sleep 1; echo hello; exit 2", "background": true }))
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_millis(500));
        assert!(out.text.contains("bg-1"));
        let finished = jobs.wait().await.unwrap();
        assert!(finished.ok);
        assert!(finished.text.starts_with("exit code: 2"));
        assert!(finished.text.contains("hello"));
        tool.call(json!({ "command": "sleep 5", "background": true, "timeout": 1 }))
            .await
            .unwrap();
        let finished = jobs.wait().await.unwrap();
        assert!(!finished.ok);
        assert!(finished.text.contains("timed out after 1s"));
    }

    /// A background command cuts long output the same way, keeping its end and saving the whole of it.
    #[tokio::test]
    async fn background_output_keeps_the_tail_and_saves_it_whole() {
        let (sandbox, _dir) = sandbox("bash-bg-tail");
        let jobs = Arc::new(Jobs::new(|_| {}));
        let tool = Bash::with_jobs(sandbox, jobs.clone());
        tool.call(json!({
            "command": "head -c 100000 /dev/zero | tr '\\0' x; echo END",
            "background": true
        }))
        .await
        .unwrap();
        let text = jobs.wait().await.unwrap().text;
        assert!(text.contains(
            "stdout truncated: 100004 bytes in all, showing the first 4000 and the last 12000"
        ));
        assert!(text.contains("xxxEND"));
        let whole = std::fs::read_to_string(saved_path(&text)).unwrap();
        assert_eq!(whole.len(), 100_004);
    }

    /// The foreground copy of the tool refuses background runs and does not offer them.
    #[tokio::test]
    async fn the_foreground_copy_cannot_background() {
        let dir = scratch("bash-fg");
        let jobs = Arc::new(Jobs::new(|_| {}));
        let tool = Bash::with_jobs(Sandbox::new(&dir).unwrap(), jobs);
        assert!(tool.schema()["properties"]["background"].is_object());
        let plain = tool.foreground().unwrap();
        assert!(plain.schema()["properties"]["background"].is_null());
        let result = plain
            .call(json!({ "command": "true", "background": true }))
            .await;
        assert!(matches!(result, Err(ToolError::Failed(_))));
    }

    /// Dropping the runs kills a background command along with the processes it started.
    #[tokio::test]
    async fn dropping_the_runs_kills_the_command_group() {
        let dir = scratch("bash-bg-kill");
        let marker = dir.join("alive");
        let jobs = Arc::new(Jobs::new(|_| {}));
        let tool = Bash::with_jobs(Sandbox::new(&dir).unwrap(), jobs.clone());
        tool.call(json!({
            "command": "(sleep 2; touch alive) & sleep 30",
            "background": true
        }))
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        jobs.stop_all();
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!marker.exists());
    }

    /// What a background command printed can be read while it runs, and cancelling it kills it along with the processes it started, without `wait` reporting it.
    #[tokio::test]
    async fn a_background_command_can_be_read_and_cancelled() {
        let dir = scratch("bash-bg-cancel");
        let marker = dir.join("alive");
        let jobs = Arc::new(Jobs::new(|_| {}));
        let tool = Bash::with_jobs(Sandbox::new(&dir).unwrap(), jobs.clone());
        tool.call(json!({
            "command": "(sleep 2; touch alive) & echo ready; echo oops >&2; sleep 30",
            "background": true
        }))
        .await
        .unwrap();
        let look = crate::Look::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen = String::new();
        while !seen.contains("oops") && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
            seen = jobs.output("bg-1", &look).unwrap();
        }
        assert!(seen.starts_with("bg-1 command running "));
        assert!(seen.contains("ready"));
        let said = jobs.cancel("bg-1").unwrap();
        assert!(said.contains("Killed with the processes it started"));
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(!marker.exists());
        assert!(jobs.wait().await.is_err());
    }

    /// Writes an executable `cargo` into `dir` that prints build progress to stderr and a result to stdout, as the real one does.
    fn fake_cargo(dir: &std::path::Path) {
        use std::os::unix::fs::PermissionsExt;
        let script = dir.join("cargo");
        std::fs::write(
            &script,
            "#!/bin/sh\nfor c in a b c; do echo \"   Compiling $c v1.0.0\" >&2; done\necho 'warning: unused import' >&2\necho built\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Output of a known noisy command is condensed, says so, and is saved raw even though it is short; switched off, it is shown as it is.
    #[tokio::test]
    async fn condenses_noisy_output_and_saves_it_raw() {
        let (sandbox, dir) = sandbox("bash-condense");
        fake_cargo(&dir);
        let command = json!({ "command": "PATH=\"$PWD:$PATH\" cargo build" });
        let out = Bash::new(sandbox.clone())
            .call(command.clone())
            .await
            .unwrap();
        assert!(out.text.contains("--- stdout ---\nbuilt\n"));
        assert!(out.text.contains(
            "--- stderr ---\n… 3 Compiling lines\nwarning: unused import\n[stderr condensed: 4 lines → 2; the whole output is in "
        ));
        let raw = std::fs::read_to_string(saved_path(&out.text)).unwrap();
        assert_eq!(raw.lines().count(), 4);
        assert!(raw.starts_with("   Compiling a v1.0.0\n"));
        let plain = Bash::new(sandbox)
            .condensing(false)
            .call(command)
            .await
            .unwrap();
        assert!(plain.text.contains("   Compiling b v1.0.0"));
        assert!(!plain.text.contains("condensed"));
    }

    /// Noisy output whose raw copy cannot be saved is not condensed away: it is shown raw, sized from the raw output.
    #[tokio::test]
    async fn unsavable_noisy_output_is_shown_raw() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch("bash-condense-unsaved");
        let script = dir.join("cargo");
        std::fs::write(
            &script,
            "#!/bin/sh\nfor i in $(seq 1 400); do echo \"   Compiling crate$i v1.0.0\" >&2; done\necho 'warning: unused import' >&2\necho built\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let sandbox = Sandbox::new(&dir)
            .unwrap()
            .with_spill(crate::Spill::disabled());
        let out = Bash::new(sandbox)
            .call(json!({ "command": "PATH=\"$PWD:$PATH\" cargo build" }))
            .await
            .unwrap();
        assert!(
            out.text.contains("   Compiling crate1 v1.0.0\n"),
            "{}",
            out.text
        );
        assert!(
            out.text
                .contains("   Compiling crate400 v1.0.0\nwarning: unused import")
        );
        assert!(!out.text.contains("truncated") && !out.text.contains("condensed"));
    }

    /// A plain `cat` of a file is turned away naming `read`, runs when interception is off, and inside a pipeline runs with a tip.
    #[tokio::test]
    async fn steers_plain_file_reads_to_read() {
        let (sandbox, dir) = sandbox("bash-intercept");
        std::fs::write(dir.join("notes.txt"), "one\ntwo\n").unwrap();
        let tool = Bash::new(sandbox.clone());
        assert!(
            tool.description()
                .contains("the result names the calls to send instead")
        );
        let Err(ToolError::Failed(message)) =
            tool.call(json!({ "command": "cat notes.txt" })).await
        else {
            panic!("expected the command to be turned away");
        };
        assert!(message.contains(r#"Call `read` with {"path":"notes.txt:1-"}"#));
        let piped = tool
            .call(json!({ "command": "cat notes.txt | wc -l" }))
            .await
            .unwrap();
        assert!(
            piped
                .text
                .contains("2\n[tip: the `read` tool does what `cat` did here")
        );
        let open = Bash::new(sandbox).intercepting(false);
        assert!(
            !open
                .description()
                .contains("the result names the calls to send instead")
        );
        let out = open
            .call(json!({ "command": "cat notes.txt" }))
            .await
            .unwrap();
        assert!(out.text.contains("one\ntwo"));
    }

    /// A command that leaves a background process holding the pipes still returns.
    #[tokio::test]
    async fn returns_when_a_background_child_keeps_the_pipes_open() {
        let (tool, _dir) = tool("bash-background");
        let started = Instant::now();
        let out = tool
            .call(json!({ "command": "sleep 5 & echo done" }))
            .await
            .unwrap();
        assert!(started.elapsed() < Duration::from_secs(4));
        assert!(out.text.contains("done"));
    }

    /// The read-only copy only looks, needs no approval, cannot start background runs and says which read-only mode it is in; the ordinary tool is unchanged.
    #[tokio::test]
    async fn the_read_only_copy_only_looks() {
        let (plain, _dir) = tool("bash-read-only-copy");
        assert!(!plain.read_only());
        assert!(plain.needs_approval());
        let copy = plain.confined().unwrap();
        assert!(copy.read_only());
        assert!(!copy.needs_approval());
        assert!(copy.confined().is_none());
        assert!(copy.description().contains("Read-only mode"));
        assert!(!copy.description().contains("approve each command"));
        assert!(copy.schema()["properties"]["background"].is_null());
        let refused = copy
            .call(json!({ "command": "true", "background": true }))
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("read-only"));
        let out = copy.call(json!({ "command": "echo hi" })).await.unwrap();
        assert!(out.text.contains("hi"));
    }

    /// In vetted read-only mode a command that could change something is refused before it runs.
    #[tokio::test]
    async fn vetted_mode_refuses_before_running() {
        let (sandbox, dir) = sandbox("bash-read-only-vetted");
        let copy = Bash {
            looking: Some(looking::Mode::Vetted),
            ..Bash::new(sandbox)
        }
        .described();
        assert!(
            copy.description()
                .contains("only commands that cannot change anything run")
        );
        let refused = copy
            .call(json!({ "command": "echo hi > made.txt" }))
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("read-only"));
        assert!(!dir.join("made.txt").exists());
        let out = copy
            .call(json!({ "command": "echo hi | wc -c" }))
            .await
            .unwrap();
        assert!(out.text.contains('3'));
    }

    /// In sandboxed read-only mode writes fail, even through programs off any list, while reads outside the working directory succeed and `/tmp` is usable scratch space; skipped where `bwrap` cannot make a sandbox.
    #[tokio::test]
    async fn sandboxed_mode_reads_anywhere_and_writes_nowhere() {
        if looking::mode() != looking::Mode::Sandboxed {
            return;
        }
        let (sandbox, dir) = sandbox("bash-read-only-sandboxed");
        let outside = scratch("bash-read-only-sandboxed-outside");
        std::fs::write(outside.join("data.txt"), "outside data\n").unwrap();
        let copy = Bash::looking_only(sandbox);
        assert!(copy.description().contains("sandbox"));
        let read = copy
            .call(json!({ "command": format!("cat {}", outside.join("data.txt").display()) }))
            .await
            .unwrap();
        assert!(read.text.contains("outside data"), "{}", read.text);
        let wrote = copy
            .call(json!({ "command": "touch made.txt; python3 -c \"open('made2.txt', 'w')\"; date > made3.txt" }))
            .await
            .unwrap();
        assert!(!wrote.text.contains("exit code: 0"), "{}", wrote.text);
        for name in ["made.txt", "made2.txt", "made3.txt"] {
            assert!(!dir.join(name).exists(), "{name}");
        }
        let removed = copy
            .call(json!({ "command": format!("rm {}", outside.join("data.txt").display()) }))
            .await
            .unwrap();
        assert!(outside.join("data.txt").exists(), "{}", removed.text);
        let scratch_space = copy
            .call(json!({ "command": "echo kept > /tmp/scratch && cat /tmp/scratch" }))
            .await
            .unwrap();
        assert!(
            scratch_space.text.contains("kept"),
            "{}",
            scratch_space.text
        );
    }
}
