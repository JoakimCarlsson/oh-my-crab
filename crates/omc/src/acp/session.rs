//! The sessions of a connection: opening them, replaying a saved one, and running each one's turns, approvals and cancellations.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use omc_wire::{Command, Conversation, Event, LanguageAnswer, Opening, Permission, Slash};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::Acp;
use super::connection::Connection;
use super::content::{prompt_text, tool_servers};
use super::rpc::{AUTH_REQUIRED, RpcError};
use super::updates::{
    Translator, choose, commands_update, permission_request, trust_answer, trust_request,
    user_message,
};

/// How long a session that is closed is given to wind down, hooks included, before it is left behind.
const CLOSE_GRACE: Duration = Duration::from_secs(5);

/// The ids that `session/new` made, which this counter keeps apart from those made in the same instant.
static MADE: AtomicU64 = AtomicU64::new(0);

/// How a turn ended: its ACP stop reason, or the error the prompt request is answered with.
type Ended = Result<&'static str, RpcError>;

/// The sessions of a connection, by id.
pub(super) type Sessions = Mutex<HashMap<String, Handle>>;

/// What the connection keeps of a session to talk to it.
#[derive(Debug)]
pub(super) struct Handle {
    /// Where the session's requests go.
    controls: UnboundedSender<Control>,
    /// The task that runs the session, which ends when it is closed.
    task: JoinHandle<()>,
}

/// What a session is asked to do besides what its harness tells it.
#[derive(Debug)]
pub(super) enum Control {
    /// Starts a turn with this prompt, and answers `done` when it ends.
    Prompt {
        /// The words of the prompt.
        text: String,
        /// The files attached.
        files: Vec<PathBuf>,
        /// Where the turn's end is reported.
        done: oneshot::Sender<Ended>,
    },
    /// Stops the running turn.
    Cancel,
    /// Tells the client the commands the agent offers.
    Announce(Vec<Slash>),
    /// The client answered the approval request made for the question under `ticket`.
    Asked {
        /// The question.
        ticket: u64,
        /// The client's answer.
        answer: Result<Value, RpcError>,
    },
    /// The client answered the trust request made under `ticket`.
    Trusted {
        /// The request.
        ticket: u64,
        /// The client's answer.
        answer: Result<Value, RpcError>,
    },
    /// Ends the session.
    Close,
}

/// A turn that was started and has not ended.
#[derive(Debug)]
struct Turn {
    /// Where its end is reported.
    done: oneshot::Sender<Ended>,
    /// Whether it has got under way, after which a failure is the harness going on after a problem rather than the end.
    active: bool,
    /// Whether the client cancelled it.
    cancelled: bool,
}

/// The answer to a `session/new` or `session/load`, and what is sent to the client once it is on its way.
#[derive(Debug)]
pub(super) struct Reply {
    /// The result of the request.
    pub(super) result: Value,
    /// The session to tell, after the result is sent, the commands it offers.
    pub(super) announce: Option<(UnboundedSender<Control>, Vec<Slash>)>,
}

/// A conversation that is open and has told what it holds.
struct Opened {
    /// Where the harness's commands go.
    commands: UnboundedSender<Command>,
    /// What the harness reports.
    events: UnboundedReceiver<Event>,
    /// The task that runs the harness.
    session: JoinHandle<()>,
    /// The commands behind a slash it offered while opening.
    slashes: Vec<Slash>,
    /// The turns it was saved with.
    conversation: Conversation,
}

/// The parameters of `session/new` and `session/load`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Start {
    /// The session to load; not given for a new one.
    #[serde(default)]
    session_id: Option<String>,
    /// The folder the agent works in.
    cwd: PathBuf,
    /// The tool servers to give the agent.
    #[serde(default)]
    mcp_servers: Vec<Value>,
}

/// The parameters of `session/prompt`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromptParams {
    /// The session to prompt.
    session_id: String,
    /// The content blocks of the prompt.
    prompt: Vec<Value>,
}

/// An id that begins with `prefix` and that no other call of this process or of another run made, made of ASCII letters, digits and `-` so that a conversation can be saved under it.
fn fresh_id(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    format!(
        "{prefix}-{nanos:x}-{:x}",
        MADE.fetch_add(1, Ordering::Relaxed)
    )
}

