//! Direction, canonical-authority and chronology regression fixtures.

#![cfg(feature = "conversion")]

use anyhow::{Result, anyhow, ensure};
use bitrouter_ai::conversion::protocol::{
    InboundAdapter, OutboundAdapter, SseEvent,
    responses::{
        ResponsesAdapter, assistant_turn_commitment, output_replayable,
        terminal_assistant_turn_commitment,
    },
};
use bitrouter_ai::conversion::stream::SseFrame;
use bitrouter_ai::types::{Content, StreamPart, Tool, ToolResultOutput};
use serde_json::{Value, json};

fn event(kind: &str, mut value: Value) -> SseEvent {
    value["type"] = kind.into();
    SseEvent {
        event: Some(kind.into()),
        data: value.to_string(),
    }
}

fn server_items(call_id: Value) -> Vec<Value> {
    vec![
        json!({"type":"tool_search_call","id":"call-item","execution":"server","call_id":call_id,
            "status":"completed","arguments":{"paths":["weather"]}}),
        json!({"type":"tool_search_output","id":"output-item","execution":"server","call_id":call_id,
            "status":"completed","tools":[{"type":"function","name":"zero"}]}),
    ]
}

fn body(items: Vec<Value>) -> Value {
    json!({"id":"response","status":"completed","output":items})
}

fn prompt() -> Result<bitrouter_ai::types::Prompt> {
    Ok(ResponsesAdapter.parse_request(json!({"model":"fixture","input":"hello"}))?)
}

#[test]
fn provider_direction_and_stateless_rules_match_json_and_sse() -> Result<()> {
    let unexpected = json!({"type":"tool_search_output","id":"out","call_id":"c1",
        "execution":"client","status":"completed","tools":[]});
    ensure!(
        ResponsesAdapter
            .parse_response(body(vec![unexpected.clone()]))
            .is_err()
    );
    for kind in ["response.output_item.added", "response.output_item.done"] {
        ensure!(
            ResponsesAdapter
                .stream_decoder()
                .decode(&event(
                    kind,
                    json!({
                        "output_index":0,"item":unexpected
                    })
                ))
                .is_err()
        );
    }
    let result = ResponsesAdapter.parse_response(body(server_items(Value::Null)))?;
    let prompt = prompt()?;
    ensure!(
        ResponsesAdapter
            .render_response(&result, &prompt, "request")
            .is_ok()
    );
    ensure!(
        ResponsesAdapter
            .stateless_render_response(&result, &prompt, "request")
            .is_err()
    );
    if let Content::ToolCall {
        id,
        name,
        arguments,
        provider_metadata,
        ..
    } = &result.content[0]
    {
        ensure!(
            ResponsesAdapter
                .stateless_stream_encoder("request", "fixture")
                .encode(&StreamPart::ServerToolCall {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                    server_name: None,
                    dynamic: false,
                    provider_metadata: provider_metadata.clone()
                })
                .is_err()
        );
    } else {
        return Err(anyhow!("server call"));
    }
    Ok(())
}

#[test]
fn server_wire_and_proofs_never_restore_stale_hook_edited_fields() -> Result<()> {
    let source = body(server_items(json!("s1")));
    let result = ResponsesAdapter.parse_response(source.clone())?;
    let original = terminal_assistant_turn_commitment(&source).ok_or_else(|| anyhow!("source"))?;
    ensure!(assistant_turn_commitment(&result.content).as_ref() == Some(&original));
    for mutation in 0..8 {
        let mut changed = result.clone();
        match (&mut changed.content[..], mutation) {
            ([Content::ToolCall { id, .. }, _], 0) => *id = "s2".into(),
            ([Content::ToolCall { name, .. }, _], 1) => *name = "different".into(),
            (
                [
                    Content::ToolCall {
                        provider_executed, ..
                    },
                    _,
                ],
                2,
            ) => *provider_executed = false,
            ([Content::ToolCall { dynamic, .. }, _], 3) => *dynamic = true,
            ([_, Content::ToolResult { call_id, .. }], 4) => *call_id = "s2".into(),
            ([_, Content::ToolResult { tool_name, .. }], 5) => {
                *tool_name = Some("different".into())
            }
            ([_, Content::ToolResult { dynamic, .. }], 6) => *dynamic = true,
            ([_, Content::ToolResult { output, .. }], 7) => {
                *output = ToolResultOutput::Text {
                    value: "hook edit".into(),
                }
            }
            _ => return Err(anyhow!("mutation fixture")),
        }
        ensure!(
            ResponsesAdapter
                .render_response(&changed, &prompt()?, "request")
                .is_err()
        );
        ensure!(assistant_turn_commitment(&changed.content).is_none());
    }
    let mut history =
        ResponsesAdapter.parse_request(json!({"model":"fixture","input":source["output"]}))?;
    if let Content::ToolResult { output, .. } = &mut history.messages[1].content[0] {
        *output = ToolResultOutput::Text {
            value: "edited".into(),
        };
    }
    ensure!(ResponsesAdapter.render_request(&history).is_err());
    Ok(())
}

#[test]
fn null_or_absent_server_call_ids_require_canonical_item_identity() -> Result<()> {
    for absent in [false, true] {
        let mut items = server_items(Value::Null);
        if absent {
            for item in &mut items {
                item.as_object_mut()
                    .ok_or_else(|| anyhow!("item"))?
                    .remove("call_id");
            }
        }
        let result = ResponsesAdapter.parse_response(body(items.clone()))?;
        ensure!(
            ResponsesAdapter.render_response(&result, &prompt()?, "request")?["output"]
                == json!(items)
        );
        for index in [0, 1] {
            let mut changed = result.clone();
            match &mut changed.content[index] {
                Content::ToolCall { id, .. } => *id = "changed".into(),
                Content::ToolResult { call_id, .. } => *call_id = "changed".into(),
                _ => return Err(anyhow!("identity fixture")),
            }
            ensure!(
                ResponsesAdapter
                    .render_response(&changed, &prompt()?, "request")
                    .is_err()
            );
            ensure!(assistant_turn_commitment(&changed.content).is_none());
        }
    }
    Ok(())
}

