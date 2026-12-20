//! Streaming chat against any server that speaks the Chat Completions API.

use futures_util::StreamExt;
use omc_auth::Credentials;
use serde_json::{Value, json};

use crate::chat::{Blocks, parse_arguments};
use crate::{
    Message, Part, Provider, ProviderError, Reply, Request, Sink, Stop, Tokens, ToolCall, ToolSpec,
    sse,
};

/// Where a request goes and who it is sent as.
#[derive(Clone, Copy)]
pub(crate) struct Target<'a> {
    /// The login's credentials.
    pub credentials: &'a Credentials,
    /// The API address, without a trailing slash.
    pub base_url: &'a str,
    /// Headers sent on every request.
    pub headers: &'a [(&'a str, &'a str)],
    /// Whether earlier reasoning goes back as `reasoning_content`, as [`crate::Def::replay_reasoning`] says.
    pub replay_reasoning: bool,
}

/// Returns the API address for `provider`: the one assigned to the account when there is one, else the provider's own.
pub(crate) fn base_url(provider: Provider, credentials: &Credentials) -> String {
    credentials
        .base_url
        .clone()
        .unwrap_or_else(|| provider.def().base_url())
}

/// Adds the provider's headers, those kept with the login in their place where they share a name, and the bearer token to `request`.
pub(crate) fn authorized(
    request: reqwest::RequestBuilder,
    target: &Target<'_>,
) -> reqwest::RequestBuilder {
    let mut request = request;
    let own = &target.credentials.headers;
    for (name, value) in target.headers {
        if !own.iter().any(|(kept, _)| kept.eq_ignore_ascii_case(name)) {
            request = request.header(*name, *value);
        }
    }
    for (name, value) in own {
        request = request.header(name.as_str(), value.as_str());
    }
    if target.credentials.access.is_empty() {
        return request;
    }
    request.bearer_auth(&target.credentials.access)
}

/// Words in a model id that mark a model which cannot hold a conversation, such as one for embeddings, speech or images.
const NOT_FOR_CHAT: &[&str] = &[
    "embed",
    "whisper",
    "tts",
    "transcribe",
    "moderation",
    "rerank",
    "dall-e",
    "image",
    "realtime",
    "veo",
];

/// Kinds a model list entry may declare for a model that does not chat.
const OTHER_KINDS: &[&str] = &[
    "embedding",
    "embeddings",
    "image",
    "audio",
    "video",
    "moderation",
    "rerank",
    "transcribe",
];

/// Picks the model ids out of a model list response, dropping entries the server marks as not for chat and ids that name a model of another kind.
///
/// The list is the `data` array of the usual response, or the response itself when
/// a server sends a bare array; the `models/` prefix some servers put on ids is
/// dropped, since they take the id without it.
pub(crate) fn model_ids(list: &Value) -> Vec<String> {
    list.get("data")
        .unwrap_or(list)
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| {
            let chat = ["/capabilities/type", "/type"].iter().all(|pointer| {
                entry
                    .pointer(pointer)
                    .and_then(Value::as_str)
                    .is_none_or(|kind| !OTHER_KINDS.contains(&kind))
            });
            let picked = entry
                .get("model_picker_enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            chat && picked
        })
        .filter_map(|entry| entry.get("id").and_then(Value::as_str))
        .map(|id| id.strip_prefix("models/").unwrap_or(id))
        .filter(|id| {
            let lower = id.to_ascii_lowercase();
            !NOT_FOR_CHAT.iter().any(|word| lower.contains(word))
        })
        .map(str::to_string)
        .collect()
}

/// Lists the model ids the server offers, in the order it gives them.
///
/// # Errors
///
/// Returns [`ProviderError`] on network failure or a non-success status.
pub(crate) async fn list_models(target: Target<'_>) -> Result<Vec<String>, ProviderError> {
    let request = reqwest::Client::new().get(format!("{}/models", target.base_url));
    let response = authorized(request, &target).send().await?;
    if !response.status().is_success() {
        return Err(ProviderError::from_response(response).await);
    }
    Ok(model_ids(&response.json().await?))
}

