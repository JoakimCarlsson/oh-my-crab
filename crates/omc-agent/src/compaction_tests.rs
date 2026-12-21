//! Tests for compacting the history inside a turn and on request.

use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;
use omc_providers::{ChatModel, Message, ProviderError, Reply, Request, Sink, Tokens};
use omc_tools::Registry;

use crate::testkit::deny_all;
use crate::{AgentError, AgentEvent, Context, compact, context, run_turn, run_turn_recorded};

/// What a [`Script`] answers with: a summary request is told apart from a turn's request by its system prompt.
struct Script {
    /// The answers to the turn's requests, in order.
    turns: Mutex<VecDeque<Result<Reply, ProviderError>>>,
    /// The answers to summary requests, in order; a summary is `summary N` when they run out.
    summaries: Mutex<VecDeque<Result<Reply, ProviderError>>>,
    /// Every request seen, as whether it asked for a summary and the messages it carried.
    seen: Mutex<Vec<(bool, Vec<Message>)>>,
}

impl Script {
    /// A model that answers the turn with `turns` and summaries with `summaries`.
    fn new(
        turns: Vec<Result<Reply, ProviderError>>,
        summaries: Vec<Result<Reply, ProviderError>>,
    ) -> Self {
        Self {
            turns: Mutex::new(turns.into()),
            summaries: Mutex::new(summaries.into()),
            seen: Mutex::new(Vec::new()),
        }
    }

    /// The requests that were not summary requests, as the messages they carried.
    fn turn_requests(&self) -> Vec<Vec<Message>> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(summary, _)| !summary)
            .map(|(_, messages)| messages.clone())
            .collect()
    }

    /// How many summary requests were made.
    fn summary_requests(&self) -> usize {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(summary, _)| *summary)
            .count()
    }
}

#[async_trait]
impl ChatModel for Script {
    /// Records the request and returns the next scripted answer of its kind.
    async fn complete(
        &self,
        request: Request<'_>,
        _sink: &mut dyn Sink,
    ) -> Result<Reply, ProviderError> {
        let summary = request.system.contains("checkpoint summaries");
        self.seen
            .lock()
            .unwrap()
            .push((summary, request.messages.to_vec()));
        if summary {
            let count = self.summary_requests();
            return self
                .summaries
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| {
                    Ok(Reply {
                        text: format!("summary {count}"),
                        ..Reply::default()
                    })
                });
        }
        self.turns
            .lock()
            .unwrap()
            .pop_front()
            .expect("an answer for every request of the turn")
    }
}

/// A reply that says `text`.
fn say(text: &str) -> Result<Reply, ProviderError> {
    Ok(Reply {
        text: text.to_owned(),
        ..Reply::default()
    })
}

/// The refusal a provider gives a request longer than the window.
fn too_long() -> Result<Reply, ProviderError> {
    Err(ProviderError::Status {
        status: "400 Bad Request".to_owned(),
        body: "prompt is too long: 250000 tokens > 200000 maximum".to_owned(),
        retry_after: None,
    })
}

/// Two earlier turns whose prompts are about `tokens` tokens each, the last reply counting the request it answered as `counted` tokens.
fn earlier_turns(tokens: usize, counted: u64) -> Vec<Message> {
    vec![
        Message::User("a".repeat(tokens * 4)),
        Message::Assistant(Reply {
            text: "first done".into(),
            ..Reply::default()
        }),
        Message::User("b".repeat(tokens * 4)),
        Message::Assistant(Reply {
            text: "second done".into(),
            tokens: Some(Tokens {
                input: counted,
                ..Tokens::default()
            }),
            ..Reply::default()
        }),
    ]
}

/// A turn context on `model` with no tools and a window of `window` tokens.
fn context_on<'a>(
    model: &'a Script,
    registry: &'a Registry,
    approvals: &'a crate::Approvals,
    window: Option<u64>,
) -> Context<'a> {
    Context {
        model,
        registry,
        approvals,
        system: "",
        effort: None,
        refresh: None,
        notebook: None,
        window,
        ceiling: None,
        checkpoint: None,
        hooks: None,
        routing: None,
    }
}

/// The text of the first message of `messages`, which after a compaction is the summary.
fn first_text(messages: &[Message]) -> &str {
    match &messages[0] {
        Message::User(text) => text,
        other => panic!("not a user message: {other:?}"),
    }
}

/// A context past the threshold is compacted before the next request, which carries the summary, the kept turn and the prompt, while the history keeps every message.
#[tokio::test]
async fn compacts_past_the_threshold_before_the_request() {
    let model = Script::new(vec![say("answered")], Vec::new());
    let registry = Registry::new();
    let approvals = deny_all();
    let mut history = earlier_turns(40_000, 90_000);
    let events = Mutex::new(Vec::new());
    run_turn(
        &context_on(&model, &registry, &approvals, Some(100_000)),
        &mut history,
        "next".into(),
        &|event| events.lock().unwrap().push(event),
    )
    .await
    .unwrap();
    assert_eq!(model.summary_requests(), 1);
    let requests = model.turn_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].len(), 4);
    assert!(first_text(&requests[0]).contains("<summary>\nsummary 1\n</summary>"));
    assert_eq!(requests[0][1], history[2]);
    assert_eq!(history.len(), 7);
    let Message::Compaction(compaction) = &history[5] else {
        panic!("no compaction recorded");
    };
    assert_eq!(compaction.first_kept, 2);
    assert_eq!(compaction.tokens_before, 90_001);
    let events = events.lock().unwrap();
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolDone { name, is_error: false, text, .. } if name == "compact" && text == "summary 1"
    )));
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Used(tokens) if tokens.context() > 0 && tokens.context() < 85_000
    )));
}

/// A turn whose routing names a summarizer has it write the summary, with its own effort, while the turn's own model answers the prompt.
#[tokio::test]
async fn the_summarizer_writes_the_summary() {
    let model = Script::new(vec![say("answered")], Vec::new());
    let fast = std::sync::Arc::new(Script::new(Vec::new(), Vec::new()));
    let routing = crate::Routing {
        summarizer: Some(crate::Picked {
            model: fast.clone(),
            name: "fast-1".to_owned(),
            effort: Some(omc_providers::Effort::Low),
            window: None,
        }),
        fallback: None,
    };
    let registry = Registry::new();
    let approvals = deny_all();
    let mut history = earlier_turns(40_000, 90_000);
    run_turn(
        &Context {
            routing: Some(&routing),
            ..context_on(&model, &registry, &approvals, Some(100_000))
        },
        &mut history,
        "next".into(),
        &|_| {},
    )
    .await
    .unwrap();
    assert_eq!(model.summary_requests(), 0);
    assert_eq!(model.turn_requests().len(), 1);
    assert_eq!(fast.summary_requests(), 1);
    assert!(first_text(&model.turn_requests()[0]).contains("summary 1"));
}

