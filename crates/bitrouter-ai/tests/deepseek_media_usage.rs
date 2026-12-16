//! Deterministic wire tests; no provider calls or image downloading.

#![cfg(feature = "conversion")]

use anyhow::{Context, Result, ensure};
use bitrouter_ai::conversion::protocol::{
    InboundAdapter, OutboundAdapter, SseEvent,
    chat_completions::{ChatCompletionsAdapter, parse_usage},
    messages::MessagesAdapter,
    responses::ResponsesAdapter,
};
use bitrouter_ai::types::{
    ChatCompletionsCompatibility, ChatFileFormat, Content, Role, StreamPart,
};
use serde_json::{Value, json};

fn compatibility() -> ChatCompletionsCompatibility {
    ChatCompletionsCompatibility {
        file_format: ChatFileFormat::DeepseekFlat,
        ..Default::default()
    }
}

fn chat(role: &str, part: Value) -> Value {
    json!({"model":"fixture","messages":[{"role":role,"content":[part]}]})
}

#[test]
fn chat_flat_and_nested_files_select_target_native_grammar() -> Result<()> {
    for file in [
        json!({"file_id":"file-api-one"}),
        json!({"file_data":"data:image/png;base64,YQ==","filename":"image.png"}),
        json!({"file_data":"data:application/pdf;base64,YQ==","filename":"document.pdf"}),
    ] {
        for nested in [false, true] {
            let part = if nested {
                json!({"type":"file","file":file})
            } else {
                let mut part = file.clone();
                part["type"] = "file".into();
                part
            };
            let prompt = ChatCompletionsAdapter.parse_request(chat("user", part))?;
            let native = ChatCompletionsAdapter
                .render_request_with_compatibility(&prompt, &compatibility())?;
            let part = &native["messages"][0]["content"][0];
            ensure!(part["type"] == "file" && part.get("file").is_none());
            for (name, value) in file.as_object().context("file object")? {
                ensure!(part[name] == *value);
            }
        }
    }
    let prompt = ChatCompletionsAdapter.parse_request(chat(
        "user",
        json!({"type":"file","file_id":"file-api-one"}),
    ))?;
    let standard = ChatCompletionsAdapter.render_request(&prompt)?;
    ensure!(standard["messages"][0]["content"][0]["file"]["file_id"] == "file-api-one");
    Ok(())
}

#[test]
fn multimodal_system_is_visible_and_ordered_not_flattened() -> Result<()> {
    let request = json!({"model":"fixture","messages":[
        {"role":"system","content":"first"},
        {"role":"developer","content":[
            {"type":"text","text":"look"},
            {"type":"image_url","image_url":{"url":"https://example.invalid/image.png","detail":"original"}}
        ]},
        {"role":"system","content":"last"},
        {"role":"user","content":"question"}
    ]});
    let prompt = ChatCompletionsAdapter.parse_request(request)?;
    ensure!(prompt.system.is_none() && prompt.messages.len() == 4);
    ensure!(prompt.messages[1].role == Role::Developer);
    ensure!(
        matches!(&prompt.messages[1].content[1], Content::File {media_type,..} if media_type.starts_with("image/"))
    );
    let native =
        ChatCompletionsAdapter.render_request_with_compatibility(&prompt, &compatibility())?;
    ensure!(native["messages"][0]["content"] == "first");
    ensure!(native["messages"][1]["content"][1]["image_url"]["detail"] == "original");
    ensure!(native["messages"][2]["content"] == "last");
    // Native developer spelling is semantic and remains visible to the target.
    ensure!(native["messages"][1]["role"] == "developer");
    ensure!(ChatCompletionsAdapter.render_request(&prompt).is_err());
    Ok(())
}