/// Opens the conversation `opening` describes and waits until it says it holds its saved turns, which is when it is ready.
///
/// # Errors
///
/// Fails with the reason the harness gave when it could not open, as [`AUTH_REQUIRED`] when the account is signed out.
async fn open(opening: Opening) -> Result<Opened, RpcError> {
    let (commands, received) = unbounded_channel();
    let (sent, mut events) = unbounded_channel();
    let session = tokio::spawn(omc_session::run(received, sent));
    let _ = commands.send(Command::Open(opening));
    let mut slashes = Vec::new();
    let failure = loop {
        match events.recv().await {
            Some(Event::Commands(offered)) => slashes = offered,
            Some(Event::Resumed(conversation)) => {
                return Ok(Opened {
                    commands,
                    events,
                    session,
                    slashes,
                    conversation,
                });
            }
            Some(Event::Failed(reason)) => break RpcError::internal(reason),
            Some(Event::SignedOut { reason, .. }) => {
                break RpcError::new(
                    AUTH_REQUIRED,
                    format!(
                        "signed out: {reason}; sign in with crab's own means, as docs/getting-started.md describes"
                    ),
                );
            }
            Some(_) => {}
            None => {
                break RpcError::internal("the harness stopped while the conversation opened");
            }
        }
    };
    let _ = commands.send(Command::Close);
    session.abort();
    Err(failure)
}

/// Starts a session for `session/new`, or for `session/load` when `load` is set: opens its conversation under the session's id, replays the saved turns to the client when loading, and keeps the session on the connection.
///
/// # Errors
///
/// Fails when the parameters are not a folder, tool servers and, for `load`, a session id, when the folder is not absolute, when the session to load is already open on this connection, or when the conversation cannot be opened.
pub(super) async fn start(
    acp: &Acp,
    connection: &Arc<Connection>,
    sessions: &Arc<Sessions>,
    params: Value,
    load: bool,
) -> Result<Reply, RpcError> {
    let start: Start = serde_json::from_value(params)
        .map_err(|error| RpcError::invalid_params(error.to_string()))?;
    if !start.cwd.is_absolute() {
        return Err(RpcError::invalid_params("cwd must be an absolute path"));
    }
    let id = match (load, start.session_id) {
        (true, Some(id)) => id,
        (true, None) => return Err(RpcError::invalid_params("sessionId is missing")),
        (false, _) => fresh_id("crab"),
    };
    if load && lock(sessions).contains_key(&id) {
        return Err(RpcError::invalid_params("that session is already open"));
    }
    let opening = Opening {
        directory: start.cwd.clone(),
        home: None,
        provider: acp.provider.clone().unwrap_or_default(),
        model: acp.model.clone(),
        yolo: acp.yolo,
        tools: tool_servers(&start.mcp_servers)?,
        denied: Vec::new(),
        disabled: Vec::new(),
        conversation: Some(id.clone()),
        history: None,
        keep: None,
        defaults: Vec::new(),
        before: None,
        languages: false,
        navigation: false,
        exhibits: false,
    };
    let opened = open(opening).await?;
    if load {
        replay(connection, &id, &start.cwd, &opened.conversation);
    }
    let (controls, requests) = unbounded_channel();
    let actor = Actor {
        id: id.clone(),
        connection: Arc::clone(connection),
        commands: opened.commands,
        controls: controls.clone(),
        translator: Translator::new(start.cwd),
        turn: None,
        asks: HashMap::new(),
    };
    let task = tokio::spawn(actor.run(opened.events, requests, opened.session));
    lock(sessions).insert(
        id.clone(),
        Handle {
            controls: controls.clone(),
            task,
        },
    );
    Ok(Reply {
        result: if load {
            json!({})
        } else {
            json!({ "sessionId": id })
        },
        announce: Some((controls, opened.slashes)),
    })
}

