//! Requests about a session that need no turn: what a session would offer, found without starting one, and naming one.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::Acp;
use super::actor::Control;
use super::config;
use super::content::additional_directories;
use super::rpc::{RESOURCE_NOT_FOUND, RpcError};
use super::session::{Sessions, controls_of, provider_of, session_id};

/// How long crab is waited for to report a new name before the request that asked for it fails.
const NAMING_PATIENCE: Duration = Duration::from_secs(30);

/// Handles `session/options`: the config options, and the mode state for clients that predate them, that a session set up as `params` say would start with, found without opening a conversation: no hook runs, no language or tool server starts and nothing is saved. For a new session they are what a conversation opened with the provider and model of the flags in the folder `cwd` offers; with a `sessionId`, what the saved session was last offered, with the choices made in it, which is what loading it would show. `boolean` says whether the client takes boolean options.
///
/// # Errors
///
/// Fails with invalid parameters when `cwd` is missing or not absolute, or `additionalDirectories` is not, with [`RESOURCE_NOT_FOUND`] when the session named is not saved, with [`super::rpc::AUTH_REQUIRED`] when there is no provider to ask, and otherwise with the reason the harness gives.
pub(super) async fn options(acp: &Acp, params: &Value, boolean: bool) -> Result<Value, RpcError> {
    let cwd = params
        .get("cwd")
        .and_then(Value::as_str)
        .map(Path::new)
        .filter(|cwd| cwd.is_absolute())
        .ok_or_else(|| RpcError::invalid_params("cwd must be an absolute path"))?
        .to_path_buf();
    additional_directories(params.get("additionalDirectories"))?;
    let saved = params
        .get("sessionId")
        .filter(|id| !id.is_null())
        .map(|id| {
            id.as_str()
                .map(str::to_owned)
                .ok_or_else(|| RpcError::invalid_params("sessionId must be a string"))
        })
        .transpose()?;
    let settings = match saved {
        Some(id) => saved_settings(&id, &cwd, acp).await?,
        None => offered(acp, &cwd).await?,
    };
    let mut result = json!({});
    config::add_state(&mut result, &settings, boolean);
    if let Some(result) = result.as_object_mut() {
        result.remove("models");
    }
    Ok(result)
}

/// What a conversation opened as the flags say in `cwd` would offer.
///
/// # Errors
///
/// Fails when no provider can be named, or with the reason the harness gives.
async fn offered(acp: &Acp, cwd: &Path) -> Result<Vec<omc_wire::Setting>, RpcError> {
    let provider = provider_of(acp)?;
    let (model, cwd) = (acp.model.clone(), cwd.to_path_buf());
    tokio::task::spawn_blocking(move || omc_session::options(&provider, model, &cwd, None, &[]))
        .await
        .map_err(|error| RpcError::internal(error.to_string()))?
        .map(|offered| offered.settings)
        .map_err(RpcError::internal)
}

/// What the saved session `id` was last offered, with the choices made in it; what a conversation opened afresh in `cwd` would offer when it was saved before the harness kept that.
///
/// # Errors
///
/// Fails with [`RESOURCE_NOT_FOUND`] when no session is saved under `id`, and otherwise with the reason the harness gives.
async fn saved_settings(
    id: &str,
    cwd: &Path,
    acp: &Acp,
) -> Result<Vec<omc_wire::Setting>, RpcError> {
    let named = id.to_owned();
    let found = tokio::task::spawn_blocking(move || {
        let listed = omc_session::conversations(None, None)?;
        if !listed.iter().any(|saved| saved.id == named) {
            return Ok(None);
        }
        omc_session::history(&named, None).map(|saved| Some(saved.offered))
    })
    .await
    .map_err(|error| RpcError::internal(error.to_string()))?
    .map_err(RpcError::internal)?;
    match found {
        None => Err(RpcError::new(
            RESOURCE_NOT_FOUND,
            format!("no session is saved under {id}"),
        )),
        Some(kept) if kept.is_empty() => offered(acp, cwd).await,
        Some(kept) => Ok(kept),
    }
}

