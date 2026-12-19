//! Running a foreground command in a terminal of the client, which the reader sees, instead of in a process of the harness.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use omc_wire::{TerminalAnswer, TerminalAsk, TerminalExit};

use super::{Condenser, Rules, report, shell_argv};
use crate::client::{CLIENT_WAIT, TerminalService};
use crate::tools::capture::Capture;
use crate::{Caller, Sandbox, ToolError, ToolOutput};

/// The most bytes of output the client's terminal is asked to keep.
const OUTPUT_LIMIT: u64 = 4 * 1024 * 1024;

/// Kills and releases a terminal when dropped while armed, so that a command whose call is cancelled does not outlive it, nor leave its terminal behind.
struct Release {
    /// The client the terminal is on.
    service: Arc<dyn TerminalService>,
    /// The terminal, until it has been released.
    id: Option<String>,
}

impl Release {
    /// Stops the guard from doing anything, once the terminal has been released.
    fn disarm(&mut self) {
        self.id = None;
    }
}

impl Drop for Release {
    /// Kills and releases the terminal in the background when the guard is still armed and there is a runtime to do it in.
    fn drop(&mut self) {
        let Some(id) = self.id.take() else { return };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let service = self.service.clone();
        runtime.spawn(async move {
            for ask in [
                TerminalAsk::Kill { id: id.clone() },
                TerminalAsk::Release { id },
            ] {
                let _ = service.ask(ask, CLIENT_WAIT).await;
            }
        });
    }
}

/// Asks the client `ask`, waiting up to `patience` for its answer.
///
/// # Errors
///
/// Returns [`ToolError::Failed`] with the client's reason when it cannot do what it was asked, and when it does not answer in time.
async fn ask(
    service: &Arc<dyn TerminalService>,
    ask: TerminalAsk,
    patience: Duration,
) -> Result<TerminalAnswer, ToolError> {
    match service.ask(ask, patience).await {
        Some(TerminalAnswer::Failed { reason }) => Err(ToolError::Failed(format!(
            "the client's terminal failed: {reason}"
        ))),
        Some(answer) => Ok(answer),
        None => Err(ToolError::Failed(
            "the client did not answer a terminal request in time".to_owned(),
        )),
    }
}

/// The error for an answer that is not the kind the question asked for.
fn unexpected() -> ToolError {
    ToolError::Failed("the client answered a terminal request with the wrong answer".to_owned())
}

/// The line saying how the command ended, as a local run says it.
fn exit_line(exit: Option<&TerminalExit>) -> String {
    match exit {
        Some(TerminalExit {
            code: Some(code), ..
        }) => format!("exit code: {code}"),
        Some(_) => "terminated by a signal".to_owned(),
        None => "no exit code".to_owned(),
    }
}

