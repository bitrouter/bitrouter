//! Closed provider finish reasons read from original payloads, never provider strings.
//!
//! String vocabularies reuse the protocol adapters' normalization; only the
//! facts those adapters intentionally collapse (the Responses incomplete
//! reason and client tool calls) are read here directly.

use crate::gateway::model::protocol::{chat_completions, generate_content, messages};
use bitrouter_ai::{tenancy::usage_evidence::Finish, types::FinishReason};
use serde_json::Value;

fn closed(reason: Option<FinishReason>) -> Finish {
    match reason {
        None => Finish::Absent,
        Some(FinishReason::Stop) => Finish::Stop,
        Some(FinishReason::Length) => Finish::Length,
        Some(FinishReason::ToolCalls) => Finish::ToolCalls,
        Some(FinishReason::ContentFilter) => Finish::ContentFilter,
        Some(FinishReason::Error(_)) => Finish::Error,
        Some(FinishReason::Other(_)) => Finish::Other,
    }
}

/// A present non-string reason is still a provider reason outside the closed set.
fn reason(value: &Value, map: impl FnOnce(&str) -> Finish) -> Option<Finish> {
    match value {
        Value::Null => None,
        Value::String(reason) => Some(map(reason)),
        _ => Some(Finish::Other),
    }
}

/// `choices[].finish_reason`, the first non-null one in choice order.
/// <https://developers.openai.com/api/reference/resources/chat>
pub(super) fn chat(body: &Value) -> Option<Finish> {
    body.get("choices")?
        .as_array()?
        .iter()
        .filter_map(|choice| choice.get("finish_reason"))
        .find_map(|value| {
            reason(value, |reason| {
                closed(chat_completions::parse_finish_reason(reason))
            })
        })
}

/// Messages `stop_reason`, on the message object or a `message_delta` delta.
/// <https://platform.claude.com/docs/en/build-with-claude/handling-stop-reasons>
pub(super) fn messages(holder: &Value) -> Option<Finish> {
    reason(holder.get("stop_reason")?, |reason| {
        closed(messages::stop_reason_to_finish(reason))
    })
}

/// Responses terminal `status`, its `incomplete_details.reason`, and client tool calls.
/// <https://developers.openai.com/api/reference/resources/responses>
pub(super) fn responses(response: &Value) -> Option<Finish> {
    reason(response.get("status")?, |status| match status {
        "completed" => {
            let tool_calls = response
                .get("output")
                .and_then(Value::as_array)
                .is_some_and(|output| {
                    output.iter().any(|item| {
                        matches!(
                            item.get("type").and_then(Value::as_str),
                            Some("function_call" | "custom_tool_call")
                        )
                    })
                });
            if tool_calls {
                Finish::ToolCalls
            } else {
                Finish::Stop
            }
        }
        "incomplete" => match response
            .get("incomplete_details")
            .and_then(|details| details.get("reason"))
            .and_then(Value::as_str)
        {
            Some("max_output_tokens") => Finish::Length,
            Some("content_filter") => Finish::ContentFilter,
            _ => Finish::Other,
        },
        "failed" => Finish::Error,
        _ => Finish::Other,
    })
}

/// A JSON body's primary (first) candidate `finishReason`; `STOP` with a function call is a tool call.
/// <https://github.com/googleapis/googleapis/blob/master/google/ai/generativelanguage/v1beta/generative_service.proto>
pub(super) fn generate_content(body: &Value) -> Option<Finish> {
    let candidate = body.get("candidates")?.as_array()?.first()?;
    let finish = reason(candidate.get("finishReason")?, |reason| {
        closed(generate_content::finish_reason(reason))
    })?;
    let function_call = candidate
        .get("content")
        .and_then(|content| content.get("parts"))
        .and_then(Value::as_array)
        .is_some_and(|parts| parts.iter().any(|part| part.get("functionCall").is_some()));
    Some(tool_call(finish, function_call))
}

/// The stream decoder's primary-candidate terminal, tracked across frames.
pub(super) fn generate_content_stream(reason: &FinishReason, function_call: bool) -> Finish {
    tool_call(closed(Some(reason.clone())), function_call)
}

