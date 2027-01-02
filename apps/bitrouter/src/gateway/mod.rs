//! Gateway service implementation.

pub mod assembly;
pub(crate) mod betas;
pub(crate) mod caller;
pub(crate) mod catalog;
pub(crate) mod egress;
pub mod error;
pub mod extensions;
pub(crate) mod http;
pub(crate) mod input_tokens;
pub(crate) mod mcp;
pub(crate) mod metering;
pub(crate) mod model;
pub(crate) mod observability;
pub(crate) mod pipeline;
pub(crate) mod providers;
pub(crate) mod routing;
pub(crate) mod transport;

/// HTTP adapters for embedding gateway handlers.
pub mod http_adapter;

/// Bounded response serialization and SSE framing, backed by `bitrouter_ai::conversion`.
pub mod wire;
