//! Routing each prompt of a conversation to its own model or to the cheaper model of the `routine` slot, by how hard the prompt is.
//!
//! When the `routine` slot sets a model, a small model rates every prompt as routine or hard before its turn starts. A routine prompt is answered by the routine model, a hard one by the conversation's own; each prompt is rated on its own, so a conversation moves between the two as its requests do. The client is told the outcome with [`Event::Routed`].

use omc_providers::{Effort, Provider};
use omc_wire::Event;

use crate::picker::SessionPicker;
use crate::shared::Shared;
use crate::slots;

/// What the rater is told it does.
const SYSTEM: &str = "You route a coding agent's requests. Almost every request is ROUTINE: \
adding or changing a feature, even one touching several files or layers (database, backend, \
UI); fixing a bug whose symptom is described; renaming; writing or running tests; config, docs; \
questions about the code; asking for ideas or suggestions. A request is HARD only if it is one \
of these: an unexplained failure nobody can reproduce or locate, a redesign of the system's \
architecture, a proof or argument that something is correct, or a refactor across most of the \
codebase. Examples: \"add a dark mode toggle to settings\" -> routine. \"add a recommendations \
shelf to the home page using the scores table\" -> routine. \"what should we build next?\" -> \
routine. \"the server deadlocks under load once a week and we don't know why\" -> hard. \"split \
the monolith into services\" -> hard. Answer with exactly one word: routine or hard.";

/// The model a conversation of `shared`, served by `provider` with its own model `own`, should answer `prompt` with instead of its own: the `routine` slot's model, its provider, its id and how hard it thinks, when the slot sets one and the prompt is rated routine; nothing when the slot sets none or the prompt is rated hard.
///
/// The prompt is rated by the `fast` slot's model when it sets one, else by the routine model; a rating that cannot be had counts as hard. Whenever the slot sets a model, the client is told which model answers and why with [`Event::Routed`]. With the `routing` setting off nothing is rated or told, and nothing is returned.
pub(crate) async fn route(
    shared: &std::sync::Arc<Shared>,
    provider: Provider,
    own: &str,
    prompt: &str,
) -> Option<(Provider, String, Option<Effort>)> {
    if !shared.routing_on() {
        return None;
    }
    let picker = SessionPicker {
        shared: shared.clone(),
        provider,
        effort: shared.effort_now(),
    };
    let (routine_provider, routine_id, routine) = picker.slot(slots::ROUTINE).await.ok()??;
    let rater = match picker.slot(slots::FAST).await {
        Ok(Some((_, _, fast))) => fast,
        _ => routine.clone(),
    };
    let rated = omc_agent::ask_once(
        rater.model.as_ref(),
        rater.effort.map(|_| Effort::Low),
        SYSTEM,
        format!("<request>\n{}\n</request>", prompt.trim()),
    )
    .await;
    let is_routine = matches!(
        rated.as_deref().map(str::trim),
        Ok(answer) if answer.to_ascii_lowercase().starts_with("routine")
    );
    shared.say(Event::Routed {
        routine: is_routine,
        model: if is_routine {
            routine_id.clone()
        } else {
            own.to_owned()
        },
    });
    is_routine.then_some((routine_provider, routine_id, routine.effort))
}
