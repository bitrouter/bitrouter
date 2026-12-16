//! Native Responses extensions are data, not a router-owned persistent runtime.

#![cfg(feature = "conversion")]

use anyhow::{Result, anyhow, ensure};
use bitrouter_ai::conversion::protocol::{
    InboundAdapter, OutboundAdapter, SseEvent, inbound_adapter_for, outbound_adapter_for,
    responses::ResponsesAdapter,
};
use bitrouter_ai::conversion::stream::SseFrame;
use bitrouter_ai::types::{ApiProtocol, Content, FinishReason, Message, Role, StreamPart};
use serde_json::{Value, json};

fn timing_items() -> Vec<Value> {
    vec![
        json!({"type":"reasoning_deadline","id":"rd_1",
            "deadline":"2026-12-08T14:00:00Z","reason":"activated","extension":null}),
        json!({"type":"current_time_reminder","id":"ctr_1",
            "current_time":"2026-12-07T14:00:00Z"}),
        json!({"type":"clock_call","id":"cc_1","call_id":"call_1"}),
        json!({"type":"clock_call_output","id":"cco_1","call_id":"call_1",
            "output":"2026-12-07T14:20:00Z"}),
    ]
}

fn prompt() -> Result<bitrouter_ai::types::Prompt> {
    Ok(ResponsesAdapter.parse_request(json!({"model":"fixture","input":"work"}))?)
}

fn event(value: Value) -> SseEvent {
    SseEvent {
        event: value["type"].as_str().map(str::to_owned),
        data: value.to_string(),
    }
}

#[test]
fn request_extensions_survive_ordered_native_roundtrip() -> Result<()> {
    let mut input = timing_items();
    input
        .push(json!({"type":"function_call","call_id":"call_test","name":"test","arguments":"{}"}));
    input.push(json!({"type":"function_call_output","call_id":"call_test","output":"passed"}));
    input.push(json!({"type":"configuration_update","reasoning":{
        "experimental":{"persistent":{"deadline":"24h","future_option":true}}
    }}));
    let reasoning = json!({"experimental":{"persistent":{"deadline":"24h"}},"summary":"auto"});
    let body = json!({
        "model":"fixture","input":input,"reasoning":reasoning,
        "tools":[{"type":"clock"}],"background":true,
        "background_options":{"completion_window":"soonest"}
    });
    let parsed = ResponsesAdapter.parse_request(body.clone())?;
    let wire = ResponsesAdapter.render_request(&parsed)?;
    ensure!(wire["input"] == body["input"]);
    for key in ["reasoning", "tools", "background", "background_options"] {
        ensure!(wire[key] == body[key], "{key} changed");
    }
    ensure!(parsed.params.reasoning_effort.is_none());
    Ok(())
}

#[test]
fn persistent_options_without_clock_still_refuse_foreign_projection() -> Result<()> {
    // Upstream, not the codec, validates the required clock and current deadline values.
    let parsed = ResponsesAdapter.parse_request(json!({
        "model":"fixture","input":"work",
        "reasoning":{"experimental":{"persistent":{"deadline":"future-value"}}}
    }))?;
    ensure!(
        ResponsesAdapter.render_request(&parsed)?["reasoning"]["experimental"]["persistent"]["deadline"]
            == "future-value"
    );
    for protocol in [ApiProtocol::ChatCompletions, ApiProtocol::Messages] {
        let codec = outbound_adapter_for(&protocol).ok_or_else(|| anyhow!("missing codec"))?;
        ensure!(codec.render_request(&parsed).is_err());
    }
    Ok(())
}

