//! Anthropic Messages server tool results, block attributes (`caller`,
//! `toolset_name`) and the code-execution `container` survive same-protocol
//! round trips as opaque, type-tagged data. Fixtures follow the documented block
//! shapes in <https://platform.claude.com/docs/en/api/messages/create>.

#![cfg(feature = "conversion")]

use anyhow::{Result, anyhow, ensure};
use bitrouter_ai::conversion::conversion_report::ConversionDisposition;
use bitrouter_ai::conversion::error::ModelError;
use bitrouter_ai::conversion::protocol::{
    InboundAdapter, OutboundAdapter, SseEvent, inbound_adapter_for, messages::MessagesAdapter,
    outbound_adapter_for,
};
use bitrouter_ai::conversion::stream::SseFrame;
use bitrouter_ai::types::{ApiProtocol, Content, StreamPart};
use serde_json::{Value, json};

fn container() -> Value {
    json!({"id":"container_1","expires_at":"2026-12-15T12:00:00Z","skills":null})
}

/// An assistant turn of server tool calls with their native results, then a
/// computer toolset call.
fn assistant_blocks() -> Vec<Value> {
    vec![
        json!({"type":"server_tool_use","id":"srvtoolu_1","name":"code_execution",
            "input":{"code":"print(1)"}}),
        json!({"type":"code_execution_tool_result","tool_use_id":"srvtoolu_1",
            "content":{"type":"code_execution_result","stdout":"1\n","stderr":"","return_code":0,
                "content":[{"type":"code_execution_output","file_id":"file_1"}]}}),
        json!({"type":"server_tool_use","id":"srvtoolu_2","name":"bash_code_execution",
            "input":{"command":"ls"}}),
        json!({"type":"bash_code_execution_tool_result","tool_use_id":"srvtoolu_2",
            "content":{"type":"bash_code_execution_result","stdout":"a.txt\n","stderr":"",
                "return_code":0,"content":[]}}),
        json!({"type":"server_tool_use","id":"srvtoolu_3","name":"text_editor_code_execution",
            "input":{"command":"view","path":"a.txt"}}),
        json!({"type":"text_editor_code_execution_tool_result","tool_use_id":"srvtoolu_3",
            "content":{"type":"text_editor_code_execution_tool_result_error",
                "error_code":"file_not_found","error_message":"missing"}}),
        json!({"type":"server_tool_use","id":"srvtoolu_4","name":"web_fetch",
            "input":{"url":"https://example.test"},
            "caller":{"type":"code_execution_20260120","tool_id":"srvtoolu_1"}}),
        json!({"type":"web_fetch_tool_result","tool_use_id":"srvtoolu_4",
            "caller":{"type":"code_execution_20260120","tool_id":"srvtoolu_1"},
            "content":{"type":"web_fetch_result","url":"https://example.test",
                "retrieved_at":"2026-12-15T00:00:00Z","content":{"type":"document",
                    "source":{"type":"text","media_type":"text/plain","data":"hello"},
                    "title":"Example","citations":{"enabled":false}}}}),
        json!({"type":"server_tool_use","id":"srvtoolu_5","name":"tool_search_tool_regex",
            "input":{"query":"weather"}}),
        json!({"type":"tool_search_tool_result","tool_use_id":"srvtoolu_5",
            "content":{"type":"tool_search_tool_search_result",
                "tool_references":[{"type":"tool_reference","tool_name":"get_weather"}]}}),
        json!({"type":"text","text":"Clicking."}),
        json!({"type":"tool_use","id":"toolu_1","name":"left_click","toolset_name":"computer",
            "input":{"coordinate":[512,742]}}),
        json!({"type":"tool_use","id":"toolu_2","name":"get_weather",
            "caller":{"type":"code_execution_20260120","tool_id":"srvtoolu_1"},
            "input":{"city":"Paris"}}),
    ]
}

fn usage() -> Value {
    json!({"input_tokens":10,"output_tokens":5})
}

fn response(blocks: Vec<Value>, stop_reason: &str) -> Value {
    json!({"id":"msg_1","type":"message","role":"assistant","model":"fixture",
        "content":blocks,"stop_reason":stop_reason,"usage":usage(),"container":container()})
}

fn request_prompt() -> Result<bitrouter_ai::types::Prompt> {
    Ok(MessagesAdapter.parse_request(json!({
        "model":"fixture","max_tokens":16,"messages":[{"role":"user","content":"go"}]
    }))?)
}

#[test]
fn server_results_attributes_and_container_roundtrip_json() -> Result<()> {
    for stop_reason in ["tool_use", "pause_turn"] {
        let result = MessagesAdapter.parse_response(response(assistant_blocks(), stop_reason))?;
        let results = result
            .content
            .iter()
            .filter(|part| matches!(part, Content::ToolResult { .. }))
            .count();
        ensure!(
            results == 5,
            "server results were dropped: {:?}",
            result.content
        );
        let rendered = MessagesAdapter.render_response(&result, &request_prompt()?, "gateway")?;
        ensure!(
            rendered["content"] == json!(assistant_blocks()),
            "{}",
            rendered["content"]
        );
        ensure!(rendered["container"] == container());
        ensure!(rendered["stop_reason"] == stop_reason);
    }
    Ok(())
}

