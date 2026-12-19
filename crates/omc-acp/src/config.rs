//! Crab's settings as ACP shows them: config options, session modes and models, and what changing one of them takes.

use omc_wire::{Pick, Setting};
use serde_json::{Map, Value, json};

use super::rpc::RpcError;

/// The category of the setting that picks the session's mode.
const MODE: &str = "mode";

/// The category of the setting that picks the model.
const MODEL: &str = "model";

/// What a request to change a setting names it by.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Target {
    /// The id of the setting, as a config option is named.
    Id(String),
    /// The category of the setting, as the mode and model methods name theirs.
    Category(&'static str),
}

impl Target {
    /// The target of `session/set_mode`: the setting of the mode category.
    pub(super) const MODE: Self = Self::Category(MODE);

    /// The target of `session/set_model`: the setting of the model category.
    pub(super) const MODEL: Self = Self::Category(MODEL);
}

/// The ACP category of `setting`: `mode`, `model` and `thought_level` as they are, any other category under the `_crab_` prefix that ACP leaves free for custom use, and none for a setting without one.
fn category(setting: &Setting) -> Option<String> {
    match setting.category.as_str() {
        "" => None,
        known @ ("mode" | "model" | "thought_level") => Some(known.to_owned()),
        other => Some(format!("_crab_{other}")),
    }
}

/// A pick as an ACP select option, mode or model: its value under the key `id`, its name, and its description when it has one.
fn choice(pick: &Pick, id: &str) -> Value {
    let mut choice = Map::new();
    choice.insert(id.to_owned(), json!(pick.value));
    choice.insert("name".to_owned(), json!(pick.name));
    if !pick.description.is_empty() {
        choice.insert("description".to_owned(), json!(pick.description));
    }
    Value::Object(choice)
}

/// The ACP config option that `setting` is: a select of its picks.
fn option_of(setting: &Setting) -> Value {
    let mut option = Map::new();
    option.insert("id".to_owned(), json!(setting.id));
    option.insert("name".to_owned(), json!(setting.name));
    if let Some(category) = category(setting) {
        option.insert("category".to_owned(), json!(category));
    }
    option.insert("type".to_owned(), json!("select"));
    option.insert("currentValue".to_owned(), json!(setting.current));
    let picks: Vec<Value> = setting
        .picks
        .iter()
        .map(|pick| choice(pick, "value"))
        .collect();
    option.insert("options".to_owned(), Value::Array(picks));
    Value::Object(option)
}

/// The config options for `settings`, in crab's order; a setting with nothing to pick from is left out, since it could not be changed.
pub(super) fn config_options(settings: &[Setting]) -> Vec<Value> {
    settings
        .iter()
        .filter(|setting| !setting.picks.is_empty())
        .map(option_of)
        .collect()
}

/// The setting of `category`, when `settings` has one with something to pick from.
fn of_category<'a>(settings: &'a [Setting], category: &str) -> Option<&'a Setting> {
    settings
        .iter()
        .find(|setting| setting.category == category && !setting.picks.is_empty())
}

/// The session mode state for the setting of the mode category: its current value and its picks as modes.
fn modes(settings: &[Setting]) -> Option<Value> {
    let setting = of_category(settings, MODE)?;
    let available: Vec<Value> = setting
        .picks
        .iter()
        .map(|pick| choice(pick, "id"))
        .collect();
    Some(json!({ "currentModeId": setting.current, "availableModes": available }))
}

/// The session model state for the setting of the model category: its current value and its picks as models.
fn models(settings: &[Setting]) -> Option<Value> {
    let setting = of_category(settings, MODEL)?;
    let available: Vec<Value> = setting
        .picks
        .iter()
        .map(|pick| choice(pick, "modelId"))
        .collect();
    Some(json!({ "currentModelId": setting.current, "availableModels": available }))
}

/// Adds to the result of a session request what `settings` offers: `configOptions`, and for clients that predate them `modes` and `models`; each only when there is something to show.
pub(super) fn add_state(result: &mut Value, settings: &[Setting]) {
    let Some(result) = result.as_object_mut() else {
        return;
    };
    let options = config_options(settings);
    if !options.is_empty() {
        result.insert("configOptions".to_owned(), Value::Array(options));
    }
    if let Some(modes) = modes(settings) {
        result.insert("modes".to_owned(), modes);
    }
    if let Some(models) = models(settings) {
        result.insert("models".to_owned(), models);
    }
}

/// The updates that tell the client `new` settings replace the `old` ones: a `config_option_update`, and a `current_mode_update` when the mode changed; none when nothing did.
pub(super) fn updates(old: &[Setting], new: &[Setting]) -> Vec<Value> {
    if old == new {
        return Vec::new();
    }
    let mut updates = vec![json!({
        "sessionUpdate": "config_option_update",
        "configOptions": config_options(new),
    })];
    let mode_of =
        |settings: &[Setting]| of_category(settings, MODE).map(|setting| setting.current.clone());
    if let Some(mode) = mode_of(new).filter(|mode| Some(mode) != mode_of(old).as_ref()) {
        updates.push(json!({ "sessionUpdate": "current_mode_update", "currentModeId": mode }));
    }
    updates
}

