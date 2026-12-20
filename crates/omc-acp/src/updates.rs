//! What crab's events say, as the `session/update` payloads and permission requests of ACP, and what the client's answers to those mean to crab.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use omc_wire::{Command, Event, Kind, Permission, PlanStep, Progress, Slash};
use omc_wire::{Tool, ToolState, TrustRequest, Verdict};
use serde_json::{Map, Value, json};

use super::rpc::RpcError;

/// Turns the events of one session into updates, remembering which tool calls it has announced and which of them have not finished.
#[derive(Debug)]
pub(super) struct Translator {
    /// The folder the session works in, which the relative paths of tools are taken from.
    cwd: PathBuf,
    /// The ids of the tool calls already announced as a `tool_call`, which later events update.
    announced: HashSet<String>,
    /// The tool calls that have started and not finished, oldest first, each with the command it runs when it is a command.
    open: Vec<(String, Option<String>)>,
    /// How full the context was when it was last reported, as tokens used and the size of the window.
    window: Option<(u64, u64)>,
    /// What the conversation has cost so far in US dollars, when it is known.
    cost: Option<f64>,
    /// The terminals of the client the commands of tool calls run in, by the id the call is reported under.
    terminals: HashMap<String, String>,
}

impl Translator {
    /// A translator for a session working in `cwd`, that has announced nothing.
    pub(super) fn new(cwd: PathBuf) -> Self {
        Self {
            cwd,
            announced: HashSet::new(),
            open: Vec::new(),
            window: None,
            cost: None,
            terminals: HashMap::new(),
        }
    }

    /// The id of the tool call an approval is for: the latest unfinished call that runs `command` when there is one, otherwise the latest unfinished call, since the harness reports a call and then waits for its approval before it reports the next; nothing when no call is open.
    pub(super) fn open_call(&self, command: Option<&str>) -> Option<&str> {
        let latest = |wanted: Option<&str>| {
            self.open
                .iter()
                .rev()
                .find(|(_, runs)| wanted.is_none() || runs.as_deref() == wanted)
                .map(|(id, _)| id.as_str())
        };
        command
            .and_then(|command| latest(Some(command)))
            .or_else(|| latest(None))
    }

    /// The `usage_update` for how full the context is, with what the conversation has cost when that is known; nothing before the size of the context is.
    fn usage(&self) -> Option<Value> {
        let (used, size) = self.window?;
        let mut update = json!({ "sessionUpdate": "usage_update", "used": used, "size": size });
        if let Some(amount) = self.cost {
            update["cost"] = json!({ "amount": amount, "currency": "USD" });
        }
        Some(update)
    }

    /// The `session/update` payloads `event` stands for, none for an event ACP has no counterpart of.
    pub(super) fn updates(&mut self, event: &Event) -> Vec<Value> {
        match event {
            Event::Said(text) => vec![message("agent_message_chunk", text)],
            Event::Thought(text) => vec![message("agent_thought_chunk", text)],
            Event::Tool(tool) => vec![self.tool(tool)],
            Event::Plan(steps) => vec![plan(steps)],
            Event::Commands(commands) => vec![commands_update(commands)],
            Event::Titled(title) => {
                vec![json!({ "sessionUpdate": "session_info_update", "title": title })]
            }
            Event::Used(usage) => {
                self.window = Some((usage.used, usage.size));
                self.usage().into_iter().collect()
            }
            Event::Spent(spent) => {
                self.cost = spent.cost().map(omc_wire::dollars);
                self.usage().into_iter().collect()
            }
            _ => Vec::new(),
        }
    }

    /// Keeps `open` up to date with `tool`, reported under `id`: a call that starts is open, one that finished or failed is not.
    fn track(&mut self, tool: &Tool, id: &str) {
        if matches!(tool.state, Some(ToolState::Done | ToolState::Failed)) {
            self.open.retain(|(open, _)| open != id);
        } else if !self.open.iter().any(|(open, _)| open == id) {
            let command = (tool_kind(tool) == "execute")
                .then(|| tool.target.clone())
                .flatten();
            self.open.push((id.to_owned(), command));
        }
    }

