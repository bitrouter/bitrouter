//! Durable identity for the caller-addressed execution service.

pub(super) mod authority;
pub(super) mod claim;
pub(super) mod http;
mod identity;
pub(crate) mod output;
pub(super) mod projection;
pub(crate) mod provenance;
mod routing;
pub(super) mod store;

mod wire;
