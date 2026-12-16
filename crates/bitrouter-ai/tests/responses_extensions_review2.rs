//! Second independent audit: content ownership and rejected-output custody.

#![cfg(feature = "conversion")]

use anyhow::{Result, anyhow, ensure};
use bitrouter_ai::conversion::{
    error::ModelError,
    protocol::{InboundAdapter, OutboundAdapter, SseEvent, responses::ResponsesAdapter},
    stream::SseFrame,
};
use bitrouter_ai::types::{Content, NativeReasoning, ProviderMetadata, StreamPart};
use serde_json::{Value, json};

fn clock() -> Value {
    json!({"type":"current_time_reminder","id":"clock","current_time":"2026-12-07T14:00:00Z"})
}

fn message(id: &str, text: &str) -> Value {
    json!({"type":"message","id":id,"role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":text}]})
}

fn added(index: usize, item: &Value) -> Value {
    json!({"type":"response.output_item.added","output_index":index,"item":item})
}

fn done(index: usize, item: &Value) -> Value {
    json!({"type":"response.output_item.done","output_index":index,"item":item})
}

fn text(index: usize, id: &str, value: &str) -> Value {
    json!({"type":"response.output_text.delta","output_index":index,"item_id":id,
        "content_index":0,"delta":value})
}

fn terminal(output: Value) -> Value {
    json!({"type":"response.completed","response":{"id":"r","status":"completed","output":output}})
}

fn event(value: Value) -> SseEvent {
    SseEvent {
        event: value["type"].as_str().map(str::to_owned),
        data: value.to_string(),
    }
}

fn reject(events: Vec<Value>) -> Result<()> {
    let mut decoder = ResponsesAdapter.stream_decoder();
    for value in events {
        if decoder.decode(&event(value)).is_err() {
            return Ok(());
        }
    }
    ensure!(
        decoder.finish().is_err(),
        "unrepresentable stream reached a successful terminal"
    );
    Ok(())
}

#[test]
fn mixed_stream_requires_owned_text_matching_done_and_terminal() -> Result<()> {
    let c = clock();
    let m = message("m", "expected");
    let opening = json!({"type":"message","id":"m","role":"assistant","content":[]});
    let prefix = vec![added(0, &c), done(0, &c), added(1, &opening)];
    let cases = [
        vec![terminal(json!([c, m]))],
        vec![
            text(1, "m", "different"),
            done(1, &m),
            terminal(json!([c, m])),
        ],
        vec![
            text(1, "wrong-owner", "expected"),
            done(1, &m),
            terminal(json!([c, m])),
        ],
        vec![
            text(0, "m", "expected"),
            done(1, &m),
            terminal(json!([c, m])),
        ],
        vec![
            text(1, "m", "expected"),
            done(1, &m),
            text(1, "m", "extra"),
            terminal(json!([c, m])),
        ],
        vec![done(1, &m), terminal(json!([c, m]))],
    ];
    for suffix in cases {
        let mut events = prefix.clone();
        events.extend(suffix);
        reject(events)?;
    }
    // The final projection cannot change a previously closed message either.
    let actual = message("m", "actual");
    let mut events = prefix;
    events.extend([
        text(1, "m", "actual"),
        done(1, &actual),
        terminal(json!([c, m])),
    ]);
    reject(events)?;
    Ok(())
}

#[test]
fn orphaned_and_unsupported_content_before_first_extension_is_not_forgotten() -> Result<()> {
    let c = clock();
    for stray in [
        text(0, "unowned", "lost"),
        json!({"type":"response.reasoning_text.delta","output_index":0,"item_id":"unowned","delta":"lost"}),
        json!({"type":"response.refusal.delta","output_index":0,"item_id":"unowned","delta":"lost"}),
        json!({"type":"response.output_text.annotation.added","annotation":{"type":"url_citation","url":"https://example.invalid"}}),
    ] {
        reject(vec![stray, added(0, &c), done(0, &c), terminal(json!([c]))])?;
    }
    Ok(())
}

