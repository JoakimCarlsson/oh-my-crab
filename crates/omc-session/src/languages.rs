//! The language services a conversation's tools use: the client's, when it offers them, otherwise the harness's own servers, or one a program embedding the harness gives it.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use omc_tools::{
    Applied, Chosen, CodeAction, Diagnostic, FORMAT_WAIT, LanguageError, LanguageService, Location,
    Lookup, Renamed, ServerStatus, Spot, Symbol,
};
use omc_wire::{
    ActionInfo, Event, LanguageAnswer, LanguageAsk, LanguageRequest, Place, ServerInfo, Stretch,
    SymbolInfo,
};
use tokio::sync::mpsc::UnboundedSender;

use crate::tickets::Tickets;

/// How much longer than the client was asked to wait it is given to answer, for the time the messages take.
const GRACE: Duration = Duration::from_millis(250);

/// How long the client is given to answer a question about code, which may need its server to start and load the project first.
pub(crate) const NAVIGATION_WAIT: Duration = Duration::from_secs(60);

/// Language services the client provides: each question goes to it as an [`Event::Language`] and is answered by a [`omc_wire::Command::Language`] under the same ticket.
pub(crate) struct ClientLanguages {
    /// Where the questions go.
    out: UnboundedSender<Event>,
    /// The questions still waiting for an answer.
    tickets: Tickets<LanguageAnswer>,
    /// Whether the client said, when it opened the conversation, that it answers questions about code; it is never asked them otherwise.
    navigates: AtomicBool,
}

impl ClientLanguages {
    /// Language services asked of the client through `out`.
    pub(crate) fn new(out: UnboundedSender<Event>) -> Self {
        Self {
            out,
            tickets: Tickets::new(),
            navigates: AtomicBool::new(false),
        }
    }

    /// Whether questions about code go to the client, as when the conversation was opened it said it answers them.
    pub(crate) fn navigates(&self) -> bool {
        self.navigates.load(Ordering::Relaxed)
    }

    /// Has questions about code go to the client from now on when `navigates`, or be refused without asking it, as for a client that did not say it answers them.
    pub(crate) fn set_navigation(&self, navigates: bool) {
        self.navigates.store(navigates, Ordering::Relaxed);
    }

    /// Asks the client the question about code `ask`, waiting [`NAVIGATION_WAIT`] for its answer.
    ///
    /// # Errors
    ///
    /// Returns [`LanguageError::Unsupported`] without asking when the client did not say it answers questions about code, the failure the client answers with, and [`LanguageError::Failed`] when it does not answer in time.
    async fn navigate(&self, ask: LanguageAsk) -> Result<LanguageAnswer, LanguageError> {
        if !self.navigates.load(Ordering::Relaxed) {
            return Err(client_cannot_navigate());
        }
        match self.ask(ask, NAVIGATION_WAIT + GRACE).await {
            None => Err(LanguageError::Failed(
                "the client's language services did not answer in time".to_owned(),
            )),
            Some(LanguageAnswer::Unsupported { reason }) => Err(LanguageError::Unsupported(reason)),
            Some(LanguageAnswer::NoServer { reason }) => Err(LanguageError::NoServer(reason)),
            Some(LanguageAnswer::Failed { reason }) => Err(LanguageError::Failed(reason)),
            Some(answer) => Ok(answer),
        }
    }

    /// Takes the client's `answer` to the question under `ticket`; an answer nobody waits for any more is dropped.
    pub(crate) fn answer(&self, ticket: u64, answer: LanguageAnswer) {
        self.tickets.answer(ticket, answer);
    }

    /// Asks the client `ask` and waits up to `patience` for its answer; nothing when it does not answer in time or is gone.
    async fn ask(&self, ask: LanguageAsk, patience: Duration) -> Option<LanguageAnswer> {
        self.tickets
            .ask(
                |ticket| {
                    self.out
                        .send(Event::Language(LanguageRequest { ticket, ask }))
                        .is_ok()
                },
                patience,
            )
            .await
    }
}

