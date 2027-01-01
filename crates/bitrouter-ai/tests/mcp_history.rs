//! Remote MCP history survives same-protocol round trips on OpenAI Responses
//! (`mcp_list_tools`, `mcp_call`, `mcp_approval_request`,
//! `mcp_approval_response`) and Anthropic Messages (`mcp_tool_listing`,
//! `mcp_tool_use`, `mcp_tool_result`), in JSON bodies, request history and
//! streams. Fixtures follow the documented shapes in
//! <https://developers.openai.com/api/reference/resources/responses/methods/create>
//! and <https://platform.claude.com/docs/en/agents-and-tools/mcp-connector>.

#![cfg(feature = "conversion")]

use anyhow::{Result, anyhow, ensure};
use bitrouter_ai::conversion::conversion_report::{ConversionDisposition, ConversionReason};
use bitrouter_ai::conversion::error::ModelError;
use bitrouter_ai::conversion::protocol::{
    InboundAdapter, OutboundAdapter, SseEvent, inbound_adapter_for,
    messages::MessagesAdapter,
    outbound_adapter_for,
    responses::{
        ResponsesAdapter, StreamingAssistantTurnCommitment, assistant_turn_commitment,
        output_replayable, terminal_assistant_turn_commitment,
    },
};
use bitrouter_ai::conversion::stream::SseFrame;
use bitrouter_ai::types::{
    ApiProtocol, Content, FinishReason, Prompt, StreamPart, ToolResultOutput, Usage, UsageOrigin,
};
use serde_json::{Value, json};

// ===== OpenAI Responses =====

fn listing() -> Value {
    json!({"type":"mcp_list_tools","id":"mcpl_1","server_label":"dmcp","error":null,
        "tools":[{"name":"roll","description":"Roll dice",
            "input_schema":{"type":"object","properties":{"expression":{"type":"string"}}},
            "annotations":{"read_only":false}}]})
}

fn failed_listing() -> Value {
    json!({"type":"mcp_list_tools","id":"mcpl_2","server_label":"down","tools":[],
        "error":"server unreachable"})
}

fn call() -> Value {
    json!({"type":"mcp_call","id":"mcp_1","server_label":"dmcp","name":"roll",
        "arguments":"{\"expression\":\"2d4 + 1\"}","output":"4","error":null,
        "approval_request_id":"mcpr_1","status":"completed"})
}

fn failed_call() -> Value {
    json!({"type":"mcp_call","id":"mcp_2","server_label":"dmcp","name":"roll","arguments":"{}",
        "output":null,"approval_request_id":null,"status":"failed",
        "error":{"type":"mcp_protocol_error","code":-32602,"message":"missing expression"}})
}

fn approval_request() -> Value {
    json!({"type":"mcp_approval_request","id":"mcpr_2","server_label":"dmcp","name":"roll",
        "arguments":"{\"expression\":\"1d20\"}"})
}

fn output_items() -> Vec<Value> {
    vec![
        listing(),
        failed_listing(),
        call(),
        failed_call(),
        approval_request(),
    ]
}

fn responses_body(output: Vec<Value>) -> Value {
    json!({"id":"resp_1","status":"completed","output":output})
}

fn responses_prompt() -> Result<Prompt> {
    Ok(ResponsesAdapter.parse_request(json!({"model":"fixture","input":"go"}))?)
}

fn sse(value: Value) -> SseEvent {
    SseEvent {
        event: value["type"].as_str().map(str::to_owned),
        data: value.to_string(),
    }
}

