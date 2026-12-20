//! The questions the agent's `ask` tool puts to the reader, asked of an ACP client: as one elicitation form when the client takes forms, and otherwise as one permission request for each question.

use omc_wire::{Alternative, Question, Reply};
use serde_json::{Map, Value, json};

use super::connection::{Answer, Peer};
use super::rpc::RpcError;
use super::updates::selected;

/// The id of the option of a question asked as a permission request that leaves the question unanswered.
const SKIP: &str = "skip";

/// How the questions are put to the client.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Way {
    /// All of them in one `elicitation/create` form, which the client says it takes.
    Form,
    /// One `session/request_permission` for each, in order, the alternatives being options.
    Permissions,
}

/// Asks the client the `questions` of a form the agent made, for the session `session`, tied to the tool call `call` when one is open, and gives the replies in the order of the questions: the choices, and for a form the text typed in place of them. Nothing when the client declines, cancels or fails to answer, which abandons the whole form.
///
/// A question the reader leaves unanswered has an empty [`Reply`], which the agent reads as not answered.
pub(super) async fn ask<P: Peer>(
    peer: &P,
    session: &str,
    call: Option<&str>,
    questions: &[Question],
    way: Way,
) -> Option<Vec<Reply>> {
    match way {
        Way::Form => {
            let params = form_request(session, call, questions);
            let answer = peer.ask("elicitation/create", params).await;
            replies_of_form(questions, &answer)
        }
        Way::Permissions => {
            let mut replies = Vec::with_capacity(questions.len());
            for (at, question) in questions.iter().enumerate() {
                if question.alternatives.is_empty() {
                    replies.push(Reply::default());
                    continue;
                }
                let params = permission_request(session, call, questions.len(), at, question);
                let answer = peer.ask("session/request_permission", params).await;
                replies.push(reply_of_permission(question, &answer)?);
            }
            Some(replies)
        }
    }
}

