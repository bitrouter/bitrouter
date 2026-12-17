//! Closed provider finish reasons read from original payloads, never provider strings.
//!
//! String vocabularies reuse the protocol adapters' normalization; only the
//! facts those adapters intentionally collapse (the Responses incomplete
//! reason and client tool calls) are read here directly.

use bitrouter_ai::conversion::protocol::{chat_completions, messages};
use bitrouter_ai::{executions::FinishReason as Finish, types::FinishReason};
use serde_json::Value;

/// An unspecified canonical reason is unobserved, never a closed value.
fn closed(reason: Option<FinishReason>) -> Option<Finish> {
    Some(match reason? {
        FinishReason::Stop => Finish::Stop,
        FinishReason::Length => Finish::Length,
        FinishReason::ToolCalls => Finish::ToolCalls,
        FinishReason::ContentFilter => Finish::ContentFilter,
        FinishReason::Error(_) => Finish::Error,
        FinishReason::Other(_) => Finish::Other,
    })
}

/// A present non-string reason is still a provider reason outside the closed set.
fn reason(value: &Value, map: impl FnOnce(&str) -> Option<Finish>) -> Option<Finish> {
    match value {
        Value::Null => None,
        Value::String(reason) => map(reason),
        _ => Some(Finish::Other),
    }
}

/// `choices[0].finish_reason`, the choice the Chat adapter decodes, with its
/// refusal rule for a complete choice. Reading the same choice through the
/// same rule keeps the finish consistent with the attempt outcome.
/// <https://developers.openai.com/api/reference/resources/chat>
pub(super) fn chat(body: &Value) -> Option<Finish> {
    let choice = body.get("choices")?.as_array()?.first()?;
    let refusal = choice
        .get("message")
        .and_then(|message| message.get("refusal"))
        .and_then(Value::as_str)
        .is_some_and(|refusal| !refusal.is_empty());
    reason(choice.get("finish_reason")?, |reason| {
        closed(chat_completions::complete_choice_finish(reason, refusal))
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
    reason(response.get("status")?, |status| {
        Some(match status {
            "completed" => {
                let tool_calls = response
                    .get("output")
                    .and_then(Value::as_array)
                    .is_some_and(|output| {
                        bitrouter_ai::conversion::protocol::responses::has_client_call(output)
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
    })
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
        // A complete refusal is content-filter, except an explicit error.
        let refused = |finish| json!({"choices":[{"index":0,"finish_reason":finish,"message":{"role":"assistant","content":null,"refusal":"request declined"}}]});
        assert_eq!(chat(&refused("stop")), Some(Finish::ContentFilter));
        assert_eq!(chat(&refused("error")), Some(Finish::Error));
        assert_eq!(chat(&json!({"choices":[{"index":0}]})), None);
        // Only the decoded first choice counts, as in the adapter.
        assert_eq!(
            chat(
                &json!({"choices":[{"index":0,"finish_reason":null},{"index":1,"finish_reason":"error"}]})
            ),
            None
        );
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

    /// A native call the client runs ends the response with tool calls, as
    /// the Responses codec decodes it; a hosted shell call does not.
    #[test]
    fn responses_native_client_calls_finish_with_tool_calls() {
        let shell = |environment: Option<Value>| {
            let mut call = json!({"type":"shell_call","call_id":"call_1",
                "action":{"commands":["ls"],"timeout_ms":null,"max_output_length":null}});
            if let Some(environment) = environment {
                call["environment"] = environment;
            }
            call
        };
        let hosted = json!({"type":"container_reference","container_id":"cntr_1"});
        for (output, expected) in [
            (json!([shell(None)]), Finish::ToolCalls),
            (json!([shell(Some(Value::Null))]), Finish::ToolCalls),
            (json!([shell(Some(hosted))]), Finish::Stop),
            (
                json!([shell(None), {"type":"shell_call_output","call_id":"call_1",
                    "output":[]}]),
                Finish::Stop,
            ),
            (
                json!([{"type":"apply_patch_call","call_id":"call_2",
                    "operation":{"type":"delete_file","path":"a.txt"}}]),
                Finish::ToolCalls,
            ),
            (
                json!([{"type":"computer_call","call_id":"call_3","actions":[]}]),
                Finish::ToolCalls,
            ),
        ] {
            let response = json!({"status":"completed","output":output});
            assert_eq!(responses(&response), Some(expected), "{response}");
        }
    }
}
