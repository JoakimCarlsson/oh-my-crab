//! Signing in: the authentication methods crab offers a client, and `authenticate`, which signs in through the client without crab opening anything itself.

use std::future::Future;

use omc_session::LoginPrompt;
use omc_wire::{ProviderInfo, SignIn};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use super::client::Capabilities;
use super::connection::Peer;
use super::rpc::{AUTH_REQUIRED, RpcError};

/// The start of the id of the terminal method of a provider, which ends with the provider's id.
const TERMINAL: &str = "login-";

/// The start of the id of the method of a provider that crab runs itself, which ends with the provider's id.
const AGENT: &str = "signin-";

/// The authentication methods to offer a client that can do what `client` says, for the providers `all` lists, of which `signed_in` are signed in to.
///
/// Only `only` is offered when it is given, that being the provider `crab acp` was started with, and otherwise every provider that has anything to sign in to, the first the user is signed in to first. A provider offers a method for a client that can run crab in a terminal, which runs `crab acp login <provider>`, where crab's own sign-in asks for what it needs, and, for one that signs in through a browser or with a code, a method for a client that takes an elicitation that sends the reader to a URL, which `authenticate` runs.
pub(super) fn methods(
    all: &[ProviderInfo],
    only: Option<&str>,
    signed_in: &[String],
    client: Capabilities,
) -> Vec<Value> {
    let mut providers: Vec<&ProviderInfo> = all
        .iter()
        .filter(|provider| only.is_none_or(|only| provider.id == only))
        .filter(|provider| provider.sign_in != SignIn::None)
        .collect();
    providers.sort_by_key(|provider| !signed_in.first().is_some_and(|first| *first == provider.id));
    let mut methods = Vec::new();
    for provider in providers {
        if client.auth_terminal {
            methods.push(json!({
                "id": format!("{TERMINAL}{}", provider.id),
                "name": format!("Sign in to {} in a terminal", provider.name),
                "description": terminal_description(provider),
                "type": "terminal",
                "args": ["login", provider.id],
            }));
        }
        if client.url && matches!(provider.sign_in, SignIn::Browser | SignIn::DeviceCode) {
            methods.push(json!({
                "id": format!("{AGENT}{}", provider.id),
                "name": format!("Sign in to {}", provider.name),
                "description": "Crab asks the client to open the provider's sign-in page.",
            }));
        }
    }
    methods
}

/// What the terminal method of `provider` says it does.
fn terminal_description(provider: &ProviderInfo) -> String {
    match provider.sign_in {
        SignIn::ApiKey => format!(
            "Asks for the API key of {} and keeps it; a key in {} is used without it.",
            provider.name,
            provider.key_env.join(" or ")
        ),
        _ => format!("Runs `crab login {}` in the terminal.", provider.id),
    }
}

/// The provider whose sign-in the method `method_id` is, one of those `offered`, for `authenticate` to run.
///
/// # Errors
///
/// Fails with invalid parameters when no method offered has that id, or it is a terminal method, which the client runs itself and never passes to `authenticate`.
pub(super) fn provider_of(method_id: &str, offered: &[Value]) -> Result<String, RpcError> {
    let Some(method) = offered
        .iter()
        .find(|method| method["id"].as_str() == Some(method_id))
    else {
        return Err(RpcError::invalid_params(format!(
            "crab offers no authentication method called {method_id}"
        )));
    };
    match method["id"].as_str().and_then(|id| id.strip_prefix(AGENT)) {
        Some(provider) => Ok(provider.to_owned()),
        None => Err(RpcError::invalid_params(format!(
            "{method_id} is a terminal method: run it in a terminal, and do not pass it to authenticate"
        ))),
    }
}