#[test]
fn timing_output_and_deadline_reason_roundtrip_without_hidden_snapshot() -> Result<()> {
    let body = json!({
        "id":"resp_1","status":"incomplete","output":timing_items(),
        "incomplete_details":{"reason":"reasoning_deadline_exceeded","future_detail":null}
    });
    let mut result = ResponsesAdapter.parse_successful_response(&body.to_string())?;
    ensure!(result.content.len() == 4, "timing output was omitted");
    let rendered = ResponsesAdapter.render_response(&result, &prompt()?, "gateway")?;
    ensure!(rendered["output"] == body["output"]);
    ensure!(rendered["incomplete_details"] == body["incomplete_details"]);
    result.content.remove(1);
    let edited = ResponsesAdapter.render_response(&result, &prompt()?, "gateway")?;
    ensure!(
        edited["output"]
            .as_array()
            .is_some_and(|items| items.len() == 3)
    );
    result.finish_reason = Some(FinishReason::Stop);
    let edited = ResponsesAdapter.render_response(&result, &prompt()?, "gateway")?;
    ensure!(
        edited.get("incomplete_details").is_none(),
        "stale detail survived a finish hook"
    );
    Ok(())
}

#[test]
fn native_history_refuses_foreign_projection_even_without_persistent_option() -> Result<()> {
    for item in timing_items().into_iter().chain([json!({
        "type":"configuration_update","reasoning":{"experimental":{"persistent":{"deadline":"24h"}}}
    })]) {
        let parsed = ResponsesAdapter.parse_request(json!({"model":"fixture","input":[item]}))?;
        for protocol in [ApiProtocol::ChatCompletions, ApiProtocol::Messages] {
            let codec = outbound_adapter_for(&protocol).ok_or_else(|| anyhow!("missing codec"))?;
            ensure!(codec.render_request(&parsed).is_err());
        }
    }
    Ok(())
}

#[test]
fn native_output_refuses_foreign_encoders() -> Result<()> {
    for body in [
        json!({"id":"resp_1","status":"completed","output":timing_items()}),
        json!({"id":"resp_1","status":"incomplete","output":[],
            "incomplete_details":{"reason":"reasoning_deadline_exceeded"}}),
    ] {
        let result = ResponsesAdapter.parse_response(body)?;
        for protocol in [ApiProtocol::ChatCompletions, ApiProtocol::Messages] {
            let codec = inbound_adapter_for(&protocol).ok_or_else(|| anyhow!("missing codec"))?;
            ensure!(
                codec
                    .render_response(&result, &prompt()?, "gateway")
                    .is_err()
            );
        }
    }
    Ok(())
}

#[test]
fn malformed_extensions_and_output_configuration_updates_are_refused() -> Result<()> {
    for item in [
        json!({"type":"reasoning_deadline","deadline":42,"reason":"activated"}),
        json!({"type":"current_time_reminder","current_time":null}),
        json!({"type":"clock_call","call_id":""}),
        json!({"type":"clock_call_output","call_id":"call_1","output":{}}),
        json!({"type":"configuration_update","reasoning":[]}),
        json!({"type":"configuration_update","reasoning":{},
            "tools":[{"type":"clock"}]}),
    ] {
        ensure!(
            ResponsesAdapter
                .parse_request(json!({"model":"fixture","input":[item]}))
                .is_err()
        );
        ensure!(
            ResponsesAdapter
                .parse_response(json!({
                    "id":"resp_1","status":"completed","output":[item]
                }))
                .is_err()
        );
    }
    let update = json!({"type":"configuration_update","reasoning":{"experimental":{}}});
    ensure!(
        ResponsesAdapter
            .parse_response(json!({
                "id":"resp_1","status":"completed","output":[update]
            }))
            .is_err()
    );
    Ok(())
}