#[async_trait]
impl LanguageService for ClientLanguages {
    /// Asks the client to format the file at `path`.
    async fn format(&self, path: &Path) -> Option<String> {
        let ask = LanguageAsk::Format {
            path: path.to_path_buf(),
        };
        match self.ask(ask, FORMAT_WAIT + GRACE).await? {
            LanguageAnswer::Formatted { text } => text,
            _ => None,
        }
    }

    /// Asks the client what is wrong with the files at `paths`, letting it wait up to `wait` for fresh diagnostics.
    async fn diagnostics(&self, paths: &[PathBuf], wait: Duration) -> Vec<Diagnostic> {
        let ask = LanguageAsk::Diagnostics {
            paths: paths.to_vec(),
            wait_ms: u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
        };
        match self.ask(ask, wait + GRACE).await {
            Some(LanguageAnswer::Diagnostics { diagnostics }) => diagnostics,
            _ => Vec::new(),
        }
    }

    /// Asks the client where `lookup` leads from the symbol at `at`, or refuses when it does not navigate code.
    async fn locate(&self, lookup: Lookup, at: &Spot) -> Result<Vec<Location>, LanguageError> {
        let at = place(at);
        let ask = match lookup {
            Lookup::Definition => LanguageAsk::Definition { at },
            Lookup::TypeDefinition => LanguageAsk::TypeDefinition { at },
            Lookup::Implementation => LanguageAsk::Implementation { at },
            Lookup::References => LanguageAsk::References { at },
        };
        match self.navigate(ask).await? {
            LanguageAnswer::Locations { locations } => {
                Ok(locations.into_iter().map(location).collect())
            }
            _ => Err(answered_otherwise(lookup.noun())),
        }
    }

    /// Asks the client what the symbol at `at` is, or refuses when it does not navigate code.
    async fn hover(&self, at: &Spot) -> Result<Option<String>, LanguageError> {
        match self.navigate(LanguageAsk::Hover { at: place(at) }).await? {
            LanguageAnswer::Hover { text } => Ok(text),
            _ => Err(answered_otherwise("hover")),
        }
    }

    /// Asks the client for the symbols of the file at `path`, or refuses when it does not navigate code.
    async fn document_symbols(&self, path: &Path) -> Result<Vec<Symbol>, LanguageError> {
        let ask = LanguageAsk::DocumentSymbols {
            path: path.to_path_buf(),
        };
        match self.navigate(ask).await? {
            LanguageAnswer::Symbols { symbols } => Ok(symbols.into_iter().map(symbol).collect()),
            _ => Err(answered_otherwise("document symbols")),
        }
    }

    /// Asks the client for the project's symbols matching `query`, of the server of the file at `near` when it is given, or refuses when it does not navigate code.
    async fn workspace_symbols(
        &self,
        query: &str,
        near: Option<&Path>,
    ) -> Result<Vec<Symbol>, LanguageError> {
        let ask = LanguageAsk::WorkspaceSymbols {
            query: query.to_owned(),
            near: near.map(Path::to_path_buf),
        };
        match self.navigate(ask).await? {
            LanguageAnswer::Symbols { symbols } => Ok(symbols.into_iter().map(symbol).collect()),
            _ => Err(answered_otherwise("workspace symbols")),
        }
    }

    /// Asks the client for the edits renaming the symbol at `at` to `new_name`, and makes them to the texts on disk without writing them; refuses when the client does not navigate code.
    async fn rename(&self, at: &Spot, new_name: &str) -> Result<Vec<Renamed>, LanguageError> {
        let ask = LanguageAsk::Rename {
            at: place(at),
            new_name: new_name.to_owned(),
        };
        match self.navigate(ask).await? {
            LanguageAnswer::Edits { files } => {
                crate::edits::renamed(files).map_err(LanguageError::Failed)
            }
            _ => Err(answered_otherwise("rename")),
        }
    }