#[test]
fn opaque_system_file_references_require_explicit_target_grammar() -> Result<()> {
    for role in ["system", "developer"] {
        let prompt = ChatCompletionsAdapter
            .parse_request(chat(role, json!({"type":"file","file_id":"file-api-one"})))?;
        ensure!(prompt.system.is_none());
        ensure!(
            matches!(&prompt.messages[0].content[0],Content::File{media_type,..} if media_type=="application/octet-stream")
        );
        ensure!(ChatCompletionsAdapter.render_request(&prompt).is_err());
        ensure!(ResponsesAdapter.render_request(&prompt).is_err());
        let native =
            ChatCompletionsAdapter.render_request_with_compatibility(&prompt, &compatibility())?;
        ensure!(native["messages"][0]["content"][0]["file_id"] == "file-api-one");
    }
    Ok(())
}

#[test]
fn url_inline_and_tool_image_detail_survive_chat_and_responses() -> Result<()> {
    for url in [
        "https://example.invalid/a.png",
        "data:image/png;base64,YQ==",
    ] {
        for detail in ["auto", "low", "high", "original"] {
            let request = json!({"model":"fixture","messages":[{"role":"tool","tool_call_id":"c",
                "content":[{"type":"image_url","image_url":{"url":url,"detail":detail}}]}]});
            let prompt = ChatCompletionsAdapter.parse_request(request)?;
            ensure!(
                bitrouter_ai::conversion::protocol::responses::ContinuationSeed::new(
                    &prompt.messages,
                    None
                )
                .is_none(),
                "multimodal history is not qualified for causal replay authority"
            );
            let chat = ChatCompletionsAdapter
                .render_request_with_compatibility(&prompt, &compatibility())?;
            ensure!(chat["messages"][0]["content"][0]["image_url"]["url"] == url);
            ensure!(chat["messages"][0]["content"][0]["image_url"]["detail"] == detail);
            let responses = ResponsesAdapter.render_request(&prompt)?;
            ensure!(responses["input"][0]["output"][0]["image_url"] == url);
            ensure!(responses["input"][0]["output"][0]["detail"] == detail);
            let round = ResponsesAdapter.parse_request(responses)?;
            let back = ChatCompletionsAdapter
                .render_request_with_compatibility(&round, &compatibility())?;
            ensure!(back["messages"][0]["content"][0]["image_url"]["detail"] == detail);
            ensure!(
                MessagesAdapter.render_request(&prompt).is_err(),
                "detail may not silently disappear"
            );
        }
    }
    Ok(())
}

#[test]
fn responses_image_roles_and_both_tool_output_kinds() -> Result<()> {
    for role in ["user", "system", "developer"] {
        let request = json!({"model":"fixture","input":[{"role":role,"content":[
            {"type":"input_image","image_url":"https://example.invalid/a.png","detail":"low"}
        ]}]});
        let prompt = ResponsesAdapter.parse_request(request)?;
        let rendered = ResponsesAdapter.render_request(&prompt)?;
        ensure!(rendered["input"][0]["content"][0]["detail"] == "low");
    }
    for kind in ["function_call_output", "custom_tool_call_output"] {
        for part in [
            json!({"type":"input_image","image_url":"data:image/png;base64,YQ==","detail":"high"}),
            json!({"type":"input_image","file_id":"file-api-one"}),
        ] {
            let prompt = ResponsesAdapter.parse_request(
                json!({"model":"fixture","input":[{"type":kind,"call_id":"c","output":[part]}]}),
            )?;
            let rendered = ResponsesAdapter.render_request(&prompt)?;
            ensure!(rendered["input"][0]["output"][0] == part);
        }
    }
    Ok(())
}

#[test]
fn messages_all_image_sources_in_user_and_tool_result() -> Result<()> {
    for source in [
        json!({"type":"base64","media_type":"image/png","data":"YQ=="}),
        json!({"type":"url","url":"https://example.invalid/a.png"}),
        json!({"type":"file","file_id":"file-api-one"}),
    ] {
        for tool in [false, true] {
            let image = json!({"type":"image","source":source});
            let content = if tool {
                json!([{"type":"tool_result","tool_use_id":"c","content":[image]}])
            } else {
                json!([image])
            };
            let prompt=MessagesAdapter.parse_request(json!({"model":"fixture","max_tokens":16,"messages":[{"role":"user","content":content}]}))?;
            let rendered = MessagesAdapter.render_request(&prompt)?;
            let actual = if tool {
                &rendered["messages"][0]["content"][0]["content"][0]["source"]
            } else {
                &rendered["messages"][0]["content"][0]["source"]
            };
            ensure!(*actual == source);
        }
    }
    Ok(())
}

