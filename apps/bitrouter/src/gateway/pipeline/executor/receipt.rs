//! Original-provider evidence at the existing actual-send boundary.
//! Canonical Usage is deliberately never an input: its absent fields can be zero-filled.

use super::{ApiProtocol, BitrouterError, Result, StreamPart};
use crate::tenancy::receipts::{evidence::Protocol, journal::AttemptPermit};
use bitrouter_ai::conversion::protocol::SseEvent;
use bitrouter_ai::{executions::FinishReason, tenancy::usage_evidence::Source};
use serde_json::Value;

mod finish;

fn unavailable() -> BitrouterError {
    BitrouterError::Forbidden("tenant receipt evidence is unavailable".into())
}

pub(super) fn invalid_usage(permit: &mut Option<AttemptPermit>) -> Result<()> {
    if let Some(permit) = permit {
        permit.invalidate_usage().map_err(|_| unavailable())?;
    }
    Ok(())
}

/// An absent final counter is not a provider quantity. Capture absence only
/// when it belongs to a real accepted terminal, never manufacture an EOF frame.
pub(super) fn usage_unavailable(
    permit: &mut Option<AttemptPermit>,
    wire: &ApiProtocol,
    event: Option<&SseEvent>,
) -> Result<()> {
    invalid_usage(permit)?;
    let (Some(permit), Some(event)) = (permit, event) else {
        return Ok(());
    };
    let source = if *wire == ApiProtocol::ChatCompletions && event.data.trim() == "[DONE]" {
        Some(Source::ChatChunk)
    } else if let Ok(body) = serde_json::from_str::<Value>(&event.data) {
        let label = event.event.as_deref();
        if event_finish(wire, label, &body).is_none() {
            None
        } else if let Some((source, value)) = event_usage(wire, label, &body) {
            value.is_null().then_some(source)
        } else {
            match wire {
                ApiProtocol::Messages => Some(Source::MessageDelta),
                ApiProtocol::Responses => Some(Source::ResponseTerminal),
                ApiProtocol::ChatCompletions => Some(Source::ChatChunk),
                _ => None,
            }
        }
    } else {
        None
    };
    if let Some(source) = source {
        permit
            .observe_usage_frame(protocol(wire)?, source, &serde_json::json!({}))
            .map_err(|_| unavailable())?;
    }
    Ok(())
}

fn protocol(protocol: &ApiProtocol) -> Result<Protocol> {
    match protocol {
        ApiProtocol::ChatCompletions => Ok(Protocol::ChatCompletions),
        ApiProtocol::Responses => Ok(Protocol::Responses),
        ApiProtocol::Messages => Ok(Protocol::Messages),
        ApiProtocol::Decisions => Ok(Protocol::Decisions),
        _ => Err(unavailable()),
    }
}

pub(super) fn status(
    permit: &mut Option<AttemptPermit>,
    status: u16,
    retry_after: Option<u64>,
) -> Result<()> {
    if let Some(permit) = permit {
        if let Some(hop) = permit.operational() {
            hop.headers(status, retry_after);
        }
        permit.http_status(status).map_err(|_| unavailable())?;
    }
    Ok(())
}

/// Record that a WebSocket response started, which has no HTTP status.
pub(super) fn accepted(permit: &mut Option<AttemptPermit>) -> Result<()> {
    if let Some(permit) = permit {
        permit.accepted().map_err(|_| unavailable())?;
    }
    Ok(())
}

/// Close the attempt of a turn its provider provably did not accept.
pub(super) fn unaccepted(permit: &mut Option<AttemptPermit>, status: Option<u16>) -> Result<()> {
    if let Some(permit) = permit {
        match status {
            Some(status) => permit.http_status(status).map_err(|_| unavailable())?,
            None => permit.interrupted(),
        }
    }
    Ok(())
}

pub(super) fn json(
    permit: &mut Option<AttemptPermit>,
    wire: &ApiProtocol,
    body: &Value,
) -> Result<()> {
    if let Some(permit) = permit {
        match body.get("usage") {
            Some(usage) => permit.observe_usage(protocol(wire)?, usage),
            None => permit.incomplete_usage(),
        }
        .map_err(|_| unavailable())?;
        let finish = match wire {
            ApiProtocol::ChatCompletions => finish::chat(body),
            ApiProtocol::Responses => finish::responses(body),
            ApiProtocol::Messages => finish::messages(body),
            _ => None,
        };
        // A complete JSON body without a finish reason leaves it unobserved.
        permit.observe_finish(finish).map_err(|_| unavailable())?;
        if *wire == ApiProtocol::Responses {
            reasoning(permit, body.get("output"))?;
        }
    }
    Ok(())
}

