//! OpenAI Responses native tool items other than `shell` survive same-protocol
//! round trips as opaque, type-tagged data: `computer_call` /
//! `computer_call_output`, `apply_patch_call` / `apply_patch_call_output`,
//! programmatic tool calling (`program`, `program_output`, `caller`), the
//! hosted `web_search_call`, `file_search_call`, `image_generation_call` and
//! `code_interpreter_call`, and `container_file_citation` annotations. Fixtures
//! follow the documented item shapes in
//! <https://developers.openai.com/api/reference/resources/responses/methods/create>
//! and what live OpenAI traffic showed on 2026-12-15: GA `computer_call` items
//! omit `pending_safety_checks`; a program pauses on a `function_call` with status
//! `in_progress`; streams add `response.apply_patch_call_operation_diff.*` and
//! `response.code_interpreter_call*` events around the generic item events; and
//! `gpt-5.x` messages carry a `phase` beside their citations.

#![cfg(feature = "conversion")]

use anyhow::{Result, anyhow, ensure};
use bitrouter_ai::conversion::conversion_report::ConversionDisposition;
use bitrouter_ai::conversion::error::ModelError;
use bitrouter_ai::conversion::protocol::{
    InboundAdapter, OutboundAdapter, SseEvent, inbound_adapter_for, outbound_adapter_for,
    responses::ResponsesAdapter,
};
use bitrouter_ai::conversion::stream::SseFrame;
use bitrouter_ai::types::{ApiProtocol, Content, FinishReason, StreamPart};
use serde_json::{Value, json};

fn computer_call() -> Value {
    json!({"type":"computer_call","id":"cu_1","call_id":"call_computer","status":"completed",
        "actions":[{"type":"click","button":"left","x":405,"y":157},
            {"type":"type","text":"penguin"},{"type":"screenshot"}]})
}

fn legacy_computer_call() -> Value {
    json!({"type":"computer_call","id":"cu_2","call_id":"call_legacy","status":"completed",
        "pending_safety_checks":[{"id":"sc_1","code":"malicious_instructions","message":"check"}],
        "action":{"type":"scroll","x":10,"y":20,"scroll_x":0,"scroll_y":300}})
}

fn computer_output() -> Value {
    json!({"type":"computer_call_output","call_id":"call_computer",
        "acknowledged_safety_checks":[],
        "output":{"type":"computer_screenshot","image_url":"data:image/png;base64,iVBORw0KGgo=",
            "detail":"original"}})
}

fn apply_patch_call() -> Value {
    json!({"type":"apply_patch_call","id":"apc_1","call_id":"call_patch","status":"completed",
        "operation":{"type":"update_file","path":"lib/fib.py",
            "diff":"@@\n-def fib(n):\n+def fibonacci(n):\n"}})
}

fn apply_patch_output() -> Value {
    json!({"type":"apply_patch_call_output","call_id":"call_patch","status":"failed",
        "output":"Error: File not found at path 'lib/fib.py'"})
}

fn program() -> Value {
    json!({"type":"program","id":"cm_1","call_id":"call_program",
        "code":"const r = await tools.get_inventory({sku:'sku_1'}); return r;",
        "fingerprint":"opaque_replay_state"})
}

fn program_call() -> Value {
    json!({"type":"function_call","id":"fc_1","call_id":"call_inventory","name":"get_inventory",
        "arguments":"{\"sku\":\"sku_1\"}","status":"in_progress",
        "caller":{"type":"program","caller_id":"call_program"}})
}

fn program_call_output() -> Value {
    json!({"type":"function_call_output","call_id":"call_inventory","output":"{\"count\":3}",
        "caller":{"type":"program","caller_id":"call_program"}})
}

fn program_output() -> Value {
    json!({"type":"program_output","id":"cmo_1","call_id":"call_program","result":"3",
        "status":"completed"})
}

fn hosted_items() -> Vec<Value> {
    vec![
        json!({"type":"web_search_call","id":"ws_1","status":"completed",
            "action":{"type":"search","query":"bitrouter","queries":["bitrouter"],
                "sources":[{"type":"url","url":"https://example.test/a"}]}}),
        json!({"type":"file_search_call","id":"fs_1","status":"completed","queries":["fib"],
            "results":[{"file_id":"file_1","filename":"fib.py","score":0.9,"text":"def fib",
                "attributes":{}}]}),
        json!({"type":"image_generation_call","id":"ig_1","status":"completed",
            "result":"iVBORw0KGgo=","revised_prompt":"a penguin","size":"1024x1024",
            "output_format":"png"}),
        json!({"type":"code_interpreter_call","id":"ci_1","status":"completed",
            "code":"print(1)","container_id":"cntr_1",
            "outputs":[{"type":"logs","logs":"1\n"},{"type":"image","url":"https://example.test/i.png"}]}),
    ]
}

