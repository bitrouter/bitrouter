//! Validation shared by successful complete provider bodies and Core.

use crate::types::{ApiProtocol, GenerateResult, Usage};
use serde_json::Value;

use crate::conversion::error::{ModelError, Result};

/// Decode a successful HTTP/native body using a caller-supplied projection.
///
/// The embedding owner has already checked HTTP status. This applies Core's
/// existing Responses terminal/ID checks and response-error classification,
/// retaining independently checked usage when content projection is malformed.
/// It performs no delivery, retry or billing decision.
///
/// Built-in consumers should use OutboundAdapter::parse_successful_response.
/// This callback form also lets Core apply the same validation to custom codecs.
///
/// # Errors
/// Rejects invalid JSON, non-success Responses terminals, missing response IDs,
/// and projection failures.
pub fn parse_successful_body(
    protocol: &ApiProtocol,
    text: &str,
    project: impl FnOnce(Value) -> Result<GenerateResult>,
) -> Result<GenerateResult> {
    let json: Value = serde_json::from_str(text).map_err(|error| ModelError::Decode {
        message: format!("upstream returned non-JSON body: {error}"),
    })?;
    if *protocol == ApiProtocol::Responses {
        validate_responses_terminal(&json)?;
    }
    let usage = match protocol {
        ApiProtocol::ChatCompletions => {
            crate::conversion::protocol::chat_completions::checked_usage(json.get("usage"))?
        }
        ApiProtocol::Responses => {
            crate::conversion::protocol::responses::checked_usage(json.get("usage"))?
        }
        ApiProtocol::Messages => {
            crate::conversion::protocol::messages::checked_usage(json.get("usage"))?
        }
        _ => None,
    }
    .map(Box::new);
    project(json).map_err(|error| with_observed_usage(error, usage))
}

/// Retain independently checked quantities on a projection failure. This does
/// not establish successful completion, replay authority or billable delivery.
pub(crate) fn with_observed_usage(error: ModelError, usage: Option<Box<Usage>>) -> ModelError {
    match response_error(error) {
        ModelError::InvalidResponse {
            message,
            usage: observed,
        } => ModelError::InvalidResponse {
            message,
            usage: observed.or(usage),
        },
        error => error,
    }
}

fn response_error(error: ModelError) -> ModelError {
    match error {
        error @ (ModelError::Provider { .. }
        | ModelError::ProviderBadRequest { .. }
        | ModelError::PolicyViolation { .. }
        | ModelError::InvalidUsage { .. }
        | ModelError::InvalidResponse { .. }) => error,
        error => ModelError::InvalidResponse {
            message: error.to_string(),
            usage: None,
        },
    }
}

fn validate_responses_terminal(json: &Value) -> Result<()> {
    if let Some((error @ ModelError::ProviderBadRequest { .. }, _)) =
        crate::conversion::protocol::responses::failed_terminal(json)
    {
        return Err(error);
    }
    let status = json.get("status").and_then(Value::as_str);
    if !matches!(status, Some("completed" | "incomplete")) {
        return Err(ModelError::InvalidResponse {
            message: format!(
                "Responses response has non-success terminal status '{}'",
                status.unwrap_or("<missing>")
            ),
            usage: None,
        });
    }
    if json
        .get("id")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err(ModelError::InvalidResponse {
            message: "Responses response missing non-empty 'id'".into(),
            usage: None,
        });
    }
    Ok(())
}
