//! Native Messages token-count contracts, separate from message creation.
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// `POST /v1/messages/count_tokens`, retaining native blocks and parameters.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CountRequest {
    pub model: String,
    pub messages: Vec<Value>,
    #[serde(flatten)]
    pub parameters: Map<String, Value>,
}

/// Anthropic's input estimate has no Responses object discriminator.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CountResponse {
    pub input_tokens: u64,
}