    /// Asks the client everything its servers have said is wrong with the project, letting it wait up to `wait` for servers still loading or checking it; refuses when it does not navigate code.
    async fn all_diagnostics(&self, wait: Duration) -> Result<Vec<Diagnostic>, LanguageError> {
        if !self.navigates.load(Ordering::Relaxed) {
            return Err(client_cannot_navigate());
        }
        let ask = LanguageAsk::WorkspaceDiagnostics {
            wait_ms: u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
        };
        match self.ask(ask, wait + GRACE).await {
            Some(LanguageAnswer::Diagnostics { diagnostics }) => Ok(diagnostics),
            Some(LanguageAnswer::Unsupported { reason }) => Err(LanguageError::Unsupported(reason)),
            Some(LanguageAnswer::NoServer { reason }) => Err(LanguageError::NoServer(reason)),
            Some(LanguageAnswer::Failed { reason }) => Err(LanguageError::Failed(reason)),
            Some(_) => Err(answered_otherwise("workspace diagnostics")),
            None => Err(LanguageError::Failed(
                "the client's language services did not answer in time".to_owned(),
            )),
        }
    }

    /// Asks the client to format the whole file at `path`, as after a write, which any client offering language services answers; or, of a client that navigates code, only the stretch `range`.
    async fn reformat(
        &self,
        path: &Path,
        range: Option<&Location>,
    ) -> Result<Option<String>, LanguageError> {
        let Some(range) = range else {
            return Ok(self.format(path).await);
        };
        let ask = LanguageAsk::FormatRange {
            range: stretch(range),
        };
        match self.navigate(ask).await? {
            LanguageAnswer::Formatted { text } => Ok(text),
            _ => Err(answered_otherwise("format range")),
        }
    }

    /// Asks the client for the code actions offered for `range`, or refuses when it does not navigate code.
    async fn code_actions(
        &self,
        range: &Location,
        only: &[String],
    ) -> Result<Vec<CodeAction>, LanguageError> {
        let ask = LanguageAsk::CodeActions {
            range: stretch(range),
            only: only.to_vec(),
        };
        match self.navigate(ask).await? {
            LanguageAnswer::Actions { actions } => Ok(actions.into_iter().map(action).collect()),
            _ => Err(answered_otherwise("code actions")),
        }
    }

    /// Asks the client for the edits applying the chosen code action makes, and makes them to the texts on disk without writing them; refuses when the client does not navigate code.
    async fn apply_code_action(
        &self,
        range: &Location,
        only: &[String],
        chosen: &Chosen,
    ) -> Result<Applied, LanguageError> {
        let ask = LanguageAsk::ApplyCodeAction {
            range: stretch(range),
            only: only.to_vec(),
            index: u32::try_from(chosen.index).unwrap_or(u32::MAX),
            title: chosen.title.clone(),
        };
        match self.navigate(ask).await? {
            LanguageAnswer::Applied { title, files } => Ok(Applied {
                title,
                files: crate::edits::renamed(files).map_err(LanguageError::Failed)?,
            }),
            _ => Err(answered_otherwise("apply code action")),
        }
    }

    /// Asks the client for the edits moving the file at `from` to `to` makes, and makes them to the texts on disk without writing them; refuses when the client does not navigate code.
    async fn rename_file(&self, from: &Path, to: &Path) -> Result<Vec<Renamed>, LanguageError> {
        let ask = LanguageAsk::WillRenameFile {
            from: from.to_path_buf(),
            to: to.to_path_buf(),
        };
        match self.navigate(ask).await? {
            LanguageAnswer::Edits { files } => {
                crate::edits::renamed(files).map_err(LanguageError::Failed)
            }
            _ => Err(answered_otherwise("rename file")),
        }
    }

    /// Tells a client that navigates code that the file at `from` is now at `to`; a client that does not is told nothing.
    async fn file_renamed(&self, from: &Path, to: &Path) {
        let ask = LanguageAsk::FileRenamed {
            from: from.to_path_buf(),
            to: to.to_path_buf(),
        };
        let _ = self.navigate(ask).await;
    }

    /// Asks the client which servers it runs and how they stand, or refuses when it does not navigate code.
    async fn status(&self) -> Result<Vec<ServerStatus>, LanguageError> {
        match self.navigate(LanguageAsk::Status {}).await? {
            LanguageAnswer::Servers { servers } => Ok(servers.into_iter().map(server).collect()),
            _ => Err(answered_otherwise("status")),
        }
    }