#[test]
fn request_history_and_container_are_admitted_and_replayed() -> Result<()> {
    let messages = json!([
        {"role":"user","content":[{"type":"text","text":"go"}]},
        {"role":"assistant","content":assistant_blocks()},
        {"role":"user","content":[
            {"type":"tool_result","tool_use_id":"toolu_1","toolset_name":"computer",
                "content":[{"type":"text","text":"OK"}]},
            {"type":"tool_result","tool_use_id":"toolu_2","content":"18C"}
        ]}
    ]);
    let request_container = json!({"id":"container_1",
        "skills":[{"type":"anthropic","skill_id":"xlsx","version":"latest"}]});
    let prompt = MessagesAdapter.parse_request(json!({
        "model":"fixture","max_tokens":16,"messages":messages,"container":request_container
    }))?;
    let wire = MessagesAdapter.render_request(&prompt)?;
    ensure!(
        wire["messages"] == messages,
        "{}\n!=\n{}",
        wire["messages"],
        messages
    );
    ensure!(wire["container"] == request_container);

    // A pause_turn continuation resends the paused turn with its container id.
    let paused = json!([
        {"role":"user","content":[{"type":"text","text":"go"}]},
        {"role":"assistant","content":[assistant_blocks()[0].clone()]}
    ]);
    let prompt = MessagesAdapter.parse_request(json!({
        "model":"fixture","max_tokens":16,"messages":paused,"container":"container_1"
    }))?;
    let wire = MessagesAdapter.render_request(&prompt)?;
    ensure!(wire["messages"] == paused && wire["container"] == "container_1");

    let malformed = json!({"type":"code_execution_tool_result","content":{}});
    let refused = MessagesAdapter.parse_request(json!({
        "model":"fixture","max_tokens":16,
        "messages":[{"role":"user","content":"go"},{"role":"assistant","content":[malformed]}]
    }));
    ensure!(
        refused.is_err(),
        "a server result without a call id was admitted"
    );
    Ok(())
}

fn sse(value: Value) -> SseEvent {
    SseEvent {
        event: value["type"].as_str().map(str::to_owned),
        data: value.to_string(),
    }
}

/// The SSE events of a message whose `content` is `blocks`.
fn stream_events(blocks: &[Value], stop_reason: &str) -> Vec<Value> {
    let mut events = vec![
        json!({"type":"message_start","message":{"id":"msg_1","type":"message",
        "role":"assistant","model":"fixture","content":[],"stop_reason":null,"usage":usage()}}),
    ];
    for (index, block) in blocks.iter().enumerate() {
        let mut start = block.clone();
        let input = block.get("input").cloned();
        match block["type"].as_str() {
            Some("tool_use" | "server_tool_use") => start["input"] = json!({}),
            Some("text") => start["text"] = json!(""),
            _ => {}
        }
        events.push(json!({"type":"content_block_start","index":index,"content_block":start}));
        if let Some(input) = input {
            events.push(json!({"type":"content_block_delta","index":index,
                "delta":{"type":"input_json_delta","partial_json":input.to_string()}}));
        }
        if block["type"] == "text" {
            events.push(json!({"type":"content_block_delta","index":index,
                "delta":{"type":"text_delta","text":block["text"]}}));
        }
        events.push(json!({"type":"content_block_stop","index":index}));
    }
    events.push(json!({"type":"message_delta",
        "delta":{"stop_reason":stop_reason,"stop_sequence":null,"container":container()},
        "usage":{"output_tokens":5}}));
    events.push(json!({"type":"message_stop"}));
    events
}

/// Rebuild the content blocks of a Messages stream from its events.
fn rebuild(values: &[Value]) -> Vec<Value> {
    let mut blocks: Vec<Value> = Vec::new();
    let mut inputs: Vec<String> = Vec::new();
    for value in values {
        match value["type"].as_str() {
            Some("content_block_start") => {
                blocks.push(value["content_block"].clone());
                inputs.push(String::new());
            }
            Some("content_block_delta") => {
                if let (Some(block), Some(input)) = (blocks.last_mut(), inputs.last_mut()) {
                    if let Some(fragment) = value["delta"]["partial_json"].as_str() {
                        input.push_str(fragment);
                    }
                    if let Some(text) = value["delta"]["text"].as_str() {
                        block["text"] = json!(format!(
                            "{}{text}",
                            block["text"].as_str().unwrap_or_default()
                        ));
                    }
                }
            }
            Some("content_block_stop") => {
                if let (Some(block), Some(input)) = (blocks.last_mut(), inputs.last())
                    && !input.is_empty()
                    && let Ok(parsed) = serde_json::from_str::<Value>(input)
                {
                    block["input"] = parsed;
                }
            }
            _ => {}
        }
    }
    blocks
}