/// The provider data a tool call carried beside its id, name and arguments, such as
/// Gemini's thought signature, kept in a reply's `opaque` blocks under the call's id.
fn call_extra<'a>(reply: &'a Reply, call_id: &str) -> Option<&'a Value> {
    reply
        .opaque
        .iter()
        .find(|block| block.get("tool_call_id").and_then(Value::as_str) == Some(call_id))
        .and_then(|block| block.get("extra_content"))
}

/// Converts the conversation into the `messages` array, system prompt first.
///
/// When `replay_reasoning` is set, an assistant message carries the reasoning that
/// came with it as `reasoning_content`. A tool call carries back the extra
/// content the server gave it.
///
/// A compaction is left out: the agent gives the model its summary as a user message in its place. So is a pruning, which the agent applies to the tool results it gives.
pub(crate) fn messages_json(
    system: &str,
    messages: &[Message],
    replay_reasoning: bool,
) -> Vec<Value> {
    let mut out = vec![json!({"role": "system", "content": system})];
    for message in messages {
        match message {
            Message::User(text) => out.push(json!({"role": "user", "content": text})),
            Message::Audio(audio) if !audio.is_empty() => {
                let parts: Vec<Value> = audio
                    .iter()
                    .map(|clip| json!({ "type": "input_audio", "input_audio": { "data": clip.data, "format": clip.format() } }))
                    .collect();
                out.push(json!({ "role": "user", "content": parts }));
            }
            Message::Images(images) if !images.is_empty() => {
                let parts: Vec<Value> = images
                    .iter()
                    .map(|image| json!({ "type": "image_url", "image_url": { "url": image.data_url() } }))
                    .collect();
                out.push(json!({ "role": "user", "content": parts }));
            }
            Message::Assistant(reply) => {
                let calls: Vec<Value> = reply
                    .tool_calls
                    .iter()
                    .map(|call| {
                        let arguments = match &call.arguments {
                            Value::String(raw) => raw.clone(),
                            other => other.to_string(),
                        };
                        let mut entry = json!({
                            "id": call.id,
                            "type": "function",
                            "function": {"name": call.name, "arguments": arguments},
                        });
                        if let Some(extra) = call_extra(reply, &call.id) {
                            entry["extra_content"] = extra.clone();
                        }
                        entry
                    })
                    .collect();
                let content = if reply.text.is_empty() {
                    Value::Null
                } else {
                    Value::String(reply.text.clone())
                };
                let mut entry = json!({"role": "assistant", "content": content});
                if !calls.is_empty() {
                    entry["tool_calls"] = Value::Array(calls);
                }
                if replay_reasoning && !reply.thinking.is_empty() {
                    entry["reasoning_content"] = Value::String(reply.thinking.clone());
                }
                out.push(entry);
            }
            Message::ToolResults(results) => {
                for result in results {
                    out.push(json!({
                        "role": "tool",
                        "tool_call_id": result.call_id,
                        "content": result.text,
                    }));
                }
                out.extend(result_images(results));
            }
            Message::Compaction(_)
            | Message::Pruning(_)
            | Message::Images(_)
            | Message::Audio(_) => {}
        }
    }
    out
}

/// A user message carrying the images `results` returned, when any did.
///
/// Tool messages take only text on this wire, so the images follow the tool
/// messages of the batch in one user message, each after a line naming the
/// call it came from.
fn result_images(results: &[crate::ToolResult]) -> Option<Value> {
    let parts: Vec<Value> = results
        .iter()
        .filter(|result| !result.images.is_empty())
        .flat_map(|result| {
            let label = json!({
                "type": "text",
                "text": format!("Images returned by the {} call {}:", result.name, result.call_id),
            });
            let images = result.images.iter().map(
                |image| json!({ "type": "image_url", "image_url": { "url": image.data_url() } }),
            );
            std::iter::once(label).chain(images)
        })
        .collect();
    (!parts.is_empty()).then(|| json!({ "role": "user", "content": parts }))
}

/// Converts the tool specs into the `tools` array.
pub(crate) fn tools_json(tools: &[ToolSpec]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "function": {
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.schema,
                },
            })
        })
        .collect()
}

