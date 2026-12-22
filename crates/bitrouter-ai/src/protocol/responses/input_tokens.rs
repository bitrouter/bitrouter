//! Native input-count contracts, independent of response generation and usage.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// `POST /v1/responses/input_tokens`. The gateway requires an explicit model.
///
/// Parameters retain their native JSON, including nulls and heterogeneous input,
/// tool and schema objects. They are validated by the serving gateway before I/O.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CountRequest {
    pub model: String,
    #[serde(flatten)]
    pub parameters: Map<String, Value>,
}

/// Native count response discriminator.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum CountObject {
    #[serde(rename = "response.input_tokens")]
    InputTokens,
}

/// An input count is not generated usage or settlement evidence.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct CountResponse {
    pub object: CountObject,
    pub input_tokens: u64,
}