    /// The `tool_call` that announces `tool` the first time its id is seen, and afterwards a `tool_call_update` carrying only what `tool` says.
    fn tool(&mut self, tool: &Tool) -> Value {
        let id = tool.id.clone();
        let first = self.announced.insert(id.clone());
        self.track(tool, &id);
        if let Some(terminal) = &tool.terminal {
            self.terminals.insert(id.clone(), terminal.clone());
        }
        let kind = tool_kind(tool);
        let mut update = Map::new();
        let kind_of_update = if first {
            "tool_call"
        } else {
            "tool_call_update"
        };
        update.insert("sessionUpdate".to_owned(), json!(kind_of_update));
        update.insert("toolCallId".to_owned(), json!(id));
        if let Some(title) = &tool.title {
            update.insert("title".to_owned(), json!(title));
        } else if first {
            let title = tool.target.as_deref().unwrap_or("tool");
            update.insert("title".to_owned(), json!(title));
        }
        if first || tool.kind.is_some() || tool.title.is_some() {
            update.insert("kind".to_owned(), json!(kind));
        }
        if let Some(status) = status(tool.state, first) {
            update.insert("status".to_owned(), json!(status));
        }
        let content = tool_content(tool, &self.cwd, self.terminals.get(&id).map(String::as_str));
        if !content.is_empty() {
            update.insert("content".to_owned(), Value::Array(content));
        }
        if let Some(path) = self.location(tool) {
            update.insert("locations".to_owned(), json!([{ "path": path }]));
        }
        if let Some(input) = raw_input(tool, kind) {
            update.insert("rawInput".to_owned(), input);
        }
        Value::Object(update)
    }

    /// The absolute path `tool` works on: the file it changed, or for a read or edit the file its target names, when there is such a file.
    fn location(&self, tool: &Tool) -> Option<PathBuf> {
        if let Some(diff) = &tool.diff {
            return Some(self.cwd.join(&diff.path));
        }
        let path = self.cwd.join(tool.target.as_deref()?);
        (matches!(tool.kind, Some(Kind::Read | Kind::Edit)) && path.is_file()).then_some(path)
    }
}

/// A `session/update` of `kind` that carries `text` as a text content block.
fn message(kind: &str, text: &str) -> Value {
    json!({ "sessionUpdate": kind, "content": { "type": "text", "text": text } })
}

/// The `user_message_chunk` that replays what the reader once prompted.
pub(super) fn user_message(text: &str) -> Value {
    message("user_message_chunk", text)
}

/// The `plan` update for the agent's plan, whole.
fn plan(steps: &[PlanStep]) -> Value {
    let entries: Vec<Value> = steps
        .iter()
        .map(|step| {
            let status = match step.progress {
                Progress::Pending => "pending",
                Progress::Doing => "in_progress",
                Progress::Done => "completed",
            };
            json!({ "content": step.text, "priority": "medium", "status": status })
        })
        .collect();
    json!({ "sessionUpdate": "plan", "entries": entries })
}

/// The `available_commands_update` for the commands behind a slash.
pub(super) fn commands_update(commands: &[Slash]) -> Value {
    let commands: Vec<Value> = commands
        .iter()
        .map(|command| json!({ "name": command.name, "description": command.description }))
        .collect();
    json!({ "sessionUpdate": "available_commands_update", "availableCommands": commands })
}

/// The ACP kind of `tool`: the kind it reported, or when that says nothing, the kind its name suggests.
fn tool_kind(tool: &Tool) -> &'static str {
    match tool.kind {
        Some(Kind::Read) => "read",
        Some(Kind::Edit) => "edit",
        Some(Kind::Search) => "search",
        Some(Kind::Execute) => "execute",
        Some(Kind::Fetch) => "fetch",
        Some(Kind::Other) | None => match tool.title.as_deref() {
            Some("todo" | "exit_plan_mode") => "think",
            Some("delete" | "remove") => "delete",
            Some("move" | "rename") => "move",
            _ => "other",
        },
    }
}

