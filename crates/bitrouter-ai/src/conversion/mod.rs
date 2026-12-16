//! Conversion and streaming codecs for the native generation protocols.
//!
//! Enable the `conversion` feature to adapt requests through the canonical
//! model types. For example, a Responses request can be rendered for Messages.
//!
//! ```rust
//! use bitrouter_ai::conversion::protocol::{InboundAdapter, OutboundAdapter};
//! use bitrouter_ai::conversion::protocol::messages::MessagesAdapter;
//! use bitrouter_ai::conversion::protocol::responses::ResponsesAdapter;
//!
//! let prompt = ResponsesAdapter.parse_request(serde_json::json!({
//!     "model": "selected-model",
//!     "max_output_tokens": 64,
//!     "input": "Hello"
//! }))?;
//! let request = MessagesAdapter.render_request(&prompt)?;
//! assert_eq!(request["max_tokens"], 64);
//! # Ok::<(), bitrouter_ai::conversion::error::ModelError>(())
//! ```

// Compile the published migration examples whenever conversion is enabled.
#![cfg_attr(doctest, doc = include_str!("../../README.md"))]

pub mod admission;
pub mod conversion_report;
pub mod error;
pub mod protocol;
pub mod response;
pub mod stream;
pub mod wire;
