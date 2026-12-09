//! Tests for answering the last prompt again, starting afresh, asking on the side and handing over, driven by a scripted model.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use omc_providers::{ChatModel, ProviderError, Reply, Request, Sink};
use omc_wire::Command;
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use super::super::*;
use super::*;

/// What the scripted model answers a request to write a hand-off.
const HANDED: &str = "You carry on the greeting work.";

/// What the scripted model answers a question on the side.
const SIDE: &str = "You said hello.";

/// A model that answers prompts with `answer <n>`, counting them, a hand-off with [`HANDED`] and a question on the side with [`SIDE`], and keeps the last user message of every request.
#[derive(Default)]
struct Scripted {
    /// How many prompts it answered.
    answered: AtomicUsize,
    /// The last user message of every request, in order.
    seen: Mutex<Vec<String>>,
}

#[async_trait]
impl ChatModel for Scripted {
    /// Records the request and answers it as the system prompt says it is meant.
    async fn complete(
        &self,
        request: Request<'_>,
        _sink: &mut dyn Sink,
    ) -> Result<Reply, ProviderError> {
        let last = request
            .messages
            .iter()
            .rev()
            .find_map(|message| match message {
                Message::User(text) => Some(text.clone()),
                _ => None,
            })
            .unwrap_or_default();
        self.seen.lock().unwrap().push(last);
        let text = if request.system.contains("write the prompt that hands") {
            HANDED.to_owned()
        } else if request.system.contains("on the side") {
            SIDE.to_owned()
        } else {
            format!(
                "answer {}",
                self.answered.fetch_add(1, Ordering::SeqCst) + 1
            )
        };
        Ok(Reply {
            text,
            ..Reply::default()
        })
    }
}

/// A conversation open in a folder of its own named `name` under the build folder, asking `model`; with the events it sends and where its turns report their end.
fn opened(
    name: &str,
    model: Arc<dyn ChatModel>,
) -> (
    Session,
    UnboundedReceiver<Event>,
    UnboundedReceiver<(u64, Ended)>,
) {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../build/tests/omc-session/restart")
        .join(name);
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    let locations = Locations {
        directory: directory.clone(),
        root: Some(directory.clone()),
        home: None,
        claude: None,
        codex: None,
        crab: None,
        project: true,
    };
    let assessment = assess(&locations, None, None, true, &[]);
    let folder = directory.clone();
    let setting: Arc<dyn Fn() -> Setting + Send + Sync> = Arc::new(move || Setting {
        session: None,
        folder: folder.clone(),
        mode: Arc::new(|| "default"),
    });
    let mut trust = Trust::new(assessment, setting, None, None);
    trust.vouched = true;
    let (out, events) = unbounded_channel();
    let (ended, finished) = unbounded_channel();
    let shared = Shared::new(out);
    shared.set_home(Some(directory.join("home")));
    shared.open(Provider::Claude, vec!["m".into()], "m".into(), Mode::Yolo);
    *shared.model_override.lock().unwrap() = Some(model);
    let session = Session {
        shared,
        history: Vec::new(),
        journal: None,
        open: Some(Open {
            provider: Provider::Claude,
            base: Arc::new(Registry::builtin(&directory).unwrap()),
            denied: Arc::new(Vec::new()),
            discovered: Arc::new(discover(&locations, &[])),
            locations: Arc::new(locations),
            disabled: Vec::new(),
            isolation: None,
            hooks: None,
            trust,
            hub: omc_mcp::Hub::new(Spill::disabled(), None, Arc::new(|_| {})),
            client_servers: Vec::new(),
            user_servers: Vec::new(),
            extensions: omc_extensions::Extensions::new(omc_extensions::Setting {
                session: None,
                folder: directory.clone(),
                mode: Arc::new(|| "default"),
            }),
            user_extensions: Vec::new(),
        }),
        running: None,
        turns: 0,
        resets_at_start: 0,
        ended,
        trust_tickets: 0,
        idle: None,
        snapshots: None,
        turn_id: None,
        put_back: None,
    };
    (session, events, finished)
}