/// Tells the client, as the session `id` working in `cwd`, what `conversation` holds: each prompt as a `user_message_chunk` followed by what the agent did for it.
fn replay(connection: &Connection, id: &str, cwd: &std::path::Path, conversation: &Conversation) {
    let mut translator = Translator::new(cwd.to_path_buf());
    let update = |update: Value| {
        connection.notify(
            "session/update",
            json!({ "sessionId": id, "update": update }),
        );
    };
    for turn in &conversation.turns {
        if !turn.prompt.is_empty() {
            update(user_message(&turn.prompt));
        }
        for event in &turn.events {
            translator.updates(event).into_iter().for_each(update);
        }
    }
}

/// Handles `session/prompt`: starts a turn in the session and waits for it to end.
///
/// # Errors
///
/// Fails when the parameters are not a session id and content blocks, the session is not open, a turn is running in it already, or the turn fails.
pub(super) async fn prompt(sessions: &Sessions, params: Value) -> Result<Value, RpcError> {
    let params: PromptParams = serde_json::from_value(params)
        .map_err(|error| RpcError::invalid_params(error.to_string()))?;
    let controls = controls_of(sessions, &params.session_id)?;
    let prompt = prompt_text(&params.prompt)?;
    let (done, ended) = oneshot::channel();
    let sent = controls.send(Control::Prompt {
        text: prompt.text,
        files: prompt.files,
        done,
    });
    if sent.is_err() {
        return Err(RpcError::internal("the session has ended"));
    }
    let reason = ended
        .await
        .unwrap_or_else(|_| Err(RpcError::internal("the session ended during the turn")))?;
    Ok(json!({ "stopReason": reason }))
}

/// Handles the `session/cancel` notification in `params`: stops the session's running turn; a session that is not open, or parameters that name none, are ignored.
pub(super) fn cancel(sessions: &Sessions, params: &Value) {
    let Some(id) = params.get("sessionId").and_then(Value::as_str) else {
        return;
    };
    if let Ok(controls) = controls_of(sessions, id) {
        let _ = controls.send(Control::Cancel);
    }
}

/// Sends the commands `reply` says to once its result is on its way to the client.
pub(super) fn announce(reply: Option<(UnboundedSender<Control>, Vec<Slash>)>) {
    if let Some((controls, slashes)) = reply {
        let _ = controls.send(Control::Announce(slashes));
    }
}

/// Closes every session and waits, a while, for each to wind down.
pub(super) async fn close_all(sessions: &Sessions) {
    let handles: Vec<Handle> = lock(sessions).drain().map(|(_, handle)| handle).collect();
    for handle in handles {
        let _ = handle.controls.send(Control::Close);
        let _ = handle.task.await;
    }
}

/// The channel to the session `id`.
///
/// # Errors
///
/// Fails when no session on the connection has that id.
fn controls_of(sessions: &Sessions, id: &str) -> Result<UnboundedSender<Control>, RpcError> {
    lock(sessions)
        .get(id)
        .map(|handle| handle.controls.clone())
        .ok_or_else(|| RpcError::invalid_params(format!("no session has the id {id}")))
}

/// The sessions, locked; a lock a panic poisoned is taken all the same, since the map is never left half changed.
fn lock(sessions: &Sessions) -> std::sync::MutexGuard<'_, HashMap<String, Handle>> {
    sessions.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether `event` shows the turn has got under way, after which a [`Event::Failed`] no longer ends it.
fn is_activity(event: &Event) -> bool {
    matches!(
        event,
        Event::Used(_)
            | Event::Spent(_)
            | Event::Said(_)
            | Event::Tool(_)
            | Event::Started(_)
            | Event::Thought(_)
    )
}

/// How `event` ends `turn`, if it does: a finished turn with the stop reason `end_turn`, or `cancelled` when the client cancelled it, whatever else it says; a turn that finished with a reason, failed before it got under way, or found the account signed out, with an error. Nothing while the turn goes on.
fn ending(event: &Event, turn: &Turn) -> Option<Ended> {
    let cancelled = Ok("cancelled");
    match event {
        Event::Finished(_) if turn.cancelled => Some(cancelled),
        Event::Finished(None) => Some(Ok("end_turn")),
        Event::Finished(Some(reason)) => Some(Err(RpcError::internal(reason))),
        Event::SignedOut { reason, .. } if !turn.cancelled => Some(Err(RpcError::new(
            AUTH_REQUIRED,
            format!(
                "signed out: {reason}; sign in with crab's own means, as docs/getting-started.md describes"
            ),
        ))),
        Event::Failed(_) if !turn.active && turn.cancelled => Some(cancelled),
        Event::Failed(reason) if !turn.active => Some(Err(RpcError::internal(reason))),
        _ => None,
    }
}