/// The ACP status for a tool in `state`, which a first report without one calls pending and a later one leaves as it was.
fn status(state: Option<ToolState>, first: bool) -> Option<&'static str> {
    match state {
        Some(ToolState::Running) => Some("in_progress"),
        Some(ToolState::Done) => Some("completed"),
        Some(ToolState::Failed) => Some("failed"),
        None => first.then_some("pending"),
    }
}

/// The content of a tool report: the terminal the command runs in when it has one, which the client then shows live; the diff the call made, as a diff against the path from `cwd`; and the text it printed, which a call in a terminal shows there and so only gives when it failed.
fn tool_content(tool: &Tool, cwd: &std::path::Path, terminal: Option<&str>) -> Vec<Value> {
    let mut content = Vec::new();
    if let Some(terminal) = terminal {
        content.push(json!({ "type": "terminal", "terminalId": terminal }));
    }
    if let Some(diff) = &tool.diff {
        content.push(json!({
            "type": "diff",
            "path": cwd.join(&diff.path),
            "oldText": diff.old,
            "newText": diff.new,
        }));
    }
    let shown_elsewhere = terminal.is_some() && tool.state != Some(ToolState::Failed);
    if let Some(output) = tool.output.as_ref().filter(|_| !shown_elsewhere) {
        content.push(json!({ "type": "content", "content": { "type": "text", "text": output } }));
    }
    content
}

/// What `tool` was asked to work on, as the input of a call of its `kind`: the command it runs, the query it searches for or the address it fetches. Nothing for other kinds, whose target is a description rather than a path.
fn raw_input(tool: &Tool, kind: &str) -> Option<Value> {
    let target = tool.target.as_deref()?;
    let name = match kind {
        "execute" => "command",
        "search" => "query",
        "fetch" => "url",
        _ => return None,
    };
    Some(json!({ name: target }))
}

/// The ACP option kind of an answer with `verdict`.
fn option_kind(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Allow => "allow_once",
        Verdict::Always => "allow_always",
        Verdict::Reject => "reject_once",
    }
}

/// The parameters of the `session/request_permission` that asks the client what the agent's `permission` asks the reader: a tool call and an option for each answer on offer.
///
/// With `call`, the id of a tool call already reported, the tool call only updates that one, to pending, with the plan when the permission carries one, so the client ties the approval to the call it shows. Without one it describes a tool call of its own, under an id made from the ticket, with what the agent wants to do.
pub(super) fn permission_request(
    session_id: &str,
    permission: &Permission,
    call: Option<&str>,
) -> Value {
    let plan = permission.plan.as_ref().map(|text| text_content(text));
    let call = match (call, plan) {
        (Some(id), None) => json!({ "toolCallId": id, "status": "pending" }),
        (Some(id), Some(plan)) => {
            json!({ "toolCallId": id, "status": "pending", "content": [plan] })
        }
        (None, plan) => {
            let content: Vec<Value> = permission
                .command
                .iter()
                .map(|command| text_content(command))
                .chain(plan)
                .collect();
            let mut own = json!({
                "toolCallId": format!("permission-{}", permission.ticket),
                "title": permission.title,
                "status": "pending",
                "content": content,
            });
            if let Some(command) = &permission.command {
                own["kind"] = json!("execute");
                own["rawInput"] = json!({ "command": command });
            }
            own
        }
    };
    let options: Vec<Value> = permission
        .choices
        .iter()
        .map(|choice| {
            json!({
                "optionId": choice.id,
                "name": choice.name,
                "kind": option_kind(choice.verdict),
            })
        })
        .collect();
    json!({ "sessionId": session_id, "toolCall": call, "options": options })
}

