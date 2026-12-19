//! The sessions of a connection: opening them, replaying a saved one, and the requests that reach one from the client.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use omc_wire::{Command, Conversation, Event, Opening, Setting, Slash};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::Acp;
use super::actor::{Actor, Control, Setup};
use super::client::Served;
use super::config::{self, Target};
use super::connection::Connection;
use super::content::{prompt_text, tool_servers};
use super::rpc::{AUTH_REQUIRED, RpcError};
use super::updates::{Translator, user_message};

/// How long a change of a setting is waited for before the request that asked for it fails.
const CHANGE_PATIENCE: Duration = Duration::from_secs(30);

/// The ids that [`fresh_id`] made, which this counter keeps apart from those made in the same instant.
static MADE: AtomicU64 = AtomicU64::new(0);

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
    /// What can be changed about it, and how it stands, as it was offered while opening.
    settings: Vec<Setting>,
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
pub(super) fn fresh_id(prefix: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    format!(
        "{prefix}-{nanos:x}-{:x}",
        MADE.fetch_add(1, Ordering::Relaxed)
    )
}

/// The folder the images of the session `id`'s prompts are kept in, under crab's own cache folder; nothing when the user has none.
fn pictures_folder(id: &str) -> Option<PathBuf> {
    dirs::cache_dir().map(|cache| cache.join("oh-my-crab").join("acp").join(id))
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
    let mut settings = Vec::new();
    let failure = loop {
        match events.recv().await {
            Some(Event::Commands(offered)) => slashes = offered,
            Some(Event::Settings(offered)) => settings = offered,
            Some(Event::Resumed(conversation)) => {
                return Ok(Opened {
                    commands,
                    events,
                    session,
                    slashes,
                    settings,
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
    let capabilities = connection.client();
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
        files: capabilities.files(),
        terminals: capabilities.terminal,
    };
    let opened = open(opening).await?;
    if load {
        replay(connection, &id, &start.cwd, &opened.conversation);
    }
    let (controls, requests) = unbounded_channel();
    let mut result = if load {
        json!({})
    } else {
        json!({ "sessionId": id })
    };
    config::add_state(&mut result, &opened.settings);
    let served = Arc::new(Served::new(
        Arc::clone(connection),
        id.clone(),
        capabilities,
    ));
    let actor = Actor::new(
        id.clone(),
        Arc::clone(connection),
        served,
        opened.commands,
        controls.clone(),
        Setup {
            cwd: start.cwd,
            settings: opened.settings,
            pictures: pictures_folder(&id),
        },
    );
    let task = tokio::spawn(actor.run(opened.events, requests, opened.session));
    lock(sessions).insert(
        id,
        Handle {
            controls: controls.clone(),
            task,
        },
    );
    Ok(Reply {
        result,
        announce: Some((controls, opened.slashes)),
    })
}

/// Tells the client, as the session `id` working in `cwd`, what `conversation` holds: each prompt as a `user_message_chunk` followed by what the agent did for it, and the conversation's name; how full the context was and what it cost are left out, since they are not what the conversation said.
fn replay(connection: &Connection, id: &str, cwd: &Path, conversation: &Conversation) {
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
            if !matches!(event, Event::Used(_) | Event::Spent(_)) {
                translator.updates(event).into_iter().for_each(update);
            }
        }
    }
    if let Some(title) = &conversation.title {
        translator
            .updates(&Event::Titled(title.clone()))
            .into_iter()
            .for_each(update);
    }
}

/// Handles `session/prompt`: starts a turn in the session and waits for it to end.
///
/// # Errors
///
/// Fails when the parameters are not a session id and content blocks, the session is not open, a block cannot be used, a turn is running in it already, or the turn fails.
pub(super) async fn prompt(sessions: &Sessions, params: Value) -> Result<Value, RpcError> {
    let params: PromptParams = serde_json::from_value(params)
        .map_err(|error| RpcError::invalid_params(error.to_string()))?;
    let controls = controls_of(sessions, &params.session_id)?;
    let pictures = pictures_folder(&params.session_id);
    let prompt = prompt_text(&params.prompt, pictures.as_deref())?;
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

/// Handles `session/set_config_option`, `session/set_mode` and `session/set_model`, as `method` says: gives the setting the value and waits for crab to report it changed. `session/set_config_option` answers with every config option as it now stands, the others with nothing.
///
/// # Errors
///
/// Fails when the parameters lack the session and the id or value the method takes, the session is not open, the value is not one the setting offers, crab refuses it, or it does not report the change in time.
pub(super) async fn configure(
    sessions: &Sessions,
    params: &Value,
    method: &str,
) -> Result<Value, RpcError> {
    let text = |name: &str| {
        params
            .get(name)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| RpcError::invalid_params(format!("{name} is missing or not a string")))
    };
    let (target, value) = match method {
        "session/set_config_option" => (Target::Id(text("configId")?), text("value")?),
        "session/set_mode" => (Target::MODE, text("modeId")?),
        _ => (Target::MODEL, text("modelId")?),
    };
    let controls = controls_of(sessions, &text("sessionId")?)?;
    let (done, changed) = oneshot::channel();
    let sent = controls.send(Control::Configure {
        target,
        value,
        done,
    });
    if sent.is_err() {
        return Err(RpcError::internal("the session has ended"));
    }
    let settings = tokio::time::timeout(CHANGE_PATIENCE, changed)
        .await
        .map_err(|_| RpcError::internal("crab did not report the change in time"))?
        .unwrap_or_else(|_| Err(RpcError::internal("the session ended before the change")))?;
    if method == "session/set_config_option" {
        Ok(json!({ "configOptions": config::config_options(&settings) }))
    } else {
        Ok(json!({}))
    }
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
fn lock(sessions: &Sessions) -> MutexGuard<'_, HashMap<String, Handle>> {
    sessions.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ids are valid conversation ids and never repeat.
    #[test]
    fn fresh_ids_are_valid_and_distinct() {
        let (a, b) = (fresh_id("crab"), fresh_id("crab"));
        assert_ne!(a, b);
        assert!(a.starts_with("crab-"));
        assert!(a.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    }

    /// Images are kept under crab's cache folder, in a folder of the session's own, and never in the system's temporary folder.
    #[test]
    fn pictures_are_kept_in_the_cache_folder() {
        let Some(cache) = dirs::cache_dir() else {
            return;
        };
        let folder = pictures_folder("s1").unwrap();
        assert_eq!(folder, cache.join("oh-my-crab").join("acp").join("s1"));
    }

    /// A request to change a setting needs a session that is open and the id and value the method names, and refuses anything else as bad parameters.
    #[tokio::test]
    async fn changes_need_a_session_and_values() {
        let sessions = Sessions::default();
        for (method, params) in [
            ("session/set_mode", json!({"sessionId":"x","modeId":"plan"})),
            ("session/set_model", json!({"sessionId":"x"})),
            ("session/set_model", json!({"modelId":"m"})),
            (
                "session/set_config_option",
                json!({"sessionId":"x","configId":"mode","value":true}),
            ),
        ] {
            let error = configure(&sessions, &params, method).await.unwrap_err();
            assert_eq!(error.code, super::super::rpc::INVALID_PARAMS, "{params}");
        }
    }
}
