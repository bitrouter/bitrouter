//! Original-provider evidence at the existing actual-send boundary.
//! Canonical Usage is deliberately never an input: its absent fields can be zero-filled.

use super::{ApiProtocol, BitrouterError, Result, SseEvent, StreamPart};
use crate::tenancy::receipts::{evidence::Protocol, journal::AttemptPermit};
use bitrouter_ai::tenancy::usage_evidence::{Finish, Source};
use serde_json::Value;

mod finish;

fn unavailable() -> BitrouterError {
    BitrouterError::Forbidden("tenant receipt evidence is unavailable".into())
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
        // A complete JSON body without a finish reason asserts its absence.
        permit
            .observe_finish(finish.unwrap_or(Finish::Absent))
            .map_err(|_| unavailable())?;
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
        permit.observe_finish(finish).map_err(|_| unavailable())?;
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
fn event_finish(wire: &ApiProtocol, label: Option<&str>, body: &Value) -> Option<Finish> {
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

pub(super) fn batch(
    permit: &Option<AttemptPermit>,
    parts: &[StreamPart],
    mut terminal: bool,
) -> Result<()> {
    if permit.is_none() {
        return Ok(());
    }
    for part in parts {
        if terminal && !matches!(part, StreamPart::Usage { .. }) {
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

/// The native lane calls this with the retained original object, never canonical Usage.
pub(super) fn native(
    permit: &mut Option<AttemptPermit>,
    source: Source,
    body: &Value,
) -> Result<()> {
    if let Some(permit) = permit {
        match body.get("usageMetadata") {
            Some(usage) => permit.observe_usage_frame(Protocol::GenerateContent, source, usage),
            None => permit.incomplete_usage(),
        }
        .map_err(|_| unavailable())?;
        if source == Source::Json
            && let Some(finish) = finish::generate_content(body)
        {
            permit.observe_finish(finish).map_err(|_| unavailable())?;
        }
    }
    Ok(())
}

/// A native stream's finish comes from the decoder's primary-candidate tracking,
/// so a later frame for a secondary candidate never overwrites it.
pub(super) fn native_stream_finish(
    permit: &mut Option<AttemptPermit>,
    terminal: &StreamPart,
    primary_tool_call: bool,
) -> Result<()> {
    if let (Some(permit), StreamPart::Finish { reason }) = (permit, terminal) {
        permit
            .observe_finish(finish::generate_content_stream(reason, primary_tool_call))
            .map_err(|_| unavailable())?;
    }
    Ok(())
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