/// One session: what its harness reports and what the client asks of it, taken one at a time.
struct Actor {
    /// The session's id.
    id: String,
    /// The connection updates and requests go out on.
    connection: Arc<Connection>,
    /// Where the harness's commands go.
    commands: UnboundedSender<Command>,
    /// The session's own requests, which answers to the client's requests come back on.
    controls: UnboundedSender<Control>,
    /// Turns the harness's events into updates.
    translator: Translator,
    /// The turn that runs, if one does.
    turn: Option<Turn>,
    /// The questions the client was asked to approve and has not answered, by ticket.
    asks: HashMap<u64, Permission>,
}

impl Actor {
    /// Runs the session until it is closed or its harness ends, then closes the harness, giving it [`CLOSE_GRACE`] to wind down.
    async fn run(
        mut self,
        mut events: UnboundedReceiver<Event>,
        mut requests: UnboundedReceiver<Control>,
        session: JoinHandle<()>,
    ) {
        loop {
            tokio::select! {
                event = events.recv() => match event {
                    Some(event) => self.event(event),
                    None => {
                        self.end_turn(Err(RpcError::internal("the harness stopped before the turn ended")));
                        break;
                    }
                },
                request = requests.recv() => match request {
                    Some(Control::Close) | None => break,
                    Some(request) => self.control(request),
                },
            }
        }
        let _ = self.commands.send(Command::Close);
        let _ = tokio::time::timeout(CLOSE_GRACE, session).await;
    }

    /// Tells the client `update` of this session.
    fn update(&self, update: Value) {
        self.connection.notify(
            "session/update",
            json!({ "sessionId": self.id, "update": update }),
        );
    }

    /// Reports the end of the turn that runs, if one does.
    fn end_turn(&mut self, ended: Ended) {
        if let Some(turn) = self.turn.take() {
            let _ = turn.done.send(ended);
        }
    }