fn cited_message() -> Value {
    json!({"type":"message","id":"msg_1","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":"See the plot.","annotations":[
            {"type":"container_file_citation","container_id":"cntr_1","file_id":"cfile_1",
                "filename":"plot.png","start_index":0,"end_index":13}]}]})
}

/// Function call and message output items render without their provider `id`
/// and `status`, and message parts without empty `annotations` / `logprobs`
/// (unchanged by this codec work); compare the rest, `caller` and citations
/// included.
fn comparable(output: &Value) -> Vec<Value> {
    output
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["type"] != "reasoning")
        .map(|item| {
            let mut item = item.clone();
            if matches!(item["type"].as_str(), Some("function_call" | "message"))
                && let Some(fields) = item.as_object_mut()
            {
                fields.remove("id");
                fields.remove("status");
            }
            for part in item["content"].as_array_mut().into_iter().flatten() {
                if let Some(fields) = part.as_object_mut() {
                    for key in ["annotations", "logprobs"] {
                        if fields.get(key).is_some_and(|value| value == &json!([])) {
                            fields.remove(key);
                        }
                    }
                }
            }
            item
        })
        .collect()
}

fn phased_cited_message() -> Value {
    let mut message = cited_message();
    message["phase"] = json!("final_answer");
    message
}

fn response(output: Vec<Value>) -> Value {
    json!({"id":"resp_1","status":"completed","output":output})
}

fn event(value: Value) -> SseEvent {
    SseEvent {
        event: value["type"].as_str().map(str::to_owned),
        data: value.to_string(),
    }
}

/// Parse a Responses response and render it back to a Responses client.
fn json_roundtrip(output: Vec<Value>) -> Result<(Vec<Content>, Option<FinishReason>, Value)> {
    let result = ResponsesAdapter.parse_response(response(output))?;
    let prompt = ResponsesAdapter.parse_request(json!({"model":"fixture","input":"go"}))?;
    let rendered = ResponsesAdapter.render_response(&result, &prompt, "gateway")?;
    Ok((
        result.content,
        result.finish_reason,
        rendered["output"].clone(),
    ))
}

/// Decode generic item events for `output`, re-encode them on Responses and
/// return the decoded parts with the re-encoded event payloads.
fn stream_roundtrip(output: &[Value]) -> Result<(Vec<StreamPart>, Vec<Value>)> {
    let mut events =
        vec![json!({"type":"response.created","response":{"id":"resp_1","status":"in_progress"}})];
    for (index, item) in output.iter().enumerate() {
        let mut opening = item.clone();
        if item["type"] == "message" {
            opening["content"] = json!([]);
        }
        events
            .push(json!({"type":"response.output_item.added","output_index":index,"item":opening}));
        // Tool-specific progress events seen in live streams.
        let progress: Vec<(&str, Value)> = match item["type"].as_str() {
            Some("apply_patch_call") => vec![
                (
                    "response.apply_patch_call_operation_diff.delta",
                    json!({"delta":"@@\n"}),
                ),
                ("response.apply_patch_call_operation_diff.done", json!({})),
            ],
            Some("code_interpreter_call") => vec![
                ("response.code_interpreter_call.in_progress", json!({})),
                (
                    "response.code_interpreter_call_code.delta",
                    json!({"delta":"print"}),
                ),
                (
                    "response.code_interpreter_call_code.done",
                    json!({"code":item["code"]}),
                ),
                ("response.code_interpreter_call.interpreting", json!({})),
                ("response.code_interpreter_call.completed", json!({})),
            ],
            _ => Vec::new(),
        };
        for (kind, mut fields) in progress {
            fields["type"] = json!(kind);
            fields["item_id"] = item["id"].clone();
            fields["output_index"] = json!(index);
            events.push(fields);
        }
        if item["type"] == "message" {
            events.push(
                json!({"type":"response.output_text.delta","item_id":item["id"],
                "output_index":index,"content_index":0,"delta":item["content"][0]["text"]}),
            );
            for (annotation_index, annotation) in item["content"][0]["annotations"]
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
            {
                events.push(json!({"type":"response.output_text.annotation.added",
                    "item_id":item["id"],"output_index":index,"content_index":0,
                    "annotation_index":annotation_index,"annotation":annotation}));
            }
        }
        events.push(json!({"type":"response.output_item.done","output_index":index,"item":item}));
    }
    events.push(json!({"type":"response.completed","response":response(output.to_vec())}));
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
        .filter(|item| !matches!(item["type"].as_str(), Some("message" | "reasoning")))
        .collect()
}