#[test]
fn streaming_extensions_preserve_items_order_and_incomplete_details() -> Result<()> {
    let items = timing_items();
    let details = json!({"reason":"reasoning_deadline_exceeded"});
    let mut events = vec![event(json!({
        "type":"response.created","response":{"id":"resp_1","status":"in_progress"}
    }))];
    for (index, item) in items.iter().enumerate() {
        for kind in ["response.output_item.added", "response.output_item.done"] {
            events.push(event(json!({"type":kind,"output_index":index,"item":item})));
        }
    }
    events.push(event(json!({"type":"response.incomplete","response":{
        "id":"resp_1","status":"incomplete","output":items,"incomplete_details":details
    }})));
    let mut decoder = ResponsesAdapter.stream_decoder();
    let mut encoder = ResponsesAdapter.stream_encoder("gateway", "fixture");
    let mut frames = Vec::new();
    let mut parts = Vec::new();
    for event in &events {
        parts.extend(decoder.decode(event)?);
    }
    parts.extend(decoder.finish()?);
    for part in &parts {
        frames.extend(encoder.encode(part)?);
    }
    frames.extend(encoder.finish()?);
    let values: Vec<Value> = frames
        .into_iter()
        .filter_map(|frame| match frame {
            SseFrame::Event { data, .. } => Some(serde_json::from_str(&data)),
            _ => None,
        })
        .collect::<std::result::Result<_, _>>()?;
    let done: Vec<_> = values
        .iter()
        .filter(|event| event["type"] == "response.output_item.done")
        .map(|event| event["item"].clone())
        .collect();
    ensure!(done == items);
    let terminal = values.last().ok_or_else(|| anyhow!("missing terminal"))?;
    ensure!(terminal["response"]["output"] == json!(items));
    ensure!(terminal["response"]["incomplete_details"] == details);
    for protocol in [ApiProtocol::ChatCompletions, ApiProtocol::Messages] {
        let codec = inbound_adapter_for(&protocol).ok_or_else(|| anyhow!("missing codec"))?;
        let mut encoder = codec.stream_encoder("gateway", "fixture");
        ensure!(parts.iter().any(|part| encoder.encode(part).is_err()));
    }
    Ok(())
}

#[test]
fn terminal_cannot_introduce_or_overwrite_streamed_extensions() -> Result<()> {
    let item = timing_items().remove(0);
    for streamed in [false, true] {
        let mut decoder = ResponsesAdapter.stream_decoder();
        if streamed {
            for kind in ["response.output_item.added", "response.output_item.done"] {
                decoder.decode(&event(json!({"type":kind,"output_index":0,"item":item})))?;
            }
        }
        let mut terminal_item = item.clone();
        terminal_item["deadline"] = json!("2027-01-01T00:00:00Z");
        ensure!(
            decoder
                .decode(&event(json!({"type":"response.completed","response":{
                    "id":"resp_1","status":"completed","output":[terminal_item]
                }})))
                .is_err()
        );
    }
    Ok(())
}

#[test]
fn unknown_input_items_remain_refused() -> Result<()> {
    ensure!(ResponsesAdapter.parse_request(json!({
        "model":"fixture","input":[{"type":"arbitrary_native_payload","data":"not supported"}]
    })).is_err());
    // An ordinary canonical response remains portable.
    let result = ResponsesAdapter.parse_response(json!({
        "id":"resp_1","status":"completed","output":[
            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}
        ]
    }))?;
    ensure!(matches!(result.content.as_slice(), [Content::Text { text, .. }] if text == "done"));
    Ok(())
}

#[test]
fn native_items_are_authoritative_in_mixed_history_and_output() -> Result<()> {
    let mut parsed = prompt()?;
    let item = timing_items().remove(1);
    parsed.messages = vec![Message {
        role: Role::Assistant,
        prefix: None,
        content: vec![
            Content::Text {
                text: "before".into(),
                provider_metadata: Default::default(),
            },
            Content::ResponsesItem { item: item.clone() },
            Content::Text {
                text: "after".into(),
                provider_metadata: Default::default(),
            },
        ],
    }];
    let input = ResponsesAdapter.render_request(&parsed)?["input"].clone();
    ensure!(input[0]["content"][0]["text"] == "before");
    ensure!(input[1] == item);
    ensure!(input[2]["content"][0]["text"] == "after");
    let mut result = ResponsesAdapter.parse_response(json!({
        "id":"r","status":"completed","output":input
    }))?;
    ensure!(ResponsesAdapter.render_response(&result, &prompt()?, "g")?["output"] == input);
    let Some(Content::ResponsesItem { item }) = result.content.get_mut(1) else {
        return Err(anyhow!("native item not hook-visible"));
    };
    item["current_time"] = json!("2026-12-07T15:00:00Z");
    ensure!(
        ResponsesAdapter.render_response(&result, &prompt()?, "g")?["output"][1]["current_time"]
            == "2026-12-07T15:00:00Z"
    );
    let Some(Content::ResponsesItem { item }) = result.content.get_mut(1) else {
        return Err(anyhow!("native item disappeared"));
    };
    item["type"] = json!("arbitrary_payload");
    ensure!(
        ResponsesAdapter
            .render_response(&result, &prompt()?, "g")
            .is_err()
    );
    Ok(())
}

