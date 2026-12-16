//! Deterministic Chat contract tests, not live DeepSeek acceptance tests.

#![cfg(feature = "conversion")]

use anyhow::{Result, ensure};
use bitrouter_ai::conversion::admission::{ReportAdmission, chat_target_admission};
use bitrouter_ai::conversion::conversion_report::{ConversionLocation, ConversionReason};
use bitrouter_ai::conversion::protocol::{
    InboundAdapter, OutboundAdapter, SseEvent, chat_completions::ChatCompletionsAdapter,
    outbound_adapter_for,
};
use bitrouter_ai::types::{ApiProtocol, Content, FinishReason, StreamPart};
use serde_json::{Value, json};

fn prefix_request() -> Value {
    json!({
        "model":"fixture",
        "messages":[
            {"role":"user","content":"Return JSON"},
            {"role":"assistant","content":"{\"answer\":","prefix":true}
        ],
        "stop":["END","```"],
        "temperature":0.25,
        "max_tokens":128,
        "response_format":{"type":"json_object"}
    })
}

#[test]
fn explicit_prefix_roundtrip_preserves_content_stop_and_params() -> Result<()> {
    for stream in [false, true] {
        let mut body = prefix_request();
        body["stream"] = stream.into();
        let prompt = ChatCompletionsAdapter.parse_request(body.clone())?;
        let rendered = ChatCompletionsAdapter.render_request(&prompt)?;
        for key in [
            "messages",
            "stop",
            "temperature",
            "max_tokens",
            "response_format",
            "stream",
        ] {
            ensure!(rendered[key] == body[key], "changed {key}");
        }
    }
    Ok(())
}

#[test]
fn explicit_false_survives_native_system_and_user_messages() -> Result<()> {
    let body = json!({
        "model":"fixture",
        "messages":[
            {"role":"system","content":"keep this turn","prefix":false},
            {"role":"user","content":"ordinary question","prefix":false}
        ]
    });
    let prompt = ChatCompletionsAdapter.parse_request(body.clone())?;
    let rendered = ChatCompletionsAdapter.render_request(&prompt)?;
    ensure!(rendered["messages"] == body["messages"]);
    Ok(())
}

#[test]
fn native_chat_preserves_interleaved_system_and_developer_instruction_order() -> Result<()> {
    for messages in [
        json!([
            {"role":"developer","content":"developer rule"},
            {"role":"user","content":"question"},
            {"role":"system","content":"updated rule"}
        ]),
        json!([
            {"role":"system","content":"leading rule"},
            {"role":"developer","content":"developer rule"},
            {"role":"system","content":"updated rule"},
            {"role":"user","content":"question"},
            {"role":"system","content":"last rule"}
        ]),
        json!([
            {"role":"system","content":"leading rule","prefix":false},
            {"role":"system","content":"second rule"},
            {"role":"developer","content":"developer rule"},
            {"role":"user","content":"question"}
        ]),
        json!([
            {"role":"system","content":[{"type":"image_url","image_url":{"url":"https://example.invalid/system.png"}}]},
            {"role":"user","content":"question"},
            {"role":"system","content":"updated text rule"}
        ]),
    ] {
        let prompt = ChatCompletionsAdapter.parse_request(json!({
            "model":"fixture","messages":messages
        }))?;
        // System images require the selected DeepSeek Chat representation;
        // do not broaden the generic OpenAI Chat media contract for this case.
        let compatibility = bitrouter_ai::types::ChatCompletionsCompatibility {
            file_format: bitrouter_ai::types::ChatFileFormat::DeepseekFlat,
            ..Default::default()
        };
        let rendered =
            ChatCompletionsAdapter.render_request_with_compatibility(&prompt, &compatibility)?;
        ensure!(rendered["messages"] == messages);
        let reparsed = ChatCompletionsAdapter.parse_request(rendered)?;
        ensure!(reparsed == prompt);
    }
    Ok(())
}