#[test]
fn conflicting_malformed_and_assistant_images_are_rejected() {
    for part in [
        json!({"type":"file","file_id":"a","file":{"file_id":"a"}}),
        json!({"type":"file","file_id":"a","file_data":"data:image/png;base64,YQ=="}),
        json!({"type":"file","file":{"file_id":"a","file_data":null}}),
        json!({"type":"file","file_id":""}),
        json!({"type":"file","file_data":"https://example.invalid/a.png"}),
        json!({"type":"file","file_data":"data:image/png;base64,YQ==","filename":7}),
        json!({"type":"image_url","image_url":{"url":"file:///a.png"}}),
        json!({"type":"image_url","image_url":{"url":"https://example.invalid/a.png","detail":"invalid"}}),
    ] {
        ensure_rejected(ChatCompletionsAdapter.parse_request(chat("user", part)));
    }
    ensure_rejected(ChatCompletionsAdapter.parse_request(chat(
        "assistant",
        json!({"type":"image_url","image_url":{"url":"https://example.invalid/a.png"}}),
    )));
    for part in [
        json!({"type":"input_image","image_url":"https://example.invalid/a.png","file_id":"a"}),
        json!({"type":"input_image","image_url":null,"file_id":"a"}),
        json!({"type":"input_image"}),
        json!({"type":"input_image","file_id":4}),
    ] {
        ensure_rejected(
            ResponsesAdapter.parse_request(
                json!({"model":"fixture","input":[{"role":"user","content":[part]}]}),
            ),
        );
    }
    for source in [
        json!({"type":"url","url":"https://example.invalid/a.png","file_id":"a"}),
        json!({"type":"base64","data":"YQ=="}),
        json!({"type":"file","file_id":""}),
    ] {
        ensure_rejected(MessagesAdapter.parse_request(json!({"model":"fixture","max_tokens":16,"messages":[{"role":"user","content":[{"type":"image","source":source}]}]})));
    }
}

fn ensure_rejected<T>(result: bitrouter_ai::conversion::error::Result<T>) {
    assert!(
        result.is_err(),
        "ambiguous media must not silently select a payload"
    );
}

#[test]
fn deepseek_cache_aliases_are_presence_aware_and_never_writes() -> Result<()> {
    for read in [0, 8] {
        let raw = json!({"prompt_tokens":10,"completion_tokens":4,"total_tokens":14,
            "prompt_cache_hit_tokens":read,"prompt_cache_miss_tokens":10-read,
            "prompt_tokens_details":{"cached_tokens":read},
            "unrelated_secret":"must-not-reach-client"});
        let usage = parse_usage(&raw).context("usage")?;
        ensure!(usage.cache_read_tokens == read && usage.cache_write_tokens == 0);
        ensure!(usage.raw.as_deref() == Some(&raw));
        let buckets = usage
            .normalized_buckets()
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        ensure!(buckets.uncached_input_tokens == 10 - read);
        let result=ChatCompletionsAdapter.parse_response(json!({"id":"r","choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":raw}))?;
        let prompt = ChatCompletionsAdapter
            .parse_request(chat("user", json!({"type":"text","text":"hi"})))?;
        let rendered = ChatCompletionsAdapter.render_response(&result, &prompt, "r")?;
        ensure!(rendered["usage"]["prompt_cache_hit_tokens"] == read);
        ensure!(rendered["usage"]["prompt_cache_miss_tokens"] == 10 - read);
        ensure!(rendered["usage"].get("unrelated_secret").is_none());
        ensure!(rendered["usage"]["prompt_tokens_details"]["cached_tokens"] == read);
    }
    let absent =
        bitrouter_ai::conversion::protocol::usage::chat_input(&json!({"prompt_tokens":10}))
            .context("input")?;
    ensure!(absent.cache_read.is_none() && absent.cache_miss.is_none());
    let split = parse_usage(
        &json!({"prompt_cache_hit_tokens":3,"prompt_cache_miss_tokens":7,"completion_tokens":2}),
    )
    .context("split")?;
    ensure!(split.prompt_tokens == 10 && split.cache_read_tokens == 3);
    Ok(())
}