fn terminal(values: &[Value]) -> Result<Value> {
    let last = values.last().ok_or_else(|| anyhow!("missing terminal"))?;
    Ok(last["response"]["output"].clone())
}

#[test]
fn client_calls_are_client_tool_calls_and_roundtrip_json() -> Result<()> {
    for (item, name) in [
        (computer_call(), "computer"),
        (legacy_computer_call(), "computer"),
        (apply_patch_call(), "apply_patch"),
    ] {
        let (content, finish, rendered) = json_roundtrip(vec![item.clone()])?;
        let [
            Content::ToolCall {
                id,
                name: tool,
                arguments,
                provider_executed: false,
                ..
            },
        ] = content.as_slice()
        else {
            return Err(anyhow!(
                "{} was not one client call: {content:?}",
                item["type"]
            ));
        };
        ensure!(id == item["call_id"].as_str().unwrap_or_default() && tool == name);
        // The native payload is the canonical arguments.
        let arguments: Value = serde_json::from_str(arguments)?;
        for key in ["actions", "action", "operation"] {
            ensure!(arguments.get(key) == item.get(key), "{key} was not kept");
        }
        ensure!(finish == Some(FinishReason::ToolCalls));
        ensure!(rendered == json!([item]), "{rendered} != {item}");
    }
    Ok(())
}

#[test]
fn hosted_items_programs_and_citations_roundtrip_json() -> Result<()> {
    let mut output = hosted_items();
    output.extend([program(), program_call()]);
    let (content, finish, rendered) = json_roundtrip(output.clone())?;
    ensure!(
        comparable(&rendered) == comparable(&json!(output)),
        "{rendered}"
    );
    // A paused program awaits the client's answer to the call it made.
    ensure!(finish == Some(FinishReason::ToolCalls));
    ensure!(content.iter().any(|part| matches!(part,
        Content::ToolCall { name, provider_executed: true, .. } if name == "programmatic_tool_calling")));
    for kind in [
        "web_search",
        "file_search",
        "image_generation",
        "code_interpreter",
    ] {
        ensure!(content.iter().any(|part| matches!(part,
            Content::ToolCall { name, provider_executed: true, .. } if name == kind)));
    }

    let finished = vec![program(), program_output(), phased_cited_message()];
    let (_, finish, rendered) = json_roundtrip(finished.clone())?;
    ensure!(
        comparable(&rendered) == comparable(&json!(finished)),
        "{rendered}"
    );
    ensure!(finish == Some(FinishReason::Stop));
    Ok(())
}

#[test]
fn native_items_roundtrip_streaming() -> Result<()> {
    let mut output = hosted_items();
    output.extend([program(), program_output(), cited_message()]);
    let (parts, values) = stream_roundtrip(&output)?;
    let natives: Vec<Value> = output
        .iter()
        .filter(|item| item["type"] != "message")
        .cloned()
        .collect();
    ensure!(done_items(&values) == natives, "{values:?}");
    ensure!(
        comparable(&terminal(&values)?) == comparable(&json!(output)),
        "{}",
        terminal(&values)?
    );
    ensure!(
        !parts
            .iter()
            .any(|part| matches!(part, StreamPart::ToolCallDelta { .. }))
    );
    let annotation = values
        .iter()
        .find(|event| event["type"] == "response.output_text.annotation.added")
        .ok_or_else(|| anyhow!("annotation was not re-emitted"))?;
    ensure!(annotation["annotation"] == cited_message()["content"][0]["annotations"][0]);

    for item in [computer_call(), apply_patch_call()] {
        let (parts, values) = stream_roundtrip(std::slice::from_ref(&item))?;
        ensure!(parts.iter().any(|part| matches!(part,
            StreamPart::ToolCallDelta { id, .. } if id == item["call_id"].as_str().unwrap_or_default())));
        ensure!(parts.iter().any(|part| matches!(
            part,
            StreamPart::ResponseCompleted {
                finish_reason: Some(FinishReason::ToolCalls),
                ..
            }
        )));
        ensure!(done_items(&values) == vec![item.clone()], "{values:?}");
        ensure!(terminal(&values)? == json!([item]));
    }
    Ok(())
}

