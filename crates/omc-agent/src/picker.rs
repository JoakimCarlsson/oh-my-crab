//! The models subagents ask: the one of the agent that starts them, or another one a definition or a call names.

use std::sync::Arc;

use async_trait::async_trait;
use omc_providers::{ChatModel, Effort};

/// A model found by the name a definition or a call gave.
#[derive(Clone)]
pub struct Picked {
    /// The model to ask.
    pub model: Arc<dyn ChatModel>,
    /// What it is called, as subagents using it are shown: its id, after the provider and a `/` when another provider serves it.
    pub name: String,
    /// How hard it is asked to think; nothing when it does not think.
    pub effort: Option<Effort>,
    /// The size of its context window in tokens, when it is known.
    pub window: Option<u64>,
}

/// Finds a model by the name an agent definition or a `task` call gives it.
#[async_trait]
pub trait ModelPicker: Send + Sync {
    /// The model `wanted` names: an alias such as `haiku`, a model id, or a provider and a model id as `provider/model`.
    ///
    /// # Errors
    ///
    /// Fails with a reason the model can act on, such as the models there are, when `wanted` names none that can be used.
    async fn pick(&self, wanted: &str) -> Result<Picked, String>;
}

/// Which subagent a conversation belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Subagent {
    /// Its id among the subagents of the conversation, which its hooks and trace spans know it by.
    pub id: String,
    /// The kind of subagent it is.
    pub kind: String,
    /// The model it asks, as it is shown: its id, after the provider and a `/` when another provider than the conversation's serves it.
    pub model: String,
}

/// Wraps the model a subagent asks, once for each conversation it holds, so that what the wrapper does for that conversation, such as keeping its prompt cache warm, ends with it.
pub trait Watch: Send + Sync {
    /// The model `who` asks, `model` wrapped for its conversation. The wrapper is kept as long as the subagent's turn runs and dropped when it ends, however it ends.
    fn watch(&self, model: Arc<dyn ChatModel>, who: &Subagent) -> Arc<dyn ChatModel>;
}

/// Where the models of subagents come from.
#[derive(Clone, Default)]
pub struct Models {
    /// What the model subagents ask when nothing names another is called, shown with each subagent that asks it; empty when it is not known.
    pub current: String,
    /// Finds another model by name; nothing when subagents can only ask the default one, which refuses every call or definition naming a model. When it is given, every call must name a model unless the kind's definition names one.
    pub picker: Option<Arc<dyn ModelPicker>>,
    /// The models the `task` tool offers the agent to choose from, one line each such as `` `@fast`: claude-haiku-5-5 ``; empty when none are known.
    pub choices: Vec<String>,
    /// The size of the context window, in tokens, of the model subagents ask when nothing names another, when it is known; a subagent's context is reduced before it fills nearly all of it. Without it, only the ceiling bounds a subagent's context.
    pub window: Option<u64>,
    /// The most tokens the context of every subagent, at every level, may reach before it is reduced, whatever its window; none for no ceiling.
    pub ceiling: Option<u64>,
    /// What wraps the model of each subagent conversation; nothing leaves the model as it is.
    pub watch: Option<Arc<dyn Watch>>,
}

impl Models {
    /// The same models, with `current` as the name of the default one, whose context window holds `window` tokens when that is known.
    pub(crate) fn named(&self, current: &str, window: Option<u64>) -> Self {
        Self {
            current: current.to_owned(),
            picker: self.picker.clone(),
            choices: self.choices.clone(),
            window,
            ceiling: self.ceiling,
            watch: self.watch.clone(),
        }
    }
}
