//! The models crab recommends for each job slot, by provider, used when no layer sets a slot's model.
//!
//! The recommendations live in `recommended.json`: for each provider, the
//! candidates of each slot, best first, all models of that provider. The first
//! candidate the reader can use wins; a slot with none is left to the
//! conversation's model.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use serde::Deserialize;

/// The recommendations as written, bundled into the binary.
const RECOMMENDED: &str = include_str!("recommended.json");

/// The recommendations file as it is written; its `roles`, what each job slot is for, document the file and are not read.
#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct Recommendations {
    /// The candidates of each slot, best first, as `provider/model` selectors, by provider id and then slot name.
    #[serde(default)]
    pub(crate) providers: BTreeMap<String, BTreeMap<String, Vec<String>>>,
}

/// The bundled recommendations, read once.
///
/// # Panics
///
/// Panics when the bundled file is not valid, which its test rules out.
pub(crate) fn bundled() -> &'static Recommendations {
    static PARSED: OnceLock<Recommendations> = OnceLock::new();
    PARSED.get_or_init(|| {
        serde_json::from_str(RECOMMENDED).expect("the bundled recommended.json is valid")
    })
}

/// Splits the selector `selector` into its provider id and model id; nothing when it names no provider.
pub(crate) fn split(selector: &str) -> Option<(&str, &str)> {
    selector.split_once('/')
}

impl Recommendations {
    /// The model recommended for the slot `slot` of a conversation of the provider `provider`, as a `provider/model` selector: the first of `provider`'s own candidates that `usable` accepts; nothing when none fits.
    ///
    /// `usable` says whether the reader can use the model of the provider id and model id it is given.
    pub(crate) fn recommend(
        &self,
        slot: &str,
        provider: &str,
        usable: &dyn Fn(&str, &str) -> bool,
    ) -> Option<String> {
        self.providers
            .get(provider)
            .and_then(|slots| slots.get(slot))
            .into_iter()
            .flatten()
            .find(|selector| split(selector).is_some_and(|(id, model)| usable(id, model)))
            .cloned()
    }
}

#[cfg(test)]
/// Tests of the bundled recommendations and of picking from them.
mod tests {
    use super::*;
    use crate::slots::{BUILT_IN, MAIN, parse_selector};

    /// The ids the bundled catalog lists under `source`, by model id.
    fn catalog_ids(catalog: &serde_json::Value, source: &str) -> Vec<String> {
        catalog["providers"][source]
            .as_object()
            .map(|models| models.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Every recommendation names a job slot other than `main`, every role is documented, every selector is valid and names its own provider, and every model of a provider the catalog describes is in the bundled catalog; for Codex, which the catalog describes as OpenAI, each slot has at least one candidate the catalog knows.
    #[test]
    fn bundled_recommendations_are_valid() {
        let catalog: serde_json::Value =
            serde_json::from_str(include_str!("../../omc-providers/catalog/models.json")).unwrap();
        let recommendations = bundled();
        let raw: serde_json::Value = serde_json::from_str(RECOMMENDED).unwrap();
        for slot in BUILT_IN.iter().filter(|slot| **slot != MAIN) {
            assert!(raw["roles"][*slot].is_string(), "no role for {slot}");
        }
        let source = |provider: &str| match provider {
            "claude" => "anthropic",
            "copilot" => "github-copilot",
            "codex" => "openai",
            other => panic!("no catalog source known for {other}"),
        };
        let check = |provider: &str, slots: &BTreeMap<String, Vec<String>>, owner: &str| {
            for (slot, candidates) in slots {
                assert!(
                    BUILT_IN.contains(&slot.as_str()) && slot != MAIN,
                    "{slot} is not a job slot"
                );
                assert!(!candidates.is_empty(), "{provider} {slot} has no candidate");
                let known = catalog_ids(&catalog, source(owner));
                for candidate in candidates {
                    parse_selector(candidate).unwrap();
                    let (id, model) = split(candidate).unwrap();
                    assert_eq!(id, owner, "{candidate} is not a model of {owner}");
                    assert!(
                        omc_providers::Provider::from_id(id).is_some(),
                        "{id} is no provider"
                    );
                    if owner != "codex" {
                        assert!(
                            known.iter().any(|known| known == model),
                            "{candidate} is not in the catalog"
                        );
                    }
                }
                assert!(
                    candidates
                        .iter()
                        .filter_map(|candidate| split(candidate))
                        .any(|(_, model)| known.iter().any(|known| known == model)),
                    "no candidate of {provider} {slot} is in the catalog"
                );
            }
        };
        for (provider, slots) in &recommendations.providers {
            check(provider, slots, provider);
        }
    }

    /// A conversation takes its own provider's recommendation whatever else is signed in, the next candidate when the first cannot be used, and nothing from a provider with no recommendations.
    #[test]
    fn recommendations_stay_within_the_provider() {
        let recommendations = bundled();
        let all = |_: &str, _: &str| true;
        assert_eq!(
            recommendations
                .recommend("review", "claude", &all)
                .as_deref(),
            Some("claude/claude-opus-5-5")
        );
        assert_eq!(
            recommendations
                .recommend("review", "codex", &all)
                .as_deref(),
            Some("codex/gpt-6.2-sol")
        );
        let older = |_: &str, model: &str| model != "gpt-6.2-sol";
        assert_eq!(
            recommendations
                .recommend("review", "codex", &older)
                .as_deref(),
            Some("codex/gpt-6.1-sol")
        );
        assert_eq!(recommendations.recommend("fast", "ollama", &all), None);
        assert_eq!(recommendations.recommend("vision", "claude", &all), None);
        assert_eq!(
            recommendations.recommend("fast", "claude", &|_, _| false),
            None
        );
    }
}
