//! Validation shared by successful complete provider bodies and Core.

use bitrouter_ai::types::{ApiProtocol, GenerateResult};
use serde_json::Value;

use crate::error::{ModelError, Result};

/// Decode a successful HTTP/native body using a caller-supplied projection.
///
/// The embedding owner has already checked HTTP status. This applies Core's
/// existing Responses terminal/ID checks and response-error classification,
/// retaining independently reported Chat usage when its content is malformed.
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
    let usage = if *protocol == ApiProtocol::ChatCompletions {
        json.get("usage")
            .and_then(crate::protocol::chat_completions::parse_usage)
            .map(Box::new)
    } else {
        None
    };
    project(json).map_err(|error| match response_error(error) {
        ModelError::InvalidResponse {
            message,
            usage: observed,
        } => ModelError::InvalidResponse {
            message,
            usage: observed.or(usage),
        },
        error => error,
    })
}

fn response_error(error: ModelError) -> ModelError {
    match error {
        error @ (ModelError::Provider { .. }
        | ModelError::PolicyViolation { .. }
        | ModelError::InvalidResponse { .. }) => error,
        error => ModelError::InvalidResponse {
            message: error.to_string(),
            usage: None,
        },
    }
}

fn validate_responses_terminal(json: &Value) -> Result<()> {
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