    /// Asks the client to restart the server named `server`, or that of the file at `near`, or all of them, or refuses when it does not navigate code.
    async fn reload(
        &self,
        server_name: Option<&str>,
        near: Option<&Path>,
    ) -> Result<Vec<ServerStatus>, LanguageError> {
        let ask = LanguageAsk::Reload {
            server: server_name.map(str::to_owned),
            near: near.map(Path::to_path_buf),
        };
        match self.navigate(ask).await? {
            LanguageAnswer::Servers { servers } => Ok(servers.into_iter().map(server).collect()),
            _ => Err(answered_otherwise("reload")),
        }
    }
}

/// `location` as the wire places a stretch.
fn stretch(location: &Location) -> Stretch {
    Stretch {
        path: location.path.clone(),
        line: location.line,
        column: location.column,
        end_line: location.end_line,
        end_column: location.end_column,
    }
}

/// The code action `info` the client offered, as the tools know it.
fn action(info: ActionInfo) -> CodeAction {
    CodeAction {
        title: info.title,
        kind: info.kind,
        preferred: info.preferred,
        disabled: info.disabled,
    }
}

/// The server `info` the client described, as the tools know it.
fn server(info: ServerInfo) -> ServerStatus {
    ServerStatus {
        name: info.name,
        languages: info.languages,
        state: info.state,
        detail: info.detail,
    }
}

/// `spot` as the wire places it.
fn place(spot: &Spot) -> Place {
    Place {
        path: spot.path.clone(),
        line: spot.line,
        column: spot.column,
    }
}

/// The stretch `stretch` the client pointed at, as the tools place it.
fn location(stretch: Stretch) -> Location {
    Location {
        path: stretch.path,
        line: stretch.line,
        column: stretch.column,
        end_line: stretch.end_line,
        end_column: stretch.end_column,
    }
}

/// The symbol `info` the client named, as the tools know it.
fn symbol(info: SymbolInfo) -> Symbol {
    Symbol {
        name: info.name,
        kind: info.kind,
        detail: info.detail,
        container: info.container,
        depth: usize::try_from(info.depth).unwrap_or(usize::MAX),
        location: location(info.location),
    }
}

/// What the model is told when the client answers a question about `what` with an answer to another kind of question.
fn answered_otherwise(what: &str) -> LanguageError {
    LanguageError::Failed(format!(
        "the client's language services answered the {what} question with something else"
    ))
}

/// What the model is told when it asks about code the language services of a client that did not say it answers such questions: only formatting and the diagnostics of named files can be asked of it.
fn client_cannot_navigate() -> LanguageError {
    LanguageError::Unsupported(
        "the client runs this conversation's language servers and is asked only to format files and report the diagnostics of named files, so it cannot answer this; `lsp` with action diagnostics and a file path still works"
            .to_owned(),
    )
}

/// The environment variable that, set to `0`, `false`, `off` or `no`, keeps every conversation on language servers of its own instead of the user's shared daemon.
#[cfg(all(feature = "lsp", unix))]
const DAEMON_VARIABLE: &str = "OMC_LSP_DAEMON";

/// The program that runs the language server daemon, once a program that can run it said so with [`share_language_servers`].
static DAEMON_PROGRAM: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Has the conversations of this process share their language servers with the user's other conversations, through the language server daemon that running `program lsp-daemon` starts; the first call counts.
///
/// Only a program that can run the daemon calls this, as the `crab` binary does with its own path, so a program embedding the harness keeps servers of its own unless it asks. It changes nothing on a system without Unix sockets, in a build without language servers, or while the environment variable `OMC_LSP_DAEMON` is `0`.
pub fn share_language_servers(program: PathBuf) {
    let _ = DAEMON_PROGRAM.set(program);
}