/// The events OpenAI streams for `output`.
fn responses_events(output: &[Value]) -> Vec<Value> {
    let mut events =
        vec![json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress"}})];
    for (index, item) in output.iter().enumerate() {
        let mut opening = item.clone();
        let steps: Vec<(&str, Value)> = match item["type"].as_str() {
            Some("mcp_list_tools") => {
                opening["tools"] = json!([]);
                vec![
                    ("response.mcp_list_tools.in_progress", json!({})),
                    ("response.mcp_list_tools.completed", json!({})),
                ]
            }
            Some("mcp_call") => {
                opening["arguments"] = json!("");
                opening["output"] = Value::Null;
                vec![
                    ("response.mcp_call.in_progress", json!({})),
                    (
                        "response.mcp_call_arguments.delta",
                        json!({"delta":item["arguments"]}),
                    ),
                    (
                        "response.mcp_call_arguments.done",
                        json!({"arguments":item["arguments"]}),
                    ),
                    ("response.mcp_call.completed", json!({})),
                ]
            }
            _ => Vec::new(),
        };
        events
            .push(json!({"type":"response.output_item.added","output_index":index,"item":opening}));
        for (kind, mut fields) in steps {
            fields["type"] = json!(kind);
            fields["item_id"] = item["id"].clone();
            fields["output_index"] = json!(index);
            events.push(fields);
        }
        events.push(json!({"type":"response.output_item.done","output_index":index,"item":item}));
    }
    events.push(json!({"type":"response.completed","response":responses_body(output.to_vec())}));
    events
}

fn decode(adapter: &dyn OutboundAdapter, events: Vec<Value>) -> Result<Vec<StreamPart>> {
    let mut decoder = adapter.stream_decoder();
    let mut parts = Vec::new();
    for value in events {
        parts.extend(decoder.decode(&sse(value))?);
    }
    parts.extend(decoder.finish()?);
    Ok(parts)
}

fn encode(protocol: &ApiProtocol, parts: &[StreamPart]) -> Result<Vec<Value>> {
    let adapter = inbound_adapter_for(protocol).ok_or_else(|| anyhow!("missing codec"))?;
    let mut encoder = adapter.stream_encoder("gateway", "fixture");
    let mut frames = Vec::new();
    for part in parts {
        frames.extend(encoder.encode(part)?);
    }
    frames.extend(encoder.finish()?);
    frames
        .into_iter()
        .filter_map(|frame| match frame {
            SseFrame::Event { data, .. } => Some(serde_json::from_str(&data).map_err(Into::into)),
            _ => None,
        })
        .collect()
}

/// The event types of one output item, in order.
fn lifecycle(events: &[Value], index: u64) -> Vec<&str> {
    events
        .iter()
        .filter(|event| event["output_index"] == index)
        .filter_map(|event| event["type"].as_str())
        .collect()
}

#[test]
fn responses_mcp_items_roundtrip_json() -> Result<()> {
    let result = ResponsesAdapter.parse_response(responses_body(output_items()))?;
    ensure!(matches!(&result.content[0],
        Content::McpToolListing { server_name, tools, .. }
            if server_name == "dmcp" && tools[0]["name"] == "roll"));
    ensure!(matches!(&result.content[2],
        Content::ToolCall { id, name, provider_executed: true, dynamic: true, .. }
            if id == "mcp_1" && name == "mcp.roll"));
    ensure!(matches!(&result.content[3],
        Content::ToolResult { call_id, dynamic: true, .. } if call_id == "mcp_1"));
    ensure!(matches!(&result.content[6],
        Content::ToolApprovalRequest { approval_id, .. } if approval_id == "mcpr_2"));
    let rendered = ResponsesAdapter.render_response(&result, &responses_prompt()?, "gateway")?;
    ensure!(
        rendered["output"] == json!(output_items()),
        "{}",
        rendered["output"]
    );
    Ok(())
}

#[test]
fn responses_mcp_history_is_admitted_and_replayed() -> Result<()> {
    let input = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"roll"}]},
        listing(),
        call(),
        failed_call(),
        approval_request(),
        {"type":"mcp_approval_response","approval_request_id":"mcpr_2","approve":true,
            "id":"mcpa_1","reason":"looks safe"},
        {"type":"mcp_approval_response","approval_request_id":"mcpr_3","approve":false,
            "reason":"wrong server"},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"again"}]},
    ]);
    let prompt = ResponsesAdapter.parse_request(json!({"model":"fixture","input":input}))?;
    let wire = ResponsesAdapter.render_request(&prompt)?;
    ensure!(wire["input"] == input, "{}\n!=\n{input}", wire["input"]);
    Ok(())
}

