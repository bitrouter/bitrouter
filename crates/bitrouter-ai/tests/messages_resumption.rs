//! Anthropic Resumable Messages fields survive same-protocol round trips.
//! <https://platform.claude.com/docs/en/build-with-claude/resumption>

#![cfg(feature = "conversion")]

use anyhow::{Result, anyhow, ensure};
use bitrouter_ai::conversion::protocol::{
    InboundAdapter, OutboundAdapter, SseEvent, chat_completions::ChatCompletionsAdapter,
    messages::MessagesAdapter,
};
use bitrouter_ai::conversion::stream::SseFrame;
use bitrouter_ai::types::StreamPart;
use serde_json::{Value, json};

fn start(index: u64, block: Value) -> Value {
    json!({"type":"content_block_start","index":index,"content_block":block})
}

fn delta(index: u64, replayed: bool, delta: Value) -> Value {
    json!({"type":"content_block_delta","index":index,"replayed":replayed,"delta":delta})
}

fn incomplete(index: u64) -> Value {
    json!({"type":"content_block_stop","index":index,"incomplete":true})
}

fn text(value: &str) -> Value {
    json!({"type":"text_delta","text":value})
}

fn thinking(value: &str) -> Value {
    json!({"type":"thinking_delta","thinking":value})
}

/// The documented end of a paused stream.
fn paused() -> Value {
    json!({"type":"message_delta","delta":{"stop_reason":"max_tokens","stop_sequence":null,
        "stop_details":{"type":"max_tokens",
            "resumption":{"type":"available","token":"opaque"}}},
        "usage":{"output_tokens":5}})
}

fn decode(events: &[Value], end: Value) -> Result<Vec<StreamPart>> {
    let mut decoder = MessagesAdapter.stream_decoder();
    let mut parts = Vec::new();
    let opening = json!({"type":"message_start","message":{"id":"msg_1","type":"message",
        "role":"assistant","model":"fixture","content":[],"stop_reason":null,
        "stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":1}}});
    for value in [&opening]
        .into_iter()
        .chain(events)
        .chain([&end, &json!({"type":"message_stop"})])
    {
        parts.extend(decoder.decode(&SseEvent {
            event: value["type"].as_str().map(str::to_string),
            data: value.to_string(),
        })?);
    }
    parts.extend(decoder.finish()?);
    Ok(parts)
}

fn encode(adapter: &dyn InboundAdapter, parts: &[StreamPart]) -> Result<Vec<Value>> {
    let mut encoder = adapter.stream_encoder("gateway", "fixture");
    let mut events = Vec::new();
    for part in parts {
        for frame in encoder.encode(part)? {
            if let SseFrame::Event { data, .. } = frame {
                events.push(serde_json::from_str(&data)?);
            }
        }
    }
    Ok(events)
}

/// The content-block events a Messages client receives, and its stop delta.
fn relayed(events: &[Value], end: Value) -> Result<(Vec<Value>, Value)> {
    let mut encoded = encode(&MessagesAdapter, &decode(events, end)?)?;
    let stop = encoded
        .iter()
        .find(|event| event["type"] == "message_delta")
        .map(|event| event["delta"].clone())
        .ok_or_else(|| anyhow!("missing message_delta"))?;
    encoded.retain(|event| {
        event["type"]
            .as_str()
            .is_some_and(|kind| kind.starts_with("content_block_"))
    });
    Ok((encoded, stop))
}

#[test]
fn paused_streams_mark_the_incomplete_text_block() -> Result<()> {
    let events = [
        start(0, json!({"type":"thinking","thinking":""})),
        delta(0, false, thinking("plan")),
        delta(
            0,
            false,
            json!({"type":"signature_delta","signature":"sig"}),
        ),
        json!({"type":"content_block_stop","index":0}),
        start(1, json!({"type":"text","text":""})),
        delta(1, false, text("An ind")),
        incomplete(1),
    ];
    let (blocks, stop) = relayed(&events, paused())?;
    ensure!(blocks == events, "{blocks:#?}");
    ensure!(stop == paused()["delta"], "{stop}");
    Ok(())
}

#[test]
fn a_pause_inside_thinking_still_delivers_the_token() -> Result<()> {
    for shown in [Some("half a th"), None] {
        let mut events = vec![start(0, json!({"type":"thinking","thinking":""}))];
        events.extend(shown.map(|shown| delta(0, false, thinking(shown))));
        events.push(incomplete(0));
        let (blocks, stop) = relayed(&events, paused())?;
        ensure!(blocks == events, "{blocks:#?}");
        ensure!(stop == paused()["delta"], "{stop}");
    }
    Ok(())
}