#[test]
fn incomplete_details_preserve_absence_null_and_unknown_reasons() -> Result<()> {
    for status in ["completed", "incomplete"] {
        for details in [
            None,
            Some(Value::Null),
            Some(json!({"reason":"future_reason","extra":7})),
        ] {
            if status == "completed" && details.as_ref().is_some_and(|v| !v.is_null()) {
                continue;
            }
            let mut body = json!({"id":"r","status":status,"output":[]});
            if let Some(details) = &details {
                body["incomplete_details"] = details.clone();
            }
            let result = ResponsesAdapter.parse_response(body.clone())?;
            let rendered = ResponsesAdapter.render_response(&result, &prompt()?, "g")?;
            ensure!(rendered.get("incomplete_details") == details.as_ref());
            let part = StreamPart::ResponseCompleted {
                id: "r".into(),
                source_protocol: ApiProtocol::Responses,
                status: status.into(),
                usage: None,
                finish_reason: None,
                incomplete_details: details.clone(),
                response_output_commitment: None,
            };
            let encoded = serde_json::to_value(&part)?;
            let restored: StreamPart = serde_json::from_value(encoded.clone())?;
            ensure!(serde_json::to_value(restored)? == encoded);
            let mut encoder = ResponsesAdapter.stream_encoder("g", "fixture");
            let frames = encoder.encode(&part)?;
            let Some(SseFrame::Event { data, .. }) = frames.last() else {
                return Err(anyhow!("missing terminal frame"));
            };
            let terminal: Value = serde_json::from_str(data)?;
            ensure!(terminal["response"].get("incomplete_details") == details.as_ref());
        }
    }
    Ok(())
}

#[test]
fn max_output_tokens_keeps_existing_foreign_length_projection() -> Result<()> {
    let result = ResponsesAdapter.parse_response(json!({
        "id":"r","status":"incomplete","output":[],
        "incomplete_details":{"reason":"max_output_tokens"},
        "usage":{"input_tokens":10,"output_tokens":2}
    }))?;
    for protocol in [ApiProtocol::ChatCompletions, ApiProtocol::Messages] {
        let codec = inbound_adapter_for(&protocol).ok_or_else(|| anyhow!("missing codec"))?;
        codec.render_response(&result, &prompt()?, "g")?;
    }
    Ok(())
}

#[test]
fn native_stream_hooks_cannot_restore_removed_or_stale_data() -> Result<()> {
    let mut encoder = ResponsesAdapter.stream_encoder("g", "fixture");
    let mut item = timing_items().remove(1);
    item["current_time"] = json!("2026-12-07T16:00:00Z");
    encoder.encode(&StreamPart::ResponsesItem { item: item.clone() })?;
    let frames = encoder.encode(&StreamPart::ResponseCompleted {
        id: "r".into(),
        source_protocol: ApiProtocol::Responses,
        status: "completed".into(),
        incomplete_details: Some(json!({"reason":"reasoning_deadline_exceeded"})),
        usage: None,
        finish_reason: None,
        response_output_commitment: None,
    })?;
    let Some(SseFrame::Event { data, .. }) = frames.last() else {
        return Err(anyhow!("missing terminal frame"));
    };
    let terminal: Value = serde_json::from_str(data)?;
    ensure!(terminal["response"]["output"] == json!([item]));
    ensure!(terminal["response"].get("incomplete_details").is_none());
    ensure!(
        encoder
            .encode(&StreamPart::ResponsesItem {
                item: json!({
                    "type":"configuration_update","reasoning":{}
                })
            })
            .is_err()
    );
    Ok(())
}