/// The setting `target` names, checked to be one that `value` is a pick of.
///
/// # Errors
///
/// Fails with invalid parameters when no setting with something to pick from matches `target`, or `value` is not one of its picks.
pub(super) fn resolve<'a>(
    settings: &'a [Setting],
    target: &Target,
    value: &str,
) -> Result<&'a Setting, RpcError> {
    let found = match target {
        Target::Id(id) => settings
            .iter()
            .find(|setting| setting.id == *id && !setting.picks.is_empty()),
        Target::Category(category) => of_category(settings, category),
    };
    let setting = found.ok_or_else(|| match target {
        Target::Id(id) => RpcError::invalid_params(format!("no config option has the id {id}")),
        Target::Category(category) => {
            RpcError::invalid_params(format!("this session has no setting for its {category}"))
        }
    })?;
    if setting.picks.iter().any(|pick| pick.value == value) {
        Ok(setting)
    } else {
        Err(RpcError::invalid_params(format!(
            "{value} is not one of the values of {}",
            setting.id
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pick with `value`, named as it is, with `description`.
    fn pick(value: &str, description: &str) -> Pick {
        Pick {
            value: value.to_owned(),
            name: value.to_uppercase(),
            description: description.to_owned(),
        }
    }

    /// A setting.
    fn setting(id: &str, category: &str, current: &str, picks: Vec<Pick>) -> Setting {
        Setting {
            id: id.to_owned(),
            category: category.to_owned(),
            name: id.to_uppercase(),
            current: current.to_owned(),
            picks,
        }
    }

    /// The settings a conversation offers: a model, a mode, an effort, a setting of crab's own and one with nothing to pick.
    fn settings() -> Vec<Setting> {
        vec![
            setting(
                "model",
                "model",
                "m1",
                vec![pick("m1", ""), pick("m2", "Big")],
            ),
            setting(
                "mode",
                "mode",
                "default",
                vec![pick("default", "Ask first"), pick("yolo", "")],
            ),
            setting("effort", "thought_level", "low", vec![pick("low", "")]),
            setting("cache", "cache", "5m", vec![pick("5m", "")]),
            setting("none", "", "x", Vec::new()),
        ]
    }

    /// Settings become select options with ACP's categories, crab's own under the custom prefix, and a setting with nothing to pick is left out.
    #[test]
    fn settings_become_config_options() {
        let options = config_options(&settings());
        assert_eq!(options.len(), 4);
        assert_eq!(
            options[0],
            json!({"id":"model","name":"MODEL","category":"model","type":"select",
                "currentValue":"m1",
                "options":[{"value":"m1","name":"M1"},{"value":"m2","name":"M2","description":"Big"}]})
        );
        assert_eq!(options[1]["category"], "mode");
        assert_eq!(options[2]["category"], "thought_level");
        assert_eq!(options[3]["category"], "_crab_cache");
    }

    /// Modes and models come from the settings of those categories, in the shapes of their own state, and are left out when there is no such setting.
    #[test]
    fn modes_and_models_are_state_of_their_own() {
        let mut result = json!({ "sessionId": "s" });
        add_state(&mut result, &settings());
        assert_eq!(
            result["modes"],
            json!({"currentModeId":"default","availableModes":[
                {"id":"default","name":"DEFAULT","description":"Ask first"},
                {"id":"yolo","name":"YOLO"}]})
        );
        assert_eq!(
            result["models"],
            json!({"currentModelId":"m1","availableModels":[
                {"modelId":"m1","name":"M1"},
                {"modelId":"m2","name":"M2","description":"Big"}]})
        );
        assert_eq!(result["configOptions"].as_array().unwrap().len(), 4);
        let mut bare = json!({ "sessionId": "s" });
        add_state(&mut bare, &[]);
        assert_eq!(bare, json!({ "sessionId": "s" }));
    }

    /// A change of the settings is told as the whole list, with the mode too when it changed, and no change is told as nothing.
    #[test]
    fn changes_are_told_whole() {
        let old = settings();
        assert!(updates(&old, &old).is_empty());
        let mut new = old.clone();
        new[0].current = "m2".to_owned();
        let told = updates(&old, &new);
        assert_eq!(told.len(), 1);
        assert_eq!(told[0]["sessionUpdate"], "config_option_update");
        assert_eq!(told[0]["configOptions"][0]["currentValue"], "m2");
        new[1].current = "yolo".to_owned();
        let told = updates(&old, &new);
        assert_eq!(told.len(), 2);
        assert_eq!(
            told[1],
            json!({"sessionUpdate":"current_mode_update","currentModeId":"yolo"})
        );
    }

    /// A target is found by id or category, and an unknown one, or a value that is not a pick, is refused as bad parameters.
    #[test]
    fn targets_are_checked() {
        let all = settings();
        let found = resolve(&all, &Target::Id("effort".to_owned()), "low").unwrap();
        assert_eq!(found.id, "effort");
        assert_eq!(resolve(&all, &Target::MODE, "yolo").unwrap().id, "mode");
        assert_eq!(resolve(&all, &Target::MODEL, "m2").unwrap().id, "model");
        for (target, value) in [
            (Target::Id("nope".to_owned()), "low"),
            (Target::Id("none".to_owned()), "x"),
            (Target::Id("effort".to_owned()), "high"),
            (Target::MODE, "plan"),
        ] {
            let error = resolve(&all, &target, value).unwrap_err();
            assert_eq!(error.code, super::super::rpc::INVALID_PARAMS);
        }
        assert!(resolve(&[], &Target::MODEL, "m1").is_err());
    }
}