/// The prompt command `text` with no files, under the turn id `turn`.
fn prompt(text: &str, turn: &str) -> Command {
    Command::Prompt {
        text: text.into(),
        files: Vec::new(),
        turn: Some(turn.into()),
        context: None,
    }
}

/// Waits for the running turn to end and takes in its end, as the conversation's loop does.
async fn settle(session: &mut Session, finished: &mut UnboundedReceiver<(u64, Ended)>) {
    let (number, how) = tokio::time::timeout(Duration::from_secs(30), finished.recv())
        .await
        .expect("the turn did not end")
        .expect("the turn's end was lost");
    session.finish(number, how);
}

/// The events sent so far.
fn drain(events: &mut UnboundedReceiver<Event>) -> Vec<Event> {
    std::iter::from_fn(|| events.try_recv().ok()).collect()
}

/// The text of the reply at `at` in `history`, empty when it is not a reply.
fn reply_at(history: &[Message], at: usize) -> String {
    match history.get(at) {
        Some(Message::Assistant(reply)) => reply.text.clone(),
        _ => String::new(),
    }
}

/// The slash commands are read with what follows them, and other text is not one of them.
#[test]
fn the_slash_commands_are_read() {
    assert_eq!(request("/retry"), Some(Asked::Retry));
    assert_eq!(request("  /fresh  "), Some(Asked::Fresh));
    assert_eq!(
        request("/btw what is left?"),
        Some(Asked::Btw("what is left?".to_owned()))
    );
    assert_eq!(request("/btw"), Some(Asked::Btw(String::new())));
    assert_eq!(request("/handoff"), Some(Asked::Handoff(None)));
    assert_eq!(
        request("/handoff  write the docs "),
        Some(Asked::Handoff(Some("write the docs".to_owned())))
    );
    assert_eq!(request("/retrying"), None);
    assert_eq!(request("retry"), None);
    assert_eq!(request("/compact"), None);
}

/// Retrying with nothing said fails; after a turn it takes the reply back out, tells the client the turns left, and answers the same prompt again, by command and by slash alike.
#[tokio::test]
async fn retry_answers_the_last_prompt_again() {
    let model = Arc::new(Scripted::default());
    let (mut session, mut events, mut finished) = opened("retry", model.clone());
    session.handle(Command::Retry).await;
    assert!(
        drain(&mut events)
            .iter()
            .any(|event| matches!(event, Event::Failed(reason) if reason.starts_with("/retry")))
    );
    session.handle(prompt("hello", "t1")).await;
    settle(&mut session, &mut finished).await;
    assert_eq!(session.history.len(), 2);
    assert_eq!(reply_at(&session.history, 1), "answer 1");
    drain(&mut events);
    session.handle(Command::Retry).await;
    assert!(
        drain(&mut events)
            .iter()
            .any(|event| matches!(event, Event::Resumed(_)))
    );
    settle(&mut session, &mut finished).await;
    assert_eq!(session.history.len(), 2);
    assert!(matches!(&session.history[0], Message::User(text) if text.ends_with("hello")));
    assert_eq!(reply_at(&session.history, 1), "answer 2");
    session.handle(prompt("/retry", "t2")).await;
    settle(&mut session, &mut finished).await;
    assert_eq!(session.history.len(), 2);
    assert_eq!(reply_at(&session.history, 1), "answer 3");
}