/// A request the provider refuses as too long is compacted and sent again, once.
#[tokio::test]
async fn an_overflow_is_compacted_and_retried() {
    let model = Script::new(vec![too_long(), say("answered")], Vec::new());
    let registry = Registry::new();
    let approvals = deny_all();
    let mut history = earlier_turns(25_000, 10);
    run_turn(
        &context_on(&model, &registry, &approvals, None),
        &mut history,
        "next".into(),
        &|_| {},
    )
    .await
    .unwrap();
    let requests = model.turn_requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].len(), 5);
    assert!(first_text(&requests[1]).contains("summary 1"));
    assert!(matches!(history.last(), Some(Message::Assistant(reply)) if reply.text == "answered"));
}

/// A second overflow in the same turn fails it, and the history keeps the prompt after what it was before the turn.
#[tokio::test]
async fn a_second_overflow_fails_the_turn() {
    let model = Script::new(vec![too_long(), too_long()], Vec::new());
    let registry = Registry::new();
    let approvals = deny_all();
    let mut history = earlier_turns(25_000, 10);
    let before = history.clone();
    let error = run_turn(
        &context_on(&model, &registry, &approvals, None),
        &mut history,
        "next".into(),
        &|_| {},
    )
    .await
    .unwrap_err();
    assert!(matches!(error, AgentError::Provider(_)));
    assert_eq!(history[..before.len()], before[..]);
    assert_eq!(history[before.len()], Message::User("next".into()));
}

/// A summary that cannot be made when the provider refused the request fails the turn with both reasons.
#[tokio::test]
async fn a_failed_summary_fails_an_overflowed_turn() {
    let model = Script::new(vec![too_long()], vec![Err(ProviderError::NoModels)]);
    let registry = Registry::new();
    let approvals = deny_all();
    let mut history = earlier_turns(25_000, 10);
    let error = run_turn(
        &context_on(&model, &registry, &approvals, None),
        &mut history,
        "next".into(),
        &|_| {},
    )
    .await
    .unwrap_err();
    let AgentError::Compaction(reason) = error else {
        panic!("not a compaction failure: {error}");
    };
    assert!(reason.contains("no models") && reason.contains("prompt is too long"));
    assert_eq!(history.len(), 5);
}

/// A summary that cannot be made at the threshold is shown, not tried again, and the turn goes on without it.
#[tokio::test]
async fn a_failed_summary_at_the_threshold_lets_the_turn_go_on() {
    let model = Script::new(
        vec![
            Ok(crate::testkit::call("r", "nothing", serde_json::json!({}))),
            say("answered"),
        ],
        vec![say("")],
    );
    let registry = Registry::new();
    let approvals = deny_all();
    let mut history = earlier_turns(40_000, 90_000);
    let failures = Mutex::new(0);
    run_turn(
        &context_on(&model, &registry, &approvals, Some(100_000)),
        &mut history,
        "next".into(),
        &|event| {
            if let AgentEvent::ToolDone {
                name,
                is_error: true,
                ..
            } = &event
                && name == "compact"
            {
                *failures.lock().unwrap() += 1;
            }
        },
    )
    .await
    .unwrap();
    assert_eq!(model.summary_requests(), 1);
    assert_eq!(*failures.lock().unwrap(), 1);
    assert!(
        !history
            .iter()
            .any(|message| matches!(message, Message::Compaction(_)))
    );
}

/// A compaction is saved with the conversation, so a reopened conversation gives the model the summary again.
#[tokio::test]
async fn a_compaction_is_saved_in_the_journal() {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../build/tests/omc-agent/journal/compaction.jsonl");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let _ = std::fs::remove_file(&path);
    let (journal, mut history) = crate::Journal::open(&path, None).unwrap();
    let scribe = journal.scribe();
    for message in earlier_turns(40_000, 90_000) {
        scribe.append(&message).unwrap();
        history.push(message);
    }
    let model = Script::new(vec![say("answered")], Vec::new());
    let registry = Registry::new();
    let approvals = deny_all();
    run_turn_recorded(
        &context_on(&model, &registry, &approvals, Some(100_000)),
        &mut history,
        "next".into(),
        &|_| {},
        Some(&scribe),
    )
    .await
    .unwrap();
    drop(scribe);
    drop(journal);
    let (_, reopened) = crate::Journal::open(&path, None).unwrap();
    assert_eq!(reopened, history);
    let given = context(&reopened);
    assert!(first_text(&given).contains("summary 1"));
    assert_eq!(given.len(), 5);
}

/// A compaction asked for that fails is saved as a lost turn with its reason, so its mark does not stay behind for the next turn, and one that succeeds records how full the context is after it.
#[tokio::test]
async fn a_failed_compaction_is_saved_as_a_lost_turn() {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../build/tests/omc-agent/journal/compaction-lost.jsonl");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let _ = std::fs::remove_file(&path);
    let (journal, mut history) = crate::Journal::open(&path, None).unwrap();
    let scribe = journal.scribe();
    for message in earlier_turns(40_000, 90_000) {
        scribe.append(&message).unwrap();
        history.push(message);
    }
    let model = Script::new(Vec::new(), vec![say("")]);
    let registry = Registry::new();
    let approvals = deny_all();
    let context = context_on(&model, &registry, &approvals, Some(100_000));
    let mark = |id: &str| crate::Mark {
        id: id.to_owned(),
        text: "/compact".to_owned(),
        files: Vec::new(),
    };
    journal.mark(history.len(), &mark("failed")).unwrap();
    compact(&context, &mut history, None, &|_| {}, Some(&scribe))
        .await
        .unwrap_err();
    assert!(journal.marks().is_empty());
    let lost = journal.lost();
    assert_eq!(lost.len(), 1);
    assert!(lost[0].reason.contains("empty summary"));
    let scribe = journal.scribe();
    journal.mark(history.len(), &mark("done")).unwrap();
    compact(&context, &mut history, None, &|_| {}, Some(&scribe))
        .await
        .unwrap();
    let Some(Message::Compaction(done)) = history.last() else {
        panic!("no compaction recorded");
    };
    assert!(done.tokens_after > 0 && done.tokens_after < done.tokens_before);
    assert_eq!(journal.marks(), vec![(4, mark("done"))]);
}

/// Compacting on request summarizes all but the recent messages, and says so when there is too little to compact.
#[tokio::test]
async fn compacts_on_request() {
    let model = Script::new(Vec::new(), Vec::new());
    let registry = Registry::new();
    let approvals = deny_all();
    let context = context_on(&model, &registry, &approvals, Some(1_000));
    let mut short = vec![Message::User("hi".into())];
    let error = compact(&context, &mut short, None, &|_| {}, None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("nothing to compact"));
    assert_eq!(short.len(), 1);
    let mut history = earlier_turns(500, 10);
    compact(&context, &mut history, Some("the API"), &|_| {}, None)
        .await
        .unwrap();
    assert!(matches!(history.last(), Some(Message::Compaction(c)) if c.summary == "summary 1"));
    let seen = model.seen.lock().unwrap();
    assert!(first_text(&seen[0].1).contains("Give particular attention to: the API"));
}

/// A reply that calls the tool `name` with `arguments` under the id `id`.
fn calling(id: &str, name: &str, arguments: serde_json::Value) -> Message {
    Message::Assistant(Reply {
        tool_calls: vec![omc_providers::ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments,
        }],
        ..Reply::default()
    })
}