fn stream_roundtrip(blocks: &[Value], stop_reason: &str) -> Result<(Vec<StreamPart>, Vec<Value>)> {
    let mut decoder = MessagesAdapter.stream_decoder();
    let mut parts = Vec::new();
    for value in stream_events(blocks, stop_reason) {
        parts.extend(decoder.decode(&sse(value))?);
    }
    parts.extend(decoder.finish()?);
    let mut encoder = MessagesAdapter.stream_encoder("gateway", "fixture");
    let mut values = Vec::new();
    for part in &parts {
        for frame in encoder.encode(part)? {
            if let SseFrame::Event { data, .. } = frame {
                values.push(serde_json::from_str(&data)?);
            }
        }
    }
    Ok((parts, values))
}

#[test]
fn server_results_attributes_and_container_roundtrip_streaming() -> Result<()> {
    let (parts, values) = stream_roundtrip(&assistant_blocks(), "tool_use")?;
    ensure!(parts.iter().any(|part| matches!(part,
        StreamPart::ServerToolCall { id, name, .. } if id == "srvtoolu_1" && name == "code_execution")));
    ensure!(
        parts
            .iter()
            .filter(|part| matches!(part, StreamPart::ServerToolResult { .. }))
            .count()
            == 5
    );
    ensure!(
        rebuild(&values) == assistant_blocks(),
        "{}",
        json!(rebuild(&values))
    );
    let delta = values
        .iter()
        .find(|value| value["type"] == "message_delta")
        .ok_or_else(|| anyhow!("missing message_delta"))?;
    ensure!(delta["delta"]["container"] == container());
    ensure!(delta["delta"]["stop_reason"] == "tool_use");

    // A paused server turn carries no client calls; it resumes with the container.
    let paused = &assistant_blocks()[..10];
    let (_, values) = stream_roundtrip(paused, "pause_turn")?;
    ensure!(rebuild(&values) == paused, "{}", json!(rebuild(&values)));
    let delta = values
        .iter()
        .find(|value| value["type"] == "message_delta")
        .ok_or_else(|| anyhow!("missing message_delta"))?;
    ensure!(delta["delta"]["container"] == container());
    ensure!(delta["delta"]["stop_reason"] == "pause_turn");
    Ok(())
}

#[test]
fn native_blocks_exclude_foreign_targets() -> Result<()> {
    let histories = [
        assistant_blocks()[..2].to_vec(),
        vec![assistant_blocks()[11].clone()],
        vec![assistant_blocks()[12].clone()],
    ];
    for protocol in [ApiProtocol::ChatCompletions, ApiProtocol::Responses] {
        let codec = outbound_adapter_for(&protocol).ok_or_else(|| anyhow!("missing codec"))?;
        for history in &histories {
            let prompt = MessagesAdapter.parse_request(json!({
                "model":"fixture","max_tokens":16,
                "messages":[{"role":"user","content":"go"},{"role":"assistant","content":history}]
            }))?;
            let Err(ModelError::Incompatible { report }) = codec.render_request(&prompt) else {
                return Err(anyhow!("{protocol:?} accepted {history:?}"));
            };
            ensure!(
                report
                    .issues
                    .iter()
                    .any(|issue| issue.disposition == ConversionDisposition::ExcludeTarget)
            );
        }
        let result = MessagesAdapter
            .parse_response(response(assistant_blocks()[..2].to_vec(), "end_turn"))?;
        let inbound = inbound_adapter_for(&protocol).ok_or_else(|| anyhow!("missing codec"))?;
        let prompt = inbound.parse_request(match protocol {
            ApiProtocol::Responses => json!({"model":"fixture","input":"go"}),
            _ => json!({"model":"fixture","messages":[{"role":"user","content":"go"}]}),
        })?;
        ensure!(
            inbound
                .render_response(&result, &prompt, "gateway")
                .is_err()
        );
        let (parts, _) = stream_roundtrip(&assistant_blocks()[..2], "end_turn")?;
        let mut encoder = inbound.stream_encoder("gateway", "fixture");
        ensure!(parts.iter().any(|part| encoder.encode(part).is_err()));
    }
    // A direct caller is the default on every wire and stays portable.
    let direct = json!({"type":"tool_use","id":"toolu_3","name":"get_weather",
        "caller":{"type":"direct"},"input":{"city":"Paris"}});
    let prompt = MessagesAdapter.parse_request(json!({
        "model":"fixture","max_tokens":16,
        "messages":[{"role":"user","content":"go"},{"role":"assistant","content":[direct]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_3","content":"18C"}]}]
    }))?;
    let codec = outbound_adapter_for(&ApiProtocol::ChatCompletions)
        .ok_or_else(|| anyhow!("missing codec"))?;
    ensure!(codec.render_request(&prompt).is_ok());
    Ok(())
}