#[test]
fn native_stream_requires_open_done_terminal_and_stable_identity() -> Result<()> {
    let item = timing_items().remove(0);
    for mutation in [
        "id",
        "type",
        "index",
        "missing_done",
        "missing_item",
        "duplicate_done",
        "overlap",
    ] {
        let mut decoder = ResponsesAdapter.stream_decoder();
        decoder.decode(&event(json!({
            "type":"response.output_item.added","output_index":0,"item":item
        })))?;
        let mut done = json!({"type":"response.output_item.done","output_index":0,"item":item});
        let failure = match mutation {
            "id" => {
                done["item"]["id"] = json!("different");
                decoder.decode(&event(done))
            }
            "type" => {
                done["item"] = timing_items().remove(1);
                decoder.decode(&event(done))
            }
            "index" => {
                done["output_index"] = json!(1);
                decoder.decode(&event(done))
            }
            "missing_done" => {
                decoder.decode(&event(json!({"type":"response.completed","response":{
                    "id":"r","status":"completed","output":[item]
                }})))
            }
            "missing_item" => {
                decoder.decode(&event(done))?;
                decoder.decode(&event(json!({"type":"response.completed","response":{
                    "id":"r","status":"completed","output":[]
                }})))
            }
            "duplicate_done" => {
                decoder.decode(&event(done.clone()))?;
                decoder.decode(&event(done))
            }
            _ => decoder.decode(&event(json!({
                "type":"response.output_item.added","output_index":1,"item":{
                    "type":"message","id":"m","role":"assistant","content":[]
                }
            }))),
        };
        ensure!(failure.is_err(), "{mutation} accepted");
    }
    let mut decoder = ResponsesAdapter.stream_decoder();
    decoder.decode(&event(
        json!({"type":"response.output_item.added","output_index":0,"item":item}),
    ))?;
    ensure!(decoder.finish().is_err());
    Ok(())
}

#[test]
fn native_items_do_not_grant_continuation_commitments_or_leak_debug_payloads() -> Result<()> {
    use bitrouter_ai::conversion::protocol::responses::{
        StreamingAssistantTurnCommitment, assistant_turn_commitment,
        terminal_assistant_turn_commitment,
    };
    let item = json!({"type":"clock_call_output","id":"private-id","call_id":"private-call",
        "output":"private-output"});
    let content = Content::ResponsesItem { item: item.clone() };
    ensure!(assistant_turn_commitment(std::slice::from_ref(&content)).is_none());
    ensure!(terminal_assistant_turn_commitment(&json!({"output":[item]})).is_none());
    let part = StreamPart::ResponsesItem { item };
    let mut commitment = StreamingAssistantTurnCommitment::default();
    commitment.observe(&part);
    ensure!(commitment.finish().is_none());
    for debug in [format!("{content:?}"), format!("{part:?}")] {
        ensure!(!debug.contains("private-"));
    }
    Ok(())
}

#[test]
fn malformed_terminal_extensions_retain_independently_valid_usage() -> Result<()> {
    use bitrouter_ai::conversion::error::ModelError;
    let usage = json!({"input_tokens":10,"output_tokens":2});
    for body in [
        json!({"id":"r","status":"incomplete","output":[],
            "incomplete_details":{"reason":42},"usage":usage}),
        json!({"id":"r","status":"incomplete","output":timing_items(),"usage":usage}),
    ] {
        let mut decoder = ResponsesAdapter.stream_decoder();
        let result = decoder.decode(&event(
            json!({"type":"response.incomplete","response":body}),
        ));
        ensure!(
            matches!(result, Err(ModelError::InvalidResponse { usage: Some(usage), .. })
            if usage.prompt_tokens == 10 && usage.completion_tokens == 2)
        );
        ensure!(decoder.finish().is_err());
    }
    Ok(())
}