/// Builds the request body for `model`, with earlier reasoning sent back when `replay_reasoning` is set.
pub(crate) fn build_body(model: &str, request: &Request<'_>, replay_reasoning: bool) -> Value {
    let mut body = json!({
        "model": model,
        "stream": true,
        "stream_options": {"include_usage": true},
        "messages": messages_json(request.system, request.messages, replay_reasoning),
    });
    if !request.tools.is_empty() {
        body["tools"] = Value::Array(tools_json(request.tools));
    }
    body
}

/// Says who started the request: the user, or the agent continuing after tool results.
pub(crate) fn initiator(messages: &[Message]) -> &'static str {
    match messages.last() {
        Some(Message::ToolResults(_)) => "agent",
        _ => "user",
    }
}

/// Reads the token counts out of a `usage` object.
pub(crate) fn tokens_from(usage: &Value) -> Option<Tokens> {
    let count = |pointer: &str| usage.pointer(pointer).and_then(Value::as_u64);
    let prompt = count("/prompt_tokens")?;
    let cached = count("/prompt_tokens_details/cached_tokens").unwrap_or(0);
    Some(Tokens {
        input: prompt.saturating_sub(cached),
        output: count("/completion_tokens").unwrap_or(0),
        cache_read: cached,
        cache_write: 0,
    })
}

/// A tool call being assembled from streamed fragments.
#[derive(Default)]
struct PartialCall {
    /// The call id, sent with the first fragment.
    id: String,
    /// The tool name, sent with the first fragment.
    name: String,
    /// The argument text so far.
    arguments: String,
    /// Provider data sent beside the call, such as a thought signature, to be sent back with it.
    extra: Option<Value>,
}

/// Collects the chunks of one streamed response.
#[derive(Default)]
pub(crate) struct Accumulator {
    /// Answer text so far.
    text: String,
    /// Reasoning text so far.
    thinking: String,
    /// Tool calls by the index the server gave them.
    calls: Vec<PartialCall>,
    /// Usage, when the server reported it.
    tokens: Option<Tokens>,
    /// The block chunks go to now.
    blocks: Blocks,
    /// Why the server said the answer ended, when it said.
    finish_reason: Option<String>,
    /// Whether the stream reached its `[DONE]` line.
    done: bool,
}

