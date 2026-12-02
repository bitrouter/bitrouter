//! Bounded JSON decoding for outbound GenerateContent responses.

use crate::gateway::model::error::{ModelError, Result};
use serde_json::Value;

mod json;

pub(crate) fn value(text: &str) -> Result<Value> {
    if text.len() > bitrouter_ai::tenancy::generate_content::MAX_REQUEST_BYTES {
        return Err(ModelError::InvalidResponse {
            message: "native response limit".into(),
            usage: None,
        });
    }
    json::decode(text).map_err(|_| ModelError::InvalidResponse {
        message: "invalid native response JSON".into(),
        usage: None,
    })
}