#[test]
fn contradictory_or_unsafe_usage_is_not_meterable() {
    for raw in [
        json!({"prompt_tokens":10,"prompt_cache_hit_tokens":3,"prompt_tokens_details":{"cached_tokens":4}}),
        json!({"prompt_tokens":10,"prompt_cache_hit_tokens":3,"prompt_cache_miss_tokens":8}),
        json!({"prompt_tokens":10,"prompt_cache_hit_tokens":null}),
        json!({"prompt_tokens":10,"prompt_cache_miss_tokens":-1}),
        json!({"prompt_tokens":10,"prompt_cache_hit_tokens":1.5}),
        json!({"prompt_tokens":9007199254740992_u64}),
        json!({"prompt_tokens":9007199254740991_u64,"completion_tokens":1}),
        json!({"prompt_tokens":10,"completion_tokens":2,"total_tokens":13}),
    ] {
        assert!(
            parse_usage(&raw).is_none(),
            "invalid provider counters must not enter metering: {raw}"
        );
    }
}

#[test]
fn invalid_final_usage_cannot_reuse_an_earlier_snapshot_or_success_terminal() -> Result<()> {
    for invalid_usage in [
        json!({"prompt_tokens":10,"completion_tokens":4,"prompt_cache_hit_tokens":8,"prompt_cache_miss_tokens":3}),
        json!({"prompt_tokens":10,"completion_tokens":4,"prompt_cache_hit_tokens":8,"prompt_tokens_details":{"cached_tokens":7}}),
        json!({"prompt_tokens":10,"completion_tokens":4,"total_tokens":15}),
        json!({"prompt_tokens":10,"completion_tokens":4,"prompt_cache_hit_tokens":null}),
        json!({"prompt_tokens":10,"completion_tokens":4,"prompt_cache_miss_tokens":9007199254740992_u64}),
        json!({"prompt_tokens":10,"completion_tokens":4,"completion_tokens_details":{"reasoning_tokens":5}}),
        json!({"completion_tokens":4,"completion_tokens_details":{"reasoning_tokens":"invalid"}}),
    ] {
        for final_choices in [
            json!([]),
            json!([{"delta":{"content":"must not be emitted"}}]),
            json!([{"delta":{"content":"must not be emitted"},"finish_reason":"stop"}]),
        ] {
            let mut decoder = ChatCompletionsAdapter.stream_decoder();
            let valid = json!({"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{
                "prompt_tokens":10,"completion_tokens":1,"prompt_cache_hit_tokens":8,"prompt_cache_miss_tokens":2
            }});
            let parts = decoder.decode(&SseEvent {
                event: None,
                data: valid.to_string(),
            })?;
            ensure!(
                parts
                    .iter()
                    .any(|part| matches!(part, StreamPart::Usage { .. }))
            );
            ensure!(decoder.pending_terminal().is_some());
            let failure = decoder.decode(&SseEvent {
                event: None,
                data: json!({"choices":final_choices,"usage":invalid_usage}).to_string(),
            });
            ensure!(matches!(
                failure,
                Err(bitrouter_ai::conversion::error::ModelError::InvalidUsage { .. })
            ));
            ensure!(decoder.pending_terminal().is_none());
            ensure!(decoder.finish()?.is_empty());
            ensure!(
                decoder
                    .decode(&SseEvent {
                        event: None,
                        data: "[DONE]".into()
                    })?
                    .is_empty()
            );
            ensure!(
                decoder
                    .decode(&SseEvent {
                        event: None,
                        data: valid.to_string()
                    })
                    .is_err()
            );
        }
        let response = json!({"id":"r","choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":invalid_usage});
        ensure!(matches!(
            ChatCompletionsAdapter.parse_response(response),
            Err(bitrouter_ai::conversion::error::ModelError::InvalidUsage { .. })
        ));
    }
    Ok(())
}