impl Accumulator {
    /// Handles one event's `data`, forwarding chunks to `sink`.
    ///
    /// Returns true once the response has ended.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError::Stream`] when the server reports an error in the stream.
    pub(crate) fn feed(&mut self, data: &str, sink: &mut dyn Sink) -> Result<bool, ProviderError> {
        if data.trim() == "[DONE]" {
            self.done = true;
            return Ok(true);
        }
        let Ok(chunk) = serde_json::from_str::<Value>(data) else {
            return Ok(false);
        };
        if let Some(error) = chunk.get("error") {
            let message = error
                .get("message")
                .and_then(Value::as_str)
                .map_or_else(|| error.to_string(), str::to_string);
            return Err(ProviderError::Stream(message));
        }
        if let Some(usage) = chunk.get("usage").filter(|usage| !usage.is_null()) {
            self.tokens = tokens_from(usage);
        }
        if let Some(reason) = chunk
            .pointer("/choices/0/finish_reason")
            .and_then(Value::as_str)
        {
            self.finish_reason = Some(reason.to_owned());
        }
        let Some(delta) = chunk.pointer("/choices/0/delta") else {
            return Ok(false);
        };
        let reasoning = ["reasoning_content", "reasoning"].iter().find_map(|key| {
            delta
                .get(key)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
        });
        if let Some(text) = reasoning
            && self.blocks.send(sink, Part::Thinking, 0, text)
        {
            self.thinking.push_str(text);
        }
        for (part, text) in content_pieces(delta.get("content")) {
            if self.blocks.send(sink, part, 0, text) {
                match part {
                    Part::Thinking => self.thinking.push_str(text),
                    Part::Text => self.text.push_str(text),
                }
            }
        }
        for fragment in delta
            .get("tool_calls")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            self.call_fragment(fragment);
        }
        Ok(false)
    }

    /// Adds one streamed tool-call fragment to the call it belongs to.
    fn call_fragment(&mut self, fragment: &Value) {
        let index = fragment.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
        if self.calls.len() <= index {
            self.calls.resize_with(index + 1, PartialCall::default);
        }
        let call = &mut self.calls[index];
        if let Some(id) = fragment.get("id").and_then(Value::as_str) {
            call.id = id.to_string();
        }
        if let Some(name) = fragment.pointer("/function/name").and_then(Value::as_str) {
            call.name.push_str(name);
        }
        if let Some(arguments) = fragment
            .pointer("/function/arguments")
            .and_then(Value::as_str)
        {
            call.arguments.push_str(arguments);
        }
        if let Some(extra) = fragment
            .get("extra_content")
            .filter(|extra| !extra.is_null())
        {
            call.extra = Some(extra.clone());
        }
    }

    /// Ends the stream and returns the reply it described.
    ///
    /// # Errors
    ///
    /// Returns [`ProviderError::Stream`] when the server says its content
    /// filter cut the answer, which would otherwise pass for a short or empty
    /// answer, and [`ProviderError::Unfinished`] when the stream ended with
    /// neither a reason for the end nor its `[DONE]` line.
    pub(crate) fn finish(self) -> Result<Reply, ProviderError> {
        if self.finish_reason.as_deref() == Some("content_filter") {
            return Err(ProviderError::Stream(
                "the provider's content filter stopped the answer".to_owned(),
            ));
        }
        if !self.done && self.finish_reason.is_none() {
            return Err(ProviderError::Unfinished);
        }
        Ok(self.reply())
    }

    /// The reply the chunks so far describe.
    fn reply(self) -> Reply {
        let stop = match self.finish_reason.as_deref() {
            Some("length") => Stop::Length,
            _ => Stop::Finished,
        };
        let mut opaque = Vec::new();
        let tool_calls = self
            .calls
            .into_iter()
            .filter(|call| !call.name.is_empty())
            .enumerate()
            .map(|(position, call)| {
                let id = if call.id.is_empty() {
                    format!("call_{position}")
                } else {
                    call.id
                };
                if let Some(extra) = call.extra {
                    opaque.push(json!({"tool_call_id": id, "extra_content": extra}));
                }
                ToolCall {
                    id,
                    name: call.name,
                    arguments: parse_arguments(&call.arguments),
                }
            })
            .collect();
        Reply {
            text: self.text,
            thinking: self.thinking,
            tool_calls,
            tokens: self.tokens,
            opaque,
            stop,
        }
    }
}

