//! Phase-2 protocol-conversion tests: the 4×4 inbound/outbound matrix plus the
//! v0 bug-regression suite.

use crate::gateway::model::capabilities::required_capabilities;
use crate::gateway::model::error::ModelError;
use crate::gateway::model::protocol::*;
use crate::gateway::model::target::ModelTarget;
use bitrouter_ai::conversion::protocol::SseEvent;
use bitrouter_ai::conversion::protocol::values::render_tool_result_output;
use bitrouter_ai::types::*;

fn request_projection_report(
    protocol: ApiProtocol,
    prompt: &Prompt,
) -> crate::gateway::model::error::Result<
    bitrouter_ai::conversion::conversion_report::ConversionReport,
> {
    match adapter_for(protocol)?.render_request(prompt) {
        Err(crate::gateway::model::error::ModelError::Incompatible { report }) => Ok(report),
        Err(error) => Err(error),
        Ok(_) => Err(crate::gateway::model::error::ModelError::invalid_request(
            "lossy projection was admitted",
        )),
    }
}

// ===== fixtures =====

/// Helper trait combining inbound + outbound; the 4 built-in adapter structs
/// implement both so the matrix tests can use a single handle for each
/// protocol.
trait BothAdapter: InboundAdapter + OutboundAdapter {}
impl<T: InboundAdapter + OutboundAdapter> BothAdapter for T {}

/// Test-only lookup that returns one of the four built-in adapters as a
/// `BothAdapter` so the matrix tests can call inbound + outbound methods on
/// the same value.
fn adapter_for(
    protocol: ApiProtocol,
) -> crate::gateway::model::error::Result<Box<dyn BothAdapter>> {
    Ok(match protocol {
        ApiProtocol::ChatCompletions => Box::new(chat_completions::ChatCompletionsAdapter),
        ApiProtocol::Messages => Box::new(messages::MessagesAdapter),
        ApiProtocol::Responses => Box::new(responses::ResponsesAdapter),
        ApiProtocol::Custom(_) | ApiProtocol::Decisions => {
            return Err(ModelError::invalid_request(
                "generation fixture requires a generation protocol",
            ));
        }
    })
}

fn all_protocols() -> [ApiProtocol; 3] {
    [
        ApiProtocol::Messages,
        ApiProtocol::ChatCompletions,
        ApiProtocol::Responses,
    ]
}

/// A minimal valid request body for `protocol`, carrying a single user turn —
/// enough for `parse_request` to succeed so a test can layer one extra field on.
fn minimal_request(
    protocol: ApiProtocol,
) -> crate::gateway::model::error::Result<serde_json::Value> {
    Ok(match protocol {
        ApiProtocol::Messages => serde_json::json!({
            "model": "m", "max_tokens": 1024,
            "messages": [{ "role": "user", "content": "hi" }],
        }),
        ApiProtocol::ChatCompletions => serde_json::json!({
            "model": "m", "messages": [{ "role": "user", "content": "hi" }],
        }),
        ApiProtocol::Responses => serde_json::json!({ "model": "m", "input": "hi" }),
        ApiProtocol::Custom(_) | ApiProtocol::Decisions => {
            return Err(ModelError::invalid_request(
                "generation fixture requires a generation protocol",
            ));
        }
    })
}

/// A canonical prompt exercising system + a user message + a tool definition.
fn sample_prompt() -> Prompt {
    Prompt {
        model: "test-model".to_string(),
        system: Some("be brief".to_string()),
        system_provider_metadata: Default::default(),
        messages: vec![Message::text(Role::User, "what is 2+2?")],
        tools: vec![Tool::Function {
            name: "calculator".to_string(),
            description: Some("does math".to_string()),
            parameters: serde_json::json!({ "type": "object" }),
            strict: None,
            provider_metadata: Default::default(),
        }],
        params: GenerationParams {
            temperature: Some(0.5),
            max_tokens: Some(256),
            ..Default::default()
        },
        response_format: None,
        tool_choice: None,
        stream: false,
    }
}

/// A canonical result with reasoning + text + a tool call, in that order — the
/// order must survive every conversion (v0 #416, #454-1).
fn sample_result() -> GenerateResult {
    let mut reasoning_metadata = ProviderMetadata::new();
    set_provider_metadata(
        &mut reasoning_metadata,
        "anthropic",
        "signature",
        "SIG-sample-reasoning".into(),
    );
    GenerateResult {
        content: vec![
            Content::Reasoning {
                text: "thinking...".to_string(),
                provider_metadata: reasoning_metadata,
                native: None,
            },
            Content::Text {
                text: "the answer is 4".to_string(),
                provider_metadata: Default::default(),
            },
            Content::ToolCall {
                id: "call_1".to_string(),
                name: "calculator".to_string(),
                arguments: "{\"op\":\"add\"}".to_string(),
                provider_executed: false,
                dynamic: false,
                provider_metadata: Default::default(),
            },
        ],
        usage: Some(Usage {
            prompt_tokens: 12,
            completion_tokens: 8,
            reasoning_tokens: 3,
            ..Default::default()
        }),
        finish_reason: Some(FinishReason::Stop),
        response_id: None,
        stop_details: None,
        provider_metadata: Default::default(),
    }
}

/// Explicit synthetic provider observation for successful framing fixtures.
/// Helpers that encode/decode streams never invent usage or terminal events.
fn observed_fixture_usage() -> Usage {
    Usage {
        prompt_tokens: 5,
        completion_tokens: 3,
        origin: UsageOrigin::ProviderReported,
        ..Default::default()
    }
}

fn observed_fixture_usage_part() -> StreamPart {
    StreamPart::Usage {
        usage: observed_fixture_usage(),
    }
}

fn complete_messages_tail() -> [(&'static str, serde_json::Value); 2] {
    [
        (
            "message_delta",
            serde_json::json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},
                "usage":{"input_tokens":5,"output_tokens":3}}),
        ),
        ("message_stop", serde_json::json!({"type":"message_stop"})),
    ]
}

fn text_of(content: &[Content]) -> String {
    content
        .iter()
        .filter_map(|c| match c {
            Content::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// Semantically equivalent provider-reported usage expressed in each
/// protocol's official response shape. OpenAI's two APIs can represent every
/// canonical bucket; Anthropic has no distinct reasoning counter; Gemini has
/// no cache-write counter.
///
/// References pinned by these fixtures:
/// - <https://developers.openai.com/api/reference/resources/chat/subresources/completions/methods/create>
/// - <https://developers.openai.com/api/reference/resources/responses/methods/create>
/// - <https://platform.claude.com/docs/en/api/messages/create>
/// - <https://ai.google.dev/api/generate-content#UsageMetadata>
fn official_usage(protocol: ApiProtocol) -> Usage {
    Usage {
        prompt_tokens: 1_000,
        completion_tokens: 150,
        reasoning_tokens: if protocol == ApiProtocol::Messages {
            0
        } else {
            50
        },
        cache_read_tokens: 600,
        cache_write_tokens: 100,
        origin: UsageOrigin::ProviderReported,
        ..Default::default()
    }
}

fn official_usage_response(protocol: ApiProtocol) -> serde_json::Value {
    match protocol {
        ApiProtocol::ChatCompletions => serde_json::json!({
            "id": "chatcmpl-usage",
            "object": "chat.completion",
            "model": "openai/gpt-test",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 1_000,
                "completion_tokens": 150,
                "total_tokens": 1_150,
                "prompt_tokens_details": {
                    "cached_tokens": 600,
                    "cache_write_tokens": 100
                },
                "completion_tokens_details": {"reasoning_tokens": 50}
            }
        }),
        ApiProtocol::Responses => serde_json::json!({
            "id": "resp_usage",
            "object": "response",
            "status": "completed",
            "model": "openai/gpt-test",
            "output": [{
                "type": "message",
                "id": "msg_usage",
                "role": "assistant",
                "status": "completed",
                "content": [{"type": "output_text", "text": "ok", "annotations": []}]
            }],
            "usage": {
                "input_tokens": 1_000,
                "output_tokens": 150,
                "total_tokens": 1_150,
                "input_tokens_details": {
                    "cached_tokens": 600,
                    "cache_write_tokens": 100
                },
                "output_tokens_details": {"reasoning_tokens": 50}
            }
        }),
        ApiProtocol::Messages => serde_json::json!({
            "id": "msg_usage",
            "type": "message",
            "role": "assistant",
            "model": "anthropic/claude-test",
            "content": [{"type": "text", "text": "ok"}],
            "stop_reason": "end_turn",
            "usage": {
                "input_tokens": 300,
                "output_tokens": 150,
                "cache_read_input_tokens": 600,
                "cache_creation_input_tokens": 100
            }
        }),
        ApiProtocol::Custom(_) | ApiProtocol::Decisions => serde_json::Value::Null,
    }
}

fn official_usage_stream(protocol: ApiProtocol) -> Vec<SseEvent> {
    match protocol {
        ApiProtocol::ChatCompletions => vec![
            SseEvent {
                event: None,
                data: serde_json::json!({
                    "id": "chatcmpl-usage",
                    "object": "chat.completion.chunk",
                    "model": "openai/gpt-test",
                    "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]
                })
                .to_string(),
            },
            SseEvent {
                event: None,
                data: serde_json::json!({
                    "id": "chatcmpl-usage",
                    "object": "chat.completion.chunk",
                    "model": "openai/gpt-test",
                    "choices": [],
                    "usage": {
                        "prompt_tokens": 1_000,
                        "completion_tokens": 150,
                        "total_tokens": 1_150,
                        "prompt_tokens_details": {
                            "cached_tokens": 600,
                            "cache_write_tokens": 100
                        },
                        "completion_tokens_details": {"reasoning_tokens": 50}
                    }
                })
                .to_string(),
            },
        ],
        ApiProtocol::Responses => vec![SseEvent {
            event: Some("response.completed".to_string()),
            data: serde_json::json!({
                "type": "response.completed",
                "sequence_number": 9,
                "response": {
                    "id": "resp_usage",
                    "object": "response",
                    "status": "completed",
                    "model": "openai/gpt-test",
                    "output": [],
                    "usage": {
                        "input_tokens": 1_000,
                        "output_tokens": 150,
                        "total_tokens": 1_150,
                        "input_tokens_details": {
                            "cached_tokens": 600,
                            "cache_write_tokens": 100
                        },
                        "output_tokens_details": {"reasoning_tokens": 50}
                    }
                }
            })
            .to_string(),
        }],
        ApiProtocol::Messages => vec![
            SseEvent {
                event: Some("message_start".to_string()),
                data: serde_json::json!({
                    "type": "message_start",
                    "message": {
                        "id": "msg_usage",
                        "type": "message",
                        "role": "assistant",
                        "model": "anthropic/claude-test",
                        "content": [],
                        "stop_reason": null,
                        "usage": {
                            "input_tokens": 300,
                            "output_tokens": 0,
                            "cache_read_input_tokens": 600,
                            "cache_creation_input_tokens": 100
                        }
                    }
                })
                .to_string(),
            },
            SseEvent {
                event: Some("message_delta".to_string()),
                data: serde_json::json!({
                    "type": "message_delta",
                    "delta": {"stop_reason": "end_turn", "stop_sequence": null},
                    "usage": {"output_tokens": 150}
                })
                .to_string(),
            },
            SseEvent {
                event: Some("message_stop".to_string()),
                data: serde_json::json!({"type": "message_stop"}).to_string(),
            },
        ],
        ApiProtocol::Custom(_) | ApiProtocol::Decisions => Vec::new(),
    }
}

fn assert_usage(actual: &Usage, expected: &Usage, context: &str) {
    assert_eq!(
        actual.prompt_tokens, expected.prompt_tokens,
        "{context}: prompt"
    );
    assert_eq!(
        actual.completion_tokens, expected.completion_tokens,
        "{context}: completion"
    );
    assert_eq!(
        actual.reasoning_tokens, expected.reasoning_tokens,
        "{context}: reasoning"
    );
    assert_eq!(
        actual.cache_read_tokens, expected.cache_read_tokens,
        "{context}: cache read"
    );
    assert_eq!(
        actual.cache_write_tokens, expected.cache_write_tokens,
        "{context}: cache write"
    );
}

fn expected_after_wire(mut usage: Usage, protocol: ApiProtocol) -> Usage {
    if protocol == ApiProtocol::Messages {
        usage.reasoning_tokens = 0;
    }
    usage
}

fn assert_optional_counter(value: &serde_json::Value, expected: u64) {
    if expected == 0 {
        assert!(
            value.is_null() || value.as_u64() == Some(0),
            "zero-valued optional counter must be absent or zero, got {value}"
        );
    } else {
        assert_eq!(value.as_u64(), Some(expected));
    }
}

fn assert_official_usage_wire(protocol: ApiProtocol, wire: &serde_json::Value, usage: &Usage) {
    match protocol {
        ApiProtocol::ChatCompletions => {
            assert_eq!(wire["prompt_tokens"], usage.prompt_tokens);
            assert_eq!(wire["completion_tokens"], usage.completion_tokens);
            assert_eq!(wire["total_tokens"], usage.total());
            assert_optional_counter(
                &wire["prompt_tokens_details"]["cached_tokens"],
                usage.cache_read_tokens,
            );
            assert_optional_counter(
                &wire["prompt_tokens_details"]["cache_write_tokens"],
                usage.cache_write_tokens,
            );
            assert_optional_counter(
                &wire["completion_tokens_details"]["reasoning_tokens"],
                usage.reasoning_tokens,
            );
        }
        ApiProtocol::Responses => {
            assert_eq!(wire["input_tokens"], usage.prompt_tokens);
            assert_eq!(wire["output_tokens"], usage.completion_tokens);
            assert_eq!(wire["total_tokens"], usage.total());
            assert_optional_counter(
                &wire["input_tokens_details"]["cached_tokens"],
                usage.cache_read_tokens,
            );
            assert_optional_counter(
                &wire["input_tokens_details"]["cache_write_tokens"],
                usage.cache_write_tokens,
            );
            assert_eq!(
                wire["output_tokens_details"]["reasoning_tokens"],
                usage.reasoning_tokens
            );
        }
        ApiProtocol::Messages => {
            assert_eq!(
                wire["input_tokens"],
                usage
                    .prompt_tokens
                    .saturating_sub(usage.cache_read_tokens)
                    .saturating_sub(usage.cache_write_tokens)
            );
            assert_eq!(wire["output_tokens"], usage.completion_tokens);
            assert_optional_counter(&wire["cache_read_input_tokens"], usage.cache_read_tokens);
            assert_optional_counter(
                &wire["cache_creation_input_tokens"],
                usage.cache_write_tokens,
            );
        }
        ApiProtocol::Custom(_) | ApiProtocol::Decisions => (),
    }
}

fn usage_from_parts(parts: &[StreamPart]) -> Option<Usage> {
    let mut latest = None;
    for part in parts {
        match part {
            StreamPart::UsageUnavailable => latest = None,
            StreamPart::Usage { usage }
            | StreamPart::ResponseCompleted {
                usage: Some(usage), ..
            } => latest = Some(usage.clone()),
            _ => {}
        }
    }
    latest
}

#[test]
fn usage_fixture_reader_keeps_latest_observation_and_clears_unknown_final_usage() {
    let first = observed_fixture_usage();
    let mut final_usage = first.clone();
    final_usage.completion_tokens = 7;
    let mut parts = vec![
        StreamPart::Usage { usage: first },
        StreamPart::Usage {
            usage: final_usage.clone(),
        },
    ];
    assert_eq!(
        usage_from_parts(&parts).map(|usage| usage.completion_tokens),
        Some(7)
    );
    parts.push(StreamPart::UsageUnavailable);
    parts.push(StreamPart::Finish {
        reason: FinishReason::Stop,
    });
    assert!(usage_from_parts(&parts).is_none());
    final_usage.completion_tokens = 0;
    assert_eq!(
        usage_from_parts(&[StreamPart::Usage { usage: final_usage }])
            .map(|usage| usage.completion_tokens),
        Some(0)
    );
}

fn decode_usage_stream(protocol: ApiProtocol, events: &[SseEvent]) -> Option<Usage> {
    let mut decoder = adapter_for(protocol).ok()?.stream_decoder();
    let mut parts = Vec::new();
    for event in events {
        let decoded = decoder.decode(event);
        assert!(decoded.is_ok(), "official stream event failed to decode");
        let Ok(decoded) = decoded else {
            return None;
        };
        parts.extend(decoded);
    }
    let finished = decoder.finish();
    assert!(finished.is_ok(), "official stream failed at EOF");
    let Ok(finished) = finished else {
        return None;
    };
    parts.extend(finished);
    usage_from_parts(&parts)
}

fn usage_wire_from_frames(protocol: ApiProtocol, frames: &[SseFrame]) -> Option<serde_json::Value> {
    frames.iter().rev().find_map(|frame| {
        let SseFrame::Event { data, .. } = frame else {
            return None;
        };
        let json: serde_json::Value = serde_json::from_str(data).ok()?;
        match protocol {
            ApiProtocol::ChatCompletions => json.get("usage").cloned(),
            ApiProtocol::Responses => json
                .get("response")
                .and_then(|response| response.get("usage"))
                .cloned(),
            ApiProtocol::Messages => (json.get("type").and_then(|v| v.as_str())
                == Some("message_delta"))
            .then(|| json.get("usage").cloned())
            .flatten(),
            ApiProtocol::Custom(_) | ApiProtocol::Decisions => None,
        }
    })
}

// ===== 4×4 conversion matrix =====

/// The full inbound→outbound matrix: exercise all six conversion functions for
/// every (inbound, outbound) pair and assert the request body and the response
/// text survive the round trip.
#[test]
fn conversion_matrix_4x4_non_streaming() -> crate::gateway::model::error::Result<()> {
    for inbound_proto in all_protocols() {
        for outbound_proto in all_protocols() {
            let inbound = adapter_for(inbound_proto.clone())?;
            let outbound = adapter_for(outbound_proto.clone())?;
            let canonical = sample_prompt();

            // client → router (inbound parse of an inbound-rendered request)
            let client_req = inbound
                .render_request(&canonical)
                .unwrap_or_else(|e| panic!("{inbound_proto:?} render_request: {e}"));
            let prompt = inbound
                .parse_request(client_req)
                .unwrap_or_else(|e| panic!("{inbound_proto:?} parse_request: {e}"));
            assert_eq!(
                prompt.messages.len(),
                1,
                "{inbound_proto:?}→{outbound_proto:?}: message survived inbound round trip"
            );
            assert_eq!(prompt.messages[0].role, Role::User);

            // router → provider (outbound render)
            let provider_req = outbound.render_request(&prompt).unwrap_or_else(|e| {
                panic!("{inbound_proto:?}→{outbound_proto:?} outbound render_request: {e}")
            });
            assert!(provider_req.is_object());

            // provider → router (outbound parse of an outbound-rendered response)
            let provider_resp = outbound
                .render_response(&sample_result(), &prompt, "resp_1")
                .unwrap_or_else(|e| panic!("{outbound_proto:?} render_response: {e}"));
            let result = outbound.parse_response(provider_resp).unwrap_or_else(|e| {
                panic!("{inbound_proto:?}→{outbound_proto:?} parse_response: {e}")
            });
            assert_eq!(
                text_of(&result.content),
                "the answer is 4",
                "{inbound_proto:?}→{outbound_proto:?}: response text survived"
            );

            // router → client (inbound render)
            let client_resp = inbound
                .render_response(&result, &prompt, "resp_1")
                .unwrap_or_else(|e| panic!("{inbound_proto:?} render_response: {e}"));
            assert!(
                client_resp.is_object(),
                "{inbound_proto:?}→{outbound_proto:?}: client response is a JSON object"
            );
        }
    }
    Ok(())
}

/// Decode official provider response shapes, cross-render them through every
/// target encoder, assert the exact documented target fields, then decode the
/// rendered target again. This is the non-streaming usage half of the 4×4
/// protocol matrix.
#[test]
fn usage_conversion_matrix_4x4_non_streaming_official_wire()
-> crate::gateway::model::error::Result<()> {
    for source_protocol in all_protocols() {
        let source = adapter_for(source_protocol.clone())?;
        let parsed = source.parse_response(official_usage_response(source_protocol.clone()));
        assert!(
            parsed.is_ok(),
            "{source_protocol:?}: official response must decode"
        );
        let Ok(parsed) = parsed else {
            continue;
        };
        assert!(
            parsed.usage.is_some(),
            "{source_protocol:?}: decoded usage is missing"
        );
        let Some(source_usage) = parsed.usage.as_ref() else {
            continue;
        };
        assert_usage(
            source_usage,
            &official_usage(source_protocol.clone()),
            &format!("{source_protocol:?} official non-stream decoder"),
        );

        for target_protocol in all_protocols() {
            let target = adapter_for(target_protocol.clone())?;
            let rendered = target.render_response(&parsed, &sample_prompt(), "usage-matrix");
            assert!(
                rendered.is_ok(),
                "{source_protocol:?}->{target_protocol:?}: response render failed"
            );
            let Ok(rendered) = rendered else {
                continue;
            };
            let wire_usage = rendered.get("usage");
            assert!(
                wire_usage.is_some(),
                "{source_protocol:?}->{target_protocol:?}: wire usage missing"
            );
            let Some(wire_usage) = wire_usage else {
                continue;
            };
            assert_official_usage_wire(target_protocol.clone(), wire_usage, source_usage);

            let reparsed = target.parse_response(rendered);
            assert!(
                reparsed.is_ok(),
                "{source_protocol:?}->{target_protocol:?}: rendered response must decode"
            );
            let Ok(reparsed) = reparsed else {
                continue;
            };
            assert!(
                reparsed.usage.is_some(),
                "{source_protocol:?}->{target_protocol:?}: reparsed usage missing"
            );
            let Some(reparsed_usage) = reparsed.usage.as_ref() else {
                continue;
            };
            let expected = expected_after_wire(source_usage.clone(), target_protocol.clone());
            assert_usage(
                reparsed_usage,
                &expected,
                &format!("{source_protocol:?}->{target_protocol:?} non-stream round trip"),
            );
        }
    }
    Ok(())
}

/// Responses clients such as LiteLLM deserialize `created_at` as part of the
/// standard response object.  Omitting it turns an otherwise successful HTTP
/// response into a client-side schema error and may trigger duplicate retries.
#[test]
fn responses_non_streaming_response_includes_created_at() -> crate::gateway::model::error::Result<()>
{
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let before = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("test clock must be after the Unix epoch")
        .as_secs();

    let rendered = adapter
        .render_response(&sample_result(), &sample_prompt(), "resp_created_at")
        .unwrap();

    let created_at = rendered["created_at"]
        .as_u64()
        .expect("Responses response.created_at must be an integer Unix timestamp");
    let after = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("test clock must be after the Unix epoch")
        .as_secs();
    assert!(
        (before..=after).contains(&created_at),
        "response.created_at {created_at} must be generated during rendering ({before}..={after})"
    );
    Ok(())
}

/// The streaming matrix: for every outbound protocol, encode a canonical part
/// stream, decode it back, and assert visible text/tool-call parts survive.
/// Unsigned reasoning survives on protocols that can carry provider-agnostic
/// reasoning; Messages intentionally drops it because Claude Code replays
/// Anthropic `thinking` blocks into follow-up requests.
#[test]
fn conversion_matrix_4x4_streaming() -> crate::gateway::model::error::Result<()> {
    let canonical_parts = vec![
        StreamPart::ReasoningDelta {
            text: "hmm ".to_string(),
            source_kind: None,
        },
        StreamPart::TextDelta {
            text: "the ".to_string(),
        },
        StreamPart::TextDelta {
            text: "answer".to_string(),
        },
        StreamPart::ToolCallDelta {
            id: "call_9".to_string(),
            name: Some("calc".to_string()),
            arguments: "{\"x\":1}".to_string(),
            provider_metadata: Default::default(),
        },
        StreamPart::Usage {
            usage: Usage {
                prompt_tokens: 5,
                completion_tokens: 3,
                reasoning_tokens: 1,
                ..Default::default()
            },
        },
        StreamPart::Finish {
            reason: FinishReason::Stop,
        },
    ];

    for outbound_proto in all_protocols() {
        let outbound = adapter_for(outbound_proto.clone())?;
        // encode canonical → outbound SSE frames
        let mut encoder = outbound.stream_encoder("resp_s", "test-model");
        let mut frames = Vec::new();
        for part in &canonical_parts {
            frames.extend(encoder.encode(part)?);
        }
        frames.extend(encoder.finish()?);

        // decode outbound SSE frames → canonical parts
        let mut decoder = outbound.stream_decoder();
        let mut decoded = Vec::new();
        for frame in &frames {
            if let SseFrame::Event { event, data } = frame {
                let sse = SseEvent {
                    event: event.clone(),
                    data: data.clone(),
                };
                decoded.extend(decoder.decode(&sse)?);
            }
        }
        decoded.extend(decoder.finish()?);

        let text: String = decoded
            .iter()
            .filter_map(|p| match p {
                StreamPart::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            text, "the answer",
            "{outbound_proto:?}: streaming text survived encode→decode"
        );
        let reasoning_survived = decoded
            .iter()
            .any(|p| matches!(p, StreamPart::ReasoningDelta { .. }));
        if outbound_proto == ApiProtocol::Messages {
            assert!(
                !reasoning_survived,
                "{outbound_proto:?}: unsigned reasoning must not become Anthropic thinking"
            );
        } else {
            assert!(
                reasoning_survived,
                "{outbound_proto:?}: reasoning delta survived"
            );
        }
        assert!(
            decoded
                .iter()
                .any(|p| matches!(p, StreamPart::ToolCallDelta { .. })),
            "{outbound_proto:?}: tool-call delta survived"
        );
        assert!(
            decoded.iter().any(|p| p.is_terminal()),
            "{outbound_proto:?}: terminal part (Finish / ResponseCompleted) survived"
        );

        // and the decoded stream re-encodes in every inbound protocol, native
        // reasoning of the Responses wire included
        for inbound_proto in all_protocols() {
            let inbound = adapter_for(inbound_proto.clone())?;
            let mut enc = inbound.stream_encoder("resp_s", "test-model");
            for part in &decoded {
                enc.encode(part)?;
            }
        }
    }
    Ok(())
}

/// The streaming companion to the non-streaming matrix. Each source decoder
/// consumes the provider's documented SSE/chunk shape. Its canonical usage is
/// then encoded by every target protocol, checked at the exact wire path, and
/// decoded once more to catch asymmetric encoder/decoder bugs.
#[test]
fn usage_conversion_matrix_4x4_streaming_official_wire() -> crate::gateway::model::error::Result<()>
{
    for source_protocol in all_protocols() {
        let source_usage = decode_usage_stream(
            source_protocol.clone(),
            &official_usage_stream(source_protocol.clone()),
        );
        assert!(
            source_usage.is_some(),
            "{source_protocol:?}: official stream decoded no usage"
        );
        let Some(source_usage) = source_usage else {
            continue;
        };
        assert_usage(
            &source_usage,
            &official_usage(source_protocol.clone()),
            &format!("{source_protocol:?} official stream decoder"),
        );

        for target_protocol in all_protocols() {
            let target = adapter_for(target_protocol.clone())?;
            let mut encoder = target.stream_encoder("usage-stream", "provider/model");
            let usage_part = StreamPart::Usage {
                usage: source_usage.clone(),
            };
            let encoded_usage = encoder.encode(&usage_part);
            assert!(
                encoded_usage.is_ok(),
                "{source_protocol:?}->{target_protocol:?}: usage encode failed"
            );
            let Ok(mut frames) = encoded_usage else {
                continue;
            };
            let encoded_finish = encoder.encode(&StreamPart::Finish {
                reason: FinishReason::Stop,
            });
            assert!(
                encoded_finish.is_ok(),
                "{source_protocol:?}->{target_protocol:?}: finish encode failed"
            );
            let Ok(encoded_finish) = encoded_finish else {
                continue;
            };
            frames.extend(encoded_finish);
            let encoded_eof = encoder.finish();
            assert!(
                encoded_eof.is_ok(),
                "{source_protocol:?}->{target_protocol:?}: encoder EOF failed"
            );
            let Ok(encoded_eof) = encoded_eof else {
                continue;
            };
            frames.extend(encoded_eof);

            let wire_usage = usage_wire_from_frames(target_protocol.clone(), &frames);
            assert!(
                wire_usage.is_some(),
                "{source_protocol:?}->{target_protocol:?}: stream wire usage missing"
            );
            let Some(wire_usage) = wire_usage else {
                continue;
            };
            assert_official_usage_wire(target_protocol.clone(), &wire_usage, &source_usage);

            let events: Vec<SseEvent> = frames
                .iter()
                .filter_map(|frame| match frame {
                    SseFrame::Event { event, data } => Some(SseEvent {
                        event: event.clone(),
                        data: data.clone(),
                    }),
                    _ => None,
                })
                .collect();
            let reparsed_usage = decode_usage_stream(target_protocol.clone(), &events);
            assert!(
                reparsed_usage.is_some(),
                "{source_protocol:?}->{target_protocol:?}: encoded stream decoded no usage"
            );
            let Some(reparsed_usage) = reparsed_usage else {
                continue;
            };
            let expected = expected_after_wire(source_usage.clone(), target_protocol.clone());
            assert_usage(
                &reparsed_usage,
                &expected,
                &format!("{source_protocol:?}->{target_protocol:?} stream round trip"),
            );
        }
    }
    Ok(())
}

/// Read and write cache buckets are independently optional. Pin all four
/// combinations so a renderer cannot accidentally gate one bucket on the
/// presence of the other or overwrite the shared OpenAI details object.
#[test]
fn usage_cache_buckets_are_independent_non_streaming_and_streaming()
-> crate::gateway::model::error::Result<()> {
    for protocol in [
        ApiProtocol::ChatCompletions,
        ApiProtocol::Responses,
        ApiProtocol::Messages,
    ] {
        for (cache_read_tokens, cache_write_tokens) in [(0, 0), (600, 0), (0, 100), (600, 100)] {
            let usage = Usage {
                prompt_tokens: 1_000,
                completion_tokens: 150,
                reasoning_tokens: 50,
                cache_read_tokens,
                cache_write_tokens,
                origin: UsageOrigin::ProviderReported,
                ..Default::default()
            };
            let mut result = sample_result();
            result.usage = Some(usage.clone());
            let adapter = adapter_for(protocol.clone())?;

            let rendered = adapter.render_response(&result, &sample_prompt(), "cache-buckets");
            assert!(rendered.is_ok(), "{protocol:?}: non-stream render failed");
            let Ok(rendered) = rendered else {
                continue;
            };
            let wire_usage = rendered.get("usage");
            assert!(
                wire_usage.is_some(),
                "{protocol:?}: non-stream usage missing"
            );
            let Some(wire_usage) = wire_usage else {
                continue;
            };
            assert_official_usage_wire(protocol.clone(), wire_usage, &usage);
            let reparsed = adapter.parse_response(rendered);
            assert!(reparsed.is_ok(), "{protocol:?}: non-stream parse failed");
            let Ok(reparsed) = reparsed else {
                continue;
            };
            let reparsed_usage = reparsed.usage.as_ref();
            assert!(
                reparsed_usage.is_some(),
                "{protocol:?}: non-stream reparsed usage missing"
            );
            let Some(reparsed_usage) = reparsed_usage else {
                continue;
            };
            assert_eq!(reparsed_usage.cache_read_tokens, cache_read_tokens);
            assert_eq!(reparsed_usage.cache_write_tokens, cache_write_tokens);

            let mut encoder = adapter.stream_encoder("cache-buckets", "provider/model");
            let encoded_usage = encoder.encode(&StreamPart::Usage {
                usage: usage.clone(),
            });
            assert!(encoded_usage.is_ok(), "{protocol:?}: stream usage failed");
            let Ok(mut frames) = encoded_usage else {
                continue;
            };
            let encoded_finish = encoder.encode(&StreamPart::Finish {
                reason: FinishReason::Stop,
            });
            assert!(encoded_finish.is_ok(), "{protocol:?}: stream finish failed");
            let Ok(encoded_finish) = encoded_finish else {
                continue;
            };
            frames.extend(encoded_finish);
            let wire_usage = usage_wire_from_frames(protocol.clone(), &frames);
            assert!(wire_usage.is_some(), "{protocol:?}: stream usage missing");
            let Some(wire_usage) = wire_usage else {
                continue;
            };
            assert_official_usage_wire(protocol.clone(), &wire_usage, &usage);
            let events: Vec<SseEvent> = frames
                .iter()
                .filter_map(|frame| match frame {
                    SseFrame::Event { event, data } => Some(SseEvent {
                        event: event.clone(),
                        data: data.clone(),
                    }),
                    _ => None,
                })
                .collect();
            let reparsed_usage = decode_usage_stream(protocol.clone(), &events);
            assert!(
                reparsed_usage.is_some(),
                "{protocol:?}: stream reparsed usage missing"
            );
            let Some(reparsed_usage) = reparsed_usage else {
                continue;
            };
            assert_eq!(reparsed_usage.cache_read_tokens, cache_read_tokens);
            assert_eq!(reparsed_usage.cache_write_tokens, cache_write_tokens);
        }
    }
    Ok(())
}

#[test]
fn chat_completions_request_roundtrip() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    let prompt = sample_prompt();
    let json = adapter.render_request(&prompt).unwrap();
    assert_eq!(json["model"], "test-model");
    assert_eq!(json["messages"][0]["role"], "system");
    assert_eq!(json["temperature"], 0.5);
    let parsed = adapter.parse_request(json).unwrap();
    assert_eq!(parsed.system.as_deref(), Some("be brief"));
    assert_eq!(parsed.tools.len(), 1);
    Ok(())
}

#[test]
fn chat_token_limit_fields_roundtrip_without_alias_drift()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    for (field, expected_hint) in [
        ("max_tokens", ChatTokenLimitField::MaxTokens),
        (
            "max_completion_tokens",
            ChatTokenLimitField::MaxCompletionTokens,
        ),
    ] {
        let mut body = minimal_request(ApiProtocol::ChatCompletions)?;
        body[field] = 321.into();
        let prompt = adapter.parse_request(body).unwrap();
        assert_eq!(prompt.params.max_tokens, Some(321));
        assert_eq!(prompt.params.chat_token_limit_field, Some(expected_hint));
        let rendered = adapter.render_request(&prompt).unwrap();
        assert_eq!(rendered[field], 321);
        let other = if field == "max_tokens" {
            "max_completion_tokens"
        } else {
            "max_tokens"
        };
        assert!(rendered.get(other).is_none());
    }
    Ok(())
}

#[test]
fn chat_token_limit_alias_conflicts_are_rejected() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    let equal = serde_json::json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 64,
        "max_completion_tokens": 64
    });
    let prompt = adapter.parse_request(equal).unwrap();
    assert_eq!(
        prompt.params.chat_token_limit_field,
        Some(ChatTokenLimitField::MaxCompletionTokens)
    );
    let rendered = adapter.render_request(&prompt).unwrap();
    assert_eq!(rendered["max_completion_tokens"], 64);
    assert!(rendered.get("max_tokens").is_none());

    let conflicting = serde_json::json!({
        "model": "m",
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 64,
        "max_completion_tokens": 65
    });
    let error = adapter.parse_request(conflicting).unwrap_err();
    assert!(matches!(
        error,
        crate::gateway::model::error::ModelError::InvalidRequest { .. }
    ));
    Ok(())
}

#[test]
fn token_limit_translates_across_every_protocol_pair() -> crate::gateway::model::error::Result<()> {
    for inbound_protocol in all_protocols() {
        let mut body = minimal_request(inbound_protocol.clone())?;
        match inbound_protocol {
            ApiProtocol::ChatCompletions => body["max_completion_tokens"] = 777.into(),
            ApiProtocol::Messages => body["max_tokens"] = 777.into(),
            ApiProtocol::Responses => body["max_output_tokens"] = 777.into(),
            ApiProtocol::Custom(_) | ApiProtocol::Decisions => {
                return Err(ModelError::invalid_request(
                    "generation fixture requires a generation protocol",
                ));
            }
        }
        let prompt = adapter_for(inbound_protocol.clone())?
            .parse_request(body)
            .unwrap();
        assert_eq!(prompt.params.max_tokens, Some(777));

        for outbound_protocol in all_protocols() {
            let rendered = adapter_for(outbound_protocol.clone())?
                .render_request(&prompt)
                .unwrap();
            match outbound_protocol {
                ApiProtocol::ChatCompletions => {
                    let expected = if inbound_protocol == ApiProtocol::ChatCompletions {
                        "max_completion_tokens"
                    } else {
                        "max_tokens"
                    };
                    assert_eq!(rendered[expected], 777, "{inbound_protocol:?} -> chat");
                    let absent = if expected == "max_tokens" {
                        "max_completion_tokens"
                    } else {
                        "max_tokens"
                    };
                    assert!(rendered.get(absent).is_none());
                }
                ApiProtocol::Messages => assert_eq!(rendered["max_tokens"], 777),
                ApiProtocol::Responses => assert_eq!(rendered["max_output_tokens"], 777),
                ApiProtocol::Custom(_) | ApiProtocol::Decisions => {
                    return Err(ModelError::invalid_request(
                        "generation fixture requires a generation protocol",
                    ));
                }
            }
        }
    }
    Ok(())
}

#[test]
fn target_token_limit_override_wins_over_inbound_spelling()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    let cases = [
        (
            "max_tokens",
            ChatTokenLimitField::MaxCompletionTokens,
            "max_completion_tokens",
        ),
        (
            "max_completion_tokens",
            ChatTokenLimitField::MaxTokens,
            "max_tokens",
        ),
    ];
    for (inbound_field, override_field, outbound_field) in cases {
        let mut body = minimal_request(ApiProtocol::ChatCompletions)?;
        body[inbound_field] = 99.into();
        let prompt = adapter.parse_request(body).unwrap();
        let target = ModelTarget {
            provider_name: "provider".into(),
            service_id: "m".into(),
            api_protocol: ApiProtocol::ChatCompletions,
            api_base: "https://example.invalid/v1".into(),
            api_key: "secret".into(),
            credential_priority: Default::default(),
            account_label: None,

            auth_scheme: Default::default(),

            compatibility: ModelCompatibility {
                chat_completions: ChatCompletionsCompatibility {
                    google_extensions: false,
                    token_limit_field: Some(override_field),
                    supports_store: None,
                    supports_stream_options: None,
                    ..Default::default()
                },
                ..Default::default()
            },
        };
        let rendered = adapter.render_request_for_target(&prompt, &target).unwrap();
        assert_eq!(rendered[outbound_field], 99);
        assert!(rendered.get(inbound_field).is_none());
    }
    Ok(())
}

#[test]
fn chat_target_omits_explicitly_unsupported_optional_fields()
-> crate::gateway::model::error::Result<()> {
    let chat = adapter_for(ApiProtocol::ChatCompletions)?;
    let prompt = chat
        .parse_request(serde_json::json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "store": false,
            "stream": true,
            "stream_options": {"include_usage": true, "include_obfuscation": false}
        }))
        .unwrap();
    let target = ModelTarget {
        provider_name: "strict-provider".into(),
        service_id: "m".into(),
        api_protocol: ApiProtocol::ChatCompletions,
        api_base: "https://example.invalid/v1".into(),
        api_key: "secret".into(),
        credential_priority: Default::default(),
        account_label: None,

        auth_scheme: Default::default(),

        compatibility: ModelCompatibility {
            chat_completions: ChatCompletionsCompatibility {
                google_extensions: false,
                token_limit_field: None,
                supports_store: Some(false),
                supports_stream_options: Some(false),
                ..Default::default()
            },
            ..Default::default()
        },
    };

    let rendered = chat.render_request_for_target(&prompt, &target).unwrap();
    assert!(rendered.get("store").is_none(), "{rendered}");
    assert!(rendered.get("stream_options").is_none(), "{rendered}");
    Ok(())
}

#[test]
fn chat_target_does_not_silently_drop_store_true() -> crate::gateway::model::error::Result<()> {
    let chat = adapter_for(ApiProtocol::ChatCompletions)?;
    let prompt = chat
        .parse_request(serde_json::json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "store": true
        }))
        .unwrap();
    let target = ModelTarget {
        provider_name: "strict-provider".into(),
        service_id: "m".into(),
        api_protocol: ApiProtocol::ChatCompletions,
        api_base: "https://example.invalid/v1".into(),
        api_key: "secret".into(),
        credential_priority: Default::default(),
        account_label: None,

        auth_scheme: Default::default(),

        compatibility: ModelCompatibility {
            chat_completions: ChatCompletionsCompatibility {
                google_extensions: false,
                token_limit_field: None,
                supports_store: Some(false),
                supports_stream_options: None,
                ..Default::default()
            },
            ..Default::default()
        },
    };

    let error = chat
        .render_request_for_target(&prompt, &target)
        .unwrap_err();
    assert!(matches!(
        error,
        crate::gateway::model::error::ModelError::InvalidRequest { .. }
    ));
    Ok(())
}

#[test]
fn chat_target_emits_one_token_alias_despite_cross_protocol_extra_pollution()
-> crate::gateway::model::error::Result<()> {
    for inbound_protocol in [ApiProtocol::Messages, ApiProtocol::Responses] {
        let mut body = minimal_request(inbound_protocol.clone())?;
        match inbound_protocol {
            ApiProtocol::Messages => body["max_tokens"] = 777.into(),
            ApiProtocol::Responses => body["max_output_tokens"] = 777.into(),

            _ => unreachable!(),
        }
        let mut prompt = adapter_for(inbound_protocol.clone())?
            .parse_request(body)
            .unwrap();
        prompt
            .params
            .extra
            .insert("max_tokens".to_string(), 111.into());
        prompt
            .params
            .extra
            .insert("max_completion_tokens".to_string(), 222.into());

        for (override_field, expected, absent) in [
            (
                ChatTokenLimitField::MaxTokens,
                "max_tokens",
                "max_completion_tokens",
            ),
            (
                ChatTokenLimitField::MaxCompletionTokens,
                "max_completion_tokens",
                "max_tokens",
            ),
        ] {
            let target = ModelTarget {
                provider_name: "provider".into(),
                service_id: "m".into(),
                api_protocol: ApiProtocol::ChatCompletions,
                api_base: "https://example.invalid/v1".into(),
                api_key: "secret".into(),
                credential_priority: Default::default(),
                account_label: None,

                auth_scheme: Default::default(),

                compatibility: ModelCompatibility {
                    chat_completions: ChatCompletionsCompatibility {
                        google_extensions: false,
                        token_limit_field: Some(override_field),
                        supports_store: None,
                        supports_stream_options: None,
                        ..Default::default()
                    },
                    ..Default::default()
                },
            };
            let rendered = adapter_for(ApiProtocol::ChatCompletions)?
                .render_request_for_target(&prompt, &target)
                .unwrap();
            assert_eq!(rendered[expected], 777, "{inbound_protocol:?}");
            assert!(rendered.get(absent).is_none(), "{inbound_protocol:?}");
        }
    }
    Ok(())
}

#[test]
fn chat_completions_passes_through_uncommon_params() -> crate::gateway::model::error::Result<()> {
    // Typed uncommon fields and raw same-protocol extras both survive a native
    // parse/render round trip.
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    let body = serde_json::json!({
        "model": "gpt-5",
        "messages": [{"role": "user", "content": "hi"}],
        "tool_choice": {"type": "function", "function": {"name": "search"}},
        "stop": ["END", "STOP"],
        "seed": 7,
        "response_format": {"type": "json_object"},
        "n": 2,
        "presence_penalty": 0.5,
        "frequency_penalty": -0.25,
        "parallel_tool_calls": false,
        "logit_bias": {"1234": -100},
        "user": "alice"
    });
    let prompt = adapter.parse_request(body.clone()).unwrap();
    let rendered = adapter.render_request(&prompt).unwrap();
    for key in [
        "tool_choice",
        "stop",
        "seed",
        "response_format",
        "n",
        "presence_penalty",
        "frequency_penalty",
        "parallel_tool_calls",
        "logit_bias",
        "user",
    ] {
        assert_eq!(
            rendered[key], body[key],
            "Chat Completions `{key}` must survive parse/render"
        );
    }
    Ok(())
}

#[test]
fn messages_passes_through_uncommon_params() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "model": "claude-sonnet-4-6",
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 1024,
        "tool_choice": {"type": "auto"},
        "stop_sequences": ["END"],
        "top_k": 40,
        "metadata": {"user_id": "alice"},
        "thinking": {"type": "enabled", "budget_tokens": 1000}
    });
    let prompt = adapter.parse_request(body.clone()).unwrap();
    let rendered = adapter.render_request(&prompt).unwrap();
    for key in [
        "tool_choice",
        "stop_sequences",
        "top_k",
        "metadata",
        "thinking",
    ] {
        assert_eq!(
            rendered[key], body[key],
            "Anthropic `{key}` must survive parse/render"
        );
    }
    Ok(())
}

// ===== structured outputs (response_format) =====

/// A canonical prompt carrying a JSON-Schema response_format constraint.
fn sample_prompt_with_schema() -> Prompt {
    Prompt {
        response_format: Some(ResponseFormat::JsonSchema {
            name: Some("weather".to_string()),
            description: None,
            strict: Some(true),
            schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "location": {"type": "string"},
                    "temperature": {"type": "number"}
                },
                "required": ["location", "temperature"],
                "additionalProperties": false
            }),
        }),
        ..sample_prompt()
    }
}

#[test]
fn chat_completions_inbound_promotes_json_schema_response_format()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    let body = serde_json::json!({
        "model": "gpt-4o",
        "messages": [{"role": "user", "content": "weather?"}],
        "response_format": {
            "type": "json_schema",
            "json_schema": {
                "name": "weather",
                "description": "Structured weather report",
                "strict": true,
                "schema": {"type": "object", "properties": {"x": {"type": "string"}}}
            }
        }
    });
    let prompt = adapter.parse_request(body).unwrap();
    match prompt.response_format {
        Some(ResponseFormat::JsonSchema {
            name,
            description,
            strict,
            schema,
        }) => {
            assert_eq!(name.as_deref(), Some("weather"));
            // The OpenAI `json_schema.description` is promoted, not dropped.
            assert_eq!(description.as_deref(), Some("Structured weather report"));
            assert_eq!(strict, Some(true));
            assert_eq!(schema["properties"]["x"]["type"], "string");
        }
        other => panic!("expected JsonSchema, got {other:?}"),
    }
    // Promoted out of extras to avoid double-rendering.
    assert!(!prompt.params.extra.contains_key("response_format"));
    Ok(())
}

#[test]
fn chat_completions_inbound_leaves_json_object_in_extras()
-> crate::gateway::model::error::Result<()> {
    // The legacy `{type: "json_object"}` JSON mode has no schema to translate,
    // so it must keep passing through opaquely.
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    let body = serde_json::json!({
        "model": "gpt-4o",
        "messages": [{"role": "user", "content": "hi"}],
        "response_format": {"type": "json_object"}
    });
    let prompt = adapter.parse_request(body.clone()).unwrap();
    assert!(prompt.response_format.is_none());
    let rendered = adapter.render_request(&prompt).unwrap();
    assert_eq!(rendered["response_format"], body["response_format"]);
    Ok(())
}

#[test]
fn chat_completions_outbound_renders_json_schema() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    let rendered = adapter
        .render_request(&sample_prompt_with_schema())
        .unwrap();
    assert_eq!(rendered["response_format"]["type"], "json_schema");
    assert_eq!(
        rendered["response_format"]["json_schema"]["name"],
        "weather"
    );
    assert_eq!(rendered["response_format"]["json_schema"]["strict"], true);
    assert_eq!(
        rendered["response_format"]["json_schema"]["schema"]["properties"]["location"]["type"],
        "string"
    );
    Ok(())
}

#[test]
fn chat_completions_outbound_supplies_default_name() -> crate::gateway::model::error::Result<()> {
    // Chat Completions requires `name`; renderer fills it when absent (e.g. when
    // the inbound was Anthropic/Google which carry no name).
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    let prompt = Prompt {
        response_format: Some(ResponseFormat::JsonSchema {
            name: None,
            description: None,
            strict: None,
            schema: serde_json::json!({"type": "object"}),
        }),
        ..sample_prompt()
    };
    let rendered = adapter.render_request(&prompt).unwrap();
    assert_eq!(
        rendered["response_format"]["json_schema"]["name"],
        "response"
    );
    // strict is omitted (None) rather than serialised as null.
    assert!(
        rendered["response_format"]["json_schema"]
            .get("strict")
            .is_none()
    );
    // description is likewise omitted, not emitted as null, when unset.
    assert!(
        rendered["response_format"]["json_schema"]
            .get("description")
            .is_none()
    );
    Ok(())
}

#[test]
fn messages_inbound_promotes_output_config_format() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "model": "claude-opus-4-7",
        "max_tokens": 1024,
        "messages": [{"role": "user", "content": "weather?"}],
        "output_config": {
            "format": {
                "type": "json_schema",
                "schema": {"type": "object", "properties": {"x": {"type": "string"}}}
            }
        }
    });
    let prompt = adapter.parse_request(body).unwrap();
    match prompt.response_format {
        Some(ResponseFormat::JsonSchema { schema, .. }) => {
            assert_eq!(schema["properties"]["x"]["type"], "string");
        }
        other => panic!("expected JsonSchema, got {other:?}"),
    }
    assert!(!prompt.params.extra.contains_key("output_config"));
    Ok(())
}

#[test]
fn messages_inbound_accepts_legacy_output_format_alias() -> crate::gateway::model::error::Result<()>
{
    // The deprecated flat `output_format` shape (pre-GA, still emitted by
    // some clients — vercel/ai#12298) must still parse cleanly.
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "model": "claude-opus-4-7",
        "max_tokens": 1024,
        "messages": [{"role": "user", "content": "weather?"}],
        "output_format": {
            "type": "json_schema",
            "schema": {"type": "object"}
        }
    });
    let prompt = adapter.parse_request(body).unwrap();
    assert!(matches!(
        prompt.response_format,
        Some(ResponseFormat::JsonSchema { .. })
    ));
    assert!(!prompt.params.extra.contains_key("output_format"));
    Ok(())
}

#[test]
fn messages_inbound_legacy_alias_does_not_disturb_output_config_siblings()
-> crate::gateway::model::error::Result<()> {
    // If the legacy `output_format` alias is what matched, an unrelated
    // `output_config` blob the client supplied must be left fully intact in
    // extras so its siblings (`unknown_key` here) survive the round trip.
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "model": "claude-opus-4-7",
        "max_tokens": 1024,
        "messages": [{"role": "user", "content": "weather?"}],
        "output_config": {"unknown_key": "x"},
        "output_format": {"type": "json_schema", "schema": {"type": "object"}}
    });
    let prompt = adapter.parse_request(body).unwrap();
    assert!(matches!(
        prompt.response_format,
        Some(ResponseFormat::JsonSchema { .. })
    ));
    assert_eq!(prompt.params.extra["output_config"]["unknown_key"], "x");
    assert!(!prompt.params.extra.contains_key("output_format"));
    Ok(())
}

#[test]
fn messages_outbound_renders_admitted_output_config_format()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let rendered = adapter.render_request(&sample_prompt_with_schema())?;
    assert_eq!(rendered["output_config"]["format"]["type"], "json_schema");
    assert_eq!(
        rendered["output_config"]["format"]["schema"]["properties"]["location"]["type"],
        "string"
    );
    // Messages carries enforcement implicitly and has no separate name field.
    assert!(rendered["output_config"]["format"].get("name").is_none());
    assert!(rendered["output_config"]["format"].get("strict").is_none());
    Ok(())
}

#[test]
fn messages_inbound_promotes_output_config_effort() -> crate::gateway::model::error::Result<()> {
    // Anthropic's GA reasoning `effort` knob (`output_config.effort`) is lifted
    // into the canonical `reasoning_effort` and stripped from the pass-through
    // extras so the outbound adapter renders it exactly once.
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "model": "claude-opus-4-8",
        "max_tokens": 1024,
        "messages": [{"role": "user", "content": "hi"}],
        "output_config": {"effort": "high"}
    });
    let prompt = adapter.parse_request(body).unwrap();
    assert_eq!(prompt.params.reasoning_effort, Some(ReasoningEffort::High));
    assert!(!prompt.params.extra.contains_key("output_config"));
    Ok(())
}

#[test]
fn messages_inbound_promotes_output_config_format_and_effort()
-> crate::gateway::model::error::Result<()> {
    // `format` + `effort` under one `output_config`: both are promoted to their
    // canonical slots and the now-empty `output_config` is dropped from extras.
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "model": "claude-opus-4-8",
        "max_tokens": 1024,
        "messages": [{"role": "user", "content": "hi"}],
        "output_config": {
            "effort": "max",
            "format": {"type": "json_schema", "schema": {"type": "object"}}
        }
    });
    let prompt = adapter.parse_request(body).unwrap();
    assert_eq!(prompt.params.reasoning_effort, Some(ReasoningEffort::Max));
    assert!(matches!(
        prompt.response_format,
        Some(ResponseFormat::JsonSchema { .. })
    ));
    assert!(!prompt.params.extra.contains_key("output_config"));
    Ok(())
}

#[test]
fn messages_inbound_effort_preserves_unknown_output_config_siblings()
-> crate::gateway::model::error::Result<()> {
    // Lifting `effort` must leave unrelated `output_config` siblings intact.
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "model": "claude-opus-4-8",
        "max_tokens": 1024,
        "messages": [{"role": "user", "content": "hi"}],
        "output_config": {"effort": "low", "unknown_key": "x"}
    });
    let prompt = adapter.parse_request(body).unwrap();
    assert_eq!(prompt.params.reasoning_effort, Some(ReasoningEffort::Low));
    assert_eq!(prompt.params.extra["output_config"]["unknown_key"], "x");
    assert!(prompt.params.extra["output_config"].get("effort").is_none());
    Ok(())
}

#[test]
fn messages_outbound_renders_output_config_effort() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let prompt = Prompt {
        model: "claude-opus-4-8".to_string(),
        system: None,
        system_provider_metadata: Default::default(),
        messages: vec![Message::text(Role::User, "hi")],
        tools: vec![],
        params: GenerationParams {
            reasoning_effort: Some(ReasoningEffort::High),
            ..Default::default()
        },
        response_format: None,
        tool_choice: None,
        stream: false,
    };
    let rendered = adapter.render_request(&prompt).unwrap();
    assert_eq!(rendered["output_config"]["effort"], "high");
    Ok(())
}

#[test]
fn messages_outbound_merges_format_and_effort_into_output_config()
-> crate::gateway::model::error::Result<()> {
    // `response_format` + `reasoning_effort` must coexist under one
    // `output_config` object rather than one clobbering the other.
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let prompt = Prompt {
        model: "claude-opus-4-8".to_string(),
        system: None,
        system_provider_metadata: Default::default(),
        messages: vec![Message::text(Role::User, "hi")],
        tools: vec![],
        params: GenerationParams {
            reasoning_effort: Some(ReasoningEffort::Xhigh),
            ..Default::default()
        },
        response_format: Some(ResponseFormat::JsonSchema {
            name: None,
            description: None,
            strict: None,
            schema: serde_json::json!({"type": "object"}),
        }),
        tool_choice: None,
        stream: false,
    };
    let rendered = adapter.render_request(&prompt).unwrap();
    assert_eq!(rendered["output_config"]["effort"], "xhigh");
    assert_eq!(rendered["output_config"]["format"]["type"], "json_schema");
    Ok(())
}

#[test]
fn messages_outbound_preserves_unknown_output_config_sibling_with_effort()
-> crate::gateway::model::error::Result<()> {
    // The inbound adapter leaves unknown output_config siblings in extra after
    // lifting effort; the outbound render must merge them back rather than drop
    // them when it rebuilds output_config.
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "model": "claude-opus-4-8",
        "max_tokens": 1024,
        "messages": [{"role": "user", "content": "hi"}],
        "output_config": {"effort": "high", "unknown_key": "x"}
    });
    let prompt = adapter.parse_request(body).unwrap();
    let rendered = adapter.render_request(&prompt).unwrap();
    assert_eq!(rendered["output_config"]["effort"], "high");
    assert_eq!(rendered["output_config"]["unknown_key"], "x");
    Ok(())
}

#[test]
fn effort_routes_messages_to_chat_completions() -> crate::gateway::model::error::Result<()> {
    // Cross-protocol (reverse direction): a Messages client's
    // output_config.effort reaches an OpenAI-style upstream as reasoning_effort.
    let messages = adapter_for(ApiProtocol::Messages)?;
    let cc = adapter_for(ApiProtocol::ChatCompletions)?;
    let body = serde_json::json!({
        "model": "claude-opus-4-8",
        "max_tokens": 1024,
        "messages": [{"role": "user", "content": "hi"}],
        "output_config": {"effort": "high"}
    });
    let prompt = messages.parse_request(body).unwrap();
    let rendered = cc.render_request(&prompt).unwrap();
    assert_eq!(rendered["reasoning_effort"], "high");
    Ok(())
}

#[test]
fn effort_routes_chat_completions_to_messages() -> crate::gateway::model::error::Result<()> {
    // Cross-protocol: a Chat Completions client's `reasoning_effort` reaches an
    // Anthropic Messages upstream as `output_config.effort`.
    let cc = adapter_for(ApiProtocol::ChatCompletions)?;
    let messages = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "model": "claude-opus-4-8",
        "messages": [{"role": "user", "content": "hi"}],
        "reasoning_effort": "high"
    });
    let prompt = cc.parse_request(body).unwrap();
    let rendered = messages.render_request(&prompt).unwrap();
    assert_eq!(rendered["output_config"]["effort"], "high");
    Ok(())
}

#[test]
fn effort_routes_messages_to_responses() -> crate::gateway::model::error::Result<()> {
    // Cross-protocol: a Messages client's `output_config.effort` reaches a
    // Responses upstream as `reasoning.effort`.
    let messages = adapter_for(ApiProtocol::Messages)?;
    let responses = adapter_for(ApiProtocol::Responses)?;
    let body = serde_json::json!({
        "model": "claude-opus-4-8",
        "max_tokens": 1024,
        "messages": [{"role": "user", "content": "hi"}],
        "output_config": {"effort": "max"}
    });
    let prompt = messages.parse_request(body).unwrap();
    let rendered = responses.render_request(&prompt).unwrap();
    assert_eq!(rendered["reasoning"]["effort"], "max");
    Ok(())
}

#[test]
fn responses_reasoning_effort_preserves_reasoning_siblings()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let body = serde_json::json!({
        "model": "gpt-5.6-sol",
        "input": "hi",
        "reasoning": {
            "effort": "high",
            "summary": "auto",
            "context": "preserve-me"
        }
    });

    let prompt = adapter.parse_request(body)?;
    assert_eq!(prompt.params.reasoning_effort, Some(ReasoningEffort::High));
    let rendered = adapter.render_request(&prompt)?;
    assert_eq!(rendered["reasoning"]["effort"], "high");
    assert_eq!(rendered["reasoning"]["summary"], "auto");
    assert_eq!(rendered["reasoning"]["context"], "preserve-me");
    Ok(())
}

#[test]
fn messages_inbound_accepts_mid_conversation_system() -> crate::gateway::model::error::Result<()> {
    // Opus 4.8 mid-conversation system messages: a `role:"system"` entry at a
    // non-first position parses into a canonical System-role message in place.
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "model": "claude-opus-4-8",
        "max_tokens": 1024,
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "system", "content": "Terse mode: keep replies under 40 words."},
            {"role": "assistant", "content": "ok"}
        ]
    });
    let prompt = adapter.parse_request(body).unwrap();
    assert_eq!(prompt.messages.len(), 3);
    assert_eq!(prompt.messages[1].role, Role::System);
    assert_eq!(
        text_of(&prompt.messages[1].content),
        "Terse mode: keep replies under 40 words."
    );
    Ok(())
}

#[test]
fn messages_outbound_renders_mid_conversation_system() -> crate::gateway::model::error::Result<()> {
    // A canonical System-role message renders as a `role:"system"` entry so the
    // request is serialized faithfully; the upstream model decides support. The
    // top-level system instruction still rides the out-of-band `system` field.
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let prompt = Prompt {
        model: "claude-opus-4-8".to_string(),
        system: Some("top-level system".to_string()),
        system_provider_metadata: Default::default(),
        messages: vec![
            Message::text(Role::User, "hi"),
            Message::text(Role::System, "switch to terse mode"),
        ],
        tools: vec![],
        params: GenerationParams::default(),
        response_format: None,
        tool_choice: None,
        stream: false,
    };
    let rendered = adapter.render_request(&prompt).unwrap();
    assert_eq!(rendered["system"], "top-level system");
    assert_eq!(rendered["messages"][1]["role"], "system");
    assert_eq!(
        rendered["messages"][1]["content"][0]["text"],
        "switch to terse mode"
    );
    Ok(())
}

#[test]
fn messages_mid_conversation_system_round_trips() -> crate::gateway::model::error::Result<()> {
    // Messages -> canonical -> Messages preserves both the top-level system and
    // an interleaved mid-conversation system message, in order.
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "model": "claude-opus-4-8",
        "max_tokens": 1024,
        "system": "you are helpful",
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "system", "content": "be terse"},
            {"role": "user", "content": "go"}
        ]
    });
    let prompt = adapter.parse_request(body).unwrap();
    let rendered = adapter.render_request(&prompt).unwrap();
    assert_eq!(rendered["system"], "you are helpful");
    let msgs = rendered["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 3);
    assert_eq!(msgs[1]["role"], "system");
    assert_eq!(msgs[1]["content"][0]["text"], "be terse");
    Ok(())
}

#[test]
fn mid_conversation_system_routes_messages_to_chat_completions()
-> crate::gateway::model::error::Result<()> {
    // Cross-protocol: a Messages client's mid-conversation system message reaches
    // an OpenAI-style upstream as an in-place `role:"system"` message.
    let messages = adapter_for(ApiProtocol::Messages)?;
    let cc = adapter_for(ApiProtocol::ChatCompletions)?;
    let body = serde_json::json!({
        "model": "claude-opus-4-8",
        "max_tokens": 1024,
        "messages": [
            {"role": "user", "content": "hi"},
            {"role": "system", "content": "be terse"}
        ]
    });
    let prompt = messages.parse_request(body).unwrap();
    let rendered = cc.render_request(&prompt).unwrap();
    let msgs = rendered["messages"].as_array().unwrap();
    assert!(
        msgs.iter()
            .any(|m| m["role"] == "system" && m.to_string().contains("be terse")),
        "interleaved system survives cross-protocol routing: {msgs:?}"
    );
    Ok(())
}

#[test]
fn messages_inbound_parses_refusal_stop_details() -> crate::gateway::model::error::Result<()> {
    // Opus 4.8 refusals carry a stop_details object {type, category,
    // explanation}; surface category + explanation on the canonical result.
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-opus-4-8",
        "content": [],
        "stop_reason": "refusal",
        "stop_details": {"type": "refusal", "category": "cyber", "explanation": "declined"},
        "usage": {"input_tokens": 5, "output_tokens": 0}
    });
    let result = adapter.parse_response(body).unwrap();
    assert_eq!(result.finish_reason, Some(FinishReason::ContentFilter));
    let details = result.stop_details.expect("stop_details present");
    assert_eq!(details.category.as_deref(), Some("cyber"));
    assert_eq!(details.explanation.as_deref(), Some("declined"));
    Ok(())
}

#[test]
fn messages_parse_response_omits_stop_details_when_absent()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-opus-4-8",
        "content": [{"type": "text", "text": "hi"}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 5, "output_tokens": 1}
    });
    let result = adapter.parse_response(body).unwrap();
    assert!(result.stop_details.is_none());
    Ok(())
}

#[test]
fn messages_outbound_renders_refusal_stop_details() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let result = GenerateResult {
        content: vec![],
        usage: Some(observed_fixture_usage()),
        finish_reason: Some(FinishReason::ContentFilter),
        response_id: None,
        stop_details: Some(StopDetails {
            category: Some("bio".to_string()),
            explanation: None,
        }),
        provider_metadata: Default::default(),
    };
    let rendered = adapter
        .render_response(&result, &sample_prompt(), "msg_1")
        .unwrap();
    assert_eq!(rendered["stop_reason"], "refusal");
    assert_eq!(rendered["stop_details"]["type"], "refusal");
    assert_eq!(rendered["stop_details"]["category"], "bio");
    // explanation was None -> omitted, not serialised as null.
    assert!(rendered["stop_details"].get("explanation").is_none());
    Ok(())
}

#[test]
fn refusal_stop_details_round_trips_messages() -> crate::gateway::model::error::Result<()> {
    // Messages -> canonical -> Messages preserves the refusal category and
    // explanation in Anthropic's wire shape.
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-opus-4-8",
        "content": [],
        "stop_reason": "refusal",
        "stop_details": {"type": "refusal", "category": "cyber", "explanation": "no"},
        "usage": {"input_tokens": 3, "output_tokens": 0}
    });
    let result = adapter.parse_response(body).unwrap();
    let rendered = adapter
        .render_response(&result, &sample_prompt(), "msg_1")
        .unwrap();
    assert_eq!(rendered["stop_details"]["category"], "cyber");
    assert_eq!(rendered["stop_details"]["explanation"], "no");
    Ok(())
}

#[test]
fn responses_inbound_promotes_text_format() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let body = serde_json::json!({
        "model": "gpt-4o",
        "input": "weather?",
        "text": {
            "format": {
                "type": "json_schema",
                "name": "weather",
                "strict": true,
                "schema": {"type": "object"}
            },
            "verbosity": "low"
        }
    });
    let prompt = adapter.parse_request(body).unwrap();
    assert!(matches!(
        prompt.response_format,
        Some(ResponseFormat::JsonSchema { .. })
    ));
    // Sibling keys under `text` survive opaquely (the `format` child was
    // promoted, the rest of `text` stays in extras).
    assert_eq!(prompt.params.extra["text"]["verbosity"], "low");
    assert!(prompt.params.extra["text"].get("format").is_none());
    Ok(())
}

#[test]
fn responses_inbound_leaves_json_object_in_extras() -> crate::gateway::model::error::Result<()> {
    // `text.format: {type: "json_object"}` (and `{type: "text"}`) carries no
    // schema to translate, so it is not promoted to the canonical slot — it
    // passes through opaquely and round-trips unchanged. Mirrors the Chat
    // Completions json_object case.
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let body = serde_json::json!({
        "model": "gpt-4o",
        "input": "weather?",
        "text": {"format": {"type": "json_object"}}
    });
    let prompt = adapter.parse_request(body.clone()).unwrap();
    assert!(prompt.response_format.is_none());
    let rendered = adapter.render_request(&prompt).unwrap();
    assert_eq!(rendered["text"], body["text"]);
    Ok(())
}

#[test]
fn responses_outbound_renders_text_format() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let rendered = adapter
        .render_request(&sample_prompt_with_schema())
        .unwrap();
    assert_eq!(rendered["text"]["format"]["type"], "json_schema");
    assert_eq!(rendered["text"]["format"]["name"], "weather");
    assert_eq!(rendered["text"]["format"]["strict"], true);
    Ok(())
}

#[test]
fn responses_outbound_merges_text_siblings() -> crate::gateway::model::error::Result<()> {
    // When an inbound supplied a `text` object with `verbosity` (or any
    // other future sibling), the outbound render must preserve it alongside
    // the synthesised `format`.
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let mut prompt = sample_prompt_with_schema();
    prompt.params.extra_protocol = Some(ApiProtocol::Responses);
    prompt
        .params
        .extra
        .insert("text".into(), serde_json::json!({ "verbosity": "low" }));
    let rendered = adapter.render_request(&prompt).unwrap();
    assert_eq!(rendered["text"]["verbosity"], "low");
    assert_eq!(rendered["text"]["format"]["type"], "json_schema");
    Ok(())
}

#[test]
fn builtin_adapters_advertise_response_format_support() -> crate::gateway::model::error::Result<()>
{
    for proto in all_protocols() {
        let a = adapter_for(proto.clone())?;
        assert!(
            a.supports_response_format(),
            "{proto:?} should advertise response_format support"
        );
    }
    Ok(())
}

#[test]
fn messages_no_beta_header_is_emitted() {
    // Structured outputs must not inject an anthropic-beta header: the GA
    // endpoint accepts them without it, and Vertex AI rejects this header.
    use crate::gateway::model::protocol::Transport;
    use crate::gateway::model::target::ModelTarget;
    let transport = crate::gateway::model::protocol::messages::MessagesTransport;
    let client = reqwest::Client::new();
    let req = client
        .post("https://example.invalid/v1/messages")
        .build()
        .unwrap();
    let target = ModelTarget {
        provider_name: "anthropic".into(),
        service_id: "claude-opus-4-7".into(),
        api_protocol: ApiProtocol::Messages,
        api_base: "https://example.invalid".into(),
        api_key: "k".into(),
        credential_priority: Default::default(),
        account_label: None,

        auth_scheme: Default::default(),

        compatibility: ModelCompatibility {
            chat_completions: ChatCompletionsCompatibility {
                google_extensions: false,
                token_limit_field: None,
                supports_store: None,
                supports_stream_options: None,
                ..Default::default()
            },
            ..Default::default()
        },
    };
    let req = futures::executor::block_on(transport.authorise(req, &target)).unwrap();
    assert!(
        req.headers().get("anthropic-beta").is_none(),
        "anthropic-beta header must not be set by the transport (deprecated and Vertex-incompatible)"
    );
}

#[test]
fn messages_auth_scheme_selects_one_credential_header() {
    // The Messages transport honours `ModelTarget::auth_scheme`: `x-api-key`
    // by default, `Authorization: Bearer` when asked — and never both, since
    // the Anthropic API rejects a request carrying both credential headers.
    use crate::gateway::model::protocol::Transport;
    use crate::gateway::model::target::{AuthScheme, ModelTarget};
    let transport = crate::gateway::model::protocol::messages::MessagesTransport;
    let client = reqwest::Client::new();
    let base = ModelTarget {
        provider_name: "gw".into(),
        service_id: "claude".into(),
        api_protocol: ApiProtocol::Messages,
        api_base: "https://example.invalid".into(),
        api_key: "secret".into(),
        credential_priority: Default::default(),
        account_label: None,

        auth_scheme: AuthScheme::XApiKey,

        compatibility: ModelCompatibility {
            chat_completions: ChatCompletionsCompatibility {
                google_extensions: false,
                token_limit_field: None,
                supports_store: None,
                supports_stream_options: None,
                ..Default::default()
            },
            ..Default::default()
        },
    };

    // Default (x-api-key) scheme → `x-api-key` only.
    let req = client
        .post("https://example.invalid/v1/messages")
        .build()
        .unwrap();
    let req = futures::executor::block_on(transport.authorise(req, &base)).unwrap();
    assert_eq!(
        req.headers().get("x-api-key").unwrap().to_str().unwrap(),
        "secret"
    );
    assert!(req.headers().get(reqwest::header::AUTHORIZATION).is_none());

    // Bearer scheme → `Authorization: Bearer` only.
    let bearer = ModelTarget {
        auth_scheme: AuthScheme::Bearer,
        ..base.clone()
    };
    let req = client
        .post("https://example.invalid/v1/messages")
        .build()
        .unwrap();
    let req = futures::executor::block_on(transport.authorise(req, &bearer)).unwrap();
    assert_eq!(
        req.headers()
            .get(reqwest::header::AUTHORIZATION)
            .unwrap()
            .to_str()
            .unwrap(),
        "Bearer secret"
    );
    assert!(req.headers().get("x-api-key").is_none());
}

#[test]
fn messages_cache_tokens_round_trip() -> crate::gateway::model::error::Result<()> {
    // Messages prompt caching exposes `cache_read_input_tokens` and
    // `cache_creation_input_tokens` in `usage`. Parser captures them, encoder
    // emits them on the non-streaming response, and on `message_delta` they
    // accompany the streaming finalisation.
    //
    // SDK contract: `cache_read_tokens` / `cache_write_tokens` are **subsets
    // of** `prompt_tokens` (matches Chat Completions / Generate Content). Messages' wire format
    // is the opposite — `input_tokens` is the uncached portion, reported
    // alongside the cache buckets — so the parser folds the cache totals
    // back into `prompt_tokens` and the renderer unfolds them when writing
    // the wire payload.
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-3-7-sonnet",
        "content": [{"type": "text", "text": "ok"}],
        "stop_reason": "end_turn",
        "usage": {
            "input_tokens": 100,
            "output_tokens": 50,
            "cache_read_input_tokens": 80,
            "cache_creation_input_tokens": 20
        }
    });
    let result = adapter.parse_response(body).unwrap();
    let usage = result.usage.clone().unwrap();
    assert_eq!(usage.cache_read_tokens, 80);
    assert_eq!(usage.cache_write_tokens, 20);
    // Canonical IR: prompt_tokens is the inclusive total (100 + 80 + 20).
    assert_eq!(usage.prompt_tokens, 200);
    let rendered = adapter
        .render_response(&result, &sample_prompt(), "msg_1")
        .unwrap();
    assert_eq!(rendered["usage"]["cache_read_input_tokens"], 80);
    assert_eq!(rendered["usage"]["cache_creation_input_tokens"], 20);
    // Wire format: input_tokens excludes the cache buckets (audit1 §13).
    // Round-trips to the same 100 the upstream sent.
    assert_eq!(rendered["usage"]["input_tokens"], 100);
    Ok(())
}

#[test]
fn messages_cache_tokens_match_subset_contract() -> crate::gateway::model::error::Result<()> {
    // Regression: the canonical `Usage` doc-comment states that
    // `cache_read_tokens` and `cache_write_tokens` are **subsets of**
    // `prompt_tokens`. Anthropic's wire payload uses the opposite
    // convention (uncached `input_tokens` + sibling cache fields), so
    // the parser must fold the cache buckets into `prompt_tokens` or
    // downstream billing layers that compute `no_cache = prompt_tokens
    // - cache_read - cache_write` saturate to 0 on cache-heavy
    // requests and silently undercharge the uncached portion.
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-4",
        "content": [{"type": "text", "text": "ok"}],
        "stop_reason": "end_turn",
        "usage": {
            // A realistic cache-hit-heavy request: 5K uncached prompt,
            // 30K cache reads, 0 cache writes. Without folding into
            // `prompt_tokens`, the billing-layer subtraction (5000 -
            // 30000 - 0) saturates to 0 and the 5000 uncached tokens
            // get billed at $0.
            "input_tokens": 5_000,
            "output_tokens": 200,
            "cache_read_input_tokens": 30_000,
        }
    });
    let usage = adapter.parse_response(body).unwrap().usage.unwrap();
    assert_eq!(usage.cache_read_tokens, 30_000);
    assert_eq!(usage.cache_write_tokens, 0);
    assert_eq!(usage.prompt_tokens, 35_000);
    // Holds the doc-comment invariant byte-for-byte.
    assert!(
        usage.prompt_tokens >= usage.cache_read_tokens + usage.cache_write_tokens,
        "Usage::prompt_tokens must be inclusive of cache buckets: \
         got prompt={} cache_read={} cache_write={}",
        usage.prompt_tokens,
        usage.cache_read_tokens,
        usage.cache_write_tokens,
    );
    Ok(())
}

#[test]
fn messages_usage_with_no_cache_fields_keeps_prompt_tokens_unchanged()
-> crate::gateway::model::error::Result<()> {
    // Belt-and-braces: when an upstream omits the cache fields entirely
    // (the common case for non-Anthropic Anthropic-API-compatible
    // upstreams, or Anthropic requests without prompt caching), the
    // canonical `prompt_tokens` must equal Anthropic's wire-level
    // `input_tokens` — the cache-fold is a no-op when both cache
    // totals are 0.
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-4",
        "content": [{"type": "text", "text": "ok"}],
        "stop_reason": "end_turn",
        "usage": {
            "input_tokens": 1_234,
            "output_tokens": 56,
        }
    });
    let usage = adapter.parse_response(body).unwrap().usage.unwrap();
    assert_eq!(usage.prompt_tokens, 1_234);
    assert_eq!(usage.cache_read_tokens, 0);
    assert_eq!(usage.cache_write_tokens, 0);
    Ok(())
}

#[test]
fn messages_stream_preserves_cache_inclusive_prompt_tokens()
-> crate::gateway::model::error::Result<()> {
    // The stream decoder receives `message_start` (which carries the
    // full cache breakdown) and `message_delta` (which typically only
    // refreshes `output_tokens`). The terminal Usage frame must reflect
    // the inclusive prompt_tokens contract — the test pins this so a
    // future refactor of the delta path can't quietly drop the
    // cache-fold and undercharge again.
    let decoder = adapter_for(ApiProtocol::Messages)?;
    let mut stream_decoder = decoder.stream_decoder();

    let start = SseEvent {
        event: Some("message_start".into()),
        data: serde_json::json!({
            "type": "message_start",
            "message": {
                "id": "msg_1",
                "type": "message",
                "role": "assistant",
                "model": "claude-sonnet-4",
                "content": [],
                "stop_reason": null,
                "usage": {
                    "input_tokens": 5_000,
                    "output_tokens": 0,
                    "cache_read_input_tokens": 30_000,
                    "cache_creation_input_tokens": 20,
                }
            }
        })
        .to_string(),
    };
    let _ = stream_decoder.decode(&start).unwrap();

    // A message_delta that only carries `output_tokens` (the common
    // shape per Anthropic streaming docs) must NOT zero out the cache
    // buckets nor revert prompt_tokens to the wire-level exclusive value.
    let delta = SseEvent {
        event: Some("message_delta".into()),
        data: serde_json::json!({
            "type": "message_delta",
            "delta": { "stop_reason": "end_turn" },
            "usage": { "output_tokens": 200 }
        })
        .to_string(),
    };
    let parts = stream_decoder.decode(&delta).unwrap();
    let usage = parts
        .iter()
        .find_map(|p| match p {
            StreamPart::Usage { usage } => Some(usage.clone()),
            _ => None,
        })
        .expect("terminal Usage frame missing");
    assert_eq!(usage.cache_read_tokens, 30_000);
    assert_eq!(usage.cache_write_tokens, 20);
    assert_eq!(usage.completion_tokens, 200);
    assert_eq!(usage.prompt_tokens, 5_000 + 30_000 + 20);
    assert_eq!(
        usage.raw.as_deref(),
        Some(&serde_json::json!({
            "message_start": {
                "input_tokens": 5_000,
                "output_tokens": 0,
                "cache_read_input_tokens": 30_000,
                "cache_creation_input_tokens": 20,
            },
            "message_delta": { "output_tokens": 200 },
        }))
    );
    Ok(())
}

#[test]
fn messages_stream_web_search_count_from_delta() -> crate::gateway::model::error::Result<()> {
    // `message_delta.usage` carries cumulative final counts, so
    // `web_search_count` must be ASSIGNED from the delta value, not
    // accumulated. This test also guards against double-counting: the
    // `message_start` carries no `server_tool_use`, so if the decoder
    // were to add rather than assign, `start(0) + delta(5) == 5` and
    // `start(0) + delta(5) + delta(5) == 10` would both pass — but since
    // only one `message_delta` is emitted per stream, the regression is
    // caught by the equality check below.
    let decoder = adapter_for(ApiProtocol::Messages)?;
    let mut stream_decoder = decoder.stream_decoder();

    let start = SseEvent {
        event: Some("message_start".into()),
        data: serde_json::json!({
            "type": "message_start",
            "message": {
                "id": "msg_2",
                "type": "message",
                "role": "assistant",
                "model": "claude-sonnet-4",
                "content": [],
                "stop_reason": null,
                "usage": { "input_tokens": 10, "output_tokens": 0 }
            }
        })
        .to_string(),
    };
    let _ = stream_decoder.decode(&start).unwrap();

    let delta = SseEvent {
        event: Some("message_delta".into()),
        data: serde_json::json!({
            "type": "message_delta",
            "delta": { "stop_reason": "end_turn" },
            "usage": {
                "output_tokens": 15,
                "server_tool_use": { "web_search_requests": 5 }
            }
        })
        .to_string(),
    };
    let parts = stream_decoder.decode(&delta).unwrap();
    let usage = parts
        .iter()
        .find_map(|p| match p {
            StreamPart::Usage { usage } => Some(usage.clone()),
            _ => None,
        })
        .expect("terminal Usage frame missing");
    assert_eq!(usage.web_search_count, 5);
    assert_eq!(usage.completion_tokens, 15);
    Ok(())
}

#[test]
fn chat_completions_cache_tokens_round_trip() -> crate::gateway::model::error::Result<()> {
    // Chat Completions surfaces cached prompt tokens via
    // `prompt_tokens_details.cached_tokens`. Parse → canonical → render.
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    let body = serde_json::json!({
        "id": "c1",
        "choices": [{"message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}],
        "usage": {
            "prompt_tokens": 100,
            "completion_tokens": 50,
            "prompt_tokens_details": {"cached_tokens": 70}
        }
    });
    let result = adapter.parse_response(body).unwrap();
    let usage = result.usage.clone().unwrap();
    assert_eq!(usage.cache_read_tokens, 70);
    let rendered = adapter
        .render_response(&result, &sample_prompt(), "c1")
        .unwrap();
    assert_eq!(
        rendered["usage"]["prompt_tokens_details"]["cached_tokens"],
        70
    );
    Ok(())
}

#[test]
fn chat_completions_parse_captures_refusal_and_reasoning_aliases()
-> crate::gateway::model::error::Result<()> {
    // `message.refusal` (when non-empty) is the OpenAI refusal text; carry it
    // as a Content::Text and set FinishReason::ContentFilter regardless of
    // what `finish_reason` says (OpenAI sometimes also says "content_filter"
    // but not always). `message.reasoning` / `message.thinking` are
    // OpenAI-compatible vendor aliases for `reasoning_content`.
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;

    // refusal
    let body = serde_json::json!({
        "choices": [{
            "message": {"role": "assistant", "refusal": "I cannot help."},
            "finish_reason": "stop"
        }]
    });
    let result = adapter.parse_response(body).unwrap();
    assert_eq!(result.finish_reason, Some(FinishReason::ContentFilter));
    assert!(result.content.iter().any(|c| match c {
        Content::Text { text, .. } => text == "I cannot help.",
        _ => false,
    }));

    // `reasoning` alias
    let body = serde_json::json!({
        "choices": [{
            "message": {"role": "assistant", "reasoning": "step by step", "content": "ok"},
            "finish_reason": "stop"
        }]
    });
    let result = adapter.parse_response(body).unwrap();
    assert!(
        matches!(result.content.first(), Some(Content::Reasoning { text, .. }) if text == "step by step")
    );

    // `thinking` alias (Aliyun-style)
    let body = serde_json::json!({
        "choices": [{
            "message": {"role": "assistant", "thinking": "internal monologue", "content": "out"},
            "finish_reason": "stop"
        }]
    });
    let result = adapter.parse_response(body).unwrap();
    assert!(
        matches!(result.content.first(), Some(Content::Reasoning { text, .. }) if text == "internal monologue")
    );
    Ok(())
}

#[test]
fn messages_stream_encoder_closes_block_on_kind_transition()
-> crate::gateway::model::error::Result<()> {
    // v0 #429 regression: when the canonical part stream transitions
    // text → reasoning → text → tool, the Anthropic encoder MUST emit a
    // `content_block_stop` before opening the new block kind. Strict
    // clients (Claude Code) reject a text_delta inside an open `thinking`
    // block. Ref: docs.anthropic.com/en/api/messages-streaming.
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let mut encoder = adapter.stream_encoder("msg_x", "claude-3-7-sonnet");
    let parts = [
        StreamPart::ReasoningStart {
            id: "r1".into(),
            source_protocol: None,
        },
        StreamPart::ReasoningDelta {
            text: "think ".into(),
            source_kind: None,
        },
        StreamPart::ReasoningEnd {
            id: "r1".into(),
            signature: Some("SIG-transition".into()),
            native: None,
        },
        StreamPart::TextDelta {
            text: "answer ".into(),
        },
        StreamPart::ToolCallDelta {
            id: "t1".into(),
            name: Some("calc".into()),
            arguments: "{}".into(),
            provider_metadata: Default::default(),
        },
    ];
    let mut events: Vec<String> = Vec::new();
    for part in &parts {
        for frame in encoder.encode(part).unwrap() {
            if let SseFrame::Event { event, data } = frame {
                events.push(format!("{} {data}", event.unwrap_or_default()));
            }
        }
    }
    // Find the sequence: thinking block → close → text block → close → tool block.
    let joined = events.join("\n");
    let thinking_open = joined
        .find("\"content_block\":{\"type\":\"thinking\"")
        .or_else(|| joined.find("\"type\":\"thinking\""));
    let first_stop = joined.find("content_block_stop");
    let text_open = joined.find("\"type\":\"text\"");
    assert!(thinking_open.is_some(), "thinking block opened: {joined}");
    assert!(first_stop.is_some(), "block stop emitted: {joined}");
    assert!(text_open.is_some(), "text block opened: {joined}");
    assert!(
        thinking_open < first_stop && first_stop < text_open,
        "block_stop must fall *between* thinking_start and text_start; got:\n{joined}"
    );
    Ok(())
}

#[test]
fn messages_stream_encoder_drops_unsigned_reasoning() -> crate::gateway::model::error::Result<()> {
    // Non-Anthropic reasoning has no Anthropic continuity signature. If it is
    // exposed to Claude Code as a `thinking` block, the next Claude request
    // replays that block and Anthropic rejects it as an invalid signature.
    let events = encode_stream_events(
        ApiProtocol::Messages,
        &[
            StreamPart::ReasoningStart {
                id: "r1".into(),
                source_protocol: None,
            },
            StreamPart::ReasoningDelta {
                text: "provider-private reasoning".into(),
                source_kind: None,
            },
            StreamPart::ReasoningEnd {
                id: "r1".into(),
                signature: None,
                native: None,
            },
            StreamPart::TextDelta {
                text: "visible answer".into(),
            },
            observed_fixture_usage_part(),
            StreamPart::Finish {
                reason: FinishReason::Stop,
            },
        ],
    )?;
    let joined = events
        .iter()
        .map(|(name, data)| format!("{name} {data}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !joined.contains("\"type\":\"thinking\"")
            && !joined.contains("\"type\": \"thinking\"")
            && !joined.contains("signature_delta"),
        "unsigned reasoning must not become Anthropic thinking: {joined}"
    );
    assert!(
        joined.contains("visible answer"),
        "dropping unsigned reasoning must not drop visible text: {joined}"
    );
    Ok(())
}

// ===== block-lifecycle markers (StreamPart::TextStart/TextEnd/ReasoningStart/
// ReasoningEnd): the merged-block fix. =====

/// Encode a canonical part stream through `protocol` and return every emitted
/// SSE event as `(event_name, data_json)`. Shared by the block-marker tests.
fn encode_stream_events(
    protocol: ApiProtocol,
    parts: &[StreamPart],
) -> crate::gateway::model::error::Result<Vec<(String, serde_json::Value)>> {
    let adapter = adapter_for(protocol)?;
    let mut encoder = adapter.stream_encoder("resp_m", "test-model");
    let mut out = Vec::new();
    for part in parts {
        for frame in encoder.encode(part).unwrap() {
            if let SseFrame::Event { event, data } = frame {
                let json: serde_json::Value = serde_json::from_str(&data).unwrap();
                out.push((event.unwrap_or_default(), json));
            }
        }
    }
    for frame in encoder.finish().unwrap() {
        if let SseFrame::Event { event, data } = frame {
            let json: serde_json::Value =
                serde_json::from_str(&data).unwrap_or(serde_json::json!({}));
            out.push((event.unwrap_or_default(), json));
        }
    }
    Ok(out)
}

/// Decode a sequence of SSE `(event_name, data_json)` through `protocol` into
/// the canonical part stream. Shared by the round-trip tests.
fn decode_stream(
    protocol: ApiProtocol,
    events: &[(&str, serde_json::Value)],
) -> crate::gateway::model::error::Result<Vec<StreamPart>> {
    let adapter = adapter_for(protocol)?;
    let mut decoder = adapter.stream_decoder();
    let mut parts = Vec::new();
    for (event, data) in events {
        parts.extend(
            decoder
                .decode(&SseEvent {
                    event: Some((*event).to_string()),
                    data: data.to_string(),
                })
                .unwrap(),
        );
    }
    parts.extend(decoder.finish().unwrap());
    Ok(parts)
}

/// A canonical stream of two *distinct* text blocks, each bracketed by its own
/// start/end marker (what a block-framed upstream decoder now produces). The
/// merged-block bug was that, without the markers, this collapsed to a flat
/// `TextDelta,TextDelta` run that re-encoded into ONE block.
fn two_text_blocks() -> Vec<StreamPart> {
    vec![
        StreamPart::TextStart { id: "0".into() },
        StreamPart::TextDelta {
            text: "first".into(),
        },
        StreamPart::TextEnd { id: "0".into() },
        StreamPart::TextStart { id: "1".into() },
        StreamPart::TextDelta {
            text: "second".into(),
        },
        StreamPart::TextEnd { id: "1".into() },
        observed_fixture_usage_part(),
        StreamPart::Finish {
            reason: FinishReason::Stop,
        },
    ]
}

#[test]
fn anthropic_two_text_blocks_reencode_as_distinct_blocks_not_merged()
-> crate::gateway::model::error::Result<()> {
    // The merged-block fix on the Anthropic wire: two bracketed text blocks must
    // re-encode as TWO `content_block_start`(type=text) + TWO
    // `content_block_stop`, never a single merged block. Without the lifecycle
    // markers both deltas land in one block.
    let events = encode_stream_events(ApiProtocol::Messages, &two_text_blocks())?;
    let text_starts = events
        .iter()
        .filter(|(name, data)| {
            name == "content_block_start"
                && data.pointer("/content_block/type").and_then(|t| t.as_str()) == Some("text")
        })
        .count();
    let stops = events
        .iter()
        .filter(|(name, _)| name == "content_block_stop")
        .count();
    assert_eq!(
        text_starts, 2,
        "two distinct text blocks must open two text `content_block_start`s, not merge: {events:?}"
    );
    assert_eq!(stops, 2, "each opened block must close: {events:?}");
    // The two blocks must carry distinct indices (not the same index reused).
    let indices: Vec<u64> = events
        .iter()
        .filter(|(name, data)| {
            name == "content_block_start"
                && data.pointer("/content_block/type").and_then(|t| t.as_str()) == Some("text")
        })
        .filter_map(|(_, data)| data.get("index").and_then(|i| i.as_u64()))
        .collect();
    assert_eq!(indices.len(), 2);
    assert_ne!(indices[0], indices[1], "blocks must use distinct indices");
    Ok(())
}

#[test]
fn responses_two_text_blocks_reencode_as_distinct_items_not_merged()
-> crate::gateway::model::error::Result<()> {
    // The merged-block fix on the Responses wire: two bracketed text blocks must
    // re-encode as TWO `output_item.added`(type=message) + TWO
    // `output_item.done`, each in its own `output_index` — never one merged
    // message item (which would render the two upstream blocks as one).
    let events = encode_stream_events(ApiProtocol::Responses, &two_text_blocks())?;
    let message_added = events
        .iter()
        .filter(|(name, data)| {
            name == "response.output_item.added"
                && data.pointer("/item/type").and_then(|t| t.as_str()) == Some("message")
        })
        .count();
    let message_done = events
        .iter()
        .filter(|(name, data)| {
            name == "response.output_item.done"
                && data.pointer("/item/type").and_then(|t| t.as_str()) == Some("message")
        })
        .count();
    assert_eq!(
        message_added, 2,
        "two distinct text blocks must open two message items, not merge: {events:?}"
    );
    assert_eq!(message_done, 2, "each message item must close: {events:?}");
    // Distinct `output_index` per item.
    let indices: Vec<u64> = events
        .iter()
        .filter(|(name, data)| {
            name == "response.output_item.added"
                && data.pointer("/item/type").and_then(|t| t.as_str()) == Some("message")
        })
        .filter_map(|(_, data)| data.get("output_index").and_then(|i| i.as_u64()))
        .collect();
    assert_eq!(indices.len(), 2);
    assert_ne!(
        indices[0], indices[1],
        "message items must use distinct output indices"
    );
    // The terminal `response.completed.output` must mirror both items.
    let completed_output_len = events
        .iter()
        .rev()
        .find(|(name, _)| name == "response.completed")
        .and_then(|(_, data)| data.pointer("/response/output"))
        .and_then(|o| o.as_array())
        .map(|a| a.len())
        .unwrap_or(0);
    assert_eq!(
        completed_output_len, 2,
        "terminal envelope must replay both message items: {events:?}"
    );
    Ok(())
}

#[test]
fn text_reasoning_text_reencodes_with_three_distinct_blocks()
-> crate::gateway::model::error::Result<()> {
    // text → reasoning → text, each bracketed, must re-encode as three distinct
    // blocks with the right kinds on both block-framed wires — the canonical
    // ordering (#416/#454-1) plus the merged-block fix together.
    let parts = vec![
        StreamPart::TextStart { id: "a".into() },
        StreamPart::TextDelta {
            text: "intro".into(),
        },
        StreamPart::TextEnd { id: "a".into() },
        StreamPart::ReasoningStart {
            id: "b".into(),
            source_protocol: None,
        },
        StreamPart::ReasoningDelta {
            text: "ponder".into(),
            source_kind: None,
        },
        StreamPart::ReasoningEnd {
            id: "b".into(),
            signature: Some("SIG-blocks".into()),
            native: None,
        },
        StreamPart::TextStart { id: "c".into() },
        StreamPart::TextDelta {
            text: "outro".into(),
        },
        StreamPart::TextEnd { id: "c".into() },
        observed_fixture_usage_part(),
        StreamPart::Finish {
            reason: FinishReason::Stop,
        },
    ];

    // Anthropic: 2 text blocks + 1 thinking block, 3 stops.
    let anthropic = encode_stream_events(ApiProtocol::Messages, &parts)?;
    let count_kind = |kind: &str| {
        anthropic
            .iter()
            .filter(|(name, data)| {
                name == "content_block_start"
                    && data.pointer("/content_block/type").and_then(|t| t.as_str()) == Some(kind)
            })
            .count()
    };
    assert_eq!(count_kind("text"), 2, "two text blocks: {anthropic:?}");
    assert_eq!(
        count_kind("thinking"),
        1,
        "one thinking block: {anthropic:?}"
    );
    assert_eq!(
        anthropic
            .iter()
            .filter(|(name, _)| name == "content_block_stop")
            .count(),
        3,
        "three block stops: {anthropic:?}"
    );

    // Responses: 2 message items + 1 reasoning item.
    let responses = encode_stream_events(ApiProtocol::Responses, &parts)?;
    let count_item = |kind: &str| {
        responses
            .iter()
            .filter(|(name, data)| {
                name == "response.output_item.added"
                    && data.pointer("/item/type").and_then(|t| t.as_str()) == Some(kind)
            })
            .count()
    };
    assert_eq!(count_item("message"), 2, "two message items: {responses:?}");
    assert_eq!(
        count_item("reasoning"),
        1,
        "one reasoning item: {responses:?}"
    );
    Ok(())
}

#[test]
fn anthropic_thinking_signature_survives_stream_roundtrip()
-> crate::gateway::model::error::Result<()> {
    // A streamed Anthropic thinking block carries its `signature` as a
    // `signature_delta` event before `content_block_stop`. Decoding the upstream
    // stream and re-encoding it for the client must preserve that signature —
    // otherwise the client replays an unsigned thinking block on the next turn
    // and Anthropic rejects it ("Invalid `signature` in `thinking` block").
    // <https://docs.anthropic.com/en/docs/build-with-claude/extended-thinking>
    let upstream = [
        (
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start", "index": 0,
                "content_block": { "type": "thinking", "thinking": "" }
            }),
        ),
        (
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta", "index": 0,
                "delta": { "type": "thinking_delta", "thinking": "let me think" }
            }),
        ),
        (
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta", "index": 0,
                "delta": { "type": "signature_delta", "signature": "SIG-roundtrip-xyz" }
            }),
        ),
        (
            "content_block_stop",
            serde_json::json!({ "type": "content_block_stop", "index": 0 }),
        ),
    ];
    let upstream: Vec<_> = upstream
        .into_iter()
        .chain(complete_messages_tail())
        .collect();
    let parts = decode_stream(ApiProtocol::Messages, &upstream)?;
    let reencoded = encode_stream_events(ApiProtocol::Messages, &parts)?;
    let sig = reencoded.iter().find_map(|(name, data)| {
        if name == "content_block_delta"
            && data.pointer("/delta/type").and_then(|t| t.as_str()) == Some("signature_delta")
        {
            data.pointer("/delta/signature")
                .and_then(|s| s.as_str())
                .map(str::to_string)
        } else {
            None
        }
    });
    assert_eq!(
        sig.as_deref(),
        Some("SIG-roundtrip-xyz"),
        "thinking signature must survive decode->encode; got {reencoded:?}"
    );
    Ok(())
}

#[test]
fn anthropic_stream_decoder_lifts_thinking_signature_onto_reasoning_end()
-> crate::gateway::model::error::Result<()> {
    // The IR contract: a streamed `signature_delta` is lifted onto the block's
    // `ReasoningEnd` (not surfaced as a stray part, never merged into the
    // reasoning text), so downstream re-encoding can replay it.
    let events = [
        (
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start", "index": 0,
                "content_block": { "type": "thinking", "thinking": "" }
            }),
        ),
        (
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta", "index": 0,
                "delta": { "type": "thinking_delta", "thinking": "ponder" }
            }),
        ),
        (
            "content_block_delta",
            serde_json::json!({
                "type": "content_block_delta", "index": 0,
                "delta": { "type": "signature_delta", "signature": "SIG-decode-1" }
            }),
        ),
        (
            "content_block_stop",
            serde_json::json!({ "type": "content_block_stop", "index": 0 }),
        ),
    ];
    let events: Vec<_> = events.into_iter().chain(complete_messages_tail()).collect();
    let parts = decode_stream(ApiProtocol::Messages, &events)?;
    let sig = parts
        .iter()
        .find_map(|p| match p {
            StreamPart::ReasoningEnd { signature, .. } => Some(signature.clone()),
            _ => None,
        })
        .expect("a ReasoningEnd part");
    assert_eq!(
        sig.as_deref(),
        Some("SIG-decode-1"),
        "decoder must lift signature_delta onto ReasoningEnd; got {parts:?}"
    );
    assert!(
        !parts.iter().any(|p| matches!(
            p,
            StreamPart::ReasoningDelta { text, .. } if text.contains("SIG-decode-1")
        )),
        "signature must not leak into the reasoning text: {parts:?}"
    );
    Ok(())
}

#[test]
fn coarse_wires_drop_block_markers_and_emit_only_deltas() -> crate::gateway::model::error::Result<()>
{
    // Chat Completions and Generate Content frame no content blocks, so the
    // block-lifecycle markers re-encode to NOTHING — a bare start/end emits zero
    // SSE frames — while the text deltas pass through unaffected. This proves the
    // coarse-vs-framed split: a block-framed upstream re-encoded to a coarse
    // client simply drops the frames.
    {
        let protocol = ApiProtocol::ChatCompletions;
        let adapter = adapter_for(protocol.clone())?;
        let mut encoder = adapter.stream_encoder("resp_c", "test-model");

        // Each marker alone yields no frames.
        for marker in [
            StreamPart::TextStart { id: "0".into() },
            StreamPart::TextEnd { id: "0".into() },
            StreamPart::ReasoningStart {
                id: "1".into(),
                source_protocol: None,
            },
            StreamPart::ReasoningEnd {
                id: "1".into(),
                signature: None,
                native: None,
            },
        ] {
            assert!(
                encoder.encode(&marker).unwrap().is_empty(),
                "{protocol:?}: marker {marker:?} must emit no frames"
            );
        }

        // The full two-block stream decodes back to exactly the two deltas,
        // concatenated — the markers left no trace.
        let events = encode_stream_events(protocol.clone(), &two_text_blocks())?;
        let mut decoder = adapter.stream_decoder();
        let mut decoded = Vec::new();
        for (event, data) in &events {
            decoded.extend(
                decoder
                    .decode(&SseEvent {
                        event: Some(event.clone()),
                        data: data.to_string(),
                    })
                    .unwrap(),
            );
        }
        decoded.extend(decoder.finish().unwrap());
        let text: String = decoded
            .iter()
            .filter_map(|p| match p {
                StreamPart::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            text, "firstsecond",
            "{protocol:?}: coarse text deltas survive unaffected"
        );
        assert!(
            !decoded.iter().any(|p| matches!(
                p,
                StreamPart::TextStart { .. }
                    | StreamPart::TextEnd { .. }
                    | StreamPart::ReasoningStart { .. }
                    | StreamPart::ReasoningEnd { .. }
            )),
            "{protocol:?}: coarse wire must not produce block markers: {decoded:?}"
        );
    }
    Ok(())
}

#[test]
fn block_markers_survive_anthropic_decode_then_reencode_roundtrip()
-> crate::gateway::model::error::Result<()> {
    // Full same-protocol round trip on Anthropic: real two-block upstream SSE
    // decodes to a marker-bracketed canonical stream, which re-encodes back into
    // two distinct content blocks. This is the end-to-end merged-block fix.
    let upstream = [
        (
            "message_start",
            serde_json::json!({ "type": "message_start", "message": { "id": "msg_1", "usage": { "input_tokens": 3 } } }),
        ),
        (
            "content_block_start",
            serde_json::json!({ "type": "content_block_start", "index": 0, "content_block": { "type": "text", "text": "" } }),
        ),
        (
            "content_block_delta",
            serde_json::json!({ "type": "content_block_delta", "index": 0, "delta": { "type": "text_delta", "text": "first" } }),
        ),
        (
            "content_block_stop",
            serde_json::json!({ "type": "content_block_stop", "index": 0 }),
        ),
        (
            "content_block_start",
            serde_json::json!({ "type": "content_block_start", "index": 1, "content_block": { "type": "text", "text": "" } }),
        ),
        (
            "content_block_delta",
            serde_json::json!({ "type": "content_block_delta", "index": 1, "delta": { "type": "text_delta", "text": "second" } }),
        ),
        (
            "content_block_stop",
            serde_json::json!({ "type": "content_block_stop", "index": 1 }),
        ),
        (
            "message_delta",
            serde_json::json!({ "type": "message_delta", "delta": { "stop_reason": "end_turn" }, "usage": { "output_tokens": 2 } }),
        ),
        (
            "message_stop",
            serde_json::json!({ "type": "message_stop" }),
        ),
    ];
    let decoded = decode_stream(ApiProtocol::Messages, &upstream)?;
    // The decoder must surface the two block boundaries as start/end markers.
    assert_eq!(
        decoded
            .iter()
            .filter(|p| matches!(p, StreamPart::TextStart { .. }))
            .count(),
        2,
        "decode must emit two TextStart markers: {decoded:?}"
    );
    assert_eq!(
        decoded
            .iter()
            .filter(|p| matches!(p, StreamPart::TextEnd { .. }))
            .count(),
        2,
        "decode must emit two TextEnd markers: {decoded:?}"
    );

    // Re-encode and assert the two distinct blocks survive.
    let reencoded = encode_stream_events(ApiProtocol::Messages, &decoded)?;
    let text_starts = reencoded
        .iter()
        .filter(|(name, data)| {
            name == "content_block_start"
                && data.pointer("/content_block/type").and_then(|t| t.as_str()) == Some("text")
        })
        .count();
    assert_eq!(
        text_starts, 2,
        "round trip must preserve two distinct text blocks: {reencoded:?}"
    );
    Ok(())
}

#[test]
fn block_markers_survive_responses_decode_then_reencode_roundtrip()
-> crate::gateway::model::error::Result<()> {
    // Full same-protocol round trip on Responses: two real `message` items
    // decode to marker-bracketed canonical parts and re-encode into two distinct
    // message items.
    let upstream = [
        (
            "response.created",
            serde_json::json!({ "type": "response.created", "response": { "id": "resp_1" } }),
        ),
        (
            "response.output_item.added",
            serde_json::json!({ "type": "response.output_item.added", "output_index": 0, "item": { "type": "message", "id": "msg_a", "role": "assistant" } }),
        ),
        (
            "response.output_text.delta",
            serde_json::json!({ "type": "response.output_text.delta", "item_id": "msg_a", "output_index": 0, "delta": "first" }),
        ),
        (
            "response.output_item.done",
            serde_json::json!({ "type": "response.output_item.done", "output_index": 0, "item": { "type": "message", "id": "msg_a", "role": "assistant" } }),
        ),
        (
            "response.output_item.added",
            serde_json::json!({ "type": "response.output_item.added", "output_index": 1, "item": { "type": "message", "id": "msg_b", "role": "assistant" } }),
        ),
        (
            "response.output_text.delta",
            serde_json::json!({ "type": "response.output_text.delta", "item_id": "msg_b", "output_index": 1, "delta": "second" }),
        ),
        (
            "response.output_item.done",
            serde_json::json!({ "type": "response.output_item.done", "output_index": 1, "item": { "type": "message", "id": "msg_b", "role": "assistant" } }),
        ),
        (
            "response.completed",
            serde_json::json!({ "type": "response.completed", "response": { "id": "resp_1", "status": "completed" } }),
        ),
    ];
    let decoded = decode_stream(ApiProtocol::Responses, &upstream)?;
    assert_eq!(
        decoded
            .iter()
            .filter(|p| matches!(p, StreamPart::TextStart { .. }))
            .count(),
        2,
        "decode must emit two TextStart markers: {decoded:?}"
    );
    assert_eq!(
        decoded
            .iter()
            .filter(|p| matches!(p, StreamPart::TextEnd { .. }))
            .count(),
        2,
        "decode must emit two TextEnd markers: {decoded:?}"
    );

    let reencoded = encode_stream_events(ApiProtocol::Responses, &decoded)?;
    let message_added = reencoded
        .iter()
        .filter(|(name, data)| {
            name == "response.output_item.added"
                && data.pointer("/item/type").and_then(|t| t.as_str()) == Some("message")
        })
        .count();
    assert_eq!(
        message_added, 2,
        "round trip must preserve two distinct message items: {reencoded:?}"
    );
    Ok(())
}

#[test]
fn tool_call_streaming_still_frames_distinctly_with_markers_present()
-> crate::gateway::model::error::Result<()> {
    // Regression guard: the markers must not disturb tool-call framing. A text
    // block followed by two tool calls must still produce, on Responses, one
    // message item + two distinct `function_call` items (each tool call in its
    // own output slot) — tool blocks carry no start/end marker by design.
    let parts = vec![
        StreamPart::TextStart { id: "0".into() },
        StreamPart::TextDelta {
            text: "calling".into(),
        },
        StreamPart::TextEnd { id: "0".into() },
        StreamPart::ToolCallDelta {
            id: "call_a".into(),
            name: Some("first".into()),
            arguments: "{}".into(),
            provider_metadata: Default::default(),
        },
        StreamPart::ToolCallDelta {
            id: "call_b".into(),
            name: Some("second".into()),
            arguments: "{}".into(),
            provider_metadata: Default::default(),
        },
        StreamPart::Finish {
            reason: FinishReason::Stop,
        },
    ];
    let events = encode_stream_events(ApiProtocol::Responses, &parts)?;
    let function_added = events
        .iter()
        .filter(|(name, data)| {
            name == "response.output_item.added"
                && data.pointer("/item/type").and_then(|t| t.as_str()) == Some("function_call")
        })
        .count();
    assert_eq!(
        function_added, 2,
        "two tool calls must open two function_call items: {events:?}"
    );
    // And exactly one message item from the single text block.
    let message_added = events
        .iter()
        .filter(|(name, data)| {
            name == "response.output_item.added"
                && data.pointer("/item/type").and_then(|t| t.as_str()) == Some("message")
        })
        .count();
    assert_eq!(
        message_added, 1,
        "one text block → one message item: {events:?}"
    );
    Ok(())
}

#[test]
fn messages_stream_error_preserves_provider_status() -> crate::gateway::model::error::Result<()> {
    // Messages mid-stream `error` events carry `error.type` — a 4xx must
    // be threaded to `Upstream.status` so the fallback policy can decide
    // "don't retry" instead of always treating these as 5xx. Ref:
    // docs.anthropic.com/en/api/errors.
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let mut decoder = adapter.stream_decoder();
    let err = decoder
        .decode(&SseEvent {
            event: Some("error".to_string()),
            data: serde_json::json!({
                "type": "error",
                "error": { "type": "rate_limit_error", "message": "too many" }
            })
            .to_string(),
        })
        .unwrap_err();
    match err {
        crate::gateway::model::error::ModelError::Provider { status, .. } => {
            assert_eq!(status, 429, "rate_limit_error → 429");
        }
        other => panic!("expected Upstream, got {other:?}"),
    }
    Ok(())
}

#[test]
fn responses_stream_error_preserves_provider_status() -> crate::gateway::model::error::Result<()> {
    // A native parameter rejection retains its structured payload and maps
    // to HTTP 400, so fallback still distinguishes it from an upstream fault.
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let mut decoder = adapter.stream_decoder();
    let result = decoder.decode(&SseEvent {
        event: Some("response.failed".to_string()),
        data: serde_json::json!({
            "type": "response.failed",
            "response": {
                "id": "resp_error_status",
                "status": "failed",
                "error": { "type": "invalid_request_error", "message": "nope" }
            }
        })
        .to_string(),
    });
    assert!(
        matches!(
            &result,
            Err(crate::gateway::model::error::ModelError::ProviderBadRequest { error })
                if *error == serde_json::json!({"type":"invalid_request_error","message":"nope"})
        ),
        "expected native parameter rejection, got {result:?}"
    );
    assert_eq!(
        result
            .err()
            .map(crate::gateway::error::BitrouterError::from)
            .map(|error| error.status()),
        Some(400),
    );

    // Error text alone does not establish a terminal provider response.
    let malformed = adapter.stream_decoder().decode(&SseEvent {
        event: Some("response.failed".into()),
        data: serde_json::json!({
            "type": "response.failed",
            "response": { "error": { "type": "invalid_request_error", "message": "nope" } }
        })
        .to_string(),
    });
    assert!(
        matches!(
            &malformed,
            Err(crate::gateway::model::error::ModelError::InvalidResponse { .. })
        ),
        "malformed failure must not establish a provider terminal: {malformed:?}"
    );
    Ok(())
}

#[test]
fn responses_stream_top_level_error_retains_status_and_message()
-> crate::gateway::model::error::Result<()> {
    // The Responses API emits a bare `error` event with the error object at
    // the top level, while `response.failed` nests it below `response`.
    // Both shapes must preserve provider diagnostics for recovery decisions.
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let mut decoder = adapter.stream_decoder();
    let err = decoder
        .decode(&SseEvent {
            event: Some("error".to_string()),
            data: serde_json::json!({
                "type": "error",
                "error": { "type": "rate_limit_error", "message": "retry later" }
            })
            .to_string(),
        })
        .unwrap_err();
    match err {
        crate::gateway::model::error::ModelError::Provider { status, message } => {
            assert_eq!(status, 429, "rate_limit_error → 429");
            assert_eq!(message, "retry later");
        }
        other => panic!("expected Upstream, got {other:?}"),
    }
    Ok(())
}

#[test]
fn responses_rate_limit_code_is_recognized_for_every_error_type()
-> crate::gateway::model::error::Result<()> {
    // OpenAI names the exhausted limit in `type`. `response.failed` has no type.
    let limit = |kind: &str| serde_json::json!({"type": kind, "code": "rate_limit_exceeded", "message": "retry later"});
    let adapter = adapter_for(ApiProtocol::Responses)?;
    for event in [
        serde_json::json!({"type": "error", "error": limit("tokens")}),
        serde_json::json!({"type": "error", "error": limit("requests")}),
        serde_json::json!({"type": "response.failed", "response": {"id": "resp_limit", "status": "failed",
            "error": {"code": "rate_limit_exceeded", "message": "retry later"}}}),
    ] {
        let result = adapter.stream_decoder().decode(&SseEvent {
            event: None,
            data: event.to_string(),
        });
        assert!(
            matches!(
                &result,
                Err(crate::gateway::model::error::ModelError::Provider { status: 429, .. })
            ),
            "{event}: {result:?}"
        );
    }
    Ok(())
}

#[test]
fn responses_stream_content_policy_error_is_typed_and_publicly_sanitized()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let mut decoder = adapter.stream_decoder();
    let err = decoder
        .decode(&SseEvent {
            event: Some("error".to_string()),
            data: serde_json::json!({
                "type": "error",
                "error": {
                    "type": "server_error",
                    "message": "This content was flagged for possible cybersecurity risk. internal-detail"
                }
            })
            .to_string(),
        })
        .unwrap_err();

    match err {
        crate::gateway::model::error::ModelError::PolicyViolation { message } => {
            assert!(message.contains("internal-detail"));
        }
        other => panic!("expected UpstreamPolicyViolation, got {other:?}"),
    }
    Ok(())
}

#[test]
fn chat_encoder_role_survives_leading_response_started() -> crate::gateway::model::error::Result<()>
{
    // Regression: a leading `ResponseStarted` (now emitted first by the
    // Chat Completions / Generate Content decoders) must NOT consume the one-shot
    // `role: assistant` marker. The role has to ride the first real
    // content chunk; otherwise a Chat Completions client never sees it.
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    let mut enc = adapter.stream_encoder("chatcmpl-x", "gpt-5");

    // ResponseStarted arrives first — must emit no frames.
    let started = enc
        .encode(&StreamPart::ResponseStarted {
            id: "chatcmpl-upstream".to_string(),
            source_protocol: ApiProtocol::ChatCompletions,
        })
        .unwrap();
    assert!(
        started.is_empty(),
        "ResponseStarted must not emit a client frame; got {started:?}"
    );

    // The first content chunk must still carry `role: assistant`.
    let frames = enc
        .encode(&StreamPart::TextDelta {
            text: "hi".to_string(),
        })
        .unwrap();
    let SseFrame::Event { data, .. } = frames.first().expect("a content frame") else {
        panic!("expected an SSE event frame");
    };
    let chunk: serde_json::Value = serde_json::from_str(data).unwrap();
    assert_eq!(
        chunk["choices"][0]["delta"]["role"], "assistant",
        "role must ride the first content chunk even after a leading ResponseStarted; got {chunk}"
    );
    assert_eq!(chunk["choices"][0]["delta"]["content"], "hi");
    Ok(())
}

#[test]
fn responses_omits_usage_when_none() -> crate::gateway::model::error::Result<()> {
    // v0 #6ae55b2 — when upstream reported no token counts, the wire shape
    // omits the `usage` key entirely. Mirrors the streaming `emit_terminal`.
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let result = GenerateResult {
        content: vec![Content::Text {
            text: "ok".to_string(),
            provider_metadata: Default::default(),
        }],
        usage: None,
        finish_reason: Some(FinishReason::Stop),
        response_id: None,
        stop_details: None,
        provider_metadata: Default::default(),
    };
    let rendered = adapter
        .render_response(&result, &sample_prompt(), "resp_n")
        .unwrap();
    assert!(
        rendered.get("usage").is_none(),
        "usage must be absent when upstream had no counts, got: {rendered}"
    );
    Ok(())
}

#[test]
fn chat_completions_streaming_forces_include_usage() -> crate::gateway::model::error::Result<()> {
    // Chat Completions omits the trailing usage chunk unless the caller asks for it.
    // Settlement requires that chunk, so the outbound request injects
    // `stream_options.include_usage = true` whenever stream=true.
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    let body = serde_json::json!({
        "model": "gpt-4",
        "messages": [{"role": "user", "content": "hi"}],
        "stream": true
    });
    let prompt = adapter.parse_request(body).unwrap();
    let rendered = adapter.render_request(&prompt).unwrap();
    assert_eq!(rendered["stream_options"]["include_usage"], true);

    // Non-streaming requests don't get the field — there's no streaming
    // chunk to receive, and providers reject the field on non-streaming
    // calls.
    let body = serde_json::json!({
        "model": "gpt-4",
        "messages": [{"role": "user", "content": "hi"}]
    });
    let prompt = adapter.parse_request(body).unwrap();
    let rendered = adapter.render_request(&prompt).unwrap();
    assert!(rendered.get("stream_options").is_none());

    // Caller-supplied stream_options keys survive the merge.
    let body = serde_json::json!({
        "model": "gpt-4",
        "messages": [{"role": "user", "content": "hi"}],
        "stream": true,
        "stream_options": {"include_obfuscation": false}
    });
    let prompt = adapter.parse_request(body).unwrap();
    let rendered = adapter.render_request(&prompt).unwrap();
    assert_eq!(rendered["stream_options"]["include_usage"], true);
    assert_eq!(rendered["stream_options"]["include_obfuscation"], false);

    // The router requires usage for settlement, so an explicit false is a
    // downstream response preference, not permission to suppress upstream
    // accounting data.
    let body = serde_json::json!({
        "model": "gpt-4",
        "messages": [{"role": "user", "content": "hi"}],
        "stream": true,
        "stream_options": {"include_usage": false}
    });
    let prompt = adapter.parse_request(body).unwrap();
    let rendered = adapter.render_request(&prompt).unwrap();
    assert_eq!(rendered["stream_options"]["include_usage"], true);

    // A legacy/supplemental value with the wrong shape cannot suppress the
    // router's accounting requirement.
    let mut prompt = prompt;
    prompt.params.chat_stream_options = None;
    prompt
        .params
        .supplemental_extra
        .insert("stream_options".to_string(), serde_json::json!("invalid"));
    let rendered = adapter.render_request(&prompt).unwrap();
    assert_eq!(rendered["stream_options"]["include_usage"], true);
    Ok(())
}

#[test]
fn chat_request_fields_survive_a_native_round_trip() -> crate::gateway::model::error::Result<()> {
    let chat = adapter_for(ApiProtocol::ChatCompletions)?;
    let body = serde_json::json!({
        "model": "gpt-5",
        "messages": [{"role": "user", "content": "hi"}],
        "store": false,
        "parallel_tool_calls": false,
        "stream": true,
        "stream_options": {
            "include_usage": true,
            "include_obfuscation": false
        }
    });

    let rendered = chat
        .render_request(&chat.parse_request(body.clone()).unwrap())
        .unwrap();
    for field in ["store", "parallel_tool_calls", "stream_options"] {
        assert_eq!(
            rendered[field], body[field],
            "native field `{field}` drifted"
        );
    }
    Ok(())
}

#[test]
fn chat_extras_do_not_leak_to_other_protocols() -> crate::gateway::model::error::Result<()> {
    let chat = adapter_for(ApiProtocol::ChatCompletions)?;
    let prompt = chat
        .parse_request(serde_json::json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "stream": true,
            "stream_options": {"include_usage": true},
            "user": "client-user",
            "parallel_tool_calls": false
        }))
        .unwrap();

    for protocol in [ApiProtocol::Messages, ApiProtocol::Responses] {
        let rendered = adapter_for(protocol.clone())?
            .render_request(&prompt)
            .unwrap();
        assert!(
            rendered.get("stream_options").is_none(),
            "Chat stream_options leaked to {protocol}: {rendered}"
        );
        assert!(
            rendered.get("user").is_none(),
            "Chat user field leaked to {protocol}: {rendered}"
        );
    }

    let messages = adapter_for(ApiProtocol::Messages)?
        .render_request(&prompt)
        .unwrap();
    assert_eq!(
        messages["tool_choice"]["disable_parallel_tool_use"], true,
        "portable parallel-tool control must still translate"
    );

    let responses = adapter_for(ApiProtocol::Responses)?
        .render_request(&prompt)
        .unwrap();
    assert_eq!(responses["parallel_tool_calls"], false);
    Ok(())
}

#[test]
fn server_supplied_extras_remain_available_after_protocol_scoping()
-> crate::gateway::model::error::Result<()> {
    let chat = adapter_for(ApiProtocol::ChatCompletions)?;
    let mut prompt = chat
        .parse_request(serde_json::json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "user": "chat-client"
        }))
        .unwrap();
    prompt.params.supplemental_extra.insert(
        "metadata".to_string(),
        serde_json::json!({"user_id": "preset-default"}),
    );

    let rendered = adapter_for(ApiProtocol::Messages)?
        .render_request(&prompt)
        .unwrap();
    assert_eq!(rendered["metadata"]["user_id"], "preset-default");
    assert!(rendered.get("user").is_none(), "{rendered}");
    Ok(())
}

#[test]
fn extra_protocol_provenance_survives_canonical_serialization()
-> crate::gateway::model::error::Result<()> {
    let chat = adapter_for(ApiProtocol::ChatCompletions)?;
    let prompt = chat
        .parse_request(serde_json::json!({
            "model": "m",
            "messages": [{"role": "user", "content": "hi"}],
            "user": "chat-client"
        }))
        .unwrap();
    let prompt: Prompt = serde_json::from_value(serde_json::to_value(prompt).unwrap()).unwrap();

    let rendered = adapter_for(ApiProtocol::Messages)?
        .render_request(&prompt)
        .unwrap();
    assert!(rendered.get("user").is_none(), "{rendered}");
    Ok(())
}

#[test]
fn store_is_never_silently_discarded_cross_protocol() -> crate::gateway::model::error::Result<()> {
    let chat = adapter_for(ApiProtocol::ChatCompletions)?;

    {
        let protocol = ApiProtocol::Messages;
        let mut false_body = minimal_request(ApiProtocol::ChatCompletions)?;
        false_body["store"] = false.into();
        let false_prompt = chat.parse_request(false_body).unwrap();
        let rendered = adapter_for(protocol.clone())?
            .render_request(&false_prompt)
            .unwrap();
        assert!(
            rendered.get("store").is_none(),
            "store: false should be safely omitted for {protocol}: {rendered}"
        );

        let mut true_body = minimal_request(ApiProtocol::ChatCompletions)?;
        true_body["store"] = true.into();
        let true_prompt = chat.parse_request(true_body).unwrap();
        let error = adapter_for(protocol.clone())?
            .render_request(&true_prompt)
            .unwrap_err();
        assert!(
            matches!(
                error,
                crate::gateway::model::error::ModelError::InvalidRequest { .. }
            ),
            "store: true should fail clearly for {protocol}, got {error:?}"
        );
    }
    Ok(())
}

#[test]
fn chat_completions_does_not_forward_terminus_session_id()
-> crate::gateway::model::error::Result<()> {
    let inbound = adapter_for(ApiProtocol::ChatCompletions)?;
    let body = serde_json::json!({
        "model": "gpt-5.6-terra",
        "messages": [{"role": "user", "content": "hi"}],
        "session_id": "terminus-parent-cont-1"
    });
    let prompt = inbound.parse_request(body).unwrap();

    assert!(
        !prompt.params.extra.contains_key("session_id"),
        "Terminus session identity is router metadata, not an upstream model parameter"
    );
    for protocol in [ApiProtocol::ChatCompletions, ApiProtocol::Responses] {
        let rendered = adapter_for(protocol.clone())?
            .render_request(&prompt)
            .unwrap();
        assert!(
            rendered.get("session_id").is_none(),
            "{protocol:?} upstream must not receive Terminus session metadata"
        );
    }
    Ok(())
}

#[test]
fn responses_passes_through_uncommon_params() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let body = serde_json::json!({
        "model": "gpt-5",
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": "hi"}]}],
        "tool_choice": "auto",
        "parallel_tool_calls": false,
        "max_tool_calls": 3,
        "include": ["reasoning.encrypted_content"],
        "metadata": {"trace_id": "t1"},
        "previous_response_id": "rsp_prev",
        "store": false,
        "stream_options": {"include_obfuscation": false}
    });
    let prompt = adapter.parse_request(body.clone()).unwrap();
    let rendered = adapter.render_request(&prompt).unwrap();
    for key in [
        "tool_choice",
        "parallel_tool_calls",
        "max_tool_calls",
        "include",
        "metadata",
        "previous_response_id",
        "store",
        "stream_options",
    ] {
        assert_eq!(
            rendered[key], body[key],
            "Responses `{key}` must survive parse/render"
        );
    }
    Ok(())
}

#[test]
fn messages_response_roundtrip() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let prompt = sample_prompt();
    let json = adapter
        .render_response(&sample_result(), &prompt, "msg_1")
        .unwrap();
    assert_eq!(json["type"], "message");
    assert_eq!(json["role"], "assistant");
    // content order: reasoning(thinking), text, tool_use
    assert_eq!(json["content"][0]["type"], "thinking");
    assert_eq!(json["content"][1]["type"], "text");
    assert_eq!(json["content"][2]["type"], "tool_use");
    let parsed = adapter.parse_response(json).unwrap();
    assert_eq!(parsed.content.len(), 3);
    Ok(())
}

#[test]
fn messages_response_drops_unsigned_reasoning() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let prompt = sample_prompt();
    let result = GenerateResult {
        content: vec![
            Content::Reasoning {
                text: "provider-private reasoning".to_string(),
                provider_metadata: Default::default(),
                native: None,
            },
            Content::Text {
                text: "visible answer".to_string(),
                provider_metadata: Default::default(),
            },
        ],
        usage: Some(observed_fixture_usage()),
        finish_reason: Some(FinishReason::Stop),
        response_id: None,
        stop_details: None,
        provider_metadata: Default::default(),
    };
    let json = adapter
        .render_response(&result, &prompt, "msg_unsigned")
        .unwrap();
    let blocks = json["content"].as_array().unwrap();
    assert!(
        blocks.iter().all(|b| b["type"] != "thinking"),
        "unsigned reasoning must not render as Anthropic thinking: {json}"
    );
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[0]["text"], "visible answer");
    Ok(())
}

#[test]
fn responses_request_roundtrip() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let prompt = sample_prompt();
    let json = adapter.render_request(&prompt).unwrap();
    assert_eq!(json["model"], "test-model");
    assert_eq!(json["instructions"], "be brief");
    let parsed = adapter.parse_request(json).unwrap();
    assert_eq!(parsed.messages.len(), 1);
    Ok(())
}

// ===== v0 bug regression suite =====

/// #276 — ANSI escape codes in the model name. After sanitising, an escape
/// sequence is stripped so the router sees a clean (here: unknown) model name
/// rather than producing a 500.
#[test]
fn regression_276_ansi_escape_in_model_name() {
    let dirty = "gpt-5\u{1b}[1m";
    let clean = sanitize_model_name(dirty);
    assert_eq!(clean, "gpt-5", "ANSI escape stripped from model name");
    assert!(!clean.contains('\u{1b}'));
    // a tab / newline injected mid-name is also stripped
    assert_eq!(sanitize_model_name("  gpt-4o\t\n "), "gpt-4o");
}

/// #367 → #391 — deserialisation errors must be diagnosable: they carry the
/// target type name, the serde line/column, and a body preview.
#[test]
fn regression_367_deser_errors_are_descriptive() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    // `messages` should be an array; a string is a type error.
    let bad = serde_json::json!({ "model": "m", "messages": "oops" });
    let err = adapter.parse_request(bad).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("ChatRequest"), "names the target type: {msg}");
    assert!(msg.contains("line"), "carries serde location: {msg}");
    assert!(msg.contains("preview"), "carries a body preview: {msg}");
    assert!(matches!(err, ModelError::InvalidRequest { .. }));
    Ok(())
}

/// Preview truncation must respect UTF-8 char boundaries — slicing at byte
/// 240 of a body whose 240th byte sits inside a multi-byte sequence used to
/// panic on the request path.
#[test]
fn deser_error_preview_handles_multi_byte_utf8() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    // ~120 "é" (2 bytes) gives a body well over 240 bytes whose boundary
    // would fall inside a multi-byte rune if naïvely byte-sliced.
    let pad: String = "é".repeat(200);
    let bad = serde_json::json!({ "model": "m", "messages": pad });
    let err = adapter.parse_request(bad).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("ChatRequest"), "still diagnosable: {msg}");
    assert!(msg.contains("preview"), "carries a body preview: {msg}");
    Ok(())
}

/// #416 — a mixed text + tool_use Anthropic message must not be rejected; the
/// blocks keep their order in the canonical representation.
#[test]
fn regression_416_mixed_text_and_tool_call_preserved() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "model": "claude",
        "messages": [{
            "role": "assistant",
            "content": [
                { "type": "text", "text": "let me compute" },
                { "type": "tool_use", "id": "t1", "name": "calc", "input": { "x": 1 } },
            ],
        }],
    });
    let prompt = adapter.parse_request(body).expect("must not 502/reject");
    let content = &prompt.messages[0].content;
    assert_eq!(content.len(), 2);
    assert!(matches!(content[0], Content::Text { .. }), "text first");
    assert!(
        matches!(content[1], Content::ToolCall { .. }),
        "tool call second — order preserved"
    );
    Ok(())
}

/// #227 → #228 — Anthropic `system` accepts both a string and a content-block
/// array.
#[test]
fn regression_227_messages_system_accepts_string_or_array()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;

    let as_string = serde_json::json!({
        "model": "claude",
        "system": "you are helpful",
        "messages": [{ "role": "user", "content": "hi" }],
    });
    let p1 = adapter.parse_request(as_string).unwrap();
    assert_eq!(p1.system.as_deref(), Some("you are helpful"));

    let as_array = serde_json::json!({
        "model": "claude",
        "system": [
            { "type": "text", "text": "line one" },
            { "type": "text", "text": "line two" },
        ],
        "messages": [{ "role": "user", "content": "hi" }],
    });
    let p2 = adapter.parse_request(as_array).unwrap();
    assert_eq!(p2.system.as_deref(), Some("line one\nline two"));
    Ok(())
}

/// #364 — `tool_result.content` accepts a string or an array; signed
/// `thinking` blocks round-trip.
#[test]
fn regression_364_tool_result_array_and_thinking() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "model": "claude",
        "messages": [
            {
                "role": "assistant",
                "content": [{
                    "type": "thinking",
                    "thinking": "pondering",
                    "signature": "SIG-364",
                }],
            },
            {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "t1",
                    "content": [{ "type": "text", "text": "42" }],
                }],
            },
        ],
    });
    let prompt = adapter.parse_request(body)?;
    // thinking block becomes canonical Reasoning
    assert!(
        prompt
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .any(|c| matches!(c, Content::Reasoning { .. })),
        "thinking block preserved as Reasoning"
    );
    // A text-only tool_result block array retains its Content representation.
    let tr = prompt
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|c| match c {
            Content::ToolResult { output, .. } => Some(output.clone()),
            _ => None,
        });
    assert_eq!(
        tr,
        Some(ToolResultOutput::Content {
            value: vec![ToolResultContentPart::Text {
                text: "42".to_string()
            }]
        }),
        "text-only array tool_result content retains its part boundary"
    );
    Ok(())
}

#[test]
fn messages_parse_request_rejects_unsigned_thinking_without_erasing_history()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "model": "claude",
        "messages": [{"role":"assistant","content":[
            {"type":"thinking","thinking":"weak-model scratchpad"},
            {"type":"text","text":"visible answer"}
        ]}]
    });
    let error = adapter.parse_request(body).err().ok_or_else(|| {
        crate::gateway::model::error::ModelError::invalid_request("unsigned history was accepted")
    })?;
    let crate::gateway::model::error::ModelError::Incompatible { report } = error else {
        return Err(crate::gateway::model::error::ModelError::invalid_request(
            "lost ingress report",
        ));
    };
    assert_eq!(
        report.issues[0].reason,
        bitrouter_ai::conversion::conversion_report::ConversionReason::ReasoningContinuityMissing
    );
    Ok(())
}

/// Malformed or unrepresentable document/image sources are refused rather than
/// misread as empty base64. Valid uploaded images inside tool results round-trip.
/// <https://platform.claude.com/docs/en/build-with-claude/pdf-support>
#[test]
fn messages_parse_request_refuses_unrepresentable_sources()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let text = serde_json::json!({"type":"text","media_type":"text/plain","data":"plain words"});
    let blocks = [
        serde_json::json!({"type":"document","source":{"type":"content","content":[{"type":"unknown","text":"chunk"}]}}),
        serde_json::json!({"type":"document","source":{"type":"file"}}),
        serde_json::json!({"type":"image","source":text}),
    ];
    for block in blocks {
        let body = serde_json::json!({
            "model": "claude",
            "max_tokens": 8,
            "messages": [{"role":"user","content":[block.clone()]}]
        });
        let Err(crate::gateway::model::error::ModelError::Incompatible { report }) =
            adapter.parse_request(body)
        else {
            return Err(crate::gateway::model::error::ModelError::invalid_request(
                format!("unrepresentable source was admitted: {block}"),
            ));
        };
        assert_eq!(
            report.issues[0].reason,
            bitrouter_ai::conversion::conversion_report::ConversionReason::InputContentUnrepresentable,
            "{block}"
        );
    }
    let image = serde_json::json!({"type":"image","source":{"type":"file","file_id":"file_011"}});
    let valid = adapter.parse_request(serde_json::json!({
        "model":"claude","max_tokens":8,"messages":[{"role":"user","content":[{
            "type":"tool_result","tool_use_id":"toolu_1","content":[image.clone()]
        }]}]
    }))?;
    assert_eq!(
        adapter.render_request(&valid)?["messages"][0]["content"][0]["content"][0],
        image
    );
    Ok(())
}

/// #454-1 — reasoning content is not dropped across any of the four protocols.
#[test]
fn regression_454_1_reasoning_survives_all_protocols() -> crate::gateway::model::error::Result<()> {
    for proto in all_protocols() {
        let adapter = adapter_for(proto.clone())?;
        let result = sample_result(); // has a Reasoning block
        let rendered = adapter
            .render_response(&result, &sample_prompt(), "r1")
            .unwrap();
        let parsed = adapter.parse_response(rendered).unwrap();
        assert!(
            parsed
                .content
                .iter()
                .any(|c| matches!(c, Content::Reasoning { .. })),
            "{proto:?}: reasoning content survived render→parse"
        );
    }
    Ok(())
}

/// #454-4 — role mapping is total: an unknown role is an error, never a silent
/// downgrade to `user`.
#[test]
fn regression_454_4_unknown_role_is_an_error() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    let body = serde_json::json!({
        "model": "m",
        "messages": [{ "role": "wizard", "content": "abracadabra" }],
    });
    let err = adapter.parse_request(body).unwrap_err();
    assert!(matches!(err, ModelError::InvalidRequest { .. }));
    assert!(err.to_string().contains("wizard"), "names the bad role");
    Ok(())
}

/// #454-5 — wire types omit absent values entirely; they never serialise a
/// JSON `null`. A result with no usage must not carry a `null` usage key.
#[test]
fn regression_454_5_no_null_on_the_wire() -> crate::gateway::model::error::Result<()> {
    let result = GenerateResult {
        content: vec![Content::Text {
            text: "hi".to_string(),
            provider_metadata: Default::default(),
        }],
        usage: None,
        finish_reason: None,
        response_id: None,
        stop_details: None,
        provider_metadata: Default::default(),
    };
    // Chat Completions: `usage` key is absent when there is no usage.
    let chat = adapter_for(ApiProtocol::ChatCompletions)?
        .render_response(&result, &sample_prompt(), "c1")
        .unwrap();
    assert!(
        chat.get("usage").is_none(),
        "absent usage omits the key, not null: {chat}"
    );
    // `content` is always a string (here "hi"), never null
    assert_eq!(chat["choices"][0]["message"]["content"], "hi");
    assert!(!chat["choices"][0]["message"]["content"].is_null());

    // an empty assistant reply still renders content as "" — never null
    let empty = GenerateResult {
        content: vec![],
        usage: None,
        finish_reason: None,
        response_id: None,
        stop_details: None,
        provider_metadata: Default::default(),
    };
    let chat_empty = adapter_for(ApiProtocol::ChatCompletions)?
        .render_response(&empty, &sample_prompt(), "c2")
        .unwrap();
    assert_eq!(chat_empty["choices"][0]["message"]["content"], "");
    assert!(!chat_empty["choices"][0]["message"]["content"].is_null());
    Ok(())
}

/// #454-3 — the Responses `input` accepts a plain string or a heterogeneous
/// item array (Codex multi-turn) without a hard 400.
#[test]
fn regression_454_3_responses_input_accepts_string_and_known_item_array()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let p1 = adapter.parse_request(serde_json::json!({"model":"gpt-5","input":"hello there"}))?;
    assert_eq!(p1.messages.len(), 1);
    assert_eq!(text_of(&p1.messages[0].content), "hello there");
    let known = serde_json::json!({"model":"gpt-5","input":[
        {"type":"message","role":"user","content":"do a thing"},
        {"type":"function_call","call_id":"c1","name":"do","arguments":"{}"},
        {"type":"function_call_output","call_id":"c1","output":"done"}
    ]});
    assert_eq!(adapter.parse_request(known.clone())?.messages.len(), 3);
    let mut unknown = known;
    let items = unknown["input"].as_array_mut().ok_or_else(|| {
        crate::gateway::model::error::ModelError::invalid_request("missing fixture input")
    })?;
    items.push(serde_json::json!({"type":"some_future_item","data":"secret"}));
    let error = adapter.parse_request(unknown).err().ok_or_else(|| {
        crate::gateway::model::error::ModelError::invalid_request("unclassified item was accepted")
    })?;
    assert!(matches!(
        error,
        crate::gateway::model::error::ModelError::Incompatible { .. }
    ));
    assert!(!format!("{error:?}").contains("secret"));
    Ok(())
}

/// #432 — `response.incomplete` and unknown forward-compatible events are not
/// mis-flagged as errors by the Responses stream decoder.
#[test]
fn regression_432_responses_incomplete_and_unknown_events_not_errors()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let mut decoder = adapter.stream_decoder();

    // an unknown event type is ignored, not an error
    let unknown = SseEvent {
        event: Some("response.some_new_event".to_string()),
        data: serde_json::json!({ "type": "response.some_new_event" }).to_string(),
    };
    assert!(
        decoder.decode(&unknown).is_ok(),
        "unknown event is not an error"
    );

    // `response.incomplete` is a clean terminal event — mapped to a
    // `ResponseCompleted` part with status "incomplete", never an
    // error.
    let incomplete = SseEvent {
        event: Some("response.incomplete".to_string()),
        data: serde_json::json!({
            "type": "response.incomplete",
            "response": { "id": "resp_inc", "status": "incomplete" }
        })
        .to_string(),
    };
    let parts = decoder
        .decode(&incomplete)
        .expect("incomplete is not an error");
    assert!(
        parts.is_empty(),
        "a successful terminal must be buffered until EOF validates the lifecycle"
    );
    let parts = decoder.finish().expect("validated EOF releases terminal");
    assert!(
        parts.iter().any(|p| matches!(
            p,
            StreamPart::ResponseCompleted { status, .. } if status == "incomplete"
        )),
        "response.incomplete → ResponseCompleted{{ status: incomplete }}"
    );
    Ok(())
}

#[test]
fn responses_stream_rejects_duplicate_or_post_terminal_events()
-> crate::gateway::model::error::Result<()> {
    let terminal = SseEvent {
        event: Some("response.completed".to_string()),
        data: serde_json::json!({
            "type": "response.completed",
            "response": {"id": "resp_terminal", "status": "completed", "output": []}
        })
        .to_string(),
    };
    for trailing in [
        terminal.clone(),
        SseEvent {
            event: Some("response.some_future_event".to_string()),
            data: serde_json::json!({"type": "response.some_future_event"}).to_string(),
        },
        SseEvent {
            event: None,
            data: "[DONE]".to_string(),
        },
        SseEvent {
            event: None,
            data: "malformed nonempty trailing data".to_string(),
        },
    ] {
        let mut decoder = adapter_for(ApiProtocol::Responses)?.stream_decoder();
        decoder.decode(&terminal).expect("first terminal is valid");
        let error = decoder
            .decode(&trailing)
            .expect_err("no event may follow a Responses terminal");
        assert!(error.to_string().contains("after its terminal"));
    }
    Ok(())
}

#[test]
fn responses_stream_rejects_header_body_type_mismatch() -> crate::gateway::model::error::Result<()>
{
    let mut decoder = adapter_for(ApiProtocol::Responses)?.stream_decoder();
    let error = decoder
        .decode(&SseEvent {
            event: Some("response.completed".to_string()),
            data: serde_json::json!({
                "type": "response.output_text.delta",
                "delta": "must not be accepted under another explicit event name"
            })
            .to_string(),
        })
        .expect_err("explicit SSE event name must agree with the JSON type");
    assert!(error.to_string().contains("event"));
    Ok(())
}

#[test]
fn responses_stream_created_identity_is_nonempty_unique_and_matches_terminal()
-> crate::gateway::model::error::Result<()> {
    let created = |id: &str| SseEvent {
        event: Some("response.created".to_string()),
        data: serde_json::json!({
            "type": "response.created",
            "response": {"id": id, "status": "in_progress"}
        })
        .to_string(),
    };
    let terminal = |id: &str| SseEvent {
        event: Some("response.completed".to_string()),
        data: serde_json::json!({
            "type": "response.completed",
            "response": {"id": id, "status": "completed", "output": []}
        })
        .to_string(),
    };

    let mut empty = adapter_for(ApiProtocol::Responses)?.stream_decoder();
    assert!(
        empty.decode(&created("")).is_err(),
        "an empty response.created id was accepted"
    );

    let mut duplicate = adapter_for(ApiProtocol::Responses)?.stream_decoder();
    duplicate
        .decode(&created("resp-one"))
        .expect("first created is valid");
    assert!(
        duplicate.decode(&created("resp-one")).is_err(),
        "a duplicate response.created event was accepted"
    );

    let mut mismatch = adapter_for(ApiProtocol::Responses)?.stream_decoder();
    mismatch
        .decode(&created("resp-created"))
        .expect("created is valid");
    let mismatch_error = mismatch
        .decode(&terminal("resp-terminal"))
        .expect_err("terminal id did not have to match response.created");
    let mismatch_text = mismatch_error.to_string();
    assert!(
        !mismatch_text.contains("resp-created") && !mismatch_text.contains("resp-terminal"),
        "native response ids leaked through the mismatch diagnostic: {mismatch_text}"
    );

    let mut terminal_only = adapter_for(ApiProtocol::Responses)?.stream_decoder();
    assert!(
        terminal_only
            .decode(&terminal("resp-terminal-only"))
            .expect("terminal-only streams stay compatible")
            .is_empty()
    );
    assert!(matches!(
        terminal_only.finish().expect("terminal-only EOF is valid").as_slice(),
        [StreamPart::ResponseCompleted { id, .. }] if id == "resp-terminal-only"
    ));
    Ok(())
}

#[test]
fn responses_stream_requires_matching_status_nonempty_id_and_terminal_before_eof()
-> crate::gateway::model::error::Result<()> {
    let cases = [
        serde_json::json!({
            "type": "response.completed",
            "response": {"id": "resp_bad", "status": "failed", "output": []}
        }),
        serde_json::json!({
            "type": "response.completed",
            "response": {"id": "resp_bad", "status": "incomplete", "output": []}
        }),
        serde_json::json!({
            "type": "response.incomplete",
            "response": {"id": "resp_bad", "status": "completed", "output": []}
        }),
        serde_json::json!({
            "type": "response.completed",
            "response": {"id": "", "status": "completed", "output": []}
        }),
        serde_json::json!({
            "type": "response.completed",
            "response": {"status": "completed", "output": []}
        }),
        serde_json::json!({
            "type": "response.completed",
            "response": {"id": "resp_bad", "status": "future_status", "output": []}
        }),
        serde_json::json!({
            "type": "response.incomplete",
            "response": {"id": "resp_bad", "output": []}
        }),
    ];
    for body in cases {
        let mut decoder = adapter_for(ApiProtocol::Responses)?.stream_decoder();
        let event = SseEvent {
            event: body["type"].as_str().map(str::to_owned),
            data: body.to_string(),
        };
        assert!(decoder.decode(&event).is_err(), "accepted {body}");
    }

    let mut decoder = adapter_for(ApiProtocol::Responses)?.stream_decoder();
    decoder
        .decode(&SseEvent {
            event: Some("response.output_text.delta".into()),
            data: serde_json::json!({
                "type": "response.output_text.delta",
                "delta": "unterminated"
            })
            .to_string(),
        })
        .expect("delta itself is valid");
    assert!(
        decoder.finish().is_err(),
        "EOF without terminal was accepted"
    );

    let mut decoder = adapter_for(ApiProtocol::Responses)?.stream_decoder();
    decoder
        .decode(&SseEvent {
            event: Some("response.some_future_event".into()),
            data: serde_json::json!({"type": "response.some_future_event"}).to_string(),
        })
        .expect("unknown event itself remains forward-compatible");
    assert!(
        decoder.finish().is_err(),
        "an unknown-only stream cannot turn EOF into success"
    );
    Ok(())
}

#[test]
fn responses_stream_failed_event_remains_a_typed_error() -> crate::gateway::model::error::Result<()>
{
    let mut decoder = adapter_for(ApiProtocol::Responses)?.stream_decoder();
    let error = decoder
        .decode(&SseEvent {
            event: Some("response.failed".into()),
            data: serde_json::json!({
                "type": "response.failed",
                "response": {
                    "id": "resp_failed",
                    "status": "failed",
                    "error": {"type": "server_error", "message": "provider failed"}
                }
            })
            .to_string(),
        })
        .expect_err("response.failed must not become a successful terminal part");
    assert!(matches!(
        error,
        ModelError::Provider {
            status: 502,
            ref message,
        } if message == "provider failed"
    ));
    Ok(())
}

/// #454-2 — the Responses streaming envelope is complete: every event carries a
/// `sequence_number`, `response.completed` carries the full `response` object,
/// and there is no `[DONE]` sentinel.
#[test]
fn regression_454_2_responses_stream_envelope() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let mut encoder = adapter.stream_encoder("resp_x", "gpt-5");
    let mut frames = Vec::new();
    frames.extend(
        encoder
            .encode(&StreamPart::TextDelta {
                text: "hi".to_string(),
            })
            .unwrap(),
    );
    frames.extend(
        encoder
            .encode(&StreamPart::Finish {
                reason: FinishReason::Stop,
            })
            .unwrap(),
    );
    frames.extend(encoder.finish().unwrap());

    // every event frame carries a sequence_number
    for frame in &frames {
        if let SseFrame::Event { data, .. } = frame {
            let json: serde_json::Value = serde_json::from_str(data).unwrap();
            assert!(
                json.get("sequence_number").is_some(),
                "every Responses event has sequence_number: {data}"
            );
        }
    }
    // a response.completed event exists and carries the response object
    let completed = frames.iter().find_map(|f| match f {
        SseFrame::Event { event, data } if event.as_deref() == Some("response.completed") => {
            Some(data.clone())
        }
        _ => None,
    });
    let completed = completed.expect("response.completed event present");
    let json: serde_json::Value = serde_json::from_str(&completed).unwrap();
    assert!(
        json["response"].is_object(),
        "completed carries response obj"
    );

    // no `[DONE]` sentinel anywhere
    assert!(
        !frames.iter().any(|f| matches!(
            f,
            SseFrame::Event { data, .. } if data.trim() == "[DONE]"
        )),
        "Responses must not emit [DONE]"
    );
    Ok(())
}

/// Codex-hang regression: the Responses stream must emit
/// `response.in_progress` after `response.created`, and the terminal
/// `response.completed` must carry the full `output` array (every
/// closed reasoning / message / tool item). Codex CLI reconstructs the
/// assistant turn from `response.completed.response.output` — an empty
/// array renders as a blank turn even though the deltas streamed fine.
#[test]
fn responses_stream_completed_carries_output_array() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let mut encoder = adapter.stream_encoder("resp_h", "gpt-5");
    let mut frames = Vec::new();
    frames.extend(
        encoder
            .encode(&StreamPart::ReasoningDelta {
                text: "think".to_string(),
                source_kind: None,
            })
            .unwrap(),
    );
    frames.extend(
        encoder
            .encode(&StreamPart::TextDelta {
                text: "answer".to_string(),
            })
            .unwrap(),
    );
    frames.extend(
        encoder
            .encode(&StreamPart::Finish {
                reason: FinishReason::Stop,
            })
            .unwrap(),
    );

    let event_names: Vec<&str> = frames
        .iter()
        .filter_map(|f| match f {
            SseFrame::Event { event, .. } => event.as_deref(),
            _ => None,
        })
        .collect();
    // created → in_progress preamble.
    assert_eq!(event_names.first(), Some(&"response.created"));
    assert_eq!(event_names.get(1), Some(&"response.in_progress"));
    // reasoning + message items each fully bracketed.
    assert!(event_names.contains(&"response.output_item.added"));
    assert!(event_names.contains(&"response.content_part.added"));
    assert!(event_names.contains(&"response.reasoning_text.delta"));
    assert!(event_names.contains(&"response.output_text.delta"));
    assert!(event_names.contains(&"response.output_item.done"));

    // response.completed carries both items in `output`.
    let completed = frames
        .iter()
        .find_map(|f| match f {
            SseFrame::Event { event, data } if event.as_deref() == Some("response.completed") => {
                Some(serde_json::from_str::<serde_json::Value>(data).unwrap())
            }
            _ => None,
        })
        .expect("response.completed present");
    let created_at = completed["response"]["created_at"]
        .as_u64()
        .expect("Responses must carry an integer Unix timestamp");
    assert!(created_at > 0);
    for frame in &frames[..2] {
        let SseFrame::Event { data, .. } = frame else {
            panic!("Responses preamble must use SSE event frames");
        };
        let event: serde_json::Value = serde_json::from_str(data).expect("valid Responses SSE");
        assert_eq!(event["response"]["created_at"], created_at);
    }
    let output = completed["response"]["output"]
        .as_array()
        .expect("output is an array");
    assert_eq!(output.len(), 2, "reasoning + message items: {output:?}");
    assert_eq!(output[0]["type"], "reasoning");
    assert_eq!(output[1]["type"], "message");
    assert_eq!(output[1]["content"][0]["text"], "answer");
    Ok(())
}

/// Codex tool-use regression: a `ToolCallDelta` stream produces a fully
/// bracketed `function_call` item — `output_item.added` →
/// `function_call_arguments.delta` → `function_call_arguments.done` →
/// `output_item.done` — and the item lands in `response.completed`'s
/// `output` array with its accumulated arguments.
#[test]
fn responses_stream_tool_call_lifecycle() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let mut encoder = adapter.stream_encoder("resp_t", "gpt-5");
    let mut frames = Vec::new();
    frames.extend(
        encoder
            .encode(&StreamPart::ToolCallDelta {
                id: "call_1".to_string(),
                name: Some("shell".to_string()),
                arguments: "{\"cmd\":".to_string(),
                provider_metadata: Default::default(),
            })
            .unwrap(),
    );
    frames.extend(
        encoder
            .encode(&StreamPart::ToolCallDelta {
                id: "call_1".to_string(),
                name: None,
                arguments: "\"ls\"}".to_string(),
                provider_metadata: Default::default(),
            })
            .unwrap(),
    );
    frames.extend(
        encoder
            .encode(&StreamPart::Finish {
                reason: FinishReason::ToolCalls,
            })
            .unwrap(),
    );

    let event_names: Vec<&str> = frames
        .iter()
        .filter_map(|f| match f {
            SseFrame::Event { event, .. } => event.as_deref(),
            _ => None,
        })
        .collect();
    assert!(event_names.contains(&"response.function_call_arguments.delta"));
    assert!(event_names.contains(&"response.function_call_arguments.done"));

    let completed = frames
        .iter()
        .find_map(|f| match f {
            SseFrame::Event { event, data } if event.as_deref() == Some("response.completed") => {
                Some(serde_json::from_str::<serde_json::Value>(data).unwrap())
            }
            _ => None,
        })
        .expect("response.completed present");
    let output = completed["response"]["output"]
        .as_array()
        .expect("output is an array");
    assert_eq!(output.len(), 1, "one function_call item: {output:?}");
    assert_eq!(output[0]["type"], "function_call");
    assert_eq!(output[0]["call_id"], "call_1");
    assert_eq!(output[0]["name"], "shell");
    assert_eq!(output[0]["arguments"], "{\"cmd\":\"ls\"}");
    Ok(())
}

/// Provider response ids are request-local continuation metadata. The public
/// Responses lifecycle always uses the gateway request id so a multi-round
/// server-tool stream cannot expose one provider round and settle another.
#[test]
fn responses_stream_keeps_gateway_id_across_native_lifecycle()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;

    // decode: response.completed → ResponseCompleted
    let mut decoder = adapter.stream_decoder();
    let event = SseEvent {
        event: Some("response.completed".to_string()),
        data: serde_json::json!({
            "type": "response.completed",
            "response": {
                "id": "resp_xyz",
                "status": "completed",
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "answer", "annotations": []}]
                }],
                "usage": { "input_tokens": 12, "output_tokens": 8 }
            }
        })
        .to_string(),
    };
    let mut parts = decoder.decode(&event).unwrap();
    assert!(
        parts.is_empty(),
        "success terminal is buffered for EOF validation"
    );
    parts.extend(decoder.finish().unwrap());
    match parts.first() {
        Some(StreamPart::ResponseCompleted {
            id,
            status,
            usage,
            response_output_commitment,
            ..
        }) => {
            assert_eq!(id, "resp_xyz");
            assert_eq!(status, "completed");
            assert_eq!(usage.as_ref().unwrap().prompt_tokens, 12);
            assert_eq!(usage.as_ref().unwrap().completion_tokens, 8);
            assert!(response_output_commitment.is_some());
        }
        other => panic!("expected ResponseCompleted, got {other:?}"),
    }

    let mut unsupported_decoder = adapter.stream_decoder();
    let unsupported_terminal = SseEvent {
        event: Some("response.completed".to_string()),
        data: serde_json::json!({
            "type": "response.completed",
            "response": {
                "id": "resp_unsupported",
                "status": "completed",
                "output": [{"type": "mcp_call", "id": "mcp-1"}]
            }
        })
        .to_string(),
    };
    assert!(
        unsupported_decoder
            .decode(&unsupported_terminal)
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        unsupported_decoder.finish().unwrap().as_slice(),
        [StreamPart::ResponseCompleted {
            finish_reason: Some(FinishReason::Stop),
            response_output_commitment: None,
            ..
        }]
    ));

    // Re-encode a native lifecycle whose provider id differs from the gateway
    // id. Every public frame must retain the gateway identity.
    let mut encoder = adapter.stream_encoder("gateway-request-id", "gpt-5");
    let mut frames = encoder
        .encode(&StreamPart::ResponseStarted {
            id: "resp_xyz".to_string(),
            source_protocol: ApiProtocol::Responses,
        })
        .unwrap();
    frames.extend(
        encoder
            .encode(&StreamPart::TextDelta {
                text: "answer".to_string(),
            })
            .unwrap(),
    );
    frames.extend(
        encoder
            .encode(&StreamPart::ResponseCompleted {
                id: "resp_xyz".to_string(),
                source_protocol: ApiProtocol::Responses,
                status: "completed".to_string(),
                usage: Some(Usage {
                    prompt_tokens: 12,
                    completion_tokens: 8,
                    reasoning_tokens: 0,
                    ..Default::default()
                }),
                incomplete_details: None,
                finish_reason: None,
                response_output_commitment: None,
            })
            .unwrap(),
    );
    let response_ids = frames
        .iter()
        .filter_map(|frame| match frame {
            SseFrame::Event { data, .. } => serde_json::from_str::<serde_json::Value>(data)
                .ok()
                .and_then(|event| event["response"]["id"].as_str().map(ToOwned::to_owned)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        response_ids, ["brc_Z2F0ZXdheS1yZXF1ZXN0LWlk"; 3],
        "created, in-progress, and completed must expose one continuation id"
    );
    let completed = frames.iter().find_map(|f| match f {
        SseFrame::Event { event, data } if event.as_deref() == Some("response.completed") => {
            Some(serde_json::from_str::<serde_json::Value>(data).unwrap())
        }
        _ => None,
    });
    let completed = completed.expect("response.completed event emitted");
    assert_eq!(completed["response"]["id"], "brc_Z2F0ZXdheS1yZXF1ZXN0LWlk");
    assert_eq!(completed["response"]["status"], "completed");
    assert_eq!(completed["response"]["usage"]["input_tokens"], 12);

    for status in ["incomplete", "failed"] {
        let mut encoder = adapter.stream_encoder(&format!("gateway-{status}"), "gpt-5");
        let provider_id = format!("provider-{status}");
        let mut frames = encoder
            .encode(&StreamPart::ResponseStarted {
                id: provider_id.clone(),
                source_protocol: ApiProtocol::Responses,
            })
            .unwrap();
        frames.extend(
            encoder
                .encode(&StreamPart::ResponseCompleted {
                    id: provider_id.clone(),
                    source_protocol: ApiProtocol::Responses,
                    status: status.to_string(),
                    incomplete_details: None,
                    usage: None,
                    finish_reason: None,
                    response_output_commitment: None,
                })
                .unwrap(),
        );
        let response_ids = frames
            .iter()
            .filter_map(|frame| match frame {
                SseFrame::Event { data, .. } => serde_json::from_str::<serde_json::Value>(data)
                    .ok()
                    .and_then(|event| event["response"]["id"].as_str().map(ToOwned::to_owned)),
                _ => None,
            })
            .collect::<Vec<_>>();
        let public_id =
            bitrouter_ai::conversion::protocol::responses::encode_gateway_continuation_id(
                &format!("gateway-{status}"),
            )
            .unwrap();
        assert_eq!(response_ids, vec![public_id; 3], "status={status}");
        assert!(frames.iter().any(|frame| matches!(
            frame,
            SseFrame::Event { event, .. }
                if event.as_deref() == Some(if status == "incomplete" {
                    "response.incomplete"
                } else {
                    "response.failed"
                })
        )));
    }

    let mut encoder = adapter.stream_encoder("gateway-error", "gpt-5");
    let mut failed = encoder
        .encode(&StreamPart::ResponseStarted {
            id: "provider-error".to_string(),
            source_protocol: ApiProtocol::Responses,
        })
        .unwrap();
    failed.extend(encoder.encode_error("provider failed"));
    let failed_ids = failed
        .iter()
        .filter_map(|frame| match frame {
            SseFrame::Event { data, .. } => serde_json::from_str::<serde_json::Value>(data)
                .ok()
                .and_then(|event| event["response"]["id"].as_str().map(ToOwned::to_owned)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(failed_ids, ["brc_Z2F0ZXdheS1lcnJvcg"; 3]);
    assert!(failed.iter().any(|frame| matches!(
        frame,
        SseFrame::Event { event, .. } if event.as_deref() == Some("response.failed")
    )));
    Ok(())
}

#[test]
fn responses_stream_keeps_one_gateway_id_across_provider_rounds()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let mut encoder = adapter.stream_encoder("gateway-multi-round", "gpt-5");
    let mut frames = encoder
        .encode(&StreamPart::ResponseStarted {
            id: "provider-before-tool".to_string(),
            source_protocol: ApiProtocol::Responses,
        })
        .unwrap();
    frames.extend(
        encoder
            .encode(&StreamPart::TextDelta {
                text: "checking".to_string(),
            })
            .unwrap(),
    );
    frames.extend(
        encoder
            .encode(&StreamPart::ResponseStarted {
                id: "provider-after-tool".to_string(),
                source_protocol: ApiProtocol::Responses,
            })
            .unwrap(),
    );
    frames.extend(
        encoder
            .encode(&StreamPart::Finish {
                reason: FinishReason::Stop,
            })
            .unwrap(),
    );

    let response_ids = frames
        .iter()
        .filter_map(|frame| match frame {
            SseFrame::Event { data, .. } => serde_json::from_str::<serde_json::Value>(data)
                .ok()
                .and_then(|event| event["response"]["id"].as_str().map(ToOwned::to_owned)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(response_ids, ["brc_Z2F0ZXdheS1tdWx0aS1yb3VuZA"; 3]);
    Ok(())
}

#[test]
fn responses_gateway_continuation_codec_is_canonical_and_bounded() {
    let encoded = bitrouter_ai::conversion::protocol::responses::encode_gateway_continuation_id(
        "request-123",
    )
    .unwrap();
    assert_eq!(encoded, "brc_cmVxdWVzdC0xMjM");
    assert_eq!(
        bitrouter_ai::conversion::protocol::responses::decode_gateway_continuation_id(&encoded)
            .unwrap(),
        Some("request-123".to_string())
    );
    assert_eq!(
        bitrouter_ai::conversion::protocol::responses::decode_gateway_continuation_id(
            "provider-native-arbitrary"
        )
        .unwrap(),
        None
    );
    for malformed in ["brc_", "brc_!!!", "brc_YQ==", "brc_AQ"] {
        assert!(
            bitrouter_ai::conversion::protocol::responses::decode_gateway_continuation_id(
                malformed
            )
            .is_err(),
            "accepted {malformed}"
        );
    }
    assert!(
        bitrouter_ai::conversion::protocol::responses::encode_gateway_continuation_id(
            &"x".repeat(128)
        )
        .is_ok()
    );
    assert!(
        bitrouter_ai::conversion::protocol::responses::encode_gateway_continuation_id(
            &"x".repeat(129)
        )
        .is_err()
    );
    assert!(
        bitrouter_ai::conversion::protocol::responses::encode_gateway_continuation_id(
            "contains\ncontrol"
        )
        .is_err()
    );
}

#[test]
fn responses_stream_uses_gateway_id_without_native_start()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let mut encoder = adapter.stream_encoder("gateway-fallback", "gpt-5");
    let frames = encoder
        .encode(&StreamPart::ResponseCompleted {
            id: "provider-terminal-only".to_string(),
            source_protocol: ApiProtocol::Responses,
            status: "completed".to_string(),
            incomplete_details: None,
            usage: None,
            finish_reason: None,
            response_output_commitment: None,
        })
        .unwrap();
    let response_ids = frames
        .iter()
        .filter_map(|frame| match frame {
            SseFrame::Event { data, .. } => serde_json::from_str::<serde_json::Value>(data)
                .ok()
                .and_then(|event| event["response"]["id"].as_str().map(ToOwned::to_owned)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let public_id = bitrouter_ai::conversion::protocol::responses::encode_gateway_continuation_id(
        "gateway-fallback",
    )
    .unwrap();
    assert_eq!(response_ids, [public_id.as_str(); 3]);
    Ok(())
}

#[test]
fn responses_created_surfaces_native_response_started() -> crate::gateway::model::error::Result<()>
{
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let mut decoder = adapter.stream_decoder();
    let parts = decoder
        .decode(&SseEvent {
            event: Some("response.created".to_string()),
            data: serde_json::json!({
                "type": "response.created",
                "response": {"id": "provider-native", "status": "in_progress"}
            })
            .to_string(),
        })
        .unwrap();
    assert_eq!(
        parts,
        [StreamPart::ResponseStarted {
            id: "provider-native".to_string(),
            source_protocol: ApiProtocol::Responses,
        }]
    );
    Ok(())
}

#[test]
fn responses_stream_uses_gateway_id_for_chat_upstream() -> crate::gateway::model::error::Result<()>
{
    let mut chat_decoder = adapter_for(ApiProtocol::ChatCompletions)?.stream_decoder();
    let chat_parts = chat_decoder
        .decode(&SseEvent {
            event: None,
            data: serde_json::json!({
                "id": "chatcmpl-provider",
                "choices": [{"index": 0, "delta": {"content": "answer"}}]
            })
            .to_string(),
        })
        .unwrap();
    assert!(
        chat_parts
            .iter()
            .any(|part| matches!(part, StreamPart::ResponseStarted { .. }))
    );

    let mut encoder =
        adapter_for(ApiProtocol::Responses)?.stream_encoder("gateway-cross-protocol", "gpt-5");
    let mut frames = Vec::new();
    for part in chat_parts {
        frames.extend(encoder.encode(&part).unwrap());
    }
    frames.extend(
        encoder
            .encode(&StreamPart::Finish {
                reason: FinishReason::Stop,
            })
            .unwrap(),
    );
    let response_ids = frames
        .iter()
        .filter_map(|frame| match frame {
            SseFrame::Event { data, .. } => serde_json::from_str::<serde_json::Value>(data)
                .ok()
                .and_then(|event| event["response"]["id"].as_str().map(ToOwned::to_owned)),
            _ => None,
        })
        .collect::<Vec<_>>();
    let public_id = bitrouter_ai::conversion::protocol::responses::encode_gateway_continuation_id(
        "gateway-cross-protocol",
    )
    .unwrap();
    assert_eq!(response_ids, [public_id.as_str(); 3]);
    Ok(())
}

/// Upstreams that omit the SSE `event:` line (OpenRouter, vanilla OpenAI
/// fronted via some gateways) cause the SSE parser to default the event
/// name to `"message"`. The Responses decoder must trust the body `type`
/// field in that case instead of treating `"message"` as the event name —
/// otherwise every delta/lifecycle frame is silently dropped as "unknown".
#[test]
fn responses_stream_decoder_prefers_body_type_over_default_message_event()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let mut decoder = adapter.stream_decoder();

    let event = SseEvent {
        // SSE default event name when the upstream omits `event:`.
        event: Some("message".to_string()),
        data: serde_json::json!({
            "type": "response.output_text.delta",
            "delta": "pong",
        })
        .to_string(),
    };
    let parts = decoder
        .decode(&event)
        .expect("decoder must not error on default-named events");
    assert!(
        matches!(
            parts.first(),
            Some(StreamPart::TextDelta { text }) if text == "pong"
        ),
        "body `type` must win over the SSE default `message` event name; got {parts:?}"
    );
    Ok(())
}

/// #434 — Responses function-call stream items map `item_id` back to the
/// canonical `call_id`, and the `.done` event does not duplicate the arguments.
#[test]
fn regression_434_responses_tool_stream_id_mapping() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let mut decoder = adapter.stream_decoder();

    // output_item.added introduces the function call (item id ≠ call id)
    let added = SseEvent {
        event: Some("response.output_item.added".to_string()),
        data: serde_json::json!({
            "type": "response.output_item.added",
            "item": { "type": "function_call", "id": "item_42", "call_id": "call_abc", "name": "calc" },
        })
        .to_string(),
    };
    let p = decoder.decode(&added).unwrap();
    assert!(matches!(
        p.first(),
        Some(StreamPart::ToolCallDelta { id, .. }) if id == "call_abc"
    ));

    // arguments.delta references the item id; the decoder maps it to call_abc
    let delta = SseEvent {
        event: Some("response.function_call_arguments.delta".to_string()),
        data: serde_json::json!({
            "type": "response.function_call_arguments.delta",
            "item_id": "item_42",
            "delta": "{\"x\":1}",
        })
        .to_string(),
    };
    let p = decoder.decode(&delta).unwrap();
    match p.first() {
        Some(StreamPart::ToolCallDelta { id, arguments, .. }) => {
            assert_eq!(id, "call_abc", "item_id mapped back to call_id");
            assert_eq!(arguments, "{\"x\":1}");
        }
        other => panic!("expected ToolCallDelta, got {other:?}"),
    }

    // the `.done` event must NOT re-emit the arguments (would duplicate)
    let done = SseEvent {
        event: Some("response.function_call_arguments.done".to_string()),
        data: serde_json::json!({
            "type": "response.function_call_arguments.done",
            "item_id": "item_42",
            "arguments": "{\"x\":1}",
        })
        .to_string(),
    };
    let p = decoder.decode(&done).unwrap();
    assert!(
        matches!(
            p.as_slice(),
            [StreamPart::ToolCallEnd { id, boundary: bitrouter_ai::types::ToolCallBoundary::Arguments }]
                if id == "call_abc"
        ),
        ".done must carry a boundary without duplicating arguments"
    );
    Ok(())
}

/// #422 — Anthropic inbound `ping` events are ignored, never treated as errors
/// or content. (The outbound keepalive itself is covered in `stream` tests.)
#[test]
fn regression_422_messages_ping_events_ignored() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let mut decoder = adapter.stream_decoder();
    let ping = SseEvent {
        event: Some("ping".to_string()),
        data: serde_json::json!({ "type": "ping" }).to_string(),
    };
    let parts = decoder.decode(&ping).expect("ping is not an error");
    assert!(parts.is_empty(), "ping yields no canonical parts");
    Ok(())
}

/// #429 — gpt-5.x style models routed through the Responses protocol round-trip
/// correctly; the Anthropic outbound stream frames are well-formed events.
#[test]
fn regression_429_responses_routing_and_messages_frames() -> crate::gateway::model::error::Result<()>
{
    // a gpt-5 prompt rendered for the Responses protocol
    let responses = adapter_for(ApiProtocol::Responses)?;
    let mut prompt = sample_prompt();
    prompt.model = "gpt-5.1".to_string();
    let req = responses.render_request(&prompt).unwrap();
    assert_eq!(req["model"], "gpt-5.1");
    assert!(req["input"].is_array(), "Responses uses an `input` array");

    // Messages outbound stream frames are named SSE events
    let anthropic = adapter_for(ApiProtocol::Messages)?;
    let mut enc = anthropic.stream_encoder("m1", "claude");
    let frames = enc
        .encode(&StreamPart::TextDelta {
            text: "x".to_string(),
        })
        .unwrap();
    assert!(
        frames
            .iter()
            .all(|f| matches!(f, SseFrame::Event { event: Some(_), .. })),
        "Anthropic frames are named events"
    );
    Ok(())
}

/// #454 family — usage with explicit zero is `0` on the wire, not `null`; a
/// completed-with-usage stream carries a numeric usage chunk.
#[test]
fn regression_454_5_usage_zero_is_numeric_not_null() -> crate::gateway::model::error::Result<()> {
    let result = GenerateResult {
        content: vec![Content::Text {
            text: "hi".to_string(),
            provider_metadata: Default::default(),
        }],
        usage: Some(Usage {
            prompt_tokens: 0,
            completion_tokens: 0,
            reasoning_tokens: 0,
            ..Default::default()
        }),
        finish_reason: Some(FinishReason::Stop),
        response_id: None,
        stop_details: None,
        provider_metadata: Default::default(),
    };
    let chat = adapter_for(ApiProtocol::ChatCompletions)?
        .render_response(&result, &sample_prompt(), "c1")
        .unwrap();
    assert_eq!(chat["usage"]["prompt_tokens"], 0);
    assert!(chat["usage"]["prompt_tokens"].is_number());
    assert!(!chat["usage"]["total_tokens"].is_null());
    Ok(())
}

// ===== multimodal (file) content =====

const IMG_B64: &str = "iVBORw0KGgoAAAANSUhEUg==";

/// A canonical prompt whose single user message is one image file part.
fn image_file_prompt() -> Prompt {
    Prompt {
        model: "test-model".to_string(),
        system: None,
        system_provider_metadata: Default::default(),
        messages: vec![Message {
            prefix: None,
            role: Role::User,
            content: vec![Content::File {
                media_type: "image/png".to_string(),
                data: DataContent::Base64 {
                    data: IMG_B64.to_string(),
                },
                filename: None,
                provider_metadata: Default::default(),
            }],
        }],
        tools: vec![],
        params: GenerationParams {
            max_tokens: Some(256),
            ..Default::default()
        },
        response_format: None,
        tool_choice: None,
        stream: false,
    }
}

/// The first file part `(media_type, data)` in a parsed prompt.
fn first_file(prompt: &Prompt) -> (&str, &DataContent) {
    prompt
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|c| match c {
            Content::File {
                media_type, data, ..
            } => Some((media_type.as_str(), data)),
            _ => None,
        })
        .expect("prompt should carry a file part")
}

#[test]
fn image_parses_to_file_in_every_protocol() -> crate::gateway::model::error::Result<()> {
    let base64 = DataContent::Base64 {
        data: IMG_B64.to_string(),
    };
    let cases = [
        (
            ApiProtocol::ChatCompletions,
            serde_json::json!({
                "model": "m",
                "messages": [{ "role": "user", "content": [
                    { "type": "image_url", "image_url": { "url": format!("data:image/png;base64,{IMG_B64}") } }
                ]}]
            }),
        ),
        (
            ApiProtocol::Messages,
            serde_json::json!({
                "model": "m", "max_tokens": 16,
                "messages": [{ "role": "user", "content": [
                    { "type": "image", "source": { "type": "base64", "media_type": "image/png", "data": IMG_B64 } }
                ]}]
            }),
        ),
        (
            ApiProtocol::Responses,
            serde_json::json!({
                "model": "m",
                "input": [{ "type": "message", "role": "user", "content": [
                    { "type": "input_image", "image_url": format!("data:image/png;base64,{IMG_B64}") }
                ]}]
            }),
        ),
    ];
    for (protocol, body) in cases {
        let prompt = adapter_for(protocol.clone())?
            .parse_request(body)
            .unwrap_or_else(|e| panic!("{protocol:?} parse failed: {e:?}"));
        let (media_type, data) = first_file(&prompt);
        assert_eq!(media_type, "image/png", "{protocol:?} media type");
        assert_eq!(data, &base64, "{protocol:?} image data");
        assert!(
            required_capabilities(&prompt).contains(&Capability::ImageInput),
            "{protocol:?} must require image_input"
        );
    }
    Ok(())
}

#[test]
fn image_file_survives_cross_protocol_round_trip() -> crate::gateway::model::error::Result<()> {
    // The 4x4 guarantee: a canonical image renders to each protocol's native
    // shape and parses back to the same canonical file part.
    let base64 = DataContent::Base64 {
        data: IMG_B64.to_string(),
    };
    for protocol in all_protocols() {
        let adapter = adapter_for(protocol.clone())?;
        let rendered = adapter.render_request(&image_file_prompt()).unwrap();
        let reparsed = adapter.parse_request(rendered).unwrap_or_else(|e| {
            panic!("{protocol:?} could not re-parse its rendered image: {e:?}")
        });
        let (media_type, data) = first_file(&reparsed);
        assert_eq!(media_type, "image/png", "{protocol:?} lost media type");
        assert_eq!(data, &base64, "{protocol:?} lost image data");
    }
    Ok(())
}

#[test]
fn image_file_renders_to_chat_image_url() -> crate::gateway::model::error::Result<()> {
    let req = adapter_for(ApiProtocol::ChatCompletions)?
        .render_request(&image_file_prompt())
        .unwrap();
    let part = &req["messages"][0]["content"][0];
    assert_eq!(part["type"], "image_url");
    assert_eq!(
        part["image_url"]["url"],
        format!("data:image/png;base64,{IMG_B64}")
    );
    Ok(())
}

#[test]
fn image_file_renders_to_messages_image_block() -> crate::gateway::model::error::Result<()> {
    let req = adapter_for(ApiProtocol::Messages)?
        .render_request(&image_file_prompt())
        .unwrap();
    let block = &req["messages"][0]["content"][0];
    assert_eq!(block["type"], "image");
    assert_eq!(block["source"]["type"], "base64");
    assert_eq!(block["source"]["media_type"], "image/png");
    assert_eq!(block["source"]["data"], IMG_B64);
    Ok(())
}

#[test]
fn audio_round_trips_through_chat_completions() -> crate::gateway::model::error::Result<()> {
    let body = serde_json::json!({
        "model": "m",
        "messages": [{ "role": "user", "content": [
            { "type": "input_audio", "input_audio": { "data": IMG_B64, "format": "mp3" } }
        ]}]
    });
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    let prompt = adapter.parse_request(body).unwrap();
    let (media_type, _) = first_file(&prompt);
    assert_eq!(media_type, "audio/mp3");
    assert!(required_capabilities(&prompt).contains(&Capability::AudioInput));
    let req = adapter.render_request(&prompt).unwrap();
    let part = &req["messages"][0]["content"][0];
    assert_eq!(part["type"], "input_audio");
    assert_eq!(part["input_audio"]["format"], "mp3");
    assert_eq!(part["input_audio"]["data"], IMG_B64);
    Ok(())
}

#[test]
fn pdf_file_renders_to_messages_document_block() -> crate::gateway::model::error::Result<()> {
    let mut prompt = image_file_prompt();
    prompt.messages = vec![Message {
        prefix: None,
        role: Role::User,
        content: vec![Content::File {
            media_type: "application/pdf".to_string(),
            data: DataContent::Base64 {
                data: IMG_B64.to_string(),
            },
            filename: Some("doc.pdf".to_string()),
            provider_metadata: Default::default(),
        }],
    }];
    assert!(required_capabilities(&prompt).contains(&Capability::FileInput));
    let req = adapter_for(ApiProtocol::Messages)?.render_request(&prompt)?;
    let block = &req["messages"][0]["content"][0];
    assert_eq!(block["type"], "document");
    assert_eq!(block["title"], "doc.pdf");
    assert_eq!(block["source"]["media_type"], "application/pdf");
    assert_eq!(block["source"]["data"], IMG_B64);
    if let Content::File { filename, .. } = &mut prompt.messages[0].content[0] {
        *filename = None;
    }
    let req = adapter_for(ApiProtocol::Messages)?.render_request(&prompt)?;
    assert!(req["messages"][0]["content"][0].get("title").is_none());
    Ok(())
}

fn file_prompt(media_type: &str, data: DataContent, filename: Option<&str>) -> Prompt {
    let mut prompt = image_file_prompt();
    prompt.messages = vec![Message {
        prefix: None,
        role: Role::User,
        content: vec![Content::File {
            media_type: media_type.to_string(),
            data,
            filename: filename.map(str::to_string),
            provider_metadata: Default::default(),
        }],
    }];
    prompt
}

fn url_pdf_prompt() -> Prompt {
    file_prompt(
        "application/pdf",
        DataContent::Url {
            url: "https://example.invalid/doc.pdf".to_string(),
        },
        None,
    )
}

/// Responses carries a URL file as `file_url`, not inside `file_data`.
/// <https://developers.openai.com/api/docs/guides/file-inputs>
#[test]
fn url_file_renders_to_responses_file_url() -> crate::gateway::model::error::Result<()> {
    let req = adapter_for(ApiProtocol::Responses)?.render_request(&url_pdf_prompt())?;
    let part = &req["input"][0]["content"][0];
    assert_eq!(part["type"], "input_file");
    assert_eq!(part["file_url"], "https://example.invalid/doc.pdf");
    assert!(part.get("file_data").is_none(), "{part}");
    Ok(())
}

/// Chat Completions file parts have no URL form, so a URL file is refused.
/// <https://developers.openai.com/api/docs/guides/file-inputs?api-mode=chat>
#[test]
fn url_file_is_refused_for_chat_completions() -> crate::gateway::model::error::Result<()> {
    let report = request_projection_report(ApiProtocol::ChatCompletions, &url_pdf_prompt())?;
    assert_eq!(
        report.issues[0].reason,
        bitrouter_ai::conversion::conversion_report::ConversionReason::InputContentUnrepresentable
    );
    Ok(())
}

/// A Messages URL document carries no media type; Messages URL documents are PDFs.
/// <https://platform.claude.com/docs/en/build-with-claude/pdf-support>
#[test]
fn messages_url_document_parses_as_pdf() -> crate::gateway::model::error::Result<()> {
    let body = serde_json::json!({
        "model": "claude",
        "max_tokens": 8,
        "messages": [{"role":"user","content":[{
            "type":"document",
            "source":{"type":"url","url":"https://example.invalid/doc.pdf"}
        }]}]
    });
    let prompt = adapter_for(ApiProtocol::Messages)?.parse_request(body)?;
    let (media_type, data) = first_file(&prompt);
    assert_eq!(media_type, "application/pdf");
    assert_eq!(
        data,
        &DataContent::Url {
            url: "https://example.invalid/doc.pdf".to_string()
        }
    );
    Ok(())
}

/// A Chat `file` part naming both `file_id` and `file_data` is refused rather
/// than silently dropping the reference.
#[test]
fn chat_file_with_id_and_data_is_refused() -> crate::gateway::model::error::Result<()> {
    let body = serde_json::json!({
        "model": "m",
        "messages": [{"role":"user","content":[{"type":"file","file":{
            "file_id":"file-abc",
            "file_data":format!("data:application/pdf;base64,{IMG_B64}")
        }}]}]
    });
    let Err(ModelError::Incompatible { report }) =
        adapter_for(ApiProtocol::ChatCompletions)?.parse_request(body)
    else {
        return Err(ModelError::invalid_request(
            "conflicting file payload was admitted",
        ));
    };
    assert_eq!(
        report.issues[0].reason,
        bitrouter_ai::conversion::conversion_report::ConversionReason::UnclassifiedInputContent
    );
    Ok(())
}

/// A Messages `text` source becomes an inline `text/plain` file and renders
/// back to Messages as a `text` source, since Messages base64 sources carry only
/// PDF.
/// <https://platform.claude.com/docs/en/build-with-claude/citations>
#[test]
fn messages_text_document_round_trips() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let prompt = adapter.parse_request(serde_json::json!({
        "model": "claude",
        "max_tokens": 8,
        "messages": [{"role":"user","content":[{
            "type":"document",
            "source":{"type":"text","media_type":"text/plain","data":"plain words"}
        }]}]
    }))?;
    let (media_type, data) = first_file(&prompt);
    assert_eq!(media_type, "text/plain");
    assert_eq!(
        data,
        &DataContent::Base64 {
            data: "cGxhaW4gd29yZHM=".to_string()
        }
    );
    let block = &adapter.render_request(&prompt)?["messages"][0]["content"][0];
    assert_eq!(
        block["source"],
        serde_json::json!({"type":"text","media_type":"text/plain","data":"plain words"})
    );
    Ok(())
}

/// Plain text that is not UTF-8 has no Messages `text` source rendering.
#[test]
fn non_utf8_text_file_is_refused_for_messages() -> crate::gateway::model::error::Result<()> {
    let prompt = file_prompt(
        "text/plain",
        DataContent::Base64 {
            data: "//4=".to_string(),
        },
        None,
    );
    let report = request_projection_report(ApiProtocol::Messages, &prompt)?;
    assert_eq!(
        report.issues[0].reason,
        bitrouter_ai::conversion::conversion_report::ConversionReason::InputContentUnrepresentable
    );
    Ok(())
}

/// An inbound Responses `file_url` carries no media type: it is inferred from
/// the filename, then the URL path, and is otherwise unknown.
/// <https://developers.openai.com/api/docs/guides/file-inputs>
#[test]
fn responses_file_url_infers_media_type() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    for (part, expected) in [
        (
            serde_json::json!({"type":"input_file","file_url":"https://example.invalid/f","filename":"report.pdf"}),
            "application/pdf",
        ),
        (
            serde_json::json!({"type":"input_file","file_url":"https://example.invalid/t.csv?sig=1"}),
            "text/csv",
        ),
        (
            serde_json::json!({"type":"input_file","file_url":"https://example.invalid/blob"}),
            "application/octet-stream",
        ),
    ] {
        let prompt = adapter.parse_request(serde_json::json!({
            "model": "m",
            "input": [{"role":"user","content":[part.clone()]}]
        }))?;
        let (media_type, data) = first_file(&prompt);
        assert_eq!(media_type, expected, "{part}");
        assert_eq!(
            data,
            &DataContent::Url {
                url: part["file_url"].as_str().unwrap_or_default().to_string()
            }
        );
    }
    Ok(())
}

/// A Responses `input_file` naming more than one payload is refused rather than
/// silently keeping one.
#[test]
fn responses_file_with_two_payloads_is_refused() -> crate::gateway::model::error::Result<()> {
    let body = serde_json::json!({
        "model": "m",
        "input": [{"role":"user","content":[{
            "type":"input_file",
            "file_url":"https://example.invalid/doc.pdf",
            "file_data":format!("data:application/pdf;base64,{IMG_B64}")
        }]}]
    });
    let Err(ModelError::Incompatible { report }) =
        adapter_for(ApiProtocol::Responses)?.parse_request(body)
    else {
        return Err(ModelError::invalid_request(
            "conflicting file payload was admitted",
        ));
    };
    assert_eq!(
        report.issues[0].reason,
        bitrouter_ai::conversion::conversion_report::ConversionReason::UnclassifiedInputContent
    );
    Ok(())
}

/// Messages URL documents are PDFs, so a URL file of another or unknown type is
/// refused; only a Responses target accepts an untyped URL file.
#[test]
fn non_pdf_url_file_is_refused_for_messages() -> crate::gateway::model::error::Result<()> {
    for media_type in ["application/octet-stream", "text/csv"] {
        let prompt = file_prompt(
            media_type,
            DataContent::Url {
                url: "https://example.invalid/blob".to_string(),
            },
            None,
        );
        let report = request_projection_report(ApiProtocol::Messages, &prompt)?;
        assert_eq!(
            report.issues[0].reason,
            bitrouter_ai::conversion::conversion_report::ConversionReason::InputContentUnrepresentable,
            "{media_type}"
        );
        adapter_for(ApiProtocol::Responses)?.render_request(&prompt)?;
    }
    Ok(())
}

/// A Messages document `title` is the canonical filename, in both directions.
/// `context` stays refused.
/// <https://platform.claude.com/docs/en/build-with-claude/citations>
#[test]
fn messages_document_title_maps_to_filename() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let document = serde_json::json!({
        "type":"document",
        "title":"report.pdf",
        "source":{"type":"url","url":"https://example.invalid/doc.pdf"}
    });
    let prompt = adapter.parse_request(serde_json::json!({
        "model": "claude",
        "max_tokens": 8,
        "messages": [{"role":"user","content":[document.clone()]}]
    }))?;
    let filename = prompt.messages[0].content.iter().find_map(|c| match c {
        Content::File { filename, .. } => filename.clone(),
        _ => None,
    });
    assert_eq!(filename.as_deref(), Some("report.pdf"));
    assert_eq!(
        adapter.render_request(&prompt)?["messages"][0]["content"][0],
        document
    );
    let mut with_context = document;
    with_context["context"] = serde_json::json!("background");
    let native = adapter.parse_request(serde_json::json!({
        "model":"claude","max_tokens":8,"messages":[{"role":"user","content":[with_context.clone()]}]
    }))?;
    assert_eq!(
        adapter.render_request(&native)?["messages"][0]["content"][0],
        with_context
    );
    assert!(
        adapter_for(ApiProtocol::Responses)?
            .render_request(&native)
            .is_err()
    );
    Ok(())
}

fn provider_file(id: &str) -> DataContent {
    DataContent::ProviderFile { id: id.to_string() }
}

/// A Chat `file_id` is a provider file reference; it renders as `file_id` on
/// Chat and Responses targets and keeps its filename.
/// <https://developers.openai.com/api/docs/guides/file-inputs?api-mode=chat>
#[test]
fn chat_file_id_round_trips_across_openai_protocols() -> crate::gateway::model::error::Result<()> {
    let prompt = adapter_for(ApiProtocol::ChatCompletions)?.parse_request(serde_json::json!({
        "model": "m",
        "messages": [{"role":"user","content":[{"type":"file","file":{
            "file_id":"file-abc", "filename":"report.pdf"
        }}]}]
    }))?;
    let (media_type, data) = first_file(&prompt);
    assert_eq!(media_type, "application/octet-stream");
    assert_eq!(data, &provider_file("file-abc"));

    let chat = adapter_for(ApiProtocol::ChatCompletions)?.render_request(&prompt)?;
    assert_eq!(
        chat["messages"][0]["content"][0],
        serde_json::json!({"type":"file","file":{"file_id":"file-abc","filename":"report.pdf"}})
    );
    let responses = adapter_for(ApiProtocol::Responses)?.render_request(&prompt)?;
    assert_eq!(
        responses["input"][0]["content"][0],
        serde_json::json!({"type":"input_file","file_id":"file-abc","filename":"report.pdf"})
    );
    Ok(())
}

/// A Responses `input_image.file_id` stays an image reference: Responses
/// renders it back, and Chat, whose images have no `file_id`, refuses it.
#[test]
fn responses_image_file_id_round_trips() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let prompt = adapter.parse_request(serde_json::json!({
        "model": "m",
        "input": [{"role":"user","content":[{"type":"input_image","file_id":"file-img"}]}]
    }))?;
    let (media_type, data) = first_file(&prompt);
    assert_eq!(media_type, "image/*");
    assert_eq!(data, &provider_file("file-img"));
    assert_eq!(
        adapter.render_request(&prompt)?["input"][0]["content"][0],
        serde_json::json!({"type":"input_image","file_id":"file-img"})
    );
    let report = request_projection_report(ApiProtocol::ChatCompletions, &prompt)?;
    assert_eq!(
        report.issues[0].reason,
        bitrouter_ai::conversion::conversion_report::ConversionReason::InputContentUnrepresentable
    );
    Ok(())
}

/// A Responses `input_image` naming both `file_id` and `image_url` is refused.
#[test]
fn responses_image_with_two_payloads_is_refused() -> crate::gateway::model::error::Result<()> {
    let body = serde_json::json!({
        "model": "m",
        "input": [{"role":"user","content":[{
            "type":"input_image",
            "file_id":"file-img",
            "image_url":"https://example.invalid/a.png"
        }]}]
    });
    let Err(ModelError::Incompatible { report }) =
        adapter_for(ApiProtocol::Responses)?.parse_request(body)
    else {
        return Err(ModelError::invalid_request(
            "conflicting image payload was admitted",
        ));
    };
    assert_eq!(
        report.issues[0].reason,
        bitrouter_ai::conversion::conversion_report::ConversionReason::UnclassifiedInputContent
    );
    Ok(())
}

/// A Messages `file` source is a Files API reference; documents keep their
/// `title`, and images stay image blocks.
/// <https://platform.claude.com/docs/en/build-with-claude/files>
#[test]
fn messages_file_source_round_trips() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let blocks = vec![
        serde_json::json!({
            "type":"document",
            "title":"report.pdf",
            "source":{"type":"file","file_id":"file_011"}
        }),
        serde_json::json!({"type":"image","source":{"type":"file","file_id":"file_012"}}),
    ];
    let prompt = adapter.parse_request(serde_json::json!({
        "model": "claude",
        "max_tokens": 8,
        "messages": [{"role":"user","content":blocks.clone()}]
    }))?;
    assert_eq!(first_file(&prompt).1, &provider_file("file_011"));
    assert_eq!(
        adapter.render_request(&prompt)?["messages"][0]["content"],
        serde_json::Value::Array(blocks)
    );
    Ok(())
}

/// Generate Content has no provider file reference form.
#[test]
fn provider_file_is_refused_for_generate_content() {
    let prompt = file_prompt("application/pdf", provider_file("file-abc"), None);
    let report = bitrouter_ai::conversion::admission::request_admission(
        &prompt,
        &ApiProtocol::Custom("generate_content".into()),
    );
    assert_eq!(
        report.issues[0].reason,
        bitrouter_ai::conversion::conversion_report::ConversionReason::InputContentUnrepresentable
    );
}

#[test]
fn image_url_parses_to_url_data_content() -> crate::gateway::model::error::Result<()> {
    let body = serde_json::json!({
        "model": "m",
        "messages": [{ "role": "user", "content": [
            { "type": "image_url", "image_url": { "url": "https://example.invalid/a.png" } }
        ]}]
    });
    let prompt = adapter_for(ApiProtocol::ChatCompletions)?
        .parse_request(body)
        .unwrap();
    let (_, data) = first_file(&prompt);
    assert_eq!(
        data,
        &DataContent::Url {
            url: "https://example.invalid/a.png".to_string(),
        }
    );
    Ok(())
}

#[test]
fn response_modalities_round_trip_through_chat_completions()
-> crate::gateway::model::error::Result<()> {
    let body = serde_json::json!({
        "model": "m",
        "messages": [{ "role": "user", "content": "draw a cat" }],
        "modalities": ["text", "image"]
    });
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    let prompt = adapter.parse_request(body).unwrap();
    assert_eq!(
        prompt.params.response_modalities,
        vec![Modality::Text, Modality::Image]
    );
    assert!(required_capabilities(&prompt).contains(&Capability::ImageOutput));
    let req = adapter.render_request(&prompt).unwrap();
    assert_eq!(req["modalities"], serde_json::json!(["text", "image"]));
    Ok(())
}

#[test]
fn generated_image_renders_into_chat_response_best_effort()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    let result = GenerateResult {
        content: vec![Content::File {
            media_type: "image/png".to_string(),
            data: DataContent::Base64 {
                data: IMG_B64.to_string(),
            },
            filename: None,
            provider_metadata: Default::default(),
        }],
        usage: None,
        finish_reason: Some(FinishReason::Stop),
        response_id: None,
        stop_details: None,
        provider_metadata: Default::default(),
    };
    let rendered = adapter
        .render_response(&result, &sample_prompt(), "id")
        .unwrap();
    let part = &rendered["choices"][0]["message"]["content"][0];
    assert_eq!(part["type"], "image_url");
    assert_eq!(
        part["image_url"]["url"],
        format!("data:image/png;base64,{IMG_B64}")
    );
    Ok(())
}

// ===== structured tool results (LanguageModelV3 ToolResultOutput parity) =====

/// A canonical prompt whose single Tool-role message carries one tool result
/// with the given call id, optional tool name, and typed output.
fn tool_result_prompt(call_id: &str, tool_name: Option<&str>, output: ToolResultOutput) -> Prompt {
    Prompt {
        model: "test-model".to_string(),
        system: None,
        system_provider_metadata: Default::default(),
        messages: vec![Message {
            prefix: None,
            role: Role::Tool,
            content: vec![Content::ToolResult {
                call_id: call_id.to_string(),
                tool_name: tool_name.map(str::to_string),
                output,
                dynamic: false,
                provider_metadata: Default::default(),
            }],
        }],
        tools: vec![],
        params: GenerationParams {
            max_tokens: Some(256),
            ..Default::default()
        },
        response_format: None,
        tool_choice: None,
        stream: false,
    }
}

/// The first tool result `(call_id, tool_name, output)` in a parsed prompt.
fn first_tool_result(prompt: &Prompt) -> (&str, Option<&str>, &ToolResultOutput) {
    prompt
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|c| match c {
            Content::ToolResult {
                call_id,
                tool_name,
                output,
                ..
            } => Some((call_id.as_str(), tool_name.as_deref(), output)),
            _ => None,
        })
        .expect("prompt should carry a tool result")
}

/// Render `output` through `protocol` as a tool-result request, re-parse it, and
/// return the canonical output that survived the round trip.
fn round_trip_tool_output(
    protocol: ApiProtocol,
    output: ToolResultOutput,
) -> crate::gateway::model::error::Result<ToolResultOutput> {
    let adapter = adapter_for(protocol.clone())?;
    let rendered = adapter
        .render_request(&tool_result_prompt("call_1", None, output))
        .unwrap_or_else(|e| panic!("{protocol:?} render_request: {e}"));
    let reparsed = adapter
        .parse_request(rendered)
        .unwrap_or_else(|e| panic!("{protocol:?} parse_request: {e}"));
    Ok(first_tool_result(&reparsed).2.clone())
}

#[test]
fn tool_result_text_round_trips_through_string_capable_protocols()
-> crate::gateway::model::error::Result<()> {
    // Chat Completions, Messages, and Responses all carry a string tool-result
    // body, so a Text output survives a round trip unchanged. Generate Content
    // is excluded: its `functionResponse.response` is always a JSON object, so
    // Its unclassified Text-to-object wrapper is refused by request admission.
    for protocol in [
        ApiProtocol::ChatCompletions,
        ApiProtocol::Messages,
        ApiProtocol::Responses,
    ] {
        let output = ToolResultOutput::Text {
            value: "the result is 42".to_string(),
        };
        assert_eq!(
            round_trip_tool_output(protocol.clone(), output.clone())?,
            output,
            "{protocol:?} lost a Text tool result"
        );
    }
    Ok(())
}

#[test]
fn tool_result_json_degrades_to_text_on_string_wires() -> crate::gateway::model::error::Result<()> {
    // Neither OpenAI Chat Completions (`tool` message `content`) nor OpenAI
    // Responses (`function_call_output.output`) has a slot for a bare JSON value —
    // both are string (or part-array) slots. A Json output is therefore
    // stringified and re-parses as Text (a lossless degrade). The Responses case
    // is the audit-proven fix: `output` is `JSON.stringify`d, never a raw object.
    // <https://platform.openai.com/docs/api-reference/chat/create#chat-create-messages>
    // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/convert-to-openai-responses-input.ts>
    let output = ToolResultOutput::Json {
        value: serde_json::json!({ "celsius": 21, "unit": "C" }),
    };
    for protocol in [ApiProtocol::ChatCompletions, ApiProtocol::Responses] {
        let back = round_trip_tool_output(protocol.clone(), output.clone())?;
        assert_eq!(
            back,
            ToolResultOutput::Text {
                value: render_tool_result_output(&output),
            },
            "{protocol:?} Json tool result must degrade to a stringified Text output"
        );
    }
    Ok(())
}

#[test]
fn tool_result_json_degrades_to_text_on_anthropic() -> crate::gateway::model::error::Result<()> {
    // Anthropic's tool_result body is a string (or block array), with no slot
    // for a bare JSON value — so a Json output degrades losslessly to its
    // stringified form rather than being dropped.
    let output = ToolResultOutput::Json {
        value: serde_json::json!({ "k": 1 }),
    };
    let back = round_trip_tool_output(ApiProtocol::Messages, output.clone())?;
    assert_eq!(
        back,
        ToolResultOutput::Text {
            value: render_tool_result_output(&output),
        },
        "Anthropic Json tool result degrades to a stringified Text output"
    );
    Ok(())
}

#[test]
fn tool_result_error_text_round_trips_through_anthropic() -> crate::gateway::model::error::Result<()>
{
    // Anthropic is the only request protocol with a native error flag
    // (`tool_result.is_error`); ErrorText must survive a round trip through it.
    let output = ToolResultOutput::ErrorText {
        value: "tool exploded".to_string(),
    };
    assert_eq!(
        round_trip_tool_output(ApiProtocol::Messages, output.clone())?,
        output,
        "Anthropic lost an ErrorText tool result"
    );
    Ok(())
}

#[test]
fn tool_result_error_json_round_trips_through_anthropic() -> crate::gateway::model::error::Result<()>
{
    // Anthropic's error body is a string, so ErrorJson round-trips as ErrorText
    // (the flag survives, the structure flattens — a lossless degrade).
    let output = ToolResultOutput::ErrorJson {
        value: serde_json::json!({ "code": "E_BOOM", "retryable": false }),
    };
    let back = round_trip_tool_output(ApiProtocol::Messages, output.clone())?;
    assert_eq!(
        back,
        ToolResultOutput::ErrorText {
            value: render_tool_result_output(&output),
        },
        "Anthropic ErrorJson keeps the error flag, flattening to ErrorText"
    );
    Ok(())
}

#[test]
fn tool_result_is_error_renders_anthropic_flag() -> crate::gateway::model::error::Result<()> {
    // The rendered Anthropic wire must carry `is_error: true` for an error
    // output and omit it otherwise.
    let err = adapter_for(ApiProtocol::Messages)?
        .render_request(&tool_result_prompt(
            "t1",
            None,
            ToolResultOutput::ErrorText {
                value: "bad".to_string(),
            },
        ))
        .unwrap();
    let err_block = &err["messages"][0]["content"][0];
    assert_eq!(err_block["type"], "tool_result");
    assert_eq!(err_block["is_error"], serde_json::Value::Bool(true));
    assert_eq!(err_block["content"], "bad");

    let ok = adapter_for(ApiProtocol::Messages)?
        .render_request(&tool_result_prompt(
            "t1",
            None,
            ToolResultOutput::Text {
                value: "good".to_string(),
            },
        ))
        .unwrap();
    assert!(
        ok["messages"][0]["content"][0].get("is_error").is_none(),
        "a non-error tool result must omit the is_error flag"
    );
    Ok(())
}

#[test]
fn tool_result_content_round_trips_through_anthropic() -> crate::gateway::model::error::Result<()> {
    // A multimodal (content-variant) tool result: text + an image part survive a
    // round trip through Anthropic's tool_result block array.
    let output = ToolResultOutput::Content {
        value: vec![
            ToolResultContentPart::Text {
                text: "see image".to_string(),
            },
            ToolResultContentPart::Media {
                media_type: "image/png".to_string(),
                filename: None,
                provider_metadata: Default::default(),
                data: DataContent::Base64 {
                    data: IMG_B64.to_string(),
                },
            },
        ],
    };
    assert_eq!(
        round_trip_tool_output(ApiProtocol::Messages, output.clone())?,
        output,
        "Anthropic lost a multimodal Content tool result"
    );
    Ok(())
}

#[test]
fn tool_result_content_renders_anthropic_image_block() -> crate::gateway::model::error::Result<()> {
    // The rendered Anthropic wire carries the multimodal result as a block
    // array with a `text` block and an `image` block.
    let output = ToolResultOutput::Content {
        value: vec![
            ToolResultContentPart::Text {
                text: "look".to_string(),
            },
            ToolResultContentPart::Media {
                media_type: "image/png".to_string(),
                filename: None,
                provider_metadata: Default::default(),
                data: DataContent::Base64 {
                    data: IMG_B64.to_string(),
                },
            },
        ],
    };
    let req = adapter_for(ApiProtocol::Messages)?
        .render_request(&tool_result_prompt("t1", None, output))
        .unwrap();
    let blocks = &req["messages"][0]["content"][0]["content"];
    assert_eq!(blocks[0]["type"], "text");
    assert_eq!(blocks[0]["text"], "look");
    assert_eq!(blocks[1]["type"], "image");
    assert_eq!(blocks[1]["source"]["type"], "base64");
    assert_eq!(blocks[1]["source"]["media_type"], "image/png");
    assert_eq!(blocks[1]["source"]["data"], IMG_B64);
    Ok(())
}

#[test]
fn tool_result_content_rejects_non_image_media_on_anthropic()
-> crate::gateway::model::error::Result<()> {
    // Anthropic `tool_result` content accepts only `text` and `image` blocks.
    // A PDF cannot be omitted or emitted under an image type tag; refuse the target.
    // <https://docs.anthropic.com/en/docs/build-with-claude/tool-use#tool-result>
    let output = ToolResultOutput::Content {
        value: vec![
            ToolResultContentPart::Text {
                text: "report".to_string(),
            },
            ToolResultContentPart::Media {
                media_type: "application/pdf".to_string(),
                filename: None,
                provider_metadata: Default::default(),
                data: DataContent::Base64 {
                    data: IMG_B64.to_string(),
                },
            },
            ToolResultContentPart::Media {
                media_type: "image/png".to_string(),
                filename: None,
                provider_metadata: Default::default(),
                data: DataContent::Base64 {
                    data: IMG_B64.to_string(),
                },
            },
        ],
    };
    let source = tool_result_prompt("t1", None, output);
    let original = source.clone();
    let report = request_projection_report(ApiProtocol::Messages, &source)?;
    assert_eq!(
        report.issues[0].location,
        bitrouter_ai::conversion::conversion_report::ConversionLocation::ToolResultContent {
            message: 0,
            block: 0,
            part: 1
        }
    );
    assert_eq!(source, original);
    Ok(())
}

/// #547 — an Anthropic Messages client (Claude Code) sends `tool_choice` in
/// Anthropic's object shape. Routed to an OpenAI Chat Completions upstream it
/// MUST become OpenAI's native shape (the bare string `"auto"`, not the object
/// `{"type":"auto"}`, which OpenAI rejects), not pass through verbatim. Before
/// the fix `tool_choice` rode `extra` opaquely and broke tool use on
/// non-Anthropic models while plain-text generation still worked.
#[test]
fn regression_547_messages_tool_choice_translates_to_chat()
-> crate::gateway::model::error::Result<()> {
    let inbound = adapter_for(ApiProtocol::Messages)?;
    let outbound = adapter_for(ApiProtocol::ChatCompletions)?;

    // auto / any / none map to the bare strings; a forced tool maps to the
    // nested `{type:function, function:{name}}` object.
    let cases = [
        (
            serde_json::json!({ "type": "auto" }),
            serde_json::json!("auto"),
        ),
        (
            serde_json::json!({ "type": "any" }),
            serde_json::json!("required"),
        ),
        (
            serde_json::json!({ "type": "none" }),
            serde_json::json!("none"),
        ),
        (
            serde_json::json!({ "type": "tool", "name": "Edit" }),
            serde_json::json!({ "type": "function", "function": { "name": "Edit" } }),
        ),
    ];

    for (anthropic, expected_openai) in cases {
        let request = serde_json::json!({
            "model": "deepseek/deepseek-v4-pro",
            "max_tokens": 1024,
            "messages": [{ "role": "user", "content": "edit the file" }],
            "tools": [{ "name": "Edit", "input_schema": { "type": "object" } }],
            "tool_choice": anthropic,
        });
        let prompt = inbound
            .parse_request(request)
            .expect("parse messages request");
        let rendered = outbound
            .render_request(&prompt)
            .expect("render chat request");
        assert_eq!(
            rendered["tool_choice"], expected_openai,
            "Anthropic {anthropic} must render as OpenAI {expected_openai}"
        );
        // The translated value must not leak the inbound object shape.
        assert_ne!(rendered["tool_choice"], anthropic);
    }
    Ok(())
}

/// `tool_choice` is canonical, so it round-trips across every inbound→outbound
/// pair in the 4×4 matrix. Drives each native shape and asserts the canonical
/// promotion + re-rendering for a forced-tool choice (the variant that differs
/// most between protocols).
#[test]
fn tool_choice_round_trips_across_protocol_matrix() -> crate::gateway::model::error::Result<()> {
    // Native `tool_choice` (or, for Google, `toolConfig`) that forces tool "X".
    fn force_tool_field(
        p: ApiProtocol,
    ) -> crate::gateway::model::error::Result<(&'static str, serde_json::Value)> {
        Ok(match p {
            ApiProtocol::Messages => (
                "tool_choice",
                serde_json::json!({ "type": "tool", "name": "X" }),
            ),
            ApiProtocol::ChatCompletions => (
                "tool_choice",
                serde_json::json!({ "type": "function", "function": { "name": "X" } }),
            ),
            ApiProtocol::Responses => (
                "tool_choice",
                serde_json::json!({ "type": "function", "name": "X" }),
            ),
            ApiProtocol::Custom(_) | ApiProtocol::Decisions => {
                return Err(ModelError::invalid_request(
                    "generation fixture requires a generation protocol",
                ));
            }
        })
    }

    // Did the outbound request force exactly tool "X"?
    fn forces_tool_x(p: ApiProtocol, req: &serde_json::Value) -> bool {
        match p {
            ApiProtocol::Messages => {
                req["tool_choice"] == serde_json::json!({ "type": "tool", "name": "X" })
            }
            ApiProtocol::ChatCompletions => {
                req["tool_choice"]["type"] == "function"
                    && req["tool_choice"]["function"]["name"] == "X"
            }
            ApiProtocol::Responses => {
                req["tool_choice"]["type"] == "function" && req["tool_choice"]["name"] == "X"
            }
            ApiProtocol::Custom(_) | ApiProtocol::Decisions => false,
        }
    }

    for from in all_protocols() {
        for to in all_protocols() {
            let inbound = adapter_for(from.clone())?;
            let outbound = adapter_for(to.clone())?;

            let mut body = minimal_request(from.clone())?;
            let (field, value) = force_tool_field(from.clone())?;
            body[field] = value;

            let prompt = inbound
                .parse_request(body)
                .unwrap_or_else(|e| panic!("{from:?} parse_request: {e}"));
            assert_eq!(
                prompt.tool_choice,
                Some(ToolChoice::Tool { name: "X".into() }),
                "{from:?} must promote a forced-tool choice into the canonical slot"
            );

            let rendered = outbound
                .render_request(&prompt)
                .unwrap_or_else(|e| panic!("{to:?} render_request: {e}"));
            assert!(
                forces_tool_x(to.clone(), &rendered),
                "{from:?} → {to:?} must force tool X; got {rendered}"
            );
        }
    }
    Ok(())
}

#[test]
fn tool_result_content_round_trips_through_chat_completions()
-> crate::gateway::model::error::Result<()> {
    // OpenAI Chat Completions carries a multimodal tool result as a content-part
    // array (text + image_url), so a Content output survives there too.
    let output = ToolResultOutput::Content {
        value: vec![
            ToolResultContentPart::Text {
                text: "pic".to_string(),
            },
            ToolResultContentPart::Media {
                media_type: "image/png".to_string(),
                filename: None,
                provider_metadata: Default::default(),
                data: DataContent::Base64 {
                    data: IMG_B64.to_string(),
                },
            },
        ],
    };
    assert_eq!(
        round_trip_tool_output(ApiProtocol::ChatCompletions, output.clone())?,
        output,
        "Chat Completions lost a multimodal Content tool result"
    );
    Ok(())
}

#[test]
fn tool_result_json_renders_responses_string_without_accepting_error_status_loss()
-> crate::gateway::model::error::Result<()> {
    let value = serde_json::json!({"celsius":21,"unit":"C"});
    let output = ToolResultOutput::Json {
        value: value.clone(),
    };
    let req = adapter_for(ApiProtocol::Responses)?
        .render_request(&tool_result_prompt("c1", None, output))?;
    assert_eq!(req["input"][0]["output"], value.to_string());
    let report = request_projection_report(
        ApiProtocol::Responses,
        &tool_result_prompt("c1", None, ToolResultOutput::ErrorJson { value }),
    )?;
    assert_eq!(
        report.issues[0].reason,
        bitrouter_ai::conversion::conversion_report::ConversionReason::ToolResultStatusUnrepresentable
    );
    Ok(())
}
#[test]
fn tool_result_content_round_trips_through_responses() -> crate::gateway::model::error::Result<()> {
    // A multimodal Content tool result (text + inline image + inline non-image
    // file) survives a round trip through the Responses
    // `function_call_output.output` part array. The wire has a real multimodal
    // slot here (`input_text` / `input_image` / `input_file`), so media is
    // preserved rather than flattened to text. Inline `data:` payloads carry the
    // media type so it round-trips exactly (a plain `input_file` URL, by
    // contrast, has no media-type hint — the same subtype loss the Anthropic
    // URL-source path documents).
    let output = ToolResultOutput::Content {
        value: vec![
            ToolResultContentPart::Text {
                text: "see attachments".to_string(),
            },
            ToolResultContentPart::Media {
                media_type: "image/png".to_string(),
                filename: None,
                provider_metadata: Default::default(),
                data: DataContent::Base64 {
                    data: IMG_B64.to_string(),
                },
            },
            ToolResultContentPart::Media {
                media_type: "application/pdf".to_string(),
                filename: None,
                provider_metadata: Default::default(),
                data: DataContent::Base64 {
                    data: IMG_B64.to_string(),
                },
            },
        ],
    };
    assert_eq!(
        round_trip_tool_output(ApiProtocol::Responses, output.clone())?,
        output,
        "Responses lost a multimodal Content tool result"
    );
    Ok(())
}

#[test]
fn tool_result_content_responses_file_url_round_trips_as_url()
-> crate::gateway::model::error::Result<()> {
    // A non-image file delivered by URL renders as `input_file.file_url` and
    // re-parses as a URL-form Media part. The wire carries no media type, so it
    // is inferred from the URL path extension.
    let output = ToolResultOutput::Content {
        value: vec![ToolResultContentPart::Media {
            media_type: "application/pdf".to_string(),
            filename: None,
            provider_metadata: Default::default(),
            data: DataContent::Url {
                url: "https://example.invalid/report.pdf".to_string(),
            },
        }],
    };
    let back = round_trip_tool_output(ApiProtocol::Responses, output)?;
    assert_eq!(
        back,
        ToolResultOutput::Content {
            value: vec![ToolResultContentPart::Media {
                media_type: "application/pdf".to_string(),
                filename: None,
                provider_metadata: Default::default(),
                data: DataContent::Url {
                    url: "https://example.invalid/report.pdf".to_string(),
                },
            }],
        },
        "a URL-form file part round-trips as a URL"
    );
    Ok(())
}

#[test]
fn tool_result_content_renders_responses_part_array() -> crate::gateway::model::error::Result<()> {
    // The rendered Responses wire carries the multimodal result as a part array:
    // text → input_text, image/* → input_image (image_url), other media →
    // input_file (file_url for a URL). It must NOT collapse to a string.
    // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/convert-to-openai-responses-input.ts>
    let output = ToolResultOutput::Content {
        value: vec![
            ToolResultContentPart::Text {
                text: "look".to_string(),
            },
            ToolResultContentPart::Media {
                media_type: "image/png".to_string(),
                filename: None,
                provider_metadata: Default::default(),
                data: DataContent::Base64 {
                    data: IMG_B64.to_string(),
                },
            },
            ToolResultContentPart::Media {
                media_type: "application/pdf".to_string(),
                filename: None,
                provider_metadata: Default::default(),
                data: DataContent::Url {
                    url: "https://example.invalid/a.pdf".to_string(),
                },
            },
        ],
    };
    let req = adapter_for(ApiProtocol::Responses)?
        .render_request(&tool_result_prompt("c1", None, output))
        .unwrap();
    let wire_output = req["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .unwrap()["output"]
        .clone();
    let parts = wire_output
        .as_array()
        .expect("Responses Content output must be a part array, not a string");
    assert_eq!(parts[0]["type"], "input_text");
    assert_eq!(parts[0]["text"], "look");
    assert_eq!(parts[1]["type"], "input_image");
    assert_eq!(
        parts[1]["image_url"],
        format!("data:image/png;base64,{IMG_B64}")
    );
    assert_eq!(parts[2]["type"], "input_file");
    assert_eq!(parts[2]["file_url"], "https://example.invalid/a.pdf");
    Ok(())
}

#[test]
fn tool_result_content_file_id_round_trips_through_responses()
-> crate::gateway::model::error::Result<()> {
    // A provider file reference (V3 `file-id` / `image-file-id`) rides the
    // Responses wire as an `input_image` / `input_file` part whose payload is
    // `file_id`. It round-trips as a `FileId` content part. This is the only wire
    // that carries the construct, so the variant is constructed (parse) and
    // consumed (render) here in non-test code.
    // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/convert-to-openai-responses-input.ts>
    let output = ToolResultOutput::Content {
        value: vec![
            ToolResultContentPart::FileId {
                media_type: Some("image/*".to_string()),
                id: "file-img-123".to_string(),
            },
            ToolResultContentPart::FileId {
                media_type: None,
                id: "file-doc-456".to_string(),
            },
        ],
    };
    // Assert the wire shape first.
    let req = adapter_for(ApiProtocol::Responses)?
        .render_request(&tool_result_prompt("c1", None, output.clone()))
        .unwrap();
    let parts = req["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .unwrap()["output"]
        .as_array()
        .expect("FileId parts render as a part array")
        .clone();
    assert_eq!(parts[0]["type"], "input_image");
    assert_eq!(parts[0]["file_id"], "file-img-123");
    assert_eq!(parts[1]["type"], "input_file");
    assert_eq!(parts[1]["file_id"], "file-doc-456");

    // Then the full round trip.
    assert_eq!(
        round_trip_tool_output(ApiProtocol::Responses, output.clone())?,
        output,
        "Responses lost a FileId tool-result content part"
    );
    Ok(())
}

#[test]
fn tool_result_output_serde_uses_snake_case_tags() {
    // The IR serde representation is the cross-protocol contract: snake_case
    // type tags on both the output union and its content parts.
    let text = serde_json::to_value(ToolResultOutput::Text {
        value: "x".to_string(),
    })
    .unwrap();
    assert_eq!(text["type"], "text");
    assert_eq!(text["value"], "x");

    let err = serde_json::to_value(ToolResultOutput::ErrorText {
        value: "boom".to_string(),
    })
    .unwrap();
    assert_eq!(err["type"], "error_text");

    let err_json = serde_json::to_value(ToolResultOutput::ErrorJson {
        value: serde_json::json!({ "a": 1 }),
    })
    .unwrap();
    assert_eq!(err_json["type"], "error_json");

    let content = serde_json::to_value(ToolResultOutput::Content {
        value: vec![ToolResultContentPart::Media {
            media_type: "image/png".to_string(),
            filename: None,
            provider_metadata: Default::default(),
            data: DataContent::Url {
                url: "https://example.invalid/a.png".to_string(),
            },
        }],
    })
    .unwrap();
    assert_eq!(content["type"], "content");
    assert_eq!(content["value"][0]["type"], "media");
    assert_eq!(content["value"][0]["media_type"], "image/png");
    assert_eq!(content["value"][0]["data"]["kind"], "url");

    let denied = serde_json::to_value(ToolResultOutput::ExecutionDenied {
        reason: Some("nope".to_string()),
    })
    .unwrap();
    assert_eq!(denied["type"], "execution_denied");
    assert_eq!(denied["reason"], "nope");
}

#[test]
fn tool_result_content_serde_round_trips() {
    // The whole Content block round-trips through serde unchanged, including the
    // optional tool_name field.
    let original = Content::ToolResult {
        call_id: "c1".to_string(),
        tool_name: Some("calc".to_string()),
        output: ToolResultOutput::Content {
            value: vec![
                ToolResultContentPart::Text {
                    text: "hi".to_string(),
                },
                ToolResultContentPart::Media {
                    media_type: "image/png".to_string(),
                    filename: None,
                    provider_metadata: Default::default(),
                    data: DataContent::Base64 {
                        data: IMG_B64.to_string(),
                    },
                },
            ],
        },
        dynamic: false,
        provider_metadata: Default::default(),
    };
    let value = serde_json::to_value(&original).unwrap();
    assert_eq!(value["type"], "tool_result");
    assert_eq!(value["tool_name"], "calc");
    let back: Content = serde_json::from_value(value).unwrap();
    assert_eq!(back, original);
}

#[test]
fn tool_result_without_tool_name_omits_the_field() {
    // `tool_name` is `skip_serializing_if = "Option::is_none"`, so a result
    // without a name must not emit the key.
    let value = serde_json::to_value(Content::ToolResult {
        call_id: "c1".to_string(),
        tool_name: None,
        output: ToolResultOutput::Text {
            value: "x".to_string(),
        },
        dynamic: false,
        provider_metadata: Default::default(),
    })
    .unwrap();
    assert!(
        value.get("tool_name").is_none(),
        "absent tool_name must omit the key, not emit null: {value}"
    );
}

// ===== Part A: provider-executed tool calls (V3 providerExecuted) =====

/// Anthropic `server_tool_use` response blocks parse as provider-executed tool
/// calls; ordinary `tool_use` blocks do not.
#[test]
fn messages_parse_response_marks_server_tool_use_provider_executed()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "id": "msg_1",
        "content": [
            { "type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {"city": "SF"} },
            { "type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": {"query": "claude shannon"} }
        ],
        "stop_reason": "end_turn"
    });
    let result = adapter.parse_response(body).unwrap();
    let calls: Vec<_> = result
        .content
        .iter()
        .filter_map(|c| match c {
            Content::ToolCall {
                name,
                provider_executed,
                ..
            } => Some((name.as_str(), *provider_executed)),
            _ => None,
        })
        .collect();
    assert_eq!(
        calls,
        vec![("get_weather", false), ("web_search", true)],
        "client tool_use is not provider-executed; server_tool_use is"
    );
    Ok(())
}

/// A provider-executed canonical call renders back as an Anthropic
/// `server_tool_use` block; a client call renders as `tool_use`.
#[test]
fn messages_renders_provider_executed_as_server_tool_use()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let result = GenerateResult {
        content: vec![
            Content::ToolCall {
                id: "toolu_1".to_string(),
                name: "get_weather".to_string(),
                arguments: "{}".to_string(),
                provider_executed: false,
                dynamic: false,
                provider_metadata: Default::default(),
            },
            Content::ToolCall {
                id: "srvtoolu_1".to_string(),
                name: "web_search".to_string(),
                arguments: "{\"query\":\"x\"}".to_string(),
                provider_executed: true,
                dynamic: false,
                provider_metadata: Default::default(),
            },
        ],
        usage: Some(observed_fixture_usage()),
        finish_reason: Some(FinishReason::Stop),
        response_id: None,
        stop_details: None,
        provider_metadata: Default::default(),
    };
    let prompt = sample_prompt();
    let rendered = adapter.render_response(&result, &prompt, "msg_1").unwrap();
    let blocks = rendered["content"].as_array().unwrap();
    assert_eq!(blocks[0]["type"], "tool_use");
    assert_eq!(blocks[1]["type"], "server_tool_use");
    assert_eq!(blocks[1]["name"], "web_search");
    Ok(())
}

/// A full Anthropic server-tool round-trip preserves the `server_tool_use`
/// block type via the `provider_executed` flag.
#[test]
fn messages_server_tool_use_round_trips() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "id": "msg_1",
        "content": [
            { "type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": {"query": "q"} }
        ],
        "stop_reason": "end_turn",
        "usage": {"input_tokens":5,"output_tokens":3}
    });
    let parsed = adapter.parse_response(body).unwrap();
    let rendered = adapter
        .render_response(&parsed, &sample_prompt(), "msg_1")
        .unwrap();
    assert_eq!(rendered["content"][0]["type"], "server_tool_use");
    assert_eq!(rendered["content"][0]["id"], "srvtoolu_1");
    Ok(())
}

// ===== A2: Anthropic MCP (`mcp_tool_use` / `mcp_tool_result`) =====

/// An Anthropic `mcp_tool_use` block parses to a `dynamic`, provider-executed
/// `ToolCall` whose `server_name` is preserved in `provider_metadata`.
#[test]
fn messages_parses_mcp_tool_use_as_dynamic_with_server_name()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "id": "msg_1",
        "content": [
            {
                "type": "mcp_tool_use",
                "id": "mcptoolu_1",
                "name": "search_docs",
                "input": { "query": "q" },
                "server_name": "docs-server"
            }
        ],
        "stop_reason": "end_turn"
    });
    let result = adapter.parse_response(body).unwrap();
    let call = result
        .content
        .iter()
        .find_map(|c| match c {
            Content::ToolCall {
                id,
                name,
                dynamic,
                provider_executed,
                provider_metadata,
                ..
            } => Some((id, name, *dynamic, *provider_executed, provider_metadata)),
            _ => None,
        })
        .expect("an mcp_tool_use call");
    assert_eq!(call.0, "mcptoolu_1");
    assert_eq!(call.1, "search_docs");
    assert!(call.2, "mcp_tool_use is dynamic");
    assert!(call.3, "mcp_tool_use is provider-executed");
    // The server identity rides the anthropic namespace.
    let anthropic = call.4.get("anthropic").and_then(|v| v.as_object()).unwrap();
    assert_eq!(anthropic["type"], "mcp-tool-use");
    assert_eq!(anthropic["serverName"], "docs-server");
    Ok(())
}

/// A full Anthropic MCP round-trip: an `mcp_tool_use` call followed by its inline
/// `mcp_tool_result` parses to a `dynamic` `ToolCall` + `dynamic` `ToolResult`
/// and renders back to the SAME two blocks, preserving `server_name`, the tool
/// args, and the inline result content (the A2 fidelity goal).
#[test]
fn messages_mcp_tool_use_and_result_round_trip() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "id": "msg_1",
        "content": [
            {
                "type": "mcp_tool_use",
                "id": "mcptoolu_1",
                "name": "search_docs",
                "input": { "query": "rust" },
                "server_name": "docs-server"
            },
            {
                "type": "mcp_tool_result",
                "tool_use_id": "mcptoolu_1",
                "is_error": false,
                "content": [ { "type": "text", "text": "found 3 docs" } ]
            }
        ],
        "stop_reason": "end_turn",
        "usage": {"input_tokens":5,"output_tokens":3}
    });
    let parsed = adapter.parse_response(body).unwrap();
    // Canonical IR: a dynamic call + a dynamic result.
    assert!(matches!(
        parsed.content.first(),
        Some(Content::ToolCall { dynamic: true, .. })
    ));
    assert!(matches!(
        parsed.content.get(1),
        Some(Content::ToolResult { dynamic: true, .. })
    ));
    let rendered = adapter
        .render_response(&parsed, &sample_prompt(), "msg_1")
        .unwrap();
    let blocks = rendered["content"].as_array().unwrap();
    // The MCP call block round-trips with its server name and args.
    assert_eq!(blocks[0]["type"], "mcp_tool_use");
    assert_eq!(blocks[0]["id"], "mcptoolu_1");
    assert_eq!(blocks[0]["name"], "search_docs");
    assert_eq!(blocks[0]["server_name"], "docs-server");
    assert_eq!(blocks[0]["input"]["query"], "rust");
    // The inline result block round-trips with its content and pairing id.
    assert_eq!(blocks[1]["type"], "mcp_tool_result");
    assert_eq!(blocks[1]["tool_use_id"], "mcptoolu_1");
    assert_eq!(blocks[1]["is_error"], false);
    assert_eq!(
        blocks[1]["content"],
        serde_json::json!([{ "type": "text", "text": "found 3 docs" }])
    );
    Ok(())
}

/// An `mcp_tool_result` carrying `is_error: true` round-trips as an error result.
#[test]
fn messages_mcp_tool_result_error_round_trips() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "id": "msg_1",
        "content": [
            {
                "type": "mcp_tool_use",
                "id": "mcptoolu_1",
                "name": "do_thing",
                "input": {},
                "server_name": "srv"
            },
            {
                "type": "mcp_tool_result",
                "tool_use_id": "mcptoolu_1",
                "is_error": true,
                "content": "boom"
            }
        ],
        "stop_reason": "end_turn",
        "usage": {"input_tokens":5,"output_tokens":3}
    });
    let parsed = adapter.parse_response(body).unwrap();
    // The result is an error variant in the canonical IR.
    let is_error = parsed.content.iter().find_map(|c| match c {
        Content::ToolResult { output, .. } => Some(output.is_error()),
        _ => None,
    });
    assert_eq!(is_error, Some(true));
    let rendered = adapter
        .render_response(&parsed, &sample_prompt(), "msg_1")
        .unwrap();
    assert_eq!(rendered["content"][1]["type"], "mcp_tool_result");
    assert_eq!(rendered["content"][1]["is_error"], true);
    assert_eq!(rendered["content"][1]["content"], "boom");
    Ok(())
}

/// An Anthropic **request** echoing an assistant turn with `mcp_tool_use` +
/// `mcp_tool_result` blocks round-trips: the inline MCP result stays in the
/// assistant turn (it is NOT split into a request-side `tool_result`) and
/// re-renders as an `mcp_tool_result` block.
#[test]
fn messages_request_mcp_blocks_round_trip_in_assistant_turn()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "model": "claude",
        "max_tokens": 100,
        "messages": [
            { "role": "user", "content": "search the docs" },
            {
                "role": "assistant",
                "content": [
                    {
                        "type": "mcp_tool_use",
                        "id": "mcptoolu_1",
                        "name": "search_docs",
                        "input": { "query": "rust" },
                        "server_name": "docs-server"
                    },
                    {
                        "type": "mcp_tool_result",
                        "tool_use_id": "mcptoolu_1",
                        "is_error": false,
                        "content": [ { "type": "text", "text": "ok" } ]
                    }
                ]
            }
        ]
    });
    let prompt = adapter.parse_request(body).unwrap();
    // The MCP result is NOT split into a separate Tool-role message — both blocks
    // ride the single assistant turn.
    let assistant = prompt
        .messages
        .iter()
        .find(|m| m.role == Role::Assistant)
        .expect("an assistant message");
    assert!(
        prompt.messages.iter().all(|m| m.role != Role::Tool),
        "a dynamic MCP result must not become a Tool-role message"
    );
    assert!(matches!(
        assistant.content.first(),
        Some(Content::ToolCall { dynamic: true, .. })
    ));
    assert!(matches!(
        assistant.content.get(1),
        Some(Content::ToolResult { dynamic: true, .. })
    ));
    // Re-render onto the Anthropic request wire: the assistant content reproduces
    // both MCP blocks.
    let rendered = adapter.render_request(&prompt).unwrap();
    let assistant_msg = rendered["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "assistant")
        .expect("an assistant request message");
    let blocks = assistant_msg["content"].as_array().unwrap();
    assert_eq!(blocks[0]["type"], "mcp_tool_use");
    assert_eq!(blocks[0]["server_name"], "docs-server");
    assert_eq!(blocks[1]["type"], "mcp_tool_result");
    assert_eq!(blocks[1]["tool_use_id"], "mcptoolu_1");
    assert_eq!(
        blocks[1]["content"],
        serde_json::json!([{ "type": "text", "text": "ok" }])
    );
    Ok(())
}

// ===== A1: Responses MCP (`mcp_call`) + `local_shell_call` =====

/// An OpenAI Responses `mcp_call` (with an inline `output`) parses to a
/// `dynamic` provider-executed `ToolCall` + a paired `dynamic` `ToolResult`, and
/// renders back to a SINGLE `mcp_call` item that preserves the inline result —
/// the A1 fidelity goal (the inline result was previously dropped).
#[test]
fn responses_mcp_call_round_trips_with_inline_result() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let body = serde_json::json!({
        "id": "resp_1",
        "status": "completed",
        "output": [
            {
                "type": "mcp_call",
                "id": "mcp_1",
                "server_label": "my-mcp",
                "name": "lookup",
                "arguments": "{\"q\":\"x\"}",
                "output": "the answer"
            }
        ]
    });
    let parsed = adapter.parse_response(body).unwrap();
    // Lowered to a dynamic provider-executed call + its dynamic inline result.
    assert!(matches!(
        parsed.content.first(),
        Some(Content::ToolCall {
            dynamic: true,
            provider_executed: true,
            ..
        })
    ));
    assert!(matches!(
        parsed.content.get(1),
        Some(Content::ToolResult { dynamic: true, .. })
    ));
    let rendered = adapter
        .render_response(&parsed, &sample_prompt(), "resp_1")
        .unwrap();
    // Exactly ONE mcp_call item is re-emitted (the call + result recombined).
    let mcp_items: Vec<_> = rendered["output"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["type"] == "mcp_call")
        .collect();
    assert_eq!(
        mcp_items.len(),
        1,
        "call + result recombine into one mcp_call"
    );
    let item = mcp_items[0];
    assert_eq!(item["id"], "mcp_1");
    assert_eq!(item["server_label"], "my-mcp");
    assert_eq!(item["name"], "lookup");
    assert_eq!(item["arguments"], "{\"q\":\"x\"}");
    assert_eq!(item["output"], "the answer", "inline result preserved");
    // No stray function_call / function_call_output leaked from the split pair.
    assert!(
        rendered["output"]
            .as_array()
            .unwrap()
            .iter()
            .all(|i| i["type"] != "function_call" && i["type"] != "function_call_output"),
        "the dynamic call/result must not leak as plain function items"
    );
    Ok(())
}

/// An `mcp_call` carrying an inline `error` (instead of `output`) round-trips the
/// error faithfully on the single recombined `mcp_call` item.
#[test]
fn responses_mcp_call_round_trips_inline_error() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let body = serde_json::json!({
        "id": "resp_1",
        "status": "completed",
        "output": [
            {
                "type": "mcp_call",
                "id": "mcp_1",
                "server_label": "my-mcp",
                "name": "lookup",
                "arguments": "{}",
                "error": "upstream exploded"
            }
        ]
    });
    let parsed = adapter.parse_response(body).unwrap();
    let rendered = adapter
        .render_response(&parsed, &sample_prompt(), "resp_1")
        .unwrap();
    let item = rendered["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "mcp_call")
        .unwrap();
    assert_eq!(item["error"], "upstream exploded");
    assert!(
        item.get("output").is_none(),
        "no output key when only error"
    );
    Ok(())
}

/// A `dynamic` provider-executed MCP `ToolCall` that reaches the Responses render
/// WITHOUT its paired inline `ToolResult` (e.g. an upstream truncated the response
/// after the call but before its inline result, then routed to a Responses client)
/// must degrade to a VALID `function_call` item — never to an `mcp.<name>_call` /
/// `<name>_call` item, which is not a Responses output item type.
#[test]
fn responses_unpaired_dynamic_mcp_call_degrades_to_function_call()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let result = GenerateResult {
        content: vec![Content::ToolCall {
            // The `mcp.` prefix is what `parse_mcp_call` stamps on an MCP tool
            // name; if this leaked into the `<name>_call` branch it would emit
            // the invalid `mcp.search_docs_call`.
            id: "mcp_1".to_string(),
            name: "mcp.search_docs".to_string(),
            arguments: "{\"q\":\"x\"}".to_string(),
            provider_executed: true,
            dynamic: true,
            provider_metadata: Default::default(),
        }],
        usage: None,
        finish_reason: Some(FinishReason::Length),
        response_id: None,
        stop_details: None,
        provider_metadata: Default::default(),
    };
    let rendered = adapter
        .render_response(&result, &sample_prompt(), "resp_1")
        .unwrap();
    let output = rendered["output"].as_array().unwrap();
    // Exactly one item, and it is a valid `function_call` — not `<name>_call`.
    assert_eq!(output.len(), 1, "the lone unpaired call yields one item");
    let item = &output[0];
    assert_eq!(
        item["type"], "function_call",
        "an unpaired dynamic MCP call must degrade to a valid function_call"
    );
    assert_eq!(item["call_id"], "mcp_1");
    assert_eq!(item["name"], "mcp.search_docs");
    assert_eq!(item["arguments"], "{\"q\":\"x\"}");
    // The bug being closed: no invalid `<name>_call` / `mcp_call` item is emitted.
    assert!(
        output.iter().all(|i| i["type"] != "search_docs_call"
            && i["type"] != "mcp.search_docs_call"
            && i["type"] != "mcp_call"),
        "no invalid `<name>_call` (or `mcp_call`) item for an unpaired dynamic MCP call"
    );
    Ok(())
}

/// Multiple `mcp_call`s interleaved with a regular `function_call` in one Responses
/// response: each MCP call recombines with ITS OWN inline result by `call_id` (no
/// cross-contamination, none dropped or duplicated), and the regular `function_call`
/// renders independently alongside (the response wire carries no
/// `function_call_output` — that is an input item, exercised by the request-side
/// test below).
#[test]
fn responses_interleaved_mcp_calls_recombine_per_call_id()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let body = serde_json::json!({
        "id": "resp_1",
        "status": "completed",
        "output": [
            {
                "type": "mcp_call",
                "id": "mcp_a",
                "server_label": "srv-a",
                "name": "lookup",
                "arguments": "{\"q\":\"a\"}",
                "output": "answer-a"
            },
            // A regular function call interleaved between the two MCP calls.
            {
                "type": "function_call",
                "id": "fc_item_1",
                "call_id": "fc_1",
                "name": "calculator",
                "arguments": "{\"op\":\"add\"}"
            },
            {
                "type": "mcp_call",
                "id": "mcp_b",
                "server_label": "srv-b",
                "name": "search",
                "arguments": "{\"q\":\"b\"}",
                "output": "answer-b"
            }
        ]
    });
    let parsed = adapter.parse_response(body).unwrap();
    let rendered = adapter
        .render_response(&parsed, &sample_prompt(), "resp_1")
        .unwrap();
    let output = rendered["output"].as_array().unwrap();

    // Exactly two mcp_call items, each carrying its OWN result — no cross-talk.
    let mcp_items: Vec<_> = output.iter().filter(|i| i["type"] == "mcp_call").collect();
    assert_eq!(mcp_items.len(), 2, "two mcp_calls recombine into two items");
    let item_a = mcp_items
        .iter()
        .find(|i| i["id"] == "mcp_a")
        .expect("the first mcp_call");
    assert_eq!(item_a["server_label"], "srv-a");
    assert_eq!(item_a["name"], "lookup");
    assert_eq!(item_a["arguments"], "{\"q\":\"a\"}");
    assert_eq!(item_a["output"], "answer-a", "call a keeps its own result");
    let item_b = mcp_items
        .iter()
        .find(|i| i["id"] == "mcp_b")
        .expect("the second mcp_call");
    assert_eq!(item_b["server_label"], "srv-b");
    assert_eq!(item_b["name"], "search");
    assert_eq!(item_b["arguments"], "{\"q\":\"b\"}");
    assert_eq!(item_b["output"], "answer-b", "call b keeps its own result");

    // The interleaved regular function call renders independently as its own
    // `function_call` item (not recombined into, or contaminated by, either MCP
    // call).
    let fc = output
        .iter()
        .find(|i| i["type"] == "function_call")
        .expect("the regular function_call");
    assert_eq!(fc["call_id"], "fc_1");
    assert_eq!(fc["name"], "calculator");

    // Nothing dropped or duplicated: exactly 2 mcp_call + 1 function_call, and no
    // dynamic MCP pair leaked as a plain function item.
    assert_eq!(
        output.len(),
        3,
        "two mcp_calls + one independent function_call, none dropped/duplicated"
    );
    Ok(())
}

/// On the REQUEST (input) wire, a regular `function_call` + its
/// `function_call_output` interleaved with a dynamic MCP call/result pair render
/// independently: the regular pair survives as `function_call` + `function_call_output`,
/// while the provider-executed MCP pair is dropped (not replayed on the input wire,
/// matching the AI SDK) — no cross-contamination either way.
#[test]
fn responses_request_rejects_dynamic_mcp_without_mutating_client_pair()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let prompt = Prompt {
        model: "test-model".to_string(),
        system: None,
        system_provider_metadata: Default::default(),
        messages: vec![Message {
            prefix: None,
            role: Role::Assistant,
            content: vec![
                // A regular client function call + its output.
                Content::ToolCall {
                    id: "fc_1".to_string(),
                    name: "calculator".to_string(),
                    arguments: "{\"op\":\"add\"}".to_string(),
                    provider_executed: false,
                    dynamic: false,
                    provider_metadata: Default::default(),
                },
                Content::ToolResult {
                    call_id: "fc_1".to_string(),
                    tool_name: Some("calculator".to_string()),
                    output: ToolResultOutput::Json {
                        value: serde_json::json!({ "sum": 42 }),
                    },
                    dynamic: false,
                    provider_metadata: Default::default(),
                },
                // A dynamic provider-executed MCP call + its inline result,
                // interleaved. Their omission must refuse the whole projection.
                Content::ToolCall {
                    id: "mcp_1".to_string(),
                    name: "mcp.lookup".to_string(),
                    arguments: "{\"q\":\"x\"}".to_string(),
                    provider_executed: true,
                    dynamic: true,
                    provider_metadata: Default::default(),
                },
                Content::ToolResult {
                    call_id: "mcp_1".to_string(),
                    tool_name: Some("mcp.lookup".to_string()),
                    output: ToolResultOutput::Json {
                        value: serde_json::json!({
                            "type": "call", "name": "lookup", "output": "answer"
                        }),
                    },
                    dynamic: true,
                    provider_metadata: Default::default(),
                },
            ],
        }],
        tools: vec![],
        params: GenerationParams::default(),
        response_format: None,
        tool_choice: None,
        stream: false,
    };
    let original = prompt.clone();
    let report = request_projection_report(ApiProtocol::Responses, &prompt)?;
    assert_eq!(report.issues.len(), 2);
    assert_eq!(
        report.issues[0].location,
        bitrouter_ai::conversion::conversion_report::ConversionLocation::MessageContent {
            message: 0,
            block: 2
        }
    );
    assert_eq!(
        report.issues[1].location,
        bitrouter_ai::conversion::conversion_report::ConversionLocation::MessageContent {
            message: 0,
            block: 3
        }
    );
    assert_eq!(prompt, original);
    let mut supported = prompt.clone();
    supported.messages[0].content.truncate(2);
    let rendered = adapter.render_request(&supported)?;
    assert_eq!(rendered["input"][0]["call_id"], "fc_1");
    assert_eq!(rendered["input"][1]["call_id"], "fc_1");
    Ok(())
}

/// A Responses `local_shell_call` parses to a client `ToolCall` named
/// `local_shell` whose `action` is preserved, and renders back to a
/// `local_shell_call` item (same-protocol round-trip of the call).
#[test]
fn responses_local_shell_call_round_trips() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let body = serde_json::json!({
        "id": "resp_1",
        "status": "completed",
        "output": [
            {
                "type": "local_shell_call",
                "id": "ls_item_1",
                "call_id": "ls_call_1",
                "action": {
                    "type": "exec",
                    "command": ["echo", "hi"],
                    "timeout_ms": 1000
                }
            }
        ]
    });
    let parsed = adapter.parse_response(body).unwrap();
    let call = parsed
        .content
        .iter()
        .find_map(|c| match c {
            Content::ToolCall {
                id,
                name,
                arguments,
                provider_executed,
                dynamic,
                ..
            } => Some((id, name, arguments, *provider_executed, *dynamic)),
            _ => None,
        })
        .expect("a local_shell call");
    assert_eq!(call.0, "ls_call_1");
    assert_eq!(call.1, "local_shell");
    assert!(
        !call.3,
        "local_shell is a client call, not provider-executed"
    );
    assert!(!call.4, "local_shell is not a dynamic MCP call");
    // The action payload survives in the call input.
    let input: serde_json::Value = serde_json::from_str(call.2).unwrap();
    assert_eq!(
        input["action"]["command"],
        serde_json::json!(["echo", "hi"])
    );
    assert_eq!(input["action"]["timeout_ms"], 1000);
    let rendered = adapter
        .render_response(&parsed, &sample_prompt(), "resp_1")
        .unwrap();
    let item = rendered["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "local_shell_call")
        .expect("a local_shell_call output item");
    assert_eq!(item["call_id"], "ls_call_1");
    assert_eq!(
        item["id"], "ls_item_1",
        "the item id is restored from metadata"
    );
    assert_eq!(item["action"]["command"], serde_json::json!(["echo", "hi"]));
    assert_eq!(item["action"]["timeout_ms"], 1000);
    Ok(())
}

// ===== cross-protocol degrade =====

/// A `dynamic` MCP `ToolCall` (parsed from an Anthropic `mcp_tool_use`) routed to
/// a non-MCP wire (Chat Completions) degrades faithfully to a regular tool call:
/// the call survives with its name + args, but the MCP server identity — which
/// has no slot on that wire — is dropped.
#[test]
fn dynamic_mcp_call_degrades_to_plain_tool_call_cross_protocol()
-> crate::gateway::model::error::Result<()> {
    let messages = adapter_for(ApiProtocol::Messages)?;
    let chat = adapter_for(ApiProtocol::ChatCompletions)?;
    // Parse an Anthropic MCP call into the canonical IR.
    let body = serde_json::json!({
        "id": "msg_1",
        "content": [
            {
                "type": "mcp_tool_use",
                "id": "mcptoolu_1",
                "name": "search_docs",
                "input": { "query": "q" },
                "server_name": "docs-server"
            }
        ],
        "stop_reason": "end_turn"
    });
    let result = messages.parse_response(body).unwrap();
    // Render that result onto the Chat Completions wire.
    let rendered = chat
        .render_response(&result, &sample_prompt(), "chatcmpl_1")
        .unwrap();
    let tool_calls = rendered["choices"][0]["message"]["tool_calls"]
        .as_array()
        .expect("a plain tool_calls array");
    assert_eq!(tool_calls.len(), 1);
    // The call degrades to a regular function tool call: name + args survive…
    assert_eq!(tool_calls[0]["function"]["name"], "search_docs");
    assert_eq!(tool_calls[0]["id"], "mcptoolu_1");
    // …and there is no MCP server identity anywhere on this wire's tool call.
    let serialized = serde_json::to_string(&tool_calls[0]).unwrap();
    assert!(
        !serialized.contains("docs-server") && !serialized.contains("server_name"),
        "MCP server identity must not leak onto a non-MCP wire: {serialized}"
    );
    Ok(())
}

/// The new `dynamic` flag is omitted from JSON when false (V3
/// `skip_serializing_if`) and present when true, on both `ToolCall` and
/// `ToolResult`.
#[test]
fn dynamic_flag_serde_defaults() {
    // false → omitted on a ToolCall.
    let call_false = serde_json::to_value(Content::ToolCall {
        id: "c1".to_string(),
        name: "t".to_string(),
        arguments: "{}".to_string(),
        provider_executed: false,
        dynamic: false,
        provider_metadata: Default::default(),
    })
    .unwrap();
    assert!(
        call_false.get("dynamic").is_none(),
        "false dynamic must be omitted: {call_false}"
    );
    // true → present on a ToolCall.
    let call_true = serde_json::to_value(Content::ToolCall {
        id: "c1".to_string(),
        name: "t".to_string(),
        arguments: "{}".to_string(),
        provider_executed: true,
        dynamic: true,
        provider_metadata: Default::default(),
    })
    .unwrap();
    assert_eq!(call_true["dynamic"], true);
    // Defaulting back: a payload without `dynamic` deserializes to false.
    let back: Content = serde_json::from_value(serde_json::json!({
        "type": "tool_call",
        "id": "c1",
        "name": "t",
        "arguments": "{}"
    }))
    .unwrap();
    assert!(matches!(back, Content::ToolCall { dynamic: false, .. }));
    // false → omitted on a ToolResult too.
    let result_false = serde_json::to_value(Content::ToolResult {
        call_id: "c1".to_string(),
        tool_name: None,
        output: ToolResultOutput::Text {
            value: "x".to_string(),
        },
        dynamic: false,
        provider_metadata: Default::default(),
    })
    .unwrap();
    assert!(
        result_false.get("dynamic").is_none(),
        "false dynamic must be omitted on a result: {result_false}"
    );
}

/// OpenAI Responses built-in tool output items parse as provider-executed tool
/// calls; a `function_call` item does not.
#[test]
fn responses_parse_response_marks_server_tools_provider_executed()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let body = serde_json::json!({
        "id": "resp_1",
        "status": "completed",
        "output": [
            { "type": "function_call", "call_id": "call_1", "name": "get_weather", "arguments": "{}" },
            { "type": "web_search_call", "id": "ws_1" },
            { "type": "file_search_call", "id": "fs_1" },
            { "type": "code_interpreter_call", "id": "ci_1", "code": "print(1)", "container_id": "cntr_1" }
        ]
    });
    let result = adapter.parse_response(body).unwrap();
    let calls: Vec<_> = result
        .content
        .iter()
        .filter_map(|c| match c {
            Content::ToolCall {
                name,
                provider_executed,
                arguments,
                ..
            } => Some((name.as_str(), *provider_executed, arguments.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(calls[0], ("get_weather", false, "{}"));
    assert_eq!(calls[1], ("web_search", true, "{}"));
    assert_eq!(calls[2], ("file_search", true, "{}"));
    assert_eq!(calls[3].0, "code_interpreter");
    assert!(calls[3].1, "code_interpreter_call is provider-executed");
    // its code / container survive as the call input
    let ci_input: serde_json::Value = serde_json::from_str(calls[3].2).unwrap();
    assert_eq!(ci_input["code"], "print(1)");
    assert_eq!(ci_input["container_id"], "cntr_1");
    Ok(())
}

/// On the Responses *request* (input) side a provider-executed call is NOT
/// re-emitted as a client `function_call` item — the provider already ran it.
#[test]
fn responses_render_request_rejects_provider_executed_call_omission()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let prompt = Prompt {
        model: "gpt-5".to_string(),
        system: None,
        system_provider_metadata: Default::default(),
        messages: vec![Message {
            prefix: None,
            role: Role::Assistant,
            content: vec![
                Content::ToolCall {
                    id: "call_1".to_string(),
                    name: "get_weather".to_string(),
                    arguments: "{}".to_string(),
                    provider_executed: false,
                    dynamic: false,
                    provider_metadata: Default::default(),
                },
                Content::ToolCall {
                    id: "ws_1".to_string(),
                    name: "web_search".to_string(),
                    arguments: "{}".to_string(),
                    provider_executed: true,
                    dynamic: false,
                    provider_metadata: Default::default(),
                },
            ],
        }],
        tools: Vec::new(),
        params: GenerationParams::default(),
        response_format: None,
        tool_choice: None,
        stream: false,
    };
    let original = prompt.clone();
    let report = request_projection_report(ApiProtocol::Responses, &prompt)?;
    assert_eq!(
        report.issues[0].location,
        bitrouter_ai::conversion::conversion_report::ConversionLocation::MessageContent {
            message: 0,
            block: 1
        }
    );
    assert_eq!(prompt, original);
    let mut supported = prompt.clone();
    supported.messages[0].content.truncate(1);
    assert_eq!(
        adapter.render_request(&supported)?["input"][0]["call_id"],
        "call_1"
    );
    Ok(())
}

/// On the Responses *response* (output) side a provider-executed call is
/// reproduced as its native server-tool output item, keyed by `id`.
#[test]
fn responses_render_response_reproduces_server_tool_item()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let result = GenerateResult {
        content: vec![Content::ToolCall {
            id: "ws_1".to_string(),
            name: "web_search".to_string(),
            arguments: "{}".to_string(),
            provider_executed: true,
            dynamic: false,
            provider_metadata: Default::default(),
        }],
        usage: None,
        finish_reason: Some(FinishReason::Stop),
        response_id: Some("resp_1".to_string()),
        stop_details: None,
        provider_metadata: Default::default(),
    };
    let rendered = adapter
        .render_response(&result, &sample_prompt(), "resp_1")
        .unwrap();
    let output = rendered["output"].as_array().unwrap();
    let item = output
        .iter()
        .find(|i| i["type"] == "web_search_call")
        .expect("server-tool output item reproduced");
    assert_eq!(item["id"], "ws_1");
    assert!(
        output.iter().all(|i| i["type"] != "function_call"),
        "a provider-executed call must not render as function_call"
    );
    Ok(())
}

/// An `image_generation_call` output item parses as a provider-executed call
/// keyed by `id`, and a `computer_call` as a client call keyed by `call_id`;
/// both round-trip: `render_response` reproduces each native item exactly.
#[test]
fn responses_parses_and_reproduces_image_and_computer_calls()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let body = serde_json::json!({
        "id": "resp_1",
        "status": "completed",
        "output": [
            { "type": "image_generation_call", "id": "ig_1", "result": "BASE64..." },
            { "type": "computer_call", "id": "cu_1", "call_id": "call_cu", "status": "completed" }
        ]
    });
    let result = adapter.parse_response(body).unwrap();
    let calls: Vec<_> = result
        .content
        .iter()
        .filter_map(|c| match c {
            Content::ToolCall {
                name,
                provider_executed,
                arguments,
                ..
            } => Some((name.as_str(), *provider_executed, arguments.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        calls,
        vec![("image_generation", true, "{}"), ("computer", false, "{}"),],
        "image_generation_call is provider-executed; computer_call awaits the client"
    );

    // Live, not dead: each parsed call is consumed by the reproduction site,
    // re-emitting its native `<name>_call` output item keyed by `id`.
    let rendered = adapter
        .render_response(&result, &sample_prompt(), "resp_1")
        .unwrap();
    let output = rendered["output"].as_array().unwrap();
    let ig = output
        .iter()
        .find(|i| i["type"] == "image_generation_call")
        .expect("image_generation_call reproduced");
    assert_eq!(ig["id"], "ig_1");
    let cu = output
        .iter()
        .find(|i| i["type"] == "computer_call")
        .expect("computer_call reproduced");
    assert_eq!(cu["id"], "cu_1");
    assert_eq!(cu["call_id"], "call_cu");
    assert_eq!(ig["result"], "BASE64...");
    assert!(
        output.iter().all(|i| i["type"] != "function_call"),
        "provider-executed calls must not render as function_call: {rendered}"
    );
    Ok(())
}

/// `provider_executed` defaults to false and is omitted from the serialized
/// canonical form when false (no JSON `null`, no `false` noise).
#[test]
fn tool_call_provider_executed_omitted_when_false() {
    let value = serde_json::to_value(Content::ToolCall {
        id: "c1".to_string(),
        name: "t".to_string(),
        arguments: "{}".to_string(),
        provider_executed: false,
        dynamic: false,
        provider_metadata: Default::default(),
    })
    .unwrap();
    assert!(
        value.get("provider_executed").is_none(),
        "false provider_executed must be omitted: {value}"
    );
    let value_true = serde_json::to_value(Content::ToolCall {
        id: "c1".to_string(),
        name: "t".to_string(),
        arguments: "{}".to_string(),
        provider_executed: true,
        dynamic: false,
        provider_metadata: Default::default(),
    })
    .unwrap();
    assert_eq!(value_true["provider_executed"], true);
}

// ===== Part B: typed tool choice (V3 toolChoice) =====

/// Anthropic nests `disable_parallel_tool_use` inside `tool_choice`; every other
/// protocol carries it as a top-level `parallel_tool_calls`. Canonicalizing
/// `tool_choice` must not drop it — it translates both ways and survives an
/// Anthropic round-trip.
#[test]
fn tool_choice_preserves_parallel_tool_use_control() -> crate::gateway::model::error::Result<()> {
    let messages = adapter_for(ApiProtocol::Messages)?;
    let chat = adapter_for(ApiProtocol::ChatCompletions)?;

    // Anthropic → OpenAI: nested flag becomes the top-level boolean.
    let anthropic_req = serde_json::json!({
        "model": "m",
        "max_tokens": 1024,
        "messages": [{ "role": "user", "content": "hi" }],
        "tool_choice": { "type": "auto", "disable_parallel_tool_use": true },
    });
    let prompt = messages.parse_request(anthropic_req).unwrap();
    let chat_out = chat.render_request(&prompt).unwrap();
    assert_eq!(chat_out["tool_choice"], "auto");
    assert_eq!(
        chat_out["parallel_tool_calls"], false,
        "disable_parallel_tool_use must survive as parallel_tool_calls"
    );

    // OpenAI → Anthropic: top-level boolean becomes the nested flag.
    let chat_req = serde_json::json!({
        "model": "m",
        "messages": [{ "role": "user", "content": "hi" }],
        "parallel_tool_calls": false,
    });
    let prompt = chat.parse_request(chat_req).unwrap();
    let anthropic_out = messages.render_request(&prompt).unwrap();
    assert_eq!(
        anthropic_out["tool_choice"],
        serde_json::json!({ "type": "auto", "disable_parallel_tool_use": true }),
        "parallel_tool_calls must reach Anthropic nested under tool_choice"
    );
    // ...and not leak as a top-level field Anthropic doesn't define.
    assert!(anthropic_out.get("parallel_tool_calls").is_none());

    // Anthropic → Anthropic round-trip keeps the nested flag intact.
    let round_trip = messages
        .render_request(&messages.parse_request(anthropic_out).unwrap())
        .unwrap();
    assert_eq!(
        round_trip["tool_choice"]["disable_parallel_tool_use"], true,
        "Anthropic round-trip must not drop disable_parallel_tool_use"
    );
    Ok(())
}

/// A `tool_choice` shape an adapter can't map to the canonical slot (e.g. a
/// Responses hosted-tool / `allowed_tools` selector) is left in `extra` and
/// passes through verbatim on a same-protocol round-trip — never silently
/// dropped or mangled.
#[test]
fn unmapped_tool_choice_passes_through_unchanged() -> crate::gateway::model::error::Result<()> {
    let responses = adapter_for(ApiProtocol::Responses)?;
    let exotic = serde_json::json!({ "type": "allowed_tools", "mode": "auto", "tools": [] });
    let req = serde_json::json!({
        "model": "m",
        "input": "hi",
        "tool_choice": exotic,
    });
    let prompt = responses.parse_request(req).unwrap();
    assert_eq!(
        prompt.tool_choice, None,
        "an unmapped shape must not be force-fit into the canonical slot"
    );
    let rendered = responses.render_request(&prompt).unwrap();
    assert_eq!(
        rendered["tool_choice"], exotic,
        "an unmapped tool_choice must pass through verbatim"
    );
    Ok(())
}

// ===== Part C: typed tools (V3 function `strict` + provider-defined tools) =====

/// A prompt carrying exactly the given tool list (and nothing else interesting).
fn prompt_with_tools(tools: Vec<Tool>) -> Prompt {
    Prompt {
        model: "m".to_string(),
        system: None,
        system_provider_metadata: Default::default(),
        messages: vec![Message::text(Role::User, "hi")],
        tools,
        params: GenerationParams::default(),
        response_format: None,
        tool_choice: None,
        stream: false,
    }
}

/// Render a tool list through `protocol` and parse it back through the same
/// protocol — the same-protocol fidelity contract. Returns the recovered tools.
fn round_trip_tools(
    protocol: &ApiProtocol,
    tools: Vec<Tool>,
) -> crate::gateway::model::error::Result<Vec<Tool>> {
    let adapter = adapter_for(protocol.clone())?;
    let prompt = prompt_with_tools(tools);
    let rendered = adapter.render_request(&prompt).unwrap();
    Ok(adapter.parse_request(rendered)?.tools)
}

/// The raw `tools` JSON a protocol renders for a tool list (for native-shape
/// assertions).
fn rendered_tools_json(
    protocol: &ApiProtocol,
    tools: Vec<Tool>,
) -> crate::gateway::model::error::Result<serde_json::Value> {
    Ok(adapter_for(protocol.clone())?.render_request(&prompt_with_tools(tools))?["tools"].clone())
}

// --- function-tool `strict` ---

/// A function tool's `strict` flag survives a same-protocol round-trip on the
/// two protocols whose wire has a `strict` slot (Chat Completions, Responses).
#[test]
fn function_tool_strict_round_trips_on_openai_protocols() -> crate::gateway::model::error::Result<()>
{
    for protocol in &[ApiProtocol::ChatCompletions, ApiProtocol::Responses] {
        let tools = round_trip_tools(
            protocol,
            vec![Tool::Function {
                name: "get_weather".to_string(),
                description: Some("look up weather".to_string()),
                parameters: serde_json::json!({ "type": "object" }),
                strict: Some(true),
                provider_metadata: Default::default(),
            }],
        )?;
        assert_eq!(
            tools,
            vec![Tool::Function {
                name: "get_weather".to_string(),
                description: Some("look up weather".to_string()),
                parameters: serde_json::json!({ "type": "object" }),
                strict: Some(true),
                provider_metadata: Default::default(),
            }],
            "{protocol:?} must preserve function-tool strict"
        );
    }
    Ok(())
}

/// Chat Completions renders `strict` under `function`; Responses renders it flat.
#[test]
fn function_tool_strict_renders_in_native_position() -> crate::gateway::model::error::Result<()> {
    let tool = Tool::Function {
        name: "f".to_string(),
        description: None,
        parameters: serde_json::json!({ "type": "object" }),
        strict: Some(true),
        provider_metadata: Default::default(),
    };
    let chat = rendered_tools_json(&ApiProtocol::ChatCompletions, vec![tool.clone()])?;
    assert_eq!(chat[0]["type"], "function");
    assert_eq!(chat[0]["function"]["strict"], true);

    let responses = rendered_tools_json(&ApiProtocol::Responses, vec![tool])?;
    assert_eq!(responses[0]["type"], "function");
    assert_eq!(responses[0]["strict"], true);
    Ok(())
}

/// `strict` is omitted (not emitted as `false`/`null`) when unset.
#[test]
fn function_tool_strict_omitted_when_absent() -> crate::gateway::model::error::Result<()> {
    let tool = Tool::Function {
        name: "f".to_string(),
        description: None,
        parameters: serde_json::json!({ "type": "object" }),
        strict: None,
        provider_metadata: Default::default(),
    };
    let chat = rendered_tools_json(&ApiProtocol::ChatCompletions, vec![tool.clone()])?;
    assert!(
        chat[0]["function"].get("strict").is_none(),
        "absent strict must be omitted: {chat}"
    );
    let responses = rendered_tools_json(&ApiProtocol::Responses, vec![tool])?;
    assert!(
        responses[0].get("strict").is_none(),
        "absent strict must be omitted: {responses}"
    );
    Ok(())
}

/// Messages can use its default for non-strict tools. Explicit enforcement
/// remains required when requested by the canonical tool.
#[test]
fn function_tool_strict_projection_to_messages() -> crate::gateway::model::error::Result<()> {
    use bitrouter_ai::conversion::conversion_report::{
        ConversionDisposition, ConversionEffect, ConversionLocation, ConversionReason,
    };

    let protocol = ApiProtocol::Messages;
    let adapter = adapter_for(protocol.clone())?;
    let tool = |strict| Tool::Function {
        name: "get_weather".to_string(),
        description: Some("desc".to_string()),
        parameters: serde_json::json!({"type":"object"}),
        strict,
        provider_metadata: Default::default(),
    };
    let strict_prompt = prompt_with_tools(vec![tool(Some(true))]);
    let rendered = adapter.render_request(&strict_prompt)?;
    assert_eq!(rendered["tools"][0]["strict"], true);

    let mut non_strict_tool = tool(Some(false));
    if let Tool::Function {
        provider_metadata, ..
    } = &mut non_strict_tool
    {
        set_provider_metadata(
            provider_metadata,
            "anthropic",
            "toolExtra",
            serde_json::json!({"strict": true}),
        );
    }
    let non_strict_prompt = prompt_with_tools(vec![non_strict_tool]);
    let report =
        bitrouter_ai::conversion::admission::request_admission(&non_strict_prompt, &protocol);
    assert!(report.issues.is_empty());
    assert_eq!(report.admitted.len(), 1);
    assert_eq!(
        report.admitted[0].location,
        ConversionLocation::ToolDefinition { tool: 0 }
    );
    assert_eq!(
        report.admitted[0].reason,
        ConversionReason::FunctionStrictDisabledByDefault
    );
    assert_eq!(
        report.admitted[0].effect,
        ConversionEffect::EquivalentRepresentation
    );
    assert_eq!(report.admitted[0].disposition, ConversionDisposition::Allow);

    let rendered = adapter.render_request(&non_strict_prompt)?;
    assert!(rendered["tools"][0].get("strict").is_none());
    assert_eq!(adapter.parse_request(rendered)?.tools, vec![tool(None)]);
    Ok(())
}
// --- provider-defined tools: same-protocol round-trips ---

/// Every Responses server tool round-trips losslessly (id `openai.<type>` +
/// verbatim args), covering the full documented set.
#[test]
fn responses_provider_defined_tools_round_trip() -> crate::gateway::model::error::Result<()> {
    let cases = vec![
        Tool::ProviderDefined {
            id: "openai.web_search_preview".to_string(),
            name: "web_search_preview".to_string(),
            args: serde_json::json!({ "search_context_size": "high" }),
            provider_metadata: Default::default(),
        },
        Tool::ProviderDefined {
            id: "openai.code_interpreter".to_string(),
            name: "code_interpreter".to_string(),
            args: serde_json::json!({ "container": { "type": "auto" } }),
            provider_metadata: Default::default(),
        },
        Tool::ProviderDefined {
            id: "openai.file_search".to_string(),
            name: "file_search".to_string(),
            args: serde_json::json!({ "vector_store_ids": ["vs_1"], "max_num_results": 5 }),
            provider_metadata: Default::default(),
        },
        Tool::ProviderDefined {
            id: "openai.image_generation".to_string(),
            name: "image_generation".to_string(),
            args: serde_json::json!({ "quality": "high" }),
            provider_metadata: Default::default(),
        },
        Tool::ProviderDefined {
            id: "openai.computer_use_preview".to_string(),
            name: "computer_use_preview".to_string(),
            args: serde_json::json!({ "display_width": 1024, "display_height": 768, "environment": "browser" }),
            provider_metadata: Default::default(),
        },
    ];
    for tool in cases {
        let round_tripped = round_trip_tools(&ApiProtocol::Responses, vec![tool.clone()])?;
        assert_eq!(round_tripped, vec![tool.clone()], "round-trip for {tool:?}");
    }
    Ok(())
}

/// Responses renders a server tool flat as `{type:<tool>, …args}`.
#[test]
fn responses_provider_defined_renders_flat_native_shape() -> crate::gateway::model::error::Result<()>
{
    let rendered = rendered_tools_json(
        &ApiProtocol::Responses,
        vec![Tool::ProviderDefined {
            id: "openai.web_search_preview".to_string(),
            name: "web_search_preview".to_string(),
            args: serde_json::json!({ "search_context_size": "low" }),
            provider_metadata: Default::default(),
        }],
    )?;
    assert_eq!(rendered[0]["type"], "web_search_preview");
    assert_eq!(rendered[0]["search_context_size"], "low");
    // No function-only keys leak onto a server tool.
    assert!(rendered[0].get("parameters").is_none());
    Ok(())
}

/// Codex 0.145+ groups multi-agent functions in a Responses namespace tool.
/// Its explicit name is distinct from the `namespace` type and is required by
/// the Codex backend, so same-protocol routing must preserve it.
#[test]
fn responses_namespace_tool_round_trips_explicit_name() -> crate::gateway::model::error::Result<()>
{
    let request = serde_json::json!({
        "model": "m",
        "input": "hi",
        "tools": [{
            "type": "namespace",
            "name": "multi_agent_v1",
            "description": "Tools for spawning and managing sub-agents.",
            "tools": [{
                "type": "function",
                "name": "spawn_agent",
                "parameters": { "type": "object" }
            }]
        }]
    });
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let prompt = adapter.parse_request(request).unwrap();
    let rendered = adapter.render_request(&prompt).unwrap();
    let namespace = &rendered["tools"][0];

    assert_eq!(namespace["type"], "namespace");
    assert_eq!(namespace["name"], "multi_agent_v1");
    assert_eq!(
        namespace["description"],
        "Tools for spawning and managing sub-agents."
    );
    assert_eq!(namespace["tools"][0]["name"], "spawn_agent");
    Ok(())
}

/// Every Anthropic server tool round-trips losslessly (an `anthropic.<version>`
/// id with a stable `name` and verbatim args), covering web search, code
/// execution, and computer use.
#[test]
fn messages_provider_defined_tools_round_trip() -> crate::gateway::model::error::Result<()> {
    let cases = vec![
        Tool::ProviderDefined {
            id: "anthropic.web_search_20250305".to_string(),
            name: "web_search".to_string(),
            args: serde_json::json!({ "max_uses": 5 }),
            provider_metadata: Default::default(),
        },
        Tool::ProviderDefined {
            id: "anthropic.code_execution_20250522".to_string(),
            name: "code_execution".to_string(),
            args: serde_json::json!({}),
            provider_metadata: Default::default(),
        },
        Tool::ProviderDefined {
            id: "anthropic.computer_20250124".to_string(),
            name: "computer".to_string(),
            args: serde_json::json!({ "display_width_px": 1024, "display_height_px": 768 }),
            provider_metadata: Default::default(),
        },
    ];
    for tool in cases {
        let round_tripped = round_trip_tools(&ApiProtocol::Messages, vec![tool.clone()])?;
        assert_eq!(round_tripped, vec![tool.clone()], "round-trip for {tool:?}");
    }
    Ok(())
}

/// Anthropic renders a server tool as `{type:<version>, name, …args}`.
#[test]
fn messages_provider_defined_renders_versioned_native_shape()
-> crate::gateway::model::error::Result<()> {
    let rendered = rendered_tools_json(
        &ApiProtocol::Messages,
        vec![Tool::ProviderDefined {
            id: "anthropic.web_search_20250305".to_string(),
            name: "web_search".to_string(),
            args: serde_json::json!({ "max_uses": 3 }),
            provider_metadata: Default::default(),
        }],
    )?;
    assert_eq!(rendered[0]["type"], "web_search_20250305");
    assert_eq!(rendered[0]["name"], "web_search");
    assert_eq!(rendered[0]["max_uses"], 3);
    Ok(())
}

/// A Responses array mixing a function tool and a server tool keeps both, in
/// order, with the function/provider split intact.
#[test]
fn responses_mixed_function_and_server_tools_round_trip() -> crate::gateway::model::error::Result<()>
{
    let tools = vec![
        Tool::Function {
            name: "get_weather".to_string(),
            description: None,
            parameters: serde_json::json!({ "type": "object" }),
            strict: Some(true),
            provider_metadata: Default::default(),
        },
        Tool::ProviderDefined {
            id: "openai.web_search_preview".to_string(),
            name: "web_search_preview".to_string(),
            args: serde_json::json!({ "search_context_size": "high" }),
            provider_metadata: Default::default(),
        },
    ];
    let round_tripped = round_trip_tools(&ApiProtocol::Responses, tools.clone())?;
    assert_eq!(round_tripped, tools);
    Ok(())
}

// --- provider-defined tools: cross-protocol faithful passthrough ---

/// Documented cross-protocol behavior: a provider-defined tool routed to a
/// *different* provider's wire is **preserved verbatim** in its source-native
/// shape (so the upstream decides), never silently dropped and never lossily
/// "translated". Concretely, an Anthropic `web_search_20250305` rendered onto a
/// Responses (OpenAI) request still arrives as `{type:"web_search_20250305",
/// name:"web_search", …}` — and a Responses parser, treating any non-`function`
/// type as a server tool, recovers it with its original `anthropic.*` id intact.
#[test]
fn provider_defined_tool_cross_protocol_is_excluded() -> crate::gateway::model::error::Result<()> {
    let source = prompt_with_tools(vec![Tool::ProviderDefined {
        id: "anthropic.web_search_20250305".into(),
        name: "web_search".into(),
        args: serde_json::json!({"max_uses":5}),
        provider_metadata: Default::default(),
    }]);
    let original = source.clone();
    let report = request_projection_report(ApiProtocol::Responses, &source)?;
    assert_eq!(
        report.issues[0].location,
        bitrouter_ai::conversion::conversion_report::ConversionLocation::ToolDefinition { tool: 0 }
    );
    assert_eq!(source, original);
    Ok(())
}

/// Foreign native tool definitions are excluded when no target-native translation is classified.
#[test]
fn provider_defined_tool_cross_protocol_onto_anthropic_is_excluded()
-> crate::gateway::model::error::Result<()> {
    let source = prompt_with_tools(vec![Tool::ProviderDefined {
        id: "openai.web_search_preview".into(),
        name: "web_search_preview".into(),
        args: serde_json::json!({"search_context_size":"high"}),
        provider_metadata: Default::default(),
    }]);
    let original = source.clone();
    let report = request_projection_report(ApiProtocol::Messages, &source)?;
    assert_eq!(
        report.issues[0].location,
        bitrouter_ai::conversion::conversion_report::ConversionLocation::ToolDefinition { tool: 0 }
    );
    assert_eq!(source, original);
    Ok(())
}

/// A provider-defined declaration has no Chat request representation; refuse its omission.
#[test]
fn provider_defined_tool_omission_refuses_chat_projection()
-> crate::gateway::model::error::Result<()> {
    let source = prompt_with_tools(vec![Tool::ProviderDefined {
        id: "openai.web_search_preview".into(),
        name: "web_search_preview".into(),
        args: serde_json::json!({"search_context_size":"low"}),
        provider_metadata: Default::default(),
    }]);
    let original = source.clone();
    let report = request_projection_report(ApiProtocol::ChatCompletions, &source)?;
    assert_eq!(
        report.issues[0].location,
        bitrouter_ai::conversion::conversion_report::ConversionLocation::ToolDefinition { tool: 0 }
    );
    assert_eq!(source, original);
    Ok(())
}

/// A mixed Responses tool list must not lose server/namespace tools when projected to Chat.
#[test]
fn responses_server_tools_refuse_chat_omission() -> crate::gateway::model::error::Result<()> {
    let responses_req = serde_json::json!({
        "model": "m",
        "input": [{ "role": "user", "content": "hi" }],
        "tools": [
            { "type": "function", "name": "exec_command", "parameters": { "type": "object" } },
            { "type": "web_search", "external_web_access": true },
            { "type": "namespace", "name": "multi_agent_v1", "tools": [], "description": "x" }
        ]
    });
    let prompt = adapter_for(ApiProtocol::Responses)?.parse_request(responses_req)?;
    let original = prompt.clone();
    let report = request_projection_report(ApiProtocol::ChatCompletions, &prompt)?;
    assert!(report.issues.iter().all(|issue| issue.reason
        == bitrouter_ai::conversion::conversion_report::ConversionReason::ProviderToolDefinitionUnrepresentable));
    assert_eq!(prompt, original);
    Ok(())
}

/// A mixed Messages tool list must not lose its provider-defined declaration on Chat.
#[test]
fn messages_server_tools_refuse_chat_omission() -> crate::gateway::model::error::Result<()> {
    let messages_req = serde_json::json!({
        "model": "m",
        "max_tokens": 100,
        "messages": [{ "role": "user", "content": "hi" }],
        "tools": [
            { "name": "get_weather", "input_schema": { "type": "object" } },
            { "type": "web_search_20250305", "name": "web_search", "max_uses": 3 }
        ]
    });
    let prompt = adapter_for(ApiProtocol::Messages)?.parse_request(messages_req)?;
    let original = prompt.clone();
    let report = request_projection_report(ApiProtocol::ChatCompletions, &prompt)?;
    assert!(report.issues.iter().all(|issue| issue.reason
        == bitrouter_ai::conversion::conversion_report::ConversionReason::ProviderToolDefinitionUnrepresentable));
    assert_eq!(prompt, original);
    Ok(())
}

/// The canonical `Tool` enum uses an internal `type` tag (`function` /
/// `provider_defined`) — a compact, self-describing IR serialization.
#[test]
fn tool_serde_uses_type_tag() {
    let function = serde_json::to_value(Tool::Function {
        name: "f".to_string(),
        description: None,
        parameters: serde_json::json!({}),
        strict: None,
        provider_metadata: Default::default(),
    })
    .unwrap();
    assert_eq!(function["type"], "function");
    // Absent optionals are omitted (no JSON null).
    assert!(function.get("description").is_none());
    assert!(function.get("strict").is_none());

    let provider = serde_json::to_value(Tool::ProviderDefined {
        id: "openai.web_search_preview".to_string(),
        name: "web_search_preview".to_string(),
        args: serde_json::json!({}),
        provider_metadata: Default::default(),
    })
    .unwrap();
    assert_eq!(provider["type"], "provider_defined");
    assert_eq!(provider["id"], "openai.web_search_preview");
}

// ===== Source (web-search citations) — V3 LanguageModelV3Source parity =====

/// Collect every `Content::Source` from a result's content, in order.
fn sources_of(content: &[Content]) -> Vec<&Source> {
    content
        .iter()
        .filter_map(|c| match c {
            Content::Source { source, .. } => Some(source),
            _ => None,
        })
        .collect()
}

/// The canonical `Source` IR uses an internal `source_type` tag and round-trips
/// through serde for both the URL and document variants.
#[test]
fn source_serde_round_trips_both_variants() {
    let url = Content::Source {
        source: Source::Url {
            id: "https://example.invalid/a#0".to_string(),
            url: "https://example.invalid/a".to_string(),
            title: Some("A".to_string()),
        },
        provider_metadata: Default::default(),
    };
    let v = serde_json::to_value(&url).unwrap();
    assert_eq!(v["type"], "source");
    assert_eq!(v["source"]["source_type"], "url");
    assert_eq!(v["source"]["url"], "https://example.invalid/a");
    assert_eq!(url, serde_json::from_value(v).unwrap());

    let doc = Content::Source {
        source: Source::Document {
            id: "report.pdf#0".to_string(),
            media_type: "application/pdf".to_string(),
            title: "report.pdf".to_string(),
            filename: Some("report.pdf".to_string()),
        },
        provider_metadata: Default::default(),
    };
    let v = serde_json::to_value(&doc).unwrap();
    assert_eq!(v["source"]["source_type"], "document");
    assert_eq!(v["source"]["media_type"], "application/pdf");
    assert_eq!(doc, serde_json::from_value(v).unwrap());

    // An absent URL title is omitted entirely (no JSON null) per the IR rule.
    let no_title = serde_json::to_value(&Content::Source {
        source: Source::Url {
            id: "x".to_string(),
            url: "https://example.invalid/x".to_string(),
            title: None,
        },
        provider_metadata: Default::default(),
    })
    .unwrap();
    assert!(no_title["source"].get("title").is_none());
}

/// Chat Completions: a `message.annotations[]` `url_citation` is lifted into a
/// `Content::Source` on parse and re-attached at the same location on render —
/// a same-protocol citation round-trip.
#[test]
fn chat_completions_url_citation_round_trip() {
    let adapter = chat_completions::ChatCompletionsAdapter;
    let provider_resp = serde_json::json!({
        "id": "chatcmpl-1",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": "see source",
                "annotations": [{
                    "type": "url_citation",
                    "url_citation": {
                        "url": "https://example.invalid/doc",
                        "title": "Doc",
                        "start_index": 0,
                        "end_index": 10
                    }
                }]
            },
            "finish_reason": "stop"
        }]
    });
    let result = adapter.parse_response(provider_resp).unwrap();
    let sources = sources_of(&result.content);
    assert_eq!(sources.len(), 1, "one url citation parsed into a Source");
    match sources[0] {
        Source::Url { url, title, id } => {
            assert_eq!(url, "https://example.invalid/doc");
            assert_eq!(title.as_deref(), Some("Doc"));
            // The wire carried no id; one is synthesized from url + index.
            assert_eq!(id, "https://example.invalid/doc#0");
        }
        other => panic!("expected url source, got {other:?}"),
    }

    // Render back: the citation reappears under `message.annotations[]`.
    let prompt = sample_prompt();
    let rendered = adapter
        .render_response(&result, &prompt, "chatcmpl-1")
        .unwrap();
    let ann = &rendered["choices"][0]["message"]["annotations"][0];
    assert_eq!(ann["type"], "url_citation");
    assert_eq!(ann["url_citation"]["url"], "https://example.invalid/doc");
    assert_eq!(ann["url_citation"]["title"], "Doc");

    // And a re-parse of the rendered body recovers the same Source.
    let reparsed = adapter.parse_response(rendered).unwrap();
    assert_eq!(sources_of(&reparsed.content), sources_of(&result.content));
}

/// Anthropic: both citation shapes — a text block's `citations[]`
/// (`web_search_result_location`) and a `web_search_tool_result` block's
/// `content[]` (`web_search_result`) — are lifted into `Content::Source` parts,
/// and render re-attaches them as a `web_search_tool_result` block.
#[test]
fn messages_citations_round_trip_both_shapes() {
    let adapter = messages::MessagesAdapter;
    let provider_resp = serde_json::json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "content": [
            {
                "type": "text",
                "text": "cited",
                "citations": [{
                    "type": "web_search_result_location",
                    "url": "https://example.invalid/inline",
                    "title": "Inline",
                    "cited_text": "snippet",
                    "encrypted_index": "abc"
                }]
            },
            {
                "type": "web_search_tool_result",
                "tool_use_id": "srvtoolu_x",
                "content": [
                    { "type": "web_search_result", "url": "https://example.invalid/r1", "title": "R1" },
                    { "type": "web_search_result", "url": "https://example.invalid/r2", "title": "R2" }
                ]
            }
        ],
        "stop_reason": "end_turn",
        "usage": { "input_tokens": 1, "output_tokens": 1 }
    });
    let result = adapter.parse_response(provider_resp).unwrap();
    let sources = sources_of(&result.content);
    assert_eq!(sources.len(), 3, "inline citation + 2 search results");
    // Ids are unique across blocks (running index): inline is #0, results #1/#2.
    let ids: Vec<&str> = sources
        .iter()
        .map(|s| match s {
            Source::Url { id, .. } => id.as_str(),
            Source::Document { id, .. } => id.as_str(),
        })
        .collect();
    assert_eq!(
        ids,
        vec![
            "https://example.invalid/inline#0",
            "https://example.invalid/r1#1",
            "https://example.invalid/r2#2"
        ]
    );

    // Render: a single `web_search_tool_result` block carries every URL source.
    let prompt = sample_prompt();
    let rendered = adapter.render_response(&result, &prompt, "msg_1").unwrap();
    let blocks = rendered["content"].as_array().unwrap();
    let wstr = blocks
        .iter()
        .find(|b| b["type"] == "web_search_tool_result")
        .expect("a web_search_tool_result block was rendered");
    let entries = wstr["content"].as_array().unwrap();
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0]["type"], "web_search_result");
    assert_eq!(entries[0]["url"], "https://example.invalid/inline");

    // Re-parse recovers all three sources (now all from the result block).
    let reparsed = adapter.parse_response(rendered).unwrap();
    assert_eq!(sources_of(&reparsed.content).len(), 3);
}

/// Anthropic MUST-FIX: a response carrying BOTH a `server_tool_use` and its
/// `web_search_tool_result` renders a VALID paired wire — the originating call's
/// real id is reused as the result block's `tool_use_id` (same-protocol reuse,
/// no second `server_tool_use` is synthesized). A client echoing this assistant
/// turn into a follow-up must not see an orphan call/result.
#[test]
fn messages_web_search_pair_reuses_real_id() {
    let adapter = messages::MessagesAdapter;
    // Upstream: a `server_tool_use` call followed by its result block.
    let provider_resp = serde_json::json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "content": [
            { "type": "server_tool_use", "id": "srvtoolu_real", "name": "web_search", "input": { "query": "q" } },
            {
                "type": "web_search_tool_result",
                "tool_use_id": "srvtoolu_real",
                "content": [
                    { "type": "web_search_result", "url": "https://example.invalid/r1", "title": "R1" }
                ]
            }
        ],
        "stop_reason": "end_turn",
        "usage": { "input_tokens": 1, "output_tokens": 1 }
    });
    let parsed = adapter.parse_response(provider_resp).unwrap();
    let rendered = adapter
        .render_response(&parsed, &sample_prompt(), "msg_1")
        .unwrap();
    let blocks = rendered["content"].as_array().unwrap();
    // Exactly one `server_tool_use` (the real one) — no synthesized duplicate.
    let server_calls: Vec<&serde_json::Value> = blocks
        .iter()
        .filter(|b| b["type"] == "server_tool_use")
        .collect();
    assert_eq!(
        server_calls.len(),
        1,
        "no duplicate server_tool_use synthesized"
    );
    let call_id = server_calls[0]["id"].as_str().unwrap();
    let result = blocks
        .iter()
        .find(|b| b["type"] == "web_search_tool_result")
        .expect("a web_search_tool_result block was rendered");
    // The pair correlates: the result's tool_use_id == the call's real id.
    assert_eq!(call_id, "srvtoolu_real");
    assert_eq!(
        result["tool_use_id"].as_str().unwrap(),
        call_id,
        "result block reuses the originating server_tool_use id"
    );
}

/// Anthropic MUST-FIX (mixed wire): when an inline-cited text block's `Source`
/// precedes the `server_tool_use` in canonical order, the render must still
/// reuse the REAL call id (not synthesize a second pair that would orphan the
/// real `server_tool_use`). Exactly one `server_tool_use` is emitted and its id
/// equals the single result block's `tool_use_id`.
#[test]
fn messages_web_search_pair_no_orphan_with_inline_citation() {
    let adapter = messages::MessagesAdapter;
    let provider_resp = serde_json::json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "content": [
            {
                "type": "text",
                "text": "cited",
                "citations": [{
                    "type": "web_search_result_location",
                    "url": "https://example.invalid/inline",
                    "title": "Inline",
                    "cited_text": "snippet",
                    "encrypted_index": "abc"
                }]
            },
            { "type": "server_tool_use", "id": "srvtoolu_real", "name": "web_search", "input": { "query": "q" } },
            {
                "type": "web_search_tool_result",
                "tool_use_id": "srvtoolu_real",
                "content": [
                    { "type": "web_search_result", "url": "https://example.invalid/r1", "title": "R1" }
                ]
            }
        ],
        "stop_reason": "end_turn",
        "usage": { "input_tokens": 1, "output_tokens": 1 }
    });
    let parsed = adapter.parse_response(provider_resp).unwrap();
    let rendered = adapter
        .render_response(&parsed, &sample_prompt(), "msg_1")
        .unwrap();
    let blocks = rendered["content"].as_array().unwrap();
    // Exactly one server_tool_use (the real one): no synthesized duplicate, so
    // no orphan call.
    let server_calls: Vec<&serde_json::Value> = blocks
        .iter()
        .filter(|b| b["type"] == "server_tool_use")
        .collect();
    assert_eq!(
        server_calls.len(),
        1,
        "no orphaned/duplicate server_tool_use"
    );
    assert_eq!(server_calls[0]["id"], "srvtoolu_real");
    // Exactly one result block, pairing with the real call id; it carries every
    // URL source (the inline one + the result hit).
    let results: Vec<&serde_json::Value> = blocks
        .iter()
        .filter(|b| b["type"] == "web_search_tool_result")
        .collect();
    assert_eq!(
        results.len(),
        1,
        "all sources collapse into one result block"
    );
    assert_eq!(results[0]["tool_use_id"], "srvtoolu_real");
    assert_eq!(results[0]["content"].as_array().unwrap().len(), 2);
}

/// Responses: an `output_text` part's `annotations[]` — a `url_citation` and a
/// `file_citation` — are lifted into `Content::Source` parts (URL + document)
/// and re-attached on render.
#[test]
fn responses_annotations_round_trip_url_and_document() {
    let adapter = responses::ResponsesAdapter;
    let provider_resp = serde_json::json!({
        "id": "resp_1",
        "object": "response",
        "status": "completed",
        "output": [{
            "type": "message",
            "role": "assistant",
            "content": [{
                "type": "output_text",
                "text": "answer",
                "annotations": [
                    { "type": "url_citation", "url": "https://example.invalid/u", "title": "U" },
                    { "type": "file_citation", "filename": "report.txt", "file_id": "file_1", "index": 3 }
                ]
            }]
        }]
    });
    let result = adapter.parse_response(provider_resp).unwrap();
    let sources = sources_of(&result.content);
    assert_eq!(sources.len(), 2);
    assert!(matches!(sources[0], Source::Url { .. }));
    match sources[1] {
        Source::Document {
            media_type,
            title,
            filename,
            ..
        } => {
            assert_eq!(media_type, "text/plain");
            assert_eq!(title, "report.txt");
            assert_eq!(filename.as_deref(), Some("report.txt"));
        }
        other => panic!("expected document source, got {other:?}"),
    }

    let prompt = sample_prompt();
    let rendered = adapter.render_response(&result, &prompt, "resp_1").unwrap();
    let anns = rendered["output"][0]["content"][0]["annotations"]
        .as_array()
        .unwrap();
    assert_eq!(anns.len(), 2);
    assert_eq!(anns[0]["type"], "url_citation");
    assert_eq!(anns[0]["url"], "https://example.invalid/u");
    assert_eq!(anns[1]["type"], "file_citation");
    assert_eq!(anns[1]["filename"], "report.txt");

    // The URL source re-parses identically; the document source survives as a
    // document citation (its provider file_id is a documented drop).
    let reparsed = adapter.parse_response(rendered).unwrap();
    assert_eq!(sources_of(&reparsed.content).len(), 2);
}

/// Streaming, Chat decode: `delta.annotations[]` surfaces as a
/// `StreamPart::Source`, and the Chat encoder re-attaches it on the wire — a
/// live decode + live re-encode for the same protocol.
#[test]
fn chat_completions_streams_and_reencodes_source() {
    let adapter = chat_completions::ChatCompletionsAdapter;
    let mut decoder = adapter.stream_decoder();
    let event = SseEvent {
        event: None,
        data: serde_json::json!({
            "id": "chatcmpl-1",
            "choices": [{
                "index": 0,
                "delta": {
                    "annotations": [{
                        "type": "url_citation",
                        "url_citation": { "url": "https://example.invalid/s", "title": "S" }
                    }]
                }
            }]
        })
        .to_string(),
    };
    let parts = decoder.decode(&event).unwrap();
    let src = parts
        .iter()
        .find_map(|p| match p {
            StreamPart::Source { source, .. } => Some(source.clone()),
            _ => None,
        })
        .expect("decoded a StreamPart::Source from delta.annotations");

    // Re-encode the decoded source: it reappears as a `delta.annotations` chunk.
    let mut encoder = adapter.stream_encoder("chatcmpl-1", "m");
    let frames = encoder
        .encode(&StreamPart::Source {
            source: src,
            provider_metadata: Default::default(),
        })
        .unwrap();
    let frame = frames
        .first()
        .expect("encoder emitted a frame for the source");
    let SseFrame::Event { data, .. } = frame else {
        panic!("expected an SSE event frame");
    };
    let chunk: serde_json::Value = serde_json::from_str(data).unwrap();
    let ann = &chunk["choices"][0]["delta"]["annotations"][0];
    assert_eq!(ann["type"], "url_citation");
    assert_eq!(ann["url_citation"]["url"], "https://example.invalid/s");
}

/// Streaming, Anthropic: a `web_search_tool_result` content block decodes to a
/// `StreamPart::Source`, which the Messages encoder re-emits as the same block —
/// a live streamed-citation round-trip on the Anthropic wire.
#[test]
fn messages_streams_and_reencodes_source() -> crate::gateway::model::error::Result<()> {
    let adapter = messages::MessagesAdapter;
    let mut decoder = adapter.stream_decoder();
    let event = SseEvent {
        event: Some("content_block_start".to_string()),
        data: serde_json::json!({
            "type": "content_block_start",
            "index": 2,
            "content_block": {
                "type": "web_search_tool_result",
                "tool_use_id": "srvtoolu_x",
                "content": [
                    { "type": "web_search_result", "url": "https://example.invalid/s", "title": "S" }
                ]
            }
        })
        .to_string(),
    };
    let parts = decoder.decode(&event).unwrap();
    let src = parts
        .iter()
        .find_map(|p| match p {
            StreamPart::Source { source, .. } => Some(source.clone()),
            _ => None,
        })
        .expect("decoded a StreamPart::Source from a streamed web_search_tool_result");
    match &src {
        Source::Url { url, title, .. } => {
            assert_eq!(url, "https://example.invalid/s");
            assert_eq!(title.as_deref(), Some("S"));
        }
        other => panic!("expected url source, got {other:?}"),
    }

    // Re-encode: the Messages encoder buffers streamed citations and flushes
    // them as one collapsed `server_tool_use` ↔ `web_search_tool_result` pair at
    // terminal. The `Source` part alone emits no result block (it is buffered);
    // the terminal `Finish` triggers the flush.
    let mut encoder = adapter.stream_encoder("msg_1", "m");
    let buffered = encoder
        .encode(&StreamPart::Source {
            source: src,
            provider_metadata: Default::default(),
        })
        .unwrap();
    assert!(
        !buffered.iter().any(|f| match f {
            SseFrame::Event { data, .. } => {
                let v: serde_json::Value = serde_json::from_str(data).unwrap();
                v["content_block"]["type"] == "web_search_tool_result"
            }
            _ => false,
        }),
        "the source is buffered, not emitted as its own block yet"
    );
    let frames = encoder.encode(&observed_fixture_usage_part())?;
    assert!(!frames.iter().any(|frame| matches!(frame,
        SseFrame::Event { event: Some(name), .. } if name == "message_stop"
    )));
    let frames = encoder
        .encode(&StreamPart::Finish {
            reason: FinishReason::Stop,
        })
        .unwrap();
    // Collect the synthesized pair's blocks and assert the wire is a VALID pair:
    // a `server_tool_use` and a `web_search_tool_result` sharing one id.
    let server_tool_id = frames.iter().find_map(|f| match f {
        SseFrame::Event { data, .. } => {
            let v: serde_json::Value = serde_json::from_str(data).unwrap();
            (v["content_block"]["type"] == "server_tool_use")
                .then(|| v["content_block"]["id"].as_str().unwrap().to_string())
        }
        _ => None,
    });
    let result_tool_use_id = frames.iter().find_map(|f| match f {
        SseFrame::Event { data, .. } => {
            let v: serde_json::Value = serde_json::from_str(data).unwrap();
            (v["content_block"]["type"] == "web_search_tool_result"
                && v["content_block"]["content"][0]["url"] == "https://example.invalid/s")
                .then(|| {
                    v["content_block"]["tool_use_id"]
                        .as_str()
                        .unwrap()
                        .to_string()
                })
        }
        _ => None,
    });
    let server_tool_id =
        server_tool_id.expect("encoder emitted a synthesized server_tool_use block");
    let result_tool_use_id =
        result_tool_use_id.expect("encoder emitted the paired web_search_tool_result block");
    assert_eq!(
        server_tool_id, result_tool_use_id,
        "the streamed pair shares one tool_use_id (valid wire)"
    );
    Ok(())
}

/// A `response.output_text.annotation.added` event decodes to a
/// `StreamPart::Source`,
/// and the Responses encoder re-emits it as the same annotation event — a live
/// streamed-citation round-trip on the Responses wire.
#[test]
fn responses_streams_and_reencodes_annotation() {
    let adapter = responses::ResponsesAdapter;
    let mut decoder = adapter.stream_decoder();
    let event = SseEvent {
        event: Some("response.output_text.annotation.added".to_string()),
        data: serde_json::json!({
            "type": "response.output_text.annotation.added",
            "item_id": "msg_1",
            "output_index": 0,
            "content_index": 0,
            "annotation_index": 0,
            "annotation": {
                "type": "url_citation",
                "url": "https://example.invalid/s",
                "title": "S",
                "start_index": 0,
                "end_index": 5
            }
        })
        .to_string(),
    };
    let parts = decoder.decode(&event).unwrap();
    let src = parts
        .iter()
        .find_map(|p| match p {
            StreamPart::Source { source, .. } => Some(source.clone()),
            _ => None,
        })
        .expect("decoded a StreamPart::Source from response.output_text.annotation.added");
    match &src {
        Source::Url { url, title, .. } => {
            assert_eq!(url, "https://example.invalid/s");
            assert_eq!(title.as_deref(), Some("S"));
        }
        other => panic!("expected url source, got {other:?}"),
    }

    // Re-encode the decoded source: it reappears as a
    // `response.output_text.annotation.added` event with the same citation.
    let mut encoder = adapter.stream_encoder("resp_1", "m");
    let frames = encoder
        .encode(&StreamPart::Source {
            source: src,
            provider_metadata: Default::default(),
        })
        .unwrap();
    let ann = frames
        .iter()
        .find_map(|f| match f {
            SseFrame::Event { data, .. } => {
                let v: serde_json::Value = serde_json::from_str(data).unwrap();
                (v["type"] == "response.output_text.annotation.added")
                    .then_some(v["annotation"].clone())
            }
            _ => None,
        })
        .expect("encoder re-emitted a response.output_text.annotation.added event");
    assert_eq!(ann["type"], "url_citation");
    assert_eq!(ann["url"], "https://example.invalid/s");
    assert_eq!(ann["title"], "S");
}

// ===== per-part provider_metadata (V3 providerMetadata / providerOptions) =====

/// Read the `anthropic.cacheControl` object out of a part's provider metadata.
fn anthropic_cache_control(meta: &ProviderMetadata) -> Option<&serde_json::Value> {
    meta.get("anthropic")?.get("cacheControl")
}

/// An ephemeral cache-control breakpoint, as Anthropic spells it on the wire.
fn ephemeral() -> serde_json::Value {
    serde_json::json!({ "type": "ephemeral" })
}

/// Anthropic `cache_control` on a request text block survives a full
/// same-protocol round-trip (parse → render), landing back on the rendered block
/// as a `cache_control` field. This is prompt caching — the breakpoint must be
/// reproduced exactly or the cache boundary moves.
#[test]
fn messages_cache_control_on_text_block_round_trips() {
    let adapter = messages::MessagesAdapter;
    let body = serde_json::json!({
        "model": "claude-3-5-sonnet",
        "max_tokens": 64,
        "messages": [{
            "role": "user",
            "content": [{
                "type": "text",
                "text": "cache me",
                "cache_control": { "type": "ephemeral" },
            }],
        }],
    });
    let prompt = adapter.parse_request(body).unwrap();
    // It landed in the canonical slot under the anthropic namespace.
    let user = prompt
        .messages
        .iter()
        .find(|m| m.role == Role::User)
        .unwrap();
    match &user.content[0] {
        Content::Text {
            provider_metadata, ..
        } => assert_eq!(
            anthropic_cache_control(provider_metadata),
            Some(&ephemeral())
        ),
        other => panic!("expected text content, got {other:?}"),
    }
    // And it renders back onto the Anthropic text block.
    let rendered = adapter.render_request(&prompt).unwrap();
    let block = &rendered["messages"][0]["content"][0];
    assert_eq!(block["type"], "text");
    assert_eq!(block["cache_control"], ephemeral());
}

/// Anthropic tool-level `cache_control` (the "cache the whole tools array"
/// pattern) round-trips: lifted off the tool on parse, rendered back on the tool.
#[test]
fn messages_cache_control_on_tool_round_trips() {
    let adapter = messages::MessagesAdapter;
    let body = serde_json::json!({
        "model": "claude-3-5-sonnet",
        "max_tokens": 64,
        "messages": [{ "role": "user", "content": "hi" }],
        "tools": [{
            "name": "get_weather",
            "description": "weather",
            "input_schema": { "type": "object" },
            "cache_control": { "type": "ephemeral" },
        }],
    });
    let prompt = adapter.parse_request(body).unwrap();
    match &prompt.tools[0] {
        Tool::Function {
            provider_metadata, ..
        } => assert_eq!(
            anthropic_cache_control(provider_metadata),
            Some(&ephemeral())
        ),
        other => panic!("expected function tool, got {other:?}"),
    }
    let rendered = adapter.render_request(&prompt).unwrap();
    assert_eq!(rendered["tools"][0]["cache_control"], ephemeral());
    // The breakpoint did NOT leak into the tool's `input_schema` / args.
    assert!(
        rendered["tools"][0]["input_schema"]
            .get("cache_control")
            .is_none()
    );
}

/// A client function tool's unmodelled wire fields survive a same-protocol
/// round-trip. `defer_loading` is the expensive instance: a request pairing a
/// `tool_search_tool_*` entry with deferred tools reaches the upstream with the
/// search tool intact, so dropping the flags leaves every definition eagerly
/// loaded — the caller silently loses the whole saving the feature exists for.
/// <https://platform.claude.com/docs/en/agents-and-tools/tool-use/tool-search-tool>
#[test]
fn messages_defer_loading_on_tool_round_trips() {
    let adapter = messages::MessagesAdapter;
    let body = serde_json::json!({
        "model": "claude-3-5-sonnet",
        "max_tokens": 64,
        "messages": [{ "role": "user", "content": "hi" }],
        "tools": [
            {
                "type": "tool_search_tool_regex_20251119",
                "name": "tool_search_tool_regex",
            },
            {
                "name": "get_weather",
                "description": "weather",
                "input_schema": { "type": "object" },
                "defer_loading": true,
                "input_examples": [{ "location": "SF" }],
            },
        ],
    });
    let prompt = adapter.parse_request(body).unwrap();
    let rendered = adapter.render_request(&prompt).unwrap();

    // The server tool is untouched — it is the one tool that must NOT defer.
    assert_eq!(
        rendered["tools"][0]["type"],
        "tool_search_tool_regex_20251119"
    );
    // And the deferred client tool kept both optional properties.
    let deferred = &rendered["tools"][1];
    assert_eq!(deferred["name"], "get_weather");
    assert_eq!(deferred["defer_loading"], serde_json::json!(true));
    assert_eq!(
        deferred["input_examples"],
        serde_json::json!([{ "location": "SF" }])
    );
    // The residual fields did not leak into the schema.
    assert!(deferred["input_schema"].get("defer_loading").is_none());
}

/// The residual-field slot composes with a tool-level cache breakpoint: both
/// ride the same `anthropic` namespace and both render back onto the tool.
#[test]
fn messages_tool_extra_and_cache_control_compose() {
    let adapter = messages::MessagesAdapter;
    let body = serde_json::json!({
        "model": "claude-3-5-sonnet",
        "max_tokens": 64,
        "messages": [{ "role": "user", "content": "hi" }],
        "tools": [{
            "name": "always_loaded",
            "description": "stays in context",
            "input_schema": { "type": "object" },
            "cache_control": { "type": "ephemeral" },
            "input_examples": [{ "q": "x" }],
        }],
    });
    let prompt = adapter.parse_request(body).unwrap();
    let rendered = adapter.render_request(&prompt).unwrap();
    assert_eq!(rendered["tools"][0]["cache_control"], ephemeral());
    assert_eq!(
        rendered["tools"][0]["input_examples"],
        serde_json::json!([{ "q": "x" }])
    );
}

/// A tool carrying no extension fields renders exactly as before — the residual
/// slot must not introduce keys (or an empty `anthropic` namespace) on the
/// overwhelmingly common path.
#[test]
fn messages_tool_without_extras_is_unchanged() {
    let adapter = messages::MessagesAdapter;
    let body = serde_json::json!({
        "model": "claude-3-5-sonnet",
        "max_tokens": 64,
        "messages": [{ "role": "user", "content": "hi" }],
        "tools": [{
            "name": "plain",
            "description": "no extras",
            "input_schema": { "type": "object" },
        }],
    });
    let prompt = adapter.parse_request(body).unwrap();
    match &prompt.tools[0] {
        Tool::Function {
            provider_metadata, ..
        } => assert!(
            provider_metadata.is_empty(),
            "a plain tool must carry no provider metadata, got {provider_metadata:?}"
        ),
        other => panic!("expected function tool, got {other:?}"),
    }
    let rendered = adapter.render_request(&prompt).unwrap();
    assert_eq!(
        rendered["tools"][0],
        serde_json::json!({
            "name": "plain",
            "description": "no extras",
            "input_schema": { "type": "object" },
        })
    );
}

/// Chat Completions has no equivalent deferred loading: reject the projection
/// rather than leaking the flag or silently making the tool eager.
#[test]
fn messages_defer_loading_does_not_leak_cross_protocol() -> crate::gateway::model::error::Result<()>
{
    let inbound = messages::MessagesAdapter;
    let body = serde_json::json!({
        "model": "claude-3-5-sonnet",
        "max_tokens": 64,
        "messages": [{ "role": "user", "content": "hi" }],
        "tools": [{
            "name": "get_weather",
            "description": "weather",
            "input_schema": { "type": "object" },
            "defer_loading": true,
        }],
    });
    let prompt = inbound.parse_request(body)?;
    let original = prompt.clone();
    let report = request_projection_report(ApiProtocol::ChatCompletions, &prompt)?;
    assert_eq!(report.issues[0].reason,
        bitrouter_ai::conversion::conversion_report::ConversionReason::ProviderToolDefinitionUnrepresentable);
    assert_eq!(prompt, original);
    Ok(())
}

/// Anthropic `cache_control` on a `tool_result` block round-trips: a long tool
/// output can mark a cache boundary, and the breakpoint must survive.
#[test]
fn messages_cache_control_on_tool_result_round_trips() {
    let adapter = messages::MessagesAdapter;
    let body = serde_json::json!({
        "model": "claude-3-5-sonnet",
        "max_tokens": 64,
        "messages": [{
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "toolu_1",
                "content": "the result",
                "cache_control": { "type": "ephemeral" },
            }],
        }],
    });
    let prompt = adapter.parse_request(body).unwrap();
    let tool_msg = prompt
        .messages
        .iter()
        .find(|m| m.role == Role::Tool)
        .unwrap();
    match &tool_msg.content[0] {
        Content::ToolResult {
            provider_metadata, ..
        } => assert_eq!(
            anthropic_cache_control(provider_metadata),
            Some(&ephemeral())
        ),
        other => panic!("expected tool result, got {other:?}"),
    }
    let rendered = adapter.render_request(&prompt).unwrap();
    // Tool results render inside a user-role message's content blocks.
    let block = &rendered["messages"][0]["content"][0];
    assert_eq!(block["type"], "tool_result");
    assert_eq!(block["cache_control"], ephemeral());
}

/// Cross-protocol preservation: an Anthropic `cache_control` hint parsed from a
/// Messages request is preserved (namespaced) when the same canonical prompt is
/// rendered to a *Chat Completions* upstream. Chat Completions has no
/// `cache_control` on its wire, so it does not express the hint — but it also
/// must not lose it: the canonical slot still carries it for any later hop back
/// to Anthropic, and the OpenAI namespace is untouched.
#[test]
fn anthropic_cache_control_preserved_across_protocols() {
    let inbound = messages::MessagesAdapter;
    let outbound = chat_completions::ChatCompletionsAdapter;
    let body = serde_json::json!({
        "model": "claude-3-5-sonnet",
        "max_tokens": 64,
        "messages": [{
            "role": "user",
            "content": [{
                "type": "text",
                "text": "cache me",
                "cache_control": { "type": "ephemeral" },
            }],
        }],
    });
    let prompt = inbound.parse_request(body).unwrap();
    // The canonical prompt still carries the anthropic-namespaced hint.
    let user = prompt
        .messages
        .iter()
        .find(|m| m.role == Role::User)
        .unwrap();
    match &user.content[0] {
        Content::Text {
            provider_metadata, ..
        } => assert_eq!(
            anthropic_cache_control(provider_metadata),
            Some(&ephemeral())
        ),
        other => panic!("expected text content, got {other:?}"),
    }
    // Rendering to Chat Completions does not surface (or corrupt) the hint: no
    // `cache_control` appears anywhere in the Chat request body.
    let rendered = outbound.render_request(&prompt).unwrap();
    assert!(
        !rendered.to_string().contains("cache_control"),
        "Chat Completions must not emit Anthropic cache_control on its wire"
    );
    // The canonical IR is unchanged — the hint is still there for a later
    // Anthropic hop (faithful namespaced preservation).
    match &prompt
        .messages
        .iter()
        .find(|m| m.role == Role::User)
        .unwrap()
        .content[0]
    {
        Content::Text {
            provider_metadata, ..
        } => assert_eq!(
            anthropic_cache_control(provider_metadata),
            Some(&ephemeral())
        ),
        other => panic!("expected text content, got {other:?}"),
    }
}

/// An Anthropic thinking block's `signature` round-trips through Messages so a
/// multi-turn thinking conversation can replay the signed reasoning block. The
/// signature has no canonical field; it rides `provider_metadata["anthropic"]`.
#[test]
fn messages_reasoning_signature_round_trips() {
    let adapter = messages::MessagesAdapter;
    let response = serde_json::json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "content": [{
            "type": "thinking",
            "thinking": "let me think",
            "signature": "SIG-abc-123",
        }],
        "stop_reason": "end_turn",
        "usage": { "input_tokens": 1, "output_tokens": 1 },
    });
    let result = adapter.parse_response(response).unwrap();
    match &result.content[0] {
        Content::Reasoning {
            text,
            provider_metadata,
            ..
        } => {
            assert_eq!(text, "let me think");
            assert_eq!(
                provider_metadata
                    .get("anthropic")
                    .and_then(|a| a.get("signature")),
                Some(&serde_json::Value::String("SIG-abc-123".into()))
            );
        }
        other => panic!("expected reasoning, got {other:?}"),
    }
    // Re-render the reasoning as a request block: the signature reappears.
    let block = render_content_block_via_request(&adapter, &result.content[0]);
    assert_eq!(block["type"], "thinking");
    assert_eq!(block["thinking"], "let me think");
    assert_eq!(block["signature"], "SIG-abc-123");
}

/// A `redacted_thinking` block round-trips byte-for-byte: the encrypted `data`
/// and the `redacted_thinking` block type are both restored on render.
#[test]
fn messages_redacted_thinking_round_trips() {
    let adapter = messages::MessagesAdapter;
    let response = serde_json::json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "content": [{
            "type": "redacted_thinking",
            "data": "ENCRYPTED-PAYLOAD",
        }],
        "stop_reason": "end_turn",
        "usage": { "input_tokens": 1, "output_tokens": 1 },
    });
    let result = adapter.parse_response(response).unwrap();
    let block = render_content_block_via_request(&adapter, &result.content[0]);
    assert_eq!(block["type"], "redacted_thinking");
    assert_eq!(block["data"], "ENCRYPTED-PAYLOAD");
    // It is NOT re-emitted as a plaintext `thinking` block.
    assert!(block.get("thinking").is_none());
}

/// Render a single canonical assistant content block through the Messages
/// request renderer (assistant message) and return the one rendered block.
fn render_content_block_via_request(
    adapter: &messages::MessagesAdapter,
    content: &Content,
) -> serde_json::Value {
    let prompt = Prompt {
        model: "claude-3-5-sonnet".to_string(),
        system: None,
        system_provider_metadata: Default::default(),
        messages: vec![Message {
            prefix: None,
            role: Role::Assistant,
            content: vec![content.clone()],
        }],
        tools: vec![],
        params: GenerationParams {
            max_tokens: Some(64),
            ..Default::default()
        },
        response_format: None,
        tool_choice: None,
        stream: false,
    };
    let rendered = adapter.render_request(&prompt).unwrap();
    rendered["messages"][0]["content"][0].clone()
}

/// OpenAI `system_fingerprint` survives a same-protocol round-trip: it is lifted
/// from the response into the result's `provider_metadata["openai"]` and
/// rendered back onto the Chat Completions response object.
#[test]
fn chat_system_fingerprint_round_trips_on_result() {
    let adapter = chat_completions::ChatCompletionsAdapter;
    let response = serde_json::json!({
        "id": "chatcmpl-1",
        "object": "chat.completion",
        "model": "gpt-4o",
        "system_fingerprint": "fp_44709d6fcb",
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": "hi" },
            "finish_reason": "stop",
        }],
    });
    let result = adapter.parse_response(response).unwrap();
    assert_eq!(
        result
            .provider_metadata
            .get("openai")
            .and_then(|o| o.get("systemFingerprint")),
        Some(&serde_json::Value::String("fp_44709d6fcb".into()))
    );
    let prompt = Prompt {
        model: "gpt-4o".to_string(),
        system: None,
        system_provider_metadata: Default::default(),
        messages: vec![],
        tools: vec![],
        params: GenerationParams::default(),
        response_format: None,
        tool_choice: None,
        stream: false,
    };
    let rendered = adapter
        .render_response(&result, &prompt, "chatcmpl-1")
        .unwrap();
    assert_eq!(rendered["system_fingerprint"], "fp_44709d6fcb");
}

/// The `File.extra` → `provider_metadata` migration is real: an OpenAI image
/// `detail` hint (the canonical example of the former ad-hoc `extra`) is parsed
/// under `provider_metadata["openai"]["detail"]` and rendered back onto the
/// `image_url`. There is no `extra` mechanism anymore — this is the single slot.
#[test]
fn chat_image_detail_round_trips_via_provider_metadata() {
    let adapter = chat_completions::ChatCompletionsAdapter;
    let body = serde_json::json!({
        "model": "gpt-4o",
        "messages": [{
            "role": "user",
            "content": [{
                "type": "image_url",
                "image_url": { "url": "https://example.invalid/a.png", "detail": "high" },
            }],
        }],
    });
    let prompt = adapter.parse_request(body).unwrap();
    match &prompt.messages[0].content[0] {
        Content::File {
            provider_metadata, ..
        } => assert_eq!(
            provider_metadata
                .get("openai")
                .and_then(|o| o.get("detail")),
            Some(&serde_json::Value::String("high".into()))
        ),
        other => panic!("expected file content, got {other:?}"),
    }
    let rendered = adapter.render_request(&prompt).unwrap();
    assert_eq!(
        rendered["messages"][0]["content"][0]["image_url"]["detail"],
        "high"
    );
}

/// Image detail remains canonical and round-trips to a wire that represents it.
/// A target without an equivalent slot must refuse rather than ignore it.
#[test]
fn openai_image_detail_preserved_across_protocols() -> crate::gateway::model::error::Result<()> {
    let inbound = chat_completions::ChatCompletionsAdapter;
    let body = serde_json::json!({
        "model": "gpt-4o",
        "messages": [{
            "role": "user",
            "content": [{
                "type": "image_url",
                "image_url": { "url": "https://example.invalid/a.png", "detail": "low" },
            }],
        }],
    });
    let prompt = inbound.parse_request(body)?;
    let report = request_projection_report(ApiProtocol::Messages, &prompt)?;
    assert_eq!(
        report.issues[0].reason,
        bitrouter_ai::conversion::conversion_report::ConversionReason::InputContentUnrepresentable
    );
    let rendered = responses::ResponsesAdapter.render_request(&prompt)?;
    assert_eq!(rendered["input"][0]["content"][0]["detail"], "low");
    // The canonical IR still carries it under the openai namespace.
    match &prompt.messages[0].content[0] {
        Content::File {
            provider_metadata, ..
        } => assert_eq!(
            provider_metadata
                .get("openai")
                .and_then(|o| o.get("detail")),
            Some(&serde_json::Value::String("low".into()))
        ),
        _ => return Err(ModelError::invalid_request("fixture lost image content")),
    }
    Ok(())
}

/// The Anthropic Source ↔ ToolCall correlation is *exact*: the originating
/// `server_tool_use` id paired with a `web_search_tool_result` block is captured
/// into the Source's `provider_metadata` on parse, and — when the originating
/// call did not survive into the rendered content — restored as the synthesized
/// pair's `tool_use_id`, rather than the by-position placeholder.
#[test]
fn messages_source_tool_use_id_correlation_is_exact() {
    let adapter = messages::MessagesAdapter;
    let response = serde_json::json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "content": [
            { "type": "server_tool_use", "id": "srvtoolu_REAL", "name": "web_search", "input": {} },
            {
                "type": "web_search_tool_result",
                "tool_use_id": "srvtoolu_REAL",
                "content": [{ "type": "web_search_result", "url": "https://example.invalid/x", "title": "X" }],
            },
        ],
        "stop_reason": "end_turn",
        "usage": { "input_tokens": 1, "output_tokens": 1 },
    });
    let result = adapter.parse_response(response).unwrap();
    // The Source captured the exact originating id.
    let source = result
        .content
        .iter()
        .find_map(|c| match c {
            Content::Source {
                provider_metadata, ..
            } => Some(provider_metadata.clone()),
            _ => None,
        })
        .expect("a Source was lifted from the web_search_tool_result");
    assert_eq!(
        source.get("anthropic").and_then(|a| a.get("toolUseId")),
        Some(&serde_json::Value::String("srvtoolu_REAL".into()))
    );

    // Drop the originating call from the content (simulating a hop that did not
    // round-trip the provider-executed call) and confirm the render falls back
    // to the EXACT preserved id, not the `srvtoolu_citations` placeholder.
    let mut result_without_call = result.clone();
    result_without_call
        .content
        .retain(|c| !matches!(c, Content::ToolCall { .. }));
    let prompt = Prompt {
        model: "claude-3-5-sonnet".to_string(),
        system: None,
        system_provider_metadata: Default::default(),
        messages: vec![],
        tools: vec![],
        params: GenerationParams::default(),
        response_format: None,
        tool_choice: None,
        stream: false,
    };
    let rendered = adapter
        .render_response(&result_without_call, &prompt, "msg_1")
        .unwrap();
    let blocks = rendered["content"].as_array().unwrap();
    let pair_id = blocks
        .iter()
        .find(|b| b["type"] == "web_search_tool_result")
        .and_then(|b| b["tool_use_id"].as_str())
        .unwrap();
    assert_eq!(
        pair_id, "srvtoolu_REAL",
        "the synthesized pair must reuse the exact originating tool_use_id"
    );
    // The synthesized server_tool_use shares that exact id, so the pair is valid.
    let call_id = blocks
        .iter()
        .find(|b| b["type"] == "server_tool_use")
        .and_then(|b| b["id"].as_str())
        .unwrap();
    assert_eq!(call_id, "srvtoolu_REAL");
}

/// When the originating provider-executed call *does* survive into the content,
/// the render reuses its real id and emits no duplicate `server_tool_use` — the
/// exact-id metadata does not change that established same-protocol behavior.
#[test]
fn messages_source_with_surviving_call_reuses_call_id() {
    let adapter = messages::MessagesAdapter;
    let response = serde_json::json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "content": [
            { "type": "server_tool_use", "id": "srvtoolu_REAL", "name": "web_search", "input": {} },
            {
                "type": "web_search_tool_result",
                "tool_use_id": "srvtoolu_REAL",
                "content": [{ "type": "web_search_result", "url": "https://example.invalid/x", "title": "X" }],
            },
        ],
        "stop_reason": "end_turn",
        "usage": { "input_tokens": 1, "output_tokens": 1 },
    });
    let result = adapter.parse_response(response).unwrap();
    let prompt = Prompt {
        model: "claude-3-5-sonnet".to_string(),
        system: None,
        system_provider_metadata: Default::default(),
        messages: vec![],
        tools: vec![],
        params: GenerationParams::default(),
        response_format: None,
        tool_choice: None,
        stream: false,
    };
    let rendered = adapter.render_response(&result, &prompt, "msg_1").unwrap();
    let blocks = rendered["content"].as_array().unwrap();
    // Exactly one server_tool_use (the originating call), keyed by the real id.
    let calls: Vec<_> = blocks
        .iter()
        .filter(|b| b["type"] == "server_tool_use")
        .collect();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["id"], "srvtoolu_REAL");
    let result_block = blocks
        .iter()
        .find(|b| b["type"] == "web_search_tool_result")
        .unwrap();
    assert_eq!(result_block["tool_use_id"], "srvtoolu_REAL");
}

/// Anthropic `cache_control` on a request **image** block round-trips: lifted
/// into the canonical slot on parse, rendered back onto the image block. Caching
/// is not text-only — image/document/tool_use blocks are cacheable too.
#[test]
fn messages_cache_control_on_image_block_round_trips() {
    let adapter = messages::MessagesAdapter;
    let body = serde_json::json!({
        "model": "claude-3-5-sonnet",
        "max_tokens": 64,
        "messages": [{
            "role": "user",
            "content": [{
                "type": "image",
                "source": { "type": "base64", "media_type": "image/png", "data": IMG_B64 },
                "cache_control": { "type": "ephemeral" },
            }],
        }],
    });
    let prompt = adapter.parse_request(body).unwrap();
    match &prompt.messages[0].content[0] {
        Content::File {
            provider_metadata, ..
        } => assert_eq!(
            anthropic_cache_control(provider_metadata),
            Some(&ephemeral())
        ),
        other => panic!("expected file content, got {other:?}"),
    }
    let rendered = adapter.render_request(&prompt).unwrap();
    let block = &rendered["messages"][0]["content"][0];
    assert_eq!(block["type"], "image");
    assert_eq!(block["cache_control"], ephemeral());
}

/// Anthropic `cache_control` on a request **document** block round-trips — a
/// long PDF prefix is a common cache breakpoint.
#[test]
fn messages_cache_control_on_document_block_round_trips() {
    let adapter = messages::MessagesAdapter;
    let body = serde_json::json!({
        "model": "claude-3-5-sonnet",
        "max_tokens": 64,
        "messages": [{
            "role": "user",
            "content": [{
                "type": "document",
                "source": { "type": "base64", "media_type": "application/pdf", "data": IMG_B64 },
                "cache_control": { "type": "ephemeral" },
            }],
        }],
    });
    let prompt = adapter.parse_request(body).unwrap();
    match &prompt.messages[0].content[0] {
        Content::File {
            media_type,
            provider_metadata,
            ..
        } => {
            assert_eq!(media_type, "application/pdf");
            assert_eq!(
                anthropic_cache_control(provider_metadata),
                Some(&ephemeral())
            );
        }
        other => panic!("expected file content, got {other:?}"),
    }
    let rendered = adapter.render_request(&prompt).unwrap();
    let block = &rendered["messages"][0]["content"][0];
    assert_eq!(block["type"], "document");
    assert_eq!(block["cache_control"], ephemeral());
}

/// Anthropic `cache_control` on an assistant **tool_use** block round-trips:
/// caching applies to `tool_use` blocks just like text/image/document.
#[test]
fn messages_cache_control_on_tool_use_block_round_trips() {
    let adapter = messages::MessagesAdapter;
    // A tool_use block arrives on an assistant turn; parse it through a request.
    let body = serde_json::json!({
        "model": "claude-3-5-sonnet",
        "max_tokens": 64,
        "messages": [{
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": "toolu_1",
                "name": "get_weather",
                "input": { "city": "SF" },
                "cache_control": { "type": "ephemeral" },
            }],
        }],
    });
    let prompt = adapter.parse_request(body).unwrap();
    let assistant = prompt
        .messages
        .iter()
        .find(|m| m.role == Role::Assistant)
        .unwrap();
    match &assistant.content[0] {
        Content::ToolCall {
            provider_metadata, ..
        } => assert_eq!(
            anthropic_cache_control(provider_metadata),
            Some(&ephemeral())
        ),
        other => panic!("expected tool call, got {other:?}"),
    }
    let rendered = adapter.render_request(&prompt).unwrap();
    let block = &rendered["messages"][0]["content"][0];
    assert_eq!(block["type"], "tool_use");
    assert_eq!(block["cache_control"], ephemeral());
}

/// `cache_control` is **not** emitted on a `thinking` block: Anthropic rejects
/// it there (thinking blocks are cached implicitly in a prior assistant turn).
/// Even when the canonical reasoning part carries an `anthropic.cacheControl`
/// hint, the render must omit it from the `thinking` block.
#[test]
fn messages_cache_control_not_emitted_on_thinking_block() {
    let adapter = messages::MessagesAdapter;
    let mut meta = ProviderMetadata::new();
    set_provider_metadata(&mut meta, "anthropic", "signature", "SIG-1".into());
    set_provider_metadata(&mut meta, "anthropic", "cacheControl", ephemeral());
    let reasoning = Content::Reasoning {
        text: "thinking...".to_string(),
        provider_metadata: meta,
        native: None,
    };
    let block = render_content_block_via_request(&adapter, &reasoning);
    assert_eq!(block["type"], "thinking");
    // The signature still rides (continuity), but cache_control must be absent.
    assert_eq!(block["signature"], "SIG-1");
    assert!(
        block.get("cache_control").is_none(),
        "Anthropic rejects cache_control on a thinking block; it must not be emitted"
    );
}

/// System-prompt `cache_control` (the highest-value, most common Anthropic cache
/// point) round-trips: a `cache_control` on the `system` block array is lifted
/// into `system_provider_metadata` on parse and re-rendered as a cached
/// `[{type:"text", text, cache_control}]` system block.
#[test]
fn messages_system_cache_control_round_trips() {
    let adapter = messages::MessagesAdapter;
    let body = serde_json::json!({
        "model": "claude-3-5-sonnet",
        "max_tokens": 64,
        "system": [{
            "type": "text",
            "text": "You are a long, cacheable system prompt.",
            "cache_control": { "type": "ephemeral" },
        }],
        "messages": [{ "role": "user", "content": "hi" }],
    });
    let prompt = adapter.parse_request(body).unwrap();
    // The system text is collapsed, and the cache breakpoint is captured.
    assert_eq!(
        prompt.system.as_deref(),
        Some("You are a long, cacheable system prompt.")
    );
    assert_eq!(
        anthropic_cache_control(&prompt.system_provider_metadata),
        Some(&ephemeral())
    );
    // It re-renders as a cached array-form system block (not a bare string).
    let rendered = adapter.render_request(&prompt).unwrap();
    let system = &rendered["system"];
    assert!(
        system.is_array(),
        "system with a cache breakpoint renders as an array"
    );
    assert_eq!(system[0]["type"], "text");
    assert_eq!(
        system[0]["text"],
        "You are a long, cacheable system prompt."
    );
    assert_eq!(system[0]["cache_control"], ephemeral());
}

/// A plain-string system prompt (no breakpoint) still renders as a bare string —
/// the array form is reserved for the cached case.
#[test]
fn messages_system_without_cache_control_renders_as_string() {
    let adapter = messages::MessagesAdapter;
    let body = serde_json::json!({
        "model": "claude-3-5-sonnet",
        "max_tokens": 64,
        "system": "plain system",
        "messages": [{ "role": "user", "content": "hi" }],
    });
    let prompt = adapter.parse_request(body).unwrap();
    assert!(prompt.system_provider_metadata.is_empty());
    let rendered = adapter.render_request(&prompt).unwrap();
    assert_eq!(rendered["system"], "plain system");
}

#[test]
fn messages_system_replay_metadata_keeps_generate_content_text_conversion()
-> crate::gateway::model::error::Result<()> {
    let body = serde_json::json!({"model":"fixture","system":[{"type":"text","text":"A"},{"type":"text","text":"B"}],"messages":[{"role":"user","content":"hello"}]});
    for optional in [
        serde_json::json!({}),
        serde_json::json!({"cache_control":null,"citations":null}),
        serde_json::json!({"citations":[]}),
    ] {
        let mut input = body.clone();
        input["system"][0]
            .as_object_mut()
            .ok_or_else(|| ModelError::invalid_request("missing system block"))?
            .extend(
                optional
                    .as_object()
                    .ok_or_else(|| ModelError::invalid_request("missing optional fields"))?
                    .clone(),
            );
        let prompt = messages::MessagesAdapter.parse_request(input)?;
        let rendered = generate_content::GenerateContentAdapter.render_request(&prompt)?;
        assert_eq!(rendered["systemInstruction"]["parts"][0]["text"], "A\nB");
    }
    let mut cached = body;
    cached["system"][0]["cache_control"] = ephemeral();
    let prompt = messages::MessagesAdapter.parse_request(cached)?;
    assert!(
        generate_content::GenerateContentAdapter
            .render_request(&prompt)
            .is_err()
    );
    Ok(())
}

/// The OpenAI image `detail` hint round-trips through **Responses** symmetrically
/// with Chat Completions: parsed off an `input_image` part under
/// `provider_metadata["openai"]["detail"]` and rendered back onto `input_image`.
#[test]
fn responses_image_detail_round_trips_via_provider_metadata() {
    let adapter = responses::ResponsesAdapter;
    let body = serde_json::json!({
        "model": "gpt-5",
        "input": [{
            "type": "message",
            "role": "user",
            "content": [{
                "type": "input_image",
                "image_url": format!("data:image/png;base64,{IMG_B64}"),
                "detail": "high",
            }],
        }],
    });
    let prompt = adapter.parse_request(body).unwrap();
    match &prompt.messages[0].content[0] {
        Content::File {
            provider_metadata, ..
        } => assert_eq!(
            provider_metadata
                .get("openai")
                .and_then(|o| o.get("detail")),
            Some(&serde_json::Value::String("high".into()))
        ),
        other => panic!("expected file content, got {other:?}"),
    }
    let rendered = adapter.render_request(&prompt).unwrap();
    // The rendered input carries the image part with its `detail` restored.
    let image = rendered["input"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|item| item["content"].as_array().cloned().unwrap_or_default())
        .find(|p| p["type"] == "input_image")
        .expect("an input_image part was rendered");
    assert_eq!(image["detail"], "high");
}

/// The OpenAI `detail` hint survives a Chat Completions → Responses hop: both
/// speak the `openai` namespace, so the hint is expressed natively on the
/// Responses `input_image` (unlike the cross-provider Anthropic case where it is
/// preserved-but-not-expressed).
#[test]
fn openai_image_detail_crosses_chat_to_responses() {
    let inbound = chat_completions::ChatCompletionsAdapter;
    let outbound = responses::ResponsesAdapter;
    let body = serde_json::json!({
        "model": "gpt-4o",
        "messages": [{
            "role": "user",
            "content": [{
                "type": "image_url",
                "image_url": { "url": "https://example.invalid/a.png", "detail": "low" },
            }],
        }],
    });
    let prompt = inbound.parse_request(body).unwrap();
    let rendered = outbound.render_request(&prompt).unwrap();
    let image = rendered["input"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|item| item["content"].as_array().cloned().unwrap_or_default())
        .find(|p| p["type"] == "input_image")
        .expect("an input_image part was rendered");
    assert_eq!(
        image["detail"], "low",
        "the OpenAI detail hint is expressed natively on a same-namespace Responses hop"
    );
}

// ===== tool-approval flow (human-in-the-loop) + execution-denied =====
//
// Only OpenAI Responses carries the approval handshake on the wire
// (`mcp_approval_request` output item / `mcp_approval_response` input item); the
// other three protocols have no approval item and drop the parts on render. The
// `execution-denied` tool-result output is the denial leg of that flow.

/// A Responses `mcp_approval_request` output item parses into a
/// `Content::ToolApprovalRequest` whose `approval_id` is the item id, with the
/// MCP server identity lifted into `provider_metadata["openai"]`, and renders
/// back to the identical output item (same-protocol round trip).
#[test]
fn responses_mcp_approval_request_round_trips() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let body = serde_json::json!({
        "id": "resp_1",
        "status": "completed",
        "output": [
            {
                "id": "mcpr_abc",
                "type": "mcp_approval_request",
                "server_label": "dmcp",
                "name": "roll",
                "arguments": "{\"diceRollExpression\":\"2d4 + 1\"}",
            }
        ]
    });
    let result = adapter.parse_response(body).unwrap();
    // Parsed into a ToolApprovalRequest carrying the server identity.
    let (approval_id, tool_call_id, meta) = result
        .content
        .iter()
        .find_map(|c| match c {
            Content::ToolApprovalRequest {
                approval_id,
                tool_call_id,
                provider_metadata,
            } => Some((
                approval_id.as_str(),
                tool_call_id.as_str(),
                provider_metadata,
            )),
            _ => None,
        })
        .expect("an approval request part");
    assert_eq!(approval_id, "mcpr_abc");
    // The wire carries no separate tool-call id; it is synthesized deterministically.
    assert_eq!(tool_call_id, "approval:mcpr_abc");
    let openai = meta.get("openai").and_then(|o| o.as_object()).unwrap();
    assert_eq!(openai["serverLabel"], "dmcp");
    assert_eq!(openai["name"], "roll");
    assert_eq!(openai["arguments"], "{\"diceRollExpression\":\"2d4 + 1\"}");

    // Render back: the exact `mcp_approval_request` output item reappears.
    let rendered = adapter
        .render_response(&result, &sample_prompt(), "resp_1")
        .unwrap();
    let item = rendered["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "mcp_approval_request")
        .expect("mcp_approval_request re-emitted");
    assert_eq!(item["id"], "mcpr_abc");
    assert_eq!(item["server_label"], "dmcp");
    assert_eq!(item["name"], "roll");
    assert_eq!(item["arguments"], "{\"diceRollExpression\":\"2d4 + 1\"}");
    // Single-id source: no distinct `itemId` was stored, so the render must NOT
    // add a redundant `approval_request_id` (the `id` alone conveys it).
    assert!(
        item.get("approval_request_id").is_none(),
        "single-id approval item must not gain a redundant approval_request_id: {item}"
    );
    let openai = meta.get("openai").and_then(|o| o.as_object()).unwrap();
    assert!(
        !openai.contains_key("itemId"),
        "coinciding id must not be stored as itemId: {openai:?}"
    );
    Ok(())
}

/// A Responses `mcp_approval_request` with an `approval_request_id` *distinct*
/// from its item `id` uses the former as the approval/correlation id, preserves
/// the latter under `provider_metadata["openai"]["itemId"]`, and re-emits BOTH on
/// render so the two-id form round-trips losslessly (mirroring the AI SDK
/// reference's `approval_request_id ?? id` choice while not dropping the raw id).
#[test]
fn responses_mcp_approval_request_prefers_approval_request_id()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let body = serde_json::json!({
        "id": "resp_1",
        "status": "completed",
        "output": [
            {
                "id": "item_xyz",
                "approval_request_id": "mcpr_real",
                "type": "mcp_approval_request",
                "name": "roll",
                "server_label": "dmcp",
            }
        ]
    });
    let result = adapter.parse_response(body).unwrap();
    let (approval_id, meta) = result
        .content
        .iter()
        .find_map(|c| match c {
            Content::ToolApprovalRequest {
                approval_id,
                provider_metadata,
                ..
            } => Some((approval_id.as_str(), provider_metadata)),
            _ => None,
        })
        .unwrap();
    // `approval_request_id` wins over the item `id` as the correlation key.
    assert_eq!(approval_id, "mcpr_real");
    // The distinct raw item id is preserved, not dropped.
    let openai = meta.get("openai").and_then(|o| o.as_object()).unwrap();
    assert_eq!(openai["itemId"], "item_xyz");

    // Render back: both ids reappear on the item (`id` = raw item id,
    // `approval_request_id` = correlation key), so the original round-trips.
    let rendered = adapter
        .render_response(&result, &sample_prompt(), "resp_1")
        .unwrap();
    let item = rendered["output"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "mcp_approval_request")
        .expect("mcp_approval_request re-emitted");
    assert_eq!(item["id"], "item_xyz");
    assert_eq!(item["approval_request_id"], "mcpr_real");
    assert_eq!(item["server_label"], "dmcp");
    assert_eq!(item["name"], "roll");
    Ok(())
}

/// An approved `mcp_approval_response` input item round-trips through Responses as
/// a `Content::ToolApprovalResponse` (and emits NO paired execution-denied).
#[test]
fn responses_mcp_approval_response_approved_round_trips() -> crate::gateway::model::error::Result<()>
{
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let body = serde_json::json!({
        "model": "gpt-5",
        "input": [
            {
                "type": "mcp_approval_response",
                "approval_request_id": "mcpr_abc",
                "approve": true,
            }
        ]
    });
    let prompt = adapter.parse_request(body).unwrap();
    let parts: Vec<&Content> = prompt.messages.iter().flat_map(|m| &m.content).collect();
    // Exactly the approval-response part; no execution-denied result on approval.
    assert_eq!(
        parts.len(),
        1,
        "approved response yields only the approval part"
    );
    match parts[0] {
        Content::ToolApprovalResponse {
            approval_id,
            approved,
            reason,
            ..
        } => {
            assert_eq!(approval_id, "mcpr_abc");
            assert!(*approved);
            assert!(reason.is_none(), "the wire carries no reason");
        }
        other => panic!("expected approval response, got {other:?}"),
    }

    // Render back to the identical input item.
    let rendered = adapter.render_request(&prompt).unwrap();
    let item = rendered["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["type"] == "mcp_approval_response")
        .expect("mcp_approval_response re-emitted");
    assert_eq!(item["approval_request_id"], "mcpr_abc");
    assert_eq!(item["approve"], true);
    Ok(())
}

/// A denied `mcp_approval_response` parses into the approval-response part PLUS a
/// paired `ExecutionDenied` tool result (carrying the approval id), and renders
/// back to a single `mcp_approval_response` — the denial is NOT duplicated as a
/// `function_call_output`, matching the AI SDK's execution-denied skip rule.
#[test]
fn responses_mcp_approval_response_denied_pairs_execution_denied()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let body = serde_json::json!({
        "model": "gpt-5",
        "input": [
            {
                "type": "mcp_approval_response",
                "approval_request_id": "mcpr_abc",
                "approve": false,
            }
        ]
    });
    let prompt = adapter.parse_request(body).unwrap();
    let parts: Vec<&Content> = prompt.messages.iter().flat_map(|m| &m.content).collect();
    assert_eq!(
        parts.len(),
        2,
        "denial yields the approval part + a denied result"
    );
    // The approval-response part records the denial.
    assert!(matches!(
        parts[0],
        Content::ToolApprovalResponse {
            approved: false,
            ..
        }
    ));
    // The paired tool result is an ExecutionDenied carrying the approval id.
    match parts[1] {
        Content::ToolResult {
            call_id,
            output,
            provider_metadata,
            ..
        } => {
            assert_eq!(call_id, "mcpr_abc");
            assert!(matches!(
                output,
                ToolResultOutput::ExecutionDenied { reason: None }
            ));
            assert_eq!(
                provider_metadata["openai"]["approvalId"],
                serde_json::json!("mcpr_abc"),
                "the denial carries its approval id so render can skip it",
            );
        }
        other => panic!("expected a tool result, got {other:?}"),
    }

    // Render: only the `mcp_approval_response` is emitted; the approval-paired
    // execution-denied is skipped (no duplicate `function_call_output`).
    let rendered = adapter.render_request(&prompt).unwrap();
    let input = rendered["input"].as_array().unwrap();
    let approval_items = input
        .iter()
        .filter(|i| i["type"] == "mcp_approval_response")
        .count();
    let denial_outputs = input
        .iter()
        .filter(|i| i["type"] == "function_call_output")
        .count();
    assert_eq!(
        approval_items, 1,
        "the denial is conveyed by mcp_approval_response"
    );
    assert_eq!(
        denial_outputs, 0,
        "an approval-paired execution-denied is not also emitted as a string: {rendered}"
    );
    Ok(())
}

/// A full approve handshake: the assistant's `mcp_approval_request` is answered
/// by an approved `mcp_approval_response`, and the tool's actual output rides as
/// an ordinary `function_call_output`. Both legs survive a same-protocol route.
#[test]
fn responses_approval_then_tool_runs_full_handshake() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let body = serde_json::json!({
        "model": "gpt-5",
        "input": [
            {
                "type": "mcp_approval_response",
                "approval_request_id": "mcpr_abc",
                "approve": true,
            },
            {
                "type": "function_call_output",
                "call_id": "mcpr_abc",
                "output": "4",
            }
        ]
    });
    let prompt = adapter.parse_request(body).unwrap();
    let rendered = adapter.render_request(&prompt).unwrap();
    let input = rendered["input"].as_array().unwrap();
    // The approval grant is preserved.
    assert!(input.iter().any(|i| i["type"] == "mcp_approval_response"
        && i["approve"] == true
        && i["approval_request_id"] == "mcpr_abc"));
    // The tool's real result is preserved as a function_call_output.
    let out = input
        .iter()
        .find(|i| i["type"] == "function_call_output")
        .expect("the approved tool's output survives");
    assert_eq!(out["call_id"], "mcpr_abc");
    assert_eq!(out["output"], "4");
    Ok(())
}

/// An unpaired denial has no native status slot and cannot become ordinary text.
#[test]
fn responses_unpaired_execution_denied_is_refused() -> crate::gateway::model::error::Result<()> {
    let prompt = tool_result_prompt(
        "call_1",
        None,
        ToolResultOutput::ExecutionDenied {
            reason: Some("user refused".into()),
        },
    );
    let report = request_projection_report(ApiProtocol::Responses, &prompt)?;
    assert_eq!(
        report.issues[0].reason,
        bitrouter_ai::conversion::conversion_report::ConversionReason::ToolResultStatusUnrepresentable
    );
    Ok(())
}
/// A missing reason does not authorize losing the denial status.
#[test]
fn responses_unpaired_denial_without_reason_is_refused() -> crate::gateway::model::error::Result<()>
{
    let prompt = tool_result_prompt(
        "call_1",
        None,
        ToolResultOutput::ExecutionDenied { reason: None },
    );
    let report = request_projection_report(ApiProtocol::Responses, &prompt)?;
    assert_eq!(
        report.issues[0].reason,
        bitrouter_ai::conversion::conversion_report::ConversionReason::ToolResultStatusUnrepresentable
    );
    Ok(())
}
/// The other request wires cannot faithfully carry the execution-denied status.
#[test]
fn execution_denied_status_loss_is_refused_on_non_responses_wires()
-> crate::gateway::model::error::Result<()> {
    for protocol in [ApiProtocol::ChatCompletions, ApiProtocol::Messages] {
        let prompt = tool_result_prompt(
            "call_1",
            Some("roll"),
            ToolResultOutput::ExecutionDenied {
                reason: Some("denied by policy".into()),
            },
        );
        let report = request_projection_report(protocol, &prompt)?;
        assert_eq!(
            report.issues[0].reason,
            bitrouter_ai::conversion::conversion_report::ConversionReason::ToolResultStatusUnrepresentable
        );
    }
    Ok(())
}
/// Chat rejects an approval-only Tool message rather than emitting a malformed
/// tool item. The same structured admission also refuses its omission on
/// Messages and Generate Content.
#[test]
fn approval_only_tool_message_has_explicit_chat_rejection()
-> crate::gateway::model::error::Result<()> {
    for protocol in [ApiProtocol::ChatCompletions, ApiProtocol::Messages] {
        let prompt = Prompt {
            model: "m".to_string(),
            system: None,
            system_provider_metadata: Default::default(),
            messages: vec![Message {
                prefix: None,
                role: Role::Tool,
                content: vec![Content::ToolApprovalResponse {
                    approval_id: "mcpr_abc".to_string(),
                    approved: true,
                    reason: None,
                    provider_metadata: Default::default(),
                }],
            }],
            tools: vec![],
            params: GenerationParams::default(),
            response_format: None,
            tool_choice: None,
            stream: false,
        };
        let report = request_projection_report(protocol, &prompt)?;
        assert_eq!(
            report.issues[0].reason,
            bitrouter_ai::conversion::conversion_report::ConversionReason::ApprovalUnrepresentable
        );
    }
    Ok(())
}

/// The new content variants and the `ExecutionDenied` output round-trip through
/// serde unchanged, with the expected tagged-union shapes.
#[test]
fn approval_types_serde_round_trip() {
    // ToolApprovalRequest
    let req = Content::ToolApprovalRequest {
        approval_id: "mcpr_abc".to_string(),
        tool_call_id: "approval:mcpr_abc".to_string(),
        provider_metadata: Default::default(),
    };
    let v = serde_json::to_value(&req).unwrap();
    assert_eq!(v["type"], "tool_approval_request");
    assert_eq!(v["approval_id"], "mcpr_abc");
    assert_eq!(v["tool_call_id"], "approval:mcpr_abc");
    assert_eq!(serde_json::from_value::<Content>(v).unwrap(), req);

    // ToolApprovalResponse, with an optional reason set.
    let resp = Content::ToolApprovalResponse {
        approval_id: "mcpr_abc".to_string(),
        approved: false,
        reason: Some("nope".to_string()),
        provider_metadata: Default::default(),
    };
    let v = serde_json::to_value(&resp).unwrap();
    assert_eq!(v["type"], "tool_approval_response");
    assert_eq!(v["approved"], false);
    assert_eq!(v["reason"], "nope");
    assert_eq!(serde_json::from_value::<Content>(v).unwrap(), resp);

    // ExecutionDenied output, reason omitted when None.
    let denied = ToolResultOutput::ExecutionDenied { reason: None };
    let v = serde_json::to_value(&denied).unwrap();
    assert_eq!(v["type"], "execution_denied");
    assert!(v.get("reason").is_none(), "None reason omits the key: {v}");
    assert_eq!(
        serde_json::from_value::<ToolResultOutput>(v).unwrap(),
        denied
    );
}

// ===== raw finish-reason preservation (V3 `finishReason.raw`) =====
//
// The canonical `FinishReason` enum maps several native reasons onto one
// variant; for the lossy cases an adapter stashes the raw provider string under
// `provider_metadata["<provider>"]["rawFinishReason"]` on parse and reads it
// back on render so a same-protocol round-trip is byte-faithful. These tests
// pin both halves (parse stashes, render restores) plus the negative case
// (lossless reasons stash nothing).

/// The `rawFinishReason` value stashed under `provider_id`, if any.
fn raw_finish(result: &GenerateResult, provider_id: &str) -> Option<String> {
    result
        .provider_metadata
        .get(provider_id)?
        .as_object()?
        .get("rawFinishReason")?
        .as_str()
        .map(str::to_string)
}

#[test]
fn messages_stop_sequence_raw_round_trips() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    // `stop_sequence` maps to the unified `Stop`, which would otherwise render
    // back as `end_turn` and lose the distinction.
    let body = serde_json::json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-opus-4-7",
        "content": [{"type": "text", "text": "hi"}],
        "stop_reason": "stop_sequence",
        "usage": {"input_tokens": 1, "output_tokens": 1},
    });
    let result = adapter.parse_response(body).unwrap();
    assert_eq!(result.finish_reason, Some(FinishReason::Stop));
    assert_eq!(
        raw_finish(&result, "anthropic").as_deref(),
        Some("stop_sequence"),
        "lossy stop_reason is stashed for faithful re-render"
    );
    // Render restores the exact native value rather than the enum's `end_turn`.
    let rendered = adapter
        .render_response(&result, &sample_prompt(), "msg_1")
        .unwrap();
    assert_eq!(rendered["stop_reason"], "stop_sequence");
    Ok(())
}

#[test]
fn messages_end_turn_raw_is_not_stashed() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    // `end_turn` → `Stop` → renders `end_turn`: lossless, so nothing is stashed.
    let body = serde_json::json!({
        "id": "msg_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-opus-4-7",
        "content": [{"type": "text", "text": "hi"}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 1, "output_tokens": 1},
    });
    let result = adapter.parse_response(body).unwrap();
    assert_eq!(result.finish_reason, Some(FinishReason::Stop));
    assert!(
        raw_finish(&result, "anthropic").is_none(),
        "a lossless reason stashes no raw value"
    );
    let rendered = adapter
        .render_response(&result, &sample_prompt(), "msg_1")
        .unwrap();
    assert_eq!(rendered["stop_reason"], "end_turn");
    Ok(())
}

#[test]
fn chat_completions_function_call_raw_round_trips() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    // The legacy `function_call` reason maps to `ToolCalls`, which renders back
    // as `tool_calls`; the original string must survive via the stash.
    let body = serde_json::json!({
        "id": "chatcmpl-1",
        "object": "chat.completion",
        "model": "gpt-4o",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "hi"},
            "finish_reason": "function_call",
        }],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
    });
    let result = adapter.parse_response(body).unwrap();
    assert_eq!(result.finish_reason, Some(FinishReason::ToolCalls));
    assert_eq!(
        raw_finish(&result, "openai").as_deref(),
        Some("function_call")
    );
    let rendered = adapter
        .render_response(&result, &sample_prompt(), "chatcmpl-1")
        .unwrap();
    assert_eq!(rendered["choices"][0]["finish_reason"], "function_call");
    Ok(())
}

#[test]
fn chat_completions_stop_raw_is_not_stashed() -> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    let body = serde_json::json!({
        "id": "chatcmpl-1",
        "object": "chat.completion",
        "model": "gpt-4o",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": "hi"},
            "finish_reason": "stop",
        }],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
    });
    let result = adapter.parse_response(body).unwrap();
    assert_eq!(result.finish_reason, Some(FinishReason::Stop));
    assert!(raw_finish(&result, "openai").is_none());
    let rendered = adapter
        .render_response(&result, &sample_prompt(), "chatcmpl-1")
        .unwrap();
    assert_eq!(rendered["choices"][0]["finish_reason"], "stop");
    Ok(())
}

// ===== response_format `description` (V3 `responseFormat.description`) =====

#[test]
fn responses_inbound_promotes_json_schema_description() -> crate::gateway::model::error::Result<()>
{
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let body = serde_json::json!({
        "model": "gpt-4o",
        "input": "weather?",
        "text": {
            "format": {
                "type": "json_schema",
                "name": "weather",
                "description": "Structured weather report",
                "schema": {"type": "object"},
            }
        }
    });
    let prompt = adapter.parse_request(body).unwrap();
    match prompt.response_format {
        Some(ResponseFormat::JsonSchema {
            name, description, ..
        }) => {
            assert_eq!(name.as_deref(), Some("weather"));
            assert_eq!(description.as_deref(), Some("Structured weather report"));
        }
        other => panic!("expected JsonSchema, got {other:?}"),
    }
    Ok(())
}

#[test]
fn responses_outbound_renders_json_schema_description() -> crate::gateway::model::error::Result<()>
{
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let prompt = Prompt {
        response_format: Some(ResponseFormat::JsonSchema {
            name: Some("weather".to_string()),
            description: Some("Structured weather report".to_string()),
            strict: None,
            schema: serde_json::json!({"type": "object"}),
        }),
        ..sample_prompt()
    };
    let rendered = adapter.render_request(&prompt).unwrap();
    assert_eq!(
        rendered["text"]["format"]["description"],
        "Structured weather report"
    );
    Ok(())
}

#[test]
fn chat_completions_outbound_renders_json_schema_description()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    let prompt = Prompt {
        response_format: Some(ResponseFormat::JsonSchema {
            name: Some("weather".to_string()),
            description: Some("Structured weather report".to_string()),
            strict: None,
            schema: serde_json::json!({"type": "object"}),
        }),
        ..sample_prompt()
    };
    let rendered = adapter.render_request(&prompt).unwrap();
    assert_eq!(
        rendered["response_format"]["json_schema"]["description"],
        "Structured weather report"
    );
    Ok(())
}

#[test]
fn json_schema_description_round_trips_openai_family() -> crate::gateway::model::error::Result<()> {
    // A description survives a same-protocol render→parse hop on both OpenAI
    // wires (Chat Completions and Responses), and is dropped on the
    // Anthropic/Google wires that carry no schema description.
    for proto in [ApiProtocol::ChatCompletions, ApiProtocol::Responses] {
        let adapter = adapter_for(proto.clone())?;
        let prompt = Prompt {
            response_format: Some(ResponseFormat::JsonSchema {
                name: Some("weather".to_string()),
                description: Some("Structured weather report".to_string()),
                strict: None,
                schema: serde_json::json!({"type": "object"}),
            }),
            ..sample_prompt()
        };
        let rendered = adapter.render_request(&prompt).unwrap();
        let back = adapter.parse_request(rendered).unwrap();
        match back.response_format {
            Some(ResponseFormat::JsonSchema { description, .. }) => {
                assert_eq!(
                    description.as_deref(),
                    Some("Structured weather report"),
                    "{proto:?} should round-trip the description"
                );
            }
            other => panic!("{proto:?}: expected JsonSchema, got {other:?}"),
        }
    }
    Ok(())
}

// ===== regression: empty-string continuation tool-name fragments tool calls =====
//
// Some OpenAI-compatible upstreams (e.g. Kimi / DeepSeek serving stacks that
// emit `functions.<name>:<idx>` tool ids) re-send `"function":{"name":""}` on
// every argument-continuation chunk. Treating that empty name as a *new* tool
// call fragmented one call into one broken `function_call` item per delta
// (item 0: real name + empty args; the rest: empty name + a partial-args
// fragment), so a Responses-API client rejected every item ("unsupported call"
// / "EOF while parsing function arguments") and looped forever.

/// Encode a canonical stream into Responses SSE and return the `function_call`
/// items present in the terminal `response.completed.output` array.
fn responses_encode_tool_items(
    parts: &[StreamPart],
) -> crate::gateway::model::error::Result<Vec<serde_json::Value>> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let mut encoder = adapter.stream_encoder("resp_repro", "kimi");
    let mut frames = Vec::new();
    for p in parts {
        frames.extend(encoder.encode(p).unwrap());
    }
    let completed = frames
        .iter()
        .find_map(|f| match f {
            SseFrame::Event { event, data } if event.as_deref() == Some("response.completed") => {
                Some(serde_json::from_str::<serde_json::Value>(data).unwrap())
            }
            _ => None,
        })
        .expect("response.completed present");
    Ok(completed["response"]["output"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["type"] == "function_call")
        .cloned()
        .collect())
}

/// Decoder normalizes an empty continuation `name` to `None` so the canonical
/// IR never carries `Some("")` as a (non-)name announcement.
#[test]
fn chat_decode_empty_continuation_name_normalized_to_none()
-> crate::gateway::model::error::Result<()> {
    let parts = decode_stream(
        ApiProtocol::ChatCompletions,
        &[
            (
                "",
                serde_json::json!({"choices":[{"delta":{"tool_calls":[
                    {"index":0,"id":"functions.exec_command:0","type":"function",
                     "function":{"name":"exec_command","arguments":""}}]}}]}),
            ),
            (
                "",
                serde_json::json!({"choices":[{"delta":{"tool_calls":[
                    {"index":0,"id":"functions.exec_command:0","type":"function",
                     "function":{"name":"","arguments":"{\"cmd\":\""}}]}}]}),
            ),
            (
                "",
                serde_json::json!({"choices":[{"delta":{"tool_calls":[
                    {"index":0,"id":"functions.exec_command:0","type":"function",
                     "function":{"name":"","arguments":"ls\"}"}}]}}]}),
            ),
            (
                "",
                serde_json::json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            ),
        ],
    )?;
    let names: Vec<Option<String>> = parts
        .iter()
        .filter_map(|p| match p {
            StreamPart::ToolCallDelta { name, .. } => Some(name.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(names[0].as_deref(), Some("exec_command"));
    assert_eq!(names[1], None, "empty continuation name normalized to None");
    assert_eq!(names[2], None, "empty continuation name normalized to None");
    Ok(())
}

/// End-to-end (chat upstream → Responses client): an empty-name continuation
/// stream re-encodes to exactly ONE function_call item with the full arguments.
#[test]
fn responses_encode_empty_continuation_name_single_tool_call()
-> crate::gateway::model::error::Result<()> {
    let parts = decode_stream(
        ApiProtocol::ChatCompletions,
        &[
            (
                "",
                serde_json::json!({"choices":[{"delta":{"tool_calls":[
                    {"index":0,"id":"functions.exec_command:0","type":"function",
                     "function":{"name":"exec_command","arguments":""}}]}}]}),
            ),
            (
                "",
                serde_json::json!({"choices":[{"delta":{"tool_calls":[
                    {"index":0,"id":"functions.exec_command:0","type":"function",
                     "function":{"name":"","arguments":"{\"cmd\":\""}}]}}]}),
            ),
            (
                "",
                serde_json::json!({"choices":[{"delta":{"tool_calls":[
                    {"index":0,"id":"functions.exec_command:0","type":"function",
                     "function":{"name":"","arguments":"ls\"}"}}]}}]}),
            ),
            (
                "",
                serde_json::json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            ),
        ],
    )?;
    let items = responses_encode_tool_items(&parts)?;
    assert_eq!(
        items.len(),
        1,
        "one tool call, not one item per delta: {items:?}"
    );
    assert_eq!(items[0]["name"], "exec_command");
    assert_eq!(items[0]["call_id"], "functions.exec_command:0");
    assert_eq!(items[0]["arguments"], "{\"cmd\":\"ls\"}");
    Ok(())
}

/// Encoder defense-in-depth: even if a `Some("")` continuation name reaches the
/// Responses encoder directly (any protocol decoder / future upstream), it is
/// treated as a continuation, not a new call.
#[test]
fn responses_encoder_treats_empty_name_delta_as_continuation()
-> crate::gateway::model::error::Result<()> {
    let id = "functions.exec_command:0".to_string();
    let parts = vec![
        StreamPart::ToolCallDelta {
            id: id.clone(),
            name: Some("exec_command".into()),
            arguments: "".into(),
            provider_metadata: Default::default(),
        },
        StreamPart::ToolCallDelta {
            id: id.clone(),
            name: Some("".into()),
            arguments: "{\"cmd\":\"".into(),
            provider_metadata: Default::default(),
        },
        StreamPart::ToolCallDelta {
            id: id.clone(),
            name: Some("".into()),
            arguments: "ls\"}".into(),
            provider_metadata: Default::default(),
        },
        StreamPart::Finish {
            reason: FinishReason::ToolCalls,
        },
    ];
    let items = responses_encode_tool_items(&parts)?;
    assert_eq!(
        items.len(),
        1,
        "empty-name deltas must not open new items: {items:?}"
    );
    assert_eq!(items[0]["name"], "exec_command");
    assert_eq!(items[0]["arguments"], "{\"cmd\":\"ls\"}");
    Ok(())
}

/// The empty-name continuation chunks used by the Codex repro, reused to prove
/// the Anthropic (Messages) and Gemini encoder paths behave the same way.
fn empty_continuation_name_chat_events() -> Vec<(&'static str, serde_json::Value)> {
    vec![
        (
            "",
            serde_json::json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"functions.exec_command:0","type":"function",
                 "function":{"name":"exec_command","arguments":""}}]}}]}),
        ),
        (
            "",
            serde_json::json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"functions.exec_command:0","type":"function",
                 "function":{"name":"","arguments":"{\"cmd\":\""}}]}}]}),
        ),
        (
            "",
            serde_json::json!({"choices":[{"delta":{"tool_calls":[
                {"index":0,"id":"functions.exec_command:0","type":"function",
                 "function":{"name":"","arguments":"ls\"}"}}]}}]}),
        ),
        (
            "",
            serde_json::json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
        ),
        (
            "",
            serde_json::json!({"choices":[],"usage":{"prompt_tokens":5,"completion_tokens":3,"total_tokens":8}}),
        ),
    ]
}

/// Encode a canonical stream as Anthropic Messages SSE and return one
/// `(name, accumulated_input_json)` per `tool_use` block (keyed by block index).
fn messages_encode_tool_blocks(
    parts: &[StreamPart],
) -> crate::gateway::model::error::Result<Vec<(String, String)>> {
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let mut encoder = adapter.stream_encoder("msg_repro", "claude");
    let mut frames = Vec::new();
    for p in parts {
        frames.extend(encoder.encode(p).unwrap());
    }
    use std::collections::BTreeMap;
    let mut blocks: BTreeMap<i64, (String, String)> = BTreeMap::new();
    for f in &frames {
        if let SseFrame::Event { event, data } = f {
            let v: serde_json::Value = serde_json::from_str(data).unwrap();
            match event.as_deref() {
                Some("content_block_start") if v["content_block"]["type"] == "tool_use" => {
                    let idx = v["index"].as_i64().unwrap_or(-1);
                    let name = v["content_block"]["name"]
                        .as_str()
                        .unwrap_or("")
                        .to_string();
                    blocks.entry(idx).or_insert((name, String::new()));
                }
                Some("content_block_delta") if v["delta"]["type"] == "input_json_delta" => {
                    let idx = v["index"].as_i64().unwrap_or(-1);
                    if let Some(b) = blocks.get_mut(&idx) {
                        b.1.push_str(v["delta"]["partial_json"].as_str().unwrap_or(""));
                    }
                }
                _ => {}
            }
        }
    }
    Ok(blocks.into_values().collect())
}

/// Anthropic path (e.g. headless Claude Code): an empty-name continuation
/// stream re-encodes to exactly ONE `tool_use` block with the full input,
/// rather than one empty-named block per delta.
#[test]
fn messages_encode_empty_continuation_name_single_tool_use()
-> crate::gateway::model::error::Result<()> {
    let parts = decode_stream(
        ApiProtocol::ChatCompletions,
        &empty_continuation_name_chat_events(),
    )?;
    let blocks = messages_encode_tool_blocks(&parts)?;
    assert_eq!(
        blocks.len(),
        1,
        "one tool_use block, not one per delta: {blocks:?}"
    );
    assert_eq!(blocks[0].0, "exec_command");
    assert_eq!(blocks[0].1, "{\"cmd\":\"ls\"}");
    Ok(())
}

/// Messages encoder defense-in-depth: a `Some("")` continuation reaching the
/// encoder directly is a continuation, not a new tool_use block.
#[test]
fn messages_encoder_treats_empty_name_delta_as_continuation()
-> crate::gateway::model::error::Result<()> {
    let id = "functions.exec_command:0".to_string();
    let parts = vec![
        StreamPart::ToolCallDelta {
            id: id.clone(),
            name: Some("exec_command".into()),
            arguments: "".into(),
            provider_metadata: Default::default(),
        },
        StreamPart::ToolCallDelta {
            id: id.clone(),
            name: Some("".into()),
            arguments: "{\"cmd\":\"".into(),
            provider_metadata: Default::default(),
        },
        StreamPart::ToolCallDelta {
            id: id.clone(),
            name: Some("".into()),
            arguments: "ls\"}".into(),
            provider_metadata: Default::default(),
        },
        observed_fixture_usage_part(),
        StreamPart::Finish {
            reason: FinishReason::ToolCalls,
        },
    ];
    let blocks = messages_encode_tool_blocks(&parts)?;
    assert_eq!(
        blocks.len(),
        1,
        "empty-name deltas must not open new blocks: {blocks:?}"
    );
    assert_eq!(blocks[0].0, "exec_command");
    assert_eq!(blocks[0].1, "{\"cmd\":\"ls\"}");
    Ok(())
}

// ===== server-side tool loop: ServerToolCall / ServerToolResult rendering =====

fn server_call(id: &str, arguments: &str) -> StreamPart {
    StreamPart::ServerToolCall {
        id: id.into(),
        name: "docs__search".into(),
        arguments: arguments.into(),
        server_name: Some("docs".into()),
        dynamic: true,
        provider_metadata: Default::default(),
    }
}

fn server_result(id: &str, output: ToolResultOutput) -> StreamPart {
    StreamPart::ServerToolResult {
        call_id: id.into(),
        tool_name: Some("docs__search".into()),
        output,
        dynamic: true,
        provider_metadata: Default::default(),
    }
}

fn text_output(value: &str) -> ToolResultOutput {
    ToolResultOutput::Text {
        value: value.into(),
    }
}

fn server_tool_call_parts() -> [StreamPart; 2] {
    [
        server_call("c1", "{\"q\":\"rust\"}"),
        server_result("c1", text_output("found it")),
    ]
}

fn client_call_start(id: &str) -> StreamPart {
    StreamPart::ToolCallDelta {
        id: id.into(),
        name: Some("get_weather".into()),
        arguments: "{}".into(),
        provider_metadata: Default::default(),
    }
}

fn client_call_end(id: &str) -> StreamPart {
    StreamPart::ToolCallEnd {
        id: id.into(),
        boundary: ToolCallBoundary::Turn { complete: true },
    }
}

fn text_delta(text: &str) -> StreamPart {
    StreamPart::TextDelta { text: text.into() }
}

/// `parts` followed by the usage and the finish that every complete stream has.
fn finished(parts: impl IntoIterator<Item = StreamPart>, reason: FinishReason) -> Vec<StreamPart> {
    parts
        .into_iter()
        .chain([
            StreamPart::Usage {
                usage: Usage {
                    prompt_tokens: 1,
                    completion_tokens: 1,
                    ..Default::default()
                },
            },
            StreamPart::Finish { reason },
        ])
        .collect()
}

/// Render the non-streaming response that holds what `parts` stream.
fn render_collected(
    protocol: ApiProtocol,
    parts: &[StreamPart],
) -> crate::gateway::model::error::Result<serde_json::Value> {
    let result =
        futures::executor::block_on(crate::gateway::model::stream::collect::collect_generate(
            futures::stream::iter(parts.iter().cloned().map(Ok::<_, ModelError>)),
        ))?;
    adapter_for(protocol)?.render_response(&result, &sample_prompt(), "resp_m")
}

/// The Responses output items without the message IDs, which only a stream has.
fn responses_output(response: &serde_json::Value) -> Vec<serde_json::Value> {
    let mut items = response["output"].as_array().cloned().unwrap_or_default();
    for item in &mut items {
        if item["type"] != "mcp_call"
            && let Some(fields) = item.as_object_mut()
        {
            fields.remove("id");
            fields.remove("status");
        }
    }
    items
}

fn terminal_response(events: &[(String, serde_json::Value)]) -> serde_json::Value {
    events
        .last()
        .map(|(_, data)| data["response"].clone())
        .unwrap_or_default()
}

/// Each event as `<name without "response."> #<output_index>`, from the first
/// output item on and without the terminal.
fn responses_item_events(events: &[(String, serde_json::Value)]) -> Vec<String> {
    events
        .iter()
        .filter_map(|(name, data)| {
            let index = data["output_index"].as_u64()?;
            Some(format!("{} #{index}", name.trim_start_matches("response.")))
        })
        .collect()
}

/// The started content blocks of a Messages stream as `(index, block)`.
fn messages_blocks(events: &[(String, serde_json::Value)]) -> Vec<(u64, serde_json::Value)> {
    events
        .iter()
        .filter(|(name, _)| name == "content_block_start")
        .map(|(_, data)| {
            (
                data["index"].as_u64().unwrap_or(u64::MAX),
                data["content_block"].clone(),
            )
        })
        .collect()
}

#[test]
fn messages_encodes_server_tool_call_and_result_blocks() -> crate::gateway::model::error::Result<()>
{
    let parts = finished(server_tool_call_parts(), FinishReason::Stop);
    let events = encode_stream_events(ApiProtocol::Messages, &parts)?;
    let expected = [
        serde_json::json!({
            "type": "mcp_tool_use", "id": "c1", "name": "docs__search",
            "server_name": "docs", "input": {"q": "rust"},
        }),
        serde_json::json!({
            "type": "mcp_tool_result", "tool_use_id": "c1", "is_error": false,
            "content": [{"type": "text", "text": "found it"}],
        }),
    ];
    assert_eq!(
        messages_blocks(&events),
        [(0, expected[0].clone()), (1, expected[1].clone())]
    );
    // A client whose SDK ignores input deltas of this block still has the input.
    assert!(
        events.iter().all(|(name, _)| name != "content_block_delta"),
        "the input must stand in the opening block only: {events:?}"
    );
    let response = render_collected(ApiProtocol::Messages, &parts)?;
    assert_eq!(response["content"], serde_json::json!(expected));
    Ok(())
}

#[test]
fn messages_server_tool_results_have_one_form_in_stream_and_response()
-> crate::gateway::model::error::Result<()> {
    for (output, is_error, text) in [
        (text_output("hit"), false, "hit"),
        (
            ToolResultOutput::ErrorText {
                value: "boom".into(),
            },
            true,
            "boom",
        ),
        (
            ToolResultOutput::ExecutionDenied {
                reason: Some("no".into()),
            },
            true,
            "execution denied: no",
        ),
    ] {
        let parts = finished(
            [server_call("c1", "{}"), server_result("c1", output)],
            FinishReason::Stop,
        );
        let expected = serde_json::json!({
            "type": "mcp_tool_result", "tool_use_id": "c1", "is_error": is_error,
            "content": [{"type": "text", "text": text}],
        });
        let events = encode_stream_events(ApiProtocol::Messages, &parts)?;
        assert_eq!(messages_blocks(&events)[1].1, expected);
        let response = render_collected(ApiProtocol::Messages, &parts)?;
        assert_eq!(response["content"][1], expected);
    }
    Ok(())
}

#[test]
fn messages_server_tool_arguments_follow_the_block_type() -> crate::gateway::model::error::Result<()>
{
    // `input` is an object on this wire. A model that calls a tool without
    // parameters can write something else.
    for arguments in ["", "{broken", "null", "[]", "\"x\""] {
        let parts = finished(
            [
                server_call("c1", arguments),
                server_result("c1", text_output("hit")),
            ],
            FinishReason::Stop,
        );
        let events = encode_stream_events(ApiProtocol::Messages, &parts)?;
        let opened = messages_blocks(&events)[0].1.clone();
        assert_eq!(opened["input"], serde_json::json!({}), "{arguments}");
        let response = render_collected(ApiProtocol::Messages, &parts)?;
        assert_eq!(response["content"][0], opened, "{arguments}");
    }

    // `server_tool_use` keeps the framing of Anthropic's own server tools.
    let events = encode_stream_events(
        ApiProtocol::Messages,
        &[StreamPart::ServerToolCall {
            id: "s1".into(),
            name: "web_search".into(),
            arguments: "{\"query\":\"rust\"}".into(),
            server_name: None,
            dynamic: false,
            provider_metadata: Default::default(),
        }],
    )?;
    assert_eq!(
        messages_blocks(&events)[0].1,
        serde_json::json!({
            "type": "server_tool_use", "id": "s1", "name": "web_search", "input": {},
        })
    );
    assert!(events.iter().any(|(name, data)| {
        name == "content_block_delta"
            && data["delta"]
                == serde_json::json!({
                    "type": "input_json_delta", "partial_json": "{\"query\":\"rust\"}",
                })
    }));
    Ok(())
}

#[test]
fn messages_server_tools_overlap_each_other_and_wait_for_a_client_call()
-> crate::gateway::model::error::Result<()> {
    let kinds = |events: &[(String, serde_json::Value)]| -> Vec<(u64, String, String)> {
        messages_blocks(events)
            .into_iter()
            .map(|(index, block)| {
                let id = block["id"].as_str().or(block["tool_use_id"].as_str());
                (
                    index,
                    block["type"].as_str().unwrap_or_default().to_string(),
                    id.unwrap_or_default().to_string(),
                )
            })
            .collect()
    };
    let block = |index: u64, kind: &str, id: &str| (index, kind.to_string(), id.to_string());

    let parallel = [
        server_call("c0", "{}"),
        server_call("c1", "{}"),
        server_result("c1", text_output("second")),
        server_result("c0", text_output("first")),
    ];
    assert_eq!(
        kinds(&encode_stream_events(ApiProtocol::Messages, &parallel)?),
        [
            block(0, "mcp_tool_use", "c0"),
            block(1, "mcp_tool_use", "c1"),
            block(2, "mcp_tool_result", "c1"),
            block(3, "mcp_tool_result", "c0"),
        ]
    );

    let mixed = finished(
        [
            client_call_start("w"),
            server_call("c1", "{}"),
            server_result("c1", text_output("hit")),
            client_call_end("w"),
        ],
        FinishReason::ToolCalls,
    );
    let events = encode_stream_events(ApiProtocol::Messages, &mixed)?;
    assert_eq!(
        kinds(&events),
        [
            block(0, "tool_use", "w"),
            block(1, "mcp_tool_use", "c1"),
            block(2, "mcp_tool_result", "c1"),
        ]
    );
    let stop = events.iter().find(|(name, _)| name == "message_delta");
    assert_eq!(
        stop.map(|(_, data)| &data["delta"]["stop_reason"]),
        Some(&serde_json::json!("tool_use"))
    );
    Ok(())
}

#[test]
fn responses_announces_an_mcp_call_before_its_result() -> crate::gateway::model::error::Result<()> {
    let arguments = "{\"q\":\"rust\"}";
    let parts = finished(
        server_tool_call_parts()
            .into_iter()
            .chain([text_delta("done")]),
        FinishReason::Stop,
    );
    let events = encode_stream_events(ApiProtocol::Responses, &parts)?;
    let done = serde_json::json!({
        "type": "mcp_call", "id": "c1", "name": "docs__search", "server_label": "docs",
        "arguments": arguments, "output": "found it", "error": null, "status": "completed",
    });
    let item_events: Vec<_> = events
        .iter()
        .filter(|(_, data)| data["output_index"] == 0)
        .map(|(name, data)| {
            let mut data = data.clone();
            if let Some(fields) = data.as_object_mut() {
                fields.remove("sequence_number");
                fields.remove("type");
                fields.remove("output_index");
            }
            (name.as_str(), data)
        })
        .collect();
    assert_eq!(
        item_events,
        [
            (
                "response.output_item.added",
                serde_json::json!({"item": {
                    "type": "mcp_call", "id": "c1", "name": "docs__search",
                    "server_label": "docs", "arguments": "", "status": "in_progress",
                }})
            ),
            (
                "response.mcp_call.in_progress",
                serde_json::json!({"item_id": "c1"})
            ),
            (
                "response.mcp_call_arguments.delta",
                serde_json::json!({"item_id": "c1", "delta": arguments})
            ),
            (
                "response.mcp_call_arguments.done",
                serde_json::json!({"item_id": "c1", "arguments": arguments})
            ),
            (
                "response.mcp_call.completed",
                serde_json::json!({"item_id": "c1"})
            ),
            (
                "response.output_item.done",
                serde_json::json!({"item": done})
            ),
        ]
    );
    let streamed = responses_output(&terminal_response(&events));
    assert_eq!(streamed[0], done);
    assert_eq!(streamed[1]["content"][0]["text"], "done");
    let response = render_collected(ApiProtocol::Responses, &parts)?;
    assert_eq!(responses_output(&response), streamed);

    // The call is visible while its tool still runs.
    let events = encode_stream_events(ApiProtocol::Responses, &[server_call("c1", "")])?;
    assert_eq!(
        responses_item_events(&events),
        [
            "output_item.added #0",
            "mcp_call.in_progress #0",
            "mcp_call_arguments.done #0",
        ]
    );
    Ok(())
}

#[test]
fn responses_mcp_call_outcomes_have_one_form_in_stream_and_response()
-> crate::gateway::model::error::Result<()> {
    let error = |text: &str| {
        serde_json::json!({
            "type": "mcp_tool_execution_error", "content": [{"type": "text", "text": text}],
        })
    };
    let null = serde_json::Value::Null;
    let failed = Some("response.mcp_call.failed");
    let completed = Some("response.mcp_call.completed");
    for (output, recorded, status, text, error, event) in [
        (
            text_output("hit"),
            None,
            "completed",
            serde_json::json!("hit"),
            null.clone(),
            completed,
        ),
        (
            ToolResultOutput::Json {
                value: serde_json::json!({"a": 1}),
            },
            None,
            "completed",
            serde_json::json!("{\"a\":1}"),
            null.clone(),
            completed,
        ),
        (
            ToolResultOutput::ErrorText {
                value: "boom".into(),
            },
            None,
            "failed",
            null.clone(),
            error("boom"),
            failed,
        ),
        (
            ToolResultOutput::ErrorJson {
                value: serde_json::json!({"code": 7}),
            },
            None,
            "failed",
            null.clone(),
            error("{\"code\":7}"),
            failed,
        ),
        (
            ToolResultOutput::ExecutionDenied { reason: None },
            None,
            "failed",
            null.clone(),
            error("execution denied: "),
            failed,
        ),
        // A call that did not run has neither an outcome event nor an error.
        (
            text_output("marker"),
            Some("incomplete"),
            "incomplete",
            serde_json::json!("marker"),
            null.clone(),
            None,
        ),
        (
            ToolResultOutput::ErrorText {
                value: "marker".into(),
            },
            Some("incomplete"),
            "incomplete",
            serde_json::json!("marker"),
            null.clone(),
            None,
        ),
    ] {
        let mut metadata = ProviderMetadata::new();
        if let Some(recorded) = recorded {
            set_provider_metadata(&mut metadata, "openai", "status", recorded.into());
        }
        let parts = finished(
            [
                server_call("c1", "{}"),
                StreamPart::ServerToolResult {
                    call_id: "c1".into(),
                    tool_name: None,
                    output,
                    dynamic: true,
                    provider_metadata: metadata,
                },
            ],
            FinishReason::Stop,
        );
        let expected = serde_json::json!({
            "type": "mcp_call", "id": "c1", "name": "docs__search", "server_label": "docs",
            "arguments": "{}", "output": text, "error": error, "status": status,
        });
        let events = encode_stream_events(ApiProtocol::Responses, &parts)?;
        let outcomes: Vec<_> = events
            .iter()
            .map(|(name, _)| name.as_str())
            .filter(|name| {
                name.starts_with("response.mcp_call.") && !name.ends_with(".in_progress")
            })
            .collect();
        assert_eq!(outcomes, event.into_iter().collect::<Vec<_>>());
        assert_eq!(
            terminal_response(&events)["output"],
            serde_json::json!([expected])
        );
        let response = render_collected(ApiProtocol::Responses, &parts)?;
        assert_eq!(response["output"], serde_json::json!([expected]));

        // The item comes back as input with everything a later request needs.
        let replayed = adapter_for(ApiProtocol::Responses)?.parse_request(
            serde_json::json!({"model": "m", "input": response["output"].clone()}),
        )?;
        let body = replayed
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .find_map(|content| match content {
                Content::ToolResult {
                    output: ToolResultOutput::Json { value },
                    ..
                } => Some(value.clone()),
                _ => None,
            });
        let mut expected_body = serde_json::json!({
            "type": "call", "serverLabel": "docs", "name": "docs__search", "arguments": "{}",
        });
        let field = if text.is_null() { "error" } else { "output" };
        expected_body[field] = expected[field].clone();
        assert_eq!(body, Some(expected_body));
    }
    Ok(())
}

#[test]
fn responses_parallel_mcp_calls_finish_in_any_order() -> crate::gateway::model::error::Result<()> {
    let parts = finished(
        [
            server_call("c0", ""),
            server_call("c1", ""),
            server_result("c1", text_output("second")),
            server_result("c0", text_output("first")),
        ],
        FinishReason::Stop,
    );
    let events = encode_stream_events(ApiProtocol::Responses, &parts)?;
    assert_eq!(
        responses_item_events(&events),
        [
            "output_item.added #0",
            "mcp_call.in_progress #0",
            "mcp_call_arguments.done #0",
            "output_item.added #1",
            "mcp_call.in_progress #1",
            "mcp_call_arguments.done #1",
            "mcp_call.completed #1",
            "output_item.done #1",
            "mcp_call.completed #0",
            "output_item.done #0",
        ]
    );
    let streamed = responses_output(&terminal_response(&events));
    let results: Vec<_> = streamed
        .iter()
        .map(|item| (item["id"].as_str(), item["output"].as_str()))
        .collect();
    assert_eq!(
        results,
        [(Some("c0"), Some("first")), (Some("c1"), Some("second"))]
    );
    let response = render_collected(ApiProtocol::Responses, &parts)?;
    assert_eq!(responses_output(&response), streamed);
    Ok(())
}

#[test]
fn responses_mcp_call_separates_the_text_around_it() -> crate::gateway::model::error::Result<()> {
    let parts = finished(
        [
            text_delta("before"),
            server_call("c1", ""),
            text_delta("same step"),
            server_result("c1", text_output("hit")),
            text_delta("next step"),
        ],
        FinishReason::Stop,
    );
    let events = encode_stream_events(ApiProtocol::Responses, &parts)?;
    let message = |text: &str| {
        serde_json::json!({
            "type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": text}],
        })
    };
    let call = serde_json::json!({
        "type": "mcp_call", "id": "c1", "name": "docs__search", "server_label": "docs",
        "arguments": "", "output": "hit", "error": null, "status": "completed",
    });
    let expected = [
        message("before"),
        call,
        message("same step"),
        message("next step"),
    ];
    assert_eq!(responses_output(&terminal_response(&events)), expected);

    let text = |text: &str| Content::Text {
        text: text.into(),
        provider_metadata: Default::default(),
    };
    let mut metadata = ProviderMetadata::new();
    set_provider_metadata(&mut metadata, "anthropic", "type", "mcp-tool-use".into());
    set_provider_metadata(&mut metadata, "anthropic", "serverName", "docs".into());
    let result = GenerateResult {
        content: vec![
            text("before"),
            Content::ToolCall {
                id: "c1".into(),
                name: "docs__search".into(),
                arguments: String::new(),
                provider_executed: true,
                dynamic: true,
                provider_metadata: metadata,
            },
            text("same step"),
            Content::ToolResult {
                call_id: "c1".into(),
                tool_name: None,
                output: text_output("hit"),
                dynamic: true,
                provider_metadata: Default::default(),
            },
            text("next step"),
        ],
        usage: None,
        finish_reason: Some(FinishReason::Stop),
        response_id: None,
        stop_details: None,
        provider_metadata: Default::default(),
    };
    let response = adapter_for(ApiProtocol::Responses)?.render_response(
        &result,
        &sample_prompt(),
        "resp_m",
    )?;
    assert_eq!(responses_output(&response), expected);
    Ok(())
}

#[test]
fn responses_mcp_call_runs_beside_an_open_client_call() -> crate::gateway::model::error::Result<()>
{
    let parts = finished(
        [
            client_call_start("w"),
            server_call("c1", ""),
            server_result("c1", text_output("hit")),
            client_call_end("w"),
        ],
        FinishReason::ToolCalls,
    );
    let events = encode_stream_events(ApiProtocol::Responses, &parts)?;
    assert_eq!(
        responses_item_events(&events),
        [
            "output_item.added #0",
            "function_call_arguments.delta #0",
            "output_item.added #1",
            "mcp_call.in_progress #1",
            "mcp_call_arguments.done #1",
            "mcp_call.completed #1",
            "output_item.done #1",
            "function_call_arguments.done #0",
            "output_item.done #0",
        ]
    );
    let response = terminal_response(&events);
    assert_eq!(response["status"], "completed");
    let streamed = responses_output(&response);
    assert_eq!(streamed[0]["type"], "function_call");
    assert_eq!(streamed[0]["call_id"], "w");
    assert_eq!(streamed[1]["type"], "mcp_call");
    assert_eq!(streamed[1]["status"], "completed");
    let collected = render_collected(ApiProtocol::Responses, &parts)?;
    assert_eq!(responses_output(&collected), streamed);
    Ok(())
}

#[test]
fn responses_refuses_an_mcp_call_and_result_that_do_not_pair()
-> crate::gateway::model::error::Result<()> {
    let usage = StreamPart::Usage {
        usage: Default::default(),
    };
    for reason in [FinishReason::Stop, FinishReason::Length] {
        let adapter = adapter_for(ApiProtocol::Responses)?;
        let mut encoder = adapter.stream_encoder("resp_m", "test-model");
        encoder.encode(&server_call("c0", ""))?;
        encoder.encode(&server_call("c1", "{\"q\":1}"))?;
        encoder.encode(&server_result("c0", text_output("hit")))?;
        encoder.encode(&usage)?;
        assert!(encoder.encode(&StreamPart::Finish { reason }).is_err());
        // The failure that follows shows the call as interrupted, not as done.
        let frames = encoder.encode_error("server tool call has no result");
        let Some(SseFrame::Event { data, .. }) = frames.last() else {
            panic!("a failed terminal")
        };
        let data: serde_json::Value = serde_json::from_str(data).unwrap();
        assert_eq!(data["type"], "response.failed");
        assert_eq!(data["response"]["output"][0]["status"], "completed");
        assert_eq!(
            data["response"]["output"][1],
            serde_json::json!({
                "type": "mcp_call", "id": "c1", "name": "docs__search", "server_label": "docs",
                "arguments": "{\"q\":1}", "status": "incomplete",
            })
        );
    }

    let adapter = adapter_for(ApiProtocol::Responses)?;
    let mut encoder = adapter.stream_encoder("resp_m", "test-model");
    let result = server_result("c1", text_output("hit"));
    assert!(encoder.encode(&result).is_err());
    encoder.encode(&server_call("c1", ""))?;
    assert!(encoder.encode(&server_call("c1", "")).is_err());
    encoder.encode(&result)?;
    assert!(encoder.encode(&result).is_err());

    // A native item cannot be placed while a call waits for its result.
    let native = StreamPart::ResponsesItem {
        item: serde_json::json!({"type": "clock_call", "id": "clock", "call_id": "k"}),
    };
    encoder.encode(&server_call("c2", ""))?;
    assert!(encoder.encode(&native).is_err());
    encoder.encode(&server_result("c2", text_output("hit")))?;
    encoder.encode(&native)?;
    Ok(())
}

#[test]
fn responses_unlabeled_server_tool_appears_with_its_result()
-> crate::gateway::model::error::Result<()> {
    let call = StreamPart::ServerToolCall {
        id: "c1".into(),
        name: "fetch".into(),
        arguments: "{}".into(),
        server_name: None,
        dynamic: true,
        provider_metadata: Default::default(),
    };
    let parts = finished(
        [call, server_result("c1", text_output("page"))],
        FinishReason::Stop,
    );
    let events = encode_stream_events(ApiProtocol::Responses, &parts)?;
    assert_eq!(
        responses_item_events(&events),
        ["output_item.added #0", "output_item.done #0"]
    );
    let expected = serde_json::json!([{
        "type": "mcp_call", "id": "c1", "name": "fetch", "arguments": "{}",
        "output": "page", "error": null, "status": "completed",
    }]);
    assert_eq!(terminal_response(&events)["output"], expected);
    // The call ran, so it is not handed to the client as a `function_call`.
    let response = render_collected(ApiProtocol::Responses, &parts)?;
    assert_eq!(response["output"], expected);
    Ok(())
}

// ===== stable order of unmodelled members =====

/// Two parses of one request hold their unmodelled members in maps with
/// different random orders. The rendered bytes must not depend on them, or a
/// provider's prompt cache and a replayed history would see another request.
#[test]
fn unmodelled_members_render_in_a_stable_order() -> crate::gateway::model::error::Result<()> {
    let members = |body: &mut serde_json::Value| {
        for index in (0..16).rev() {
            body[format!("member_{index:02}")] = index.into();
        }
    };
    for protocol in all_protocols() {
        let mut body = minimal_request(protocol.clone())?;
        members(&mut body);
        match protocol {
            ApiProtocol::Responses => {
                body["reasoning"] = serde_json::json!({"effort": "low"});
                members(&mut body["reasoning"]);
                body["text"] = serde_json::json!({"format": {"type": "text"}});
                members(&mut body["text"]);
                body["tools"] = serde_json::json!([{"type": "web_search"}]);
                members(&mut body["tools"][0]);
            }
            ApiProtocol::Messages => {
                body["output_config"] = serde_json::json!({"effort": "low"});
                members(&mut body["output_config"]);
                body["tools"] = serde_json::json!([
                    {"type": "web_search_20250305", "name": "web_search"},
                    {"name": "f", "input_schema": {"type": "object"}},
                ]);
                members(&mut body["tools"][0]);
                members(&mut body["tools"][1]);
            }
            _ => {}
        }
        let adapter = adapter_for(protocol.clone())?;
        let render = || -> crate::gateway::model::error::Result<serde_json::Value> {
            let mut prompt = adapter.parse_request(body.clone())?;
            for index in 0..16 {
                prompt
                    .params
                    .supplemental_extra
                    .insert(format!("member_{index:02}_default"), true.into());
            }
            // A server default does not replace what the caller sent.
            prompt
                .params
                .supplemental_extra
                .insert("member_03".into(), "default".into());
            adapter.render_request(&prompt)
        };
        let first = render()?;
        assert_eq!(first["member_03"], 3);
        assert_eq!(first["member_03_default"], true);
        assert_eq!(first.to_string(), render()?.to_string(), "{protocol:?}");
    }

    // The same when the text format is the canonical JSON schema.
    let mut body = minimal_request(ApiProtocol::Responses)?;
    body["text"] = serde_json::json!({
        "format": {"type": "json_schema", "name": "n", "schema": {"type": "object"}},
    });
    members(&mut body["text"]);
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let first = adapter.render_request(&adapter.parse_request(body.clone())?)?;
    let second = adapter.render_request(&adapter.parse_request(body)?)?;
    assert_eq!(first["text"]["member_15"], 15);
    assert_eq!(first.to_string(), second.to_string());
    Ok(())
}

/// Regression #560: some OpenAI-compatible upstreams (e.g. DeepSeek / Kimi)
/// stream a tool call whose FIRST `tool_calls` delta carries only `id` +
/// partial `arguments`, delivering `function.name` in a LATER delta. The Chat
/// Completions stream encoder must hold the tool call's opening chunk back until
/// the name is known, so the first `tool_calls` chunk a client sees always
/// carries a string `function.name`. Otherwise strict clients (the Vercel AI
/// SDK `@ai-sdk/openai-compatible` / opencode) abort the stream with
/// `AI_InvalidResponseDataError: Expected 'function.name' to be a string`.
/// <https://github.com/anomalyco/opencode/issues/24137>
#[test]
fn chat_encode_late_tool_name_first_chunk_carries_name() -> crate::gateway::model::error::Result<()>
{
    let parts = decode_stream(
        ApiProtocol::ChatCompletions,
        &[
            // First delta: id + empty arguments, NO function.name yet.
            (
                "",
                serde_json::json!({"choices":[{"delta":{"tool_calls":[
                    {"index":0,"id":"call_123","type":"function",
                     "function":{"arguments":""}}]}}]}),
            ),
            // The name arrives only on the second delta, alongside partial args.
            (
                "",
                serde_json::json!({"choices":[{"delta":{"tool_calls":[
                    {"index":0,"id":"call_123","type":"function",
                     "function":{"name":"bash","arguments":"{\"cmd\":\""}}]}}]}),
            ),
            // Continuation re-sends an empty name (normalized to None upstream).
            (
                "",
                serde_json::json!({"choices":[{"delta":{"tool_calls":[
                    {"index":0,"id":"call_123","type":"function",
                     "function":{"name":"","arguments":"ls\"}"}}]}}]}),
            ),
            (
                "",
                serde_json::json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
            ),
        ],
    )?;
    let events = encode_stream_events(ApiProtocol::ChatCompletions, &parts)?;

    // Every emitted `tool_calls[]` delta, in wire order.
    let tool_deltas: Vec<serde_json::Value> = events
        .iter()
        .filter_map(|(_, chunk)| chunk["choices"][0]["delta"].get("tool_calls").cloned())
        .flat_map(|tc| tc.as_array().cloned().unwrap_or_default())
        .collect();

    // The FIRST tool_calls chunk the client sees must name the function.
    let first = tool_deltas
        .first()
        .expect("at least one tool_calls delta is emitted");
    assert_eq!(
        first["function"]["name"], "bash",
        "first streamed tool_calls chunk must carry a string function.name; got {first}"
    );
    assert_eq!(first["id"], "call_123", "tool-call id is preserved");

    // All argument fragments survive the buffering, in order.
    let args: String = tool_deltas
        .iter()
        .filter_map(|d| d["function"]["arguments"].as_str())
        .collect();
    assert_eq!(
        args, "{\"cmd\":\"ls\"}",
        "argument fragments survive the hold-until-name buffering: {tool_deltas:?}"
    );
    Ok(())
}

#[test]
fn coarse_wires_drop_server_tool_activity() -> crate::gateway::model::error::Result<()> {
    // Chat Completions and Generate Content have no server-tool / MCP stream
    // form; the activity is dropped (the final answer still streams).
    {
        let proto = ApiProtocol::ChatCompletions;
        let events = encode_stream_events(proto.clone(), &server_tool_call_parts())?;
        assert!(
            !events.iter().any(|(_, d)| {
                let s = d.to_string();
                s.contains("mcp_tool_use")
                    || s.contains("mcp_call")
                    || s.contains("server_tool_use")
            }),
            "coarse wire {proto:?} must drop server-tool activity: {events:?}"
        );
    }
    Ok(())
}

#[test]
fn responses_additional_tools_preserve_namespaces_and_custom_grammars()
-> crate::gateway::model::error::Result<()> {
    let tools = serde_json::json!([{
        "type": "namespace", "name": "functions", "description": "Workspace tools",
        "tools": [
            {"type": "custom", "name": "exec", "format": {"type": "grammar", "syntax": "lark", "definition": "start: /.+/"}},
            {"type": "function", "name": "read_file", "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}}
        ]
    }]);
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let prompt = adapter.parse_request(serde_json::json!({
        "model": "m", "input": [
            {"type": "additional_tools", "id": "tools-1", "role": "developer", "tools": tools},
            {"role": "user", "content": "Read README.md"}
        ]
    }))?;
    assert_eq!(prompt.messages.len(), 1);
    assert_eq!(adapter.render_request(&prompt)?["tools"], tools);
    assert!(
        adapter
            .parse_request(serde_json::json!({
                "input": [{"type": "additional_tools", "tools": "invalid"}]
            }))
            .is_err(),
        "malformed declarations must not silently disable tools"
    );
    Ok(())
}

#[test]
fn responses_custom_tool_calls_and_results_round_trip() -> crate::gateway::model::error::Result<()>
{
    let adapter = adapter_for(ApiProtocol::Responses)?;
    for (kind, field, arguments) in [
        (
            "custom_tool_call",
            "input",
            "text(await tools.read_file({path: 'README.md'}));",
        ),
        ("function_call", "arguments", r#"{"path":"README.md"}"#),
    ] {
        let call = serde_json::json!({"type": kind, "call_id": "c1", "namespace": "functions", "name": "read", (field): arguments});
        let result = serde_json::json!({"type": if kind == "custom_tool_call" {"custom_tool_call_output"} else {"function_call_output"}, "call_id": "c1", "output": "Fixture contents"});
        let prompt =
            adapter.parse_request(serde_json::json!({"model":"m", "input":[call, result]}))?;
        assert_eq!(
            adapter.render_request(&prompt)?["input"],
            serde_json::json!([call, result])
        );
        let parsed = adapter.parse_response(
            serde_json::json!({"id":"r1", "status":"completed", "output":[call]}),
        )?;
        let rendered = adapter.render_response(&parsed, &prompt, "r1")?;
        assert_eq!(rendered["output"][0], call);
    }
    Ok(())
}

#[test]
fn responses_custom_tool_stream_preserves_type_namespace_and_text()
-> crate::gateway::model::error::Result<()> {
    let adapter = adapter_for(ApiProtocol::Responses)?;
    let mut decoder = adapter.stream_decoder();
    let mut encoder = adapter.stream_encoder("r1", "m");
    let mut frames = Vec::new();
    for event in [
        serde_json::json!({"type":"response.output_item.added", "output_index":0, "item":{"id":"custom1", "type":"custom_tool_call", "call_id":"c1", "namespace":"functions", "name":"exec", "input":""}}),
        serde_json::json!({"type":"response.custom_tool_call_input.delta", "item_id":"custom1", "delta":"const path = 'README.md';\n"}),
        serde_json::json!({"type":"response.custom_tool_call_input.delta", "item_id":"custom1", "delta":"text(await tools.read_file({path}));"}),
    ] {
        for part in decoder.decode(&SseEvent {
            event: None,
            data: event.to_string(),
        })? {
            frames.extend(encoder.encode(&part)?);
        }
    }
    frames.extend(encoder.encode(&StreamPart::Finish {
        reason: FinishReason::Stop,
    })?);
    let mut completed = None;
    let mut delta_count = 0;
    for frame in frames {
        if let SseFrame::Event { event, data } = frame {
            let value: serde_json::Value = serde_json::from_str(&data).map_err(|e| {
                crate::gateway::model::error::ModelError::invalid_request(e.to_string())
            })?;
            if event.as_deref() == Some("response.custom_tool_call_input.delta") {
                delta_count += 1;
            }
            if event.as_deref() == Some("response.completed") {
                completed = Some(value);
            }
        }
    }
    let completed = completed.ok_or_else(|| {
        crate::gateway::model::error::ModelError::invalid_request("missing completion")
    })?;
    let item = &completed["response"]["output"][0];
    assert_eq!(delta_count, 2);
    assert_eq!(item["type"], "custom_tool_call");
    assert_eq!(item["namespace"], "functions");
    assert_eq!(item["name"], "exec");
    assert_eq!(item["call_id"], "c1");
    assert_eq!(
        item["input"],
        "const path = 'README.md';\ntext(await tools.read_file({path}));"
    );
    assert!(item.get("arguments").is_none());
    Ok(())
}

#[test]
fn history_projection_responses_preserves_interleaved_content_order()
-> crate::gateway::model::error::Result<()> {
    let mut prompt = sample_prompt();
    prompt.system = None;
    prompt.messages = vec![
        Message {
            prefix: None,
            role: Role::Assistant,
            content: vec![
                Content::Text {
                    text: "before".into(),
                    provider_metadata: Default::default(),
                },
                Content::ToolCall {
                    id: "call_a".into(),
                    name: "a".into(),
                    arguments: "{}".into(),
                    provider_executed: false,
                    dynamic: false,
                    provider_metadata: Default::default(),
                },
            ],
        },
        Message {
            prefix: None,
            role: Role::Tool,
            content: vec![Content::ToolResult {
                call_id: "call_a".into(),
                tool_name: None,
                dynamic: false,
                provider_metadata: Default::default(),
                output: ToolResultOutput::Content {
                    value: vec![
                        ToolResultContentPart::Text {
                            text: "between".into(),
                        },
                        ToolResultContentPart::Media {
                            media_type: "image/png".into(),
                            data: DataContent::Url {
                                url: "https://example.com/image.png".into(),
                            },
                            filename: None,
                            provider_metadata: Default::default(),
                        },
                    ],
                },
            }],
        },
        Message {
            prefix: None,
            role: Role::Assistant,
            content: vec![Content::ToolCall {
                id: "call_b".into(),
                name: "b".into(),
                arguments: "{}".into(),
                provider_executed: false,
                dynamic: false,
                provider_metadata: Default::default(),
            }],
        },
        Message {
            prefix: None,
            role: Role::Tool,
            content: vec![Content::ToolResult {
                call_id: "call_b".into(),
                tool_name: None,
                output: ToolResultOutput::Text {
                    value: "done".into(),
                },
                dynamic: false,
                provider_metadata: Default::default(),
            }],
        },
        Message::text(Role::Assistant, "after"),
    ];
    let responses = responses::ResponsesAdapter;
    let rendered = responses.render_request(&prompt)?;
    assert_eq!(rendered["input"][0]["content"][0]["text"], "before");
    assert_eq!(rendered["input"][1]["call_id"], "call_a");
    assert_eq!(rendered["input"][2]["call_id"], "call_a");
    assert_eq!(rendered["input"][2]["output"][0]["text"], "between");
    assert_eq!(rendered["input"][2]["output"][1]["type"], "input_image");
    assert_eq!(rendered["input"][3]["call_id"], "call_b");
    assert_eq!(rendered["input"][4]["call_id"], "call_b");
    assert_eq!(rendered["input"][5]["content"][0]["text"], "after");
    Ok(())
}

#[test]
fn history_projection_responses_refuses_assistant_images_without_changing_history()
-> crate::gateway::model::error::Result<()> {
    let mut prompt = sample_prompt();
    prompt.messages = vec![Message {
        prefix: None,
        role: Role::Assistant,
        content: vec![Content::File {
            media_type: "image/png".into(),
            data: DataContent::Url {
                url: "https://example.com/image.png".into(),
            },
            filename: None,
            provider_metadata: Default::default(),
        }],
    }];
    let original = prompt.clone();
    let report = request_projection_report(ApiProtocol::Responses, &prompt)?;
    assert_eq!(
        report.issues[0].reason,
        bitrouter_ai::conversion::conversion_report::ConversionReason::InputContentUnrepresentable
    );
    assert_eq!(prompt, original);
    Ok(())
}

#[test]
fn history_projection_chat_rejects_unrepresentable_tool_message() {
    let mut prompt = sample_prompt();
    let chat = chat_completions::ChatCompletionsAdapter;
    for content in [
        vec![],
        vec![Content::Text {
            text: "must not disappear".into(),
            provider_metadata: Default::default(),
        }],
    ] {
        prompt.messages = vec![Message {
            prefix: None,
            role: Role::Tool,
            content,
        }];
        let outcome = chat.render_request(&prompt);
        if prompt.messages[0].content.is_empty() {
            assert!(matches!(
                outcome,
                Err(crate::gateway::model::error::ModelError::InvalidRequest { .. })
            ));
        } else {
            assert!(matches!(
                outcome,
                Err(crate::gateway::model::error::ModelError::Incompatible { .. })
            ));
        }
    }
}

#[test]
fn outbound_adapters_extract_response_id() -> std::result::Result<(), Box<dyn std::error::Error>> {
    // Chat Completions: top-level `id` (`chatcmpl-...`).
    let openai_chat = adapter_for(ApiProtocol::ChatCompletions)?;
    let body = serde_json::json!({
        "id": "chatcmpl-abc123",
        "object": "chat.completion",
        "model": "gpt-test",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
    });
    assert_eq!(
        openai_chat.parse_response(body)?.response_id.as_deref(),
        Some("chatcmpl-abc123"),
        "Chat Completions must extract top-level `id`"
    );

    // Messages: top-level `id` (`msg_...`).
    let anthropic = adapter_for(ApiProtocol::Messages)?;
    let body = serde_json::json!({
        "id": "msg_01ABC",
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": "hi"}],
        "stop_reason": "end_turn",
    });
    assert_eq!(
        anthropic.parse_response(body)?.response_id.as_deref(),
        Some("msg_01ABC"),
        "Anthropic must extract top-level `id`"
    );

    // Responses: top-level `id` (`resp_...`).
    let responses = adapter_for(ApiProtocol::Responses)?;
    let body = serde_json::json!({
        "id": "resp_abc789",
        "object": "response",
        "status": "completed",
        "output": [{"type": "message", "content": [{"text": "hi"}]}],
    });
    assert_eq!(
        responses.parse_response(body)?.response_id.as_deref(),
        Some("resp_abc789"),
        "Responses must extract top-level `id`"
    );

    // Absent id: graceful None.
    let openai_chat = adapter_for(ApiProtocol::ChatCompletions)?;
    let body = serde_json::json!({
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "hi"}, "finish_reason": "stop"}],
    });
    assert_eq!(
        openai_chat.parse_response(body)?.response_id,
        None,
        "missing provider id must surface as None, not panic"
    );
    Ok(())
}

#[test]
fn streaming_decoders_emit_response_started_once()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    // The Chat and Messages streaming protocols whose canonical IR previously dropped the
    // upstream response id now surface it as a one-shot `ResponseStarted`,
    // so observability can stamp `gen_ai.response.id` on the trace. OpenAI
    // Responses is unaffected (it carries the id on `ResponseCompleted`).

    // Chat Completions: top-level `id` repeats on every chunk → emit once.
    let adapter = adapter_for(ApiProtocol::ChatCompletions)?;
    let mut dec = adapter.stream_decoder();
    let first = dec
        .decode(&SseEvent {
            event: None,
            data: serde_json::json!({
                "id": "chatcmpl-stream1",
                "object": "chat.completion.chunk",
                "choices": [{"index": 0, "delta": {"role": "assistant", "content": "hi"}, "finish_reason": null}],
            })
            .to_string(),
        })
        ?;
    assert!(
        first.iter().any(
            |p| matches!(p, StreamPart::ResponseStarted { id, .. } if id == "chatcmpl-stream1")
        ),
        "Chat Completions first chunk emits ResponseStarted; got {first:?}"
    );
    let second = dec.decode(&SseEvent {
        event: None,
        data: serde_json::json!({
            "id": "chatcmpl-stream1",
            "choices": [{"index": 0, "delta": {"content": " there"}, "finish_reason": null}],
        })
        .to_string(),
    })?;
    assert!(
        !second
            .iter()
            .any(|p| matches!(p, StreamPart::ResponseStarted { .. })),
        "ResponseStarted is emitted only once per stream; got {second:?}"
    );

    // Messages: `message_start` carries `message.id` (fires once).
    let adapter = adapter_for(ApiProtocol::Messages)?;
    let mut dec = adapter.stream_decoder();
    let parts = dec.decode(&SseEvent {
        event: Some("message_start".to_string()),
        data: serde_json::json!({
            "type": "message_start",
            "message": {"id": "msg_stream1", "usage": {"input_tokens": 3, "output_tokens": 0}}
        })
        .to_string(),
    })?;
    assert!(
        parts
            .iter()
            .any(|p| matches!(p, StreamPart::ResponseStarted { id, .. } if id == "msg_stream1")),
        "Anthropic message_start emits ResponseStarted; got {parts:?}"
    );
    Ok(())
}

#[test]
fn raw_extras_are_scoped_to_their_inbound_protocol()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let cases = [
        (
            ApiProtocol::Messages,
            "metadata",
            serde_json::json!({"user_id": "messages-user"}),
        ),
        (
            ApiProtocol::Responses,
            "max_tool_calls",
            serde_json::json!(3),
        ),
    ];

    for (source, field, value) in cases {
        let mut body = minimal_request(source.clone())?;
        body[field] = value;
        let prompt = adapter_for(source.clone())?.parse_request(body)?;

        for target in all_protocols()
            .into_iter()
            .filter(|target| target != &source)
        {
            let rendered = adapter_for(target.clone())?.render_request(&prompt)?;
            assert!(
                rendered.get(field).is_none(),
                "{source} extra `{field}` leaked to {target}: {rendered}"
            );
        }
    }
    Ok(())
}

#[test]
fn parsed_sampling_params_are_not_duplicated_in_extra()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    // Chat Completions: seed / stop / penalties leave `extra`.
    let chat = adapter_for(ApiProtocol::ChatCompletions)?.parse_request(serde_json::json!({
        "model": "gpt-5",
        "messages": [{"role": "user", "content": "hi"}],
        "seed": 7,
        "stop": ["END"],
        "presence_penalty": 0.5,
        "frequency_penalty": -0.25
    }))?;
    for key in ["seed", "stop", "presence_penalty", "frequency_penalty"] {
        assert!(
            !chat.params.extra.contains_key(key),
            "Chat Completions `{key}` must be promoted out of extra, not duplicated"
        );
    }

    // Anthropic: top_k / stop_sequences leave `extra`.
    let anthropic = adapter_for(ApiProtocol::Messages)?.parse_request(serde_json::json!({
        "model": "claude-opus-4-8",
        "max_tokens": 16,
        "messages": [{"role": "user", "content": "hi"}],
        "top_k": 40,
        "stop_sequences": ["END"]
    }))?;
    for key in ["top_k", "stop_sequences"] {
        assert!(
            !anthropic.params.extra.contains_key(key),
            "Anthropic `{key}` must be promoted out of extra, not duplicated"
        );
    }
    Ok(())
}

mod reasoning_placeholder;
mod tool_fragment_association;
