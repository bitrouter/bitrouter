//! Error payloads of the control API, independent of HTTP transport errors.

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ErrorEnvelope {
    /// Contract that defines the error and its metadata.
    pub spec_version: super::Version,
    pub error: ErrorBody,
    /// Original operation identity when the server can safely disclose it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<crate::tenancy::identity::OperationId>,
}

#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}

// A remote peer can put arbitrary diagnostic material in either string.
redacted_contract_debug!(ErrorEnvelope, ErrorBody);
