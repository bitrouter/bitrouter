//! Provider-specific request adaptation over caller-injected authentication.
//!
//! These integrations select no storage paths, accounts, catalogs or login UI.

pub(crate) mod anthropic;
pub(crate) mod claude_code;
pub(crate) mod codex;
pub(crate) mod copilot;
pub(crate) mod google_chat;
pub(crate) mod retired;
pub(crate) mod supergrok;

pub(crate) mod login;

/// The hosted BitRouter Cloud provider. Only its credential types are public.
pub mod hosted;

pub(crate) mod auth;