#[test]
fn absent_null_and_legitimate_partial_usage_still_allow_a_successful_terminal() -> Result<()> {
    for usage in [
        None,
        Some(Value::Null),
        Some(json!({})),
        Some(json!({"completion_tokens":1})),
        Some(json!({"prompt_tokens":10})),
        Some(json!({"prompt_tokens":10,"total_tokens":14})),
        Some(json!({"prompt_tokens":10,"completion_tokens_details":{"reasoning_tokens":2}})),
    ] {
        let mut response = json!({"id":"r","choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]});
        let mut chunk = json!({"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]});
        if let Some(usage) = usage {
            response["usage"] = usage.clone();
            chunk["usage"] = usage;
        }
        ensure!(
            ChatCompletionsAdapter
                .parse_response(response)?
                .usage
                .is_none()
        );
        let mut decoder = ChatCompletionsAdapter.stream_decoder();
        let parts = decoder.decode(&SseEvent {
            event: None,
            data: chunk.to_string(),
        })?;
        ensure!(
            parts
                .iter()
                .any(|part| matches!(part,StreamPart::TextDelta{text} if text=="ok"))
        );
        ensure!(decoder.pending_terminal().is_some());
        ensure!(
            decoder
                .finish()?
                .iter()
                .any(|part| matches!(part, StreamPart::Finish { .. }))
        );
    }
    Ok(())
}

#[test]
fn explicit_zero_output_is_usage_not_an_absent_counter() -> Result<()> {
    let response = json!({"id":"r","choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":10,"completion_tokens":0,"prompt_cache_hit_tokens":0,"prompt_cache_miss_tokens":10}});
    let usage = ChatCompletionsAdapter
        .parse_response(response)?
        .usage
        .context("explicit zero usage")?;
    ensure!(usage.completion_tokens == 0 && usage.cache_read_tokens == 0);
    Ok(())
}

#[test]
fn content_bearing_chunks_emit_valid_usage_snapshots() -> Result<()> {
    let mut decoder = ChatCompletionsAdapter.stream_decoder();
    let parts = decoder.decode(&SseEvent{event:None,data:json!({
        "choices":[{"delta":{"content":"ok"}}],
        "usage":{"prompt_tokens":10,"completion_tokens":1,"prompt_cache_hit_tokens":8,"prompt_cache_miss_tokens":2}
    }).to_string()})?;
    ensure!(
        parts
            .iter()
            .any(|part| matches!(part,StreamPart::TextDelta{text} if text=="ok"))
    );
    ensure!(parts.iter().any(|part|matches!(part,StreamPart::Usage{usage} if usage.prompt_tokens==10 && usage.completion_tokens==1 && usage.cache_read_tokens==8)));
    Ok(())
}

#[test]
fn streamed_cache_usage_is_snapshot_not_sum_and_emits_native_fields() -> Result<()> {
    let mut decoder = ChatCompletionsAdapter.stream_decoder();
    let mut encoder = ChatCompletionsAdapter.stream_encoder("r", "fixture");
    let mut last = None;
    for output in [1, 4, 4] {
        let raw = json!({"prompt_tokens":10,"completion_tokens":output,"prompt_cache_hit_tokens":8,"prompt_cache_miss_tokens":2});
        let parts = decoder.decode(&SseEvent {
            event: None,
            data: json!({"choices":[],"usage":raw}).to_string(),
        })?;
        for part in parts {
            if let StreamPart::Usage { usage } = &part {
                ensure!(usage.cache_read_tokens == 8 && usage.cache_write_tokens == 0);
                last = Some(usage.clone());
            }
            encoder.encode(&part)?;
        }
    }
    let usage = last.context("usage snapshot")?;
    ensure!(usage.completion_tokens == 4);
    let frames = encoder.encode(&StreamPart::Finish {
        reason: bitrouter_ai::types::FinishReason::Stop,
    })?;
    let encoded = frames
        .iter()
        .map(|frame| frame.to_wire())
        .collect::<std::result::Result<String, _>>()?;
    ensure!(
        encoded.contains("prompt_cache_hit_tokens") && encoded.contains("prompt_cache_miss_tokens")
    );
    Ok(())
}