/// Signs in to the provider called `label` by `login`, which is given where to send what the reader has to do and runs the sign-in: each page to open, or page and code to enter, is put to the client as an `elicitation/create` of the URL kind tied to the request `request`, and the sign-in goes on while the client's reader considers it.
///
/// Nothing the sign-in produces besides those pages, no key and no token, is sent or written anywhere.
///
/// # Errors
///
/// Fails with [`AUTH_REQUIRED`] when the sign-in fails or the client declines, cancels or fails to answer one of its requests, which stops the sign-in.
pub(super) async fn authenticate<P, L, F>(
    peer: &P,
    request: &Value,
    label: &str,
    login: F,
) -> Result<Value, RpcError>
where
    P: Peer,
    L: Future<Output = Result<(), String>>,
    F: FnOnce(UnboundedSender<LoginPrompt>) -> L,
{
    let (sender, mut prompts) = unbounded_channel();
    let login = login(sender);
    tokio::pin!(login);
    let asking = async {
        let mut asked = 0;
        while let Some(prompt) = prompts.recv().await {
            asked += 1;
            let (url, message) = match prompt {
                LoginPrompt::Url(url) => (url, format!("Open this page to sign in to {label}.")),
                LoginPrompt::Code { url, code } => (
                    url,
                    format!("Open this page and enter the code {code} to sign in to {label}."),
                ),
            };
            let params = json!({
                "requestId": request,
                "mode": "url",
                "elicitationId": format!("login-{asked}"),
                "url": url,
                "message": message,
            });
            let answer = peer.ask("elicitation/create", params).await;
            let accepted = answer
                .as_ref()
                .ok()
                .and_then(|answer| answer.get("action"))
                .and_then(Value::as_str)
                == Some("accept");
            if !accepted {
                return Err(RpcError::new(
                    AUTH_REQUIRED,
                    "the sign-in was not accepted by the client",
                ));
            }
        }
        Ok(())
    };
    tokio::pin!(asking);
    let finished = tokio::select! {
        done = &mut login => done,
        asked = &mut asking => match asked {
            Ok(()) => login.await,
            Err(error) => return Err(error),
        },
    };
    finished
        .map(|()| json!({}))
        .map_err(|reason| RpcError::new(AUTH_REQUIRED, format!("sign-in failed: {reason}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use super::super::connection::Answer;

    /// How a scripted client answers a request.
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

    /// A provider that signs in as `sign_in`.
    fn provider(id: &str, sign_in: SignIn) -> ProviderInfo {
        ProviderInfo {
            id: id.to_owned(),
            name: id.to_uppercase(),
            sign_in,
            key_env: vec![format!("{}_KEY", id.to_uppercase())],
            credentials: None,
            server: false,
            models: Vec::new(),
        }
    }

    /// Four providers: two that sign in with an account, one with a key and one with nothing.
    fn providers() -> Vec<ProviderInfo> {
        vec![
            provider("local", SignIn::None),
            provider("claude", SignIn::Browser),
            provider("kimi", SignIn::DeviceCode),
            provider("router", SignIn::ApiKey),
        ]
    }

    /// The ids of `methods`.
    fn ids(methods: &[Value]) -> Vec<&str> {
        methods
            .iter()
            .map(|method| method["id"].as_str().unwrap())
            .collect()
    }

    /// A client that runs terminals and takes URL elicitations.
    fn capable() -> Capabilities {
        Capabilities {
            auth_terminal: true,
            url: true,
            ..Capabilities::default()
        }
    }

    /// A provider with something to sign in to offers a terminal method that runs crab's own sign-in, shaped as the protocol says, to a client that runs terminals, and one that crab runs for a browser or code sign-in to a client that takes URL elicitations; a client that can do neither is offered nothing.
    #[test]
    fn methods_follow_how_each_provider_signs_in() {
        let all = providers();
        let methods = methods(&all, None, &[], capable());
        assert_eq!(
            ids(&methods),
            [
                "login-claude",
                "signin-claude",
                "login-kimi",
                "signin-kimi",
                "login-router"
            ]
        );
        assert_eq!(
            methods[0],
            json!({"id":"login-claude","name":"Sign in to CLAUDE in a terminal",
                "description":"Runs `crab login claude` in the terminal.",
                "type":"terminal","args":["login","claude"]})
        );
        assert_eq!(methods[1]["name"], "Sign in to CLAUDE");
        assert!(methods[1].get("type").is_none());
        assert!(
            methods[4]["description"]
                .as_str()
                .unwrap()
                .contains("ROUTER_KEY")
        );
        let terminal_only = Capabilities {
            auth_terminal: true,
            ..Capabilities::default()
        };
        assert_eq!(
            ids(&super::methods(&all, None, &[], terminal_only)),
            ["login-claude", "login-kimi", "login-router"]
        );
        let url_only = Capabilities {
            url: true,
            ..Capabilities::default()
        };
        assert_eq!(
            ids(&super::methods(&all, None, &[], url_only)),
            ["signin-claude", "signin-kimi"]
        );
        assert!(super::methods(&all, None, &[], Capabilities::default()).is_empty());
    }

    /// With a provider named only its methods are offered, and without one the provider the user is signed in to comes first.
    #[test]
    fn the_providers_asked_for_and_the_signed_in_one_lead() {
        let all = providers();
        let only = methods(&all, Some("kimi"), &[], capable());
        assert_eq!(ids(&only), ["login-kimi", "signin-kimi"]);
        assert!(methods(&all, Some("local"), &[], capable()).is_empty());
        let first = methods(
            &all,
            None,
            &["router".to_owned(), "claude".to_owned()],
            capable(),
        );
        assert_eq!(ids(&first)[0], "login-router");
    }

    /// The method of a provider that crab signs in to itself names the provider, and a terminal method, an unknown id and a method not offered are refused as bad parameters.
    #[test]
    fn only_methods_crab_runs_are_authenticated() {
        let offered = methods(&providers(), None, &[], capable());
        assert_eq!(provider_of("signin-kimi", &offered).unwrap(), "kimi");
        for bad in ["login-kimi", "signin-router", "nope", ""] {
            let error = provider_of(bad, &offered).unwrap_err();
            assert_eq!(error.code, super::super::rpc::INVALID_PARAMS, "{bad}");
        }
        let terminal = provider_of("login-kimi", &offered).unwrap_err();
        assert!(terminal.message.contains("terminal"));
    }

    /// A client that accepts is shown each page, as a URL elicitation tied to the request, and the sign-in then finishes; a code is named in the message.
    #[tokio::test]
    async fn the_client_is_shown_the_pages_to_open() {
        let peer = Arc::new(Fake {
            log: Mutex::new(Vec::new()),
            answer: Box::new(|_, _| Ok(json!({"action":"accept"}))),
        });
        let result = authenticate(&*peer, &json!(7), "Claude", |prompts| async move {
            prompts
                .send(LoginPrompt::Url("https://login.example/a".to_owned()))
                .map_err(|error| error.to_string())?;
            prompts
                .send(LoginPrompt::Code {
                    url: "https://login.example/b".to_owned(),
                    code: "ABCD-1234".to_owned(),
                })
                .map_err(|error| error.to_string())?;
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(result, json!({}));
        let log = peer.log.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert_eq!(log[0].0, "elicitation/create");
        assert_eq!(
            log[0].1,
            json!({"requestId":7,"mode":"url","elicitationId":"login-1",
                "url":"https://login.example/a","message":"Open this page to sign in to Claude."})
        );
        assert_eq!(log[1].1["url"], "https://login.example/b");
        assert!(log[1].1["message"].as_str().unwrap().contains("ABCD-1234"));
    }

    /// A client that declines, cancels or fails stops the sign-in with the authentication error, and a sign-in that fails says why, without anything else leaving.
    #[tokio::test]
    async fn a_refusal_or_a_failure_is_an_authentication_error() {
        for answer in [
            Ok(json!({"action":"decline"})),
            Ok(json!({"action":"cancel"})),
            Err(RpcError::internal("gone")),
        ] {
            let peer = Fake {
                log: Mutex::new(Vec::new()),
                answer: Box::new(move |_, _| answer.clone()),
            };
            let error = authenticate(&peer, &json!("r"), "Claude", |prompts| async move {
                let _ = prompts.send(LoginPrompt::Url("https://login.example".to_owned()));
                std::future::pending::<Result<(), String>>().await
            })
            .await
            .unwrap_err();
            assert_eq!(error.code, AUTH_REQUIRED);
        }
        let peer = Fake {
            log: Mutex::new(Vec::new()),
            answer: Box::new(|_, _| Ok(json!({"action":"accept"}))),
        };
        let error = authenticate(&peer, &json!(1), "Claude", |_| async {
            Err("the page was closed".to_owned())
        })
        .await
        .unwrap_err();
        assert_eq!(error.code, AUTH_REQUIRED);
        assert!(error.message.contains("the page was closed"));
        assert!(peer.log.lock().unwrap().is_empty());
    }
}