/// Record the encrypted reasoning items in a Responses `output` array or item.
fn reasoning(permit: &mut AttemptPermit, items: Option<&Value>) -> Result<()> {
    let items = match items {
        Some(Value::Array(items)) => items.as_slice(),
        Some(item) => std::slice::from_ref(item),
        None => &[],
    };
    for item in items {
        if item.get("type").and_then(Value::as_str) == Some("reasoning")
            && let Some(encrypted) = bitrouter_ai::conversion::admission::encrypted_content(item)
        {
            permit
                .observe_reasoning(encrypted)
                .map_err(|_| unavailable())?;
        }
    }
    Ok(())
}

pub(super) fn json_text(
    permit: &mut Option<AttemptPermit>,
    wire: &ApiProtocol,
    text: &str,
) -> Result<()> {
    if permit.is_some()
        && let Ok(body) = serde_json::from_str(text)
    {
        json(permit, wire, &body)?;
    }
    Ok(())
}

pub(super) fn error_json_text(
    permit: &mut Option<AttemptPermit>,
    wire: &ApiProtocol,
    text: &str,
) -> Result<()> {
    if let Some(permit) = permit {
        match serde_json::from_str::<Value>(text) {
            Ok(body) => match body.get("usage") {
                Some(usage) => {
                    permit.observe_usage_frame(protocol(wire)?, Source::HttpError, usage)
                }
                None => permit.incomplete_usage(),
            },
            Err(_) => permit.observe_usage_frame(protocol(wire)?, Source::HttpError, &Value::Null),
        }
        .map_err(|_| unavailable())?;
    }
    Ok(())
}

/// Call only after the stateful decoder accepted this event's identity, or the
/// executor independently qualified its error-event usage via `error_event_usage`.
/// No arbitrary event gets a usage interpretation merely for containing that key.
pub(super) fn event(
    permit: &mut Option<AttemptPermit>,
    wire: &ApiProtocol,
    event: &SseEvent,
) -> Result<()> {
    let Some(permit) = permit else {
        return Ok(());
    };
    let Ok(body) = serde_json::from_str::<Value>(&event.data) else {
        return Ok(());
    };
    let label = event.event.as_deref();
    if let Some((source, usage)) = event_usage(wire, label, &body) {
        permit
            .observe_usage_frame(protocol(wire)?, source, usage)
            .map_err(|_| unavailable())?;
    }
    if let Some(finish) = event_finish(wire, label, &body) {
        permit
            .observe_finish(Some(finish))
            .map_err(|_| unavailable())?;
    }
    if *wire == ApiProtocol::Responses {
        match event_kind(wire, label, &body) {
            Some(Some("response.output_item.done")) => reasoning(permit, body.get("item"))?,
            Some(Some("response.completed")) => reasoning(
                permit,
                body.get("response")
                    .and_then(|response| response.get("output")),
            )?,
            _ => {}
        }
    }
    Ok(())
}

/// The qualified event kind, or `None` when the SSE label contradicts it.
fn event_kind<'a>(
    wire: &ApiProtocol,
    label: Option<&'a str>,
    body: &'a Value,
) -> Option<Option<&'a str>> {
    let kind = body.get("type").and_then(Value::as_str);
    // Messages requires named events, whereas Responses also accepts the SSE
    // default event. A JSON usage key must never turn an ignored ping into usage.
    // https://platform.claude.com/docs/en/build-with-claude/streaming
    // https://developers.openai.com/api/reference/resources/responses
    if matches!(wire, ApiProtocol::Messages) && (label.is_none() || label != kind) {
        return None;
    }
    let explicit = label.filter(|label| *label != "message");
    if matches!(wire, ApiProtocol::Responses)
        && explicit
            .zip(kind)
            .is_some_and(|(label, kind)| label != kind)
    {
        return None;
    }
    Some(kind.or(explicit))
}

/// Finish facts from the same eligible terminal-bearing events as usage.
fn event_finish(wire: &ApiProtocol, label: Option<&str>, body: &Value) -> Option<FinishReason> {
    let kind = event_kind(wire, label, body)?;
    match wire {
        ApiProtocol::ChatCompletions => finish::chat(body),
        ApiProtocol::Responses
            if matches!(
                kind,
                Some("response.completed" | "response.incomplete" | "response.failed")
            ) =>
        {
            finish::responses(body.get("response")?)
        }
        ApiProtocol::Messages if kind == Some("message_delta") => {
            finish::messages(body.get("delta")?)
        }
        _ => None,
    }
}