#[test]
fn native_chat_tool_turn_retains_explicit_false_prefix() -> Result<()> {
    let messages = json!([
        {"role":"user","content":"look up the answer"},
        {"role":"assistant","content":"","tool_calls":[
            {"id":"lookup-1","type":"function","function":{"name":"lookup","arguments":"{}"}}
        ]},
        {"role":"tool","tool_call_id":"lookup-1","content":"answer","prefix":false}
    ]);
    let prompt = ChatCompletionsAdapter.parse_request(json!({
        "model":"fixture","messages":messages
    }))?;
    let rendered = ChatCompletionsAdapter.render_request(&prompt)?;
    ensure!(rendered["messages"] == messages);
    for file_format in [
        bitrouter_ai::types::ChatFileFormat::OpenaiNested,
        bitrouter_ai::types::ChatFileFormat::DeepseekFlat,
    ] {
        let compatibility = bitrouter_ai::types::ChatCompletionsCompatibility {
            file_format,
            ..Default::default()
        };
        let rendered =
            ChatCompletionsAdapter.render_request_with_compatibility(&prompt, &compatibility)?;
        ensure!(rendered["messages"] == messages);
    }
    for role in ["tool", "system", "developer"] {
        ensure!(ChatCompletionsAdapter.parse_request(json!({
            "model":"fixture",
            "messages":[{"role":role,"content":"invalid prefix","tool_call_id":"lookup-1","prefix":true}]
        })).is_err());
    }
    Ok(())
}

#[test]
fn prefix_stop_string_and_empty_prefix_have_value_preserving_native_representation() -> Result<()> {
    let mut body = prefix_request();
    body["messages"][1]["content"] = "".into();
    body["stop"] = "END".into();
    let prompt = ChatCompletionsAdapter.parse_request(body)?;
    let rendered = ChatCompletionsAdapter.render_request(&prompt)?;
    ensure!(rendered["messages"][1]["content"] == "");
    ensure!(rendered["messages"][1]["prefix"] == true);
    ensure!(rendered["stop"] == json!(["END"]));
    Ok(())
}

#[test]
fn target_prefix_admission_requires_positive_declaration_and_rechecks_mutated_history() -> Result<()>
{
    let mut prompt = ChatCompletionsAdapter.parse_request(prefix_request())?;
    let mut compatibility = bitrouter_ai::types::ChatCompletionsCompatibility::default();
    let report = chat_target_admission(&prompt, &compatibility);
    ensure!(report.issues.iter().any(|issue| issue.reason
        == ConversionReason::PrefixCompletionUnsupported
        && issue.location == ConversionLocation::MessagePrefix { message: 1 }));
    compatibility.supports_prefix_completion = true;
    chat_target_admission(&prompt, &compatibility).require_admitted()?;
    prompt.messages.push(bitrouter_ai::types::Message::text(
        bitrouter_ai::types::Role::User,
        "later",
    ));
    ensure!(ChatCompletionsAdapter.render_request(&prompt).is_err());
    ensure!(
        chat_target_admission(&prompt, &compatibility)
            .issues
            .iter()
            .any(|issue| issue.reason == ConversionReason::PrefixCompletionInvalidPosition)
    );
    Ok(())
}

#[test]
fn malformed_prefix_requests_are_rejected() {
    for messages in [
        json!([{"role":"user","content":"x","prefix":true}]),
        json!([{"role":"system","content":"x","prefix":true}]),
        json!([{"role":"assistant","content":"x","prefix":true},{"role":"user","content":"next"}]),
        json!([{"role":"assistant","content":"x","prefix":"true"}]),
        json!([{"role":"assistant","content":"x","prefix":1}]),
    ] {
        let body = json!({"model":"fixture","messages":messages});
        assert!(ChatCompletionsAdapter.parse_request(body).is_err());
    }
}

#[test]
fn prefix_never_implicitly_added_or_approximated_on_foreign_wires() -> Result<()> {
    let mut body = prefix_request();
    for prefix in [None, Some(false)] {
        if let Some(value) = prefix {
            body["messages"][1]["prefix"] = value.into();
        } else if let Some(message) = body["messages"][1].as_object_mut() {
            message.remove("prefix");
        }
        let prompt = ChatCompletionsAdapter.parse_request(body.clone())?;
        let wire = ChatCompletionsAdapter.render_request(&prompt)?;
        ensure!(wire["messages"][1].get("prefix") == body["messages"][1].get("prefix"));
    }
    let prompt = ChatCompletionsAdapter.parse_request(prefix_request())?;
    for protocol in [ApiProtocol::Messages, ApiProtocol::Responses] {
        if let Some(adapter) = outbound_adapter_for(&protocol) {
            ensure!(adapter.render_request(&prompt).is_err());
            ensure!(
                adapter
                    .admission(&prompt)
                    .issues
                    .iter()
                    .any(|issue| issue.reason == ConversionReason::PrefixCompletionUnsupported)
            );
        }
    }
    Ok(())
}

