//! Provider-specific request adaptation over caller-injected authentication.
//!
//! These integrations select no storage paths, accounts, catalogs or login UI.

pub mod anthropic;
pub mod claude_code;
pub mod codex;
pub mod copilot;
pub mod google_chat;
pub(crate) mod native_agents;
pub mod retired;
pub mod supergrok;

pub mod login;

pub mod hosted;

pub mod auth;
