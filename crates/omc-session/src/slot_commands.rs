//! The commands that read and change the model slots and presets, and the conversation's model named by a slot.

use omc_providers::{Effort, Provider};
use omc_wire::{Event, SlotScope};

use super::Session;
use crate::settings::{EFFORT, MODEL};
use crate::slots::{self, Layers, Named};

/// The model `value` names for a conversation of `provider` whose models are `listed` and whose model is `current`, when there is one, and the effort it asks for: the model of the slot `@name` names, which is `current` for a slot left to it, or `value` as it is when it names no slot. `@main` names the model the files set for `main`, which a conversation opened without a model starts with.
///
/// A slot's selector naming `provider` before a `/` is taken without it, unless `listed` holds it whole.
///
/// # Errors
///
/// Fails, saying why, when the slot does not exist or its selector is not valid, when it is left to a model there is not yet, or when it names a model of another provider.
pub(crate) fn conversation_model(
    layers: &Layers,
    provider: Provider,
    listed: &[String],
    current: Option<&str>,
    value: &str,
) -> Result<(String, Option<Effort>), String> {
    let value = value.trim();
    if !value.starts_with('@') {
        return Ok((value.to_owned(), None));
    }
    let Named::Slot(name) = slots::parse_named(value)? else {
        return Ok((value.to_owned(), None));
    };
    let selector = if name == slots::MAIN {
        layers.default_model()?
    } else {
        layers.model_of(&name)?
    };
    let Some(selector) = selector else {
        return current
            .map(|current| (current.to_owned(), None))
            .ok_or_else(|| format!("@{name} sets no model, and the conversation has none yet"));
    };
    if listed
        .iter()
        .any(|id| id.eq_ignore_ascii_case(&selector.model))
    {
        return Ok((selector.model, selector.effort));
    }
    match selector.model.split_once('/') {
        Some((prefix, rest)) if Provider::from_id(prefix) == Some(provider) => {
            Ok((rest.to_owned(), selector.effort))
        }
        Some((prefix, _)) if Provider::from_id(prefix).is_some() => Err(format!(
            "@{name} names {}, a model of {prefix}; the conversation's model must be one of {}",
            selector.model,
            provider.def().id
        )),
        _ => Ok((selector.model, selector.effort)),
    }
}

impl Session {
    /// The slots as they stand, with the model each resolves to for the conversation's provider (set, recommended or the conversation's own), and for each provider the reader can use or a file names, its assignment and the model a conversation of it uses, recommended ones included, before any conversation is open too.
    pub(super) fn slots_event(&self) -> Event {
        let layers = self.shared.slot_layers();
        let main = self.shared.model();
        let ids: Vec<String> = self
            .shared
            .usable_providers()
            .iter()
            .map(|provider| provider.def().id.to_owned())
            .collect();
        let main_name = main.as_ref().map(|(_, model)| model.as_str());
        Event::Slots(layers.infos(main_name, &ids))
    }

    /// The presets as they stand.
    pub(super) fn presets_event(&self) -> Event {
        Event::Presets(slots::preset_infos(&self.shared.slot_layers().presets()))
    }

    /// Tells the client the slots after `changed`, the outcome of a change to them, or why it failed.
    fn after_slots(&self, changed: Result<(), String>) {
        self.say(match changed {
            Ok(()) => self.slots_event(),
            Err(reason) => Event::Failed(reason),
        });
    }

    /// Tells the client the presets after `changed`, the outcome of a change to them, or why it failed.
    fn after_presets(&self, changed: Result<(), String>) {
        self.say(match changed {
            Ok(()) => self.presets_event(),
            Err(reason) => Event::Failed(reason),
        });
    }

    /// Sets the assignment of `provider`, or the any-provider one when it is nothing, of the slot `name` in the file of `scope` to `model` and `backups`, and tells the client the slots.
    pub(super) fn set_slot(
        &self,
        name: &str,
        scope: SlotScope,
        provider: Option<&str>,
        model: Option<String>,
        backups: Vec<String>,
    ) {
        let provider = provider.map(str::trim).filter(|id| !id.is_empty());
        let changed =
            self.shared
                .slot_files()
                .set_slot(scope, name.trim(), provider, model, backups);
        self.after_slots(changed);
    }