/// Starting afresh empties the conversation, keeps the model, and ends a slash prompt with `Finished`; it is refused while a turn runs.
#[tokio::test]
async fn fresh_empties_the_conversation() {
    let model = Arc::new(Scripted::default());
    let (mut session, mut events, mut finished) = opened("fresh", model.clone());
    session.handle(prompt("hello", "t1")).await;
    settle(&mut session, &mut finished).await;
    drain(&mut events);
    session.handle(prompt("/fresh", "t2")).await;
    assert!(session.history.is_empty());
    let told = drain(&mut events);
    assert!(told.iter().any(
        |event| matches!(event, Event::Resumed(conversation) if conversation.turns.is_empty())
    ));
    assert!(matches!(told.last(), Some(Event::Finished(None))));
    assert_eq!(
        session.shared.model().map(|(_, model)| model),
        Some("m".to_owned())
    );
    session.handle(prompt("again", "t3")).await;
    session.handle(Command::Fresh).await;
    assert!(
        drain(&mut events)
            .iter()
            .any(|event| matches!(event, Event::Failed(reason) if reason.starts_with("/fresh")))
    );
    settle(&mut session, &mut finished).await;
    assert_eq!(session.history.len(), 2);
    assert_eq!(reply_at(&session.history, 1), "answer 2");
}

/// A question on the side is answered with an `Aside` event from the conversation so far, and the conversation is left as it was.
#[tokio::test]
async fn btw_answers_on_the_side() {
    let model = Arc::new(Scripted::default());
    let (mut session, mut events, mut finished) = opened("btw", model.clone());
    session.handle(prompt("hello", "t1")).await;
    settle(&mut session, &mut finished).await;
    let before = session.history.clone();
    drain(&mut events);
    session.handle(prompt("/btw", "t2")).await;
    assert!(
        drain(&mut events).iter().any(
            |event| matches!(event, Event::Failed(reason) if reason.starts_with("/btw needs"))
        )
    );
    session
        .handle(Command::Btw {
            question: "what did you say?".into(),
        })
        .await;
    let aside = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match events.recv().await {
                Some(Event::Aside { question, answer }) => break (question, answer),
                Some(_) => {}
                None => panic!("the conversation hung up"),
            }
        }
    })
    .await
    .expect("no answer on the side");
    assert_eq!(aside, ("what did you say?".to_owned(), SIDE.to_owned()));
    assert_eq!(session.history, before);
    let asked = model.seen.lock().unwrap().last().cloned().unwrap();
    assert!(asked.contains("[Assistant]: answer 1"));
    assert!(asked.ends_with("<question>\nwhat did you say?\n</question>"));
}

/// Handing over has the model write a prompt toward the goal, starts the conversation afresh, tells the client the prompt and answers it as the first turn of the new conversation.
#[tokio::test]
async fn handoff_starts_a_new_conversation_from_a_written_prompt() {
    let model = Arc::new(Scripted::default());
    let (mut session, mut events, mut finished) = opened("handoff", model.clone());
    session.handle(prompt("hello", "t1")).await;
    settle(&mut session, &mut finished).await;
    drain(&mut events);
    session
        .handle(prompt("/handoff greet in French", "t2"))
        .await;
    settle(&mut session, &mut finished).await;
    let told = drain(&mut events);
    let handed = told.iter().find_map(|event| match event {
        Event::HandedOff { prompt, turn } => Some((prompt.clone(), turn.clone())),
        _ => None,
    });
    let (handed, turn) = handed.expect("the client was not told the hand-off");
    assert_eq!(handed, HANDED);
    assert!(turn.starts_with("handoff-"));
    assert!(
        model
            .seen
            .lock()
            .unwrap()
            .iter()
            .any(|asked| asked.contains("[Assistant]: answer 1")
                && asked.ends_with("toward this goal: greet in French"))
    );
    settle(&mut session, &mut finished).await;
    assert_eq!(session.history.len(), 2);
    assert!(matches!(&session.history[0], Message::User(text) if text.ends_with(HANDED)));
    assert_eq!(reply_at(&session.history, 1), "answer 2");
}

