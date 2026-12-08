//! Hosted request authentication over explicit origin-bound credential transactions.

pub(crate) mod applier;
pub mod credentials;
pub(crate) mod session;

pub(crate) mod metadata;
pub(crate) mod tokens;

pub(crate) mod flow;

/// Hosted provider identifier.
pub(crate) const PROVIDER_ID: &str = "bitrouter";