#[test]
fn search_allowlists_are_per_kind_before_projection_or_proof() -> Result<()> {
    for index in [0, 1] {
        let mut items = server_items(Value::Null);
        items[index][if index == 0 { "tools" } else { "arguments" }] =
            if index == 0 { json!([]) } else { json!({}) };
        let source = body(items.clone());
        ensure!(ResponsesAdapter.parse_response(source.clone()).is_err());
        ensure!(!output_replayable(&source));
        ensure!(terminal_assistant_turn_commitment(&source).is_none());
        ensure!(
            ResponsesAdapter
                .stream_decoder()
                .decode(&event(
                    "response.output_item.added",
                    json!({"output_index":index,"item":items[index]})
                ))
                .is_err()
        );
    }
    Ok(())
}

#[test]
fn server_search_overlap_is_rejected_and_reconstructed_opening_is_in_progress() -> Result<()> {
    let item = server_items(Value::Null).remove(0);
    let mut start = item.clone();
    start["status"] = "in_progress".into();
    let open = event(
        "response.output_item.added",
        json!({"output_index":0,"item":start}),
    );
    let mut cut = ResponsesAdapter.stream_decoder();
    ensure!(cut.decode(&open)?.is_empty());
    ensure!(cut.finish().is_err());
    let mut overlapped = ResponsesAdapter.stream_decoder();
    overlapped.decode(&open)?;
    ensure!(overlapped.decode(&event("response.output_item.added",json!({
        "output_index":1,"item":{"type":"message","id":"text","role":"assistant","content":[],"status":"in_progress"}
    }))).is_err());
    ensure!(overlapped.finish().is_err());
    let mut reversed = ResponsesAdapter.stream_decoder();
    reversed.decode(&event("response.output_item.added",json!({
        "output_index":0,"item":{"type":"message","id":"text","role":"assistant","content":[],"status":"in_progress"}
    })))?;
    ensure!(
        reversed
            .decode(&event(
                "response.output_item.added",
                json!({"output_index":1,"item":start})
            ))
            .is_err()
    );
    let mut serial = ResponsesAdapter.stream_decoder();
    serial.decode(&open)?;
    let parts = serial.decode(&event(
        "response.output_item.done",
        json!({"output_index":0,"item":item}),
    ))?;
    let mut encoder = ResponsesAdapter.stream_encoder("request", "fixture");
    let mut values = Vec::<Value>::new();
    for part in parts {
        for frame in encoder.encode(&part)? {
            if let SseFrame::Event { data, .. } = frame {
                values.push(serde_json::from_str(&data)?);
            }
        }
    }
    ensure!(
        values
            .iter()
            .any(|value| value["type"] == "response.output_item.added"
                && value["item"]["status"] == "in_progress")
    );
    ensure!(
        values
            .iter()
            .any(|value| value["type"] == "response.output_item.done"
                && value["item"]["status"] == "completed")
    );
    Ok(())
}

#[test]
fn custom_output_history_keeps_known_identity_and_status() -> Result<()> {
    let input = json!([
        {"type":"custom_tool_call","id":"patch","call_id":"p1","name":"apply_patch","input":"arbitrary text","status":"completed"},
        {"type":"custom_tool_call_output","id":"patch-result","call_id":"p1","output":"done","status":"completed"}
    ]);
    let request = ResponsesAdapter.parse_request(json!({"model":"fixture","input":input}))?;
    ensure!(ResponsesAdapter.render_request(&request)?["input"] == input);
    Ok(())
}

#[test]
fn top_and_discovered_function_parameters_share_optional_object_grammar() -> Result<()> {
    let search = json!({"type":"tool_search_call","id":"search","call_id":"s1",
        "execution":"client","arguments":{"query":"zero"}});
    for supplied in [json!("bad"), json!([]), json!(12), Value::Null] {
        let definition = json!({"type":"function","name":"zero","parameters":supplied});
        ensure!(
            ResponsesAdapter
                .parse_request(
                    json!({"model":"fixture","input":"hello","tools":[definition.clone()]})
                )
                .is_err()
        );
        ensure!(ResponsesAdapter.parse_request(json!({"model":"fixture","tools":[{"type":"tool_search","execution":"client"}],
            "input":[search.clone(),{"type":"tool_search_output","call_id":"s1","execution":"client","tools":[definition]}]})).is_err());
    }
    let mut top = ResponsesAdapter.parse_request(json!({"model":"fixture","input":"hello",
        "tools":[{"type":"function","name":"zero"}]}))?;
    ensure!(ResponsesAdapter.render_request(&top)?["tools"][0]["parameters"] == json!({}));
    if let Tool::Function { parameters, .. } = &mut top.tools[0] {
        *parameters = json!([]);
    }
    ensure!(ResponsesAdapter.render_request(&top).is_err());
    let discovered=ResponsesAdapter.parse_request(json!({"model":"fixture","tools":[{"type":"tool_search","execution":"client"}],
        "input":[search,{"type":"tool_search_output","call_id":"s1","execution":"client","tools":[{"type":"function","name":"zero"}]}]}))?;
    ensure!(
        ResponsesAdapter.render_request(&discovered)?["input"][1]["tools"][0]
            .get("parameters")
            .is_none()
    );
    Ok(())
}