fn event_usage<'a>(
    wire: &ApiProtocol,
    label: Option<&str>,
    body: &'a Value,
) -> Option<(Source, &'a Value)> {
    let kind = event_kind(wire, label, body)?;
    let (source, usage) = match wire {
        ApiProtocol::ChatCompletions => (Source::ChatChunk, body.get("usage")),
        ApiProtocol::Responses
            if matches!(
                kind,
                Some("response.completed" | "response.incomplete" | "response.failed")
            ) =>
        {
            (
                Source::ResponseTerminal,
                body.get("response")
                    .and_then(|response| response.get("usage")),
            )
        }
        ApiProtocol::Messages if kind == Some("message_start") => (
            Source::MessageStart,
            body.get("message").and_then(|message| message.get("usage")),
        ),
        ApiProtocol::Messages if kind == Some("message_delta") => {
            (Source::MessageDelta, body.get("usage"))
        }
        _ => return None,
    };
    usage.map(|usage| (source, usage))
}

pub(super) fn complete(permit: &mut Option<AttemptPermit>, successful: bool) -> Result<()> {
    if let Some(permit) = permit {
        if let Some(hop) = permit.operational() {
            hop.terminal(successful);
        }
        permit
            .validated_completion(successful)
            .map_err(|_| unavailable())?;
    }
    Ok(())
}

/// Record an observed broken or abandoned accepted response as a failed attempt.
pub(super) fn interrupted(permit: &mut Option<AttemptPermit>) {
    if let Some(permit) = permit {
        permit.interrupted();
    }
}

/// A read failure on an accepted response is observable even when no native
/// output could be delivered. Local cancellation and storage faults retain
/// their original uncertainty.
pub(super) fn body_error(
    execution: Option<&crate::tenancy::execution::TenantExecution>,
    permit: &mut Option<AttemptPermit>,
    error: &BitrouterError,
) {
    use bitrouter_ai::executions::FailureClass;
    let Some(output) = execution.and_then(|execution| execution.named_output()) else {
        return;
    };
    let class = match error {
        BitrouterError::UpstreamTimeout => FailureClass::UpstreamTimeout,
        BitrouterError::Upstream { .. } => FailureClass::UpstreamDisconnect,
        BitrouterError::UpstreamInvalidResponse { .. }
        | BitrouterError::UpstreamInvalidUsage { .. } => FailureClass::UpstreamError,
        _ => return,
    };
    output.record_upstream(class);
    interrupted(permit);
}

pub(super) fn batch(
    permit: &Option<AttemptPermit>,
    parts: &[StreamPart],
    mut terminal: bool,
) -> Result<()> {
    if permit.is_none() {
        return Ok(());
    }
    for part in parts {
        if terminal
            && !matches!(
                part,
                StreamPart::Usage { .. } | StreamPart::UsageUnavailable
            )
        {
            return Err(BitrouterError::UpstreamInvalidResponse {
                message: "upstream sent content after its terminal".into(),
                usage: None,
            });
        }
        terminal |= part.is_terminal();
    }
    Ok(())
}

pub(in crate::gateway::pipeline) fn successful(part: &StreamPart) -> bool {
    match part {
        StreamPart::Finish {
            reason: bitrouter_ai::types::FinishReason::Error(_),
        } => false,
        StreamPart::ResponseCompleted { status, .. } => status != "failed",
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn messages_requires_matching_eligible_event_and_json_type() {
        let delta = json!({"type":"message_delta","usage":{"output_tokens":999}});
        for label in [
            None,
            Some("ping"),
            Some("message"),
            Some("message_start"),
            Some("unknown"),
        ] {
            assert!(
                event_usage(&ApiProtocol::Messages, label, &delta).is_none(),
                "{label:?}"
            );
        }
        assert_eq!(
            event_usage(&ApiProtocol::Messages, Some("message_delta"), &delta),
            Some((Source::MessageDelta, &delta["usage"]))
        );
        let missing_type = json!({"usage":{"output_tokens":999}});
        assert!(
            event_usage(&ApiProtocol::Messages, Some("message_delta"), &missing_type).is_none()
        );
        let start = json!({"type":"message_start","message":{"usage":{"input_tokens":0}}});
        assert!(event_usage(&ApiProtocol::Messages, Some("message_delta"), &start).is_none());
        assert_eq!(
            event_usage(&ApiProtocol::Messages, Some("message_start"), &start),
            Some((Source::MessageStart, &start["message"]["usage"]))
        );
    }

    #[test]
    fn responses_rejects_contradictory_labels_and_accepts_sse_default() {
        let body = json!({"type":"response.completed","response":{"usage":{"output_tokens":0}}});
        for label in [
            Some("ping"),
            Some("response.failed"),
            Some("response.incomplete"),
        ] {
            assert!(event_usage(&ApiProtocol::Responses, label, &body).is_none());
        }
        for label in [None, Some("message"), Some("response.completed")] {
            assert_eq!(
                event_usage(&ApiProtocol::Responses, label, &body),
                Some((Source::ResponseTerminal, &body["response"]["usage"]))
            );
        }
    }
}