#[test]
fn responses_mcp_items_roundtrip_streaming() -> Result<()> {
    let parts = decode(&ResponsesAdapter, responses_events(&output_items()))?;
    let events = encode(&ApiProtocol::Responses, &parts)?;
    let done: Vec<&Value> = events
        .iter()
        .filter(|event| event["type"] == "response.output_item.done")
        .map(|event| &event["item"])
        .collect();
    ensure!(json!(done) == json!(output_items()), "{}", json!(done));
    let terminal = events.last().ok_or_else(|| anyhow!("no terminal"))?;
    ensure!(terminal["response"]["output"] == json!(output_items()));

    ensure!(
        lifecycle(&events, 0)
            == [
                "response.output_item.added",
                "response.mcp_list_tools.in_progress",
                "response.mcp_list_tools.completed",
                "response.output_item.done",
            ]
    );
    ensure!(lifecycle(&events, 1)[2] == "response.mcp_list_tools.failed");
    ensure!(
        lifecycle(&events, 2)
            == [
                "response.output_item.added",
                "response.mcp_call.in_progress",
                "response.mcp_call_arguments.delta",
                "response.mcp_call_arguments.done",
                "response.mcp_call.completed",
                "response.output_item.done",
            ]
    );
    ensure!(lifecycle(&events, 3)[4] == "response.mcp_call.failed");
    ensure!(lifecycle(&events, 4) == ["response.output_item.added", "response.output_item.done"]);
    let opening = events
        .iter()
        .find(|event| event["item"]["id"] == "mcp_1")
        .ok_or_else(|| anyhow!("call never opened"))?;
    ensure!(opening["item"]["status"] == "in_progress" && opening["item"]["arguments"] == "");
    let delta = events
        .iter()
        .find(|event| event["type"] == "response.mcp_call_arguments.delta")
        .ok_or_else(|| anyhow!("no arguments"))?;
    ensure!(delta["item_id"] == "mcp_1" && delta["delta"] == call()["arguments"]);
    Ok(())
}

#[test]
fn malformed_responses_mcp_items_are_refused() -> Result<()> {
    let without = |mut item: Value, key: &str| {
        if let Some(fields) = item.as_object_mut() {
            fields.remove(key);
        }
        item
    };
    for item in [
        without(listing(), "server_label"),
        without(listing(), "tools"),
        without(call(), "id"),
        without(call(), "server_label"),
        without(call(), "arguments"),
        without(approval_request(), "name"),
        without(approval_request(), "arguments"),
        json!({"type":"mcp_approval_response","approve":true}),
        json!({"type":"mcp_approval_response","approval_request_id":"mcpr_1"}),
        json!({"type":"mcp_list_tools","id":"mcpl_1","server_label":"dmcp","tools":[{}]}),
    ] {
        let request = json!({"model":"fixture","input":[item.clone()]});
        let Err(ModelError::Incompatible { report }) = ResponsesAdapter.parse_request(request)
        else {
            return Err(anyhow!("accepted {item}"));
        };
        ensure!(report.issues[0].reason == ConversionReason::UnclassifiedInputItem);
        if item["type"] != "mcp_approval_response" {
            ensure!(
                ResponsesAdapter
                    .parse_response(responses_body(vec![item]))
                    .is_err()
            );
        }
    }
    Ok(())
}

/// Canonical values win over the recorded item, so a hook that rewrites a
/// result also rewrites the history the provider sees.
#[test]
fn edited_mcp_results_render_from_canonical_values() -> Result<()> {
    let mut prompt = ResponsesAdapter.parse_request(json!({"model":"fixture","input":[call()]}))?;
    for message in &mut prompt.messages {
        for content in &mut message.content {
            if let Content::ToolResult { output, .. } = content {
                *output = ToolResultOutput::Text {
                    value: "redacted".into(),
                };
            }
        }
    }
    let wire = ResponsesAdapter.render_request(&prompt)?;
    let mut expected = call();
    expected["output"] = json!("redacted");
    ensure!(wire["input"] == json!([expected]), "{}", wire["input"]);
    Ok(())
}

