//! One session at work: what its harness reports and what the client asks of it, taken one at a time.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use omc_wire::{Command, Event, Inquiry, LanguageAnswer, Permission, Setting, Slash};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio::sync::oneshot;
use tokio::task::{AbortHandle, JoinHandle, JoinSet};

use super::client::Served;
use super::config::{self, Requested, Target};
use super::connection::Connection;
use super::inquiry::{Way, ask};
use super::rpc::{AUTH_REQUIRED, INVALID_REQUEST, RpcError};
use super::session::fresh_id;
use super::updates::{
    Translator, choose, commands_update, permission_request, trust_answer, trust_request,
};

/// How long a session that is closed is given to wind down, hooks included, before it is left behind.
const CLOSE_GRACE: Duration = Duration::from_secs(5);

/// How a turn ended: its ACP stop reason, or the error the prompt request is answered with.
pub(super) type Ended = Result<&'static str, RpcError>;

/// How a change of a setting ended: the settings as they stand after it, or why it failed.
pub(super) type Changed = Result<Vec<Setting>, RpcError>;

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
    /// Gives a setting a value, and answers `done` with the settings once crab reports them changed.
    Configure {
        /// The setting.
        target: Target,
        /// The value, one of the setting's picks.
        value: Requested,
        /// Where the outcome is reported.
        done: oneshot::Sender<Changed>,
    },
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
    /// Names the conversation `title`, which is already in its stored form, and answers `done` with the name it has once crab reports it.
    Rename {
        /// The new name.
        title: String,
        /// Where the stored name, or the failure, is reported.
        done: oneshot::Sender<Result<String, RpcError>>,
    },
}