    /// Takes the assignment of `provider`, or the any-provider one when it is nothing, of the slot `name` out of the file of `scope`, and tells the client the slots.
    pub(super) fn clear_slot(&self, name: &str, scope: SlotScope, provider: Option<&str>) {
        let provider = provider.map(str::trim).filter(|id| !id.is_empty());
        let changed = self
            .shared
            .slot_files()
            .clear_slot(scope, name.trim(), provider);
        self.after_slots(changed);
    }

    /// Saves every slot as it stands, with `effort` or else the conversation's, as the preset `name`, and tells the client the presets.
    pub(super) fn save_preset(&self, name: &str, effort: Option<String>) {
        let effort = effort
            .map(|effort| effort.trim().to_owned())
            .filter(|effort| !effort.is_empty())
            .or_else(|| {
                self.shared
                    .effort_now()
                    .map(|effort| effort.as_str().to_owned())
            });
        let preset = self.shared.slot_layers().snapshot(effort);
        let changed = self.shared.slot_files().save_preset(name.trim(), preset);
        self.after_presets(changed);
    }

    /// Takes the preset `name` out of the user's file, and tells the client the presets.
    pub(super) fn delete_preset(&self, name: &str) {
        let changed = self.shared.slot_files().delete_preset(name.trim());
        self.after_presets(changed);
    }

    /// Sets every slot of the file of `scope` to those of the preset `name`, then the conversation's effort to the preset's, and its model to the preset's `main` slot when it sets one, while a conversation is open; tells the client the slots.
    pub(super) async fn apply_preset(&mut self, name: &str, scope: SlotScope) {
        let name = name.trim();
        let Some(preset) = self.shared.slot_layers().presets().remove(name) else {
            return self.say(Event::Failed(format!("there is no preset {name}")));
        };
        if let Err(reason) = self.shared.slot_files().apply_preset(scope, &preset) {
            return self.say(Event::Failed(reason));
        }
        self.say(self.slots_event());
        if self.open.is_none() {
            return;
        }
        if preset.slots.get(slots::MAIN).is_some_and(|main| {
            main.any.model.is_some()
                || main
                    .providers
                    .values()
                    .any(|assignment| assignment.model.is_some())
        }) {
            self.set(MODEL, &format!("@{}", slots::MAIN)).await;
        }
        if let Some(effort) = &preset.effort {
            self.set(EFFORT, effort).await;
        }
    }

    /// The model `value` names for the open conversation and the effort it asks for, as [`conversation_model`] finds it.
    ///
    /// # Errors
    ///
    /// Same as [`conversation_model`]; also fails when no conversation is open and `value` names a slot.
    pub(super) fn conversation_model(
        &self,
        value: &str,
    ) -> Result<(String, Option<Effort>), String> {
        let Some((provider, current)) = self.shared.model() else {
            return Ok((value.trim().to_owned(), None));
        };
        conversation_model(
            &self
                .shared
                .slot_layers()
                .for_provider(Some(provider.def().id)),
            provider,
            &self.shared.models_listed(),
            Some(&current),
            value,
        )
    }
}

#[cfg(test)]
/// Tests of naming the conversation's model by a slot.
mod tests {
    use super::*;
    use crate::slots::{Assignment, SlotEntry, SlotsFile};

    /// Layers whose user file sets `fast` to `model`.
    fn fast(model: &str) -> Layers {
        let mut user = SlotsFile::default();
        user.slots.insert(
            slots::FAST.to_owned(),
            SlotEntry::any(Assignment {
                model: Some(model.to_owned()),
                backups: Vec::new(),
            }),
        );
        Layers {
            user,
            ..Layers::default()
        }
    }

    /// A slot's model of the conversation's provider is taken without the provider, with its effort; a plain model is kept as it is; a slot left to main keeps the model in use; another provider's model and an unknown slot fail.
    #[test]
    fn slots_name_the_conversation_model() {
        let layers = fast("claude/haiku:low");
        assert_eq!(
            conversation_model(&layers, Provider::Claude, &[], Some("opus"), "@fast").unwrap(),
            ("haiku".to_owned(), Some(Effort::Low))
        );
        assert_eq!(
            conversation_model(&layers, Provider::Claude, &[], Some("opus"), "sonnet").unwrap(),
            ("sonnet".to_owned(), None)
        );
        assert_eq!(
            conversation_model(&layers, Provider::Claude, &[], Some("opus"), "@vision").unwrap(),
            ("opus".to_owned(), None)
        );
        assert!(conversation_model(&layers, Provider::Claude, &[], None, "@vision").is_err());
        let error =
            conversation_model(&layers, Provider::Codex, &[], Some("gpt"), "@fast").unwrap_err();
        assert!(error.contains("a model of claude"), "{error}");
        let error =
            conversation_model(&layers, Provider::Claude, &[], Some("opus"), "@nope").unwrap_err();
        assert!(error.contains("no model slot @nope"), "{error}");
        let listed = vec!["claude/haiku".to_owned()];
        assert_eq!(
            conversation_model(&layers, Provider::Claude, &listed, Some("opus"), "@fast")
                .unwrap()
                .0,
            "claude/haiku"
        );
    }

