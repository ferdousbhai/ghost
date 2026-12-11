//! Ghost's daemon and command line. CONTRACTS.md defines what crosses a
//! package boundary; each module says what it owns. What is public is what the
//! two binaries, the bar and the tests beside this crate use.
pub mod abort;
mod attachments;
mod changes;
pub mod cli;
pub mod client;
mod clock;
mod config;
mod conversation_host;
mod conversation_log;
mod curl;
pub mod daemon;
mod decision;
pub mod env;
mod error;
mod for_you;
pub mod ghosts;
mod help_guides;
mod help_topics;
mod home;
mod hooks;
pub mod http;
mod identity;
mod inbox;
mod log;
mod notes;
mod omarchy_engine;
mod persona;
mod private_file;
mod process;
mod prompt_policy;
mod provider_turn;
mod push;
pub mod random;
mod remote;
mod running_source;
mod server;
mod sidecars;
mod sources;
mod sources_poll;
mod text;
pub mod token;
mod trash;
mod turn;
mod workers;
mod xdg;

/// The release version, the one in this crate's manifest.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

#[cfg(test)]
mod plugin_tests;
