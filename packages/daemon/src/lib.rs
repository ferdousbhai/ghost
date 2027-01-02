//! Ghost's daemon and command line. Each module says what it owns; what is public is what the
//! two binaries, the bar and the tests beside this crate use.
pub mod abort;
pub mod accounts;
mod agy_turn;
mod answerer;
mod api_turn;
mod archive_index;
pub mod attachments;
mod changes;
mod claude_turn;
pub mod cli;
pub mod client;
mod client_errors;
mod clock;
mod cloud;
mod codex_turn;
mod config;
mod conversation_host;
mod conversation_log;
mod curl;
pub mod daemon;
mod decision;
mod decision_client;
pub mod env;
mod error;
mod for_you_client;
pub mod ghosts;
mod help_guides;
mod help_topics;
mod home;
pub mod http;
mod identity;
mod lanes;
mod learn;
mod learn_decision;
mod local_turn;
mod log;
mod omarchy_engine;
mod persona;
mod private_file;
mod process;
mod prompt_policy;
mod push;
pub mod quota;
pub mod random;
mod remote;
mod running_source;
mod server;
pub mod setup;
mod sidecars;
pub mod sources;
mod text;
pub mod token;
mod tool_guard;
mod trash;
pub mod turn;
mod world;
pub mod xdg;

/// The release version, the one in this crate's manifest.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod plugin_tests;