    /// A conversation that is not opened, with its logins in `home` and the user's slots in `slots`, as the models page of a client starts one to read the slots.
    fn unopened(home: &std::path::Path, slots: &std::path::Path) -> Session {
        let (out, _events) = tokio::sync::mpsc::unbounded_channel();
        let (ended, _finished) = tokio::sync::mpsc::unbounded_channel();
        let shared = crate::shared::Shared::new(out);
        shared.set_home(Some(home.to_owned()));
        shared.set_slot_files(slots::SlotFiles {
            user: Some(slots.to_owned()),
            project: None,
        });
        Session {
            shared,
            history: Vec::new(),
            journal: None,
            open: None,
            running: None,
            turns: 0,
            resets_at_start: 0,
            ended,
            trust_tickets: 0,
            idle: None,
            snapshots: None,
            turn_id: None,
            put_back: None,
        }
    }

    /// The entry of `provider` in the slot `name` of `slots`.
    fn entry<'a>(
        slots: &'a [omc_wire::SlotInfo],
        name: &str,
        provider: &str,
    ) -> &'a omc_wire::SlotProvider {
        slots
            .iter()
            .find(|slot| slot.name == name)
            .and_then(|slot| slot.providers.iter().find(|held| held.provider == provider))
            .unwrap_or_else(|| panic!("no {provider} entry for {name}"))
    }

    /// With no conversation open, signed in to Claude and Codex, and the user's file setting only `fast` for Claude, the slots a client reads give Claude's `routine` and `review` the recommended models and its `fast` the user's, each with where it comes from, and leave `vision` to main.
    #[test]
    fn slots_read_before_opening_show_what_each_provider_uses() {
        let dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../build/tests/omc-session/slot-commands/unopened");
        let _ = std::fs::remove_dir_all(&dir);
        let home = dir.join("home");
        std::fs::create_dir_all(&home).unwrap();
        omc_auth::save_key("claude", Some("test"), Some(home.clone())).unwrap();
        omc_auth::save_key("codex", Some("test"), Some(home.clone())).unwrap();
        let file = dir.join("slots.json");
        std::fs::write(
            &file,
            r#"{"slots":{"fast":{"providers":{"claude":{"model":"claude/claude-haiku-5-5"}}}}}"#,
        )
        .unwrap();
        let Event::Slots(slots) = unopened(&home, &file).slots_event() else {
            panic!("no slots");
        };
        let routine = entry(&slots, slots::ROUTINE, "claude");
        assert_eq!(routine.model, None);
        assert_eq!(routine.source, Some(omc_wire::SlotSource::Recommended));
        assert_eq!(
            routine.resolved.as_deref(),
            Some("claude/claude-sonnet-5-5")
        );
        let review = entry(&slots, slots::REVIEW, "claude");
        assert_eq!(review.source, Some(omc_wire::SlotSource::Recommended));
        assert_eq!(review.resolved.as_deref(), Some("claude/claude-opus-5-5"));
        let fast = entry(&slots, slots::FAST, "claude");
        assert_eq!(fast.model.as_deref(), Some("claude/claude-haiku-5-5"));
        assert_eq!(fast.source, Some(omc_wire::SlotSource::User));
        assert_eq!(fast.resolved.as_deref(), Some("claude/claude-haiku-5-5"));
        assert_eq!(fast.recommended.as_deref(), Some("claude/claude-haiku-5-5"));
        let vision = entry(&slots, slots::VISION, "claude");
        assert_eq!(vision.source, Some(omc_wire::SlotSource::Main));
        assert_eq!(vision.resolved, None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