/// Keeps the slots of `session` in a file of its own under its folder, `fast` set to `fast-1`, which `fast` answers for.
fn with_fast_slot(session: &Session, name: &str, fast: Arc<Scripted>) {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../build/tests/omc-session/restart")
        .join(name);
    let files = crate::slots::SlotFiles {
        user: Some(directory.join("slots.json")),
        project: Some(directory.join(crate::slots::PROJECT_FILE)),
    };
    files
        .set_slot(
            omc_wire::SlotScope::User,
            crate::slots::FAST,
            None,
            Some("claude/fast-1".into()),
            Vec::new(),
        )
        .unwrap();
    session.shared.set_slot_files(files);
    session.shared.open(
        Provider::Claude,
        vec!["m".into(), "fast-1".into()],
        "m".into(),
        Mode::Yolo,
    );
    session
        .shared
        .named_models
        .lock()
        .unwrap()
        .insert("fast-1".to_owned(), fast);
}

/// A question on the side and the prompt of a hand-off are written by the `fast` slot's model, while the conversation's model answers the prompts.
#[tokio::test]
async fn btw_and_handoff_ask_the_fast_slot() {
    let model = Arc::new(Scripted::default());
    let fast = Arc::new(Scripted::default());
    let (mut session, mut events, mut finished) = opened("fast-slot", model.clone());
    with_fast_slot(&session, "fast-slot", fast.clone());
    session.handle(prompt("hello", "t1")).await;
    settle(&mut session, &mut finished).await;
    drain(&mut events);
    session
        .handle(Command::Btw {
            question: "what did you say?".into(),
        })
        .await;
    let answer = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match events.recv().await {
                Some(Event::Aside { answer, .. }) => break answer,
                Some(_) => {}
                None => panic!("the conversation hung up"),
            }
        }
    })
    .await
    .expect("no answer on the side");
    assert_eq!(answer, SIDE);
    assert_eq!(fast.seen.lock().unwrap().len(), 1);
    assert_eq!(model.seen.lock().unwrap().len(), 1);
    session.handle(prompt("/handoff", "t2")).await;
    settle(&mut session, &mut finished).await;
    settle(&mut session, &mut finished).await;
    assert_eq!(fast.seen.lock().unwrap().len(), 2);
    assert_eq!(model.seen.lock().unwrap().len(), 2);
    assert_eq!(reply_at(&session.history, 1), "answer 2");
}