/// A stored response with MCP items can continue: the delivered turn has a
/// commitment that covers each item. It never lets visible history replace the
/// response the provider stored.
#[test]
fn mcp_items_are_part_of_the_delivered_turn() -> Result<()> {
    let streamed = |items: &[Value]| -> Result<_> {
        let mut turn = StreamingAssistantTurnCommitment::default();
        for part in decode(&ResponsesAdapter, responses_events(items))? {
            turn.observe(&part);
        }
        Ok(turn.finish())
    };
    for (item, key) in [
        (listing(), "server_label"),
        (call(), "output"),
        (approval_request(), "arguments"),
    ] {
        let body = responses_body(vec![item.clone()]);
        let turn =
            assistant_turn_commitment(&ResponsesAdapter.parse_response(body.clone())?.content);
        ensure!(turn.is_some(), "no commitment for {item}");
        ensure!(streamed(std::slice::from_ref(&item))? == turn);
        let mut edited = item;
        edited[key] = json!("edited");
        ensure!(streamed(&[edited])? != turn);
        ensure!(!output_replayable(&body));
        ensure!(terminal_assistant_turn_commitment(&body).is_none());
    }
    Ok(())
}

// ===== Anthropic Messages =====

fn blocks() -> Vec<Value> {
    vec![
        json!({"type":"mcp_tool_listing","mcp_server_name":"docs","tools":[
            {"name":"search","description":"Search","input_schema":{"type":"object"}},
            {"name":"fetch","input_schema":{"type":"object"}}]}),
        json!({"type":"text","text":"Searching."}),
        json!({"type":"mcp_tool_use","id":"mcptoolu_1","name":"search","server_name":"docs",
            "input":{"query":"rust"}}),
        json!({"type":"mcp_tool_result","tool_use_id":"mcptoolu_1","is_error":false,
            "content":[{"type":"text","text":"found"},{"type":"image","source":
                {"type":"base64","media_type":"image/png","data":"iVBORw0KGgo="}}]}),
        json!({"type":"mcp_tool_use","id":"mcptoolu_2","name":"fetch","server_name":"docs",
            "input":{},"evaluated_permission":"allow"}),
        json!({"type":"mcp_tool_result","tool_use_id":"mcptoolu_2","is_error":true,
            "content":"boom"}),
        json!({"type":"mcp_tool_use","id":"mcptoolu_3","name":"fetch","server_name":"docs",
            "input":{}}),
        json!({"type":"mcp_tool_result","tool_use_id":"mcptoolu_3","is_error":false}),
    ]
}

fn usage() -> Value {
    json!({"input_tokens":10,"output_tokens":5})
}

fn messages_body(content: Vec<Value>) -> Value {
    json!({"id":"msg_1","type":"message","role":"assistant","model":"fixture",
        "content":content,"stop_reason":"end_turn","usage":usage()})
}

fn messages_request(assistant: Value) -> Value {
    json!({"model":"fixture","max_tokens":16,"messages":[
        {"role":"user","content":[{"type":"text","text":"go"}]},
        {"role":"assistant","content":assistant},
        {"role":"user","content":[{"type":"text","text":"more"}]}]})
}

fn messages_events(content: &[Value]) -> Vec<Value> {
    let mut events = vec![
        json!({"type":"message_start","message":{"id":"msg_1","type":"message",
        "role":"assistant","model":"fixture","content":[],"stop_reason":null,"usage":usage()}}),
    ];
    for (index, block) in content.iter().enumerate() {
        let mut start = block.clone();
        let delta = match block["type"].as_str() {
            Some("text") => {
                start["text"] = json!("");
                Some(json!({"type":"text_delta","text":block["text"]}))
            }
            Some("mcp_tool_use") if block["input"].is_object() => {
                start["input"] = json!({});
                (block["input"] != json!({})).then(
                    || json!({"type":"input_json_delta","partial_json":block["input"].to_string()}),
                )
            }
            _ => None,
        };
        events.push(json!({"type":"content_block_start","index":index,"content_block":start}));
        if let Some(delta) = delta {
            events.push(json!({"type":"content_block_delta","index":index,"delta":delta}));
        }
        events.push(json!({"type":"content_block_stop","index":index}));
    }
    events.push(json!({"type":"message_delta",
        "delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":5}}));
    events.push(json!({"type":"message_stop"}));
    events
}

