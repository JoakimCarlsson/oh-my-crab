//! Streaming chat requests and model discovery for the logged-in provider.

mod catalog;
mod chat;
mod cloud;
mod custom;
mod error;
mod identity;
mod limits;
mod models;
mod prompt;
mod provider;
mod providers;
mod sse;
mod wires;
mod xxh64;

pub use catalog::{catalog_snapshot, refresh as refresh_catalog};
pub use chat::{
    Attachments, Audio, ChatModel, Compaction, DeltaSink, Effort, Elided, Elision, Excised, Image,
    ImagesDropped, Message, Part, Pruning, RemoteModel, Reply, Request, Sink, Stop, Tokens,
    ToolCall, ToolResult, ToolSpec,
};
pub use custom::{Custom, custom_providers_path, find_models, remove_server, save_server, servers};
pub use error::{ProviderError, REFUSAL};
pub use limits::{fetch as fetch_limits, supported as limits_supported};
pub use models::{
    ModelInfo, Pricing, Retention, cache_ttl, catalog_models, context_window, efforts, model_info,
    pricing, takes_audio, warmable,
};
pub use prompt::PROMPT;
pub use provider::{Def, Provider, Wire, active_provider, credentials_for, login};

use omc_auth::Credentials;
use wires::{anthropic_messages, chat_completions, gemini, openai_responses};

/// Lists the model ids the account can use with `provider`, best first.
///
/// A server the user declared with a fixed model list offers that list without
/// asking it. Everywhere but on the `claude` and `codex` subscriptions the provider's default
/// model leads the list, listed by the server or not, so that a conversation
/// opened without a model picks it.
///
/// # Errors
///
/// Returns [`ProviderError`] when the request fails or the provider answers with
/// a non-success status.
pub async fn list_models(
    provider: Provider,
    credentials: &Credentials,
) -> Result<Vec<String>, ProviderError> {
    if let Provider::Custom(custom) = provider
        && let Some(models) = custom.fixed_models()
    {
        return Ok(default_first(models, provider.def().default_model));
    }
    match provider.wire() {
        Wire::AnthropicMessages | Wire::Bedrock | Wire::Vertex => {
            let listed = anthropic_messages::list_models(provider, credentials).await?;
            Ok(if provider == Provider::Claude {
                listed
            } else {
                default_first(listed, provider.def().default_model)
            })
        }
        Wire::OpenAiResponses => {
            let listed = openai_responses::list_models(provider, credentials).await?;
            Ok(if provider == Provider::Codex {
                listed
            } else {
                default_first(listed, provider.def().default_model)
            })
        }
        Wire::ChatCompletions => {
            let base_url = chat_completions::base_url(provider, credentials);
            let listed = chat_completions::list_models(chat_completions::Target {
                credentials,
                base_url: &base_url,
                headers: provider.def().headers,
                replay_reasoning: provider.def().replay_reasoning,
            })
            .await?;
            Ok(default_first(listed, provider.def().default_model))
        }
        Wire::Gemini => {
            let base_url = gemini::base_url(provider, credentials);
            let listed = gemini::list_models(gemini::Target {
                credentials,
                base_url: &base_url,
            })
            .await?;
            Ok(default_first(listed, provider.def().default_model))
        }
    }
}

/// Puts `default` at the front of `models`, moving it there when listed and adding it when not.
fn default_first(mut models: Vec<String>, default: Option<&str>) -> Vec<String> {
    let Some(default) = default else {
        return models;
    };
    models.retain(|model| model != default);
    models.insert(0, default.to_owned());
    models
}

/// Returns the model to use when the user has not picked one.
///
/// A provider with a fixed default uses it; otherwise the backend is asked which
/// models the account may use and the first is taken.
///
/// # Errors
///
/// Returns [`ProviderError::NoModels`] when the backend reports no usable model, or
/// another [`ProviderError`] when the lookup fails.
pub async fn default_model(
    provider: Provider,
    credentials: &Credentials,
) -> Result<String, ProviderError> {
    if let Some(model) = provider.def().default_model {
        return Ok(model.to_string());
    }
    list_models(provider, credentials)
        .await?
        .into_iter()
        .next()
        .ok_or(ProviderError::NoModels)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A provider's default model leads the listed models whether the server listed it or not, and a provider without one keeps the server's order.
    #[test]
    fn the_default_model_leads_the_list() {
        let listed = vec!["a".to_owned(), "kimi-for-coding".to_owned(), "b".to_owned()];
        assert_eq!(
            default_first(listed.clone(), Some("kimi-for-coding")),
            ["kimi-for-coding", "a", "b"]
        );
        assert_eq!(
            default_first(listed.clone(), Some("c")),
            ["c", "a", "kimi-for-coding", "b"]
        );
        assert_eq!(default_first(listed.clone(), None), listed);
    }
}