/// The output of the call `id` to `bash`: `fill` repeated to about `tokens` tokens.
fn bash_output(id: &str, fill: char, tokens: usize) -> Message {
    Message::ToolResults(vec![omc_providers::ToolResult {
        call_id: id.to_owned(),
        name: "bash".to_owned(),
        text: fill.to_string().repeat(tokens * 4),
        is_error: false,
        images: Vec::new(),
    }])
}

/// Past the threshold, old tool outputs are left out first, and when that makes enough room no summary is asked for; the model can read a left-out output again with `recall`.
#[tokio::test]
async fn old_outputs_are_pruned_before_a_summary() {
    let model = Script::new(
        vec![
            Ok(Reply {
                tool_calls: vec![omc_providers::ToolCall {
                    id: "r".into(),
                    name: crate::RECALL.into(),
                    arguments: serde_json::json!({"call_id": "a"}),
                }],
                ..Reply::default()
            }),
            say("answered"),
        ],
        Vec::new(),
    );
    let registry = Registry::new();
    let approvals = deny_all();
    let mut history = vec![
        Message::User("look".into()),
        calling("a", "bash", serde_json::json!({"command": "one"})),
        bash_output("a", 'a', 60_000),
        calling("b", "bash", serde_json::json!({"command": "two"})),
        bash_output("b", 'b', 60_000),
        calling("c", "bash", serde_json::json!({"command": "three"})),
        bash_output("c", 'c', 50_000),
        Message::Assistant(Reply {
            text: "looked".into(),
            tokens: Some(Tokens {
                input: 175_000,
                ..Tokens::default()
            }),
            ..Reply::default()
        }),
    ];
    run_turn(
        &context_on(&model, &registry, &approvals, Some(200_000)),
        &mut history,
        "next".into(),
        &|_| {},
    )
    .await
    .unwrap();
    assert_eq!(model.summary_requests(), 0);
    let requests = model.turn_requests();
    let Message::ToolResults(first) = &requests[0][2] else {
        panic!("not tool results");
    };
    assert!(
        first[0].text.starts_with("[Output elided") && first[0].text.contains("\"a\""),
        "{}",
        first[0].text
    );
    assert_eq!(requests[0][6], history[6], "the recent output is kept");
    let Some(Message::ToolResults(recalled)) = requests[1].last() else {
        panic!("no recall result");
    };
    assert!(!recalled[0].is_error, "{}", recalled[0].text);
    assert!(recalled[0].text.contains(&"a".repeat(1_000)));
    assert!(
        history
            .iter()
            .any(|message| matches!(message, Message::Pruning(p) if p.elided.len() == 2 && p.tokens_after < 170_000))
    );
}

/// Past the threshold, when leaving out old outputs is not enough, a large code block in an older reply is shaken out instead of asking for a summary; the shake is saved, so a reopened conversation gives the model the same, and `recall` still reads the block whole.
#[tokio::test]
async fn an_old_code_block_is_shaken_out_before_a_summary() {
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../build/tests/omc-agent/journal/shake.jsonl");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let _ = std::fs::remove_file(&path);
    let (journal, mut history) = crate::Journal::open(&path, None).unwrap();
    let scribe = journal.scribe();
    let code = format!(
        "Here it is:\n```rust\n{}```",
        "let value = compute(input, 0123456789);\n".repeat(10_000)
    );
    for message in [
        Message::User("write it".into()),
        Message::Assistant(Reply {
            text: code.clone(),
            ..Reply::default()
        }),
        Message::User("now run it".into()),
        calling("c", "bash", serde_json::json!({"command": "run"})),
        bash_output("c", 'c', 30_000),
        Message::Assistant(Reply {
            text: "ran".into(),
            tokens: Some(Tokens {
                input: 175_000,
                ..Tokens::default()
            }),
            ..Reply::default()
        }),
    ] {
        scribe.append(&message).unwrap();
        history.push(message);
    }
    let model = Script::new(
        vec![
            Ok(Reply {
                tool_calls: vec![omc_providers::ToolCall {
                    id: "r".into(),
                    name: crate::RECALL.into(),
                    arguments: serde_json::json!({"messages": "1"}),
                }],
                ..Reply::default()
            }),
            say("answered"),
        ],
        Vec::new(),
    );
    let registry = Registry::new();
    let approvals = deny_all();
    run_turn_recorded(
        &context_on(&model, &registry, &approvals, Some(200_000)),
        &mut history,
        "next".into(),
        &|_| {},
        Some(&scribe),
    )
    .await
    .unwrap();
    assert_eq!(model.summary_requests(), 0);
    let requests = model.turn_requests();
    let Message::Assistant(shaken) = &requests[0][1] else {
        panic!("not a reply");
    };
    assert_eq!(
        shaken.text,
        "Here it is:\n[10000 lines of rust block removed to save room. Call recall with messages \"1\" to read them again.]"
    );
    assert_eq!(requests[0][4], history[4], "the recent output is kept");
    let Some(Message::ToolResults(recalled)) = requests[1].last() else {
        panic!("no recall result");
    };
    assert!(recalled[0].text.contains("let value = compute"));
    assert!(
        history
            .iter()
            .any(|message| matches!(message, Message::Pruning(p) if p.excised.len() == 1 && p.tokens_after < 170_000))
    );
    drop(scribe);
    drop(journal);
    let (_, reopened) = crate::Journal::open(&path, None).unwrap();
    assert_eq!(reopened, history);
    assert_eq!(context(&reopened), context(&history));
}

/// Checks that answer every compaction as scripted and keep what they were asked.
struct Guarding {
    /// What every compaction comes to.
    answer: crate::Compacting,
    /// What each compaction was started by and the reader's focus.
    asked: Mutex<Vec<(crate::CompactTrigger, Option<String>)>>,
}

