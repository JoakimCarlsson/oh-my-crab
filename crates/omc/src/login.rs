//! `crab login` and `crab logout`: signing a provider in or out from a shell.

use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;

use omc_session::LoginPrompt;
use omc_wire::SignIn;

/// What the command line of `crab login` says.
pub(crate) const LOGIN_USAGE: &str = "usage: crab login <provider> [--folder <home>]";

/// What the command line of `crab logout` says.
pub(crate) const LOGOUT_USAGE: &str = "usage: crab logout <provider> [--folder <home>]";

/// The provider to sign in or out of, and where its login is kept.
#[derive(Debug, Eq, PartialEq)]
pub(crate) struct Request {
    /// The provider's id.
    pub(crate) provider: String,
    /// The folder the logins are kept in, or crab's own when none.
    pub(crate) home: Option<PathBuf>,
}

/// The request `arguments`, the words after `login` or `logout`, make: a provider and, optionally, `--folder` and a folder.
///
/// # Errors
///
/// Fails with `usage`, after what is wrong with the arguments, when the provider is missing, named twice or starts with `-`, or `--folder` has no folder.
pub(crate) fn parse(
    arguments: impl IntoIterator<Item = String>,
    usage: &str,
) -> Result<Request, String> {
    let (mut provider, mut home) = (None, None);
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--folder" => {
                let Some(folder) = arguments.next() else {
                    return Err(format!("--folder needs a folder\n{usage}"));
                };
                home = Some(PathBuf::from(folder));
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option {other}\n{usage}"));
            }
            other if provider.is_none() => provider = Some(other.to_owned()),
            other => return Err(format!("unexpected argument {other}\n{usage}")),
        }
    }
    let provider = provider.ok_or_else(|| usage.to_owned())?;
    Ok(Request { provider, home })
}

/// What signing in needs of the harness.
pub(crate) trait Accounts {
    /// How the provider `id` signs in, and what it is called, when there is such a provider.
    fn kind(&self, id: &str) -> Option<(SignIn, String)>;

    /// Signs in to the provider `id`, calling `notify` with what the reader has to do, and returns once the login is kept.
    ///
    /// # Errors
    ///
    /// Fails with the reason when the sign-in does not complete.
    async fn sign_in(
        &self,
        id: &str,
        home: Option<PathBuf>,
        notify: &dyn Fn(LoginPrompt),
    ) -> Result<(), String>;

    /// Keeps `key` as the API key of the provider `id`.
    ///
    /// # Errors
    ///
    /// Fails with the reason when it cannot be kept.
    fn save_key(&self, id: &str, key: &str, home: Option<PathBuf>) -> Result<(), String>;

    /// Forgets what is kept for the provider `id`.
    ///
    /// # Errors
    ///
    /// Fails with the reason when the logins cannot be written.
    fn sign_out(&self, id: &str, home: Option<PathBuf>) -> Result<(), String>;

    /// Who the provider `id` is signed in as, when the login names an account.
    fn account(&self, id: &str, home: Option<PathBuf>) -> Option<String>;
}

/// What signing in needs of the person at the shell.
pub(crate) trait Console {
    /// Tells them `line`.
    fn say(&self, line: &str);

    /// Opens `address` in their browser.
    ///
    /// # Errors
    ///
    /// Fails with the reason when no opener can be started.
    fn open(&self, address: &str) -> Result<(), String>;

    /// Reads the API key for `name`, without showing it when standard input is a terminal.
    ///
    /// # Errors
    ///
    /// Fails with the reason when nothing can be read.
    fn read_key(&self, name: &str) -> Result<String, String>;
}