/// The slot and preset commands answer with the slots and presets as they then stand, a slot named for the model sets the conversation's model, and a slot that is not valid is refused.
#[tokio::test]
async fn slot_commands_round_trip() {
    let model = Arc::new(Scripted::default());
    let fast = Arc::new(Scripted::default());
    let (mut session, mut events, _finished) = opened("slot-commands", model);
    with_fast_slot(&session, "slot-commands", fast);
    let _ = std::fs::remove_file(session.shared.slot_files().project.unwrap());
    drain(&mut events);
    let slots_of = |told: Vec<Event>| {
        told.into_iter()
            .find_map(|event| match event {
                Event::Slots(slots) => Some(slots),
                _ => None,
            })
            .expect("no slots were told")
    };
    session
        .handle(Command::SetSlot {
            name: "plan".into(),
            scope: omc_wire::SlotScope::Project,
            model: Some("claude/fast-1:low".into()),
            backups: vec!["claude/m".into()],
            provider: None,
        })
        .await;
    let slots = slots_of(drain(&mut events));
    let plan = slots.iter().find(|slot| slot.name == "plan").unwrap();
    assert_eq!(plan.source, omc_wire::SlotSource::Project);
    assert!(!plan.inherited);
    assert_eq!(plan.backups, ["claude/m"]);
    let review = slots.iter().find(|slot| slot.name == "review").unwrap();
    assert!(review.inherited);
    assert_eq!(review.resolved.as_deref(), Some("m"));
    session
        .handle(Command::SavePreset {
            name: "duo".into(),
            effort: None,
        })
        .await;
    let presets = drain(&mut events)
        .into_iter()
        .find_map(|event| match event {
            Event::Presets(presets) => Some(presets),
            _ => None,
        })
        .expect("no presets were told");
    assert_eq!(presets[0].name, "duo");
    assert_eq!(presets[0].slots.len(), 2);
    session
        .handle(Command::ClearSlot {
            name: "plan".into(),
            scope: omc_wire::SlotScope::Project,
            provider: None,
        })
        .await;
    let slots = slots_of(drain(&mut events));
    assert!(
        slots
            .iter()
            .find(|slot| slot.name == "plan")
            .unwrap()
            .inherited
    );
    session
        .handle(Command::ApplyPreset {
            name: "duo".into(),
            scope: omc_wire::SlotScope::User,
        })
        .await;
    let slots = slots_of(drain(&mut events));
    assert_eq!(
        slots
            .iter()
            .find(|slot| slot.name == "plan")
            .unwrap()
            .source,
        omc_wire::SlotSource::User
    );
    session
        .handle(Command::DeletePreset { name: "duo".into() })
        .await;
    assert!(
        drain(&mut events)
            .iter()
            .any(|event| matches!(event, Event::Presets(presets) if presets.is_empty()))
    );
    session
        .handle(Command::SetSlot {
            name: "bad name".into(),
            scope: omc_wire::SlotScope::User,
            model: Some("x".into()),
            backups: Vec::new(),
            provider: None,
        })
        .await;
    assert!(
        drain(&mut events)
            .iter()
            .any(|event| matches!(event, Event::Failed(_)))
    );
    session
        .handle(Command::Set {
            setting: "model".into(),
            value: "@fast".into(),
        })
        .await;
    assert_eq!(
        session.shared.model(),
        Some((Provider::Claude, "fast-1".to_owned()))
    );
    session
        .handle(Command::Set {
            setting: "model".into(),
            value: "@nope".into(),
        })
        .await;
    assert!(drain(&mut events).iter().any(
        |event| matches!(event, Event::Failed(reason) if reason.contains("no model slot @nope"))
    ));
    assert_eq!(
        session.shared.model(),
        Some((Provider::Claude, "fast-1".to_owned()))
    );
}

/// A request as [`Recording`] keeps it: its system prompt, and the description and the schema of the `task` tool it offered, when it offered one.
type Recorded = (String, Option<(String, serde_json::Value)>);

/// A model that keeps the system prompt and the `task` tool of every request, and, as a lead in orchestrator mode, hands its first prompt there to the category `quick` before it answers.
#[derive(Default)]
struct Recording {
    /// Whether it hands work to the category `quick` once its system prompt says orchestrator mode is on.
    leads: bool,
    /// How many times it handed work on.
    handed: AtomicUsize,
    /// The system prompt of every request, with the description and the schema of the `task` tool it offered, in order.
    seen: Mutex<Vec<Recorded>>,
}

#[async_trait]
impl ChatModel for Recording {
    /// Records the request, then calls `task` with the category `quick` when it leads and has not yet, and answers `done` otherwise.
    async fn complete(
        &self,
        request: Request<'_>,
        _sink: &mut dyn Sink,
    ) -> Result<Reply, ProviderError> {
        let task = request
            .tools
            .iter()
            .find(|tool| tool.name == "task")
            .map(|tool| (tool.description.clone(), tool.schema.clone()));
        self.seen
            .lock()
            .unwrap()
            .push((request.system.to_owned(), task));
        let hands = self.leads
            && request.system.contains("Orchestrator mode on")
            && self.handed.fetch_add(1, Ordering::SeqCst) == 0;
        Ok(if hands {
            Reply {
                tool_calls: vec![omc_providers::ToolCall {
                    id: "call-1".to_owned(),
                    name: "task".to_owned(),
                    arguments: serde_json::json!({"task": "rename it", "category": "quick"}),
                }],
                ..Reply::default()
            }
        } else {
            Reply {
                text: "done".to_owned(),
                ..Reply::default()
            }
        })
    }
}

