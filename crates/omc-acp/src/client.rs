//! The client's own files and terminals, which crab uses in place of the disk and of its own shell when the client says it has them: what the client can do, and what crab's requests for it come to as ACP requests.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use omc_wire::{FileAnswer, FileAsk, TerminalAnswer, TerminalAsk, TerminalExit};
use serde_json::{Value, json};

use super::connection::{Answer, Peer};

/// How long the client is given to answer a request that is not a wait for a command to end.
const PATIENCE: Duration = Duration::from_secs(30);

/// What the client said it can do, in the `clientCapabilities` of `initialize`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct Capabilities {
    /// Whether it answers `fs/read_text_file`.
    pub(super) read: bool,
    /// Whether it answers `fs/write_text_file`.
    pub(super) write: bool,
    /// Whether it runs commands in terminals, answering the `terminal/*` methods.
    pub(super) terminal: bool,
    /// Whether it takes config options of type `boolean`, which it says by having `session.configOptions.boolean`.
    pub(super) boolean: bool,
    /// Whether it takes forms from the agent, which it says by having `elicitation.form`.
    pub(super) form: bool,
    /// Whether it can run the agent in a terminal to sign in, which it says by `auth.terminal`.
    pub(super) auth_terminal: bool,
    /// Whether it takes elicitations that send the reader to a URL, which it says by having `elicitation.url`.
    pub(super) url: bool,
}

impl Capabilities {
    /// What the `params` of `initialize` say the client can do; what they leave out it cannot.
    pub(super) fn of(params: &Value) -> Self {
        let at = |path: &[&str]| {
            let mut at = params.get("clientCapabilities");
            for key in path {
                at = at.and_then(|value| value.get(key));
            }
            at
        };
        let flag = |path: &[&str]| at(path).and_then(Value::as_bool).unwrap_or(false);
        Self {
            read: flag(&["fs", "readTextFile"]),
            write: flag(&["fs", "writeTextFile"]),
            terminal: flag(&["terminal"]),
            boolean: at(&["session", "configOptions", "boolean"])
                .is_some_and(|value| !value.is_null()),
            form: at(&["elicitation", "form"]).is_some_and(|value| !value.is_null()),
            auth_terminal: flag(&["auth", "terminal"]),
            url: at(&["elicitation", "url"]).is_some_and(|value| !value.is_null()),
        }
    }

    /// Whether crab should tell the harness the client serves files: it does when it does either half, and crab does the other half itself.
    pub(super) fn files(self) -> bool {
        self.read || self.write
    }
}

/// The client's files and terminals as one session uses them.
pub(super) struct Served<P: Peer> {
    /// Who the requests go to.
    peer: Arc<P>,
    /// The session the requests are made for.
    session: String,
    /// What the client can do.
    capabilities: Capabilities,
    /// The terminals the client made that were not released yet, so that they can be at the end of the session.
    live: Mutex<HashSet<String>>,
}

impl<P: Peer> Served<P> {
    /// The client's files and terminals for `session`, as far as `capabilities` say it has them.
    pub(super) fn new(peer: Arc<P>, session: String, capabilities: Capabilities) -> Self {
        Self {
            peer,
            session,
            capabilities,
            live: Mutex::new(HashSet::new()),
        }
    }

    /// Asks the client `method` with `params` for this session, waiting at most [`PATIENCE`] unless `patient` says the answer may take as long as a command does.
    async fn ask(&self, method: &str, mut params: Value, patient: bool) -> Answer {
        params["sessionId"] = json!(self.session);
        let asked = self.peer.ask(method, params);
        if patient {
            return asked.await;
        }
        tokio::time::timeout(PATIENCE, asked)
            .await
            .unwrap_or_else(|_| Err(super::rpc::RpcError::internal("the client did not answer")))
    }