    /// Sends the harness `command`; a harness that has ended takes none.
    fn command(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    /// Takes what the harness reported: tells the client what it says, ends the turn it ends, and answers what waits on an answer.
    fn event(&mut self, event: Event) {
        for update in self.translator.updates(&event) {
            self.update(update);
        }
        if let Some(ended) = self.turn.as_ref().and_then(|turn| ending(&event, turn)) {
            self.end_turn(ended);
        } else if let Event::Failed(reason) = &event {
            eprintln!("crab acp: {reason}");
        }
        if is_activity(&event)
            && let Some(turn) = &mut self.turn
        {
            turn.active = true;
        }
        match event {
            Event::Ask(permission) => self.ask(permission),
            Event::Trust(request) => {
                let ticket = request.ticket;
                let params = trust_request(&self.id, &request);
                self.request(params, move |answer| Control::Trusted { ticket, answer });
            }
            Event::Inquire(inquiry) => self.command(Command::Answer {
                ticket: inquiry.ticket,
                replies: None,
            }),
            Event::Language(request) => self.command(Command::Language {
                ticket: request.ticket,
                answer: LanguageAnswer::Unsupported {
                    reason: "crab acp answers no language questions".to_owned(),
                },
            }),
            _ => {}
        }
    }

    /// Asks the client to approve `permission`, as an update of the tool call it is for when one is open, and keeps it until the client answers.
    fn ask(&mut self, permission: Permission) {
        let ticket = permission.ticket;
        let call = self.translator.open_call(permission.command.as_deref());
        let params = permission_request(&self.id, &permission, call);
        self.asks.insert(ticket, permission);
        self.request(params, move |answer| Control::Asked { ticket, answer });
    }

    /// Sends the client a `session/request_permission` with `params` without waiting, and has `reply` turn its answer into the control that goes back to this session.
    fn request(
        &self,
        params: Value,
        reply: impl FnOnce(Result<Value, RpcError>) -> Control + Send + 'static,
    ) {
        let connection = Arc::clone(&self.connection);
        let controls = self.controls.clone();
        tokio::spawn(async move {
            let answer = connection.ask("session/request_permission", params).await;
            let _ = controls.send(reply(answer));
        });
    }

    /// Does what the client asked of the session.
    fn control(&mut self, control: Control) {
        match control {
            Control::Prompt { text, files, done } => {
                if self.turn.is_some() {
                    let _ = done.send(Err(RpcError::new(
                        super::rpc::INVALID_REQUEST,
                        "a turn is running in this session already",
                    )));
                    return;
                }
                self.turn = Some(Turn {
                    done,
                    active: false,
                    cancelled: false,
                });
                self.command(Command::Prompt {
                    text,
                    files,
                    turn: Some(fresh_id("turn")),
                    context: None,
                });
            }
            Control::Cancel => {
                if let Some(turn) = &mut self.turn {
                    turn.cancelled = true;
                    self.command(Command::Cancel);
                }
                for (ticket, _) in std::mem::take(&mut self.asks) {
                    self.command(Command::Choose {
                        ticket,
                        option: None,
                        note: None,
                    });
                }
            }
            Control::Announce(slashes) => self.update(commands_update(&slashes)),
            Control::Asked { ticket, answer } => {
                if let Some(permission) = self.asks.remove(&ticket) {
                    self.command(choose(&permission, &answer));
                }
            }
            Control::Trusted { ticket, answer } => {
                if let Some(command) = trust_answer(ticket, &answer) {
                    self.command(command);
                }
            }
            Control::Close => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A turn that has the given state.
    fn turn(active: bool, cancelled: bool) -> Turn {
        Turn {
            done: oneshot::channel().0,
            active,
            cancelled,
        }
    }

    /// The text of the error `ended` is, or the stop reason.
    fn shown(ended: Option<Ended>) -> Option<Result<&'static str, (i64, String)>> {
        ended.map(|ended| ended.map_err(|error| (error.code, error.message)))
    }

    /// A finished turn ends well, `cancelled` when the client cancelled, and with the reason when it finished with one.
    #[test]
    fn finishing_gives_the_stop_reason() {
        let finished = Event::Finished(None);
        assert_eq!(
            shown(ending(&finished, &turn(true, false))),
            Some(Ok("end_turn"))
        );
        assert_eq!(
            shown(ending(&finished, &turn(true, true))),
            Some(Ok("cancelled"))
        );
        let failed = Event::Finished(Some("rate limited".to_owned()));
        assert_eq!(
            shown(ending(&failed, &turn(true, false))),
            Some(Err((
                super::super::rpc::INTERNAL_ERROR,
                "rate limited".to_owned()
            )))
        );
        assert_eq!(
            shown(ending(&failed, &turn(true, true))),
            Some(Ok("cancelled"))
        );
    }

    /// A failure before the turn got under way ends it, and one after is only a warning, as for `crab exec`.
    #[test]
    fn failing_ends_the_turn_only_before_it_starts() {
        let failed = Event::Failed("no key".to_owned());
        assert_eq!(
            shown(ending(&failed, &turn(false, false))),
            Some(Err((
                super::super::rpc::INTERNAL_ERROR,
                "no key".to_owned()
            )))
        );
        assert_eq!(ending(&failed, &turn(true, false)).map(|_| ()), None);
        assert_eq!(
            ending(&Event::Said("x".to_owned()), &turn(false, false)).map(|_| ()),
            None
        );
    }

    /// A signed-out account ends the turn with the authentication error.
    #[test]
    fn signing_out_needs_authentication() {
        let event = Event::SignedOut {
            reason: "expired".to_owned(),
            account: None,
        };
        let Some(Err(error)) = ending(&event, &turn(true, false)) else {
            panic!("the turn did not end in an error");
        };
        assert_eq!(error.code, AUTH_REQUIRED);
        assert!(error.message.contains("expired"));
    }

    /// Session ids are valid conversation ids and never repeat.
    #[test]
    fn fresh_ids_are_valid_and_distinct() {
        let (a, b) = (fresh_id("crab"), fresh_id("crab"));
        assert_ne!(a, b);
        assert!(a.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    }
}