/// The values of the `orchestrator` setting the `Settings` events among `events` report, in order.
fn orchestrator_reported(events: &[Event]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            Event::Settings(settings) => settings
                .iter()
                .find(|setting| setting.id == "orchestrator")
                .map(|setting| setting.current.clone()),
            _ => None,
        })
        .collect()
}

/// With the `orchestrator` setting off the system prompt and the `task` tool say nothing of categories; turning it on makes a new prefix that tells the agent to lead and lists the categories, and a `task` call naming one runs the subagent on the model of that slot with the slot's prompt after its system prompt; turning it off again brings back the prompt and the tool as they were. Each change is reported with a `Settings` event giving the new value.
#[tokio::test]
async fn orchestrator_mode_hands_work_to_categories() {
    let name = "orchestrator";
    let lead = Arc::new(Recording {
        leads: true,
        ..Recording::default()
    });
    let worker = Arc::new(Recording::default());
    let (mut session, mut events, mut finished) = opened(name, lead.clone());
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../build/tests/omc-session/restart")
        .join(name);
    let files = crate::slots::SlotFiles {
        user: Some(directory.join("slots.json")),
        project: None,
    };
    files
        .set_slot(
            omc_wire::SlotScope::User,
            "quick",
            None,
            Some("claude/quick-1".into()),
            Vec::new(),
        )
        .unwrap();
    session.shared.set_slot_files(files);
    session.shared.open(
        Provider::Claude,
        vec!["m".into(), "quick-1".into()],
        "m".into(),
        Mode::Yolo,
    );
    session
        .shared
        .named_models
        .lock()
        .unwrap()
        .insert("quick-1".to_owned(), worker.clone());
    drain(&mut events);
    session
        .handle(Command::DescribeSlot {
            name: "quick".into(),
            scope: omc_wire::SlotScope::User,
            description: None,
            prompt: Some("Be brief.".into()),
        })
        .await;
    let slots = drain(&mut events)
        .into_iter()
        .find_map(|event| match event {
            Event::Slots(slots) => Some(slots),
            _ => None,
        })
        .expect("no slots were told");
    let quick = slots.iter().find(|slot| slot.name == "quick").unwrap();
    assert!(quick.category && !quick.inherited);
    assert_eq!(quick.prompt.as_deref(), Some("Be brief."));
    assert!(quick.description.as_deref().unwrap().starts_with("Small,"));
    session
        .handle(Command::DescribeSlot {
            name: "bad name".into(),
            scope: omc_wire::SlotScope::User,
            description: Some("x".into()),
            prompt: None,
        })
        .await;
    assert!(
        drain(&mut events)
            .iter()
            .any(|event| matches!(event, Event::Failed(_)))
    );
    session.handle(prompt("hello", "t1")).await;
    settle(&mut session, &mut finished).await;
    let off = lead.seen.lock().unwrap()[0].clone();
    let (off_description, off_schema) = off.1.clone().expect("no task tool was offered");
    assert!(!off.0.contains("Orchestrator mode") && off.0.contains("No subagents unless"));
    assert!(!off_description.contains("# Categories"));
    assert!(off_schema["properties"].get("category").is_none());
    session
        .handle(Command::Set {
            setting: "orchestrator".into(),
            value: "loud".into(),
        })
        .await;
    assert!(!session.shared.orchestrator());
    session
        .handle(Command::Set {
            setting: "orchestrator".into(),
            value: "on".into(),
        })
        .await;
    assert!(session.shared.orchestrator());
    assert_eq!(orchestrator_reported(&drain(&mut events)), ["on"]);
    session.handle(prompt("rename the thing", "t2")).await;
    settle(&mut session, &mut finished).await;
    let on = lead.seen.lock().unwrap()[1].clone();
    let (on_description, on_schema) = on.1.clone().expect("no task tool was offered");
    assert!(on.0.contains("Orchestrator mode on. You lead"));
    assert!(on_description.starts_with(&off_description));
    assert!(
        on_description.contains("# Categories") && on_description.contains("- `quick`: Small,")
    );
    assert!(!on_description.contains("quick-1"));
    assert_eq!(on_schema["properties"]["category"]["type"], "string");
    let worked = worker.seen.lock().unwrap().clone();
    assert_eq!(worked.len(), 1);
    assert!(worked[0].0.ends_with("# Category: quick\nBe brief."));
    assert!(worked[0].1.as_ref().is_none_or(|(description, schema)| {
        !description.contains("# Categories") && schema["properties"].get("category").is_none()
    }));
    assert_eq!(lead.seen.lock().unwrap().len(), 3);
    session
        .handle(Command::Set {
            setting: "orchestrator".into(),
            value: "off".into(),
        })
        .await;
    assert_eq!(orchestrator_reported(&drain(&mut events)), ["off"]);
    session.handle(prompt("thanks", "t3")).await;
    settle(&mut session, &mut finished).await;
    let again = lead.seen.lock().unwrap()[3].clone();
    assert_eq!(again, off);
}