impl Guarding {
    /// Checks that answer every compaction with `answer`.
    fn new(answer: crate::Compacting) -> Self {
        Self {
            answer,
            asked: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl crate::Hooks for Guarding {
    /// Lets every call pass.
    async fn before_tool(
        &self,
        _call: &omc_providers::ToolCall,
        _arguments: &serde_json::Value,
    ) -> crate::Screened {
        crate::Screened::default()
    }

    /// Adds no note.
    async fn after_tool(
        &self,
        _call: &omc_providers::ToolCall,
        _arguments: &serde_json::Value,
        _output: &str,
    ) -> crate::Followed {
        crate::Followed::default()
    }

    /// Lets the turn end.
    async fn stop(&self, _answer: &str, _again: bool) -> Option<String> {
        None
    }

    /// Records what started the compaction and answers as scripted.
    async fn before_compact(
        &self,
        trigger: crate::CompactTrigger,
        focus: Option<&str>,
    ) -> crate::Compacting {
        self.asked
            .lock()
            .unwrap()
            .push((trigger, focus.map(str::to_owned)));
        self.answer.clone()
    }

    /// The same checks.
    fn for_subagent(&self, _id: &str, _kind: &str) -> std::sync::Arc<dyn crate::Hooks> {
        std::sync::Arc::new(Self::new(self.answer.clone()))
    }
}

/// A compaction on request asks the hooks with the reader's focus, and the instructions they add reach the summary after the focus; a hook that blocks it leaves the history as it was and says why.
#[tokio::test]
async fn hooks_shape_or_block_a_compaction_on_request() {
    let model = Script::new(Vec::new(), Vec::new());
    let registry = Registry::new();
    let approvals = deny_all();
    let adding = Guarding::new(crate::Compacting::Go(Some("keep the todo list".into())));
    let context = Context {
        hooks: Some(&adding),
        ..context_on(&model, &registry, &approvals, Some(1_000))
    };
    let mut history = earlier_turns(500, 10);
    compact(&context, &mut history, Some("the API"), &|_| {}, None)
        .await
        .unwrap();
    assert_eq!(
        *adding.asked.lock().unwrap(),
        vec![(crate::CompactTrigger::Manual, Some("the API".to_owned()))]
    );
    let summary = first_text(&model.seen.lock().unwrap()[0].1).to_owned();
    assert!(
        summary.contains("Give particular attention to: the API\n\nkeep the todo list"),
        "{summary}"
    );
    let blocking = Guarding::new(crate::Compacting::Blocked("saving first".into()));
    let context = Context {
        hooks: Some(&blocking),
        ..context_on(&model, &registry, &approvals, Some(1_000))
    };
    let mut history = earlier_turns(500, 10);
    let error = compact(&context, &mut history, None, &|_| {}, None)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("saving first"), "{error}");
    assert_eq!(history.len(), 4);
    assert_eq!(model.summary_requests(), 1);
}

/// A compaction past the threshold asks the hooks as an automatic one; when they block it, the turn goes on uncompacted and they are not asked again in that turn.
#[tokio::test]
async fn a_blocked_automatic_compaction_lets_the_turn_go_on() {
    let model = Script::new(vec![say("answered")], Vec::new());
    let registry = Registry::new();
    let approvals = deny_all();
    let blocking = Guarding::new(crate::Compacting::Blocked("not now".into()));
    let context = Context {
        hooks: Some(&blocking),
        ..context_on(&model, &registry, &approvals, Some(100_000))
    };
    let mut history = earlier_turns(40_000, 90_000);
    run_turn(&context, &mut history, "next".into(), &|_| {})
        .await
        .unwrap();
    assert_eq!(model.summary_requests(), 0);
    assert_eq!(
        *blocking.asked.lock().unwrap(),
        vec![(crate::CompactTrigger::Auto, None)]
    );
    assert!(
        !history
            .iter()
            .any(|message| matches!(message, Message::Compaction(_)))
    );
}

/// A plan approved before the part a compaction summarizes is restated whole after the summary, so the model keeps working from it.
#[tokio::test]
async fn an_approved_plan_survives_a_compaction() {
    let model = Script::new(vec![say("answered")], Vec::new());
    let registry = Registry::new();
    let approvals = deny_all();
    let mut history = vec![
        Message::User("plan it".into()),
        calling(
            "p",
            "exit_plan_mode",
            serde_json::json!({"plan": "# Plan\n1. the step to keep"}),
        ),
        Message::ToolResults(vec![omc_providers::ToolResult {
            call_id: "p".into(),
            name: "exit_plan_mode".into(),
            text: "Plan approved.".into(),
            is_error: false,
            images: Vec::new(),
        }]),
    ];
    history.extend(earlier_turns(40_000, 90_000));
    run_turn(
        &context_on(&model, &registry, &approvals, Some(100_000)),
        &mut history,
        "next".into(),
        &|_| {},
    )
    .await
    .unwrap();
    assert_eq!(model.summary_requests(), 1);
    let requests = model.turn_requests();
    let summary = first_text(&requests[0]);
    assert!(
        summary.contains("<summary>\nsummary 1\n</summary>"),
        "{summary}"
    );
    assert!(
        summary.contains("<active-plan>") && summary.contains("1. the step to keep"),
        "{summary}"
    );
}

/// Audio counts toward the context by its size, a token for each thousand bytes, and shows in the summarizer's transcript as attached clips.
#[test]
fn audio_counts_toward_the_context_and_is_named_in_the_transcript() {
    let clip = |bytes: usize| omc_providers::Audio {
        media_type: "audio/wav".into(),
        data: "A".repeat(bytes / 3 * 4),
        path: "/a/one.wav".into(),
    };
    assert_eq!(
        crate::compaction::estimate(&Message::Audio(vec![clip(30_000)])),
        30
    );
    assert_eq!(
        crate::compaction::estimate(&Message::Audio(vec![clip(3)])),
        1
    );
    let history = vec![
        Message::User("hi".into()),
        Message::Audio(vec![clip(3), clip(3)]),
    ];
    let text = crate::compaction::transcript(&history, &[0, 1]);
    assert!(text.contains("[User attached 2 audio clip(s)]"), "{text}");
}

/// Hooks that keep every reduction they are told of, and count the reductions declined, those of the subagents they are given for too.
#[derive(Default)]
pub(crate) struct Reductions {
    /// What they were told, in order.
    pub(crate) told: std::sync::Arc<Mutex<Vec<crate::Reduction>>>,
    /// How many times they were told a reduction was declined.
    pub(crate) declined: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait]
impl crate::Hooks for Reductions {
    /// Lets every call pass.
    async fn before_tool(
        &self,
        _call: &omc_providers::ToolCall,
        _arguments: &serde_json::Value,
    ) -> crate::Screened {
        crate::Screened::default()
    }

    /// Adds nothing to a result.
    async fn after_tool(
        &self,
        _call: &omc_providers::ToolCall,
        _arguments: &serde_json::Value,
        _output: &str,
    ) -> crate::Followed {
        crate::Followed::default()
    }

    /// Keeps `reduction`.
    fn reduced(&self, reduction: &crate::Reduction) {
        self.told.lock().unwrap().push(*reduction);
    }

    /// Lets every turn end.
    async fn stop(&self, _answer: &str, _again: bool) -> Option<String> {
        None
    }

    /// Hooks that keep what the subagent is told with the rest.
    fn for_subagent(&self, _id: &str, _kind: &str) -> std::sync::Arc<dyn crate::Hooks> {
        std::sync::Arc::new(Reductions {
            told: self.told.clone(),
            declined: self.declined.clone(),
        })
    }

    /// Counts the look that found a reduction not worth its cost.
    fn declined(&self) {
        self.declined
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The estimate of a whole context counts the tool specs, and the tool specs count their schemas.
#[test]
fn the_estimate_counts_the_tool_specs() {
    let history = vec![Message::User("hello".into())];
    let plain = crate::compaction::estimated(&history, &crate::compaction::Prefix::of("sys"));
    let tooled = crate::compaction::estimated(
        &history,
        &crate::compaction::Prefix {
            system: "sys",
            tools: 500,
        },
    );
    assert_eq!(tooled, plain + 500);
    let spec = omc_providers::ToolSpec {
        name: "ab".into(),
        description: "cd".into(),
        schema: serde_json::json!({}),
    };
    assert_eq!(crate::agent::spec_tokens(&[spec]), 2);
}

/// A tool of the name given whose every call gives a different text of as many lines as the number given, about 5.5 tokens each.
struct Bulk(&'static str, usize);

#[async_trait]
impl omc_tools::Tool for Bulk {
    /// Returns the name it was made with.
    fn name(&self) -> &'static str {
        self.0
    }

    /// Says what the tool does.
    fn description(&self) -> &'static str {
        "Gives a lot of text."
    }

    /// Takes a number.
    fn schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {"n": {"type": "integer"}}})
    }

