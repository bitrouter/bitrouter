//! Protocol failures, with no HTTP delivery or retry policy.

/// Result of parsing, rendering or checking a protocol boundary.
pub type Result<T> = std::result::Result<T, ModelError>;

/// A codec failure. Provider diagnostics are for trusted callers; a server
/// chooses safe public messages and status codes before delivering errors.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ModelError {
    /// Provider bytes could not be decoded as JSON.
    #[error("model response decode error: {message}")]
    Decode {
        /// Trusted decoding diagnostic.
        message: String,
    },
    /// A classified conversion or replay requirement could not be satisfied.
    #[error("model conversion incompatible")]
    Incompatible {
        /// Content-free conversion diagnostics.
        report: crate::conversion::conversion_report::ConversionReport,
    },
    /// The request does not satisfy the codec contract.
    #[error("invalid model request: {message}")]
    InvalidRequest {
        /// Trusted diagnostic.
        message: String,
    },
    /// The provider response does not satisfy its wire contract.
    #[error("invalid model response: {message}")]
    InvalidResponse {
        /// Trusted diagnostic.
        message: String,
        /// Independently reported usage retained even on invalid output.
        usage: Option<Box<crate::types::Usage>>,
    },
    /// Reported usage is malformed, contradictory or decreasing. Unlike an
    /// unrelated content error, this invalidates earlier canonical usage.
    /// Valid but incomplete final reporting uses `StreamPart::UsageUnavailable`.
    #[error("invalid model usage: {message}")]
    InvalidUsage {
        /// Content-free diagnostic, never the original provider object.
        message: String,
    },
    /// A native provider error.
    #[error("model provider error ({status}): {message}")]
    Provider {
        /// Native status, independent of downstream HTTP policy.
        status: u16,
        /// Trusted provider diagnostic.
        message: String,
    },
    /// A native provider rejected request parameters. Retain the structured
    /// payload so the embedding owner can apply its existing bad-request policy.
    #[error("model provider rejected request parameters")]
    ProviderBadRequest {
        /// Native error object or string, not the complete response envelope.
        error: serde_json::Value,
    },
    /// The provider reported a content-policy refusal.
    #[error("model provider policy violation: {message}")]
    PolicyViolation {
        /// Trusted provider diagnostic.
        message: String,
    },
}

impl ModelError {
    /// Construct a request validation failure.
    pub fn invalid_request(message: impl Into<String>) -> Self {
        Self::InvalidRequest {
            message: message.into(),
        }
    }
}