/// A turn that was started and has not ended.
#[derive(Debug)]
pub(super) struct Turn {
    /// Where its end is reported.
    pub(super) done: oneshot::Sender<Ended>,
    /// Whether it has got under way, after which a failure is the harness going on after a problem rather than the end.
    pub(super) active: bool,
    /// Whether the client cancelled it.
    pub(super) cancelled: bool,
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
pub(super) fn ending(event: &Event, turn: &Turn) -> Option<Ended> {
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
pub(super) struct Actor {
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
    /// The forms of the `ask` tool that are being put to the client, by ticket, which are dropped when the turn is cancelled.
    forms: HashMap<u64, AbortHandle>,
    /// The settings as crab last reported them.
    settings: Vec<Setting>,
    /// Where the outcome of the change of a setting that was asked for goes once crab reports it.
    changing: Option<oneshot::Sender<Changed>>,
    /// The folder the images of prompts are kept in, which is removed when the session ends.
    pictures: Option<PathBuf>,
    /// The conversation's name, when it has one.
    title: Option<String>,
    /// Where the outcome of a rename that was asked for goes once crab reports the name.
    renaming: Option<oneshot::Sender<Result<String, RpcError>>>,
    /// What the harness reported while the session was being set up, taken before anything else.
    backlog: Vec<Event>,
    /// The client's files and terminals, which crab's requests for them are put to.
    served: Arc<Served<Connection>>,
    /// The requests of crab for the client's files and terminals that are being served.
    requests: JoinSet<()>,
}

/// What a session starts with.
pub(super) struct Setup {
    /// The folder the session works in.
    pub(super) cwd: PathBuf,
    /// What can be changed about the conversation, as it was offered when it opened.
    pub(super) settings: Vec<Setting>,
    /// Where the images of the session's prompts are kept; nothing when the user has no cache folder.
    pub(super) pictures: Option<PathBuf>,
    /// The conversation's name, when it has one.
    pub(super) title: Option<String>,
    /// What the harness reported while the session was being set up, which is taken first.
    pub(super) backlog: Vec<Event>,
}

impl Actor {
    /// A session called `id` whose conversation is open: `served` is the client's files and terminals, `commands` go to its harness, `controls` is where its own requests are sent from, and `setup` is what it starts with.
    pub(super) fn new(
        id: String,
        connection: Arc<Connection>,
        served: Arc<Served<Connection>>,
        commands: UnboundedSender<Command>,
        controls: UnboundedSender<Control>,
        setup: Setup,
    ) -> Self {
        Self {
            id,
            connection,
            commands,
            controls,
            translator: Translator::new(setup.cwd),
            turn: None,
            asks: HashMap::new(),
            forms: HashMap::new(),
            settings: setup.settings,
            changing: None,
            pictures: setup.pictures,
            title: setup.title,
            renaming: None,
            backlog: setup.backlog,
            served,
            requests: JoinSet::new(),
        }
    }

    /// Runs the session until it is closed or its harness ends, then closes the harness, giving it [`CLOSE_GRACE`] to wind down, and removes the images it kept.
    pub(super) async fn run(
        mut self,
        mut events: UnboundedReceiver<Event>,
        mut requests: UnboundedReceiver<Control>,
        session: JoinHandle<()>,
    ) {
        for event in std::mem::take(&mut self.backlog) {
            self.event(event);
        }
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
        self.end_turn(Ok("cancelled"));
        self.requests.abort_all();
        self.served.release_all().await;
        let _ = self.commands.send(Command::Close);
        let _ = tokio::time::timeout(CLOSE_GRACE, session).await;
        if let Some(pictures) = &self.pictures {
            let _ = std::fs::remove_dir_all(pictures);
        }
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
    pub(super) fn event(&mut self, event: Event) {
        for update in self.translator.updates(&event) {
            self.update(update);
        }
        if let Event::Titled(title) = &event {
            self.title = Some(title.clone());
            if let Some(done) = self.renaming.take() {
                let _ = done.send(Ok(title.clone()));
            }
        }
        if let Event::Settings(settings) = &event {
            self.settings_changed(settings.clone());
        }
        if let Event::Failed(reason) = &event
            && let Some(done) = self.changing.take()
        {
            let _ = done.send(Err(RpcError::internal(reason)));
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
            Event::Inquire(inquiry) => self.inquire(inquiry),
            Event::File(request) => {
                let (served, ticket) = (Arc::clone(&self.served), request.ticket);
                self.reply(async move {
                    let answer = served.file(request.ask).await;
                    Command::File { ticket, answer }
                });
            }
            Event::Terminal(request) => {
                let (served, ticket) = (Arc::clone(&self.served), request.ticket);
                self.reply(async move {
                    let answer = served.terminal(request.ask).await;
                    Command::Terminal { ticket, answer }
                });
            }
            Event::Language(request) => self.command(Command::Language {
                ticket: request.ticket,
                answer: LanguageAnswer::Unsupported {
                    reason: "crab acp answers no language questions".to_owned(),
                },
            }),
            _ => {}
        }
    }

    /// Puts the form of questions of the agent's `ask` tool to the client, as one form when the client takes them and as one permission request for each question otherwise, tied to the tool call that is open, which is the `ask` call since the harness reports a call before it runs it; and answers the harness with the replies, or abandons the form when the client does not answer it. A form still being asked when the turn is cancelled is abandoned then.
    fn inquire(&mut self, inquiry: Inquiry) {
        self.forms.retain(|_, form| !form.is_finished());
        let call = self.translator.open_call(None).map(str::to_owned);
        let way = if self.connection.client().form {
            Way::Form
        } else {
            Way::Permissions
        };
        let (connection, session) = (Arc::clone(&self.connection), self.id.clone());
        let (commands, ticket) = (self.commands.clone(), inquiry.ticket);
        let form = self.requests.spawn(async move {
            let replies = ask(
                &*connection,
                &session,
                call.as_deref(),
                &inquiry.questions,
                way,
            )
            .await;
            let _ = commands.send(Command::Answer { ticket, replies });
        });
        self.forms.insert(ticket, form);
    }

    /// Has `work` make a command for the harness without holding up the session: the client may take long to answer, and a command ending is waited for while other requests, such as the one that kills it, are served. Work still going when the session ends is dropped.
    fn reply(&mut self, work: impl Future<Output = Command> + Send + 'static) {
        while self.requests.try_join_next().is_some() {}
        let commands = self.commands.clone();
        self.requests.spawn(async move {
            let _ = commands.send(work.await);
        });
    }

    /// Takes the settings `new` that crab reported: they answer the change the client asked for when one waits, and otherwise they are told to the client as the update of what changed by itself.
    fn settings_changed(&mut self, new: Vec<Setting>) {
        let old = std::mem::replace(&mut self.settings, new);
        let answered = self
            .changing
            .take()
            .is_some_and(|done| done.send(Ok(self.settings.clone())).is_ok());
        if !answered {
            let boolean = self.connection.client().boolean;
            for update in config::updates(&old, &self.settings, boolean) {
                self.update(update);
            }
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
    pub(super) fn control(&mut self, control: Control) {
        match control {
            Control::Prompt { text, files, done } => self.prompt(text, files, done),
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
                for (ticket, form) in std::mem::take(&mut self.forms) {
                    form.abort();
                    self.command(Command::Answer {
                        ticket,
                        replies: None,
                    });
                }
            }
            Control::Configure {
                target,
                value,
                done,
            } => self.configure(&target, value, done),
            Control::Announce(slashes) => self.update(commands_update(&slashes)),
            Control::Rename { title, done } => self.rename(title, done),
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

    /// Starts a turn with `text` and `files` and answers `done` when it ends; a turn that runs already refuses the prompt.
    fn prompt(&mut self, text: String, files: Vec<PathBuf>, done: oneshot::Sender<Ended>) {
        if self.turn.is_some() {
            let _ = done.send(Err(RpcError::new(
                INVALID_REQUEST,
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

    /// Names the conversation `title`: answered at once when it has that name already, which crab would not report again, and otherwise asked of crab, which answers `done` with the name when it reports it.
    fn rename(&mut self, title: String, done: oneshot::Sender<Result<String, RpcError>>) {
        if self.title.as_deref() == Some(title.as_str()) {
            let _ = done.send(Ok(title));
            return;
        }
        self.renaming = Some(done);
        self.command(Command::Rename { title });
    }

    /// Gives the setting `target` names the value `value`: refused when it is not one of the setting's picks, answered at once when the setting has it already, and otherwise asked of crab, which answers `done` when it reports the settings changed.
    fn configure(&mut self, target: &Target, value: Requested, done: oneshot::Sender<Changed>) {
        let boolean = self.connection.client().boolean;
        let found = config::resolve(&self.settings, target, &value, boolean)
            .map(|(setting, value)| (setting.id.clone(), setting.current == value, value));
        match found {
            Err(error) => {
                let _ = done.send(Err(error));
            }
            Ok((_, true, _)) => {
                let _ = done.send(Ok(self.settings.clone()));
            }
            Ok((setting, false, value)) => {
                self.changing = Some(done);
                self.command(Command::Set { setting, value });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::client::Capabilities;
    use super::*;
    use omc_wire::Pick;
    use tokio::sync::mpsc::unbounded_channel;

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

    /// A session with a model setting, and the channel its harness's commands arrive on.
    fn session() -> (Actor, UnboundedReceiver<Command>) {
        let (commands, received) = unbounded_channel();
        let (controls, _) = unbounded_channel();
        let pick = |value: &str| Pick {
            value: value.to_owned(),
            name: value.to_owned(),
            description: String::new(),
        };
        let settings = vec![Setting {
            id: "model".to_owned(),
            category: "model".to_owned(),
            name: "Model".to_owned(),
            current: "m1".to_owned(),
            picks: vec![pick("m1"), pick("m2")],
        }];
        let connection = Arc::new(Connection::default());
        let served = Arc::new(Served::new(
            Arc::clone(&connection),
            "s".to_owned(),
            Capabilities::default(),
        ));
        let actor = Actor::new(
            "s".to_owned(),
            connection,
            served,
            commands,
            controls,
            Setup {
                cwd: PathBuf::from("/w"),
                settings,
                pictures: None,
                title: None,
                backlog: Vec::new(),
            },
        );
        (actor, received)
    }

    /// A change of a setting is sent to crab, which answers it when it reports the settings; a value the setting has already and one that is not a pick never reach crab.
    #[test]
    fn a_change_is_answered_when_crab_reports_it() {
        let (mut actor, mut received) = session();
        let ask = |actor: &mut Actor, target: Target, value: &str| {
            let (done, outcome) = oneshot::channel();
            actor.control(Control::Configure {
                target,
                value: Requested::Text(value.to_owned()),
                done,
            });
            outcome
        };
        let mut same = ask(&mut actor, Target::MODEL, "m1");
        assert_eq!(same.try_recv().unwrap().unwrap()[0].current, "m1");
        let mut refused = ask(&mut actor, Target::Id("model".to_owned()), "m9");
        assert!(refused.try_recv().unwrap().is_err());
        assert!(received.try_recv().is_err());
        let mut changing = ask(&mut actor, Target::Id("model".to_owned()), "m2");
        assert!(changing.try_recv().is_err());
        assert_eq!(
            received.try_recv().unwrap(),
            Command::Set {
                setting: "model".to_owned(),
                value: "m2".to_owned()
            }
        );
        let mut reported = actor.settings.clone();
        reported[0].current = "m2".to_owned();
        actor.event(Event::Settings(reported));
        assert_eq!(changing.try_recv().unwrap().unwrap()[0].current, "m2");
    }

    /// A failure reported while a change waits is the change's answer.
    #[test]
    fn a_failure_answers_a_change() {
        let (mut actor, _received) = session();
        let (done, mut outcome) = oneshot::channel();
        actor.control(Control::Configure {
            target: Target::MODEL,
            value: Requested::Text("m2".to_owned()),
            done,
        });
        actor.event(Event::Failed("a hook kept it".to_owned()));
        let error = outcome.try_recv().unwrap().unwrap_err();
        assert_eq!(error.message, "a hook kept it");
    }

    /// Cancelling the turn stops the forms still being put to the client and abandons each with the harness, which is answered with no replies.
    #[tokio::test]
    async fn cancelling_abandons_the_forms_being_asked() {
        let (mut actor, mut received) = session();
        let waiting = actor.requests.spawn(std::future::pending::<()>());
        actor.forms.insert(7, waiting);
        actor.control(Control::Cancel);
        assert_eq!(
            received.try_recv().unwrap(),
            Command::Answer {
                ticket: 7,
                replies: None
            }
        );
        assert!(actor.forms.is_empty());
        let ended = actor.requests.join_next().await.unwrap();
        assert!(ended.unwrap_err().is_cancelled());
    }

    /// A rename is asked of crab and answered with the name it reports; a name the conversation has already is answered at once, since crab reports nothing then.
    #[test]
    fn a_rename_is_answered_when_crab_reports_the_name() {
        let (mut actor, mut received) = session();
        let rename = |actor: &mut Actor, title: &str| {
            let (done, outcome) = oneshot::channel();
            actor.control(Control::Rename {
                title: title.to_owned(),
                done,
            });
            outcome
        };
        let mut pending = rename(&mut actor, "Fix it");
        assert!(pending.try_recv().is_err());
        assert_eq!(
            received.try_recv().unwrap(),
            Command::Rename {
                title: "Fix it".to_owned()
            }
        );
        actor.event(Event::Titled("Fix it".to_owned()));
        assert_eq!(pending.try_recv().unwrap().unwrap(), "Fix it");
        let mut again = rename(&mut actor, "Fix it");
        assert_eq!(again.try_recv().unwrap().unwrap(), "Fix it");
        assert!(received.try_recv().is_err());
    }
}