    /// Gives text as long as the tool was made for, made of the number it was given.
    async fn call(
        &self,
        args: serde_json::Value,
    ) -> Result<omc_tools::ToolOutput, omc_tools::ToolError> {
        let n = args["n"].as_u64().unwrap_or_default();
        Ok(omc_tools::ToolOutput::new(
            format!("line {n} of the output\n").repeat(self.1),
        ))
    }
}

/// `replies` replies that each call the tool `name`, then an answer.
fn bulk_turns(name: &str, replies: usize) -> Vec<Result<Reply, ProviderError>> {
    let mut turns: Vec<Result<Reply, ProviderError>> = (0..replies)
        .map(|n| {
            Ok(Reply {
                tool_calls: vec![omc_providers::ToolCall {
                    id: format!("b{n}"),
                    name: name.into(),
                    arguments: serde_json::json!({ "n": n }),
                }],
                ..Reply::default()
            })
        })
        .collect();
    turns.push(say("done"));
    turns
}

/// A model that answers as a provider does: it gives the replies of `inner` and says each request took in the system prompt, the tool specs and the messages, as `ratio` times what [`crate::compaction::estimate`] counts, and charges what an Opus model does when `priced`.
struct Counting {
    /// The model that makes the replies.
    inner: Script,
    /// How many tokens it counts for each token the estimate counts.
    ratio: f64,
    /// Whether it says what it charges.
    priced: bool,
}

#[async_trait]
impl ChatModel for Counting {
    /// Answers like `inner`, and says what the request took.
    async fn complete(
        &self,
        request: Request<'_>,
        sink: &mut dyn Sink,
    ) -> Result<Reply, ProviderError> {
        let counted = (request.system.len() as u64).div_ceil(4)
            + crate::agent::spec_tokens(request.tools)
            + request
                .messages
                .iter()
                .map(crate::compaction::estimate)
                .sum::<u64>();
        let summary = request.system.contains("checkpoint summaries");
        let mut reply = self.inner.complete(request, sink).await?;
        if !summary {
            reply.tokens = Some(Tokens {
                input: (counted as f64 * self.ratio) as u64,
                ..Tokens::default()
            });
        }
        Ok(reply)
    }

    /// The prices of an Opus model: 25 times as much to write a cache entry as to read one.
    fn pricing(&self) -> Option<(omc_providers::Pricing, omc_providers::Retention)> {
        self.priced.then_some((
            omc_providers::Pricing {
                input: 4.0,
                output: 20.0,
                cache_read: 0.20,
                cache_write: 5.0,
                cache_write_long: 8.0,
            },
            omc_providers::Retention::Short,
        ))
    }
}

/// A turn context over a window of a million tokens with a ceiling of `ceiling` tokens, the system prompt `system` and the hooks `hooks`.
fn gated<'a>(
    model: &'a dyn ChatModel,
    registry: &'a Registry,
    approvals: &'a crate::Approvals,
    hooks: &'a Reductions,
    system: &'a str,
    ceiling: u64,
) -> Context<'a> {
    Context {
        model,
        registry,
        approvals,
        system,
        effort: None,
        refresh: None,
        notebook: None,
        window: Some(1_000_000),
        ceiling: Some(ceiling),
        checkpoint: None,
        hooks: Some(hooks),
        routing: None,
    }
}

/// Routing whose summaries are written by a model that does not say what it charges.
fn unpriced_summaries() -> crate::Routing {
    crate::Routing {
        summarizer: Some(crate::Picked {
            model: std::sync::Arc::new(Script::new(Vec::new(), Vec::new())),
            name: "summarizer".to_owned(),
            effort: None,
            window: None,
        }),
        fallback: None,
    }
}

/// A run of `replies` replies at `ceiling` that each call the tool `name`, which gives about 5,000 tokens, with a prefix of 27,500 tokens and a provider that counts `ratio` times the estimate; the model, the history and what the hooks were told.
async fn stress(
    name: &'static str,
    replies: usize,
    ceiling: u64,
    ratio: f64,
) -> (Vec<Message>, Reductions) {
    let model = Counting {
        inner: Script::new(bulk_turns(name, replies), Vec::new()),
        ratio,
        priced: true,
    };
    let mut registry = Registry::new();
    registry.register(Bulk(name, 900));
    let approvals = deny_all();
    let reductions = Reductions::default();
    let system = "z".repeat(110_000);
    let routing = unpriced_summaries();
    let context = Context {
        routing: Some(&routing),
        ..gated(&model, &registry, &approvals, &reductions, &system, ceiling)
    };
    let mut history = Vec::new();
    run_turn(&context, &mut history, "go".into(), &|_| {})
        .await
        .unwrap();
    (history, reductions)
}

/// At a ceiling of 100,000 with a prefix of 27,500 tokens and 5,000 tokens a reply, nothing is done before the context is about 147,000 tokens, where a reduction by summary pays for the first time; it leaves the request at the prefix, the room for a summary and the tail kept, on the scale the provider counts, and every reduction was worth at least twice its cost.
#[tokio::test]
async fn a_context_at_the_ceiling_is_reduced_only_when_it_pays() {
    let (_, reductions) = stress("skill", 60, 100_000, 1.0).await;
    let told = reductions.told.lock().unwrap().clone();
    let first = told.first().expect("a reduction");
    assert!(
        (140_000..=170_000).contains(&first.tokens_before),
        "{first:?}"
    );
    assert_eq!(
        (first.kind, first.cause),
        (crate::ReductionKind::Compact, "grew")
    );
    let expected = 27_500 + crate::compaction::SUMMARY_RESERVE_TOKENS + 20_000;
    assert!(first.tokens_after > 27_500, "{first:?}");
    assert!(first.tokens_after <= expected + expected / 10, "{first:?}");
    assert!(told.len() <= 3, "{told:?}");
    for reduction in &told {
        let forecast = reduction.forecast.expect("weighed");
        assert!(forecast.saving >= 2 * forecast.cost, "{reduction:?}");
        assert!(reduction.tokens_before >= 140_000, "{reduction:?}");
    }
    assert!(
        reductions
            .declined
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
    );
}