    /// The answer to what crab asks of a text file: a read goes to the client when it serves reads, and is otherwise failed so that crab reads the disk; a write goes to the client when it serves writes, and is otherwise made on the disk here, so that it comes out as it would without the client's files.
    pub(super) async fn file(&self, ask: FileAsk) -> FileAnswer {
        match ask {
            FileAsk::Read { path, line, limit } if self.capabilities.read => {
                let mut params = json!({ "path": path });
                if let Some(line) = line {
                    params["line"] = json!(line);
                }
                if let Some(limit) = limit {
                    params["limit"] = json!(limit);
                }
                match self.ask("fs/read_text_file", params, false).await {
                    Ok(result) => match result.get("content").and_then(Value::as_str) {
                        Some(text) => FileAnswer::Text {
                            text: text.to_owned(),
                        },
                        None => failed_file("the client's answer has no content"),
                    },
                    Err(error) => failed_file(error.message),
                }
            }
            FileAsk::Read { .. } => failed_file("the client does not serve files to read"),
            FileAsk::Write { path, content } if self.capabilities.write => {
                let params = json!({ "path": path, "content": content });
                match self.ask("fs/write_text_file", params, false).await {
                    Ok(_) => FileAnswer::Written {},
                    Err(error) => failed_file(error.message),
                }
            }
            FileAsk::Write { path, content } => match write_disk(&path, &content) {
                Ok(()) => FileAnswer::Written {},
                Err(error) => failed_file(format!("cannot write {}: {error}", path.display())),
            },
        }
    }

    /// The answer to what crab asks of the client's terminals, each ask made as the ACP method of its name.
    pub(super) async fn terminal(&self, ask: TerminalAsk) -> TerminalAnswer {
        match ask {
            TerminalAsk::Create {
                command,
                args,
                env,
                cwd,
                output_limit,
            } => {
                let env: Vec<Value> = env
                    .into_iter()
                    .map(|(name, value)| json!({ "name": name, "value": value }))
                    .collect();
                let mut params = json!({ "command": command, "args": args, "env": env });
                if let Some(cwd) = cwd {
                    params["cwd"] = json!(cwd);
                }
                if let Some(limit) = output_limit {
                    params["outputByteLimit"] = json!(limit);
                }
                match self.ask("terminal/create", params, false).await {
                    Ok(result) => match result.get("terminalId").and_then(Value::as_str) {
                        Some(id) => {
                            self.live().insert(id.to_owned());
                            TerminalAnswer::Created { id: id.to_owned() }
                        }
                        None => failed_terminal("the client's answer has no terminalId"),
                    },
                    Err(error) => failed_terminal(error.message),
                }
            }
            TerminalAsk::Output { id } => {
                let params = json!({ "terminalId": id });
                match self.ask("terminal/output", params, false).await {
                    Ok(result) => TerminalAnswer::Output {
                        output: result
                            .get("output")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        truncated: result
                            .get("truncated")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        exit: result
                            .get("exitStatus")
                            .filter(|status| !status.is_null())
                            .map(exit_of),
                    },
                    Err(error) => failed_terminal(error.message),
                }
            }
            TerminalAsk::WaitForExit { id } => {
                let params = json!({ "terminalId": id });
                match self.ask("terminal/wait_for_exit", params, true).await {
                    Ok(result) => TerminalAnswer::Exited {
                        exit: exit_of(&result),
                    },
                    Err(error) => failed_terminal(error.message),
                }
            }
            TerminalAsk::Kill { id } => {
                let params = json!({ "terminalId": id });
                match self.ask("terminal/kill", params, false).await {
                    Ok(_) => TerminalAnswer::Done {},
                    Err(error) => failed_terminal(error.message),
                }
            }
            TerminalAsk::Release { id } => {
                self.live().remove(&id);
                let params = json!({ "terminalId": id });
                match self.ask("terminal/release", params, false).await {
                    Ok(_) => TerminalAnswer::Done {},
                    Err(error) => failed_terminal(error.message),
                }
            }
        }
    }