#[test]
fn thinking_toggle_ultra_alias_and_strict_flags_survive_native_chat() -> Result<()> {
    for toggle in ["enabled", "disabled"] {
        let body = json!({
            "model":"fixture","messages":[{"role":"user","content":"Return JSON"}],
            "thinking":{"type":toggle},"reasoning_effort":"ultra",
            "response_format":{"type":"json_object"},
            "tools":[{"type":"function","function":{"name":"lookup","strict":true,
                "parameters":{"type":"object","properties":{},"additionalProperties":false}}}]
        });
        let prompt = ChatCompletionsAdapter.parse_request(body)?;
        let rendered = ChatCompletionsAdapter.render_request(&prompt)?;
        ensure!(rendered["thinking"] == json!({"type":toggle}));
        ensure!(rendered["reasoning_effort"] == "max");
        ensure!(rendered["response_format"] == json!({"type":"json_object"}));
        ensure!(rendered["tools"][0]["function"]["strict"] == true);
    }
    Ok(())
}

#[test]
fn thinking_controls_are_typed_and_not_dropped_on_foreign_wires() -> Result<()> {
    for thinking in [
        json!({"type":"auto"}),
        json!(true),
        json!({"type":"enabled","unknown":1}),
    ] {
        ensure!(
            ChatCompletionsAdapter
                .parse_request(json!({
                    "model":"fixture","messages":[],"thinking":thinking
                }))
                .is_err()
        );
    }
    let prompt = ChatCompletionsAdapter.parse_request(json!({
        "model":"fixture","messages":[{"role":"user","content":"x"}],
        "thinking":{"type":"disabled"}
    }))?;
    for protocol in [ApiProtocol::Messages, ApiProtocol::Responses] {
        if let Some(adapter) = outbound_adapter_for(&protocol) {
            ensure!(adapter.render_request(&prompt).is_err());
        }
    }
    Ok(())
}

#[test]
fn native_multiround_thinking_tools_replay_all_turns_without_prefix() -> Result<()> {
    let body = json!({
        "model":"fixture","thinking":{"type":"enabled"},"reasoning_effort":"high",
        "messages":[
            {"role":"user","content":"first"},
            {"role":"assistant","content":"checking","reasoning_content":"round one",
             "tool_calls":[{"id":"c1","type":"function","function":{"name":"lookup","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"c1","content":"one"},
            {"role":"assistant","content":"done","reasoning_content":"first conclusion"},
            {"role":"user","content":"second"},
            {"role":"assistant","content":"","reasoning_content":"round two",
             "tool_calls":[{"id":"c2","type":"function","function":{"name":"lookup","arguments":"{}"}}]},
            {"role":"tool","tool_call_id":"c2","content":"two"}
        ],
        "tools":[{"type":"function","function":{"name":"lookup","parameters":{"type":"object"},"strict":false}}]
    });
    let prompt = ChatCompletionsAdapter.parse_request(body.clone())?;
    let rendered = ChatCompletionsAdapter.render_request(&prompt)?;
    ensure!(rendered["messages"] == body["messages"]);
    ensure!(rendered["tools"][0]["function"]["strict"] == false);
    ensure!(rendered["messages"].as_array().is_some_and(|messages| {
        messages
            .iter()
            .all(|message| message.get("prefix").is_none())
    }));
    Ok(())
}

#[test]
fn native_completion_and_stream_return_only_suffix_and_keep_blank_json() -> Result<()> {
    let prompt = ChatCompletionsAdapter.parse_request(prefix_request())?;
    for text in ["42}", "   "] {
        let result = ChatCompletionsAdapter.parse_response(json!({
            "id":"fixture","choices":[{"message":{"role":"assistant","content":text},"finish_reason":"stop"}]
        }))?;
        ensure!(result.finish_reason == Some(FinishReason::Stop));
        ensure!(
            matches!(&result.content[..], [Content::Text { text: actual, .. }] if actual == text)
        );
        let response = ChatCompletionsAdapter.render_response(&result, &prompt, "fixture")?;
        ensure!(response["choices"][0]["message"]["content"] == text);

        let mut decoder = ChatCompletionsAdapter.stream_decoder();
        let parts = decoder.decode(&SseEvent {
            event: None,
            data: json!({"id":"fixture","choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}).to_string(),
        })?;
        ensure!(parts.iter().any(
            |part| matches!(part, StreamPart::TextDelta { text: actual, .. } if actual == text)
        ));
        decoder.decode(&SseEvent {
            event: None,
            data: json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}).to_string(),
        })?;
        decoder.decode(&SseEvent {
            event: None,
            data: "[DONE]".into(),
        })?;
        decoder.finish()?;
    }
    Ok(())
}