/// Signs in to the provider `request` names: opens the page a browser sign-in needs, or tells where to enter a code, or reads and keeps an API key; waits until the login is kept and says who is signed in.
///
/// # Errors
///
/// Fails with the reason when the provider is unknown or needs no sign-in, the key is empty, or the sign-in does not complete.
pub(crate) async fn login(
    request: &Request,
    accounts: &impl Accounts,
    console: &impl Console,
) -> Result<(), String> {
    let (how, name) = accounts.kind(&request.provider).ok_or_else(|| {
        format!(
            "no provider is called {}; `crab providers` lists them",
            request.provider
        )
    })?;
    match how {
        SignIn::None => {
            return Err(format!(
                "{name} needs no sign-in: it is reached without a login"
            ));
        }
        SignIn::ApiKey => {
            let key = console.read_key(&name)?;
            if key.trim().is_empty() {
                return Err("no API key was given".to_owned());
            }
            accounts.save_key(&request.provider, key.trim(), request.home.clone())?;
        }
        SignIn::Browser | SignIn::DeviceCode => {
            let notify = |prompt: LoginPrompt| match prompt {
                LoginPrompt::Url(url) => {
                    console.say(&format!("Open this page to sign in: {url}"));
                    tell_of_opening(console, &url);
                }
                LoginPrompt::Code { url, code } => {
                    console.say(&format!("Open {url} and enter the code {code}"));
                    tell_of_opening(console, &url);
                }
            };
            accounts
                .sign_in(&request.provider, request.home.clone(), &notify)
                .await?;
        }
    }
    match accounts.account(&request.provider, request.home.clone()) {
        Some(account) => console.say(&format!("Signed in to {name} as {account}")),
        None => console.say(&format!("Signed in to {name}")),
    }
    Ok(())
}

/// Tries to open `url` in the reader's browser and says whether it did, or that they have to.
fn tell_of_opening(console: &impl Console, url: &str) {
    match console.open(url) {
        Ok(()) => console.say("Opened it in your browser; waiting for the sign-in to finish."),
        Err(reason) => console.say(&format!(
            "Could not open it ({reason}); open it yourself. Waiting for the sign-in to finish."
        )),
    }
}

/// Signs out of the provider `request` names: forgets its login or key.
///
/// # Errors
///
/// Fails with the reason when the provider is unknown or the logins cannot be written.
pub(crate) fn logout(
    request: &Request,
    accounts: &impl Accounts,
    console: &impl Console,
) -> Result<(), String> {
    let (_, name) = accounts
        .kind(&request.provider)
        .ok_or_else(|| format!("no provider is called {}", request.provider))?;
    accounts.sign_out(&request.provider, request.home.clone())?;
    console.say(&format!("Signed out of {name}"));
    Ok(())
}

/// The harness's own accounts.
pub(crate) struct Harness;

impl Accounts for Harness {
    /// Looks the provider up in [`omc_session::providers`].
    fn kind(&self, id: &str) -> Option<(SignIn, String)> {
        omc_session::providers()
            .into_iter()
            .find(|info| info.id == id)
            .map(|info| (info.sign_in, info.name))
    }

    /// Runs [`omc_session::login`].
    async fn sign_in(
        &self,
        id: &str,
        home: Option<PathBuf>,
        notify: &dyn Fn(LoginPrompt),
    ) -> Result<(), String> {
        omc_session::login(id, home, notify).await
    }

    /// Runs [`omc_session::save_key`].
    fn save_key(&self, id: &str, key: &str, home: Option<PathBuf>) -> Result<(), String> {
        omc_session::save_key(id, Some(key), home)
    }

    /// Runs [`omc_session::sign_out`].
    fn sign_out(&self, id: &str, home: Option<PathBuf>) -> Result<(), String> {
        omc_session::sign_out(id, home)
    }

    /// Runs [`omc_session::account`].
    fn account(&self, id: &str, home: Option<PathBuf>) -> Option<String> {
        omc_session::account(id, home)
    }
}

/// The person at the shell: lines go to standard output, the page to the system's opener and the key from standard input.
pub(crate) struct Shell;

impl Console for Shell {
    /// Prints `line`.
    fn say(&self, line: &str) {
        println!("{line}");
    }

    /// Starts the system's opener on `address`, which must be a web address.
    fn open(&self, address: &str) -> Result<(), String> {
        if !(address.starts_with("https://") || address.starts_with("http://")) {
            return Err(format!("{address} is not a web address"));
        }
        let opener = if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        };
        std::process::Command::new(opener)
            .arg(address)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    /// Asks for the key on standard error when standard input is a terminal, with echo turned off while it is typed, and reads one line.
    fn read_key(&self, name: &str) -> Result<String, String> {
        let terminal = std::io::stdin().is_terminal();
        if terminal {
            eprint!("API key for {name}: ");
            let _ = std::io::stderr().flush();
        }
        let silent = terminal && echo(false);
        let mut line = String::new();
        let read = std::io::stdin().lock().read_line(&mut line);
        if silent {
            echo(true);
            eprintln!();
        }
        read.map_err(|error| error.to_string())?;
        Ok(line.trim_end_matches(['\r', '\n']).to_owned())
    }
}

