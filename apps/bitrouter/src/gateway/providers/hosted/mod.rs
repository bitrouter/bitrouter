//! Hosted request authentication over explicit origin-bound credential transactions.

pub mod applier;
pub mod credentials;
pub mod session;

pub mod metadata;
pub mod tokens;

/// Hosted provider identifier.
pub const PROVIDER_ID: &str = "bitrouter";