/// Rebuild the content blocks of a Messages stream as a client does.
fn rebuild(events: &[Value]) -> Result<Vec<Value>> {
    let mut blocks: Vec<Value> = Vec::new();
    let mut input = String::new();
    for event in events {
        let Some(last) = blocks.last_mut() else {
            if event["type"] == "content_block_start" {
                blocks.push(event["content_block"].clone());
            }
            continue;
        };
        match event["type"].as_str() {
            Some("content_block_start") => blocks.push(event["content_block"].clone()),
            Some("content_block_delta") => {
                if let Some(text) = event["delta"]["text"].as_str() {
                    last["text"] = json!(text);
                }
                input.push_str(event["delta"]["partial_json"].as_str().unwrap_or_default());
            }
            Some("content_block_stop") if !input.is_empty() => {
                last["input"] = serde_json::from_str(&std::mem::take(&mut input))?;
            }
            _ => {}
        }
    }
    Ok(blocks)
}

#[test]
fn messages_mcp_blocks_roundtrip_json_history_and_streaming() -> Result<()> {
    let result = MessagesAdapter.parse_response(messages_body(blocks()))?;
    ensure!(matches!(&result.content[0],
        Content::McpToolListing { server_name, tools, .. }
            if server_name == "docs" && tools.len() == 2));
    let request = messages_request(json!(blocks()));
    let prompt = MessagesAdapter.parse_request(request.clone())?;
    let rendered = MessagesAdapter.render_response(&result, &prompt, "gateway")?;
    ensure!(
        rendered["content"] == json!(blocks()),
        "{}",
        rendered["content"]
    );

    let wire = MessagesAdapter.render_request(&prompt)?;
    ensure!(
        wire["messages"] == request["messages"],
        "{}",
        wire["messages"]
    );

    let parts = decode(&MessagesAdapter, messages_events(&blocks()))?;
    ensure!(parts.iter().any(|part| matches!(part,
        StreamPart::ServerToolCall { id, arguments, server_name: Some(server), dynamic: true, .. }
            if id == "mcptoolu_1" && server == "docs" && arguments == "{\"query\":\"rust\"}")));
    let events = encode(&ApiProtocol::Messages, &parts)?;
    ensure!(
        rebuild(&events)? == blocks(),
        "{}",
        json!(rebuild(&events)?)
    );
    Ok(())
}

#[test]
fn malformed_messages_mcp_blocks_are_refused() -> Result<()> {
    for block in [
        json!({"type":"mcp_tool_use","id":"mcptoolu_1","name":"search","input":{}}),
        json!({"type":"mcp_tool_use","id":"","name":"search","server_name":"docs","input":{}}),
        json!({"type":"mcp_tool_use","id":"mcptoolu_1","name":"search","server_name":"docs",
            "input":"{}"}),
        json!({"type":"mcp_tool_result","content":"found"}),
        json!({"type":"mcp_tool_result","tool_use_id":"mcptoolu_1","content":{"text":"found"}}),
        json!({"type":"mcp_tool_listing","tools":[]}),
        json!({"type":"mcp_tool_listing","mcp_server_name":"docs","tools":[{}]}),
    ] {
        let request = messages_request(json!([block]));
        ensure!(
            matches!(
                MessagesAdapter.parse_request(request),
                Err(ModelError::Incompatible { .. })
            ),
            "accepted {block}"
        );
        ensure!(
            MessagesAdapter
                .parse_response(messages_body(vec![block.clone()]))
                .is_err()
        );
        ensure!(decode(&MessagesAdapter, messages_events(&[block])).is_err());
    }
    Ok(())
}