/// Where the outputs can be left out, that is the deep reduction: it leaves at most half of the request, and the size it reports for it is the size the provider counts for the next request, though the provider counts 1.3 times the estimate.
#[tokio::test]
async fn leaving_outputs_out_is_reported_on_the_providers_scale() {
    let (history, reductions) = stress("bulk", 60, 100_000, 1.3).await;
    let told = reductions.told.lock().unwrap().clone();
    let first = told.first().expect("a reduction");
    assert_eq!(
        (first.kind, first.cause),
        (crate::ReductionKind::Prune, "grew")
    );
    assert!(first.tokens_after * 2 <= first.tokens_before, "{first:?}");
    let at = history
        .iter()
        .position(|message| matches!(message, Message::Pruning(_)))
        .expect("a pruning");
    let next = history[at..]
        .iter()
        .find_map(|message| match message {
            Message::Assistant(reply) => reply.tokens,
            _ => None,
        })
        .expect("a reply after it")
        .context();
    let gap = next.abs_diff(first.tokens_after);
    assert!(
        gap * 100 <= next * 3,
        "{next} counted, {} said",
        first.tokens_after
    );
}

/// A context that grows by 1,200 tokens a reply at a ceiling of 200,000 is left alone until it is there, and is reduced about once in a hundred replies after that.
#[tokio::test]
async fn a_slow_context_is_reduced_about_every_hundred_replies() {
    let model = Counting {
        inner: Script::new(bulk_turns("bulk", 400), Vec::new()),
        ratio: 1.0,
        priced: true,
    };
    let mut registry = Registry::new();
    registry.register(Bulk("bulk", 200));
    let approvals = deny_all();
    let reductions = Reductions::default();
    let system = "z".repeat(80_000);
    let routing = unpriced_summaries();
    let context = Context {
        routing: Some(&routing),
        ..gated(&model, &registry, &approvals, &reductions, &system, 200_000)
    };
    let mut history = Vec::new();
    run_turn(&context, &mut history, "go".into(), &|_| {})
        .await
        .unwrap();
    let told = reductions.told.lock().unwrap().clone();
    assert!((1..=4).contains(&told.len()), "{told:?}");
    assert!(told[0].tokens_before >= 200_000, "{:?}", told[0]);
    for reduction in &told {
        let replies = reduction.replies_since_previous;
        assert!(replies.is_none_or(|replies| replies >= 90), "{reduction:?}");
    }
}

/// A history whose request counted `prefix + old` tokens at the first of `replies` replies and `growth` more at each later one, ending in a prompt of `growth` tokens.
fn counted_history(prefix: u64, old: u64, replies: u64, growth: u64) -> Vec<Message> {
    let mut history = vec![Message::User("o".repeat(old as usize * 4))];
    for reply in 0..replies {
        history.push(Message::Assistant(Reply {
            tokens: Some(Tokens {
                input: prefix + old + reply * growth,
                ..Tokens::default()
            }),
            ..Reply::default()
        }));
        history.push(Message::User("u".repeat(growth as usize * 4)));
    }
    history
}

