//! OpenAI Responses `shell` tool items survive same-protocol round trips as
//! opaque, type-tagged data. Synthetic fixtures follow the documented item
//! shapes in <https://developers.openai.com/api/docs/guides/tools-shell>; the
//! `fixtures/responses_shell` captures are real `gpt-5.4-mini` traffic (local and
//! `container_auto` environments, encrypted reasoning removed). Real streams add
//! `response.shell_call_command.*` and `response.shell_call_output_content.*`
//! events; the codec relies on the generic item events around them.

#![cfg(feature = "conversion")]

use anyhow::{Result, anyhow, ensure};
use bitrouter_ai::conversion::error::ModelError;
use bitrouter_ai::conversion::protocol::{
    InboundAdapter, OutboundAdapter, SseEvent, inbound_adapter_for, outbound_adapter_for,
    responses::ResponsesAdapter,
};
use bitrouter_ai::conversion::stream::SseFrame;
use bitrouter_ai::types::{
    ApiProtocol, Content, FinishReason, StreamPart, ToolResultOutput, provider_namespace,
};
use serde_json::{Value, json};

fn shell_call(status: &str) -> Value {
    json!({"type":"shell_call","id":"sh_1","call_id":"call_shell",
        "action":{"commands":["ls -l"],"timeout_ms":120000,"max_output_length":4096},
        "status":status})
}

fn shell_output() -> Value {
    json!({"type":"shell_call_output","id":"sho_1","call_id":"call_shell",
    "max_output_length":4096,"status":"completed","output":[
        {"stdout":"total 0\n","stderr":"","outcome":{"type":"exit","exit_code":0}},
        {"stdout":"","stderr":"","outcome":{"type":"timeout"}}
    ]})
}

fn message() -> Value {
    json!({"type":"message","id":"msg_1","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":"done","annotations":[]}]})
}

fn event(value: Value) -> SseEvent {
    SseEvent {
        event: value["type"].as_str().map(str::to_owned),
        data: value.to_string(),
    }
}

fn openai_type(content: &Content) -> Option<&str> {
    let metadata = match content {
        Content::ToolCall {
            provider_metadata, ..
        }
        | Content::ToolResult {
            provider_metadata, ..
        } => provider_metadata,
        _ => return None,
    };
    provider_namespace(metadata, "openai")?
        .get("type")?
        .as_str()
}

fn shell_items(output: &Value) -> Vec<Value> {
    output
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| {
            item["type"]
                .as_str()
                .is_some_and(|kind| kind.starts_with("shell_call"))
        })
        .cloned()
        .collect()
}

/// Decode `events`, re-encode the parts on Responses, and return the parts with
/// the encoded event payloads.
fn stream_roundtrip(events: Vec<Value>) -> Result<(Vec<StreamPart>, Vec<Value>)> {
    let mut decoder = ResponsesAdapter.stream_decoder();
    let mut parts = Vec::new();
    for value in events {
        parts.extend(decoder.decode(&event(value))?);
    }
    parts.extend(decoder.finish()?);
    let mut encoder = ResponsesAdapter.stream_encoder("gateway", "fixture");
    let mut frames = Vec::new();
    for part in &parts {
        frames.extend(encoder.encode(part)?);
    }
    frames.extend(encoder.finish()?);
    let mut redecoder = ResponsesAdapter.stream_decoder();
    let mut values = Vec::new();
    for frame in frames {
        if let SseFrame::Event { event, data } = frame {
            values.push(serde_json::from_str(&data)?);
            redecoder.decode(&SseEvent { event, data })?;
        }
    }
    redecoder.finish()?;
    Ok((parts, values))
}

fn done_items(values: &[Value]) -> Vec<Value> {
    values
        .iter()
        .filter(|event| event["type"] == "response.output_item.done")
        .map(|event| event["item"].clone())
        .collect()
}

fn terminal_output(values: &[Value]) -> Result<Value> {
    let terminal = values.last().ok_or_else(|| anyhow!("missing terminal"))?;
    Ok(terminal["response"]["output"].clone())
}

