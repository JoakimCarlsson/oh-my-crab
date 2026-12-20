//! The initial values of config options a client passes when it sets a session up: found for a new session before it is opened, and applied to a saved one after.

use std::path::Path;
use std::time::Duration;

use omc_wire::{Command, Event, Setting};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};

use super::config::{self, Initial, Target};
use super::rpc::RpcError;

/// How long a change of a setting is waited for before the entry that asked for it is left unapplied.
const PATIENCE: Duration = Duration::from_secs(30);

/// What a new session is opened with so that it starts with the initial values that can be given.
#[derive(Debug, Default, Eq, PartialEq)]
pub(super) struct Starting {
    /// The model, when the flags or an entry name one.
    pub(super) model: Option<String>,
    /// The values of the other settings that were asked for, by id.
    pub(super) defaults: Vec<(String, String)>,
}

/// The initial config option values in the `configOptions` of the parameters of a session setup request.
///
/// # Errors
///
/// Fails with invalid parameters when `configOptions` is not an array or an entry in it is malformed; see [`config::initial_options`].
pub(super) fn initial_of(params: &serde_json::Value) -> Result<Vec<Initial>, RpcError> {
    match params.get("configOptions").filter(|value| !value.is_null()) {
        None => Ok(Vec::new()),
        Some(value) => config::initial_options(
            value
                .as_array()
                .ok_or_else(|| RpcError::invalid_params("configOptions is an array"))?,
        ),
    }
}

/// The model and defaults to open a new session with for the `initial` entries, going through them in order: an entry names an option and a value that the conversation would offer, with the model and defaults of the entries before it, or it is ignored, as the protocol says, so an earlier entry such as the model can change what a later one such as the effort allows.
///
/// # Errors
///
/// Fails when what a conversation opened with `provider` and `model` would offer cannot be found, which is when the provider or the model is unknown.
pub(super) async fn starting(
    provider: &str,
    model: Option<String>,
    cwd: &Path,
    initial: &[Initial],
    boolean: bool,
) -> Result<Starting, RpcError> {
    let mut starting = Starting {
        model,
        defaults: Vec::new(),
    };
    if initial.is_empty() {
        return Ok(starting);
    }
    let mut offered = offer(provider, &starting, cwd).await?.settings;
    for entry in initial {
        let Ok((setting, value)) = config::resolve(
            &offered,
            &Target::Id(entry.id.clone()),
            &entry.value,
            boolean,
        ) else {
            continue;
        };
        let mut next = Starting {
            model: starting.model.clone(),
            defaults: starting.defaults.clone(),
        };
        if setting.category == "model" {
            next.model = Some(value);
        } else {
            next.defaults.retain(|(id, _)| *id != setting.id);
            next.defaults.push((setting.id.clone(), value));
        }
        if let Ok(found) = offer(provider, &next, cwd).await {
            offered = found.settings;
            starting = next;
        }
    }
    Ok(starting)
}

/// What a conversation opened with `provider`, `starting` and the folder `cwd` would offer.
///
/// # Errors
///
/// Fails with the reason the harness gives.
async fn offer(
    provider: &str,
    starting: &Starting,
    cwd: &Path,
) -> Result<omc_wire::Offered, RpcError> {
    let (provider, model) = (provider.to_owned(), starting.model.clone());
    let (cwd, defaults) = (cwd.to_path_buf(), starting.defaults.clone());
    tokio::task::spawn_blocking(move || {
        omc_session::options(&provider, model, &cwd, None, &defaults)
    })
    .await
    .map_err(|error| RpcError::internal(error.to_string()))?
    .map_err(RpcError::internal)
}

