//! Offline native-agent fixtures, not claims about a live DeepSeek account.

#![cfg(feature = "conversion")]

use anyhow::{Result, ensure};
use bitrouter_ai::conversion::protocol::{
    InboundAdapter, OutboundAdapter, SseEvent,
    chat_completions::ChatCompletionsAdapter,
    messages::{MessagesAdapter, MessagesDialect},
    responses::ResponsesAdapter,
};
use bitrouter_ai::conversion::stream::SseFrame;
use bitrouter_ai::types::{
    Content, NativeReasoning, StreamPart, ToolResultContentPart, ToolResultOutput,
};
use serde_json::{Value, json};

fn weather() -> Value {
    json!({"type":"function","name":"weather","description":"Weather",
        "parameters":{"type":"object","properties":{"city":{"type":"string"}}}})
}

#[test]
fn legacy_messages_declarations_remain_lossless_before_target_selection() -> Result<()> {
    let body = json!({
        "model":"fixture","max_tokens":128,"messages":[{"role":"user","content":"hello"}],
        "tools":[
            {"type":"tool_search_tool_regex_20251119","name":"tool_search"},
            {"name":"weather","description":"Weather","input_schema":{"type":"object"},"defer_loading":true}
        ]
    });
    let strict = MessagesAdapter.parse_request(body.clone())?;
    let lossless = MessagesDialect::Deepseek.parse_request(body.clone())?;
    ensure!(strict == lossless);
    ensure!(MessagesAdapter.render_request(&strict)?["tools"] == body["tools"]);
    ensure!(MessagesAdapter.render_request(&lossless)?["tools"] == body["tools"]);
    // Representation capture is not a claim that this is a valid DeepSeek
    // client catalog. Its selected renderer still requires an eager client tool.
    ensure!(MessagesDialect::Deepseek.render_request(&lossless).is_err());
    Ok(())
}

#[test]
fn responses_server_search_declarations_keep_existing_native_passthrough() -> Result<()> {
    for tool in [
        json!({"type":"tool_search","execution":"server","description":"legacy native search"}),
        json!({"type":"tool_search","description":"legacy provider default"}),
    ] {
        let body = json!({"model":"fixture","input":"hello","tools":[tool]});
        let prompt = ResponsesAdapter.parse_request(body.clone())?;
        let wire = ResponsesAdapter.render_request(&prompt)?;
        ensure!(wire["tools"] == body["tools"]);
        ensure!(!bitrouter_ai::conversion::protocol::agent_tools::responses_loading(&prompt));
    }
    let client = ResponsesAdapter.parse_request(json!({
        "model":"fixture","input":"hello",
        "tools":[{"type":"tool_search","execution":"client","parameters":{"type":"object"}}]
    }))?;
    ensure!(bitrouter_ai::conversion::protocol::agent_tools::responses_loading(&client));
    Ok(())
}

fn messages_history() -> Value {
    json!({
        "model":"fixture","max_tokens":128,
        "tools":[
            {"name":"search","input_schema":{"type":"object"}},
            {"name":"weather","input_schema":{"type":"object"},"defer_loading":true},
            {"name":"clock","input_schema":{"type":"object"},"defer_loading":true}
        ],
        "messages":[
            {"role":"user","content":"Find weather"},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"Find the right tool"},
                {"type":"tool_use","id":"s1","name":"search","input":{"query":"weather"}}
            ]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"s1","content":[
                {"type":"text","text":"Found:"},
                {"type":"tool_reference","tool_name":"weather"},
                {"type":"text","text":"Use this tool"}
            ]}]},
            {"role":"system","content":[
                {"type":"text","text":"Also load the clock"},
                {"type":"tool_addition","tool":{"type":"tool_reference","name":"clock"}}
            ]},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"Now use the loaded tool"},
                {"type":"tool_use","id":"w1","name":"weather","input":{"city":"Hangzhou"}}
            ]},
            {"role":"user","content":[{"type":"tool_result","tool_use_id":"w1","content":"sunny"}]},
            {"role":"assistant","content":[
                {"type":"thinking","thinking":"No tool was called on this turn"},
                {"type":"text","text":"It is sunny"}
            ]},
            {"role":"user","content":"Continue"}
        ]
    })
}