#[test]
fn hosted_shell_response_roundtrips_non_streaming() -> Result<()> {
    let output = json!([shell_call("completed"), shell_output(), message()]);
    let result = ResponsesAdapter.parse_response(json!({
        "id":"resp_1","status":"completed","output":output
    }))?;
    let [call, result_part, Content::Text { .. }] = result.content.as_slice() else {
        return Err(anyhow!("unexpected content: {:?}", result.content));
    };
    let Content::ToolCall {
        id,
        name,
        provider_executed,
        ..
    } = call
    else {
        return Err(anyhow!("shell call was not a tool call"));
    };
    ensure!(id == "call_shell" && name == "shell" && *provider_executed);
    let Content::ToolResult {
        call_id, output: o, ..
    } = result_part
    else {
        return Err(anyhow!("shell output was not a tool result"));
    };
    ensure!(call_id == "call_shell");
    ensure!(matches!(o, ToolResultOutput::Json { value } if *value == shell_output()["output"]));
    ensure!(openai_type(call) == Some("shell_call"));
    ensure!(openai_type(result_part) == Some("shell_call_output"));
    // A hosted run leaves nothing for the client to execute.
    ensure!(result.finish_reason == Some(FinishReason::Stop));
    let prompt = ResponsesAdapter.parse_request(json!({"model":"fixture","input":"list"}))?;
    let rendered = ResponsesAdapter.render_response(&result, &prompt, "gateway")?;
    ensure!(shell_items(&rendered["output"]) == vec![shell_call("completed"), shell_output()]);
    ensure!(rendered["output"][2]["type"] == "message");
    Ok(())
}

#[test]
fn hosted_shell_stream_roundtrips_through_generic_item_events() -> Result<()> {
    let output = json!([shell_call("completed"), shell_output(), message()]);
    let opening_message = json!({"type":"message","id":"msg_1","role":"assistant","content":[]});
    let events = vec![
        json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":shell_call("in_progress")}),
        json!({"type":"response.output_item.done","output_index":0,"item":shell_call("completed")}),
        json!({"type":"response.output_item.added","output_index":1,
            "item":{"type":"shell_call_output","id":"sho_1","call_id":"call_shell",
                "status":"in_progress","output":[]}}),
        json!({"type":"response.output_item.done","output_index":1,"item":shell_output()}),
        json!({"type":"response.output_item.added","output_index":2,"item":opening_message}),
        json!({"type":"response.output_text.delta","item_id":"msg_1","output_index":2,
            "content_index":0,"delta":"done"}),
        json!({"type":"response.output_item.done","output_index":2,"item":message()}),
        json!({"type":"response.completed","response":{"id":"resp_1","status":"completed",
            "output":output}}),
    ];
    let (parts, values) = stream_roundtrip(events)?;
    ensure!(parts.iter().any(|part| matches!(part,
        StreamPart::ServerToolCall { id, name, .. } if id == "call_shell" && name == "shell")));
    ensure!(parts.iter().any(|part| matches!(part,
        StreamPart::ServerToolResult { call_id, .. } if call_id == "call_shell")));
    ensure!(
        !parts
            .iter()
            .any(|part| matches!(part, StreamPart::ToolCallDelta { .. }))
    );
    ensure!(parts.iter().any(|part| matches!(
        part,
        StreamPart::ResponseCompleted {
            finish_reason: Some(FinishReason::Stop),
            ..
        }
    )));
    let done = done_items(&values);
    ensure!(shell_items(&json!(done)) == vec![shell_call("completed"), shell_output()]);
    let terminal = terminal_output(&values)?;
    ensure!(shell_items(&terminal) == vec![shell_call("completed"), shell_output()]);
    ensure!(terminal[2]["type"] == "message");
    // Other wires refuse the native items rather than degrading them.
    for protocol in [ApiProtocol::ChatCompletions, ApiProtocol::Messages] {
        let codec = inbound_adapter_for(&protocol).ok_or_else(|| anyhow!("missing codec"))?;
        let mut encoder = codec.stream_encoder("gateway", "fixture");
        ensure!(parts.iter().any(|part| encoder.encode(part).is_err()));
    }
    Ok(())
}

#[test]
fn local_shell_call_is_a_client_call_and_its_output_renders_natively() -> Result<()> {
    let result = ResponsesAdapter.parse_response(json!({
        "id":"resp_1","status":"completed","output":[shell_call("in_progress")]
    }))?;
    let [call] = result.content.as_slice() else {
        return Err(anyhow!("unexpected content: {:?}", result.content));
    };
    ensure!(
        matches!(call, Content::ToolCall { provider_executed: false, name, .. } if name == "shell")
    );
    ensure!(result.finish_reason == Some(FinishReason::ToolCalls));
    let prompt = ResponsesAdapter.parse_request(json!({"model":"fixture","input":"list"}))?;
    let rendered = ResponsesAdapter.render_response(&result, &prompt, "gateway")?;
    ensure!(rendered["output"] == json!([shell_call("in_progress")]));

    // The client returns its result on the next request, replaying the call.
    let input = json!([
        {"role":"user","content":"list"},
        shell_call("completed"),
        {"type":"shell_call_output","call_id":"call_shell","max_output_length":4096,
            "output":[{"stdout":"a\n","stderr":"","outcome":{"type":"exit","exit_code":0}}]}
    ]);
    let parsed =
        ResponsesAdapter.parse_request(json!({"model":"fixture","input":input.clone()}))?;
    let output = parsed
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .find(|content| matches!(content, Content::ToolResult { .. }))
        .ok_or_else(|| anyhow!("missing shell result"))?;
    ensure!(openai_type(output) == Some("shell_call_output"));
    let wire = ResponsesAdapter.render_request(&parsed)?;
    // The user message is normalized to content parts. Shell items are verbatim
    // except the provider item `id`, which OpenAI refuses on a replayed item
    // whose reasoning item is absent (observed live).
    let mut replayed = shell_call("completed");
    if let Some(fields) = replayed.as_object_mut() {
        fields.remove("id");
    }
    ensure!(wire["input"][1] == replayed, "{}", wire["input"]);
    ensure!(wire["input"][2] == input[2], "{}", wire["input"]);

    // With `previous_response_id` the call is not in the request; the output
    // alone still renders as `shell_call_output`, not `function_call_output`.
    let continued = json!([input[2].clone()]);
    let parsed = ResponsesAdapter.parse_request(json!({
        "model":"fixture","previous_response_id":"resp_1","input":continued.clone()
    }))?;
    ensure!(ResponsesAdapter.render_request(&parsed)?["input"] == continued);
    Ok(())
}