/// Handles `session/set_title`: names the session `title` and answers with the name stored, which is the title with its runs of white space folded to one space and its ends trimmed. A session open on this connection is renamed through its harness, and the answer waits for it to report the name; a session that is only saved is renamed in its file, which needs nobody to have it open.
///
/// # Errors
///
/// Fails with invalid parameters when the parameters lack a session id and a title, or the title is empty once normalized, with [`RESOURCE_NOT_FOUND`] when no session is saved under the id, and otherwise with the reason, such as that another process has the session open.
pub(super) async fn set_title(sessions: &Sessions, params: &Value) -> Result<Value, RpcError> {
    let id = session_id(params)?;
    let title = params
        .get("title")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("title is missing or not a string"))?;
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if title.is_empty() {
        return Err(RpcError::invalid_params("a title cannot be empty"));
    }
    let stored = match controls_of(sessions, &id) {
        Ok(controls) => {
            let (done, named) = oneshot::channel();
            controls
                .send(Control::Rename { title, done })
                .map_err(|_| RpcError::internal("the session has ended"))?;
            tokio::time::timeout(NAMING_PATIENCE, named)
                .await
                .map_err(|_| RpcError::internal("crab did not report the new name in time"))?
                .unwrap_or_else(|_| {
                    Err(RpcError::internal("the session ended before it was named"))
                })?
        }
        Err(_) => rename_saved(id, title).await?,
    };
    Ok(json!({ "title": stored }))
}

/// Names the saved session `id` `title`, in its file.
///
/// # Errors
///
/// Fails with [`RESOURCE_NOT_FOUND`] when nothing is saved under `id`, and with the reason when another process has it open or the name cannot be written.
async fn rename_saved(id: String, title: String) -> Result<String, RpcError> {
    tokio::task::spawn_blocking(move || {
        let listed = omc_session::conversations(None, None)?;
        let Some(saved) = listed.iter().find(|saved| saved.id == id) else {
            return Ok(Err(id));
        };
        if saved.open {
            return Err(format!(
                "{id} is open in another process, which has to name it"
            ));
        }
        omc_session::rename(&id, None, &title).map(|()| Ok(title))
    })
    .await
    .map_err(|error| RpcError::internal(error.to_string()))?
    .map_err(RpcError::internal)?
    .map_err(|id| {
        RpcError::new(
            RESOURCE_NOT_FOUND,
            format!("no session is saved under {id}"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Options need an absolute folder, valid additional directories and a session id that is a string, and name no session that is not saved.
    #[tokio::test]
    async fn options_are_checked_before_anything_is_started() {
        let acp = Acp::default();
        for params in [
            json!({}),
            json!({"cwd":"relative"}),
            json!({"cwd":"/w","additionalDirectories":["relative"]}),
            json!({"cwd":"/w","sessionId":3}),
        ] {
            let error = options(&acp, &params, false).await.unwrap_err();
            assert_eq!(error.code, super::super::rpc::INVALID_PARAMS, "{params}");
        }
    }

    /// A title needs a session id and some text, and a session that is open on neither the connection nor disk under that id is not found; the title that is empty once folded is refused first.
    #[tokio::test]
    async fn titles_are_checked() {
        let sessions = Sessions::default();
        for params in [
            json!({"title":"x"}),
            json!({"sessionId":"s"}),
            json!({"sessionId":"s","title":3}),
            json!({"sessionId":"s","title":" \n\t "}),
        ] {
            let error = set_title(&sessions, &params).await.unwrap_err();
            assert_eq!(error.code, super::super::rpc::INVALID_PARAMS, "{params}");
        }
    }

    /// A session open on the connection is renamed through it, with the title folded, and answered with the name it reports.
    #[tokio::test]
    async fn an_open_session_is_renamed_through_its_harness() {
        let sessions = Sessions::default();
        let (controls, mut requests) = tokio::sync::mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let Some(Control::Rename { title, done }) = requests.recv().await else {
                panic!("not a rename");
            };
            let _ = done.send(Ok(title));
        });
        super::super::session::insert_for_test(&sessions, "open", controls, task);
        let result = set_title(
            &sessions,
            &json!({"sessionId":"open","title":"  Fix \n the   bug "}),
        )
        .await
        .unwrap();
        assert_eq!(result, json!({"title":"Fix the bug"}));
    }
}