/// The pieces of a streamed `content` value, each with the block it belongs to.
///
/// Most servers send a string, which is answer text. Mistral's reasoning models send
/// a list of chunks instead: `text` chunks of answer and `thinking` chunks whose
/// own `thinking` list holds the reasoning text.
fn content_pieces(content: Option<&Value>) -> Vec<(Part, &str)> {
    match content {
        Some(Value::String(text)) => vec![(Part::Text, text.as_str())],
        Some(Value::Array(chunks)) => chunks
            .iter()
            .flat_map(|chunk| match chunk.get("type").and_then(Value::as_str) {
                Some("text") => chunk
                    .get("text")
                    .and_then(Value::as_str)
                    .map(|text| (Part::Text, text))
                    .into_iter()
                    .collect::<Vec<_>>(),
                Some("thinking") => chunk
                    .get("thinking")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|inner| inner.get("text").and_then(Value::as_str))
                    .map(|text| (Part::Thinking, text))
                    .collect(),
                _ => Vec::new(),
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Sends the conversation to `target` using `model` and returns the reply,
/// streaming text and reasoning chunks to `sink`.
///
/// # Errors
///
/// Returns [`ProviderError`] on network failure, a non-success status or an
/// error inside the stream.
pub(crate) async fn complete(
    target: Target<'_>,
    model: &str,
    request: Request<'_>,
    sink: &mut dyn Sink,
) -> Result<Reply, ProviderError> {
    let body = build_body(model, &request, target.replay_reasoning);
    let response = authorized(
        reqwest::Client::new().post(format!("{}/chat/completions", target.base_url)),
        &target,
    )
    .header("accept", "text/event-stream")
    .header("X-Initiator", initiator(request.messages))
    .json(&body)
    .send()
    .await?;
    let mut events = sse::events(response).await?;
    let mut accumulator = Accumulator::default();
    while let Some(event) = events.next().await {
        if accumulator.feed(&event?.data, sink)? {
            break;
        }
    }
    accumulator.finish()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ToolResult;

    /// A sink that records what it is given.
    #[derive(Default)]
    struct Recorder {
        /// Text chunks received.
        text: Vec<String>,
        /// Thinking chunks received.
        thinking: Vec<String>,
        /// The kinds of the blocks started, in order.
        starts: Vec<Part>,
    }

    impl Sink for Recorder {
        /// Records the start of a block.
        fn start(&mut self, part: Part) {
            self.starts.push(part);
        }

        /// Records a text chunk.
        fn text(&mut self, chunk: &str) {
            self.text.push(chunk.to_string());
        }

        /// Records a thinking chunk.
        fn thinking(&mut self, chunk: &str) {
            self.thinking.push(chunk.to_string());
        }
    }

    /// Tool calls and their results become assistant `tool_calls` and `tool` messages.
    #[test]
    fn translates_tool_turns() {
        let messages = [
            Message::User("go".into()),
            Message::Assistant(Reply {
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "read".into(),
                    arguments: json!({"path": "a"}),
                }],
                ..Reply::default()
            }),
            Message::ToolResults(vec![ToolResult {
                call_id: "c1".into(),
                name: "read".into(),
                text: "data".into(),
                is_error: false,
                images: Vec::new(),
            }]),
        ];
        let out = messages_json("sys", &messages, false);
        assert_eq!(out[0]["role"], "system");
        assert_eq!(out[2]["content"], Value::Null);
        assert_eq!(
            out[2]["tool_calls"][0]["function"]["arguments"],
            "{\"path\":\"a\"}"
        );
        assert_eq!(out[3]["role"], "tool");
        assert_eq!(out[3]["tool_call_id"], "c1");
        assert_eq!(initiator(&messages), "agent");
        assert_eq!(initiator(&messages[..1]), "user");
    }

    /// A tool result that carries one PNG image.
    fn pictured() -> ToolResult {
        ToolResult {
            call_id: "c1".into(),
            name: "read".into(),
            text: "[image]".into(),
            is_error: false,
            images: vec![crate::Image {
                media_type: "image/png".into(),
                data: "AAAA".into(),
            }],
        }
    }

    /// Images follow the tool messages in one user message, since tool messages take only text.
    #[test]
    fn sends_tool_result_images_in_a_user_message() {
        let out = messages_json("sys", &[Message::ToolResults(vec![pictured()])], false);
        assert_eq!(out[1]["role"], "tool");
        assert_eq!(out[1]["content"], "[image]");
        assert_eq!(out[2]["role"], "user");
        assert_eq!(out[2]["content"][0]["type"], "text");
        assert_eq!(out[2]["content"][1]["type"], "image_url");
        assert_eq!(
            out[2]["content"][1]["image_url"]["url"],
            "data:image/png;base64,AAAA"
        );
        let plain = messages_json("sys", &[Message::ToolResults(Vec::new())], false);
        assert_eq!(plain.len(), 1);
    }

    /// An empty reasoning field gives way to a later one that holds the text, and empty content is not streamed.
    #[test]
    fn skips_empty_reasoning_and_content() {
        let mut accumulator = Accumulator::default();
        let mut sink = Recorder::default();
        let chunk = json!({"choices": [{"delta": {
            "content": "", "reasoning_content": "", "reasoning": "hm"
        }}]});
        accumulator.feed(&chunk.to_string(), &mut sink).unwrap();
        assert_eq!(sink.thinking, ["hm"]);
        assert!(sink.text.is_empty());
        assert_eq!(sink.starts, [Part::Thinking]);
    }

    /// Reasoning streamed beside empty content stays one thinking block, and the answer that follows starts a text block.
    #[test]
    fn reasoning_beside_empty_content_is_one_block() {
        let mut accumulator = Accumulator::default();
        let mut sink = Recorder::default();
        let chunks = [
            json!({"choices": [{"delta": {"content": "", "reasoning": "The"}}]}),
            json!({"choices": [{"delta": {"content": "", "reasoning": " user"}}]}),
            json!({"choices": [{"delta": {"content": "Hey!", "reasoning": ""}}]}),
        ];
        for chunk in &chunks {
            accumulator.feed(&chunk.to_string(), &mut sink).unwrap();
        }
        assert_eq!(sink.starts, [Part::Thinking, Part::Text]);
        assert_eq!(sink.thinking, ["The", " user"]);
        assert_eq!(sink.text, ["Hey!"]);
    }

    /// Streamed text, reasoning, split tool-call fragments and usage are assembled.
    #[test]
    fn assembles_a_stream() {
        let mut accumulator = Accumulator::default();
        let mut sink = Recorder::default();
        let chunks = [
            json!({"choices": [{"delta": {"reasoning": "hm"}}]}),
            json!({"choices": [{"delta": {"content": "hi"}}]}),
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "id": "c1", "function": {"name": "read", "arguments": "{\"pa"}}
            ]}}]}),
            json!({"choices": [{"delta": {"tool_calls": [
                {"index": 0, "function": {"arguments": "th\":\"a\"}"}}
            ]}}]}),
            json!({"choices": [], "usage": {
                "prompt_tokens": 10, "completion_tokens": 4,
                "prompt_tokens_details": {"cached_tokens": 6}
            }}),
        ];
        for chunk in &chunks {
            assert!(!accumulator.feed(&chunk.to_string(), &mut sink).unwrap());
        }
        assert!(accumulator.feed("[DONE]", &mut sink).unwrap());
        let reply = accumulator.finish().unwrap();
        assert_eq!(reply.text, "hi");
        assert_eq!(reply.thinking, "hm");
        assert_eq!(sink.starts, [Part::Thinking, Part::Text]);
        assert_eq!(reply.tool_calls[0].arguments, json!({"path": "a"}));
        assert_eq!(
            reply.tokens,
            Some(Tokens {
                input: 4,
                output: 4,
                cache_read: 6,
                cache_write: 0
            })
        );
    }

    /// An answer the provider's content filter cut is an error, not an empty answer.
    #[test]
    fn content_filter_is_an_error() {
        let mut accumulator = Accumulator::default();
        let mut sink = Recorder::default();
        let chunk = json!({"choices": [{"delta": {}, "finish_reason": "content_filter"}]});
        assert!(!accumulator.feed(&chunk.to_string(), &mut sink).unwrap());
        let error = accumulator.finish().unwrap_err();
        assert!(error.to_string().contains("content filter"), "{error}");
        let mut plain = Accumulator::default();
        let chunk = json!({"choices": [{"delta": {"content": "ok"}, "finish_reason": "stop"}]});
        plain.feed(&chunk.to_string(), &mut sink).unwrap();
        assert_eq!(plain.finish().unwrap().text, "ok");
    }

    /// An answer cut by the output limit says so, and a stream that ends without saying why is unfinished.
    #[test]
    fn length_stops_and_unfinished_streams_are_told_apart() {
        let mut sink = Recorder::default();
        let mut cut = Accumulator::default();
        let chunk = json!({"choices": [{"delta": {"content": "hal"}, "finish_reason": "length"}]});
        cut.feed(&chunk.to_string(), &mut sink).unwrap();
        assert_eq!(cut.finish().unwrap().stop, Stop::Length);
        let mut dropped = Accumulator::default();
        let chunk = json!({"choices": [{"delta": {"content": "hal"}}]});
        dropped.feed(&chunk.to_string(), &mut sink).unwrap();
        let error = dropped.finish().unwrap_err();
        assert!(matches!(error, ProviderError::Unfinished), "{error}");
    }

    /// An error object inside the stream is reported.
    #[test]
    fn stream_errors_are_errors() {
        let mut accumulator = Accumulator::default();
        let mut sink = Recorder::default();
        let error = accumulator
            .feed(r#"{"error":{"message":"boom"}}"#, &mut sink)
            .unwrap_err();
        assert!(error.to_string().contains("boom"));
    }

    /// Serves `body` once on a local port and returns the address and the request text it received.
    fn serve_once(body: &'static str) -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut received = Vec::new();
            let mut buffer = [0u8; 4096];
            loop {
                let read = stream.read(&mut buffer).unwrap();
                received.extend_from_slice(&buffer[..read]);
                let text = String::from_utf8_lossy(&received).to_string();
                if let Some(split) = text.find("\r\n\r\n") {
                    let length = text
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length: ")
                                .map(str::to_string)
                        })
                        .and_then(|value| value.trim().parse::<usize>().ok())
                        .unwrap_or(0);
                    if received.len() >= split + 4 + length {
                        break;
                    }
                }
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(response.as_bytes()).unwrap();
            String::from_utf8_lossy(&received).to_string()
        });
        (address, handle)
    }

    /// A request goes to `/chat/completions` with the bearer token and provider headers, and the streamed reply comes back.
    #[tokio::test]
    async fn completes_over_http() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"hel\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\n",
            "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2}}\n\n",
            "data: [DONE]\n\n"
        );
        let (address, server) = serve_once(body);
        let credentials = Credentials::static_key("secret".to_string());
        let target = Target {
            credentials: &credentials,
            base_url: &address,
            headers: &[("Copilot-Integration-Id", "copilot-chat")],
            replay_reasoning: false,
        };
        let messages = [Message::User("hi".into())];
        let request = Request {
            system: "sys",
            messages: &messages,
            tools: &[],
            effort: None,
        };
        let mut sink = Recorder::default();
        let reply = complete(target, "m", request, &mut sink).await.unwrap();
        assert_eq!(reply.text, "hello");
        assert_eq!(sink.text, ["hel", "lo"]);
        assert_eq!(reply.tokens.map(|t| t.output), Some(2));
        let received = server.join().unwrap().to_ascii_lowercase();
        assert!(received.starts_with("post /chat/completions"));
        assert!(received.contains("authorization: bearer secret"));
        assert!(received.contains("copilot-integration-id: copilot-chat"));
        assert!(received.contains("x-initiator: user"));
    }

    /// Headers kept with a login take the place of the provider's own of the same name, in any case, and the provider's others still go.
    #[tokio::test]
    async fn login_headers_replace_the_providers() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let (address, server) = serve_once(body);
        let mut credentials = Credentials::static_key("token".to_string());
        credentials.headers = vec![
            ("user-agent".to_string(), "Client/2".to_string()),
            ("X-Device".to_string(), "d1".to_string()),
        ];
        let target = Target {
            credentials: &credentials,
            base_url: &address,
            headers: &[("User-Agent", "oh-my-crab/0"), ("X-Team", "t")],
            replay_reasoning: false,
        };
        let messages = [Message::User("hi".into())];
        let request = Request {
            system: "sys",
            messages: &messages,
            tools: &[],
            effort: None,
        };
        complete(target, "m", request, &mut Recorder::default())
            .await
            .unwrap();
        let received = server.join().unwrap().to_ascii_lowercase();
        assert!(received.contains("user-agent: client/2"), "{received}");
        assert!(!received.contains("oh-my-crab/0"), "{received}");
        assert!(received.contains("x-device: d1") && received.contains("x-team: t"));
    }

    /// Entries the server marks as not for chat or hidden from the picker are left out.
    #[test]
    fn model_list_keeps_chat_models() {
        let list = json!({"data": [
            {"id": "a", "capabilities": {"type": "chat"}},
            {"id": "embed", "capabilities": {"type": "embeddings"}},
            {"id": "hidden", "model_picker_enabled": false},
            {"id": "plain"},
        ]});
        assert_eq!(model_ids(&list), ["a", "plain"]);
    }

    /// A bare array is a model list too, entries typed as another kind are left out, and the `models/` prefix is dropped.
    #[test]
    fn model_list_reads_other_shapes() {
        let bare = json!([
            {"id": "MiniMaxAI/MiniMax-M3", "type": "chat"},
            {"id": "flux", "type": "image"},
            {"id": "coder", "type": "code"},
            {"id": "plain"},
        ]);
        assert_eq!(model_ids(&bare), ["MiniMaxAI/MiniMax-M3", "coder", "plain"]);
        let prefixed = json!({"data": [
            {"id": "models/gemini-3.8-flash", "object": "model"},
            {"id": "models/gemini-embedding-2", "object": "model"},
            {"id": "whisper-large-v3"},
        ]});
        assert_eq!(model_ids(&prefixed), ["gemini-3.8-flash"]);
    }

    /// Reasoning goes back as `reasoning_content` only when the provider asks for it, and a tool call's extra content goes back with it.
    #[test]
    fn replays_reasoning_and_call_extras() {
        let messages = [
            Message::User("go".into()),
            Message::Assistant(Reply {
                thinking: "look first".into(),
                tool_calls: vec![ToolCall {
                    id: "c1".into(),
                    name: "read".into(),
                    arguments: json!({}),
                }],
                opaque: vec![json!({
                    "tool_call_id": "c1",
                    "extra_content": {"google": {"thought_signature": "sig"}}
                })],
                ..Reply::default()
            }),
        ];
        let replayed = messages_json("sys", &messages, true);
        assert_eq!(replayed[2]["reasoning_content"], "look first");
        assert_eq!(
            replayed[2]["tool_calls"][0]["extra_content"]["google"]["thought_signature"],
            "sig"
        );
        let plain = messages_json("sys", &messages, false);
        assert!(plain[2].get("reasoning_content").is_none());
    }

    /// A tool call's extra content is kept in the reply's opaque blocks under the call's id.
    #[test]
    fn keeps_call_extras() {
        let mut accumulator = Accumulator::default();
        let mut sink = Recorder::default();
        let chunk = json!({"choices": [{"delta": {"tool_calls": [{
            "index": 0, "id": "c1",
            "function": {"name": "read", "arguments": "{}"},
            "extra_content": {"google": {"thought_signature": "sig"}}
        }]}, "finish_reason": "tool_calls"}]});
        accumulator.feed(&chunk.to_string(), &mut sink).unwrap();
        let reply = accumulator.finish().unwrap();
        assert_eq!(reply.opaque[0]["tool_call_id"], "c1");
        assert_eq!(
            reply.opaque[0]["extra_content"]["google"]["thought_signature"],
            "sig"
        );
    }

    /// Content sent as a list of chunks gives its thinking and its text to the right blocks.
    #[test]
    fn reads_chunked_content() {
        let mut accumulator = Accumulator::default();
        let mut sink = Recorder::default();
        let chunks = [
            json!({"choices": [{"delta": {"content": [
                {"type": "thinking", "thinking": [{"type": "text", "text": "hmm"}]}
            ]}}]}),
            json!({"choices": [{"delta": {"content": [{"type": "text", "text": "done"}]},
                "finish_reason": "stop"}]}),
        ];
        for chunk in &chunks {
            accumulator.feed(&chunk.to_string(), &mut sink).unwrap();
        }
        let reply = accumulator.finish().unwrap();
        assert_eq!(reply.thinking, "hmm");
        assert_eq!(reply.text, "done");
        assert_eq!(sink.starts, [Part::Thinking, Part::Text]);
    }
    /// A WAV clip and an MP3 clip for the audio tests.
    fn clips() -> Vec<crate::Audio> {
        vec![
            crate::Audio {
                media_type: "audio/wav".into(),
                data: "UklGRg==".into(),
                path: "/a/one.wav".into(),
            },
            crate::Audio {
                media_type: "audio/mpeg".into(),
                data: "SUQz".into(),
                path: "/a/two.mp3".into(),
            },
        ]
    }

    /// Audio attached to a prompt is sent as `input_audio` parts with the format named wav or mp3, after the prompt's text.
    #[test]
    fn attached_audio_is_sent_as_input_audio_parts() {
        let messages = [Message::User("listen".into()), Message::Audio(clips())];
        let out = messages_json("sys", &messages, false);
        assert_eq!(out.len(), 3);
        assert_eq!(
            out[2]["content"],
            json!([
                { "type": "input_audio", "input_audio": { "data": "UklGRg==", "format": "wav" } },
                { "type": "input_audio", "input_audio": { "data": "SUQz", "format": "mp3" } },
            ])
        );
        let none = messages_json("sys", &[Message::Audio(Vec::new())], false);
        assert_eq!(none.len(), 1);
    }
}