fn tool_call(finish: Finish, function_call: bool) -> Finish {
    if finish == Finish::Stop && function_call {
        Finish::ToolCalls
    } else {
        finish
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn chat_finish_reasons_are_closed() {
        for (raw, expected) in [
            (json!("stop"), Some(Finish::Stop)),
            (json!("length"), Some(Finish::Length)),
            (json!("tool_calls"), Some(Finish::ToolCalls)),
            (json!("function_call"), Some(Finish::ToolCalls)),
            (json!("content_filter"), Some(Finish::ContentFilter)),
            (json!("error"), Some(Finish::Error)),
            (json!("provider_specific"), Some(Finish::Other)),
            (json!(7), Some(Finish::Other)),
            (Value::Null, None),
        ] {
            let body = json!({"choices":[{"index":0,"finish_reason":raw}]});
            assert_eq!(chat(&body), expected, "{raw}");
        }
        assert_eq!(chat(&json!({"choices":[{"index":0}]})), None);
        assert_eq!(chat(&json!({"choices":[],"usage":{}})), None);
        assert_eq!(chat(&json!({})), None);
    }

    #[test]
    fn messages_stop_reasons_are_closed() {
        for (raw, expected) in [
            ("end_turn", Finish::Stop),
            ("stop_sequence", Finish::Stop),
            ("max_tokens", Finish::Length),
            ("tool_use", Finish::ToolCalls),
            ("refusal", Finish::ContentFilter),
            ("pause_turn", Finish::Other),
            ("model_context_window_exceeded", Finish::Other),
        ] {
            assert_eq!(
                messages(&json!({"stop_reason": raw})),
                Some(expected),
                "{raw}"
            );
        }
        assert_eq!(messages(&json!({"stop_reason": null})), None);
        assert_eq!(messages(&json!({})), None);
    }

    #[test]
    fn responses_status_and_incomplete_reason_are_closed() {
        for (response, expected) in [
            (
                json!({"status":"completed","output":[{"type":"message"}]}),
                Some(Finish::Stop),
            ),
            (
                json!({"status":"completed","output":[{"type":"message"},{"type":"function_call"}]}),
                Some(Finish::ToolCalls),
            ),
            (
                json!({"status":"completed","output":[{"type":"custom_tool_call"}]}),
                Some(Finish::ToolCalls),
            ),
            (
                json!({"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}),
                Some(Finish::Length),
            ),
            (
                json!({"status":"incomplete","incomplete_details":{"reason":"content_filter"}}),
                Some(Finish::ContentFilter),
            ),
            (json!({"status":"incomplete"}), Some(Finish::Other)),
            (json!({"status":"failed"}), Some(Finish::Error)),
            (json!({"status":"cancelled"}), Some(Finish::Other)),
            (json!({"status":null}), None),
            (json!({}), None),
        ] {
            assert_eq!(responses(&response), expected, "{response}");
        }
    }

    #[test]
    fn generate_content_finish_reasons_are_closed() {
        for (candidate, expected) in [
            (json!({"finishReason":"STOP"}), Some(Finish::Stop)),
            (
                json!({"finishReason":"STOP","content":{"parts":[{"functionCall":{"name":"f"}}]}}),
                Some(Finish::ToolCalls),
            ),
            (json!({"finishReason":"MAX_TOKENS"}), Some(Finish::Length)),
            (
                json!({"finishReason":"SAFETY"}),
                Some(Finish::ContentFilter),
            ),
            (
                json!({"finishReason":"MALFORMED_FUNCTION_CALL"}),
                Some(Finish::Other),
            ),
            (
                json!({"finishReason":"FINISH_REASON_UNSPECIFIED"}),
                Some(Finish::Absent),
            ),
            (json!({"content":{"parts":[]}}), None),
        ] {
            let body = json!({"candidates":[candidate.clone()]});
            assert_eq!(generate_content(&body), expected, "{candidate}");
        }
    }
}