#[test]
fn optional_native_identity_keeps_missing_and_null_on_json_and_sse() -> Result<()> {
    for id in [None, Some(Value::Null), Some(json!("ctr_1"))] {
        let mut item =
            json!({"type":"current_time_reminder","current_time":"2026-12-07T14:00:00Z"});
        if let Some(id) = id {
            item["id"] = id;
        }
        let body = json!({"id":"r","status":"completed","output":[item]});
        let result = ResponsesAdapter.parse_response(body.clone())?;
        ensure!(
            ResponsesAdapter.render_response(&result, &prompt()?, "g")?["output"] == body["output"]
        );
        let mut encoder = ResponsesAdapter.stream_encoder("g", "fixture");
        let mut frames = encoder.encode(&StreamPart::ResponsesItem { item: item.clone() })?;
        frames.extend(encoder.encode(&StreamPart::ResponseCompleted {
            id: "r".into(),
            source_protocol: ApiProtocol::Responses,
            status: "completed".into(),
            incomplete_details: None,
            usage: None,
            finish_reason: None,
            response_output_commitment: None,
        })?);
        let mut decoder = ResponsesAdapter.stream_decoder();
        let mut parts = Vec::new();
        for frame in frames {
            if let SseFrame::Event { event, data } = frame {
                parts.extend(decoder.decode(&SseEvent { event, data })?);
            }
        }
        parts.extend(decoder.finish()?);
        ensure!(parts.iter().any(
            |part| matches!(part, StreamPart::ResponsesItem { item: saved } if saved == &item)
        ));
    }
    Ok(())
}

fn assert_stream_rejected(events: Vec<Value>) -> Result<()> {
    let mut decoder = ResponsesAdapter.stream_decoder();
    for value in events {
        if decoder.decode(&event(value)).is_err() {
            return Ok(());
        }
    }
    ensure!(
        decoder.finish().is_err(),
        "contradictory stream reached success"
    );
    Ok(())
}

#[test]
fn extension_output_slots_cannot_reverse_or_alias_other_item_kinds() -> Result<()> {
    let a = timing_items().remove(0);
    let b = timing_items().remove(1);
    let mut reversed = Vec::new();
    for (index, item) in [(1, &a), (0, &b)] {
        for kind in ["response.output_item.added", "response.output_item.done"] {
            reversed.push(json!({"type":kind,"output_index":index,"item":item}));
        }
    }
    reversed.push(json!({"type":"response.completed","response":{
        "id":"r","status":"completed","output":[b,a]
    }}));
    assert_stream_rejected(reversed)?;
    for kind in ["message", "reasoning"] {
        let prior = if kind == "message" {
            json!({"type":"message","id":"m","role":"assistant","content":[]})
        } else {
            json!({"type":"reasoning","id":"rs","summary":[]})
        };
        let mut events = Vec::new();
        for item in [&prior, &a] {
            for event_kind in ["response.output_item.added", "response.output_item.done"] {
                events.push(json!({"type":event_kind,"output_index":0,"item":item}));
            }
        }
        events.push(json!({"type":"response.completed","response":{
            "id":"r","status":"completed","output":[a]
        }}));
        assert_stream_rejected(events)?;
    }
    Ok(())
}

#[test]
fn native_clock_correlation_cannot_change_between_snapshots() -> Result<()> {
    for kind in ["clock_call", "clock_call_output"] {
        let opening = json!({"type":kind,"id":"clock_1","call_id":"a","output":"time"});
        let mut done = opening.clone();
        done["call_id"] = json!("b");
        assert_stream_rejected(vec![
            json!({"type":"response.output_item.added","output_index":0,"item":opening}),
            json!({"type":"response.output_item.done","output_index":0,"item":done}),
            json!({"type":"response.completed","response":{
                "id":"r","status":"completed","output":[done]
            }}),
        ])?;
    }
    Ok(())
}