/// Gives the open conversation, whose harness takes `commands` and reports on `events`, the `initial` values, in order, waiting for the harness to report each change before the next entry, which is checked against the settings as they are then. An entry that names no option, a value the option does not allow, or one the option has already is ignored, and so is one the harness refuses or does not report in time. The settings that result are left in `settings`; whatever else the harness reports meanwhile is kept in `backlog`, to be taken in order afterwards.
pub(super) async fn apply(
    commands: &UnboundedSender<Command>,
    events: &mut UnboundedReceiver<Event>,
    settings: &mut Vec<Setting>,
    backlog: &mut Vec<Event>,
    initial: &[Initial],
    boolean: bool,
) {
    for entry in initial {
        let Ok((setting, value)) = config::resolve(
            settings,
            &Target::Id(entry.id.clone()),
            &entry.value,
            boolean,
        ) else {
            continue;
        };
        if setting.current == value {
            continue;
        }
        let command = Command::Set {
            setting: setting.id.clone(),
            value,
        };
        if commands.send(command).is_err() {
            return;
        }
        let waited = tokio::time::timeout(PATIENCE, async {
            while let Some(event) = events.recv().await {
                match event {
                    Event::Settings(changed) => return Some(changed),
                    Event::Failed(_) => return None,
                    other => backlog.push(other),
                }
            }
            None
        })
        .await;
        if let Ok(Some(changed)) = waited {
            *settings = changed;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omc_wire::Pick;
    use tokio::sync::mpsc::unbounded_channel;

    use super::super::config::Requested;

    /// A setting with the picks given and the first as its value.
    fn setting(id: &str, category: &str, picks: &[&str]) -> Setting {
        Setting {
            id: id.to_owned(),
            category: category.to_owned(),
            name: id.to_owned(),
            current: picks[0].to_owned(),
            picks: picks
                .iter()
                .map(|value| Pick {
                    value: (*value).to_owned(),
                    name: (*value).to_owned(),
                    description: String::new(),
                })
                .collect(),
        }
    }

    /// An initial value of a pick.
    fn pick(id: &str, value: &str) -> Initial {
        Initial {
            id: id.to_owned(),
            value: Requested::Text(value.to_owned()),
        }
    }

    /// Entries are applied in order, each checked against the settings the one before left; a value the option has, an unknown option, a value that is not allowed, a switch given a pick and a change the harness refuses are skipped; and what the harness says meanwhile is kept.
    #[tokio::test]
    async fn initial_values_are_applied_in_order() {
        let (commands, mut received) = unbounded_channel();
        let (sent, mut events) = unbounded_channel();
        let mut settings = vec![
            setting("model", "model", &["m1", "m2"]),
            setting("effort", "thought_level", &["low", "high"]),
            setting("memory", "memory", &["on", "off"]),
        ];
        let mut state = settings.clone();
        let harness = tokio::spawn(async move {
            let mut asked = Vec::new();
            while let Some(command) = received.recv().await {
                let Command::Set { setting, value } = command else {
                    panic!("not a Set");
                };
                asked.push((setting.clone(), value.clone()));
                let _ = sent.send(Event::Said("meanwhile".to_owned()));
                if setting == "effort" {
                    let _ = sent.send(Event::Failed("refused".to_owned()));
                    continue;
                }
                for kept in state.iter_mut().filter(|kept| kept.id == setting) {
                    kept.current.clone_from(&value);
                }
                let _ = sent.send(Event::Settings(state.clone()));
            }
            asked
        });
        let mut backlog = Vec::new();
        let initial = [
            pick("model", "m2"),
            pick("model", "m2"),
            pick("nope", "x"),
            pick("effort", "high"),
            pick("effort", "medium"),
            Initial {
                id: "memory".to_owned(),
                value: Requested::Flag(false),
            },
        ];
        apply(
            &commands,
            &mut events,
            &mut settings,
            &mut backlog,
            &initial,
            true,
        )
        .await;
        drop(commands);
        let asked = harness.await.unwrap();
        assert_eq!(
            asked,
            vec![
                ("model".to_owned(), "m2".to_owned()),
                ("effort".to_owned(), "high".to_owned()),
                ("memory".to_owned(), "off".to_owned()),
            ]
        );
        assert_eq!(settings[0].current, "m2");
        assert_eq!(settings[1].current, "low");
        assert_eq!(settings[2].current, "off");
        assert_eq!(backlog.len(), 3);
        assert!(matches!(backlog[0], Event::Said(_)));
    }

    /// Nothing asked for opens a new session as the flags say, without asking what it would offer, and an unknown provider fails when something is.
    #[tokio::test]
    async fn a_new_session_starts_as_the_flags_say() {
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));
        let found = starting("claude", Some("m".to_owned()), cwd, &[], false)
            .await
            .unwrap();
        assert_eq!(found.model.as_deref(), Some("m"));
        assert!(found.defaults.is_empty());
        let error = starting("no-such-provider", None, cwd, &[pick("a", "b")], false)
            .await
            .unwrap_err();
        assert_eq!(error.code, super::super::rpc::INTERNAL_ERROR);
        let ignored = starting(
            "claude",
            None,
            cwd,
            &[pick("nope", "x"), pick("effort", "nonsense")],
            false,
        )
        .await
        .unwrap();
        assert_eq!(ignored, Starting::default());
    }

    /// An effort the conversation would offer is a default of the new session, found from what the harness says it offers.
    #[tokio::test]
    async fn an_offered_effort_becomes_a_default() {
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));
        let offered = omc_session::options("claude", None, cwd, None, &[]).unwrap();
        let effort = offered
            .settings
            .iter()
            .find(|setting| setting.id == "effort")
            .unwrap();
        let other = effort
            .picks
            .iter()
            .find(|pick| pick.value != effort.current)
            .unwrap();
        let found = starting("claude", None, cwd, &[pick("effort", &other.value)], false)
            .await
            .unwrap();
        assert_eq!(
            found.defaults,
            vec![("effort".to_owned(), other.value.clone())]
        );
    }
}