#[test]
fn malformed_stream_items_before_extensions_cannot_be_forgotten() -> Result<()> {
    let c = clock();
    for stray in [
        json!({"type":"response.output_item.added","output_index":0}),
        json!({"type":"response.output_item.done","output_index":0}),
    ] {
        reject(vec![stray, added(0, &c), done(0, &c), terminal(json!([c]))])?;
    }
    let mut decoder = ResponsesAdapter.stream_decoder();
    decoder.decode(&SseEvent {
        event: None,
        data: "invalid-json".into(),
    })?;
    ensure!(decoder.decode(&event(added(0, &c))).is_err());
    Ok(())
}

#[test]
fn overlapping_messages_do_not_become_extra_or_misassigned_items() -> Result<()> {
    let c = clock();
    let a = message("a", "one");
    let b = message("b", "two");
    reject(vec![
        added(0, &c),
        done(0, &c),
        added(1, &a),
        added(2, &b),
        text(1, "a", "one"),
        text(2, "b", "two"),
        done(1, &a),
        done(2, &b),
        terminal(json!([c, a, b])),
    ])
}

#[test]
fn phased_messages_are_refused_in_either_position_relative_to_extensions() -> Result<()> {
    let c = clock();
    let mut phased = message("m", "content");
    phased["phase"] = json!("commentary");
    reject(vec![
        added(0, &c),
        done(0, &c),
        added(1, &phased),
        text(1, "m", "content"),
        done(1, &phased),
        terminal(json!([c, phased])),
    ])?;
    reject(vec![
        added(0, &phased),
        text(0, "m", "content"),
        done(0, &phased),
        added(1, &c),
        done(1, &c),
        terminal(json!([phased, c])),
    ])?;
    let plain = message("m", "content");
    reject(vec![
        added(0, &c),
        done(0, &c),
        added(1, &plain),
        text(1, "m", "content"),
        done(1, &phased),
        terminal(json!([c, phased])),
    ])?;
    Ok(())
}

#[test]
fn ordinary_closes_and_part_indices_cannot_conceal_different_text() -> Result<()> {
    let c = clock();
    let m = message("m", "expected");
    for bad in [
        json!({"type":"response.output_text.done","output_index":1,"item_id":"m","text":"different"}),
        json!({"type":"response.content_part.done","output_index":1,"item_id":"m","content_index":0,
            "part":{"type":"output_text","text":"different"}}),
        json!({"type":"response.output_text.delta","output_index":1,"item_id":"m","content_index":1,"delta":""}),
    ] {
        reject(vec![
            added(0, &c),
            done(0, &c),
            added(
                1,
                &json!({"type":"message","id":"m","role":"assistant","content":[]}),
            ),
            text(1, "m", "expected"),
            bad,
            done(1, &m),
            terminal(json!([c, m])),
        ])?;
    }
    Ok(())
}

#[test]
fn closed_text_parts_do_not_accept_later_deltas_or_reopens() -> Result<()> {
    let c = clock();
    let m = message("m", "prefixsuffix");
    reject(vec![
        added(0, &c),
        done(0, &c),
        added(
            1,
            &json!({"type":"message","id":"m","role":"assistant","content":[]}),
        ),
        text(1, "m", "prefix"),
        json!({"type":"response.output_text.done","output_index":1,"item_id":"m","text":"prefix"}),
        text(1, "m", "suffix"),
        done(1, &m),
        terminal(json!([c, m])),
    ])?;
    let m = message("m", "text");
    reject(vec![
        added(0, &c),
        done(0, &c),
        added(
            1,
            &json!({"type":"message","id":"m","role":"assistant","content":[]}),
        ),
        text(1, "m", "text"),
        json!({"type":"response.content_part.added","output_index":1,"item_id":"m",
            "content_index":0,"part":{"type":"output_text","text":""}}),
        done(1, &m),
        terminal(json!([c, m])),
    ])?;
    Ok(())
}

fn failed_output(frames: Vec<SseFrame>) -> Result<Value> {
    let Some(SseFrame::Event { data, .. }) = frames.last() else {
        return Err(anyhow!("no failure terminal"));
    };
    let value: Value = serde_json::from_str(data)?;
    ensure!(value["type"] == "response.failed");
    Ok(value["response"]["output"].clone())
}

