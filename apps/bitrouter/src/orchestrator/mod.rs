//! Stateful agent orchestration owned by the BitRouter application.

#[cfg(feature = "server-tools")]
pub mod server_tools;

mod collaboration;
mod compaction;
pub(crate) mod http;
mod local;
mod messages;
#[cfg(feature = "server-tools")]
mod nested;
pub(crate) mod runtime;
mod scheduler;
mod state;
mod store;
mod streaming;

/// A host-only dispatch marker. HTTP clients cannot construct request extensions.
#[derive(Clone, Default)]
pub(crate) struct ModelStep(
    pub Option<std::sync::Arc<crate::gateway::pipeline::compaction::Dispatch>>,
);

/// Ownership includes the tenant installation and immutable credential revision;
/// tools receive the authenticated principal/key rather than the serialized binding.
fn caller(owner: &str) -> crate::gateway::caller::CallerContext {
    use crate::gateway::caller::CallerContext;
    let ids = serde_json::from_str::<Vec<String>>(owner).unwrap_or_default();
    match ids.as_slice() {
        [user, key] if user == "local" && key == "local" => CallerContext::local(),
        [user, key] => CallerContext::new(key, user),
        [_, principal, key, _] => CallerContext::new(key, principal),
        _ => CallerContext::new(owner, owner),
    }
}

#[cfg(test)]
mod tests;
