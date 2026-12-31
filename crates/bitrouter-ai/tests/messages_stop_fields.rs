//! The native Messages stop fields (`stop_reason`, `stop_sequence`,
//! `stop_details`) survive same-protocol round trips, complete and streamed.
//! <https://platform.claude.com/docs/en/build-with-claude/handling-stop-reasons>

#![cfg(feature = "conversion")]

use anyhow::{Result, anyhow, ensure};
use bitrouter_ai::conversion::protocol::{
    InboundAdapter, OutboundAdapter, SseEvent, messages::MessagesAdapter,
};
use bitrouter_ai::conversion::stream::SseFrame;
use bitrouter_ai::types::{FinishReason, StreamPart, Usage};
use serde_json::{Value, json};

/// Each documented stop as `(stop_reason, stop_sequence, stop_details)`.
fn stops() -> Vec<(&'static str, Value, Value)> {
    vec![
        ("end_turn", Value::Null, Value::Null),
        ("max_tokens", Value::Null, Value::Null),
        ("tool_use", Value::Null, Value::Null),
        ("pause_turn", Value::Null, Value::Null),
        ("model_context_window_exceeded", Value::Null, Value::Null),
        ("schema_enforcement_failed", Value::Null, Value::Null),
        ("stop_sequence", json!("END"), Value::Null),
        (
            "refusal",
            Value::Null,
            json!({"type":"refusal","category":"cyber","explanation":"declined"}),
        ),
        // Nulls are a final value, and members this codec does not know stay.
        (
            "refusal",
            Value::Null,
            json!({"type":"refusal","category":null,"explanation":null,
                "recommended_model":"fallback"}),
        ),
        (
            "server_timeout",
            Value::Null,
            json!({"type":"server_timeout","resumption":{"type":"available","token":"opaque"}}),
        ),
    ]
}

fn delta(stop_reason: &str, stop_sequence: &Value, stop_details: &Value) -> Value {
    let mut delta = json!({"stop_reason":stop_reason,"stop_sequence":stop_sequence});
    if !stop_details.is_null() {
        delta["stop_details"] = stop_details.clone();
    }
    delta
}

fn decode(delta: &Value) -> Result<Vec<StreamPart>> {
    let mut decoder = MessagesAdapter.stream_decoder();
    let mut parts = Vec::new();
    for value in [
        json!({"type":"message_start","message":{"id":"msg_1","type":"message",
            "role":"assistant","model":"fixture","content":[],"stop_reason":null,
            "stop_sequence":null,"usage":{"input_tokens":10,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,
            "delta":{"type":"text_delta","text":"partial"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":delta,"usage":{"output_tokens":5}}),
        json!({"type":"message_stop"}),
    ] {
        parts.extend(decoder.decode(&SseEvent {
            event: value["type"].as_str().map(str::to_string),
            data: value.to_string(),
        })?);
    }
    parts.extend(decoder.finish()?);
    Ok(parts)
}

/// Encode `parts` for a Messages client and return its terminal delta.
fn encoded_delta(parts: &[StreamPart]) -> Result<Value> {
    let mut encoder = MessagesAdapter.stream_encoder("gateway", "fixture");
    let mut found = None;
    for part in parts {
        for frame in encoder.encode(part)? {
            if let SseFrame::Event { data, .. } = frame {
                let value: Value = serde_json::from_str(&data)?;
                if value["type"] == "message_delta" {
                    found = Some(value["delta"].clone());
                }
            }
        }
    }
    found.ok_or_else(|| anyhow!("missing message_delta"))
}

#[test]
fn complete_responses_keep_native_stop_fields() -> Result<()> {
    let prompt = MessagesAdapter.parse_request(json!({
        "model":"fixture","max_tokens":16,"messages":[{"role":"user","content":"go"}]
    }))?;
    for (stop_reason, stop_sequence, stop_details) in stops() {
        let result = MessagesAdapter.parse_response(json!({
            "id":"msg_1","type":"message","role":"assistant","model":"fixture",
            "content":[{"type":"text","text":"partial"}],"stop_reason":stop_reason,
            "stop_sequence":stop_sequence,"stop_details":stop_details,
            "usage":{"input_tokens":10,"output_tokens":5}
        }))?;
        let rendered = MessagesAdapter.render_response(&result, &prompt, "gateway")?;
        ensure!(rendered["stop_reason"] == stop_reason, "{rendered}");
        ensure!(
            rendered.get("stop_sequence") == Some(&stop_sequence),
            "{rendered}"
        );
        ensure!(
            rendered.get("stop_details") == Some(&stop_details),
            "{rendered}"
        );
    }
    Ok(())
}

#[test]
fn streams_keep_native_stop_fields() -> Result<()> {
    for (stop_reason, stop_sequence, stop_details) in stops() {
        let expected = delta(stop_reason, &stop_sequence, &stop_details);
        let rendered = encoded_delta(&decode(&expected)?)?;
        ensure!(rendered == expected, "{rendered}\n!=\n{expected}");
    }
    Ok(())
}

#[test]
fn an_earlier_turn_never_describes_a_later_stop() -> Result<()> {
    for (stop_reason, stop_sequence, stop_details) in stops() {
        // A router tool loop forwards the metadata of each upstream turn but
        // only its own final finish.
        let mut parts: Vec<_> = decode(&delta(stop_reason, &stop_sequence, &stop_details))?
            .into_iter()
            .filter(|part| !matches!(part, StreamPart::Finish { .. }))
            .collect();
        parts.push(StreamPart::Usage {
            usage: Usage::default(),
        });
        parts.push(StreamPart::Finish {
            reason: FinishReason::Other("max_tool_iterations".into()),
        });
        ensure!(
            encoded_delta(&parts)?
                == json!({"stop_reason":"max_tool_iterations","stop_sequence":null})
        );
    }
    Ok(())
}