/// Runs the user's language server daemon until no conversation has been connected to it for ten minutes; returns at once when one is running already.
///
/// # Errors
///
/// Fails when the daemon's socket cannot be made.
#[cfg(all(feature = "lsp", unix))]
pub async fn lsp_daemon() -> std::io::Result<()> {
    omc_lsp::run_daemon().await
}

/// Refuses to run a language server daemon, which needs Unix sockets and a build with language servers.
///
/// # Errors
///
/// Always fails, saying this build has no daemon.
#[cfg(not(all(feature = "lsp", unix)))]
pub async fn lsp_daemon() -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "this build has no language server daemon",
    ))
}

/// The language services of the user's daemon for the project in `directory`, when this process shares its servers and [`DAEMON_VARIABLE`] does not turn that off.
#[cfg(all(feature = "lsp", unix))]
fn shared_servers(directory: &Path, trusted: bool) -> Option<Arc<dyn LanguageService>> {
    let program = DAEMON_PROGRAM.get()?;
    let off = std::env::var(DAEMON_VARIABLE).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "off" | "no"
        )
    });
    if off {
        return None;
    }
    Some(omc_lsp::DaemonLanguages::shared(
        directory,
        trusted,
        program.clone(),
    ))
}

/// No shared language services, on a system without Unix sockets.
#[cfg(all(feature = "lsp", not(unix)))]
fn shared_servers(_directory: &Path, _trusted: bool) -> Option<Arc<dyn LanguageService>> {
    None
}

/// The language servers the harness runs itself for the project in `directory`, when it was built with them: those of the user's language server daemon, shared with every other conversation in the same root, when the process shares its servers (see [`share_language_servers`]), otherwise servers of the conversation's own.
///
/// A language server loads the project, which for some languages runs the project's own build scripts. So the servers start only once the agent writes a file, which the person running it allowed, unless they trust the agent with everything (`trusted`): then the servers of the languages the project is written in start now, so that they are ready when the agent first writes a file.
#[cfg(feature = "lsp")]
pub(crate) fn own_servers(directory: &Path, trusted: bool) -> Option<Arc<dyn LanguageService>> {
    if let Some(shared) = shared_servers(directory, trusted) {
        return Some(shared);
    }
    let servers = omc_lsp::Servers::new(directory);
    if trusted {
        servers.warm();
    }
    Some(Arc::new(servers))
}

/// No language servers of the harness's own, since it was built without them.
#[cfg(not(feature = "lsp"))]
pub(crate) fn own_servers(_directory: &Path, _trusted: bool) -> Option<Arc<dyn LanguageService>> {
    None
}

/// Whether a server of the harness's own is installed for a language the project in `directory` is written in, as the files at its root say.
#[cfg(feature = "lsp")]
pub(crate) fn project_has_server(directory: &Path) -> bool {
    omc_lsp::default_specs()
        .iter()
        .any(|spec| spec.is_used_in(directory) && spec.is_installed())
}

/// No server of the harness's own is installed, since it was built without them.
#[cfg(not(feature = "lsp"))]
pub(crate) fn project_has_server(_directory: &Path) -> bool {
    false
}

#[cfg(test)]
/// Tests for asking the client.
mod tests {
    use omc_wire::Severity;

    use super::*;