/// A conversation killed while a tool call ran comes back with the turn set aside; resuming puts the turn back, closes the call as interrupted and runs the turn on to its answer, which is saved, while resuming again finds nothing to resume.
#[tokio::test]
async fn resume_goes_on_with_a_turn_killed_midway() {
    let model = Arc::new(Scripted::default());
    let (mut session, mut events, mut finished) = opened("resume", model.clone());
    session.handle(Command::Resume).await;
    assert!(drain(&mut events).iter().any(
        |event| matches!(event, Event::Failed(reason) if reason.contains("no interrupted turn"))
    ));
    let path = session
        .open
        .as_ref()
        .unwrap()
        .locations
        .directory
        .join("killed.jsonl");
    {
        let (journal, _) = Journal::open(&path, None).unwrap();
        let mark = omc_agent::Mark {
            id: "t1".into(),
            text: "build it".into(),
            files: Vec::new(),
        };
        journal.mark(0, &mark).unwrap();
        let scribe = journal.scribe();
        scribe.append(&Message::User("build it".into())).unwrap();
        scribe
            .append(&Message::Assistant(Reply {
                tool_calls: vec![omc_providers::ToolCall {
                    id: "c1".into(),
                    name: "bash".into(),
                    arguments: serde_json::json!({"command": "make"}),
                }],
                ..Reply::default()
            }))
            .unwrap();
    }
    let (journal, history) = Journal::open(&path, None).unwrap();
    assert_eq!(history.len(), 3);
    assert!(journal.unfinished());
    session.journal = Some(journal);
    session.history = history;
    session.handle(Command::Resume).await;
    assert!(
        drain(&mut events)
            .iter()
            .any(|event| matches!(event, Event::Resumed(_)))
    );
    settle(&mut session, &mut finished).await;
    assert_eq!(session.history.len(), 4);
    assert!(matches!(
        &session.history[2],
        Message::ToolResults(results)
            if results[0].call_id == "c1" && results[0].is_error && results[0].text == omc_agent::INTERRUPTED_CALL
    ));
    assert_eq!(reply_at(&session.history, 3), "answer 1");
    let journal = session.journal.as_ref().unwrap();
    assert!(journal.lost().is_empty());
    assert_eq!(journal.marks()[0].1.id, "t1");
    let saved = Journal::read(&path).unwrap();
    assert_eq!(saved.history, session.history);
    assert!(saved.lost.is_empty());
    drain(&mut events);
    session.handle(Command::Resume).await;
    assert!(drain(&mut events).iter().any(
        |event| matches!(event, Event::Failed(reason) if reason.contains("no interrupted turn"))
    ));
}
