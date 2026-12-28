//! Executions must not turn provider-owned state or actions into client work.
//! Check native items before a general-purpose codec can omit or flatten them.
//! Reasoning passes: the codecs show its visible text where the caller's
//! protocol has a place for it and never show its signature or encrypted form.
use bitrouter_ai::executions::Protocol;
use serde_json::Value;

pub(super) fn supported(protocol: Protocol, body: &Value) -> bool {
    match protocol {
        Protocol::Messages => {
            let supported_block = |block: &Value| {
                matches!(
                    block["type"].as_str(),
                    Some("text" | "tool_use" | "thinking" | "redacted_thinking")
                )
            };
            let event_supported = match body["type"].as_str() {
                Some(
                    "message"
                    | "message_start"
                    | "message_stop"
                    | "message_delta"
                    | "content_block_start"
                    | "content_block_stop"
                    | "ping",
                ) => true,
                Some("content_block_delta") => matches!(
                    body["delta"]["type"].as_str(),
                    Some("text_delta" | "thinking_delta" | "signature_delta" | "input_json_delta")
                ),
                _ => false,
            };
            event_supported
                && body["content"]
                    .as_array()
                    .is_none_or(|items| items.iter().all(supported_block))
                && body.get("content_block").is_none_or(supported_block)
        }
        Protocol::Responses => {
            let supported_item = |item: &Value| match item["type"].as_str() {
                Some("message") => item["content"]
                    .as_array()
                    .is_none_or(|parts| parts.iter().all(|part| part["type"] == "output_text")),
                Some("reasoning" | "function_call") => true,
                _ => false,
            };
            let response = body.get("response").unwrap_or(body);
            let event_supported = body["type"].as_str().is_none_or(|kind| {
                matches!(
                    kind,
                    "response.created"
                        | "response.in_progress"
                        | "response.content_part.added"
                        | "response.content_part.done"
                        | "response.output_text.done"
                        | "response.reasoning_summary_part.added"
                        | "response.reasoning_summary_part.done"
                        | "response.reasoning_summary_text.done"
                        | "response.reasoning_text.done"
                        | "response.output_item.added"
                        | "response.output_text.delta"
                        | "response.output_text.annotation.added"
                        | "response.reasoning_summary_text.delta"
                        | "response.reasoning_text.delta"
                        | "response.function_call_arguments.delta"
                        | "response.function_call_arguments.done"
                        | "response.output_item.done"
                        | "response.completed"
                        | "response.incomplete"
                )
            });
            event_supported
                && response["output"]
                    .as_array()
                    .is_none_or(|items| items.iter().all(supported_item))
                && body.get("item").is_none_or(supported_item)
                && response["incomplete_details"]["reason"]
                    .as_str()
                    .is_none_or(|reason| matches!(reason, "max_output_tokens" | "content_filter"))
        }
        Protocol::ChatCompletions => {
            // A multi-choice result cannot be represented by a single generation.
            body["choices"].as_array().is_none_or(|choices| {
                choices.len() <= 1
                    && choices.iter().all(|choice| {
                        choice["index"].as_u64().is_none_or(|index| index == 0)
                            && choice["logprobs"].is_null()
                            && choice["message"]["audio"].is_null()
                            && choice["delta"]["audio"].is_null()
                            && choice["delta"]["refusal"]
                                .as_str()
                                .is_none_or(str::is_empty)
                    })
            })
        }
    }
}