// ===== across protocols =====

/// History that names a provider's MCP servers stays on that provider's wire.
#[test]
fn mcp_history_and_servers_exclude_foreign_targets() -> Result<()> {
    let refused = |target: ApiProtocol, prompt: &Prompt| -> Result<()> {
        let codec = outbound_adapter_for(&target).ok_or_else(|| anyhow!("missing codec"))?;
        let Err(ModelError::Incompatible { report }) = codec.render_request(prompt) else {
            return Err(anyhow!("{target:?} accepted {prompt:?}"));
        };
        ensure!(
            report
                .issues
                .iter()
                .all(|issue| issue.disposition == ConversionDisposition::ExcludeTarget)
        );
        Ok(())
    };
    for item in [listing(), call(), approval_request()] {
        let prompt = ResponsesAdapter.parse_request(json!({"model":"fixture","input":[item]}))?;
        refused(ApiProtocol::Messages, &prompt)?;
        refused(ApiProtocol::ChatCompletions, &prompt)?;
    }
    for history in [vec![blocks()[0].clone()], blocks()[2..4].to_vec()] {
        let prompt = MessagesAdapter.parse_request(messages_request(json!(history)))?;
        refused(ApiProtocol::Responses, &prompt)?;
        refused(ApiProtocol::ChatCompletions, &prompt)?;
    }

    let mut request = messages_request(json!("ok"));
    request["mcp_servers"] = json!([{"type":"url","name":"docs","url":"https://mcp.example.test"}]);
    let prompt = MessagesAdapter.parse_request(request.clone())?;
    let wire = MessagesAdapter.render_request(&prompt)?;
    ensure!(wire["mcp_servers"] == request["mcp_servers"]);
    refused(ApiProtocol::Responses, &prompt)?;
    refused(ApiProtocol::ChatCompletions, &prompt)?;
    request["mcp_servers"] = json!([]);
    let prompt = MessagesAdapter.parse_request(request)?;
    ResponsesAdapter.render_request(&prompt)?;
    Ok(())
}

/// A listing or approval request a client's wire cannot say fails instead of
/// disappearing from the reply.
#[test]
fn foreign_mcp_output_is_refused() -> Result<()> {
    let prompts = [
        (
            ApiProtocol::ChatCompletions,
            json!({"model":"fixture","messages":[{"role":"user","content":"go"}]}),
        ),
        (ApiProtocol::Messages, messages_request(json!("ok"))),
        (
            ApiProtocol::Responses,
            json!({"model":"fixture","input":"go"}),
        ),
    ];
    for (protocol, request) in prompts {
        let inbound = inbound_adapter_for(&protocol).ok_or_else(|| anyhow!("missing codec"))?;
        let prompt = inbound.parse_request(request)?;
        let foreign = if protocol == ApiProtocol::Responses {
            vec![(
                MessagesAdapter.parse_response(messages_body(vec![blocks()[0].clone()]))?,
                decode(&MessagesAdapter, messages_events(&blocks()[..1]))?,
            )]
        } else {
            [listing(), call(), approval_request()]
                .into_iter()
                .map(|item| {
                    Ok((
                        ResponsesAdapter.parse_response(responses_body(vec![item.clone()]))?,
                        decode(&ResponsesAdapter, responses_events(&[item]))?,
                    ))
                })
                .collect::<Result<Vec<_>>>()?
        };
        for (result, parts) in foreign {
            ensure!(
                matches!(
                    inbound.render_response(&result, &prompt, "gateway"),
                    Err(ModelError::Incompatible { .. })
                ),
                "{protocol:?} accepted {result:?}"
            );
            ensure!(encode(&protocol, &parts).is_err());
        }
    }
    Ok(())
}