fn tool_delta() -> StreamPart {
    StreamPart::ToolCallDelta {
        id: "function".into(),
        name: Some("inspect".into()),
        arguments: "{}".into(),
        provider_metadata: ProviderMetadata::from([("openai".into(), json!({"itemId":"clock"}))]),
    }
}

#[test]
fn rejected_duplicate_ids_never_enter_failure_snapshots() -> Result<()> {
    let c = clock();
    for rejected in [
        StreamPart::ResponsesItem { item: c.clone() },
        StreamPart::ReasoningStart {
            id: "clock".into(),
            source_protocol: Some(bitrouter_ai::types::ApiProtocol::Responses),
        },
        tool_delta(),
    ] {
        let mut encoder = ResponsesAdapter.stream_encoder("g", "fixture");
        encoder.encode(&StreamPart::ResponsesItem { item: c.clone() })?;
        ensure!(encoder.encode(&rejected).is_err());
        ensure!(failed_output(encoder.encode_error("rejected"))? == json!([c]));
    }
    // Check the reverse direction while the accepted item is still open.
    for first in [
        StreamPart::ReasoningStart {
            id: "clock".into(),
            source_protocol: Some(bitrouter_ai::types::ApiProtocol::Responses),
        },
        tool_delta(),
    ] {
        let mut encoder = ResponsesAdapter.stream_encoder("g", "fixture");
        encoder.encode(&first)?;
        ensure!(
            encoder
                .encode(&StreamPart::ResponsesItem { item: c.clone() })
                .is_err()
        );
        let output = failed_output(encoder.encode_error("rejected"))?;
        let items = output.as_array().ok_or_else(|| anyhow!("missing output"))?;
        ensure!(items.len() == 1 && items[0]["id"] == "clock");
        ensure!(items[0]["type"] != "current_time_reminder");
    }
    Ok(())
}

#[test]
fn final_json_extension_validation_is_independent_of_canonical_variant() -> Result<()> {
    let mut result =
        ResponsesAdapter.parse_response(json!({"id":"r","status":"completed","output":[]}))?;
    result.content.push(Content::ToolCall {
        id: "clock".into(),
        name: "clock".into(),
        arguments: "{}".into(),
        provider_executed: true,
        dynamic: false,
        provider_metadata: Default::default(),
    });
    let prompt = ResponsesAdapter.parse_request(json!({"model":"fixture","input":"work"}))?;
    ensure!(
        ResponsesAdapter
            .render_response(&result, &prompt, "g")
            .is_err()
    );
    Ok(())
}

#[test]
fn low_level_projection_keeps_valid_usage_on_incomplete_details_errors() -> Result<()> {
    for body in [
        json!({"id":"r","status":"completed","output":[],
            "incomplete_details":{"reason":"reasoning_deadline_exceeded"},
            "usage":{"input_tokens":10,"output_tokens":2}}),
        json!({"id":"r","status":"completed","output":[{"type":"clock_call","id":"c"}],
            "usage":{"input_tokens":10,"output_tokens":2}}),
    ] {
        let result = ResponsesAdapter.parse_response(body);
        ensure!(
            matches!(result,Err(ModelError::InvalidResponse { usage:Some(usage),.. })
            if usage.prompt_tokens == 10 && usage.completion_tokens == 2)
        );
    }
    Ok(())
}

