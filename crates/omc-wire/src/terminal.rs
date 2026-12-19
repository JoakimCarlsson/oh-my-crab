//! What the harness asks of the client's terminals, and what comes back.
//!
//! A client that runs commands says so when it opens a conversation, and the harness then has it run the shell commands the agent starts in the foreground, in a terminal the reader sees, instead of running them itself. Commands left running in the background stay with the harness. The messages are the harness's own, so a client may answer them however it likes.

use std::collections::BTreeMap;
use std::path::PathBuf;

/// How a command in a terminal ended.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TerminalExit {
    /// The exit code, when the command ended by itself.
    #[serde(default)]
    pub code: Option<i32>,
    /// The name of the signal that ended it, when one did.
    #[serde(default)]
    pub signal: Option<String>,
}

/// What the harness asks the client about its terminals.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalAsk {
    /// Runs `command` with `args` in a new terminal, without waiting for it to end; answered with [`TerminalAnswer::Created`].
    Create {
        /// The program to run.
        command: String,
        /// Its arguments.
        #[serde(default)]
        args: Vec<String>,
        /// Variables to set in its environment, over the client's own.
        #[serde(default)]
        env: BTreeMap<String, String>,
        /// The folder to run it in, as an absolute path.
        #[serde(default)]
        cwd: Option<PathBuf>,
        /// The most bytes of output the terminal keeps; when more comes, the oldest is dropped, at a character boundary. No limit when there is none.
        #[serde(default)]
        output_limit: Option<u64>,
    },
    /// What the terminal `id` has printed so far, and whether it has ended; answered with [`TerminalAnswer::Output`].
    Output {
        /// The terminal, as [`TerminalAnswer::Created`] gave it.
        id: String,
    },
    /// Waits until the command in the terminal `id` ends; answered with [`TerminalAnswer::Exited`].
    WaitForExit {
        /// The terminal.
        id: String,
    },
    /// Ends the command in the terminal `id` without releasing the terminal, whose output can still be read; answered with [`TerminalAnswer::Done`].
    Kill {
        /// The terminal.
        id: String,
    },
    /// Ends the command in the terminal `id` if it still runs and frees the terminal, whose id is not used again; answered with [`TerminalAnswer::Done`].
    Release {
        /// The terminal.
        id: String,
    },
}

/// What the client answers a [`TerminalAsk`] with.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalAnswer {
    /// The terminal was made, answering [`TerminalAsk::Create`].
    Created {
        /// What the other asks call the terminal.
        id: String,
    },
    /// What the terminal printed, answering [`TerminalAsk::Output`].
    Output {
        /// Everything it printed that it kept.
        output: String,
        /// Whether output was dropped to keep within the limit.
        #[serde(default)]
        truncated: bool,
        /// How the command ended, when it has.
        #[serde(default)]
        exit: Option<TerminalExit>,
    },
    /// The command ended, answering [`TerminalAsk::WaitForExit`].
    Exited {
        /// How it ended.
        exit: TerminalExit,
    },
    /// What was asked was done, answering [`TerminalAsk::Kill`] and [`TerminalAsk::Release`].
    Done {},
    /// The client could not do what it was asked.
    Failed {
        /// Why, in a sentence the agent can be shown.
        reason: String,
    },
}

/// A question about a terminal, with the ticket the answer is sent back under.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct TerminalRequest {
    /// The number the answering [`crate::Command::Terminal`] repeats.
    pub ticket: u64,
    /// What is asked.
    pub ask: TerminalAsk,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The asks and answers read back as they were written, and the fields with defaults may be left out.
    #[test]
    fn messages_round_trip() {
        let ask = TerminalAsk::Create {
            command: "bash".into(),
            args: vec!["-c".into(), "ls".into()],
            env: BTreeMap::from([("A".to_owned(), "1".to_owned())]),
            cwd: Some(PathBuf::from("/w")),
            output_limit: Some(1000),
        };
        let text = serde_json::to_string(&ask).unwrap();
        assert_eq!(serde_json::from_str::<TerminalAsk>(&text).unwrap(), ask);
        assert_eq!(
            serde_json::from_str::<TerminalAsk>(r#"{"create":{"command":"ls"}}"#).unwrap(),
            TerminalAsk::Create {
                command: "ls".into(),
                args: Vec::new(),
                env: BTreeMap::new(),
                cwd: None,
                output_limit: None
            }
        );
        for answer in [
            TerminalAnswer::Created { id: "t1".into() },
            TerminalAnswer::Output {
                output: "hi\n".into(),
                truncated: false,
                exit: Some(TerminalExit {
                    code: Some(0),
                    signal: None,
                }),
            },
            TerminalAnswer::Exited {
                exit: TerminalExit {
                    code: None,
                    signal: Some("SIGKILL".into()),
                },
            },
            TerminalAnswer::Done {},
            TerminalAnswer::Failed {
                reason: "no".into(),
            },
        ] {
            let text = serde_json::to_string(&answer).unwrap();
            assert_eq!(
                serde_json::from_str::<TerminalAnswer>(&text).unwrap(),
                answer
            );
        }
    }
}