    /// Releases the terminals that were made and not released, which the session leaves behind when it ends.
    pub(super) async fn release_all(&self) {
        let left: Vec<String> = self.live().drain().collect();
        for id in left {
            let _ = self
                .ask("terminal/release", json!({ "terminalId": id }), false)
                .await;
        }
    }

    /// The ids of the terminals not released, locked.
    fn live(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.live.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// How a command ended, from an ACP exit status: its `exitCode` and `signal`.
fn exit_of(status: &Value) -> TerminalExit {
    TerminalExit {
        code: status
            .get("exitCode")
            .and_then(Value::as_i64)
            .and_then(|code| i32::try_from(code).ok()),
        signal: status
            .get("signal")
            .and_then(Value::as_str)
            .map(str::to_owned),
    }
}

/// The answer that says the client could not serve a file request, because of `reason`.
fn failed_file(reason: impl Into<String>) -> FileAnswer {
    FileAnswer::Failed {
        reason: reason.into(),
    }
}

/// The answer that says the client could not serve a terminal request, because of `reason`.
fn failed_terminal(reason: impl Into<String>) -> TerminalAnswer {
    TerminalAnswer::Failed {
        reason: reason.into(),
    }
}

/// Makes the file at `path` hold `content`, making it and the folders it is in when they are not there.
///
/// # Errors
///
/// Fails with what the disk said when the folders or the file cannot be made.
fn write_disk(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder)?;
    }
    std::fs::write(path, content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use super::super::rpc::RpcError;

    /// A client that answers by `answer` and remembers what it was asked.
    struct Fake {
        /// The requests it got, in order, with their parameters.
        log: Mutex<Vec<(String, Value)>>,
        /// How it answers a request.
        answer: fn(&str, &Value) -> Answer,
    }

    impl Peer for Fake {
        /// Remembers the request and answers it.
        fn ask(&self, method: &str, params: Value) -> impl Future<Output = Answer> + Send {
            let answer = (self.answer)(method, &params);
            self.log.lock().unwrap().push((method.to_owned(), params));
            async move { answer }
        }
    }

    /// A session served by a client with `capabilities` that answers by `answer`.
    fn served(
        capabilities: Capabilities,
        answer: fn(&str, &Value) -> Answer,
    ) -> (Served<Fake>, Arc<Fake>) {
        let fake = Arc::new(Fake {
            log: Mutex::new(Vec::new()),
            answer,
        });
        (
            Served::new(Arc::clone(&fake), "s1".to_owned(), capabilities),
            fake,
        )
    }

    /// Everything the client can do.
    const ALL: Capabilities = Capabilities {
        read: true,
        write: true,
        terminal: true,
        boolean: false,
        form: false,
        auth_terminal: false,
        url: false,
    };

    /// What a scripted client says to every file and terminal request.
    fn scripted(method: &str, params: &Value) -> Answer {
        match method {
            "fs/read_text_file" if params["path"] == "/gone" => {
                Err(RpcError::new(-32002, "no such file"))
            }
            "fs/read_text_file" => Ok(json!({ "content": "from the editor\n" })),
            "fs/write_text_file" => Ok(json!({})),
            "terminal/create" => Ok(json!({ "terminalId": "term-1" })),
            "terminal/output" => Ok(json!({
                "output": "hi\n", "truncated": true,
                "exitStatus": { "exitCode": 3, "signal": null }
            })),
            "terminal/wait_for_exit" => Ok(json!({ "exitCode": null, "signal": "SIGKILL" })),
            _ => Ok(json!({})),
        }
    }

    /// The capabilities are what `initialize` says, and nothing it leaves out.
    #[test]
    fn capabilities_are_read_from_initialize() {
        let params = json!({"protocolVersion":1,"clientCapabilities":{
            "fs":{"readTextFile":true,"writeTextFile":false},"terminal":true,
            "session":{"configOptions":{"boolean":{}}}}});
        let said = Capabilities::of(&params);
        assert_eq!(
            said,
            Capabilities {
                read: true,
                write: false,
                terminal: true,
                boolean: true,
                form: false,
                auth_terminal: false,
                url: false
            }
        );
        assert!(said.files());
        assert_eq!(Capabilities::of(&json!({})), Capabilities::default());
        assert!(!Capabilities::of(&json!({"clientCapabilities":{"fs":{}}})).files());
        assert!(!Capabilities::of(&Value::Null).terminal);
        let session = json!({"clientCapabilities":{"session":{"configOptions":{}}}});
        assert!(!Capabilities::of(&session).boolean);
        let forms = json!({"clientCapabilities":{"elicitation":{"form":{},"url":null}}});
        assert!(Capabilities::of(&forms).form);
        let none = json!({"clientCapabilities":{"elicitation":{"form":null,"url":{}}}});
        assert!(!Capabilities::of(&none).form);
        assert!(!Capabilities::of(&json!({"clientCapabilities":{"elicitation":{}}})).form);
        let auth =
            json!({"clientCapabilities":{"auth":{"terminal":true},"elicitation":{"url":{}}}});
        assert!(Capabilities::of(&auth).auth_terminal);
        assert!(Capabilities::of(&auth).url);
        assert!(
            !Capabilities::of(&json!({"clientCapabilities":{"auth":{"terminal":false}}}))
                .auth_terminal
        );
    }

    /// A read is asked of the client with the path and the lines wanted, and its text comes back as the text; an error comes back as a failure, which makes crab read the disk.
    #[tokio::test]
    async fn reads_go_to_the_client() {
        let (served, fake) = served(ALL, scripted);
        let ask = |path: &str| FileAsk::Read {
            path: PathBuf::from(path),
            line: Some(2),
            limit: Some(5),
        };
        assert_eq!(
            served.file(ask("/w/a.rs")).await,
            FileAnswer::Text {
                text: "from the editor\n".to_owned()
            }
        );
        assert_eq!(
            fake.log.lock().unwrap()[0],
            (
                "fs/read_text_file".to_owned(),
                json!({"sessionId":"s1","path":"/w/a.rs","line":2,"limit":5})
            )
        );
        let FileAnswer::Failed { reason } = served.file(ask("/gone")).await else {
            panic!("a read of a missing file did not fail");
        };
        assert_eq!(reason, "no such file");
    }

    /// A write is asked of the client, which is the only one that writes it.
    #[tokio::test]
    async fn writes_go_to_the_client() {
        let (served, fake) = served(ALL, scripted);
        let answer = served
            .file(FileAsk::Write {
                path: PathBuf::from("/w/never-written.txt"),
                content: "x".to_owned(),
            })
            .await;
        assert_eq!(answer, FileAnswer::Written {});
        assert_eq!(
            fake.log.lock().unwrap()[0],
            (
                "fs/write_text_file".to_owned(),
                json!({"sessionId":"s1","path":"/w/never-written.txt","content":"x"})
            )
        );
        assert!(!Path::new("/w/never-written.txt").exists());
    }

    /// A client that serves only writes has reads failed, so crab reads the disk, and one that serves only reads has writes made on the disk here; neither asks the client the half it lacks.
    #[tokio::test]
    async fn the_half_a_client_lacks_is_served_here() {
        let writes_only = Capabilities {
            read: false,
            write: true,
            terminal: false,
            boolean: false,
            form: false,
            auth_terminal: false,
            url: false,
        };
        let (served_writes, fake) = served(writes_only, scripted);
        let read = FileAsk::Read {
            path: PathBuf::from("/w/a.rs"),
            line: None,
            limit: None,
        };
        assert!(matches!(
            served_writes.file(read).await,
            FileAnswer::Failed { .. }
        ));
        assert!(fake.log.lock().unwrap().is_empty());

        let reads_only = Capabilities {
            read: true,
            write: false,
            terminal: false,
            boolean: false,
            form: false,
            auth_terminal: false,
            url: false,
        };
        let (served_reads, fake) = served(reads_only, scripted);
        let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../build/tests/omc-acp-fs");
        let _ = std::fs::remove_dir_all(&folder);
        let path = folder.join("deeper/a.txt");
        let written = served_reads
            .file(FileAsk::Write {
                path: path.clone(),
                content: "kept".to_owned(),
            })
            .await;
        assert_eq!(written, FileAnswer::Written {});
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept");
        assert!(fake.log.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&folder);
    }

    /// A command is created with its environment as name and value pairs, its folder and its output limit, and the terminal it gets is released when the session ends if crab did not.
    #[tokio::test]
    async fn terminals_are_made_and_released() {
        let (served, fake) = served(ALL, scripted);
        let created = served
            .terminal(TerminalAsk::Create {
                command: "bash".to_owned(),
                args: vec!["-c".to_owned(), "ls".to_owned()],
                env: BTreeMap::from([("A".to_owned(), "1".to_owned())]),
                cwd: Some(PathBuf::from("/w")),
                output_limit: Some(1000),
            })
            .await;
        assert_eq!(
            created,
            TerminalAnswer::Created {
                id: "term-1".to_owned()
            }
        );
        assert_eq!(
            fake.log.lock().unwrap()[0],
            (
                "terminal/create".to_owned(),
                json!({"sessionId":"s1","command":"bash","args":["-c","ls"],
                    "env":[{"name":"A","value":"1"}],"cwd":"/w","outputByteLimit":1000})
            )
        );
        served.release_all().await;
        assert_eq!(
            fake.log.lock().unwrap()[1],
            (
                "terminal/release".to_owned(),
                json!({"sessionId":"s1","terminalId":"term-1"})
            )
        );
        served.release_all().await;
        assert_eq!(fake.log.lock().unwrap().len(), 2);
    }

    /// Output, waiting, killing and releasing are the ACP methods of their names, with the exit status mapped field for field.
    #[tokio::test]
    async fn terminal_asks_map_to_their_methods() {
        let (served, fake) = served(ALL, scripted);
        let id = || "term-1".to_owned();
        assert_eq!(
            served.terminal(TerminalAsk::Output { id: id() }).await,
            TerminalAnswer::Output {
                output: "hi\n".to_owned(),
                truncated: true,
                exit: Some(TerminalExit {
                    code: Some(3),
                    signal: None
                })
            }
        );
        assert_eq!(
            served.terminal(TerminalAsk::WaitForExit { id: id() }).await,
            TerminalAnswer::Exited {
                exit: TerminalExit {
                    code: None,
                    signal: Some("SIGKILL".to_owned())
                }
            }
        );
        assert_eq!(
            served.terminal(TerminalAsk::Kill { id: id() }).await,
            TerminalAnswer::Done {}
        );
        assert_eq!(
            served.terminal(TerminalAsk::Release { id: id() }).await,
            TerminalAnswer::Done {}
        );
        let methods: Vec<String> = fake
            .log
            .lock()
            .unwrap()
            .iter()
            .map(|(method, _)| method.clone())
            .collect();
        assert_eq!(
            methods,
            [
                "terminal/output",
                "terminal/wait_for_exit",
                "terminal/kill",
                "terminal/release"
            ]
        );
    }

    /// A client that answers with an error, or with an answer that lacks what ACP says it has, fails the request with a reason.
    #[tokio::test]
    async fn bad_answers_fail_the_request() {
        let (refusing, _) = served(ALL, |_, _| Err(RpcError::new(-1, "not allowed")));
        let create = TerminalAsk::Create {
            command: "ls".to_owned(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            output_limit: None,
        };
        assert_eq!(
            refusing.terminal(create).await,
            TerminalAnswer::Failed {
                reason: "not allowed".to_owned()
            }
        );
        let (empty, _) = served(ALL, |_, _| Ok(json!({})));
        let read = FileAsk::Read {
            path: PathBuf::from("/w/a"),
            line: None,
            limit: None,
        };
        assert!(matches!(empty.file(read).await, FileAnswer::Failed { .. }));
    }
}
