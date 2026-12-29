//! Exercise the published API as an external gateway, with no Core or SDK.

#![cfg(feature = "conversion")]

use anyhow::{Result, anyhow, ensure};
use bitrouter_ai::conversion::{
    conversion_report::{ConversionDisposition, ConversionReason},
    error::ModelError,
    protocol::{
        InboundAdapter, OutboundAdapter, SseEvent, inbound_adapter_for, outbound_adapter_for,
    },
    stream::SseFrame,
};
use bitrouter_ai::types::{ApiProtocol, Content, FinishReason, StreamPart};
use serde_json::{Value, json};
use std::collections::BTreeMap;

fn protocols() -> [ApiProtocol; 3] {
    [
        ApiProtocol::ChatCompletions,
        ApiProtocol::Responses,
        ApiProtocol::Messages,
    ]
}

fn inbound(protocol: &ApiProtocol) -> Result<Box<dyn InboundAdapter>> {
    inbound_adapter_for(protocol).ok_or_else(|| anyhow!("missing inbound codec"))
}

fn outbound(protocol: &ApiProtocol) -> Result<Box<dyn OutboundAdapter>> {
    outbound_adapter_for(protocol).ok_or_else(|| anyhow!("missing outbound codec"))
}

fn request(protocol: &ApiProtocol) -> Result<Value> {
    Ok(match protocol {
        ApiProtocol::ChatCompletions => json!({
            "model":"fixture", "max_completion_tokens":64,
            "messages":[
                {"role":"user","content":"inspect"},
                {"role":"assistant","content":null,"tool_calls":[
                    {"id":"call_one","type":"function","function":{"name":"inspect","arguments":"{}"}}
                ]},
                {"role":"tool","tool_call_id":"call_one","content":"found"},
                {"role":"user","content":"continue"}
            ],
            "tools":[{"type":"function","function":{"name":"inspect","parameters":{"type":"object"}}}]
        }),
        ApiProtocol::Responses => json!({
            "model":"fixture", "max_output_tokens":64,
            "input":[
                {"role":"user","content":"inspect"},
                {"type":"function_call","call_id":"call_one","name":"inspect","arguments":"{}"},
                {"type":"function_call_output","call_id":"call_one","output":"found"},
                {"role":"user","content":"continue"}
            ],
            "tools":[{"type":"function","name":"inspect","parameters":{"type":"object"}}]
        }),
        ApiProtocol::Messages => json!({
            "model":"fixture", "max_tokens":64,
            "messages":[
                {"role":"user","content":"inspect"},
                {"role":"assistant","content":[{"type":"tool_use","id":"call_one","name":"inspect","input":{}}]},
                {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_one","content":"found"}]},
                {"role":"user","content":"continue"}
            ],
            "tools":[{"name":"inspect","input_schema":{"type":"object"}}]
        }),
        _ => return Err(anyhow!("fixture requires a generation protocol")),
    })
}

fn response(protocol: &ApiProtocol) -> Result<Value> {
    Ok(match protocol {
        ApiProtocol::ChatCompletions => json!({
            "id":"upstream", "choices":[{"index":0,"message":{"role":"assistant","content":null,
                "tool_calls":[{"id":"call_one","type":"function","function":{"name":"inspect","arguments":"{}"}}]},
                "finish_reason":"tool_calls"}],
            "usage":{"prompt_tokens":10,"completion_tokens":2}
        }),
        ApiProtocol::Responses => json!({
            "id":"upstream","status":"completed",
            "output":[{"type":"function_call","call_id":"call_one","name":"inspect","arguments":"{}"}],
            "usage":{"input_tokens":10,"output_tokens":2}
        }),
        ApiProtocol::Messages => json!({
            "id":"upstream","type":"message","role":"assistant","model":"fixture",
            "content":[{"type":"tool_use","id":"call_one","name":"inspect","input":{}}],
            "stop_reason":"tool_use","usage":{"input_tokens":10,"output_tokens":2}
        }),
        _ => return Err(anyhow!("fixture requires a generation protocol")),
    })
}

#[test]
fn request_matrix_preserves_a_multiturn_tool_loop() -> Result<()> {
    for source in protocols() {
        let prompt = inbound(&source)?.parse_request(request(&source)?)?;
        for target in protocols() {
            let wire = outbound(&target)?.render_request(&prompt)?;
            let converted = inbound(&target)?.parse_request(wire)?;
            ensure!(converted.model == "fixture");
            ensure!(converted.params.max_tokens == Some(64));
            ensure!(converted.tools.len() == 1);
            let content: Vec<_> = converted.messages.iter().flat_map(|m| &m.content).collect();
            ensure!(content.iter().any(|c| matches!(c,
                Content::ToolCall { id, name, arguments, .. }
                if id == "call_one" && name == "inspect" && arguments == "{}")));
            ensure!(
                content
                    .iter()
                    .any(|c| matches!(c, Content::ToolResult { call_id, .. }
                if call_id == "call_one"))
            );
            ensure!(
                content
                    .iter()
                    .any(|c| matches!(c, Content::Text { text, .. } if text == "continue"))
            );
        }
    }
    Ok(())
}

#[test]
fn responses_exposes_length_and_filter_reasons_in_buffered_and_streaming_terminals() -> Result<()> {
    let adapter = inbound(&ApiProtocol::Responses)?;
    let prompt = adapter.parse_request(request(&ApiProtocol::Responses)?)?;
    for (reason, wire_reason) in [
        (FinishReason::Length, "max_output_tokens"),
        (FinishReason::ContentFilter, "content_filter"),
    ] {
        let native = json!({"id":"res1","status":"incomplete","output":[],"incomplete_details":{"reason":wire_reason}});
        let result = outbound(&ApiProtocol::Responses)?.parse_response(native)?;
        ensure!(result.finish_reason.as_ref() == Some(&reason));
        let body = adapter.render_response(&result, &prompt, "gateway")?;
        ensure!(
            body["status"] == "incomplete" && body["incomplete_details"]["reason"] == wire_reason
        );

        let mut encoder = adapter.stream_encoder("gateway", "fixture");
        let frames = encoder.encode(&StreamPart::Finish { reason })?;
        let Some(SseFrame::Event { data, event }) = frames.last() else {
            return Err(anyhow!("missing terminal event"));
        };
        let terminal: Value = serde_json::from_str(data)?;
        ensure!(event.as_deref() == Some("response.incomplete"));
        ensure!(terminal["response"]["incomplete_details"]["reason"] == wire_reason);
    }
    Ok(())
}

#[test]
fn response_matrix_preserves_tool_identity_usage_and_finish_reason() -> Result<()> {
    for source in protocols() {
        let result =
            outbound(&source)?.parse_successful_response(&response(&source)?.to_string())?;
        for target in protocols() {
            let prompt = inbound(&target)?.parse_request(request(&target)?)?;
            let wire = inbound(&target)?.render_response(&result, &prompt, "gateway")?;
            let converted = outbound(&target)?.parse_response(wire)?;
            ensure!(converted.finish_reason == Some(FinishReason::ToolCalls));
            ensure!(converted.content.iter().any(|c| matches!(c,
                Content::ToolCall { id, name, arguments, .. }
                if id == "call_one" && name == "inspect" && arguments == "{}")));
            let usage = converted.usage.ok_or_else(|| anyhow!("usage lost"))?;
            ensure!(usage.prompt_tokens == 10 && usage.completion_tokens == 2);
        }
    }
    Ok(())
}

#[test]
fn same_protocol_rendering_preserves_lossy_native_finish_reason() -> Result<()> {
    let protocol = ApiProtocol::Messages;
    let mut body = response(&protocol)?;
    body["content"] = json!([{"type":"text","text":"done"}]);
    body["stop_reason"] = json!("stop_sequence");
    let result = outbound(&protocol)?.parse_response(body)?;
    ensure!(result.finish_reason == Some(FinishReason::Stop));
    let prompt = inbound(&protocol)?.parse_request(request(&protocol)?)?;
    let rendered = inbound(&protocol)?.render_response(&result, &prompt, "gateway")?;
    ensure!(rendered["stop_reason"] == "stop_sequence");
    let chat =
        inbound(&ApiProtocol::ChatCompletions)?.render_response(&result, &prompt, "gateway")?;
    ensure!(chat["choices"][0]["finish_reason"] == "stop");
    Ok(())
}

#[test]
fn conversion_enforces_admission_without_a_separate_preflight() -> Result<()> {
    let adapter = inbound(&ApiProtocol::Responses)?;
    let body = json!({
        "model":"fixture", "input":"search",
        "tools":[{"type":"web_search_preview"}]
    });
    let prompt = adapter.parse_request(body)?;
    let error = outbound(&ApiProtocol::Messages)?.render_request(&prompt);
    let Err(ModelError::Incompatible { report }) = error else {
        return Err(anyhow!("foreign provider-tool conversion must be refused"));
    };
    ensure!(report.issues.iter().any(|issue| issue.disposition
        == ConversionDisposition::ExcludeTarget
        && issue.reason == ConversionReason::ProviderToolDefinitionCompatibilityUnknown));
    Ok(())
}

/// Buffered answers whose reasoning carries state only its provider can read.
fn reasoned(protocol: &ApiProtocol) -> Result<Value> {
    Ok(match protocol {
        ApiProtocol::Responses => json!({
            "id":"upstream","status":"completed",
            "usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5},"output":[
                {"type":"reasoning","id":"rs_one","summary":[],"encrypted_content":"opaque",
                 "content":[{"type":"reasoning_text","text":"weigh it"}]},
                {"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]}
            ]
        }),
        ApiProtocol::Messages => json!({
            "id":"upstream","type":"message","role":"assistant","stop_reason":"end_turn",
            "usage":{"input_tokens":3,"output_tokens":2},"content":[
                {"type":"thinking","thinking":"weigh it","signature":"opaque"},
                {"type":"redacted_thinking","data":"opaque"},
                {"type":"text","text":"answer"}
            ]
        }),
        _ => return Err(anyhow!("fixture carries opaque reasoning")),
    })
}

#[test]
fn output_conversion_shows_visible_reasoning_and_never_the_opaque_state() -> Result<()> {
    for source in [ApiProtocol::Responses, ApiProtocol::Messages] {
        let result = outbound(&source)?.parse_response(reasoned(&source)?)?;
        for caller in protocols().into_iter().filter(|caller| *caller != source) {
            let prompt = inbound(&caller)?.parse_request(request(&caller)?)?;
            let wire = inbound(&caller)?.render_response(&result, &prompt, "gateway")?;
            let text = wire.to_string();
            ensure!(!text.contains("opaque"), "{source:?} to {caller:?}: {text}");
            ensure!(text.contains("answer"), "{source:?} to {caller:?}: {text}");
            // Messages can only show thinking under its own provider's signature.
            ensure!(
                text.contains("weigh it") == (caller != ApiProtocol::Messages),
                "{source:?} to {caller:?}: {text}"
            );
        }
    }
    Ok(())
}

/// Everything one caller reads from a provider's stream.
fn restream(source: &ApiProtocol, caller: &ApiProtocol, events: &[Value]) -> Result<Vec<Value>> {
    let mut decoder = outbound(source)?.stream_decoder();
    let mut encoder = inbound(caller)?.stream_encoder("gateway", "fixture");
    let mut frames = Vec::new();
    for event in events {
        let event = SseEvent {
            event: event["type"].as_str().map(str::to_owned),
            data: event.to_string(),
        };
        for part in decoder.decode(&event)? {
            frames.extend(encoder.encode(&part)?);
        }
    }
    for part in decoder.finish()? {
        frames.extend(encoder.encode(&part)?);
    }
    frames.extend(encoder.finish()?);
    let mut read = Vec::new();
    for frame in frames {
        if let SseFrame::Event { data, .. } = frame
            && data != "[DONE]"
        {
            read.push(serde_json::from_str(&data)?);
        }
    }
    Ok(read)
}

#[test]
fn streams_show_unsigned_and_encrypted_reasoning_to_other_protocols() -> Result<()> {
    let unsigned = [
        json!({"type":"message_start","message":{"id":"m1","usage":{"input_tokens":3,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"weigh it"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"redacted_thinking","data":"opaque"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"content_block_start","index":2,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":2,"delta":{"type":"text_delta","text":"answer"}}),
        json!({"type":"content_block_stop","index":2}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
        json!({"type":"message_stop"}),
    ];
    let item = json!({"type":"reasoning","id":"rs_one","summary":[],"encrypted_content":"opaque",
        "content":[{"type":"reasoning_text","text":"weigh it"}]});
    let message = json!({"type":"message","id":"msg_one","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":"answer","annotations":[]}]});
    let encrypted = [
        json!({"type":"response.created","response":{"id":"r1","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_one","summary":[],"content":[],"encrypted_content":"opaque"}}),
        json!({"type":"response.reasoning_text.delta","item_id":"rs_one","output_index":0,"content_index":0,"delta":"weigh it"}),
        json!({"type":"response.reasoning_text.done","item_id":"rs_one","output_index":0,"content_index":0,"text":"weigh it"}),
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"type":"message","id":"msg_one","role":"assistant","content":[]}}),
        json!({"type":"response.output_text.delta","item_id":"msg_one","output_index":1,"content_index":0,"delta":"answer"}),
        json!({"type":"response.output_item.done","output_index":1,"item":message}),
        json!({"type":"response.completed","response":{"id":"r1","status":"completed","output":[item,message],"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}}}),
    ];
    for (source, events) in [
        (ApiProtocol::Messages, unsigned.as_slice()),
        (ApiProtocol::Responses, encrypted.as_slice()),
    ] {
        for caller in protocols().into_iter().filter(|caller| *caller != source) {
            let text = Value::from(restream(&source, &caller, events)?).to_string();
            ensure!(!text.contains("opaque"), "{source:?} to {caller:?}: {text}");
            ensure!(text.contains("answer"), "{source:?} to {caller:?}: {text}");
            ensure!(
                text.contains("weigh it") == (caller != ApiProtocol::Messages),
                "{source:?} to {caller:?}: {text}"
            );
        }
    }
    Ok(())
}

/// One answer that calls `inspect` with these argument values, cut off or not.
fn called(protocol: &ApiProtocol, arguments: &Value, finished: bool) -> Result<Value> {
    Ok(match protocol {
        ApiProtocol::ChatCompletions => json!({
            "id":"upstream","choices":[{"index":0,
                "finish_reason": if finished { "tool_calls" } else { "length" },
                "message":{"role":"assistant","content":null,"tool_calls":[
                    {"id":"call_one","type":"function","function":{"name":"inspect","arguments":arguments}}]}}]
        }),
        ApiProtocol::Responses => json!({
            "id":"upstream","status": if finished { "completed" } else { "incomplete" },
            "incomplete_details": if finished { Value::Null } else { json!({"reason":"max_output_tokens"}) },
            "output":[{"type":"function_call","id":"fc_one","call_id":"call_one","name":"inspect","arguments":arguments}]
        }),
        _ => return Err(anyhow!("fixture passes arguments as text")),
    })
}

#[test]
fn a_finished_call_without_arguments_takes_an_empty_object() -> Result<()> {
    let arguments = |protocol: &ApiProtocol, value: Value, finished| -> Result<String> {
        let result = outbound(protocol)?.parse_response(called(protocol, &value, finished)?)?;
        match result.content.as_slice() {
            [Content::ToolCall { arguments, .. }] => Ok(arguments.clone()),
            content => Err(anyhow!("expected one call, read {content:?}")),
        }
    };
    for protocol in [ApiProtocol::ChatCompletions, ApiProtocol::Responses] {
        for empty in [json!(""), Value::Null] {
            ensure!(arguments(&protocol, empty.clone(), true)? == "{}");
            // The rest of a truncated call is missing, not empty.
            ensure!(arguments(&protocol, empty, false)?.is_empty());
        }
        ensure!(arguments(&protocol, json!("{\"a\":1}"), true)? == "{\"a\":1}");
        // An object where the protocol has text would otherwise read as no arguments.
        for foreign in [json!({"a":1}), json!([]), json!(1)] {
            ensure!(matches!(
                outbound(&protocol)?.parse_response(called(&protocol, &foreign, true)?),
                Err(ModelError::InvalidResponse { .. })
            ));
        }
    }
    Ok(())
}

/// A stream that opens a call, sends no arguments and then ends.
fn called_stream(protocol: &ApiProtocol, finished: bool) -> Vec<Value> {
    match protocol {
        ApiProtocol::ChatCompletions => vec![
            json!({"id":"c1","choices":[{"index":0,"delta":{"tool_calls":[
                {"index":0,"id":"call_one","type":"function","function":{"name":"inspect","arguments":""}}]},"finish_reason":null}]}),
            json!({"id":"c1","choices":[{"index":0,"delta":{},"finish_reason": if finished { "tool_calls" } else { "length" }}]}),
            json!({"id":"c1","choices":[],"usage":{"prompt_tokens":3,"completion_tokens":2}}),
        ],
        ApiProtocol::Messages => vec![
            json!({"type":"message_start","message":{"id":"m1","usage":{"input_tokens":3,"output_tokens":0}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_one","name":"inspect","input":{}}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason": if finished { "tool_use" } else { "max_tokens" }},"usage":{"output_tokens":2}}),
            json!({"type":"message_stop"}),
        ],
        _ => {
            let status = if finished { "completed" } else { "incomplete" };
            let item = json!({"type":"function_call","id":"fc_one","call_id":"call_one",
                "name":"inspect","arguments":"","status":status});
            let mut events = vec![
                json!({"type":"response.created","response":{"id":"r1","status":"in_progress"}}),
                json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_one","call_id":"call_one","name":"inspect","arguments":"","status":"in_progress"}}),
            ];
            if finished {
                events.push(json!({"type":"response.function_call_arguments.done","item_id":"fc_one","output_index":0,"arguments":""}));
            }
            events.push(json!({"type":"response.output_item.done","output_index":0,"item":item}));
            events.push(json!({"type":format!("response.{status}"),"response":{"id":"r1","status":status,
                "incomplete_details": if finished { Value::Null } else { json!({"reason":"max_output_tokens"}) },
                "output":[item],"usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5}}}));
            events
        }
    }
}

#[test]
fn a_streamed_call_without_arguments_takes_an_empty_object_only_when_finished() -> Result<()> {
    for protocol in protocols() {
        for finished in [true, false] {
            let mut decoder = outbound(&protocol)?.stream_decoder();
            let mut parts = Vec::new();
            for event in called_stream(&protocol, finished) {
                parts.extend(decoder.decode(&SseEvent {
                    event: event["type"].as_str().map(str::to_owned),
                    data: event.to_string(),
                })?);
            }
            parts.extend(decoder.finish()?);
            let mut arguments = String::new();
            let mut ended = false;
            for part in &parts {
                match part {
                    StreamPart::ToolCallDelta {
                        arguments: text, ..
                    } => {
                        ensure!(!ended, "{protocol:?}: arguments after the end: {parts:?}");
                        arguments.push_str(text);
                    }
                    StreamPart::ToolCallEnd { .. } => ended = true,
                    _ => {}
                }
            }
            ensure!(ended, "{protocol:?}: {parts:?}");
            ensure!(
                arguments == if finished { "{}" } else { "" },
                "{protocol:?}, finished={finished}: {parts:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn a_streamed_chat_call_refuses_arguments_that_are_not_text() -> Result<()> {
    let mut decoder = outbound(&ApiProtocol::ChatCompletions)?.stream_decoder();
    let event = chat_chunk(
        json!({"id":"c1","choices":[{"index":0,"delta":{"tool_calls":[
        {"index":0,"id":"call_one","type":"function","function":{"name":"inspect","arguments":{"a":1}}}]},"finish_reason":null}]}),
    );
    ensure!(matches!(
        decoder.decode(&event),
        Err(ModelError::InvalidResponse { .. })
    ));
    Ok(())
}

fn chat_chunk(value: Value) -> SseEvent {
    SseEvent {
        event: None,
        data: value.to_string(),
    }
}

#[test]
fn streaming_preserves_interleaved_tool_fragments_and_trailing_usage() -> Result<()> {
    let events = [
        chat_chunk(
            json!({"id":"upstream","choices":[{"index":0,"delta":{"tool_calls":[
            {"index":0,"id":"call_a","type":"function","function":{"name":"inspect","arguments":"{\"path\":\""}},
            {"index":1,"id":"call_b","type":"function","function":{"name":"inspect","arguments":"{\"path\":\""}}
        ]},"finish_reason":null}]}),
        ),
        chat_chunk(
            json!({"id":"upstream","choices":[{"index":0,"delta":{"tool_calls":[
            {"index":1,"function":{"arguments":"b\"}"}},
            {"index":0,"function":{"arguments":"a\"}"}}
        ]},"finish_reason":"tool_calls"}]}),
        ),
        chat_chunk(
            json!({"id":"upstream","choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2}}),
        ),
        SseEvent {
            event: None,
            data: "[DONE]".into(),
        },
    ];
    for target in protocols() {
        let mut decoder = outbound(&ApiProtocol::ChatCompletions)?.stream_decoder();
        let mut encoder = inbound(&target)?.stream_encoder("gateway", "fixture");
        let mut frames = Vec::new();
        for event in &events {
            for part in decoder.decode(event)? {
                frames.extend(encoder.encode(&part)?);
            }
        }
        for part in decoder.finish()? {
            frames.extend(encoder.encode(&part)?);
        }
        frames.extend(encoder.finish()?);
        let mut decoded = Vec::new();
        let mut target_decoder = outbound(&target)?.stream_decoder();
        for frame in frames {
            if let SseFrame::Event { event, data } = frame {
                decoded.extend(target_decoder.decode(&SseEvent { event, data })?);
            }
        }
        decoded.extend(target_decoder.finish()?);
        let mut arguments = BTreeMap::<String, String>::new();
        for part in &decoded {
            if let StreamPart::ToolCallDelta {
                id,
                arguments: fragment,
                ..
            } = part
            {
                arguments.entry(id.clone()).or_default().push_str(fragment);
            }
        }
        ensure!(arguments.get("call_a").map(String::as_str) == Some(r#"{"path":"a"}"#));
        ensure!(arguments.get("call_b").map(String::as_str) == Some(r#"{"path":"b"}"#));
        ensure!(
            decoded
                .iter()
                .any(|part| matches!(part, StreamPart::Usage { usage }
                    | StreamPart::ResponseCompleted { usage: Some(usage), .. }
            if usage.prompt_tokens == 10 && usage.completion_tokens == 2))
        );
        ensure!(decoded.iter().any(|part| matches!(
            part,
            StreamPart::Finish {
                reason: FinishReason::ToolCalls
            } | StreamPart::ResponseCompleted { .. }
        )));
    }
    Ok(())
}

#[test]
fn eof_without_a_native_terminal_never_creates_success() -> Result<()> {
    let mut decoder = outbound(&ApiProtocol::ChatCompletions)?.stream_decoder();
    let parts = decoder.decode(&chat_chunk(json!({
        "id":"upstream","choices":[{"index":0,"delta":{"content":"partial"},"finish_reason":null}]
    })))?;
    ensure!(
        !parts
            .iter()
            .any(|part| matches!(part, StreamPart::Finish { .. }))
    );
    ensure!(decoder.pending_terminal().is_none());
    ensure!(decoder.finish()?.is_empty());
    Ok(())
}

#[test]
fn generation_factories_do_not_invent_custom_or_decisions_support() {
    for protocol in [
        ApiProtocol::Decisions,
        ApiProtocol::Custom("unknown".into()),
    ] {
        assert!(inbound_adapter_for(&protocol).is_none());
        assert!(outbound_adapter_for(&protocol).is_none());
    }
}

#[test]
fn successful_response_boundary_rejects_invalid_responses_terminal_or_identity() -> Result<()> {
    let adapter = outbound(&ApiProtocol::Responses)?;
    for status in [
        Value::Null,
        json!("failed"),
        json!("in_progress"),
        json!("queued"),
        json!("cancelled"),
        json!("unknown"),
    ] {
        let body = json!({"id":"response", "status":status, "output":[]});
        ensure!(matches!(
            adapter.parse_successful_response(&body.to_string()),
            Err(ModelError::InvalidResponse { .. })
        ));
    }
    for id in [Value::Null, json!(""), json!(17)] {
        let body = json!({"id":id, "status":"completed", "output":[]});
        ensure!(matches!(
            adapter.parse_successful_response(&body.to_string()),
            Err(ModelError::InvalidResponse { .. })
        ));
    }
    ensure!(matches!(
        adapter.parse_successful_response(r#"{"status":"completed","output":[]}"#),
        Err(ModelError::InvalidResponse { .. })
    ));
    for (status, expected) in [
        ("completed", FinishReason::Stop),
        ("incomplete", FinishReason::Length),
    ] {
        let body = json!({"id":"response", "status":status, "output":[]});
        ensure!(
            adapter
                .parse_successful_response(&body.to_string())?
                .finish_reason
                == Some(expected)
        );
    }
    Ok(())
}

#[test]
fn successful_response_boundary_retains_usage_when_chat_content_is_malformed() -> Result<()> {
    let adapter = outbound(&ApiProtocol::ChatCompletions)?;
    let body = json!({
        "id":"response", "choices":[],
        "usage":{"prompt_tokens":10, "completion_tokens":2}
    });
    let Err(ModelError::InvalidResponse {
        usage: Some(usage), ..
    }) = adapter.parse_successful_response(&body.to_string())
    else {
        return Err(anyhow!("malformed Chat output lost its qualified usage"));
    };
    ensure!(usage.prompt_tokens == 10 && usage.completion_tokens == 2);
    ensure!(matches!(
        adapter.parse_successful_response("{"),
        Err(ModelError::Decode { .. })
    ));
    Ok(())
}

#[test]
fn stream_usage_matrix_preserves_cache_inclusive_input() -> Result<()> {
    for source in protocols() {
        for target in protocols() {
            let mut decoder = outbound(&source)?.stream_decoder();
            let mut encoder = inbound(&target)?.stream_encoder("gateway", "fixture");
            let mut frames = Vec::new();
            for event in official_usage_stream(source.clone()) {
                for part in decoder.decode(&event)? {
                    frames.extend(encoder.encode(&part)?);
                }
            }
            for part in decoder.finish()? {
                frames.extend(encoder.encode(&part)?);
            }
            frames.extend(encoder.finish()?);
            let mut target_decoder = outbound(&target)?.stream_decoder();
            let mut parts = Vec::new();
            for frame in frames {
                if let SseFrame::Event { event, data } = frame {
                    parts.extend(target_decoder.decode(&SseEvent { event, data })?);
                }
            }
            parts.extend(target_decoder.finish()?);
            let usage = parts
                .iter()
                .rev()
                .find_map(|part| match part {
                    StreamPart::Usage { usage }
                    | StreamPart::ResponseCompleted {
                        usage: Some(usage), ..
                    } => Some(usage),
                    _ => None,
                })
                .ok_or_else(|| anyhow!("usage lost for {source:?} -> {target:?}"))?;
            ensure!(usage.prompt_tokens == 1_000 && usage.completion_tokens == 150);
            ensure!(usage.cache_read_tokens == 600 && usage.cache_write_tokens == 100);
        }
    }
    Ok(())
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
