//! A conversation with an agent, driven by commands and reported as events.
//!
//! [`run`] holds one conversation: it takes [`omc_wire::Command`]s, runs the
//! agent loop for each prompt, and reports what happens as
//! [`omc_wire::Event`]s. [`serve`] carries that over a pair of byte streams
//! so another program can hold the conversation.

mod bridge;
mod clients;
mod edits;
mod fusion;
mod goal;
mod hooks;
mod languages;
mod lifecycle;
mod limits;
mod listing;
mod measure;
mod memory;
mod permissions;
mod picker;
mod plans;
mod prefix;
mod prompt;
mod providers;
mod queue;
mod recommended;
mod review;
mod rules;
mod serve;
mod session;
mod settings;
mod shared;
mod slots;
mod snapshots;
mod spend;
mod tickets;
mod toolset;
mod touched;
mod traced;
mod translate;
mod turn;
mod wake;
mod warmer;
mod watching;

pub use hooks::{hooks, trust};
pub use languages::{lsp_daemon, share_language_servers};
pub use limits::render as render_limits;
pub use listing::tools;
pub use memory::memory;
pub use omc_auth::LoginPrompt;
pub use omc_providers::{find_models, remove_server, save_server, servers};
pub use permissions::{
    FILE_VARIABLE as PERMISSIONS_FILE_VARIABLE, add_permission, permissions, remove_permission,
};
pub use providers::{
    account, key_source, limits, limits_providers, login, providers, save_key, sign_out, signed_in,
    signed_in_providers,
};
pub use serve::serve;
pub use session::{Options, run, run_with};
pub use session::{conversations, delete, fork, fork_into, history, import, options, rename};