#[test]
fn local_shell_stream_ends_as_a_client_call() -> Result<()> {
    let events = vec![
        json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,"item":shell_call("in_progress")}),
        json!({"type":"response.output_item.done","output_index":0,"item":shell_call("in_progress")}),
        json!({"type":"response.completed","response":{"id":"resp_1","status":"completed",
            "output":[shell_call("in_progress")]}}),
    ];
    let (parts, values) = stream_roundtrip(events)?;
    ensure!(parts.iter().any(|part| matches!(part,
        StreamPart::ToolCallDelta { id, name: Some(name), .. }
            if id == "call_shell" && name == "shell")));
    ensure!(parts.iter().any(|part| matches!(part,
        StreamPart::ToolCallEnd { id, .. } if id == "call_shell")));
    ensure!(
        !parts
            .iter()
            .any(|part| matches!(part, StreamPart::ServerToolCall { .. }))
    );
    ensure!(parts.iter().any(|part| matches!(
        part,
        StreamPart::ResponseCompleted {
            finish_reason: Some(FinishReason::ToolCalls),
            ..
        }
    )));
    ensure!(done_items(&values) == vec![shell_call("in_progress")]);
    ensure!(terminal_output(&values)? == json!([shell_call("in_progress")]));
    Ok(())
}

#[test]
fn local_shell_call_output_is_no_longer_degraded_or_refused() -> Result<()> {
    let input = json!([
        {"type":"local_shell_call","id":"lsh_1","call_id":"call_local",
            "action":{"type":"exec","command":["ls"],"env":{}}},
        {"type":"local_shell_call_output","id":"lsho_1","call_id":"call_local",
            "output":"a\nb\n","status":"completed"}
    ]);
    let parsed =
        ResponsesAdapter.parse_request(json!({"model":"fixture","input":input.clone()}))?;
    let wire = ResponsesAdapter.render_request(&parsed)?;
    let mut expected = input[1].clone();
    if let Some(fields) = expected.as_object_mut() {
        fields.remove("id");
    }
    ensure!(wire["input"][1] == expected, "{}", wire["input"]);
    Ok(())
}

#[test]
fn ingress_admits_shell_items_and_refuses_malformed_ones() -> Result<()> {
    for malformed in [
        json!({"type":"shell_call","call_id":"call_shell","action":"ls"}),
        json!({"type":"shell_call","action":{"commands":["ls"]}}),
        json!({"type":"shell_call_output","call_id":"call_shell","output":"text"}),
        json!({"type":"local_shell_call_output","call_id":"call_local","output":[]}),
    ] {
        let error = ResponsesAdapter.parse_request(json!({"model":"fixture","input":[malformed]}));
        ensure!(error.is_err(), "malformed shell item was admitted");
    }
    let edited = ResponsesAdapter.parse_request(json!({
        "model":"fixture","input":[shell_call("completed")]
    }))?;
    let mut edited = edited;
    for message in &mut edited.messages {
        for content in &mut message.content {
            if let Content::ToolCall { arguments, .. } = content {
                *arguments = "not json".into();
            }
        }
    }
    ensure!(ResponsesAdapter.render_request(&edited).is_err());
    Ok(())
}