#[test]
fn request_input_items_are_admitted_and_replayed_natively() -> Result<()> {
    let input = vec![
        json!({"type":"message","role":"user","content":"go"}),
        computer_call(),
        computer_output(),
        apply_patch_call(),
        apply_patch_output(),
        program(),
        program_call(),
        program_call_output(),
        program_output(),
    ];
    let mut expected = input.clone();
    // Client items replay without their provider item id, like `function_call`.
    for item in &mut expected {
        if matches!(
            item["type"].as_str(),
            Some("computer_call" | "apply_patch_call" | "function_call")
        ) && let Some(fields) = item.as_object_mut()
        {
            fields.remove("id");
            fields.remove("status");
        }
    }
    let mut hosted = hosted_items();
    let parsed = ResponsesAdapter.parse_request(json!({"model":"fixture","input":input}))?;
    let wire = ResponsesAdapter.render_request(&parsed)?;
    let rendered = wire["input"].as_array().cloned().unwrap_or_default();
    ensure!(rendered.len() == expected.len(), "{rendered:?}");
    for (rendered, expected) in rendered.iter().zip(&expected).skip(1) {
        for (key, value) in expected.as_object().into_iter().flatten() {
            if key == "status" {
                continue;
            }
            ensure!(
                rendered.get(key) == Some(value),
                "{key}: {rendered} != {expected}"
            );
        }
    }
    hosted.insert(0, json!({"type":"message","role":"user","content":"go"}));
    let parsed = ResponsesAdapter.parse_request(json!({"model":"fixture","input":hosted}))?;
    let wire = ResponsesAdapter.render_request(&parsed)?;
    ensure!(wire["input"].as_array().map(|items| &items[1..]) == Some(&hosted_items()[..]));
    Ok(())
}

#[test]
fn malformed_native_items_are_refused_at_ingress() -> Result<()> {
    for malformed in [
        json!({"type":"computer_call","id":"cu_1","actions":[]}),
        json!({"type":"apply_patch_call_output","call_id":"","status":"completed"}),
        json!({"type":"program","id":"","call_id":"call_program","code":"1"}),
        json!({"type":"web_search_call","status":"completed"}),
    ] {
        let result = ResponsesAdapter.parse_request(json!({"model":"fixture","input":[malformed]}));
        ensure!(result.is_err(), "malformed item was admitted");
    }
    let parsed =
        ResponsesAdapter.parse_request(json!({"model":"fixture","input":[computer_call()]}))?;
    let mut edited = parsed.clone();
    for message in &mut edited.messages {
        for content in &mut message.content {
            if let Content::ToolCall { arguments, .. } = content {
                *arguments = "{\"command\":\"ls\"}".into();
            }
        }
    }
    ensure!(ResponsesAdapter.render_request(&edited).is_err());
    Ok(())
}

#[test]
fn native_items_and_program_callers_exclude_foreign_targets() -> Result<()> {
    let mut histories = vec![
        vec![computer_call(), computer_output()],
        vec![apply_patch_call(), apply_patch_output()],
        vec![program_call(), program_call_output()],
        vec![program(), program_output()],
    ];
    histories.extend(hosted_items().into_iter().map(|item| vec![item]));
    for protocol in [ApiProtocol::ChatCompletions, ApiProtocol::Messages] {
        let codec = outbound_adapter_for(&protocol).ok_or_else(|| anyhow!("missing codec"))?;
        for history in &histories {
            let mut input = vec![json!({"type":"message","role":"user","content":"go"})];
            input.extend(history.iter().cloned());
            let prompt =
                ResponsesAdapter.parse_request(json!({"model":"fixture","input":input}))?;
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
        // Response and stream encoders refuse the native items too.
        let result = ResponsesAdapter.parse_response(response(vec![computer_call()]))?;
        let inbound = inbound_adapter_for(&protocol).ok_or_else(|| anyhow!("missing codec"))?;
        let prompt = inbound.parse_request(match protocol {
            ApiProtocol::Messages => {
                json!({"model":"fixture","max_tokens":16,"messages":[{"role":"user","content":"go"}]})
            }
            _ => json!({"model":"fixture","messages":[{"role":"user","content":"go"}]}),
        })?;
        ensure!(
            inbound
                .render_response(&result, &prompt, "gateway")
                .is_err()
        );
        let (parts, _) = stream_roundtrip(&hosted_items())?;
        let mut encoder = inbound.stream_encoder("gateway", "fixture");
        ensure!(parts.iter().any(|part| encoder.encode(part).is_err()));
    }
    Ok(())
}
