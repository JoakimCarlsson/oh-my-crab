//! `crab acp`: the harness as an agent of the Agent Client Protocol, spoken as JSON-RPC lines on standard input and output, so that editors that speak it can drive crab.

mod actor;
mod auth;
mod client;
mod config;
mod connection;
mod content;
mod inquiry;
mod manage;
mod rpc;
mod saved;
mod session;
mod setup;
mod updates;

use std::path::PathBuf;
use std::sync::Arc;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, BufReader};

use client::Capabilities;
use connection::Connection;
use rpc::{Incoming, RpcError};
use session::{How, Reply, Sessions};

/// The version of ACP crab speaks.
const PROTOCOL_VERSION: u64 = 1;

/// Which provider to sign in to, and where its login is kept, when `crab acp` is asked to sign in rather than to serve.
#[derive(Debug, Eq, PartialEq)]
struct Login {
    /// The id of the provider.
    provider: String,
    /// The folder the logins are kept in, or crab's own when none.
    home: Option<PathBuf>,
}

/// What `crab acp` was asked to do, read from its arguments.
#[derive(Debug, Default, PartialEq)]
pub struct Acp {
    /// The provider to open conversations with; the first the user is signed in to when not given.
    provider: Option<String>,
    /// The model to use; the provider's default when not given.
    model: Option<String>,
    /// Whether tools that change things run without asking the client.
    yolo: bool,
    /// What to sign in to instead of serving, when `login` and a provider were given.
    login: Option<Login>,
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
            "login" => {
                let provider = value("login")?;
                let home = match arguments.next().as_deref() {
                    None => None,
                    Some("--folder") => Some(PathBuf::from(
                        arguments
                            .next()
                            .ok_or_else(|| anyhow::anyhow!("--folder needs a folder"))?,
                    )),
                    Some(other) => return Err(anyhow::anyhow!("login does not know {other}")),
                };
                if let Some(extra) = arguments.next() {
                    return Err(anyhow::anyhow!("login does not know {extra}"));
                }
                acp.login = Some(Login { provider, home });
            }
            other => return Err(anyhow::anyhow!("acp does not know {other}")),
        }
    }
    Ok(acp)
}

/// Signs in to the provider `login` names by running this program as `crab login`, which asks the person at the terminal what it needs and keeps the login where crab's own sign-in does, so that a client's terminal method needs no more than this program's arguments.
///
/// # Errors
///
/// Fails when the program cannot be found or started, or its sign-in does not succeed.
fn sign_in(login: &Login) -> anyhow::Result<()> {
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command.arg("login").arg(&login.provider);
    if let Some(home) = &login.home {
        command.arg("--folder").arg(home);
    }
    let status = command.status()?;
    if status.success() {
        Ok(())
    } else {
        Err(anyhow::anyhow!(
            "signing in to {} did not succeed: {status}",
            login.provider
        ))
    }
}

