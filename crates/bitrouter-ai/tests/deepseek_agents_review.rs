//! Offline regression fixtures for native agent review findings.

#![cfg(feature = "conversion")]

use anyhow::{Result, anyhow, ensure};
use bitrouter_ai::conversion::protocol::{
    InboundAdapter, OutboundAdapter, SseEvent, chat_completions::ChatCompletionsAdapter,
    messages::MessagesAdapter, responses::ResponsesAdapter,
};
use bitrouter_ai::conversion::stream::SseFrame;
use bitrouter_ai::types::{Content, FinishReason, StreamPart};
use serde_json::{Value, json};

fn event(kind: &str, mut value: Value) -> SseEvent {
    value["type"] = kind.into();
    SseEvent {
        event: Some(kind.into()),
        data: value.to_string(),
    }
}

fn frames(values: Vec<SseFrame>) -> Result<Vec<(SseEvent, Value)>> {
    values
        .into_iter()
        .filter_map(|frame| match frame {
            SseFrame::Event { event, data } => Some(
                serde_json::from_str(&data)
                    .map(|value| (SseEvent { event, data }, value))
                    .map_err(Into::into),
            ),
            _ => None,
        })
        .collect()
}

fn message_events(tool: bool) -> Vec<SseEvent> {
    vec![
        event(
            "message_start",
            json!({"message":{"id":"m1","usage":{"input_tokens":3,"output_tokens":0}}}),
        ),
        event(
            "content_block_start",
            json!({"index":0,"content_block":if tool {
            json!({"type":"tool_use","id":"c1","name":"read","input":{}})
        } else { json!({"type":"text","text":""}) }}),
        ),
        event(
            "content_block_delta",
            json!({"index":0,"delta":if tool {
            json!({"type":"input_json_delta","partial_json":"{}"})
        } else { json!({"type":"text_delta","text":"hello"}) }}),
        ),
        event("content_block_stop", json!({"index":0})),
        event(
            "message_delta",
            json!({"delta":{"stop_reason":if tool {"tool_use"}else{"end_turn"}},"usage":{"output_tokens":2}}),
        ),
    ]
}

#[test]
fn messages_never_releases_success_before_message_stop_with_or_without_tools() -> Result<()> {
    for tool in [false, true] {
        let mut cut = MessagesAdapter.stream_decoder();
        for event in message_events(tool) {
            ensure!(cut.decode(&event)?.iter().all(|part| !part.is_terminal()));
        }
        ensure!(cut.finish().is_err());
        let mut complete = MessagesAdapter.stream_decoder();
        let mut parts = Vec::new();
        for event in message_events(tool) {
            parts.extend(complete.decode(&event)?);
        }
        ensure!(parts.iter().all(|part| !part.is_terminal()));
        ensure!(
            complete
                .decode(&event("message_stop", json!({})))?
                .iter()
                .all(|part| !part.is_terminal())
        );
        parts.extend(complete.finish()?);
        ensure!(parts.iter().filter(|part| part.is_terminal()).count() == 1);
        ensure!(
            parts
                .iter()
                .any(|part| matches!(part,StreamPart::Usage {usage}
            if usage.prompt_tokens==3 && usage.completion_tokens==2))
        );
        let mut errored = MessagesAdapter.stream_decoder();
        for event in message_events(tool) {
            errored.decode(&event)?;
        }
        ensure!(
            errored
                .decode(&event(
                    "error",
                    json!({"error":{"type":"rate_limit_error","message":"fixture"}})
                ))
                .is_err()
        );
        ensure!(errored.finish().is_err());
    }
    Ok(())
}

fn client_search() -> Value {
    json!({"type":"tool_search_call","id":"ts1","call_id":"s1","execution":"client",
        "status":"completed","arguments":{"query":"weather"}})
}

fn client_stream(item: Value) -> Vec<SseEvent> {
    let mut start = item.clone();
    start["status"] = "in_progress".into();
    vec![
        event(
            "response.created",
            json!({"response":{"id":"response","status":"in_progress"}}),
        ),
        event(
            "response.output_item.added",
            json!({"output_index":0,"item":start}),
        ),
        event(
            "response.output_item.done",
            json!({"output_index":0,"item":item}),
        ),
        event(
            "response.completed",
            json!({"response":{"id":"response","status":"completed","output":[item]}}),
        ),
    ]
}

