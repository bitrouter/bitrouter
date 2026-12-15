//! Internal attempt failures and receipt counters. The shared native wire types
//! live in `bitrouter_ai::decisions`.

use serde::{Deserialize, Serialize};

/// Provider-reported receipt counters; absence is unknown, never zero.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DecisionUsage {
    /// Input tokens reported by the provider.
    pub input_tokens: u64,
    /// Output tokens reported by the provider.
    pub output_tokens: u64,
}

impl From<&bitrouter_ai::types::Usage> for DecisionUsage {
    fn from(usage: &bitrouter_ai::types::Usage) -> Self {
        Self {
            input_tokens: usage.prompt_tokens,
            output_tokens: usage.completion_tokens,
        }
    }
}

/// Machine-readable failure category for one internal classification attempt.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DecisionFailure {
    /// Invalid request, never dispatched.
    InvalidRequest,
    /// Network failure after dispatch.
    Transport,
    /// Unsuccessful HTTP status.
    Http,
    /// Invalid answers or usage.
    InvalidResponse,
    /// Response exceeded its bound.
    ResponseTooLarge,
    /// Attempt deadline elapsed.
    Timeout,
    /// Attempt cancelled.
    Cancelled,
    /// Previous owner stopped before recording a result.
    Interrupted,
}

/// Sanitized attempt failure, retaining independently validated billing evidence.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, thiserror::Error)]
#[error("decision {kind:?}: {message}")]
pub struct DecisionError {
    /// Failure category.
    pub kind: DecisionFailure,
    /// Content-free diagnostic.
    pub message: String,
    /// Observed counters, if known.
    pub usage: Option<DecisionUsage>,
    /// Dispatch began; absent usage then means unknown cost.
    pub may_have_run: bool,
}

impl DecisionError {
    /// Construct a failure before dispatch.
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self {
            kind: DecisionFailure::InvalidRequest,
            message: message.into(),
            usage: None,
            may_have_run: false,
        }
    }
}