/// A tool call content block of `text`.
fn text_content(text: &str) -> Value {
    json!({ "type": "content", "content": { "type": "text", "text": text } })
}

/// The id of the option the client's answer to a permission request selected; nothing when it was cancelled, failed or is not an outcome.
pub(super) fn selected(answer: &Result<Value, RpcError>) -> Option<&str> {
    let outcome = answer.as_ref().ok()?.get("outcome")?;
    if outcome.get("outcome")?.as_str()? != "selected" {
        return None;
    }
    outcome.get("optionId")?.as_str()
}

/// The [`Command::Choose`] that carries the client's `answer` to the request made for `permission`: the option it selected, or a decline when it cancelled, failed or selected an option the request did not offer.
pub(super) fn choose(permission: &Permission, answer: &Result<Value, RpcError>) -> Command {
    let option = selected(answer)
        .filter(|id| permission.choices.iter().any(|choice| choice.id == *id))
        .map(str::to_owned);
    Command::Choose {
        ticket: permission.ticket,
        option,
        note: None,
    }
}

/// The parameters of the `session/request_permission` that asks the client whether the project in `request` is trusted.
pub(super) fn trust_request(session_id: &str, request: &TrustRequest) -> Value {
    let mut text = format!(
        "Hooks, instruction files, skills and agents of the project in {} are left out until it is trusted:",
        request.root.display()
    );
    for skipped in &request.skipped {
        text.push_str(&format!("\n- {:?} {}", skipped.kind, skipped.name));
    }
    json!({
        "sessionId": session_id,
        "toolCall": {
            "toolCallId": format!("trust-{}", request.ticket),
            "title": format!("Trust the project in {}", request.root.display()),
            "status": "pending",
            "content": [{ "type": "content", "content": { "type": "text", "text": text } }],
        },
        "options": [
            { "optionId": "allow", "name": "Trust for this conversation", "kind": "allow_once" },
            { "optionId": "always", "name": "Always trust", "kind": "allow_always" },
            { "optionId": "reject", "name": "Do not trust", "kind": "reject_once" },
        ],
    })
}

/// The [`Command::Trust`] that carries the client's `answer` to the trust request under `ticket`; nothing when it cancelled or failed, which leaves the question open rather than recording a refusal.
pub(super) fn trust_answer(ticket: u64, answer: &Result<Value, RpcError>) -> Option<Command> {
    let verdict = match selected(answer)? {
        "allow" => Verdict::Allow,
        "always" => Verdict::Always,
        "reject" => Verdict::Reject,
        _ => return None,
    };
    Some(Command::Trust { ticket, verdict })
}

#[cfg(test)]
mod tests {
    use super::*;
    use omc_wire::{Choice, Diff, Standing};

    /// A tool event with the fields given, `null` for the rest.
    fn tool(fields: Value) -> Event {
        let mut base = json!({ "id": "t1" });
        base.as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        Event::Tool(serde_json::from_value(base).unwrap())
    }

