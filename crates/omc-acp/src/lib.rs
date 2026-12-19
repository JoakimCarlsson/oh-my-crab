//! `crab acp`: the harness as an agent of the Agent Client Protocol, spoken as JSON-RPC lines on standard input and output, so that editors that speak it can drive crab.

mod actor;
mod client;
mod config;
mod connection;
mod content;
mod inquiry;
mod rpc;
mod saved;
mod session;
mod updates;

use std::sync::Arc;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};

use client::Capabilities;
use connection::Connection;
use rpc::{Incoming, RpcError};
use session::{How, Reply, Sessions};

/// The version of ACP crab speaks.
const PROTOCOL_VERSION: u64 = 1;

/// What `crab acp` was asked to do, read from its arguments.
#[derive(Debug, Default, PartialEq)]
pub struct Acp {
    /// The provider to open conversations with; crab's default when not given.
    provider: Option<String>,
    /// The model to use; the provider's default when not given.
    model: Option<String>,
    /// Whether tools that change things run without asking the client.
    yolo: bool,
}

/// Reads the arguments that follow `acp`.
///
/// # Errors
///
/// Fails on an unknown option, a word that is not an option, or an option missing its value.
pub fn parse(arguments: impl IntoIterator<Item = String>) -> anyhow::Result<Acp> {
    let mut acp = Acp::default();
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        let mut value = |name: &str| {
            arguments
                .next()
                .ok_or_else(|| anyhow::anyhow!("{name} needs a value"))
        };
        match argument.as_str() {
            "--provider" => acp.provider = Some(value("--provider")?),
            "--model" => acp.model = Some(value("--model")?),
            "--yolo" => acp.yolo = true,
            other => return Err(anyhow::anyhow!("acp does not know {other}")),
        }
    }
    Ok(acp)
}

/// Runs `acp`: reads one JSON-RPC message per line from standard input and answers on standard output until standard input ends, then closes every session.
///
/// A request is handled on a task of its own, so that a prompt that runs for minutes never holds up a cancellation or another session.
///
/// # Errors
///
/// Fails when standard input cannot be read.
pub async fn run(acp: Acp) -> anyhow::Result<()> {
    let acp = Arc::new(acp);
    let connection = Arc::new(Connection::default());
    let sessions = Arc::new(Sessions::default());
    let mut input = BufReader::new(tokio::io::stdin());
    let mut line = Vec::new();
    loop {
        line.clear();
        if input.read_until(b'\n', &mut line).await? == 0 {
            break;
        }
        let text = String::from_utf8_lossy(&line);
        if text.trim().is_empty() {
            continue;
        }
        match rpc::parse(&text) {
            Err((id, error)) => connection.send(&rpc::response(&id, Err(error))),
            Ok(Incoming::Response { id, outcome }) => connection.resolve(&id, outcome),
            Ok(Incoming::Notification { method, params }) => {
                if method == "session/cancel" {
                    session::cancel(&sessions, &params);
                }
            }
            Ok(Incoming::Request { id, method, params }) => {
                let (acp, connection, sessions) =
                    (acp.clone(), connection.clone(), sessions.clone());
                tokio::spawn(async move {
                    let outcome = call(&acp, &connection, &sessions, &method, params).await;
                    match outcome {
                        Ok(reply) => {
                            connection.send(&rpc::response(&id, Ok(reply.result)));
                            session::announce(reply.announce);
                        }
                        Err(error) => connection.send(&rpc::response(&id, Err(error))),
                    }
                });
            }
        }
    }
    session::close_all(&sessions).await;
    Ok(())
}

/// Carries out the request `method` with `params`.
///
/// # Errors
///
/// Fails with [`rpc::METHOD_NOT_FOUND`] for a method crab does not have, and otherwise with what the method fails with.
async fn call(
    acp: &Acp,
    connection: &Arc<Connection>,
    sessions: &Arc<Sessions>,
    method: &str,
    params: Value,
) -> Result<Reply, RpcError> {
    let plain = |result: Value| Reply {
        result,
        announce: None,
    };
    match method {
        "initialize" => {
            let result = initialize(&params)?;
            connection.set_client(Capabilities::of(&params));
            Ok(plain(result))
        }
        "authenticate" => Err(RpcError::invalid_params(
            "crab offers no authentication methods; sign in with crab's own means, as docs/getting-started.md describes",
        )),
        "session/new" => session::start(acp, connection, sessions, params, How::New).await,
        "session/load" => session::start(acp, connection, sessions, params, How::Load).await,
        "session/resume" => session::start(acp, connection, sessions, params, How::Resume).await,
        "session/prompt" => session::prompt(sessions, params).await.map(plain),
        "session/set_config_option" | "session/set_mode" | "session/set_model" => {
            let boolean = connection.client().boolean;
            session::configure(sessions, &params, method, boolean)
                .await
                .map(plain)
        }
        "session/list" => tokio::task::spawn_blocking(move || saved::list(&params))
            .await
            .map_err(|error| RpcError::internal(error.to_string()))?
            .map(plain),
        "session/close" => session::close(sessions, &params).await.map(plain),
        "session/delete" => session::delete(sessions, &params).await.map(plain),
        other => Err(RpcError::new(
            rpc::METHOD_NOT_FOUND,
            format!("crab does not have the method {other}"),
        )),
    }
}