#[test]
fn emitted_client_search_stream_redecodes_its_actual_starting_object() -> Result<()> {
    let mut decoder = ResponsesAdapter.stream_decoder();
    let mut encoder = ResponsesAdapter.stream_encoder("request", "fixture");
    let mut wire = Vec::new();
    for event in client_stream(client_search()) {
        for part in decoder.decode(&event)? {
            wire.extend(encoder.encode(&part)?);
        }
    }
    for part in decoder.finish()? {
        wire.extend(encoder.encode(&part)?);
    }
    let encoded = frames(wire)?;
    ensure!(
        encoded
            .iter()
            .any(|(_, value)| value["type"] == "response.output_item.added"
                && value["item"]["id"] == "ts1"
                && value["item"]["arguments"] == json!({"query":"weather"}))
    );
    let mut replay = ResponsesAdapter.stream_decoder();
    let mut parts = Vec::new();
    for (event, _) in encoded {
        parts.extend(replay.decode(&event)?);
    }
    parts.extend(replay.finish()?);
    ensure!(parts.iter().any(
        |part| matches!(part,StreamPart::ToolCallDelta {id,arguments,..}
        if id=="s1" && arguments==r#"{"query":"weather"}"#)
    ));
    for arguments in ["", "not JSON", "[]"] {
        let mut encoder = ResponsesAdapter.stream_encoder("request", "fixture");
        let metadata = [(
            "openai".into(),
            json!({"type":"tool_search_call","execution":"client","itemId":"ts1"}),
        )]
        .into_iter()
        .collect();
        ensure!(
            encoder
                .encode(&StreamPart::ToolCallDelta {
                    id: "s1".into(),
                    name: Some("tool_search".into()),
                    arguments: arguments.into(),
                    provider_metadata: metadata,
                })
                .is_err()
        );
    }
    Ok(())
}

#[test]
fn custom_and_discovery_lifecycle_fields_are_preserved_and_checked() -> Result<()> {
    let body = json!({"id":"response","status":"incomplete","output":[{
        "type":"custom_tool_call","id":"patch1","call_id":"p1","name":"apply_patch",
        "input":"*** Begin Patch\nunfinished", "status":"incomplete"
    }]});
    let result = ResponsesAdapter.parse_response(body.clone())?;
    let prompt = ResponsesAdapter.parse_request(json!({"model":"fixture","input":"hello"}))?;
    let wire = ResponsesAdapter.render_response(&result, &prompt, "request")?;
    ensure!(wire["output"][0]["status"] == "incomplete");
    ensure!(wire["output"][0]["input"] == body["output"][0]["input"]);
    for id in [json!(""), json!(12), json!({})] {
        let mut bad = body.clone();
        bad["output"][0]["id"] = id;
        ensure!(ResponsesAdapter.parse_response(bad).is_err());
    }
    let history = json!({"model":"fixture",
    "tools":[{"type":"tool_search","execution":"client"}],"input":[
        client_search(),
        {"type":"tool_search_output","id":"out1","status":"completed","call_id":"s1",
            "execution":"client","tools":[{"type":"function","name":"no_args"}]},
        {"type":"function_call","call_id":"f1","name":"no_args","arguments":"{}"},
        {"type":"function_call_output","call_id":"f1","output":"done"}
    ]});
    let parsed = ResponsesAdapter.parse_request(history.clone())?;
    ensure!(ResponsesAdapter.render_request(&parsed)?["input"][1] == history["input"][1]);
    for field in ["id", "status"] {
        let mut bad = history.clone();
        bad["input"][1][field] = json!({});
        ensure!(ResponsesAdapter.parse_request(bad).is_err());
    }
    Ok(())
}

fn server_output() -> Vec<Value> {
    vec![
        json!({"type":"tool_search_call","id":"server-call","execution":"server","call_id":null,
            "status":"completed","arguments":{"paths":["weather"]}}),
        json!({"type":"tool_search_output","id":"server-output","execution":"server","call_id":null,
        "status":"completed","tools":[{"type":"namespace","name":"weather","tools":[
            {"type":"function","name":"clock"}
        ]}]}),
        json!({"type":"message","id":"answer","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"Found weather"}]}),
    ]
}

#[test]
fn stateful_server_search_json_and_native_continuation_remain_supported() -> Result<()> {
    let output = server_output();
    let body = json!({"id":"response","status":"completed","output":output});
    let result = ResponsesAdapter.parse_response(body.clone())?;
    use bitrouter_ai::conversion::protocol::responses::{
        assistant_turn_commitment, output_replayable, terminal_assistant_turn_commitment,
    };
    let source = terminal_assistant_turn_commitment(&body)
        .ok_or_else(|| anyhow!("server source commitment"))?;
    let delivered = assistant_turn_commitment(&result.content)
        .ok_or_else(|| anyhow!("server delivered commitment"))?;
    ensure!(source == delivered && output_replayable(&body));
    let mut edited = result.clone();
    if let Content::ToolCall { arguments, .. } = &mut edited.content[0] {
        *arguments = r#"{"paths":["changed"]}"#.into();
    }
    ensure!(assistant_turn_commitment(&edited.content).as_ref() != Some(&source));
    ensure!(matches!(
        &result.content[0],
        Content::ToolCall {
            provider_executed: true,
            ..
        }
    ));
    let prompt = ResponsesAdapter.parse_request(
        json!({"model":"fixture","input":"hello","tools":[{"type":"tool_search"}]}),
    )?;
    let wire = ResponsesAdapter.render_response(&result, &prompt, "request")?;
    ensure!(wire["output"][0] == output[0] && wire["output"][1] == output[1]);
    let mut input = vec![json!({"role":"user","content":"hello"})];
    input.extend(output);
    input.push(json!({"role":"user","content":"Continue"}));
    let followup = ResponsesAdapter.parse_request(json!({
        "model":"fixture","previous_response_id":"response","tools":[{"type":"tool_search"}],"input":input
    }))?;
    let forwarded = ResponsesAdapter.render_request(&followup)?;
    ensure!(forwarded["previous_response_id"] == "response");
    ensure!(
        forwarded["input"][1]["execution"] == "server"
            && forwarded["input"][2]["type"] == "tool_search_output"
    );
    ensure!(
        MessagesAdapter
            .render_response(&result, &prompt, "request")
            .is_err()
    );
    Ok(())
}

#[test]
fn stateful_server_search_sse_roundtrips_without_becoming_client_work() -> Result<()> {
    let output = server_output();
    let mut events = vec![event(
        "response.created",
        json!({"response":{"id":"response","status":"in_progress"}}),
    )];
    for (index, item) in output.iter().enumerate() {
        let mut start = item.clone();
        start["status"] = "in_progress".into();
        events.push(event(
            "response.output_item.added",
            json!({"output_index":index,"item":start}),
        ));
        if item["type"] == "message" {
            events.push(event(
                "response.output_text.delta",
                json!({"item_id":"answer","output_index":index,"delta":"Found weather"}),
            ));
        }
        events.push(event(
            "response.output_item.done",
            json!({"output_index":index,"item":item}),
        ));
    }
    events.push(event(
        "response.completed",
        json!({"response":{"id":"response","status":"completed","output":output}}),
    ));
    let mut decoder = ResponsesAdapter.stream_decoder();
    let mut encoder = ResponsesAdapter.stream_encoder("request", "fixture");
    let mut emitted = Vec::new();
    let mut commitment =
        bitrouter_ai::conversion::protocol::responses::StreamingAssistantTurnCommitment::default();
    for event in events {
        for part in decoder.decode(&event)? {
            commitment.observe(&part);
            ensure!(
                !matches!(&part,StreamPart::ToolCallDelta {name:Some(name),..} if name=="tool_search")
            );
            if matches!(
                part,
                StreamPart::ServerToolCall { .. } | StreamPart::ServerToolResult { .. }
            ) {
                ensure!(
                    ChatCompletionsAdapter
                        .stream_encoder("r", "m")
                        .encode(&part)
                        .is_err()
                );
                ensure!(
                    MessagesAdapter
                        .stream_encoder("r", "m")
                        .encode(&part)
                        .is_err()
                );
            }
            emitted.extend(encoder.encode(&part)?);
        }
    }
    for part in decoder.finish()? {
        commitment.observe(&part);
        emitted.extend(encoder.encode(&part)?);
    }
    let source = bitrouter_ai::conversion::protocol::responses::terminal_assistant_turn_commitment(
        &json!({"output":output}),
    )
    .ok_or_else(|| anyhow!("source commitment"))?;
    ensure!(commitment.finish().as_ref() == Some(&source));
    let wire = frames(emitted)?;
    let terminal = &wire.last().ok_or_else(|| anyhow!("terminal"))?.1;
    ensure!(terminal["response"]["output"][0] == output[0]);
    ensure!(terminal["response"]["output"][1] == output[1]);
    let mut replay = ResponsesAdapter.stream_decoder();
    for (event, _) in wire {
        replay.decode(&event)?;
    }
    ensure!(replay.finish()?.iter().any(StreamPart::is_terminal));
    Ok(())
}

#[test]
fn interrupted_reasoning_is_incomplete_on_error_and_length_terminals() -> Result<()> {
    for failure in [true, false] {
        let mut encoder = ResponsesAdapter.stream_encoder("request", "fixture");
        let mut wire = encoder.encode(&StreamPart::ReasoningStart {
            id: "r1".into(),
            source_protocol: Some(bitrouter_ai::types::ApiProtocol::Responses),
        })?;
        wire.extend(encoder.encode(&StreamPart::ReasoningDelta {
            text: "partial reasoning".into(),
            source_kind: None,
        })?);
        wire.extend(if failure {
            encoder.encode_error("fixture failure")
        } else {
            encoder.encode(&StreamPart::Finish {
                reason: FinishReason::Length,
            })?
        });
        let output = frames(wire)?;
        ensure!(!output.iter().any(|(_, value)| {
            value["type"]
                .as_str()
                .is_some_and(|kind| kind.ends_with(".done"))
        }));
        let terminal = &output.last().ok_or_else(|| anyhow!("terminal"))?.1;
        ensure!(terminal["response"]["output"][0]["status"] == "incomplete");
        ensure!(terminal["response"]["output"][0]["content"][0]["text"] == "partial reasoning");
    }
    Ok(())
}

#[test]
fn legacy_server_stream_parts_keep_their_serialized_shape() -> Result<()> {
    for wire in [
        json!({"kind":"server_tool_call","id":"old","name":"read","arguments":"{}",
            "server_name":"docs","dynamic":true}),
        json!({"kind":"server_tool_result","call_id":"old","tool_name":"read",
            "output":{"type":"text","value":"done"},"dynamic":true}),
    ] {
        let part: StreamPart = serde_json::from_value(wire.clone())?;
        ensure!(serde_json::to_value(part)? == wire);
    }
    Ok(())
}
