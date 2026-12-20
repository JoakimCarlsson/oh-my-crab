//! Crab's settings as ACP shows them: config options, session modes and models, and what changing one of them takes.

use omc_wire::{Pick, Setting};
use serde_json::{Map, Value, json};

use super::rpc::RpcError;

/// The category of the setting that picks the session's mode.
const MODE: &str = "mode";

/// The category of the setting that picks the model.
const MODEL: &str = "model";

/// The value of an on and off setting that is on.
const ON: &str = "on";

/// The value of an on and off setting that is off.
const OFF: &str = "off";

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

/// The value a request gives a setting.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Requested {
    /// One of the setting's picks, as a select option's value is.
    Text(String),
    /// A switch, as a boolean option's value is.
    Flag(bool),
}

/// The ACP category of `setting`: `mode`, `model` and `thought_level` as they are, any other category under the `_crab_` prefix that ACP leaves free for custom use, and none for a setting without one.
fn category(setting: &Setting) -> Option<String> {
    match setting.category.as_str() {
        "" => None,
        known @ ("mode" | "model" | "thought_level") => Some(known.to_owned()),
        other => Some(format!("_crab_{other}")),
    }
}

/// Whether `setting` is a switch: it can only be on or off, which a boolean option shows to a client that takes them.
fn is_switch(setting: &Setting) -> bool {
    let mut values: Vec<&str> = setting
        .picks
        .iter()
        .map(|pick| pick.value.as_str())
        .collect();
    values.sort_unstable();
    values == [OFF, ON]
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

/// The ACP config option that `setting` is: a boolean when `boolean` says the client takes them and the setting is a switch, otherwise a select of its picks.
fn option_of(setting: &Setting, boolean: bool) -> Value {
    let mut option = Map::new();
    option.insert("id".to_owned(), json!(setting.id));
    option.insert("name".to_owned(), json!(setting.name));
    if let Some(category) = category(setting) {
        option.insert("category".to_owned(), json!(category));
    }
    if boolean && is_switch(setting) {
        option.insert("type".to_owned(), json!("boolean"));
        option.insert("currentValue".to_owned(), json!(setting.current == ON));
        return Value::Object(option);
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

/// The config options for `settings`, in crab's order, with the switches as booleans when `boolean` says the client takes them; a setting with nothing to pick from is left out, since it could not be changed.
pub(super) fn config_options(settings: &[Setting], boolean: bool) -> Vec<Value> {
    settings
        .iter()
        .filter(|setting| !setting.picks.is_empty())
        .map(|setting| option_of(setting, boolean))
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

/// Adds to the result of a session request what `settings` offers: `configOptions`, and for clients that predate them `modes` and `models`; each only when there is something to show. `boolean` says whether the client takes boolean options.
pub(super) fn add_state(result: &mut Value, settings: &[Setting], boolean: bool) {
    let Some(result) = result.as_object_mut() else {
        return;
    };
    let options = config_options(settings, boolean);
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
pub(super) fn updates(old: &[Setting], new: &[Setting], boolean: bool) -> Vec<Value> {
    if old == new {
        return Vec::new();
    }
    let mut updates = vec![json!({
        "sessionUpdate": "config_option_update",
        "configOptions": config_options(new, boolean),
    })];
    let mode_of =
        |settings: &[Setting]| of_category(settings, MODE).map(|setting| setting.current.clone());
    if let Some(mode) = mode_of(new).filter(|mode| Some(mode) != mode_of(old).as_ref()) {
        updates.push(json!({ "sessionUpdate": "current_mode_update", "currentModeId": mode }));
    }
    updates
}

/// The setting `target` names, with the value of its picks that `requested` stands for.
///
/// A switch is given a boolean when `boolean` says the client takes boolean options, which is the only way it is given one, and a pick otherwise.
///
/// # Errors
///
/// Fails with invalid parameters when no setting with something to pick from matches `target`, `requested` is not a pick of it, or is of the other type than the option shown to the client.
pub(super) fn resolve<'a>(
    settings: &'a [Setting],
    target: &Target,
    requested: &Requested,
    boolean: bool,
) -> Result<(&'a Setting, String), RpcError> {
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
    let shown_as_boolean = boolean && is_switch(setting);
    match requested {
        Requested::Flag(on) if shown_as_boolean => {
            Ok((setting, if *on { ON } else { OFF }.to_owned()))
        }
        Requested::Flag(_) => Err(RpcError::invalid_params(format!(
            "{} is not a boolean option",
            setting.id
        ))),
        Requested::Text(_) if shown_as_boolean => Err(RpcError::invalid_params(format!(
            "{} is a boolean option and takes true or false",
            setting.id
        ))),
        Requested::Text(value) if setting.picks.iter().any(|pick| pick.value == *value) => {
            Ok((setting, value.clone()))
        }
        Requested::Text(value) => Err(RpcError::invalid_params(format!(
            "{value} is not one of the values of {}",
            setting.id
        ))),
    }
}

/// One initial value a client passes for a config option when it sets a session up.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Initial {
    /// The id of the option.
    pub(super) id: String,
    /// The value, a pick or a switch.
    pub(super) value: Requested,
}

/// The initial config option values in the `configOptions` of a session setup request, in order.
///
/// # Errors
///
/// Fails with invalid parameters, as the protocol says, when an entry is not an object with a `configId`, has a value that does not match its `type` (a boolean for `boolean`, a string for any other), or names the same option as an earlier one. An entry that names an option crab does not have, or a value it does not allow, is not an error here: it is ignored when it is applied.
pub(super) fn initial_options(entries: &[Value]) -> Result<Vec<Initial>, RpcError> {
    let mut initial: Vec<Initial> = Vec::new();
    for entry in entries {
        let id = entry
            .get("configId")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params("a config option needs a configId"))?;
        let value = match (
            entry.get("type").and_then(Value::as_str),
            entry.get("value"),
        ) {
            (Some("boolean"), Some(Value::Bool(on))) => Requested::Flag(*on),
            (Some("boolean"), _) => {
                return Err(RpcError::invalid_params(format!(
                    "the value of {id} must be a boolean"
                )));
            }
            (_, Some(Value::String(pick))) => Requested::Text(pick.clone()),
            _ => {
                return Err(RpcError::invalid_params(format!(
                    "the value of {id} must be a string"
                )));
            }
        };
        if initial.iter().any(|seen| seen.id == id) {
            return Err(RpcError::invalid_params(format!(
                "{id} is given more than once"
            )));
        }
        initial.push(Initial {
            id: id.to_owned(),
            value,
        });
    }
    Ok(initial)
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

    /// The settings a conversation offers: a model, a mode, an effort, a setting of crab's own, a switch and one with nothing to pick.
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
            setting(
                "memory",
                "memory",
                "on",
                vec![pick("on", "Remember"), pick("off", "")],
            ),
            setting("none", "", "x", Vec::new()),
        ]
    }

    /// Settings become select options with ACP's categories, crab's own under the custom prefix, and a setting with nothing to pick is left out.
    #[test]
    fn settings_become_config_options() {
        let options = config_options(&settings(), false);
        assert_eq!(options.len(), 5);
        assert_eq!(
            options[0],
            json!({"id":"model","name":"MODEL","category":"model","type":"select",
                "currentValue":"m1",
                "options":[{"value":"m1","name":"M1"},{"value":"m2","name":"M2","description":"Big"}]})
        );
        assert_eq!(options[1]["category"], "mode");
        assert_eq!(options[2]["category"], "thought_level");
        assert_eq!(options[3]["category"], "_crab_cache");
        assert_eq!(options[4]["type"], "select");
    }

    /// A switch is a boolean option for a client that takes them, and nothing else is.
    #[test]
    fn switches_are_booleans_for_clients_that_take_them() {
        let options = config_options(&settings(), true);
        assert_eq!(
            options[4],
            json!({"id":"memory","name":"MEMORY","category":"_crab_memory",
                "type":"boolean","currentValue":true})
        );
        assert!(options[..4].iter().all(|option| option["type"] == "select"));
        let mut off = settings();
        off[4].current = "off".to_owned();
        assert_eq!(config_options(&off, true)[4]["currentValue"], false);
    }

    /// Modes and models come from the settings of those categories, in the shapes of their own state, and are left out when there is no such setting.
    #[test]
    fn modes_and_models_are_state_of_their_own() {
        let mut result = json!({ "sessionId": "s" });
        add_state(&mut result, &settings(), false);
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
        assert_eq!(result["configOptions"].as_array().unwrap().len(), 5);
        let mut bare = json!({ "sessionId": "s" });
        add_state(&mut bare, &[], false);
        assert_eq!(bare, json!({ "sessionId": "s" }));
    }

    /// A change of the settings is told as the whole list, with the mode too when it changed, and no change is told as nothing.
    #[test]
    fn changes_are_told_whole() {
        let old = settings();
        assert!(updates(&old, &old, false).is_empty());
        let mut new = old.clone();
        new[0].current = "m2".to_owned();
        let told = updates(&old, &new, false);
        assert_eq!(told.len(), 1);
        assert_eq!(told[0]["sessionUpdate"], "config_option_update");
        assert_eq!(told[0]["configOptions"][0]["currentValue"], "m2");
        new[1].current = "yolo".to_owned();
        let told = updates(&old, &new, false);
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
        let text = |value: &str| Requested::Text(value.to_owned());
        let (found, value) =
            resolve(&all, &Target::Id("effort".to_owned()), &text("low"), false).unwrap();
        assert_eq!((found.id.as_str(), value.as_str()), ("effort", "low"));
        let mode = resolve(&all, &Target::MODE, &text("yolo"), false).unwrap();
        assert_eq!(mode.0.id, "mode");
        assert_eq!(
            resolve(&all, &Target::MODEL, &text("m2"), false)
                .unwrap()
                .0
                .id,
            "model"
        );
        for (target, value) in [
            (Target::Id("nope".to_owned()), "low"),
            (Target::Id("none".to_owned()), "x"),
            (Target::Id("effort".to_owned()), "high"),
            (Target::MODE, "plan"),
        ] {
            let error = resolve(&all, &target, &text(value), false).unwrap_err();
            assert_eq!(error.code, super::super::rpc::INVALID_PARAMS);
        }
        assert!(resolve(&[], &Target::MODEL, &text("m1"), false).is_err());
    }

    /// A boolean value is the on or off pick of a switch that is shown as a boolean, and is refused for any other option and for a client that takes no booleans; a pick is refused for a switch shown as a boolean.
    #[test]
    fn booleans_are_switches() {
        let all = settings();
        let memory = Target::Id("memory".to_owned());
        let on = resolve(&all, &memory, &Requested::Flag(false), true).unwrap();
        assert_eq!(on.1, "off");
        assert_eq!(
            resolve(&all, &memory, &Requested::Flag(true), true)
                .unwrap()
                .1,
            "on"
        );
        assert!(resolve(&all, &memory, &Requested::Flag(true), false).is_err());
        assert!(resolve(&all, &memory, &Requested::Text("on".to_owned()), true).is_err());
        assert_eq!(
            resolve(&all, &memory, &Requested::Text("on".to_owned()), false)
                .unwrap()
                .1,
            "on"
        );
        let model = Target::Id("model".to_owned());
        assert!(resolve(&all, &model, &Requested::Flag(true), true).is_err());
    }

    /// Initial values are read in order as picks or booleans, and an entry that does not match its type, has no id or repeats an id is refused as bad parameters; unknown options and values are left for applying to ignore.
    #[test]
    fn initial_values_are_read_and_checked() {
        let read = initial_options(&[
            json!({"configId":"model","value":"m2"}),
            json!({"configId":"memory","type":"boolean","value":false}),
            json!({"configId":"nope","value":"x"}),
        ])
        .unwrap();
        assert_eq!(
            read,
            vec![
                Initial {
                    id: "model".to_owned(),
                    value: Requested::Text("m2".to_owned())
                },
                Initial {
                    id: "memory".to_owned(),
                    value: Requested::Flag(false)
                },
                Initial {
                    id: "nope".to_owned(),
                    value: Requested::Text("x".to_owned())
                },
            ]
        );
        assert!(initial_options(&[]).unwrap().is_empty());
        for bad in [
            json!({"value":"x"}),
            json!({"configId":3,"value":"x"}),
            json!({"configId":"a"}),
            json!({"configId":"a","value":true}),
            json!({"configId":"a","type":"boolean","value":"on"}),
            json!("model"),
        ] {
            let error = initial_options(std::slice::from_ref(&bad)).unwrap_err();
            assert_eq!(error.code, super::super::rpc::INVALID_PARAMS, "{bad}");
        }
        let twice = [
            json!({"configId":"a","value":"x"}),
            json!({"configId":"a","value":"y"}),
        ];
        assert!(initial_options(&twice).is_err());
    }
}