#[test]
fn messages_discover_load_use_keeps_names_order_and_every_thinking_turn() -> Result<()> {
    let codec = MessagesDialect::Deepseek;
    let prompt = codec.parse_request(messages_history())?;
    let body = codec.render_request(&prompt)?;
    ensure!(body["tools"][1]["defer_loading"] == true);
    ensure!(body["tools"][2]["name"] == "clock");
    ensure!(
        body["messages"][2]["content"][0]["content"]
            == messages_history()["messages"][2]["content"][0]["content"]
    );
    ensure!(body["messages"][3]["content"][1] == messages_history()["messages"][3]["content"][1]);
    let thoughts: Vec<_> = prompt
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter_map(|content| match content {
            Content::Reasoning { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    ensure!(
        thoughts
            == [
                "Find the right tool",
                "Now use the loaded tool",
                "No tool was called on this turn"
            ]
    );
    ensure!(prompt.messages.iter().flat_map(|message| &message.content).any(|content|
        matches!(content, Content::ToolResult { output: ToolResultOutput::Content { value }, .. }
            if matches!(&value[1], ToolResultContentPart::ToolReference { tool_name } if tool_name == "weather"))));
    ensure!(codec.parse_request(body)?.messages == prompt.messages);
    ensure!(ChatCompletionsAdapter.render_request(&prompt).is_err());
    ensure!(ResponsesAdapter.render_request(&prompt).is_err());
    ensure!(MessagesAdapter.render_request(&prompt).is_err());
    Ok(())
}

#[test]
fn messages_rejects_unknown_or_premature_loading_and_split_tool_results() -> Result<()> {
    let codec = MessagesDialect::Deepseek;
    let mut body = messages_history();
    body["messages"][2]["content"][0]["content"][1]["tool_name"] = "undeclared".into();
    ensure!(codec.parse_request(body).is_err());
    let mut body = messages_history();
    body["messages"][1]["content"][1]["name"] = "weather".into();
    ensure!(codec.parse_request(body).is_err());
    let mut body = messages_history();
    body["messages"]
        .as_array_mut()
        .ok_or_else(|| anyhow::anyhow!("messages"))?
        .swap(2, 3);
    ensure!(codec.parse_request(body).is_err());
    Ok(())
}

#[test]
fn signed_anthropic_thinking_remains_strict_and_unsigned_output_is_explicit() -> Result<()> {
    let mut body = messages_history();
    body["tools"] = json!([]);
    body["messages"] = json!([{"role":"assistant","content":[
        {"type":"thinking","thinking":"signed","signature":"genuine-fixture-signature"},
        {"type":"text","text":"answer"}
    ]}]);
    let prompt = MessagesAdapter.parse_request(body.clone())?;
    ensure!(
        MessagesAdapter.render_request(&prompt)?["messages"][0]["content"][0]["signature"]
            == "genuine-fixture-signature"
    );
    body["messages"][0]["content"][0]
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("thinking"))?
        .remove("signature");
    ensure!(MessagesAdapter.parse_request(body.clone()).is_err());
    let unsigned = MessagesDialect::Deepseek.parse_request(body)?;
    let result = MessagesDialect::Deepseek.parse_response(json!({
        "id":"m1","content":[{"type":"thinking","thinking":"unsigned"},{"type":"text","text":"answer"}],
        "stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":2}
    }))?;
    ensure!(
        MessagesAdapter
            .render_response(&result, &unsigned, "request")
            .is_err()
    );
    let wire = MessagesDialect::Deepseek.render_response(&result, &unsigned, "request")?;
    ensure!(wire["content"][0] == json!({"type":"thinking","thinking":"unsigned"}));
    let mut changed = result;
    if let Content::Reasoning { text, .. } = &mut changed.content[0] {
        *text = "hook edit".into();
    }
    ensure!(
        MessagesDialect::Deepseek
            .render_response(&changed, &unsigned, "request")
            .is_err()
    );
    Ok(())
}

fn responses_history() -> Value {
    json!({
        "model":"fixture","store":false,
        "tools":[
            {"type":"tool_search","execution":"client","parameters":{"type":"object"}},
            {"type":"custom","name":"apply_patch"}
        ],
        "input":[
            {"role":"user","content":"Find weather"},
            {"type":"reasoning","id":"r1","summary":[],"content":[{"type":"reasoning_text","text":"Search first"}]},
            {"type":"tool_search_call","id":"ts1","call_id":"s1","execution":"client","status":"completed","arguments":{"query":"weather"}},
            {"type":"tool_search_output","id":"tso1","call_id":"s1","execution":"client","tools":[weather()]},
            {"type":"function_call","call_id":"w1","name":"weather","arguments":"{\"city\":\"Hangzhou\"}"},
            {"type":"function_call_output","call_id":"w1","output":"sunny"},
            {"type":"reasoning","id":"r2","summary":[],"content":[{"type":"reasoning_text","text":"No tool this turn"}]},
            {"role":"assistant","content":"sunny"},
            {"role":"user","content":"Patch it"},
            {"type":"custom_tool_call","id":"patch-item","call_id":"p1","name":"apply_patch","input":"*** Begin Patch\nnot JSON: {, \"x\"\n*** End Patch\n"},
            {"type":"custom_tool_call_output","call_id":"p1","output":"done"}
        ]
    })
}

#[test]
fn responses_discovery_full_history_and_custom_patch_roundtrip() -> Result<()> {
    let original = responses_history();
    let prompt = ResponsesAdapter.parse_request(original.clone())?;
    let wire = ResponsesAdapter.render_request(&prompt)?;
    ensure!(wire["input"][2] == original["input"][2]);
    ensure!(wire["input"][3] == original["input"][3]);
    ensure!(wire["input"][4] == original["input"][4]);
    ensure!(wire["input"][9] == original["input"][9]);
    ensure!(wire["input"][10] == original["input"][10]);
    ensure!(wire["input"][1]["id"].is_null()); // text representation is not ID replay authority
    ensure!(wire["input"][1]["content"] == original["input"][1]["content"]);
    ensure!(wire["input"][6]["content"] == original["input"][6]["content"]);
    ensure!(ChatCompletionsAdapter.render_request(&prompt).is_err());
    ensure!(MessagesDialect::Deepseek.render_request(&prompt).is_err());
    let mut forged = original;
    forged["input"][3]["call_id"] = "different".into();
    ensure!(
        ResponsesAdapter.parse_request(forged.clone()).is_err()
            || ResponsesAdapter
                .parse_request(forged)
                .is_ok_and(|prompt| ResponsesAdapter.render_request(&prompt).is_err())
    );
    Ok(())
}

fn event(kind: &str, mut data: Value) -> SseEvent {
    data["type"] = kind.into();
    SseEvent {
        event: Some(kind.into()),
        data: data.to_string(),
    }
}

fn values(frames: Vec<SseFrame>) -> Result<Vec<Value>> {
    frames
        .into_iter()
        .filter_map(|frame| match frame {
            SseFrame::Event { data, .. } => Some(serde_json::from_str(&data).map_err(Into::into)),
            _ => None,
        })
        .collect()
}

#[test]
fn streamed_search_items_preserve_ids_chronology_and_partial_terminal() -> Result<()> {
    for status in ["completed", "incomplete"] {
        let mut decoder = ResponsesAdapter.stream_decoder();
        let mut encoder = ResponsesAdapter.stream_encoder("request", "fixture");
        let start = json!({"type":"tool_search_call","id":"ts1","call_id":"s1",
            "execution":"client","status":"in_progress","arguments":{"query":"weather"}});
        let mut terminal_item = start.clone();
        terminal_item["status"] = status.into();
        let mut events = vec![
            event(
                "response.created",
                json!({"response":{"id":"response","status":"in_progress"}}),
            ),
            event(
                "response.output_item.added",
                json!({"output_index":0,"item":start}),
            ),
        ];
        if status == "completed" {
            events.push(event(
                "response.output_item.done",
                json!({"output_index":0,"item":terminal_item}),
            ));
        }
        events.push(event(
            &format!("response.{status}"),
            json!({"response":{
                "id":"response","status":status,"output":[terminal_item]
            }}),
        ));
        let mut frames = Vec::new();
        for input in events {
            for part in decoder.decode(&input)? {
                frames.extend(encoder.encode(&part)?);
            }
        }
        for part in decoder.finish()? {
            frames.extend(encoder.encode(&part)?);
        }
        frames.extend(encoder.finish()?);
        let output = values(frames)?;
        for (sequence, output) in output.iter().enumerate() {
            ensure!(output["sequence_number"] == sequence as u64);
            ensure!(
                !output["type"]
                    .as_str()
                    .is_some_and(|kind| kind.contains("function_call_arguments"))
            );
        }
        let terminal = output.last().ok_or_else(|| anyhow::anyhow!("terminal"))?;
        ensure!(terminal["type"] == format!("response.{status}"));
        ensure!(terminal["response"]["output"][0]["id"] == "ts1");
        ensure!(terminal["response"]["output"][0]["call_id"] == "s1");
        ensure!(terminal["response"]["output"][0]["arguments"] == json!({"query":"weather"}));
        ensure!(terminal["response"]["output"][0]["status"] == status);
    }
    Ok(())
}

#[test]
fn streamed_custom_patch_is_arbitrary_text_and_survives_error_terminal() -> Result<()> {
    let text = "*** Begin Patch\n{ not JSON\n*** End Patch\n";
    let mut decoder = ResponsesAdapter.stream_decoder();
    let mut encoder = ResponsesAdapter.stream_encoder("request", "fixture");
    let events = [
        event(
            "response.created",
            json!({"response":{"id":"response","status":"in_progress"}}),
        ),
        event(
            "response.output_item.added",
            json!({"output_index":0,"item":{
                "type":"custom_tool_call","id":"custom-item","call_id":"p1","name":"apply_patch",
                "input":"","status":"in_progress"
            }}),
        ),
        event(
            "response.custom_tool_call_input.delta",
            json!({"item_id":"custom-item","output_index":0,"delta":text}),
        ),
    ];
    let mut frames = Vec::new();
    for input in events {
        for part in decoder.decode(&input)? {
            frames.extend(encoder.encode(&part)?);
        }
    }
    frames.extend(encoder.encode_error("fixture failure"));
    let output = values(frames)?;
    let terminal = output.last().ok_or_else(|| anyhow::anyhow!("terminal"))?;
    ensure!(terminal["type"] == "response.failed");
    ensure!(terminal["response"]["output"][0]["type"] == "custom_tool_call");
    ensure!(terminal["response"]["output"][0]["id"] == "custom-item");
    ensure!(terminal["response"]["output"][0]["call_id"] == "p1");
    ensure!(terminal["response"]["output"][0]["input"] == text);
    ensure!(terminal["response"]["output"][0]["status"] == "incomplete");
    ensure!(terminal["response"]["error"]["message"] == "fixture failure");
    ensure!(!output.iter().any(|frame| {
        frame["type"] == "response.completed"
            || frame["type"]
                .as_str()
                .is_some_and(|kind| kind.ends_with(".done"))
    }));
    ensure!(decoder.finish().is_err());
    Ok(())
}

#[test]
fn structured_stream_error_preserves_incomplete_function_arguments() -> Result<()> {
    let mut encoder = ResponsesAdapter.stream_encoder("request", "fixture");
    let partial = "{\"path\":";
    let mut frames = encoder.encode(&StreamPart::ToolCallDelta {
        id: "f1".into(),
        name: Some("read_file".into()),
        arguments: partial.into(),
        provider_metadata: Default::default(),
    })?;
    frames.extend(
        encoder.encode_stream_error(&bitrouter_ai::conversion::stream::StreamError {
            code: "fixture_code".into(),
            message: "fixture failure".into(),
            error_type: "upstream_error".into(),
            status: 502,
        }),
    );
    let output = values(frames)?;
    let terminal = output.last().ok_or_else(|| anyhow::anyhow!("terminal"))?;
    ensure!(terminal["type"] == "response.failed");
    ensure!(terminal["response"]["status"] == "failed");
    ensure!(terminal["response"]["error"]["code"] == "fixture_code");
    ensure!(terminal["response"]["output"][0]["type"] == "function_call");
    ensure!(terminal["response"]["output"][0]["call_id"] == "f1");
    ensure!(terminal["response"]["output"][0]["arguments"] == partial);
    ensure!(terminal["response"]["output"][0]["status"] == "incomplete");
    ensure!(!output.iter().any(|frame| {
        frame["type"] == "response.completed"
            || frame["type"]
                .as_str()
                .is_some_and(|kind| kind.ends_with(".done"))
    }));
    Ok(())
}

#[test]
fn messages_stream_keeps_unsigned_native_text_and_hook_guard() -> Result<()> {
    let mut decoder = MessagesDialect::Deepseek.stream_decoder();
    let mut encoder = MessagesDialect::Deepseek.stream_encoder("request", "fixture");
    let events = [
        event(
            "message_start",
            json!({"message":{"id":"m1","usage":{"input_tokens":1,"output_tokens":0}}}),
        ),
        event(
            "content_block_start",
            json!({"index":0,"content_block":{"type":"thinking","thinking":""}}),
        ),
        event(
            "content_block_delta",
            json!({"index":0,"delta":{"type":"thinking_delta","thinking":"complete thought"}}),
        ),
        event("content_block_stop", json!({"index":0})),
        event(
            "message_delta",
            json!({"delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
        ),
        event("message_stop", json!({})),
    ];
    let mut frames = Vec::new();
    let mut retained = None;
    for input in events {
        for part in decoder.decode(&input)? {
            if let StreamPart::ReasoningEnd {
                native: Some(native),
                ..
            } = &part
            {
                retained = Some(native.clone());
            }
            frames.extend(encoder.encode(&part)?);
        }
    }
    for part in decoder.finish()? {
        frames.extend(encoder.encode(&part)?);
    }
    ensure!(matches!(retained, Some(NativeReasoning::Messages(_))));
    let output = values(frames)?;
    ensure!(
        output
            .iter()
            .any(|frame| frame["delta"]["thinking"] == "complete thought")
    );
    ensure!(
        !output
            .iter()
            .any(|frame| frame["delta"]["type"] == "signature_delta")
    );
    ensure!(
        output
            .last()
            .is_some_and(|frame| frame["type"] == "message_stop")
    );
    Ok(())
}