/// A request of 100,000 tokens at the ceiling, growing 5,000 a reply, would be reduced to about 45,000 for more than it saves: it is left alone, nothing is written, and the look is counted; the same history past the window's limit is reduced whatever it costs, and says so.
#[tokio::test]
async fn a_reduction_that_does_not_pay_waits_unless_the_limit_is_passed() {
    let model = Script::new(Vec::new(), Vec::new());
    let registry = Registry::new();
    let approvals = deny_all();
    let reductions = Reductions::default();
    let prefix = crate::compaction::Prefix {
        system: "",
        tools: 20_000,
    };
    let mut history = counted_history(20_000, 30_000, 10, 5_000);
    let before = history.len();
    let context = gated(&model, &registry, &approvals, &reductions, "", 100_000);
    let made = crate::agent::make_room(
        &context,
        &mut history,
        &prefix,
        crate::agent::Cause::Grew,
        &|_| {},
        None,
    )
    .await
    .unwrap();
    assert_eq!(made, crate::agent::Outcome::Declined);
    assert_eq!(history.len(), before);
    assert_eq!(model.summary_requests(), 0);
    assert_eq!(
        reductions
            .declined
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    let limited = Context {
        window: Some(65_000),
        ..gated(&model, &registry, &approvals, &reductions, "", 100_000)
    };
    let made = crate::agent::make_room(
        &limited,
        &mut history,
        &prefix,
        crate::agent::Cause::Grew,
        &|_| {},
        None,
    )
    .await
    .unwrap();
    assert_eq!(made, crate::agent::Outcome::Reduced);
    assert_eq!(model.summary_requests(), 1);
    let told = reductions.told.lock().unwrap().clone();
    assert_eq!(
        (told[0].kind, told[0].cause),
        (crate::ReductionKind::Compact, "limit")
    );
}

/// A provider's count of an earlier request corrects the estimate of the request after a reduction, which has no count of its own: with a count of 1.5 times the estimate, the estimate is scaled by 1.5.
#[test]
fn the_estimate_is_calibrated_against_the_providers_count() {
    let prefix = crate::compaction::Prefix::of("");
    let mut history = vec![
        Message::User("u".repeat(400)),
        Message::Assistant(Reply {
            tokens: Some(Tokens {
                input: 150,
                ..Tokens::default()
            }),
            ..Reply::default()
        }),
    ];
    assert_eq!(crate::compaction::calibration(&history, &prefix), 1.5);
    history.push(Message::Pruning(omc_providers::Pruning::default()));
    assert_eq!(crate::compaction::context_tokens(&history, &prefix), 150);
    assert_eq!(crate::compaction::estimated(&history, &prefix), 100);
}

/// A read made again is no longer left out between reductions, since that rewrote the cache for a small saving: nothing is written until a reduction pays.
#[tokio::test]
async fn a_repeated_read_alone_writes_nothing() {
    let model = Script::new(vec![say("done")], Vec::new());
    let registry = Registry::new();
    let approvals = deny_all();
    let reductions = Reductions::default();
    let read = |id: &str| calling(id, "read", serde_json::json!({"path": "a"}));
    let mut history = vec![
        Message::User("go".into()),
        read("a"),
        bash_output("a", 'x', 500),
        read("b"),
        bash_output("b", 'x', 500),
    ];
    let context = gated(&model, &registry, &approvals, &reductions, "", 100_000);
    run_turn(&context, &mut history, "again".into(), &|_| {})
        .await
        .unwrap();
    assert!(
        !history
            .iter()
            .any(|message| matches!(message, Message::Pruning(_)))
    );
}

/// A model over [`Counting`] that says its prompt cache is cold before the request numbered `cold_at`, counted from nothing, and counts the reductions it is told of.
struct Chilly {
    /// The model that answers.
    inner: Counting,
    /// How many requests were answered.
    asked: std::sync::atomic::AtomicUsize,
    /// Before which request the cache is cold, when it is.
    cold_at: Option<usize>,
    /// How many reductions it was told of.
    reduced: std::sync::atomic::AtomicUsize,
}

#[async_trait]
impl ChatModel for Chilly {
    /// Answers like `inner` and counts the request.
    async fn complete(
        &self,
        request: Request<'_>,
        sink: &mut dyn Sink,
    ) -> Result<Reply, ProviderError> {
        let reply = self.inner.complete(request, sink).await;
        if reply.is_ok() {
            self.asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        reply
    }

    /// Counts the reduction.
    fn reduced(&self) {
        self.reduced
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }

    /// Cold before the request numbered `cold_at`.
    fn cache_cold(&self) -> bool {
        self.cold_at == Some(self.asked.load(std::sync::atomic::Ordering::SeqCst))
    }

    /// What `inner` charges.
    fn pricing(&self) -> Option<(omc_providers::Pricing, omc_providers::Retention)> {
        self.inner.pricing()
    }
}

/// What a run with a cold cache came to.
struct Chilled {
    /// The history.
    history: Vec<Message>,
    /// What the hooks were told.
    reductions: Reductions,
    /// How many reductions the model was told of.
    reduced: usize,
    /// How many summary requests the summarizer got.
    summaries: usize,
}

impl Chilled {
    /// The tokens each request counted, in order.
    fn counted(&self) -> Vec<u64> {
        self.history
            .iter()
            .filter_map(|message| match message {
                Message::Assistant(reply) => reply.tokens.map(|tokens| tokens.context()),
                _ => None,
            })
            .collect()
    }
}

/// Runs `replies` replies that each call the tool `name`, which gives about 5,000 tokens, with a prefix of 27,500 tokens under a ceiling of `ceiling` tokens, the model saying its cache is cold before the request numbered `cold_at`.
async fn chilled(
    name: &'static str,
    replies: usize,
    ceiling: u64,
    cold_at: Option<usize>,
) -> Chilled {
    let model = Chilly {
        inner: Counting {
            inner: Script::new(bulk_turns(name, replies), Vec::new()),
            ratio: 1.0,
            priced: true,
        },
        asked: std::sync::atomic::AtomicUsize::new(0),
        cold_at,
        reduced: std::sync::atomic::AtomicUsize::new(0),
    };
    let mut registry = Registry::new();
    registry.register(Bulk(name, 900));
    let approvals = deny_all();
    let reductions = Reductions::default();
    let system = "z".repeat(110_000);
    let summarizer = std::sync::Arc::new(Script::new(Vec::new(), Vec::new()));
    let routing = crate::Routing {
        summarizer: Some(crate::Picked {
            model: summarizer.clone(),
            name: "summarizer".to_owned(),
            effort: None,
            window: None,
        }),
        fallback: None,
    };
    let context = Context {
        routing: Some(&routing),
        ..gated(&model, &registry, &approvals, &reductions, &system, ceiling)
    };
    let mut history = Vec::new();
    run_turn(&context, &mut history, "go".into(), &|_| {})
        .await
        .unwrap();
    Chilled {
        history,
        reductions,
        reduced: model.reduced.load(std::sync::atomic::Ordering::SeqCst),
        summaries: summarizer.summary_requests(),
    }
}

/// A context of about 170,000 tokens far under the ceiling is pruned right before a request that finds the cache cold: the cause is `cold`, nothing is summarized, the model is told so that it stops warming, and the request after it counts well under half of the one before, which is what is written again.
#[tokio::test]
async fn a_cold_request_is_preceded_by_a_deep_prune() {
    let run = chilled("bulk", 40, 900_000, Some(28)).await;
    let told = run.reductions.told.lock().unwrap().clone();
    assert_eq!(told.len(), 1, "{told:?}");
    let reduction = &told[0];
    assert_eq!(
        (reduction.kind, reduction.cause),
        (crate::ReductionKind::Prune, "cold")
    );
    assert!(reduction.tokens_before >= 80_000, "{reduction:?}");
    assert!(
        reduction.tokens_after * 2 <= reduction.tokens_before,
        "{reduction:?}"
    );
    let forecast = reduction.forecast.expect("weighed");
    assert_eq!(forecast.cost, 0);
    assert_eq!(run.summaries, 0);
    assert_eq!(run.reduced, 1);
    let counted = run.counted();
    assert!(counted[28] * 2 < counted[27], "{counted:?}");
}

/// What a turn on a cold cache came to.
struct ColdRun {
    /// The kind and cause of each reduction the hooks were told of.
    told: Vec<(crate::ReductionKind, &'static str)>,
    /// The summary requests made.
    summaries: usize,
    /// The reductions the model was told of.
    reduced: usize,
    /// The weighings left alone.
    declined: usize,
}

/// Runs a turn that starts with `history` and a prompt, answered with `turns`, on a model whose cache is cold before its first answered request, under a ceiling that is never reached.
async fn cold_start(history: Vec<Message>, turns: Vec<Result<Reply, ProviderError>>) -> ColdRun {
    let model = Chilly {
        inner: Counting {
            inner: Script::new(turns, Vec::new()),
            ratio: 1.0,
            priced: true,
        },
        asked: std::sync::atomic::AtomicUsize::new(0),
        cold_at: Some(0),
        reduced: std::sync::atomic::AtomicUsize::new(0),
    };
    let registry = Registry::new();
    let approvals = deny_all();
    let reductions = Reductions::default();
    let summarizer = std::sync::Arc::new(Script::new(Vec::new(), Vec::new()));
    let routing = crate::Routing {
        summarizer: Some(crate::Picked {
            model: summarizer.clone(),
            name: "summarizer".to_owned(),
            effort: None,
            window: None,
        }),
        fallback: None,
    };
    let context = Context {
        routing: Some(&routing),
        ..gated(&model, &registry, &approvals, &reductions, "", 900_000)
    };
    let mut history = history;
    run_turn(&context, &mut history, "next".into(), &|_| {})
        .await
        .unwrap();
    let told = reductions
        .told
        .lock()
        .unwrap()
        .iter()
        .map(|each| (each.kind, each.cause))
        .collect();
    ColdRun {
        told,
        summaries: summarizer.summary_requests(),
        reduced: model.reduced.load(std::sync::atomic::Ordering::SeqCst),
        declined: reductions
            .declined
            .load(std::sync::atomic::Ordering::SeqCst),
    }
}

/// A cold context of about 180,000 tokens that cannot be pruned is summarized before the first request of a new turn, once, as cold, and the warm-up of the old entry is stopped.
#[tokio::test]
async fn a_large_cold_context_is_summarized_at_the_start_of_a_turn() {
    let run = cold_start(
        counted_history(20_000, 150_000, 8, 5_000),
        vec![say("done")],
    )
    .await;
    assert_eq!(run.told, [(crate::ReductionKind::Compact, "cold")]);
    assert_eq!(run.summaries, 1);
    assert_eq!(run.reduced, 1);
}

/// After a short pause at about 100,000 tokens nothing is summarized: a cold summary needs 150,000 tokens.
#[tokio::test]
async fn a_cold_context_under_150k_is_not_summarized() {
    let run = cold_start(counted_history(20_000, 70_000, 8, 5_000), vec![say("done")]).await;
    assert!(run.told.is_empty(), "{:?}", run.told);
    assert_eq!((run.summaries, run.reduced), (0, 0));
}

/// A cold look that leaves the context alone is made, and counted, once for a request, however often the request is sent again after a failure.
#[tokio::test(start_paused = true)]
async fn a_retried_request_does_not_repeat_the_cold_look() {
    let run = cold_start(
        counted_history(20_000, 70_000, 8, 5_000),
        vec![
            Err(ProviderError::Unfinished),
            Err(ProviderError::Unfinished),
            say("done"),
        ],
    )
    .await;
    assert!(run.told.is_empty());
    assert_eq!(run.declined, 1);
}

/// A cold request in the middle of a turn, after tools ran, never summarizes the turn under way, however large the context: only a prune may be made then.
#[tokio::test]
async fn a_cold_request_in_the_middle_of_a_turn_is_not_summarized() {
    let run = chilled("skill", 45, 900_000, Some(38)).await;
    assert!(run.reductions.told.lock().unwrap().is_empty());
    assert_eq!((run.summaries, run.reduced), (0, 0));
}

/// Without a cold request nothing is reduced far under the ceiling, and a cold request of a context under 80,000 tokens is left as it is.
#[tokio::test]
async fn only_a_large_cold_context_is_reduced() {
    let warm = chilled("bulk", 40, 900_000, None).await;
    assert!(warm.reductions.told.lock().unwrap().is_empty());
    assert_eq!(warm.reduced, 0);
    let small = chilled("bulk", 40, 900_000, Some(6)).await;
    assert!(small.reductions.told.lock().unwrap().is_empty());
    assert_eq!(small.reduced, 0);
}

/// A context that is cold and also over the ceiling is reduced once, as cold, and not again for the ceiling.
#[tokio::test]
async fn a_cold_request_over_the_ceiling_is_reduced_once() {
    let run = chilled("bulk", 40, 100_000, Some(28)).await;
    let told = run.reductions.told.lock().unwrap().clone();
    let colds = told.iter().filter(|each| each.cause == "cold").count();
    assert_eq!(colds, 1, "{told:?}");
}

/// A cold request in the middle of a turn that cannot be summarized still gets the usual weighing: a context over the ceiling that pays is reduced as `grew`, not as `cold`.
#[tokio::test]
async fn a_cold_decline_falls_through_to_the_ceiling() {
    let run = chilled("skill", 45, 200_000, Some(36)).await;
    let told = run.reductions.told.lock().unwrap().clone();
    assert!(told.iter().all(|each| each.cause != "cold"), "{told:?}");
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(
        (told[0].kind, told[0].cause),
        (crate::ReductionKind::Compact, "grew")
    );
    let counted = run.counted();
    assert!(counted[36] * 2 < counted[35], "{counted:?}");
}

/// A context of `history`, sent with 20,000 tokens of tool specs, weighed for `cause` by a main model that charges as an Opus model, under `ceiling` and a window of `window` tokens, with a summarizer that fails every request; what came of it, the history after it and what the hooks were told.
async fn failing_summary(
    history: Vec<Message>,
    cause: crate::agent::Cause,
    ceiling: u64,
    window: u64,
) -> (
    Result<crate::agent::Outcome, String>,
    Vec<Message>,
    Vec<(crate::ReductionKind, &'static str)>,
) {
    let model = Counting {
        inner: Script::new(Vec::new(), Vec::new()),
        ratio: 1.0,
        priced: true,
    };
    let registry = Registry::new();
    let approvals = deny_all();
    let reductions = Reductions::default();
    let routing = crate::Routing {
        summarizer: Some(crate::Picked {
            model: std::sync::Arc::new(Script::new(
                Vec::new(),
                (0..6).map(|_| Err(ProviderError::NoModels)).collect(),
            )),
            name: "summarizer".to_owned(),
            effort: None,
            window: None,
        }),
        fallback: None,
    };
    let context = Context {
        window: Some(window),
        routing: Some(&routing),
        ..gated(&model, &registry, &approvals, &reductions, "", ceiling)
    };
    let prefix = crate::compaction::Prefix {
        system: "",
        tools: 20_000,
    };
    let mut history = history;
    let made = crate::agent::make_room(&context, &mut history, &prefix, cause, &|_| {}, None).await;
    let told = reductions
        .told
        .lock()
        .unwrap()
        .iter()
        .map(|each| (each.kind, each.cause))
        .collect();
    (made, history, told)
}

/// A summary that fails when the reduction is not unconditional, cold or gate-passed, is nothing done and no error, and the shallow leaving out beside it is made only when it is weighed and worth it: here it saves less than it costs, so it is declined and the history is left as it was.
#[tokio::test]
async fn a_failed_optional_summary_is_declined_not_an_error() {
    for (cause, ceiling) in [
        (crate::agent::Cause::Grew, 200_000),
        (crate::agent::Cause::Cold, 200_000),
    ] {
        let history = crate::testkit::heavy_history(true);
        let length = history.len();
        let (made, after, told) = failing_summary(history, cause, ceiling, 1_000_000).await;
        assert_eq!(made, Ok(crate::agent::Outcome::Declined), "{cause:?}");
        assert_eq!(after.len(), length);
        assert!(told.is_empty());
    }
}

/// When the reduction is unconditional, a failed summary gives way to the leaving out that was planned beside it, reported as a fall back, so that the summary is not tried again at once; with nothing to leave out it is an error.
#[tokio::test]
async fn a_failed_unconditional_summary_falls_back_or_fails() {
    let history = crate::testkit::heavy_history(true);
    let (made, after, told) =
        failing_summary(history, crate::agent::Cause::Grew, 200_000, 400_000).await;
    assert_eq!(made, Ok(crate::agent::Outcome::FellBack));
    assert!(
        after
            .iter()
            .any(|message| matches!(message, Message::Pruning(_)))
    );
    assert!(told.iter().all(|(_, cause)| *cause == "limit"), "{told:?}");
    let (made, after, _) = failing_summary(
        counted_history(20_000, 150_000, 8, 5_000),
        crate::agent::Cause::Grew,
        200_000,
        100_000,
    )
    .await;
    assert!(made.is_err(), "{made:?}");
    assert!(
        !after
            .iter()
            .any(|message| matches!(message, Message::Compaction(_)))
    );
}

/// A model whose window leaves no room above the size at which the context is looked at (200,000 tokens, the ceiling's own) is reduced as `limit` whatever it costs, as before; on a larger window the same history is weighed and left alone.
#[tokio::test]
async fn a_window_of_the_ceilings_size_always_reduces_unweighed() {
    for (window, expected) in [
        (200_000, Ok(crate::agent::Outcome::Reduced)),
        (1_000_000, Ok(crate::agent::Outcome::Declined)),
    ] {
        let model = Counting {
            inner: Script::new(Vec::new(), Vec::new()),
            ratio: 1.0,
            priced: true,
        };
        let registry = Registry::new();
        let approvals = deny_all();
        let reductions = Reductions::default();
        let routing = unpriced_summaries();
        let context = Context {
            window: Some(window),
            routing: Some(&routing),
            ..gated(&model, &registry, &approvals, &reductions, "", 170_000)
        };
        let prefix = crate::compaction::Prefix {
            system: "",
            tools: 20_000,
        };
        let mut history = counted_history(20_000, 100_000, 6, 12_000);
        let made = crate::agent::make_room(
            &context,
            &mut history,
            &prefix,
            crate::agent::Cause::Grew,
            &|_| {},
            None,
        )
        .await;
        assert_eq!(made, expected, "window {window}");
        let told = reductions.told.lock().unwrap().clone();
        if window == 200_000 {
            assert_eq!(told[0].cause, "limit");
        } else {
            assert!(told.is_empty());
        }
    }
}