    /// A question goes out as an event under a ticket, and the answer under that ticket comes back.
    #[tokio::test]
    async fn the_client_answers_under_the_ticket() {
        let (out, mut events) = tokio::sync::mpsc::unbounded_channel();
        let languages = Arc::new(ClientLanguages::new(out));
        let answering = languages.clone();
        let client = tokio::spawn(async move {
            let Some(Event::Language(request)) = events.recv().await else {
                panic!("no language request");
            };
            let LanguageAsk::Diagnostics { paths, wait_ms } = request.ask else {
                panic!("not a diagnostics request");
            };
            assert_eq!(wait_ms, 3000);
            answering.answer(
                request.ticket,
                LanguageAnswer::Diagnostics {
                    diagnostics: vec![Diagnostic {
                        path: paths[0].clone(),
                        line: 1,
                        column: 1,
                        severity: Severity::Error,
                        message: "bad".into(),
                        source: None,
                        code: None,
                    }],
                },
            );
        });
        let found = languages
            .diagnostics(&[PathBuf::from("/w/a.rs")], Duration::from_secs(3))
            .await;
        client.await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].message, "bad");
    }

    /// Questions about code are refused at once without asking the client, since the wire does not carry them, saying that the diagnostics of a file still work.
    #[tokio::test]
    async fn navigation_is_refused_without_asking_the_client() {
        let (out, mut events) = tokio::sync::mpsc::unbounded_channel();
        let languages = ClientLanguages::new(out);
        let at = Spot {
            path: PathBuf::from("/w/a.rs"),
            line: 1,
            column: 1,
        };
        let Err(LanguageError::Unsupported(reason)) =
            languages.locate(Lookup::References, &at).await
        else {
            panic!("navigation was not refused");
        };
        assert!(
            reason.contains("diagnostics and a file path still works"),
            "{reason}"
        );
        assert!(languages.rename(&at, "b").await.is_err());
        assert!(
            languages
                .all_diagnostics(Duration::from_secs(1))
                .await
                .is_err()
        );
        assert!(events.try_recv().is_err());
    }

    /// A client that said it navigates code is asked about it under a ticket, and its places, hovers and refusals come back as the tools know them.
    #[tokio::test]
    async fn a_navigating_client_is_asked_about_code() {
        let (out, mut events) = tokio::sync::mpsc::unbounded_channel();
        let languages = Arc::new(ClientLanguages::new(out));
        languages.set_navigation(true);
        let answering = languages.clone();
        let client = tokio::spawn(async move {
            let Some(Event::Language(request)) = events.recv().await else {
                panic!("no references request");
            };
            let LanguageAsk::References { at } = request.ask else {
                panic!("not a references request: {:?}", request.ask);
            };
            assert_eq!((at.line, at.column), (2, 5));
            answering.answer(
                request.ticket,
                LanguageAnswer::Locations {
                    locations: vec![Stretch {
                        path: at.path.clone(),
                        line: 7,
                        column: 3,
                        end_line: 7,
                        end_column: 8,
                    }],
                },
            );
            let Some(Event::Language(request)) = events.recv().await else {
                panic!("no hover request");
            };
            answering.answer(
                request.ticket,
                LanguageAnswer::Unsupported {
                    reason: "no hovers here".into(),
                },
            );
        });
        let at = Spot {
            path: PathBuf::from("/w/a.rs"),
            line: 2,
            column: 5,
        };
        let found = languages.locate(Lookup::References, &at).await.unwrap();
        assert_eq!(
            (found[0].line, found[0].column, found[0].end_column),
            (7, 3, 8)
        );
        assert_eq!(
            languages.hover(&at).await,
            Err(LanguageError::Unsupported("no hovers here".into()))
        );
        client.await.unwrap();
    }

    /// A client that does not answer in time is given up on, with no diagnostics and no formatting, and a late answer is dropped.
    #[tokio::test(start_paused = true)]
    async fn a_silent_client_is_given_up_on() {
        let (out, _events) = tokio::sync::mpsc::unbounded_channel();
        let languages = ClientLanguages::new(out);
        let found = languages
            .diagnostics(&[PathBuf::from("/w/a.rs")], Duration::from_secs(3))
            .await;
        assert!(found.is_empty());
        assert_eq!(languages.format(Path::new("/w/a.rs")).await, None);
        languages.answer(1, LanguageAnswer::Formatted { text: None });
        assert!(languages.tickets.is_empty());
    }

    /// A client that did not say it answers questions about code has none, one that did has them, and a folder with none of the files that name a language has no server of the harness's own.
    #[test]
    fn knows_whether_a_language_server_can_be_asked() {
        let (out, _events) = tokio::sync::mpsc::unbounded_channel();
        let languages = ClientLanguages::new(out);
        assert!(!languages.navigates());
        languages.set_navigation(true);
        assert!(languages.navigates());
        let empty = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../build/tests/omc-session/no-language");
        std::fs::create_dir_all(&empty).unwrap();
        assert!(!project_has_server(&empty));
    }
}