/// Runs `acp`: reads one JSON-RPC message per line from standard input and answers on standard output until standard input ends, then closes every session.
///
/// A request is handled on a task of its own, so that a prompt that runs for minutes never holds up a cancellation or another session.
///
/// # Errors
///
/// Fails when standard input cannot be read.
pub async fn run(acp: Acp) -> anyhow::Result<()> {
    if let Some(login) = &acp.login {
        return sign_in(login);
    }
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
                    let outcome = call(&acp, &connection, &sessions, &id, &method, params).await;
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
    id: &Value,
    method: &str,
    params: Value,
) -> Result<Reply, RpcError> {
    let plain = |result: Value| Reply {
        result,
        announce: None,
    };
    match method {
        "initialize" => {
            let result = initialize(&params, acp)?;
            connection.set_client(Capabilities::of(&params));
            Ok(plain(result))
        }
        "authenticate" => authenticate(connection, acp, id, &params).await.map(plain),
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
        "session/options" => manage::options(acp, &params, connection.client().boolean)
            .await
            .map(plain),
        "session/set_title" => manage::set_title(sessions, &params).await.map(plain),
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

/// The result of `initialize`: the protocol version crab speaks, what it can do and who it is, and the authentication methods it offers a client with the capabilities `params` say, for the provider `acp` was started with or for all.
///
/// # Errors
///
/// Fails when `params` has no `protocolVersion` that is a whole number.
fn initialize(params: &Value, acp: &Acp) -> Result<Value, RpcError> {
    if params
        .get("protocolVersion")
        .and_then(Value::as_u64)
        .is_none()
    {
        return Err(RpcError::invalid_params(
            "protocolVersion is missing or not a whole number",
        ));
    }
    let methods = auth_methods(acp, Capabilities::of(params));
    Ok(json!({
        "protocolVersion": PROTOCOL_VERSION,
        "agentCapabilities": {
            "loadSession": true,
            "sessionCapabilities": {
                "list": {}, "resume": {}, "close": {}, "delete": {},
                "options": {}, "title": {}, "additionalDirectories": {}, "systemPrompt": {},
            },
            "promptCapabilities": { "image": true, "audio": true, "embeddedContext": true },
            "mcpCapabilities": { "http": true, "sse": true },
        },
        "agentInfo": { "name": "crab", "title": "crab", "version": env!("CARGO_PKG_VERSION") },
        "authMethods": methods,
    }))
}

/// The authentication methods to offer a client that can do what `client` says: those of the provider `acp` was started with, or of every provider, the one the user is signed in to first.
fn auth_methods(acp: &Acp, client: Capabilities) -> Vec<Value> {
    auth::methods(
        &omc_session::providers(),
        acp.provider.as_deref(),
        &omc_session::signed_in_providers(None),
        client,
    )
}

/// Signs in as the method `params` name, one the client was offered that crab runs itself, by `omc_session::login`, whose pages to open are put to the client; a later `session/new` finds the login, which is read when a session opens.
///
/// # Errors
///
/// Fails with invalid parameters when there is no method id or it names no method crab runs, and with the authentication error when the sign-in does not complete.
async fn authenticate(
    connection: &Arc<Connection>,
    acp: &Acp,
    request: &Value,
    params: &Value,
) -> Result<Value, RpcError> {
    let method = params
        .get("methodId")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("methodId is missing or not a string"))?;
    let offered = auth_methods(acp, connection.client());
    let provider = auth::provider_of(method, &offered)?;
    let label = omc_session::providers()
        .into_iter()
        .find(|known| known.id == provider)
        .map_or_else(|| provider.clone(), |known| known.name);
    auth::authenticate(&**connection, request, &label, |prompts| {
        omc_session::login(&provider, None, move |prompt| {
            let _ = prompts.send(prompt);
        })
    })
    .await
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
                yolo: true,
                login: None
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
        let result = initialize(&json!({"protocolVersion": 7}), &Acp::default()).unwrap();
        assert_eq!(result["protocolVersion"], 1);
        assert_eq!(result["agentCapabilities"]["loadSession"], true);
        let prompts = &result["agentCapabilities"]["promptCapabilities"];
        assert_eq!(prompts["image"], true);
        assert_eq!(prompts["audio"], true);
        assert_eq!(result["agentCapabilities"]["mcpCapabilities"]["sse"], true);
        assert_eq!(result["agentCapabilities"]["mcpCapabilities"]["http"], true);
        assert_eq!(
            result["agentCapabilities"]["sessionCapabilities"],
            json!({"list": {}, "resume": {}, "close": {}, "delete": {},
                "options": {}, "title": {}, "additionalDirectories": {}, "systemPrompt": {}})
        );
        assert_eq!(
            result["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
            true
        );
        assert_eq!(result["agentInfo"]["name"], "crab");
        let methods = result["authMethods"].as_array().unwrap();
        assert!(methods.is_empty());
        let capable =
            json!({"protocolVersion": 1, "clientCapabilities": {"auth": {"terminal": true}}});
        let result = initialize(&capable, &Acp::default()).unwrap();
        let methods = result["authMethods"].as_array().unwrap();
        assert!(methods.iter().all(|method| method["type"] == "terminal"));
        assert!(methods.iter().any(|method| method["id"] == "login-claude"));
        let only = Acp {
            provider: Some("claude".to_owned()),
            ..Acp::default()
        };
        let result = initialize(&capable, &only).unwrap();
        assert_eq!(result["authMethods"].as_array().unwrap().len(), 1);
        for params in [json!({}), json!({"protocolVersion": "1"}), Value::Null] {
            assert_eq!(
                initialize(&params, &Acp::default()).unwrap_err().code,
                rpc::INVALID_PARAMS
            );
        }
    }

    /// A method crab does not have is refused as not found, and a request whose parameters cannot be used is refused as bad parameters, before anything is started.
    #[tokio::test]
    async fn unknown_methods_and_bad_parameters_are_refused() {
        let (acp, connection, sessions) = (
            Acp::default(),
            Arc::new(Connection::default()),
            Arc::new(Sessions::default()),
        );
        let refused = |method: &'static str| {
            let (connection, sessions) = (connection.clone(), sessions.clone());
            let acp = &acp;
            async move {
                call(acp, &connection, &sessions, &json!(1), method, Value::Null)
                    .await
                    .unwrap_err()
            }
        };
        assert_eq!(refused("nope").await.code, rpc::METHOD_NOT_FOUND);
        for method in [
            "authenticate",
            "session/prompt",
            "session/set_config_option",
            "session/set_mode",
            "session/set_model",
            "session/resume",
            "session/close",
            "session/delete",
            "session/options",
            "session/set_title",
            "session/new",
        ] {
            assert_eq!(refused(method).await.code, rpc::INVALID_PARAMS, "{method}");
        }
        let list = saved::list(&json!({"cwd": "relative"})).unwrap_err();
        assert_eq!(list.code, rpc::INVALID_PARAMS);
    }

    /// A method named by a client that offers no terminals or URLs is not one crab offered, and is refused when authenticating.
    #[tokio::test]
    async fn an_unoffered_method_is_not_authenticated() {
        let (acp, connection, sessions) = (
            Acp::default(),
            Arc::new(Connection::default()),
            Arc::new(Sessions::default()),
        );
        let params = json!({"methodId": "signin-claude"});
        let error = call(
            &acp,
            &connection,
            &sessions,
            &json!(1),
            "authenticate",
            params,
        )
        .await
        .unwrap_err();
        assert_eq!(error.code, rpc::INVALID_PARAMS);
        assert!(error.message.contains("signin-claude"));
    }

    /// The arguments of `crab acp login` name a provider and a folder for the logins, after the options, and nothing else follows.
    #[test]
    fn login_arguments_are_read() {
        let acp = parse(["--provider", "claude", "login", "claude"].map(String::from)).unwrap();
        assert_eq!(
            acp.login,
            Some(Login {
                provider: "claude".to_owned(),
                home: None
            })
        );
        let acp = parse(["login", "kimi", "--folder", "/h"].map(String::from)).unwrap();
        assert_eq!(acp.login.unwrap().home, Some(PathBuf::from("/h")));
        assert!(parse(["login".to_owned()]).is_err());
        assert!(parse(["login", "a", "b"].map(String::from)).is_err());
        assert!(parse(["login", "a", "--folder"].map(String::from)).is_err());
        assert!(parse(["login", "a", "--yolo"].map(String::from)).is_err());
    }
}