#[test]
fn resumed_streams_keep_replayed_output_apart() -> Result<()> {
    let end = json!({"type":"message_delta",
        "delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":5}});
    for events in [
        vec![
            start(0, json!({"type":"text","text":""})),
            delta(0, true, text("An ind")),
            delta(0, false, text("ex speeds up")),
            json!({"type":"content_block_stop","index":0}),
        ],
        vec![
            start(0, json!({"type":"thinking","thinking":""})),
            delta(0, true, thinking("half a th")),
            delta(0, false, thinking("ought")),
            delta(
                0,
                false,
                json!({"type":"signature_delta","signature":"sig"}),
            ),
            json!({"type":"content_block_stop","index":0}),
        ],
    ] {
        let (blocks, _) = relayed(&events, end.clone())?;
        ensure!(blocks == events, "{blocks:#?}");
    }
    Ok(())
}

#[test]
fn a_pause_inside_a_call_never_exposes_the_partial_call() -> Result<()> {
    for block in [
        json!({"type":"tool_use","id":"toolu_1","name":"lookup","input":{}}),
        json!({"type":"server_tool_use","id":"srvtoolu_1","name":"bash_code_execution",
            "input":{}}),
    ] {
        let events = [
            start(0, json!({"type":"text","text":""})),
            delta(0, false, text("Checking")),
            json!({"type":"content_block_stop","index":0}),
            start(1, block),
            delta(
                1,
                false,
                json!({"type":"input_json_delta","partial_json":"{\"que"}),
            ),
            incomplete(1),
        ];
        let (blocks, stop) = relayed(&events, paused())?;
        ensure!(blocks == events[..3], "{blocks:#?}");
        ensure!(stop == paused()["delta"], "{stop}");
    }
    Ok(())
}

#[test]
fn other_wires_ignore_the_marks() -> Result<()> {
    let marked = [
        start(0, json!({"type":"text","text":""})),
        delta(0, true, text("An ind")),
        incomplete(0),
    ];
    let mut plain = marked.to_vec();
    plain[1]["replayed"].take();
    plain[2]["incomplete"].take();
    let render = |events: &[Value]| -> Result<Vec<Value>> {
        let mut chunks = encode(&ChatCompletionsAdapter, &decode(events, paused())?)?;
        for chunk in &mut chunks {
            chunk["created"].take();
        }
        Ok(chunks)
    };
    ensure!(render(&marked)? == render(&plain)?);
    Ok(())
}

#[test]
fn complete_responses_keep_incomplete_content() -> Result<()> {
    let prompt = MessagesAdapter.parse_request(request())?;
    for expected in [
        Some(json!([{"type":"incomplete_text","text":"An ind","citations":null}])),
        Some(json!([])),
        None,
    ] {
        let mut body = json!({
            "id":"msg_1","type":"message","role":"assistant","model":"fixture","content":[],
            "stop_reason":"max_tokens","stop_sequence":null,
            "stop_details":paused()["delta"]["stop_details"],
            "usage":{"input_tokens":10,"output_tokens":5}
        });
        if let Some(expected) = &expected {
            body["incomplete_content"] = expected.clone();
        }
        let result = MessagesAdapter.parse_response(body.clone())?;
        let rendered = MessagesAdapter.render_response(&result, &prompt, "gateway")?;
        ensure!(
            rendered.get("incomplete_content") == expected.as_ref(),
            "{rendered}"
        );
        ensure!(rendered["stop_details"] == body["stop_details"]);
        ensure!(rendered["content"] == json!([]));
    }
    Ok(())
}

/// A resuming request whose tool and output members have a deliberate order.
fn request() -> Value {
    json!({
        "model":"fixture","max_tokens":16,"server_timeout_minutes":30,
        "messages":[{"role":"user","content":[{"type":"text","text":"go"}]}],
        "tools":[
            {"name":"lookup","description":"Find","input_schema":{"type":"object"},
                "zeta":1,"defer_loading":true,"input_examples":[{}],"alpha":2,"mid":3},
            {"type":"bash_code_execution_20250825","name":"bash","zeta":1,"max_uses":2,
                "alpha":3,"blocked_domains":["a"],"mid":4}
        ],
        "output_config":{"effort":"high","zeta":1,"task_budget":{"z":1,"a":2},"alpha":2,"mid":3},
        "resumption":{"type":"enabled","token":"opaque"}
    })
}

#[test]
fn requests_keep_resumption_fields_and_member_order() -> Result<()> {
    // Anthropic compares `tools` and `output_config` with their member order,
    // so each render must agree with the client's own.
    for _ in 0..20 {
        let rendered =
            MessagesAdapter.render_request(&MessagesAdapter.parse_request(request())?)?;
        ensure!(rendered["resumption"] == request()["resumption"]);
        ensure!(rendered["server_timeout_minutes"] == 30);
        let order = |value: &Value| {
            let mut members: Vec<_> = value
                .as_object()
                .into_iter()
                .flat_map(|members| members.keys().cloned())
                .collect();
            members.retain(|member| !matches!(member.as_str(), "type" | "name" | "effort"));
            members
        };
        for path in ["/tools/0", "/tools/1", "/output_config"] {
            let (rendered, sent) = (rendered.pointer(path), request().pointer(path).cloned());
            ensure!(rendered == sent.as_ref(), "{rendered:?}");
            ensure!(
                rendered.map(order) == sent.as_ref().map(order),
                "{rendered:?}"
            );
        }
    }
    Ok(())
}