/// The text of a question's alternatives, one to a line, each with what it means when the agent said.
fn described(alternatives: &[Alternative]) -> String {
    alternatives
        .iter()
        .map(|alternative| {
            if alternative.description.is_empty() {
                format!("- {}", alternative.label)
            } else {
                format!("- {}: {}", alternative.label, alternative.description)
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The titled choice an alternative is in a form: its label as the value and the title, and its description when it has one.
fn choice(alternative: &Alternative) -> Value {
    let mut choice = Map::new();
    choice.insert("const".to_owned(), json!(alternative.label));
    choice.insert("title".to_owned(), json!(alternative.label));
    if !alternative.description.is_empty() {
        choice.insert("description".to_owned(), json!(alternative.description));
    }
    Value::Object(choice)
}

/// The name of the property of a form that holds the choices of the question `at`, counting from zero.
fn choice_key(at: usize) -> String {
    format!("q{}", at + 1)
}

/// The name of the property of a form that holds the text typed in for the question `at`.
fn other_key(at: usize) -> String {
    format!("q{}_other", at + 1)
}

/// The parameters of the `elicitation/create` that puts all of `questions` to the client as a form: each question a property that is a single choice, or for one that allows several an array of choices, followed by a text property for what the reader would rather say, none of them required since a question may be left unanswered. The header of a question is its title and its words the description; what the agent pictured in a mockup cannot be shown in a form and is left out.
fn form_request(session: &str, call: Option<&str>, questions: &[Question]) -> Value {
    let mut properties = Map::new();
    for (at, question) in questions.iter().enumerate() {
        let title = if question.header.is_empty() {
            question.text.as_str()
        } else {
            question.header.as_str()
        };
        let choices: Vec<Value> = question.alternatives.iter().map(choice).collect();
        let property = match (choices.is_empty(), question.multiple) {
            (true, _) => json!({ "type": "string", "title": title, "description": question.text }),
            (false, false) => json!({
                "type": "string", "title": title, "description": question.text, "oneOf": choices
            }),
            (false, true) => json!({
                "type": "array", "title": title, "description": question.text,
                "items": { "anyOf": choices }
            }),
        };
        if question.alternatives.is_empty() {
            properties.insert(other_key(at), property);
            continue;
        }
        properties.insert(choice_key(at), property);
        properties.insert(
            other_key(at),
            json!({
                "type": "string",
                "title": "Other",
                "description": format!("Your own answer to: {}", question.text),
            }),
        );
    }
    let message = match questions {
        [only] => only.text.clone(),
        many => format!("The agent has {} questions for you.", many.len()),
    };
    let mut params = json!({
        "sessionId": session,
        "mode": "form",
        "message": message,
        "requestedSchema": { "type": "object", "properties": properties },
    });
    if let Some(call) = call {
        params["toolCallId"] = json!(call);
    }
    params
}

/// The replies an answer to the form of `questions` holds: its content read question by question, a value that is not one of the alternatives, or is of the wrong type, counting as no answer; nothing when the client declined, cancelled, failed, or answered in a way this does not know.
fn replies_of_form(questions: &[Question], answer: &Answer) -> Option<Vec<Reply>> {
    let result = answer.as_ref().ok()?;
    if result.get("action")?.as_str()? != "accept" {
        return None;
    }
    let content = result.get("content").filter(|content| content.is_object());
    let known = |question: &Question, label: &str| {
        question
            .alternatives
            .iter()
            .any(|alternative| alternative.label == label)
    };
    Some(
        questions
            .iter()
            .enumerate()
            .map(|(at, question)| {
                let given = content.and_then(|content| content.get(choice_key(at)));
                let picks = match given {
                    Some(Value::String(label)) if known(question, label) => vec![label.clone()],
                    Some(Value::Array(labels)) if question.multiple => labels
                        .iter()
                        .filter_map(Value::as_str)
                        .filter(|label| known(question, label))
                        .map(str::to_owned)
                        .collect(),
                    _ => Vec::new(),
                };
                let other = content
                    .and_then(|content| content.get(other_key(at)))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                Reply { picks, other }
            })
            .collect(),
    )
}

/// The parameters of the `session/request_permission` that puts the question `at` of `count` to the client: the question as the title, the alternatives as options that each allow once, since a choice among them is neutral and allowing is what picking one amounts to, and one more option, to reject once, that skips the question. The tool call it concerns, the open `ask` call when there is one, carries the header and what each alternative means, so that the reader sees it beside the options. A question that allows several answers says that only one can be given this way.
fn permission_request(
    session: &str,
    call: Option<&str>,
    count: usize,
    at: usize,
    question: &Question,
) -> Value {
    let mut text = String::new();
    if !question.header.is_empty() {
        text.push_str(&format!("{} ", question.header));
    }
    text.push_str(&format!("(question {} of {count})\n\n", at + 1));
    text.push_str(&described(&question.alternatives));
    if question.multiple {
        text.push_str("\n\nSeveral answers could be given; this asks for one.");
    }
    let tool_call = json!({
        "toolCallId": call.map_or_else(|| format!("question-{}", at + 1), str::to_owned),
        "title": question.text,
        "status": "pending",
        "content": [{ "type": "content", "content": { "type": "text", "text": text } }],
    });
    let mut options: Vec<Value> = question
        .alternatives
        .iter()
        .enumerate()
        .map(|(index, alternative)| {
            json!({
                "optionId": format!("alt-{index}"),
                "name": alternative.label,
                "kind": "allow_once",
            })
        })
        .collect();
    options.push(json!({ "optionId": SKIP, "name": "Skip this question", "kind": "reject_once" }));
    json!({ "sessionId": session, "toolCall": tool_call, "options": options })
}

/// The reply the client's answer to the request for `question` holds: the alternative it selected, none for a skip; nothing when it was cancelled, failed or selected an option that was not offered, which abandons the form.
fn reply_of_permission(question: &Question, answer: &Result<Value, RpcError>) -> Option<Reply> {
    let option = selected(answer)?;
    if option == SKIP {
        return Some(Reply::default());
    }
    let index: usize = option.strip_prefix("alt-")?.parse().ok()?;
    let alternative = question.alternatives.get(index)?;
    Some(Reply {
        picks: vec![alternative.label.clone()],
        other: String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// How a scripted client answers a request, by its method and parameters.
    type Script = Box<dyn Fn(&str, &Value) -> Answer + Send + Sync>;

    /// A client that answers by `answer` and remembers what it was asked.
    struct Fake {
        /// The requests it got, in order.
        log: Mutex<Vec<(String, Value)>>,
        /// How it answers a request.
        answer: Script,
    }

    impl Peer for Fake {
        /// Remembers the request and answers it.
        fn ask(&self, method: &str, params: Value) -> impl Future<Output = Answer> + Send {
            let answer = (self.answer)(method, &params);
            self.log.lock().unwrap().push((method.to_owned(), params));
            async move { answer }
        }
    }

    /// A client that answers by `answer`.
    fn client(answer: impl Fn(&str, &Value) -> Answer + Send + Sync + 'static) -> Arc<Fake> {
        Arc::new(Fake {
            log: Mutex::new(Vec::new()),
            answer: Box::new(answer),
        })
    }

    /// An alternative with the label and description given.
    fn alternative(label: &str, description: &str) -> Alternative {
        Alternative {
            label: label.to_owned(),
            description: description.to_owned(),
            mockup: None,
        }
    }

    /// Two questions: a single choice with a header and descriptions, and one that allows several.
    fn questions() -> Vec<Question> {
        vec![
            Question {
                header: "Colour".to_owned(),
                text: "Which colour?".to_owned(),
                multiple: false,
                alternatives: vec![alternative("red", "warm"), alternative("blue", "")],
            },
            Question {
                header: String::new(),
                text: "Which sizes?".to_owned(),
                multiple: true,
                alternatives: vec![
                    alternative("S", ""),
                    alternative("M", ""),
                    alternative("L", ""),
                ],
            },
        ]
    }

    /// The option a scripted client selects.
    fn picked(option: &str) -> Answer {
        Ok(json!({"outcome":{"outcome":"selected","optionId":option}}))
    }

    /// Every question of a form is a property, with the header as its title, a choice for each alternative and a place for text, and the message names the question when there is one.
    #[test]
    fn a_form_holds_every_question() {
        let params = form_request("s1", Some("call-1"), &questions());
        assert_eq!(params["sessionId"], "s1");
        assert_eq!(params["toolCallId"], "call-1");
        assert_eq!(params["mode"], "form");
        assert_eq!(params["message"], "The agent has 2 questions for you.");
        let properties = &params["requestedSchema"]["properties"];
        assert_eq!(
            properties["q1"],
            json!({"type":"string","title":"Colour","description":"Which colour?",
                "oneOf":[{"const":"red","title":"red","description":"warm"},{"const":"blue","title":"blue"}]})
        );
        assert_eq!(properties["q1_other"]["type"], "string");
        assert_eq!(properties["q2"]["type"], "array");
        assert_eq!(properties["q2"]["title"], "Which sizes?");
        assert_eq!(properties["q2"]["items"]["anyOf"][2]["const"], "L");
        assert!(params["requestedSchema"].get("required").is_none());
        let single = form_request("s1", None, &questions()[..1]);
        assert_eq!(single["message"], "Which colour?");
        assert!(single.get("toolCallId").is_none());
    }

    /// An accepted form gives its replies in the order of the questions, picks and text together; values that are not alternatives, and fields left out, are no answer.
    #[tokio::test]
    async fn an_accepted_form_is_read_in_order() {
        let peer = client(|_, _| {
            Ok(json!({"action":"accept","content":{
                "q1":"blue","q1_other":"  ","q2":["M","XL","S"],"q2_other":"or none"}}))
        });
        let replies = ask(&*peer, "s", None, &questions(), Way::Form)
            .await
            .unwrap();
        assert_eq!(
            replies,
            vec![
                Reply {
                    picks: vec!["blue".to_owned()],
                    other: "  ".to_owned()
                },
                Reply {
                    picks: vec!["M".to_owned(), "S".to_owned()],
                    other: "or none".to_owned()
                },
            ]
        );
        assert_eq!(peer.log.lock().unwrap().len(), 1);
        let partial = client(|_, _| Ok(json!({"action":"accept","content":{"q1":"green","q2":5}})));
        let replies = ask(&*partial, "s", None, &questions(), Way::Form)
            .await
            .unwrap();
        assert_eq!(replies, vec![Reply::default(), Reply::default()]);
        let bare = client(|_, _| Ok(json!({"action":"accept"})));
        let replies = ask(&*bare, "s", None, &questions(), Way::Form)
            .await
            .unwrap();
        assert_eq!(replies.len(), 2);
    }

    /// A declined or cancelled form, an error and an answer that is not one abandon the form.
    #[tokio::test]
    async fn a_form_that_is_not_accepted_is_abandoned() {
        for answer in [
            json!({"action":"decline"}),
            json!({"action":"cancel"}),
            json!({"action":"_other"}),
            json!({}),
        ] {
            let peer = client(move |_, _| Ok(answer.clone()));
            assert_eq!(ask(&*peer, "s", None, &questions(), Way::Form).await, None);
        }
        let failing = client(|_, _| Err(RpcError::new(-32602, "no forms")));
        assert_eq!(
            ask(&*failing, "s", None, &questions(), Way::Form).await,
            None
        );
    }

    /// Each question is a permission request of its own, in order, tied to the open call, with the question as the title, an allow option for each alternative, a skip option last, and the header and meanings in the call's content.
    #[tokio::test]
    async fn permissions_ask_one_question_at_a_time() {
        let peer = client(|_, params| {
            if params["toolCall"]["title"] == "Which colour?" {
                picked("alt-1")
            } else {
                picked("alt-2")
            }
        });
        let replies = ask(&*peer, "s1", Some("call-7"), &questions(), Way::Permissions)
            .await
            .unwrap();
        assert_eq!(
            replies,
            vec![
                Reply {
                    picks: vec!["blue".to_owned()],
                    other: String::new()
                },
                Reply {
                    picks: vec!["L".to_owned()],
                    other: String::new()
                },
            ]
        );
        let log = peer.log.lock().unwrap().clone();
        assert_eq!(log.len(), 2);
        let (method, first) = &log[0];
        assert_eq!(method, "session/request_permission");
        assert_eq!(first["sessionId"], "s1");
        assert_eq!(first["toolCall"]["toolCallId"], "call-7");
        assert_eq!(first["toolCall"]["status"], "pending");
        let text = first["toolCall"]["content"][0]["content"]["text"]
            .as_str()
            .unwrap();
        assert_eq!(text, "Colour (question 1 of 2)\n\n- red: warm\n- blue");
        let options = first["options"].as_array().unwrap();
        let kinds: Vec<&str> = options
            .iter()
            .map(|o| o["kind"].as_str().unwrap())
            .collect();
        assert_eq!(kinds, ["allow_once", "allow_once", "reject_once"]);
        assert_eq!(options[1]["name"], "blue");
        assert_eq!(options[2]["optionId"], "skip");
        let second = log[1].1["toolCall"]["content"][0]["content"]["text"]
            .as_str()
            .unwrap();
        assert!(second.starts_with("(question 2 of 2)"));
        assert!(second.ends_with("Several answers could be given; this asks for one."));
        let own = ask(
            &*client(|_, _| picked("skip")),
            "s",
            None,
            &questions()[..1],
            Way::Permissions,
        )
        .await
        .unwrap();
        assert_eq!(own, vec![Reply::default()]);
    }

    /// A skipped question is an empty reply and the form goes on, so that the answers come out in the order of the questions.
    #[tokio::test]
    async fn a_skipped_question_leaves_the_rest_to_be_asked() {
        let peer = client(|_, params| {
            if params["toolCall"]["title"] == "Which colour?" {
                picked("skip")
            } else {
                picked("alt-0")
            }
        });
        let replies = ask(&*peer, "s", None, &questions(), Way::Permissions)
            .await
            .unwrap();
        assert_eq!(
            replies,
            vec![
                Reply::default(),
                Reply {
                    picks: vec!["S".to_owned()],
                    other: String::new()
                }
            ]
        );
        assert_eq!(peer.log.lock().unwrap().len(), 2);
    }

    /// A cancelled outcome, an error or an option that was not offered in the middle of the form abandons all of it, and no more questions are asked.
    #[tokio::test]
    async fn cancelling_mid_form_abandons_it() {
        for second in [
            Ok(json!({"outcome":{"outcome":"cancelled"}})),
            Err(RpcError::internal("gone")),
            picked("alt-9"),
            picked("nonsense"),
        ] {
            let peer = client(move |_, params| {
                if params["toolCall"]["title"] == "Which colour?" {
                    picked("alt-0")
                } else {
                    second.clone()
                }
            });
            assert_eq!(
                ask(&*peer, "s", None, &questions(), Way::Permissions).await,
                None
            );
            assert_eq!(peer.log.lock().unwrap().len(), 2);
        }
        let cancelled = client(|_, _| Ok(json!({"outcome":{"outcome":"cancelled"}})));
        assert_eq!(
            ask(&*cancelled, "s", None, &questions(), Way::Permissions).await,
            None
        );
        assert_eq!(cancelled.log.lock().unwrap().len(), 1);
    }

    /// A question with nothing to choose from cannot be asked as a permission request and counts as not answered.
    #[tokio::test]
    async fn a_question_without_alternatives_is_not_asked_as_a_permission() {
        let free = vec![Question {
            header: String::new(),
            text: "Why?".to_owned(),
            multiple: false,
            alternatives: Vec::new(),
        }];
        let peer = client(|_, _| picked("skip"));
        let replies = ask(&*peer, "s", None, &free, Way::Permissions)
            .await
            .unwrap();
        assert_eq!(replies, vec![Reply::default()]);
        assert!(peer.log.lock().unwrap().is_empty());
        let form = form_request("s", None, &free);
        assert_eq!(
            form["requestedSchema"]["properties"]["q1_other"]["title"],
            "Why?"
        );
    }
}