#[test]
fn shell_tool_and_history_exclude_foreign_targets() -> Result<()> {
    let tools = json!([{"type":"shell","environment":{"type":"container_auto",
        "network_policy":{"type":"allowlist","allowed_domains":["pypi.org"]}}}]);
    let declared = ResponsesAdapter.parse_request(json!({
        "model":"fixture","input":"list","tools":tools.clone()
    }))?;
    ensure!(ResponsesAdapter.render_request(&declared)?["tools"] == tools);
    let history = ResponsesAdapter.parse_request(json!({
        "model":"fixture","input":[shell_call("completed"), shell_output()]
    }))?;
    for protocol in [ApiProtocol::ChatCompletions, ApiProtocol::Messages] {
        let codec = outbound_adapter_for(&protocol).ok_or_else(|| anyhow!("missing codec"))?;
        for prompt in [&declared, &history] {
            let Err(ModelError::Incompatible { report }) = codec.render_request(prompt) else {
                return Err(anyhow!("{protocol:?} accepted a native shell request"));
            };
            ensure!(report.issues.iter().any(|issue| {
                issue.disposition
                == bitrouter_ai::conversion::conversion_report::ConversionDisposition::ExcludeTarget
            }));
        }
    }
    Ok(())
}

const REAL_LOCAL_JSON: &str = include_str!("fixtures/responses_shell/local.json");
const REAL_HOSTED_JSON: &str = include_str!("fixtures/responses_shell/hosted.json");
const REAL_LOCAL_SSE: &str = include_str!("fixtures/responses_shell/local.sse");
const REAL_HOSTED_SSE: &str = include_str!("fixtures/responses_shell/hosted.sse");

fn sse_values(capture: &str) -> Result<Vec<Value>> {
    capture
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| Ok(serde_json::from_str(data)?))
        .collect()
}

fn real_json_roundtrip(capture: &str, hosted: bool) -> Result<()> {
    let body: Value = serde_json::from_str(capture)?;
    let result = ResponsesAdapter.parse_response(body.clone())?;
    let calls: Vec<_> = result
        .content
        .iter()
        .filter_map(|content| match content {
            Content::ToolCall {
                name,
                provider_executed,
                ..
            } if name == "shell" => Some(*provider_executed),
            _ => None,
        })
        .collect();
    ensure!(
        calls == vec![hosted],
        "shell call execution side: {calls:?}"
    );
    ensure!(
        result.finish_reason
            == Some(if hosted {
                FinishReason::Stop
            } else {
                FinishReason::ToolCalls
            })
    );
    let prompt = ResponsesAdapter.parse_request(json!({"model":"fixture","input":"run"}))?;
    let rendered = ResponsesAdapter.render_response(&result, &prompt, "gateway")?;
    ensure!(shell_items(&rendered["output"]) == shell_items(&body["output"]));
    Ok(())
}

#[test]
fn real_local_and_hosted_json_roundtrip() -> Result<()> {
    real_json_roundtrip(REAL_LOCAL_JSON, false)?;
    real_json_roundtrip(REAL_HOSTED_JSON, true)
}

fn real_stream_roundtrip(capture: &str, hosted: bool) -> Result<()> {
    let events = sse_values(capture)?;
    let terminal = events
        .iter()
        .find(|event| event["type"] == "response.completed")
        .ok_or_else(|| anyhow!("capture has no terminal"))?;
    let expected = shell_items(&terminal["response"]["output"]);
    ensure!(!expected.is_empty());
    let (parts, values) = stream_roundtrip(events.clone())?;
    let server = parts
        .iter()
        .any(|part| matches!(part, StreamPart::ServerToolCall { name, .. } if name == "shell"));
    let client = parts.iter().any(
        |part| matches!(part, StreamPart::ToolCallDelta { name: Some(name), .. } if name == "shell"),
    );
    ensure!(server == hosted && client != hosted);
    ensure!(shell_items(&json!(done_items(&values))) == expected);
    ensure!(shell_items(&terminal_output(&values)?) == expected);
    Ok(())
}

#[test]
fn real_local_and_hosted_streams_roundtrip() -> Result<()> {
    real_stream_roundtrip(REAL_LOCAL_SSE, false)?;
    real_stream_roundtrip(REAL_HOSTED_SSE, true)
}

#[test]
fn declared_environment_decides_execution_side_without_pairing() -> Result<()> {
    let mut hosted = shell_call("completed");
    hosted["environment"] = json!({"type":"container_reference","container_id":"cntr_1"});
    let mut local = shell_call("completed");
    local["environment"] = Value::Null;
    for (item, expected) in [(hosted, true), (local, false)] {
        let result = ResponsesAdapter.parse_response(json!({
            "id":"resp_1","status":"completed","output":[item.clone()]
        }))?;
        ensure!(matches!(result.content.as_slice(),
            [Content::ToolCall { provider_executed, .. }] if *provider_executed == expected));
        let (parts, _) = stream_roundtrip(vec![
            json!({"type":"response.output_item.added","output_index":0,"item":item}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":{"id":"resp_1",
                "status":"completed","output":[item]}}),
        ])?;
        ensure!(
            parts
                .iter()
                .any(|part| matches!(part, StreamPart::ServerToolCall { .. }))
                == expected
        );
    }
    Ok(())
}