/// Turns the terminal's echo of what is typed on or off, with `stty`; whether it could be.
fn echo(on: bool) -> bool {
    std::process::Command::new("stty")
        .arg(if on { "echo" } else { "-echo" })
        .stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    /// Accounts that keep everything in memory and never reach the network or the user's logins.
    #[derive(Default)]
    struct Fake {
        /// What it was asked, in order.
        calls: RefCell<Vec<String>>,
        /// The prompt a browser sign-in reports, when it is to report one.
        prompt: Option<LoginPrompt>,
        /// Why a sign-in fails, when it does.
        fails: Option<String>,
    }

    impl Accounts for Fake {
        /// `claude` signs in in a browser, `copilot` with a code, `groq` with a key and `ollama` not at all.
        fn kind(&self, id: &str) -> Option<(SignIn, String)> {
            let how = match id {
                "claude" => SignIn::Browser,
                "copilot" => SignIn::DeviceCode,
                "groq" => SignIn::ApiKey,
                "ollama" => SignIn::None,
                _ => return None,
            };
            Some((how, id.to_uppercase()))
        }

        /// Reports the prompt, then succeeds or fails as told.
        async fn sign_in(
            &self,
            id: &str,
            home: Option<PathBuf>,
            notify: &dyn Fn(LoginPrompt),
        ) -> Result<(), String> {
            self.calls
                .borrow_mut()
                .push(format!("sign_in {id} {home:?}"));
            if let Some(prompt) = self.prompt.clone() {
                notify(prompt);
            }
            self.fails.clone().map_or(Ok(()), Err)
        }

        /// Notes the key.
        fn save_key(&self, id: &str, key: &str, _home: Option<PathBuf>) -> Result<(), String> {
            self.calls.borrow_mut().push(format!("save_key {id} {key}"));
            Ok(())
        }

        /// Notes the sign-out.
        fn sign_out(&self, id: &str, _home: Option<PathBuf>) -> Result<(), String> {
            self.calls.borrow_mut().push(format!("sign_out {id}"));
            Ok(())
        }

        /// Names an account for `claude` only.
        fn account(&self, id: &str, _home: Option<PathBuf>) -> Option<String> {
            (id == "claude").then(|| "me@example.com".to_owned())
        }
    }

    /// A console that records what it is told and answers as scripted.
    #[derive(Default)]
    struct Quiet {
        /// What it was told, in order.
        said: RefCell<Vec<String>>,
        /// The key it reads.
        key: String,
        /// Whether the opener works.
        opens: bool,
    }

    impl Console for Quiet {
        /// Records `line`.
        fn say(&self, line: &str) {
            self.said.borrow_mut().push(line.to_owned());
        }

        /// Succeeds when it is told to.
        fn open(&self, address: &str) -> Result<(), String> {
            self.said.borrow_mut().push(format!("open {address}"));
            if self.opens {
                Ok(())
            } else {
                Err("no opener".to_owned())
            }
        }

        /// Gives the scripted key.
        fn read_key(&self, _name: &str) -> Result<String, String> {
            Ok(self.key.clone())
        }
    }

    /// The words after `login` make a request, with or without a folder, and a missing provider, an unknown option or a second provider gives the usage.
    #[test]
    fn arguments_are_parsed() {
        let words = |text: &str| {
            text.split_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            parse(words("claude"), LOGIN_USAGE).unwrap(),
            Request {
                provider: "claude".into(),
                home: None
            }
        );
        assert_eq!(
            parse(words("--folder /h claude"), LOGIN_USAGE)
                .unwrap()
                .home,
            Some(PathBuf::from("/h"))
        );
        assert_eq!(parse(Vec::new(), LOGIN_USAGE).unwrap_err(), LOGIN_USAGE);
        for bad in ["--folder", "claude codex", "--nope claude"] {
            let reason = parse(words(bad), LOGIN_USAGE).unwrap_err();
            assert!(reason.ends_with(LOGIN_USAGE), "{reason}");
        }
    }

    /// A browser sign-in tells the page, tries to open it, and says who is signed in once the login is kept.
    #[tokio::test]
    async fn a_browser_sign_in_opens_the_page() {
        let accounts = Fake {
            prompt: Some(LoginPrompt::Url("https://example.com/login".into())),
            ..Fake::default()
        };
        let console = Quiet {
            opens: true,
            ..Quiet::default()
        };
        let request = Request {
            provider: "claude".into(),
            home: Some(PathBuf::from("/h")),
        };
        login(&request, &accounts, &console).await.unwrap();
        assert_eq!(*accounts.calls.borrow(), ["sign_in claude Some(\"/h\")"]);
        let said = console.said.borrow();
        assert_eq!(
            said[0],
            "Open this page to sign in: https://example.com/login"
        );
        assert!(said[1].starts_with("open https://example.com/login"));
        assert!(said[2].starts_with("Opened it"));
        assert_eq!(said[3], "Signed in to CLAUDE as me@example.com");
    }

    /// A code sign-in tells the page and the code, and says the reader has to open the page when no opener works.
    #[tokio::test]
    async fn a_code_sign_in_shows_the_code() {
        let accounts = Fake {
            prompt: Some(LoginPrompt::Code {
                url: "https://example.com/device".into(),
                code: "ABCD-1234".into(),
            }),
            ..Fake::default()
        };
        let console = Quiet::default();
        let request = Request {
            provider: "copilot".into(),
            home: None,
        };
        login(&request, &accounts, &console).await.unwrap();
        let said = console.said.borrow();
        assert_eq!(
            said[0],
            "Open https://example.com/device and enter the code ABCD-1234"
        );
        assert!(said[2].starts_with("Could not open it (no opener)"));
        assert_eq!(said[3], "Signed in to COPILOT");
    }

    /// An API key is read, trimmed and kept, an empty one is refused, and nothing is signed in to.
    #[tokio::test]
    async fn an_api_key_is_kept() {
        let accounts = Fake::default();
        let request = Request {
            provider: "groq".into(),
            home: None,
        };
        let console = Quiet {
            key: "  sk-123 ".into(),
            ..Quiet::default()
        };
        login(&request, &accounts, &console).await.unwrap();
        assert_eq!(*accounts.calls.borrow(), ["save_key groq sk-123"]);
        let blank = Quiet::default();
        assert_eq!(
            login(&request, &accounts, &blank).await.unwrap_err(),
            "no API key was given"
        );
    }

    /// An unknown provider, one that needs no sign-in and a sign-in that fails are errors with the reason.
    #[tokio::test]
    async fn failures_say_why() {
        let console = Quiet::default();
        let ask = |provider: &str| Request {
            provider: provider.into(),
            home: None,
        };
        let accounts = Fake::default();
        assert!(
            login(&ask("nope"), &accounts, &console)
                .await
                .unwrap_err()
                .contains("no provider is called nope")
        );
        assert!(
            login(&ask("ollama"), &accounts, &console)
                .await
                .unwrap_err()
                .contains("needs no sign-in")
        );
        let refused = Fake {
            fails: Some("the login was refused".into()),
            ..Fake::default()
        };
        assert_eq!(
            login(&ask("claude"), &refused, &console).await.unwrap_err(),
            "the login was refused"
        );
    }

    /// Signing out forgets what is kept and says so; an unknown provider is an error.
    #[test]
    fn signing_out_forgets_the_login() {
        let accounts = Fake::default();
        let console = Quiet::default();
        let request = Request {
            provider: "claude".into(),
            home: None,
        };
        logout(&request, &accounts, &console).unwrap();
        assert_eq!(*accounts.calls.borrow(), ["sign_out claude"]);
        assert_eq!(console.said.borrow()[0], "Signed out of CLAUDE");
        let unknown = Request {
            provider: "nope".into(),
            home: None,
        };
        assert!(logout(&unknown, &accounts, &console).is_err());
    }
}