#[test]
fn extension_stream_rejects_other_kinds_closing_an_unowned_slot() -> Result<()> {
    let native = timing_items().remove(0);
    let message = json!({"type":"message","id":"m","role":"assistant","content":[]});
    for (index, id) in [(0, "m"), (1, "changed")] {
        let mut done = message.clone();
        done["id"] = json!(id);
        assert_stream_rejected(vec![
            json!({"type":"response.output_item.added","output_index":0,"item":native}),
            json!({"type":"response.output_item.done","output_index":0,"item":native}),
            json!({"type":"response.output_item.added","output_index":1,"item":message}),
            json!({"type":"response.output_item.done","output_index":index,"item":done}),
            json!({"type":"response.completed","response":{
                "id":"r","status":"completed","output":[native,message]
            }}),
        ])?;
    }
    Ok(())
}

#[test]
fn ordered_mixed_native_stream_reencodes_without_changing_item_positions() -> Result<()> {
    let message = json!({"type":"message","id":"m","role":"assistant",
        "content":[{"type":"output_text","text":"before"}]});
    let native = timing_items().remove(2);
    let call = json!({"type":"function_call","id":"fc","call_id":"function_1",
        "name":"inspect","arguments":"{}","status":"completed"});
    let output = json!([message, native, call]);
    let events = [
        json!({"type":"response.output_item.added","output_index":0,
            "item":{"type":"message","id":"m","role":"assistant","content":[]}}),
        json!({"type":"response.output_text.delta","item_id":"m","output_index":0,"delta":"before"}),
        json!({"type":"response.output_item.done","output_index":0,"item":message}),
        json!({"type":"response.output_item.added","output_index":1,"item":native}),
        json!({"type":"response.output_item.done","output_index":1,"item":native}),
        json!({"type":"response.output_item.added","output_index":2,"item":call}),
        json!({"type":"response.output_item.done","output_index":2,"item":call}),
        json!({"type":"response.completed","response":{"id":"r","status":"completed","output":output}}),
    ];
    let mut decoder = ResponsesAdapter.stream_decoder();
    let mut parts = Vec::new();
    for value in events {
        parts.extend(decoder.decode(&event(value))?);
    }
    parts.extend(decoder.finish()?);
    let mut encoder = ResponsesAdapter.stream_encoder("g", "fixture");
    let mut frames = Vec::new();
    for part in parts {
        frames.extend(encoder.encode(&part)?);
    }
    let Some(SseFrame::Event { data, .. }) = frames.last() else {
        return Err(anyhow!("no mixed terminal"));
    };
    let terminal: Value = serde_json::from_str(data)?;
    ensure!(terminal["response"]["output"][0]["content"][0]["text"] == "before");
    ensure!(terminal["response"]["output"][1] == native);
    ensure!(terminal["response"]["output"][2]["call_id"] == "function_1");
    let mut decoder = ResponsesAdapter.stream_decoder();
    for frame in frames {
        if let SseFrame::Event { event, data } = frame {
            decoder.decode(&SseEvent { event, data })?;
        }
    }
    decoder.finish()?;
    Ok(())
}