/// An MCP call Anthropic made becomes an `mcp_call` for a Responses client,
/// because the server, arguments and text result all have a place there.
#[test]
fn messages_mcp_calls_become_responses_mcp_calls() -> Result<()> {
    let pair = [
        blocks()[2].clone(),
        json!({"type":"mcp_tool_result","tool_use_id":"mcptoolu_1","is_error":false,
            "content":[{"type":"text","text":"one"},{"type":"text","text":"two"}]}),
    ];
    let result = MessagesAdapter.parse_response(messages_body(pair.to_vec()))?;
    let json = ResponsesAdapter.render_response(&result, &responses_prompt()?, "gateway")?;
    let parts = decode(&MessagesAdapter, messages_events(&pair))?;
    let events = encode(&ApiProtocol::Responses, &parts)?;
    let streamed = events
        .iter()
        .find(|event| event["type"] == "response.output_item.done")
        .ok_or_else(|| anyhow!("no item"))?;
    for item in [&json["output"][0], &streamed["item"]] {
        ensure!(
            item["type"] == "mcp_call"
                && item["server_label"] == "docs"
                && item["name"] == "search"
                && item["arguments"] == "{\"query\":\"rust\"}"
                && item["output"] == "one\ntwo"
                && item["status"] == "completed",
            "{item}"
        );
    }
    Ok(())
}

fn gateway_call(id: &str) -> StreamPart {
    StreamPart::ServerToolCall {
        id: id.into(),
        name: format!("tool_{id}"),
        arguments: "{}".into(),
        server_name: Some("docs".into()),
        dynamic: true,
        provider_metadata: Default::default(),
    }
}

fn gateway_result(id: &str, output: ToolResultOutput) -> StreamPart {
    StreamPart::ServerToolResult {
        call_id: id.into(),
        tool_name: None,
        output,
        dynamic: true,
        provider_metadata: Default::default(),
    }
}

/// Calls BitRouter runs itself may overlap; each result completes its own call
/// and a call the turn never answers is reported as incomplete.
#[test]
fn gateway_mcp_calls_pair_by_id_on_responses() -> Result<()> {
    let parts = [
        gateway_call("a"),
        gateway_call("b"),
        gateway_call("c"),
        gateway_result(
            "b",
            ToolResultOutput::ErrorText {
                value: "denied".into(),
            },
        ),
        gateway_result(
            "a",
            ToolResultOutput::Json {
                value: json!({"count":3}),
            },
        ),
        StreamPart::Usage {
            usage: Usage {
                prompt_tokens: 10,
                completion_tokens: 5,
                origin: UsageOrigin::ProviderReported,
                ..Default::default()
            },
        },
        StreamPart::Finish {
            reason: FinishReason::Stop,
        },
    ];
    let events = encode(&ApiProtocol::Responses, &parts)?;
    let terminal = events.last().ok_or_else(|| anyhow!("no terminal"))?;
    let output = &terminal["response"]["output"];
    ensure!(
        output[0]["name"] == "tool_b"
            && output[0]["status"] == "failed"
            && output[0]["output"].is_null()
            && output[0]["error"]["content"][0]["text"] == "denied",
        "{output}"
    );
    ensure!(output[1]["name"] == "tool_a" && output[1]["output"] == "{\"count\":3}");
    ensure!(output[2]["name"] == "tool_c" && output[2]["status"] == "incomplete");
    ensure!(
        !lifecycle(&events, 2).contains(&"response.mcp_call.completed"),
        "an unanswered call completed"
    );
    let orphan = [gateway_result(
        "x",
        ToolResultOutput::Text { value: "?".into() },
    )];
    ensure!(encode(&ApiProtocol::Responses, &orphan).is_err());

    // Messages content holds blocks, so a JSON result is wrapped as text.
    let events = encode(&ApiProtocol::Messages, &parts)?;
    let blocks = rebuild(&events)?;
    ensure!(
        blocks[4]["tool_use_id"] == "a"
            && blocks[4]["content"] == json!([{"type":"text","text":"{\"count\":3}"}]),
        "{}",
        json!(blocks)
    );
    Ok(())
}