#[test]
fn merged_finish_classification_retains_native_details_and_rejects_lossy_projection() -> Result<()>
{
    use bitrouter_ai::conversion::protocol::inbound_adapter_for;
    use bitrouter_ai::types::{ApiProtocol, FinishReason};
    let request = ResponsesAdapter.parse_request(json!({"model":"fixture","input":"work"}))?;
    for details in [
        json!({"reason":"content_filter"}),
        json!({"reason":"content_filter","extra":"retained"}),
    ] {
        let source = json!({"id":"r","status":"incomplete","output":[],"incomplete_details":details,
            "usage":{"input_tokens":10,"output_tokens":2}});
        let result = ResponsesAdapter.parse_response(source.clone())?;
        ensure!(result.finish_reason == Some(FinishReason::ContentFilter));
        let rendered = ResponsesAdapter.render_response(&result, &request, "g")?;
        ensure!(rendered["incomplete_details"] == details);
        let mut encoder = ResponsesAdapter.stream_encoder("g", "fixture");
        let frames = encoder.encode(&StreamPart::ResponseCompleted {
            id: "r".into(),
            source_protocol: ApiProtocol::Responses,
            status: "incomplete".into(),
            incomplete_details: Some(details.clone()),
            usage: None,
            finish_reason: Some(FinishReason::ContentFilter),
            response_output_commitment: None,
        })?;
        let Some(SseFrame::Event { data, .. }) = frames.last() else {
            return Err(anyhow!("missing terminal"));
        };
        ensure!(serde_json::from_str::<Value>(data)?["response"]["incomplete_details"] == details);
        for protocol in [ApiProtocol::ChatCompletions, ApiProtocol::Messages] {
            let codec = inbound_adapter_for(&protocol).ok_or_else(|| anyhow!("missing codec"))?;
            ensure!(
                codec.render_response(&result, &request, "g").is_ok()
                    == details.get("extra").is_none()
            );
        }
    }
    let source = json!({"id":"r","status":"incomplete","output":[],
        "incomplete_details":{"reason":"reasoning_deadline_exceeded"}});
    let mut result = ResponsesAdapter.parse_response(source)?;
    result.finish_reason = Some(FinishReason::ContentFilter);
    let rendered = ResponsesAdapter.render_response(&result, &request, "g")?;
    ensure!(rendered["incomplete_details"] == json!({"reason":"content_filter"}));
    Ok(())
}

#[test]
fn plain_message_and_reasoning_with_extensions_have_positive_roundtrips() -> Result<()> {
    let c = clock();
    let m = message("m", "text");
    let r = json!({"type":"reasoning","id":"rs","summary":[{"type":"summary_text","text":"summary"}],
        "content":[],"encrypted_content":"opaque","status":"completed"});
    let terminal_message: Value = serde_json::from_str(
        r#"{"content":[{"text":"text","type":"output_text"}],"status":"completed","role":"assistant","id":"m","type":"message"}"#,
    )?;
    let events = vec![
        added(0, &c),
        done(0, &c),
        added(
            1,
            &json!({"type":"message","id":"m","role":"assistant","content":[]}),
        ),
        json!({"type":"response.content_part.added","output_index":1,"item_id":"m","content_index":0,
            "part":{"type":"output_text","text":""}}),
        text(1, "m", "text"),
        json!({"type":"response.output_text.done","output_index":1,"item_id":"m","content_index":0,"text":"text"}),
        json!({"type":"response.content_part.done","output_index":1,"item_id":"m","content_index":0,
            "part":{"type":"output_text","text":"text"}}),
        done(1, &m),
        added(2, &json!({"type":"reasoning","id":"rs","summary":[]})),
        json!({"type":"response.reasoning_summary_text.delta","output_index":2,"item_id":"rs","summary_index":0,"delta":"summary"}),
        done(2, &r),
        terminal(json!([c, terminal_message, r])),
    ];
    let mut decoder = ResponsesAdapter.stream_decoder();
    let mut parts = Vec::new();
    for value in events {
        parts.extend(decoder.decode(&event(value))?);
    }
    parts.extend(decoder.finish()?);
    ensure!(
        parts
            .iter()
            .any(|part| matches!(part,StreamPart::ReasoningEnd {
        native:Some(NativeReasoning::Responses(item)),..
    } if item == &r))
    );
    let mut encoder = ResponsesAdapter.stream_encoder("g", "fixture");
    let mut frames = Vec::new();
    for part in parts {
        frames.extend(encoder.encode(&part)?);
    }
    let Some(SseFrame::Event { data, .. }) = frames.last() else {
        return Err(anyhow!("no terminal"));
    };
    let terminal: Value = serde_json::from_str(data)?;
    ensure!(terminal["response"]["output"][0] == c);
    ensure!(terminal["response"]["output"][1]["content"][0]["text"] == "text");
    ensure!(terminal["response"]["output"][2] == r);
    let mut decoder = ResponsesAdapter.stream_decoder();
    for frame in frames {
        if let SseFrame::Event { event, data } = frame {
            decoder.decode(&SseEvent { event, data })?;
        }
    }
    decoder.finish()?;
    Ok(())
}