#[test]
fn native_output_rejects_duplicate_item_ids_after_hooks() -> Result<()> {
    let item = timing_items().remove(0);
    let mut other = timing_items().remove(1);
    other["id"] = item["id"].clone();
    for duplicate in [item.clone(), other] {
        ensure!(
            ResponsesAdapter
                .parse_response(json!({
                    "id":"r","status":"completed","output":[item,duplicate]
                }))
                .is_err()
        );
        let mut result = ResponsesAdapter.parse_response(json!({
            "id":"r","status":"completed","output":[item]
        }))?;
        result.content.push(Content::ResponsesItem {
            item: duplicate.clone(),
        });
        ensure!(
            ResponsesAdapter
                .render_response(&result, &prompt()?, "g")
                .is_err()
        );
        let mut encoder = ResponsesAdapter.stream_encoder("g", "fixture");
        encoder.encode(&StreamPart::ResponsesItem { item: item.clone() })?;
        ensure!(
            encoder
                .encode(&StreamPart::ResponsesItem { item: duplicate })
                .is_err()
        );
        let mut encoder = ResponsesAdapter.stream_encoder("g", "fixture");
        encoder.encode(&StreamPart::ResponsesItem { item: item.clone() })?;
        ensure!(
            encoder
                .encode(&StreamPart::ReasoningStart {
                    id: "rd_1".into(),
                    source_protocol: Some(ApiProtocol::Responses)
                })
                .is_err(),
            "duplicate identity across native item kinds was emitted"
        );
    }
    Ok(())
}

#[test]
fn contradictory_source_incomplete_details_cannot_become_hook_authority() -> Result<()> {
    use bitrouter_ai::conversion::error::ModelError;
    let body = json!({"id":"r","status":"completed","output":[],
        "incomplete_details":{"reason":"reasoning_deadline_exceeded"},
        "usage":{"input_tokens":10,"output_tokens":2}});
    ensure!(ResponsesAdapter.parse_response(body.clone()).is_err());
    let parsed = ResponsesAdapter.parse_successful_response(&body.to_string());
    ensure!(
        matches!(parsed, Err(ModelError::InvalidResponse { usage:Some(usage), .. })
        if usage.prompt_tokens == 10 && usage.completion_tokens == 2)
    );
    assert_stream_rejected(vec![json!({"type":"response.completed","response":body})])?;
    Ok(())
}

#[test]
fn native_input_role_edits_are_refused_not_silently_normalized() -> Result<()> {
    for item in timing_items().into_iter().chain([json!({
        "type":"configuration_update","reasoning":{}
    })]) {
        let mut parsed =
            ResponsesAdapter.parse_request(json!({"model":"fixture","input":[item]}))?;
        for role in [Role::System, Role::Developer, Role::User, Role::Tool] {
            parsed.messages[0].role = role;
            ensure!(
                ResponsesAdapter.render_request(&parsed).is_err(),
                "{role:?} role was erased"
            );
        }
    }
    Ok(())
}

#[test]
fn explicit_null_effort_remains_null_until_a_hook_sets_a_real_effort() -> Result<()> {
    let mut parsed = ResponsesAdapter.parse_request(json!({
        "model":"fixture","input":"work",
        "reasoning":{"effort":null,"experimental":{"persistent":{"deadline":"24h"}}}
    }))?;
    let wire = ResponsesAdapter.render_request(&parsed)?;
    ensure!(wire["reasoning"].get("effort") == Some(&Value::Null));
    parsed.params.reasoning_effort = Some(bitrouter_ai::types::ReasoningEffort::High);
    ensure!(ResponsesAdapter.render_request(&parsed)?["reasoning"]["effort"] == "high");
    Ok(())
}

#[test]
fn debug_redaction_targets_native_payload_not_unrelated_json_item_keys() -> Result<()> {
    let ordinary = Content::ToolResult {
        call_id: "c".into(),
        tool_name: None,
        output: bitrouter_ai::types::ToolResultOutput::Json {
            value: json!({"item":"ordinary-visible"}),
        },
        dynamic: false,
        provider_metadata: Default::default(),
    };
    ensure!(format!("{ordinary:?}").contains("ordinary-visible"));
    let native = Content::ResponsesItem {
        item: json!({"type":"clock_call","id":"private-id","call_id":"private-call"}),
    };
    ensure!(!format!("{native:?}").contains("private-"));
    let stream = StreamPart::ResponsesItem {
        item: json!({"type":"clock_call","id":"private-id","call_id":"private-call"}),
    };
    ensure!(!format!("{stream:?}").contains("private-"));
    Ok(())
}