    /// Text and thoughts become message chunks, and events with no counterpart become nothing.
    #[test]
    fn words_become_chunks_and_the_rest_is_dropped() {
        let mut translator = Translator::new(PathBuf::from("/w"));
        assert_eq!(
            translator.updates(&Event::Said("hi".to_owned())),
            vec![
                json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi"}})
            ]
        );
        assert_eq!(
            translator.updates(&Event::Thought("hm".to_owned())),
            vec![
                json!({"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"hm"}})
            ]
        );
        assert!(translator.updates(&Event::Halted).is_empty());
        assert!(translator.updates(&Event::Finished(None)).is_empty());
        assert!(
            translator
                .updates(&Event::Failed("x".to_owned()))
                .is_empty()
        );
    }

    /// A tool is announced once and then updated with only what each report adds.
    #[test]
    fn a_tool_is_announced_then_updated() {
        let mut translator = Translator::new(PathBuf::from("/w"));
        let started = tool(json!({
            "title": "bash", "kind": "Execute", "state": "Running", "target": "ls"
        }));
        assert_eq!(
            translator.updates(&started),
            vec![json!({
                "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "bash",
                "kind": "execute", "status": "in_progress", "rawInput": {"command": "ls"}
            })]
        );
        let done = tool(json!({ "state": "Done", "output": "a\nb" }));
        assert_eq!(
            translator.updates(&done),
            vec![json!({
                "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed",
                "content": [{"type":"content","content":{"type":"text","text":"a\nb"}}]
            })]
        );
    }

    /// A diff is passed as ACP diff content and a location, with the path made absolute.
    #[test]
    fn a_diff_is_diff_content_with_a_location() {
        let mut translator = Translator::new(PathBuf::from("/w"));
        let event = Event::Tool(Tool {
            diff: Some(Diff {
                path: "src/a.rs".to_owned(),
                old: None,
                new: "x".to_owned(),
            }),
            state: Some(ToolState::Done),
            ..serde_json::from_value(json!({ "id": "e1", "title": "edit", "kind": "Edit" }))
                .unwrap()
        });
        let path = PathBuf::from("/w").join("src/a.rs");
        assert_eq!(
            translator.updates(&event),
            vec![json!({
                "sessionUpdate": "tool_call", "toolCallId": "e1", "title": "edit", "kind": "edit",
                "status": "completed",
                "content": [{"type":"diff","path":path,"oldText":null,"newText":"x"}],
                "locations": [{"path": path}]
            })]
        );
    }

    /// A first report with nothing but an id is a pending call titled by what is known, and kinds follow the tool's name when it reported none.
    #[test]
    fn kinds_follow_the_report_or_the_name() {
        let mut translator = Translator::new(PathBuf::from("/w"));
        let bare = translator.updates(&tool(json!({})));
        assert_eq!(bare[0]["title"], "tool");
        assert_eq!(bare[0]["status"], "pending");
        assert_eq!(bare[0]["kind"], "other");
        let todo = tool(json!({ "id": "t2", "title": "todo", "kind": "Other" }));
        assert_eq!(translator.updates(&todo)[0]["kind"], "think");
        let fetch = tool(json!({ "id": "t3", "title": "read", "kind": "Fetch" }));
        assert_eq!(translator.updates(&fetch)[0]["kind"], "fetch");
    }

    /// A plan keeps its steps in order with ACP statuses, and commands keep their names.
    #[test]
    fn plans_and_commands_are_mapped() {
        let mut translator = Translator::new(PathBuf::from("/w"));
        let steps = vec![
            PlanStep {
                text: "a".to_owned(),
                progress: Progress::Done,
                id: None,
                depends_on: Vec::new(),
                blocked: false,
            },
            PlanStep {
                text: "b".to_owned(),
                progress: Progress::Doing,
                id: None,
                depends_on: Vec::new(),
                blocked: false,
            },
            PlanStep {
                text: "c".to_owned(),
                progress: Progress::Pending,
                id: None,
                depends_on: Vec::new(),
                blocked: false,
            },
        ];
        let [update] = translator.updates(&Event::Plan(steps)).try_into().unwrap();
        assert_eq!(update["sessionUpdate"], "plan");
        assert_eq!(update["entries"][0]["status"], "completed");
        assert_eq!(update["entries"][1]["status"], "in_progress");
        assert_eq!(update["entries"][2]["status"], "pending");
        let commands = vec![Slash {
            name: "compact".to_owned(),
            description: "Shrink it".to_owned(),
        }];
        assert_eq!(
            translator.updates(&Event::Commands(commands)),
            vec![json!({"sessionUpdate":"available_commands_update",
                "availableCommands":[{"name":"compact","description":"Shrink it"}]})]
        );
    }

    /// The context's size and what the conversation cost are one usage update once the size is known, the cost being added when it is; the name of the conversation is its own update.
    #[test]
    fn usage_and_title_are_reported() {
        let mut translator = Translator::new(PathBuf::from("/w"));
        let spent = Event::Spent(omc_wire::Spent {
            models: vec![omc_wire::ModelSpend {
                model: "m".to_owned(),
                cost: Some(12_500),
                ..omc_wire::ModelSpend::default()
            }],
        });
        assert!(translator.updates(&spent).is_empty());
        let used = Event::Used(omc_wire::Usage {
            used: 120,
            size: 1000,
            written: 5,
        });
        assert_eq!(
            translator.updates(&used),
            vec![
                json!({"sessionUpdate":"usage_update","used":120,"size":1000,
                "cost":{"amount":0.0125,"currency":"USD"}})
            ]
        );
        let unpriced = Event::Spent(omc_wire::Spent::default());
        assert_eq!(
            translator.updates(&unpriced),
            vec![json!({"sessionUpdate":"usage_update","used":120,"size":1000})]
        );
        assert_eq!(
            translator.updates(&Event::Titled("Fix it".to_owned())),
            vec![json!({"sessionUpdate":"session_info_update","title":"Fix it"})]
        );
    }

    /// A call whose command runs in the client's terminal carries the terminal as content, which later reports keep, with the text it printed left to the terminal unless the call failed; a subagent's call is reported under its nested id throughout.
    #[test]
    fn a_terminal_is_content_of_its_call() {
        let mut translator = Translator::new(PathBuf::from("/w"));
        let started = tool(json!({
            "id": "outer:t9", "title": "bash", "kind": "Execute",
            "state": "Running", "target": "ls", "parent": "outer"
        }));
        translator.updates(&started);
        let made = tool(json!({ "id": "outer:t9", "terminal": "term-1" }));
        assert_eq!(
            translator.updates(&made),
            vec![
                json!({"sessionUpdate":"tool_call_update","toolCallId":"outer:t9",
                "content":[{"type":"terminal","terminalId":"term-1"}]})
            ]
        );
        let done = tool(json!({ "id": "outer:t9", "state": "Done", "output": "exit code: 0\nhi" }));
        assert_eq!(
            translator.updates(&done),
            vec![
                json!({"sessionUpdate":"tool_call_update","toolCallId":"outer:t9",
                "status":"completed","content":[{"type":"terminal","terminalId":"term-1"}]})
            ]
        );
        let failed = tool(json!({ "id": "outer:t9", "state": "Failed", "output": "timed out" }));
        let [update] = translator.updates(&failed).try_into().unwrap();
        assert_eq!(update["content"][0]["type"], "terminal");
        assert_eq!(update["content"][1]["content"]["text"], "timed out");

        let own = tool(json!({
            "id": "t1", "title": "bash", "kind": "Execute", "state": "Running", "target": "pwd"
        }));
        translator.updates(&own);
        let [update] = translator
            .updates(&tool(json!({ "id": "t1", "terminal": "term-2" })))
            .try_into()
            .unwrap();
        assert_eq!(update["toolCallId"], "t1");
        assert_eq!(update["content"][0]["terminalId"], "term-2");
    }

    /// A permission to run a command, with one choice of each verdict.
    fn permission() -> Permission {
        Permission {
            ticket: 9,
            title: "Run ls".to_owned(),
            command: Some("ls".to_owned()),
            plan: None,
            choices: vec![
                Choice {
                    id: "allow".to_owned(),
                    name: "Allow".to_owned(),
                    verdict: Verdict::Allow,
                },
                Choice {
                    id: "always".to_owned(),
                    name: "Always".to_owned(),
                    verdict: Verdict::Always,
                },
                Choice {
                    id: "deny".to_owned(),
                    name: "Deny".to_owned(),
                    verdict: Verdict::Reject,
                },
            ],
        }
    }

    /// Choices map to option kinds by verdict, and a request with no open call describes a tool call of its own.
    #[test]
    fn a_permission_becomes_a_request_with_options() {
        let request = permission_request("s1", &permission(), None);
        assert_eq!(request["sessionId"], "s1");
        assert_eq!(request["toolCall"]["toolCallId"], "permission-9");
        assert_eq!(request["toolCall"]["kind"], "execute");
        let kinds: Vec<&str> = request["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|option| option["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["allow_once", "allow_always", "reject_once"]);
        assert_eq!(request["options"][2]["optionId"], "deny");
    }

    /// An approval is tied to the open call that runs its command, else to the latest open call, and a finished call is no longer a candidate; with one open, the request only updates it.
    #[test]
    fn an_approval_uses_the_id_of_an_open_call() {
        let mut translator = Translator::new(PathBuf::from("/w"));
        assert_eq!(translator.open_call(Some("ls")), None);
        for (id, command) in [("a", "ls"), ("b", "pwd"), ("c", "date")] {
            let started = tool(json!({
                "id": id, "title": "bash", "kind": "Execute",
                "state": "Running", "target": command
            }));
            translator.updates(&started);
        }
        assert_eq!(translator.open_call(Some("ls")), Some("a"));
        assert_eq!(translator.open_call(Some("unknown")), Some("c"));
        assert_eq!(translator.open_call(None), Some("c"));
        translator.updates(&tool(json!({ "id": "c", "state": "Done" })));
        assert_eq!(translator.open_call(None), Some("b"));
        translator.updates(&tool(json!({ "id": "a", "state": "Failed" })));
        translator.updates(&tool(json!({ "id": "b", "state": "Done" })));
        assert_eq!(translator.open_call(Some("ls")), None);
        let open = permission_request("s1", &permission(), Some("a"));
        assert_eq!(
            open["toolCall"],
            json!({ "toolCallId": "a", "status": "pending" })
        );
    }

    /// The selected option is chosen; a cancelled outcome, an error and an option not offered decline.
    #[test]
    fn the_clients_outcome_becomes_a_choice() {
        let chosen = |answer: Result<Value, RpcError>| match choose(&permission(), &answer) {
            Command::Choose { ticket, option, .. } => {
                assert_eq!(ticket, 9);
                option
            }
            other => panic!("{other:?}"),
        };
        let selected = json!({"outcome":{"outcome":"selected","optionId":"always"}});
        assert_eq!(chosen(Ok(selected)), Some("always".to_owned()));
        let other = json!({"outcome":{"outcome":"selected","optionId":"nope"}});
        assert_eq!(chosen(Ok(other)), None);
        let cancelled = json!({"outcome":{"outcome":"cancelled"}});
        assert_eq!(chosen(Ok(cancelled)), None);
        assert_eq!(chosen(Err(RpcError::internal("gone"))), None);
        assert_eq!(chosen(Ok(json!({}))), None);
    }

    /// Trust answers map to verdicts, and a cancelled request records nothing.
    #[test]
    fn trust_outcomes_become_verdicts() {
        let request = TrustRequest {
            ticket: 4,
            root: PathBuf::from("/p"),
            standing: Standing::Unknown,
            skipped: Vec::new(),
        };
        let params = trust_request("s1", &request);
        assert_eq!(params["options"][1]["kind"], "allow_always");
        let answer = |id: &str| {
            trust_answer(
                4,
                &Ok(json!({"outcome":{"outcome":"selected","optionId":id}})),
            )
        };
        assert_eq!(
            answer("allow"),
            Some(Command::Trust {
                ticket: 4,
                verdict: Verdict::Allow
            })
        );
        assert_eq!(
            answer("always"),
            Some(Command::Trust {
                ticket: 4,
                verdict: Verdict::Always
            })
        );
        assert_eq!(
            answer("reject"),
            Some(Command::Trust {
                ticket: 4,
                verdict: Verdict::Reject
            })
        );
        assert_eq!(answer("x"), None);
        assert_eq!(
            trust_answer(4, &Ok(json!({"outcome":{"outcome":"cancelled"}}))),
            None
        );
    }
}