/// The result of `initialize`: the protocol version crab speaks, what it can do and who it is, with no authentication methods.
///
/// # Errors
///
/// Fails when `params` has no `protocolVersion` that is a whole number.
fn initialize(params: &Value) -> Result<Value, RpcError> {
    if params
        .get("protocolVersion")
        .and_then(Value::as_u64)
        .is_none()
    {
        return Err(RpcError::invalid_params(
            "protocolVersion is missing or not a whole number",
        ));
    }
    Ok(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "agentCapabilities": {
            "loadSession": true,
            "sessionCapabilities": { "list": {}, "resume": {}, "close": {}, "delete": {} },
            "promptCapabilities": { "image": true, "audio": true, "embeddedContext": true },
            "mcpCapabilities": { "http": true, "sse": true },
        },
        "agentInfo": { "name": "crab", "title": "crab", "version": env!("CARGO_PKG_VERSION") },
        "authMethods": [],
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Options are read, and anything else is refused.
    #[test]
    fn options_are_read() {
        let acp =
            parse(["--provider", "claude", "--model", "m", "--yolo"].map(String::from)).unwrap();
        assert_eq!(
            acp,
            Acp {
                provider: Some("claude".to_owned()),
                model: Some("m".to_owned()),
                yolo: true
            }
        );
        assert_eq!(parse(Vec::new()).unwrap(), Acp::default());
        assert!(parse(["--nope".to_owned()]).is_err());
        assert!(parse(["words".to_owned()]).is_err());
        assert!(parse(["--model".to_owned()]).is_err());
    }

    /// Initializing answers with version 1, truthful capabilities and no authentication methods, and refuses parameters without a version.
    #[test]
    fn initialize_answers_what_crab_can_do() {
        let result = initialize(&json!({"protocolVersion": 7})).unwrap();
        assert_eq!(result["protocolVersion"], 1);
        assert_eq!(result["agentCapabilities"]["loadSession"], true);
        let prompts = &result["agentCapabilities"]["promptCapabilities"];
        assert_eq!(prompts["image"], true);
        assert_eq!(prompts["audio"], true);
        assert_eq!(result["agentCapabilities"]["mcpCapabilities"]["sse"], true);
        assert_eq!(result["agentCapabilities"]["mcpCapabilities"]["http"], true);
        assert_eq!(
            result["agentCapabilities"]["sessionCapabilities"],
            json!({"list": {}, "resume": {}, "close": {}, "delete": {}})
        );
        assert_eq!(
            result["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
            true
        );
        assert_eq!(result["agentInfo"]["name"], "crab");
        assert_eq!(result["authMethods"], json!([]));
        for params in [json!({}), json!({"protocolVersion": "1"}), Value::Null] {
            assert_eq!(initialize(&params).unwrap_err().code, rpc::INVALID_PARAMS);
        }
    }

    /// A method crab does not have is refused as not found, and authentication is refused with a pointer to crab's own sign-in.
    #[tokio::test]
    async fn unknown_methods_and_authentication_are_refused() {
        let (acp, connection, sessions) = (
            Acp::default(),
            Arc::new(Connection::default()),
            Arc::new(Sessions::default()),
        );
        let refused = |method: &'static str| {
            let (connection, sessions) = (connection.clone(), sessions.clone());
            let acp = &acp;
            async move {
                call(acp, &connection, &sessions, method, Value::Null)
                    .await
                    .unwrap_err()
            }
        };
        assert_eq!(refused("nope").await.code, rpc::METHOD_NOT_FOUND);
        assert_eq!(refused("authenticate").await.code, rpc::INVALID_PARAMS);
        assert_eq!(refused("session/prompt").await.code, rpc::INVALID_PARAMS);
        assert_eq!(
            refused("session/set_config_option").await.code,
            rpc::INVALID_PARAMS
        );
        assert_eq!(refused("session/set_mode").await.code, rpc::INVALID_PARAMS);
        assert_eq!(refused("session/set_model").await.code, rpc::INVALID_PARAMS);
        let list = saved::list(&json!({"cwd": "relative"})).unwrap_err();
        assert_eq!(list.code, rpc::INVALID_PARAMS);
        assert_eq!(refused("session/resume").await.code, rpc::INVALID_PARAMS);
        assert_eq!(refused("session/close").await.code, rpc::INVALID_PARAMS);
        assert_eq!(refused("session/delete").await.code, rpc::INVALID_PARAMS);
        assert_eq!(refused("session/options").await.code, rpc::METHOD_NOT_FOUND);
        assert_eq!(refused("session/new").await.code, rpc::INVALID_PARAMS);
    }
}