/// Runs the command line `line` in a shell in a terminal of the client, in the root of `sandbox`, waiting at most `limit` for it to end and killing it then, and condensing its output with `rules` when there are any. The terminal is always released, and killed and released when the returned future is dropped, as when the turn is cancelled. The result has the shape of a local run's: how it ended, then its output, with a note when the terminal kept only the end of it.
///
/// `caller` is told of the terminal as soon as it is made, so that it can be shown in place of the call's text output.
///
/// # Errors
///
/// Returns [`ToolError::Failed`] when the terminal cannot be made, the client fails or does not answer, and, carrying the output, when the command is still running after `limit`.
pub(super) async fn run(
    service: &Arc<dyn TerminalService>,
    caller: &dyn Caller,
    line: &str,
    sandbox: &Sandbox,
    limit: Duration,
    rules: Option<Rules>,
) -> Result<ToolOutput, ToolError> {
    let (program, args) = shell_argv(line);
    let created = TerminalAsk::Create {
        command: program.to_owned(),
        args,
        env: BTreeMap::new(),
        cwd: Some(sandbox.root().to_path_buf()),
        output_limit: Some(OUTPUT_LIMIT),
    };
    let TerminalAnswer::Created { id } = ask(service, created, CLIENT_WAIT).await? else {
        return Err(unexpected());
    };
    let mut guard = Release {
        service: service.clone(),
        id: Some(id.clone()),
    };
    caller.terminal(&id);
    let waiting = ask(
        service,
        TerminalAsk::WaitForExit { id: id.clone() },
        limit + CLIENT_WAIT,
    );
    let exit = match tokio::time::timeout(limit, waiting).await {
        Ok(answer) => match answer? {
            TerminalAnswer::Exited { exit } => Some(exit),
            _ => return Err(unexpected()),
        },
        Err(_) => {
            let _ = ask(service, TerminalAsk::Kill { id: id.clone() }, CLIENT_WAIT).await;
            None
        }
    };
    let (output, truncated) =
        match ask(service, TerminalAsk::Output { id: id.clone() }, CLIENT_WAIT).await {
            Ok(TerminalAnswer::Output {
                output, truncated, ..
            }) => (output, truncated),
            _ => (String::new(), false),
        };
    let _ = ask(service, TerminalAsk::Release { id }, CLIENT_WAIT).await;
    guard.disarm();
    let capture = Capture::new("output", sandbox.spill().clone());
    let mut capture = match rules {
        Some(rules) => capture.condensed_by(Condenser::new(rules)),
        None => capture,
    };
    capture.push(output.as_bytes());
    let mut text = report(exit_line(exit.as_ref()), &[&Mutex::new(capture)]);
    if truncated {
        text.push_str("\n[the terminal kept only the end of the output]");
    }
    match exit {
        Some(_) => Ok(ToolOutput::new(text)),
        None => Err(ToolError::Failed(format!(
            "command timed out after {}s and was killed\n{text}",
            limit.as_secs()
        ))),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::sync::atomic::Ordering;

    use serde_json::json;

    use super::*;
    use crate::testutil::{FakeTerminals, scratch};
    use crate::{Bash, Tool};

    /// A `bash` tool whose terminals are a fake client's, in the scratch folder `name`, with the client and the folder.
    fn served(name: &str) -> (Arc<Bash>, Arc<FakeTerminals>, std::path::PathBuf) {
        let dir = scratch(name);
        let terminals = Arc::new(FakeTerminals::default());
        let sandbox = Sandbox::new(&dir)
            .unwrap()
            .with_terminals(terminals.clone());
        (Arc::new(Bash::new(sandbox)), terminals, dir)
    }

    /// A caller that notes the terminals it is told of.
    #[derive(Default)]
    struct Told {
        /// The terminals, in order.
        terminals: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl crate::Caller for Told {
        /// Has no tool.
        fn has(&self, _name: &str) -> bool {
            false
        }

        /// Runs no tool.
        async fn call(&self, _name: &str, _args: serde_json::Value) -> Result<ToolOutput, String> {
            Err("no tools".to_owned())
        }

        /// Notes `terminal`.
        fn terminal(&self, terminal: &str) {
            self.terminals.lock().unwrap().push(terminal.to_owned());
        }
    }

    /// What the fake client was asked, as short names.
    fn asked(terminals: &FakeTerminals) -> Vec<&'static str> {
        terminals
            .asks
            .lock()
            .unwrap()
            .iter()
            .map(|ask| match ask {
                TerminalAsk::Create { .. } => "create",
                TerminalAsk::Output { .. } => "output",
                TerminalAsk::WaitForExit { .. } => "wait",
                TerminalAsk::Kill { .. } => "kill",
                TerminalAsk::Release { .. } => "release",
            })
            .collect()
    }

    /// A command runs in the client's terminal as the shell would run it on the disk, the result has the shape of a local run's, the terminal is released, and the caller is told of the terminal as soon as it is made.
    #[tokio::test]
    async fn a_command_runs_in_the_clients_terminal() {
        let (tool, terminals, dir) = served("terminal-run");
        *terminals.exit.lock().unwrap() = Some(TerminalExit {
            code: Some(3),
            signal: None,
        });
        *terminals.printed.lock().unwrap() = "hello\n".to_owned();
        terminals.truncated.store(true, Ordering::Relaxed);
        let caller = Told::default();
        let out = tool
            .call_through("c1", json!({ "command": "make test" }), &caller)
            .await
            .unwrap();
        assert!(out.text.starts_with("exit code: 3\n--- output ---\nhello"));
        assert!(out.text.contains("kept only the end"), "{}", out.text);
        assert_eq!(asked(&terminals), ["create", "wait", "output", "release"]);
        assert_eq!(*caller.terminals.lock().unwrap(), ["t1"]);
        let asks = terminals.asks.lock().unwrap();
        let TerminalAsk::Create {
            command, args, cwd, ..
        } = &asks[0]
        else {
            panic!("not a create");
        };
        assert_eq!(command, "bash");
        assert_eq!(args, &["-c".to_owned(), "make test".to_owned()]);
        assert_eq!(cwd.as_deref(), Some(dir.as_path()));
    }

    /// A command still running at the call's timeout is killed, its output is read and the terminal released, and the call fails as a local timeout does.
    #[tokio::test(start_paused = true)]
    async fn a_command_past_its_timeout_is_killed_and_released() {
        let (tool, terminals, _dir) = served("terminal-timeout");
        *terminals.printed.lock().unwrap() = "working\n".to_owned();
        let Err(ToolError::Failed(message)) = tool
            .call_as("c1", json!({ "command": "make test", "timeout": 1 }))
            .await
        else {
            panic!("expected a timeout");
        };
        assert!(message.contains("timed out after 1s"), "{message}");
        assert!(message.contains("working"));
        assert_eq!(
            asked(&terminals),
            ["create", "wait", "kill", "output", "release"]
        );
    }

    /// A call dropped while its command runs, as when the turn is cancelled, kills and releases the terminal.
    #[tokio::test(start_paused = true)]
    async fn a_cancelled_call_kills_and_releases_its_terminal() {
        let (tool, terminals, _dir) = served("terminal-cancel");
        let running = tokio::spawn({
            let tool = tool.clone();
            async move { tool.call_as("c1", json!({ "command": "make test" })).await }
        });
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(asked(&terminals), ["create", "wait"]);
        running.abort();
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(asked(&terminals), ["create", "wait", "kill", "release"]);
    }

    /// A client that cannot make the terminal fails the call, which is not run in the harness instead; and a command the guards turn away is never sent to the client.
    #[tokio::test]
    async fn failures_and_guards_keep_commands_from_the_client() {
        let (tool, terminals, dir) = served("terminal-guards");
        terminals.refuse.store(true, Ordering::Relaxed);
        let Err(ToolError::Failed(message)) =
            tool.call_as("c1", json!({ "command": "make test" })).await
        else {
            panic!("expected a failure");
        };
        assert!(message.contains("no terminals"));
        assert_eq!(asked(&terminals), ["create"]);
        terminals.asks.lock().unwrap().clear();
        std::fs::write(dir.join("notes.txt"), "a\n").unwrap();
        assert!(
            tool.call_as("c2", json!({ "command": "cat notes.txt" }))
                .await
                .is_err()
        );
        assert!(asked(&terminals).is_empty());
    }
}
