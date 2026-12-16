#![cfg(feature = "conversion")]

use anyhow::{Result, ensure};
use bitrouter_ai::conversion::{
    error::ModelError,
    protocol::{
        InboundAdapter, OutboundAdapter, SseEvent, chat_completions::ChatCompletionsAdapter,
        messages::MessagesAdapter, responses::ResponsesAdapter,
    },
};
use bitrouter_ai::types::StreamPart;
use serde_json::{Value, json};

fn event(kind: Option<&str>, value: Value) -> SseEvent {
    SseEvent {
        event: kind.map(str::to_owned),
        data: value.to_string(),
    }
}
fn invalid<T>(result: bitrouter_ai::conversion::error::Result<T>) -> bool {
    matches!(result, Err(ModelError::InvalidUsage { .. }))
}
fn chat(usage: Value) -> SseEvent {
    event(None, json!({"choices":[],"usage":usage}))
}

#[test]
fn cumulative_chat_regressions_and_stale_partial_finals_invalidate_success() -> Result<()> {
    for final_usage in [
        json!({"prompt_tokens":10,"completion_tokens":4}),
        json!({"completion_tokens":4}),
        json!({"prompt_tokens":10}),
        json!({"prompt_tokens":10,"completion_tokens":6}),
    ] {
        let mut decoder = ChatCompletionsAdapter.stream_decoder();
        decoder.decode(&chat(json!({"prompt_tokens":10,"completion_tokens":5,"prompt_cache_hit_tokens":8,"prompt_cache_miss_tokens":2})))?;
        let result = decoder.decode(&event(
            None,
            json!({"choices":[{"delta":{},"finish_reason":"stop"}],"usage":final_usage}),
        ));
        if result.is_ok() {
            let parts = decoder.finish()?;
            ensure!(
                parts
                    .iter()
                    .any(|part| matches!(part, StreamPart::UsageUnavailable)),
                "partial final must not qualify old counters"
            );
            ensure!(parts.iter().any(|part| part.is_terminal()));
        } else {
            ensure!(invalid(result));
        }
        ensure!(decoder.pending_terminal().is_none());
    }
    Ok(())
}

#[test]
fn partial_chat_can_be_completed_but_cannot_decrease_observed_counters() -> Result<()> {
    let mut decoder = ChatCompletionsAdapter.stream_decoder();
    decoder.decode(&chat(json!({"prompt_tokens":10})))?;
    let parts = decoder.decode(&chat(json!({"prompt_tokens":10,"completion_tokens":0})))?;
    ensure!(
        parts
            .iter()
            .any(|part| matches!(part,StreamPart::Usage{usage} if usage.completion_tokens==0))
    );
    decoder.decode(&chat(json!({"completion_tokens":5})))?;
    ensure!(invalid(
        decoder.decode(&chat(json!({"completion_tokens":4})))
    ));
    Ok(())
}

#[test]
fn responses_and_messages_reject_invalid_not_absent_json_usage() -> Result<()> {
    for adapter in [&ResponsesAdapter as &dyn OutboundAdapter, &MessagesAdapter] {
        for usage in [
            json!({"input_tokens":10,"output_tokens":5,"total_tokens":14}),
            json!({"input_tokens":9007199254740992_u64,"output_tokens":5}),
            json!({"input_tokens":10,"output_tokens":-1}),
            json!({"input_tokens":10,"output_tokens":"5"}),
        ] {
            // Messages has no total_tokens field; its recognized bounds still apply.
            if adapter.protocol() == bitrouter_ai::types::ApiProtocol::Messages
                && usage.get("total_tokens").is_some()
            {
                continue;
            }
            let body = json!({"id":"r","status":"completed","output":[],"content":[],"stop_reason":"end_turn","usage":usage});
            ensure!(invalid(adapter.parse_response(body)));
        }
        for usage in [Value::Null, json!({}), json!({"output_tokens":5})] {
            let body = json!({"id":"r","status":"completed","output":[],"content":[],"stop_reason":"end_turn","usage":usage});
            ensure!(adapter.parse_response(body)?.usage.is_none());
        }
    }
    let input = MessagesAdapter.parse_request(
        json!({"model":"m","max_tokens":10,"messages":[{"role":"user","content":"hi"}]}),
    )?;
    let output =
        MessagesAdapter.parse_response(json!({"id":"r","content":[],"stop_reason":"end_turn"}))?;
    ensure!(matches!(
        MessagesAdapter.render_response(&output, &input, "r"),
        Err(ModelError::InvalidResponse { .. })
    ));
    Ok(())
}

#[test]
fn responses_terminal_usage_is_checked_after_identity() -> Result<()> {
    let mut decoder = ResponsesAdapter.stream_decoder();
    decoder.decode(&event(
        Some("response.created"),
        json!({"type":"response.created","response":{"id":"r","status":"in_progress"}}),
    ))?;
    ensure!(invalid(decoder.decode(&event(
        Some("response.completed"),
        json!({
            "type":"response.completed","response":{"id":"r","status":"completed","output":[],
                "usage":{"input_tokens":10,"output_tokens":5,"total_tokens":14}}
        })
    ))));
    ensure!(decoder.pending_terminal().is_none());
    Ok(())
}

fn start(usage: Value) -> SseEvent {
    event(
        Some("message_start"),
        json!({"type":"message_start","message":{"id":"m","role":"assistant","content":[],"usage":usage}}),
    )
}
fn delta(usage: Value) -> SseEvent {
    event(
        Some("message_delta"),
        json!({"type":"message_delta","delta":{},"usage":usage}),
    )
}

#[test]
fn messages_partial_nullable_snapshots_merge_without_doubling_cache_basis() -> Result<()> {
    let mut decoder = MessagesAdapter.stream_decoder();
    decoder.decode(&start(json!({"input_tokens":2,"cache_read_input_tokens":8,"cache_creation_input_tokens":0,"output_tokens":0})))?;
    for output in [3, 5, 5] {
        let parts = decoder.decode(&delta(
            json!({"input_tokens":null,"cache_read_input_tokens":null,"output_tokens":output}),
        ))?;
        ensure!(parts.iter().any(|part|matches!(part,StreamPart::Usage{usage} if usage.prompt_tokens==10 && usage.completion_tokens==output && usage.cache_read_tokens==8)));
    }
    ensure!(invalid(decoder.decode(&delta(json!({"output_tokens":4})))));
    ensure!(invalid(decoder.finish()));
    Ok(())
}

#[test]
fn messages_invalid_start_or_delta_cannot_become_default_zero_usage() -> Result<()> {
    for usage in [
        json!({"input_tokens":9007199254740992_u64,"output_tokens":0}),
        json!({"input_tokens":10,"output_tokens":"bad"}),
        json!({"input_tokens":9007199254740991_u64,"cache_read_input_tokens":1,"output_tokens":0}),
    ] {
        let mut decoder = MessagesAdapter.stream_decoder();
        ensure!(invalid(decoder.decode(&start(usage))));
        ensure!(invalid(decoder.finish()));
    }
    let mut decoder = MessagesAdapter.stream_decoder();
    ensure!(
        !decoder
            .decode(&start(Value::Null))?
            .iter()
            .any(|part| matches!(part, StreamPart::Usage { .. }))
    );
    ensure!(
        !decoder
            .decode(&delta(json!({"output_tokens":5})))?
            .iter()
            .any(|part| matches!(part, StreamPart::Usage { .. }))
    );
    Ok(())
}

#[test]
fn unrelated_complete_body_projection_errors_retain_checked_usage_on_all_wires() -> Result<()> {
    for (protocol, usage) in [
        (
            bitrouter_ai::types::ApiProtocol::ChatCompletions,
            json!({"prompt_tokens":10,"completion_tokens":5,"prompt_cache_hit_tokens":8,"prompt_cache_miss_tokens":2}),
        ),
        (
            bitrouter_ai::types::ApiProtocol::Responses,
            json!({"input_tokens":10,"output_tokens":5,"input_tokens_details":{"cached_tokens":8}}),
        ),
        (
            bitrouter_ai::types::ApiProtocol::Messages,
            json!({"input_tokens":2,"output_tokens":5,"cache_read_input_tokens":8,"cache_creation_input_tokens":0}),
        ),
    ] {
        let raw = json!({"id":"r","status":"completed","usage":usage}).to_string();
        let error =
            bitrouter_ai::conversion::response::parse_successful_body(&protocol, &raw, |_| {
                Err(ModelError::InvalidRequest {
                    message: "unrepresentable content".into(),
                })
            });
        ensure!(
            matches!(error,Err(ModelError::InvalidResponse{usage:Some(usage),..})
            if usage.prompt_tokens==10 && usage.completion_tokens==5 && usage.cache_read_tokens==8)
        );
    }
    Ok(())
}

#[test]
fn responses_terminal_content_error_retains_only_independently_checked_usage() -> Result<()> {
    let mut decoder = ResponsesAdapter.stream_decoder();
    decoder.decode(&event(
        Some("response.created"),
        json!({"type":"response.created","response":{"id":"r","status":"in_progress"}}),
    ))?;
    decoder.decode(&event(
        Some("response.output_item.added"),
        json!({
            "type":"response.output_item.added","output_index":0,
            "item":{"type":"function_call","id":"item","call_id":"c","name":"f","arguments":""}
        }),
    ))?;
    let error = decoder.decode(&event(
        Some("response.completed"),
        json!({
            "type":"response.completed","response":{"id":"r","status":"completed","output":[],
                "usage":{"input_tokens":10,"output_tokens":5}}
        }),
    ));
    ensure!(
        matches!(error,Err(ModelError::InvalidResponse{usage:Some(usage),..}) if usage.prompt_tokens==10 && usage.completion_tokens==5)
    );
    Ok(())
}

#[test]
fn messages_final_absence_is_unknown_but_explicit_zero_is_a_valid_count() -> Result<()> {
    for interim in [None, Some(2)] {
        for final_usage in [
            None,
            Some(Value::Null),
            Some(json!({"output_tokens":null})),
            Some(json!({"input_tokens":2})),
        ] {
            let mut decoder = MessagesAdapter.stream_decoder();
            decoder.decode(&start(json!({"input_tokens":2,"cache_read_input_tokens":8,"cache_creation_input_tokens":0,"output_tokens":0})))?;
            if let Some(output) = interim {
                decoder.decode(&delta(json!({"output_tokens":output})))?;
            }
            let mut terminal = json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}});
            if let Some(usage) = final_usage {
                terminal["usage"] = usage;
            }
            let mut parts = decoder.decode(&event(Some("message_delta"), terminal))?;
            parts.extend(
                decoder.decode(&event(Some("message_stop"), json!({"type":"message_stop"})))?,
            );
            parts.extend(decoder.finish()?);
            ensure!(
                parts
                    .iter()
                    .any(|part| matches!(part, StreamPart::UsageUnavailable))
            );
            ensure!(parts.iter().any(StreamPart::is_terminal));
            ensure!(
                !parts
                    .iter()
                    .any(|part| matches!(part, StreamPart::Usage { .. }))
            );
        }
    }
    let mut decoder = MessagesAdapter.stream_decoder();
    decoder.decode(&start(json!({"input_tokens":2,"cache_read_input_tokens":8,"cache_creation_input_tokens":0,"output_tokens":0})))?;
    let parts=decoder.decode(&event(Some("message_delta"),json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":0}})))?;
    ensure!(parts.iter().any(|part|matches!(part,StreamPart::Usage{usage} if usage.prompt_tokens==10 && usage.completion_tokens==0)));
    ensure!(
        !parts
            .iter()
            .any(|part| matches!(part, StreamPart::UsageUnavailable))
    );
    Ok(())
}

#[test]
fn chat_final_usage_accepts_tail_snapshot_and_ignores_null_keepalive() -> Result<()> {
    for tail in [false, true] {
        let mut decoder = ChatCompletionsAdapter.stream_decoder();
        decoder.decode(&chat(json!({"prompt_tokens":10,"completion_tokens":2})))?;
        decoder.decode(&event(
            None,
            json!({"choices":[{"delta":{},"finish_reason":"stop"}],
            "usage":if tail{Value::Null}else{json!({"prompt_tokens":10,"completion_tokens":5})}}),
        ))?;
        if tail {
            decoder.decode(&chat(json!({"prompt_tokens":10,"completion_tokens":5})))?;
        }
        decoder.decode(&chat(Value::Null))?;
        let parts = decoder.decode(&SseEvent {
            event: None,
            data: "[DONE]".into(),
        })?;
        ensure!(
            !parts
                .iter()
                .any(|part| matches!(part, StreamPart::UsageUnavailable))
        );
    }
    let mut decoder = ChatCompletionsAdapter.stream_decoder();
    decoder.decode(&event(
        None,
        json!({"choices":[{"delta":{},"finish_reason":"stop"}],"usage":null}),
    ))?;
    ensure!(
        !decoder
            .finish()?
            .iter()
            .any(|part| matches!(part, StreamPart::UsageUnavailable)),
        "never-reported usage preserves estimator policy"
    );
    Ok(())
}

#[test]
fn responses_terminal_partial_or_missing_counts_do_not_reuse_earlier_reports() -> Result<()> {
    for (initial, terminal, unavailable) in [
        (
            json!({"input_tokens":10,"output_tokens":2}),
            Value::Null,
            true,
        ),
        (Value::Null, json!({"input_tokens":10}), true),
        (Value::Null, Value::Null, false),
    ] {
        let mut decoder = ResponsesAdapter.stream_decoder();
        decoder.decode(&event(Some("response.created"),json!({"type":"response.created","response":{"id":"r","status":"in_progress","usage":initial}})))?;
        let parts=decoder.decode(&event(Some("response.completed"),json!({"type":"response.completed","response":{"id":"r","status":"completed","output":[],"usage":terminal}})))?;
        ensure!(
            parts
                .iter()
                .any(|part| matches!(part, StreamPart::UsageUnavailable))
                == unavailable
        );
        ensure!(decoder.finish()?.iter().any(StreamPart::is_terminal));
    }
    Ok(())
}

#[test]
fn explicit_total_and_miss_determine_read_without_inventing_original_hit() -> Result<()> {
    for miss in [0, 2, 10] {
        let raw = json!({"prompt_tokens":10,"completion_tokens":5,"prompt_cache_miss_tokens":miss});
        let usage = bitrouter_ai::conversion::protocol::chat_completions::parse_usage(&raw)
            .ok_or_else(|| anyhow::anyhow!("qualified complement"))?;
        ensure!(usage.cache_read_tokens == 10 - miss && usage.cache_write_tokens == 0);
        ensure!(
            usage
                .raw
                .as_deref()
                .and_then(|raw| raw.get("prompt_cache_hit_tokens"))
                .is_none()
        );
        let result=ChatCompletionsAdapter.parse_response(json!({"id":"r","choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":raw}))?;
        let prompt = ChatCompletionsAdapter
            .parse_request(json!({"model":"m","messages":[{"role":"user","content":"hi"}]}))?;
        let rendered = ChatCompletionsAdapter.render_response(&result, &prompt, "r")?;
        ensure!(rendered["usage"]["prompt_tokens_details"]["cached_tokens"] == 10 - miss);
        ensure!(rendered["usage"].get("prompt_cache_hit_tokens").is_none());
        ensure!(rendered["usage"]["prompt_cache_miss_tokens"] == miss);
    }
    for raw in [
        json!({"prompt_tokens":10,"completion_tokens":5,"prompt_cache_miss_tokens":11}),
        json!({"prompt_tokens":10,"completion_tokens":5,"prompt_cache_miss_tokens":2,"prompt_cache_hit_tokens":7}),
        json!({"prompt_tokens":10,"completion_tokens":5,"prompt_cache_miss_tokens":2,"prompt_tokens_details":{"cached_tokens":9}}),
    ] {
        ensure!(bitrouter_ai::conversion::protocol::chat_completions::parse_usage(&raw).is_none());
    }
    ensure!(
        bitrouter_ai::conversion::protocol::usage::chat_input(
            &json!({"prompt_cache_miss_tokens":0})
        )
        .is_some_and(|counters| counters.input.is_none() && counters.cache_read.is_none())
    );
    Ok(())
}

#[test]
fn native_encoders_do_not_resurrect_usage_after_unavailability() -> Result<()> {
    let usage = bitrouter_ai::types::Usage {
        prompt_tokens: 17,
        completion_tokens: 29,
        origin: bitrouter_ai::types::UsageOrigin::ProviderReported,
        ..Default::default()
    };
    for (messages, adapter) in [
        (false, &ChatCompletionsAdapter as &dyn InboundAdapter),
        (true, &MessagesAdapter),
        (false, &ResponsesAdapter),
    ] {
        let mut encoder = adapter.stream_encoder("r", "m");
        encoder.encode(&StreamPart::Usage {
            usage: usage.clone(),
        })?;
        encoder.encode(&StreamPart::UsageUnavailable)?;
        encoder.encode(&StreamPart::Usage {
            usage: usage.clone(),
        })?;
        let encoded = encoder.encode(&StreamPart::ResponseCompleted {
            id: "r".into(),
            source_protocol: bitrouter_ai::types::ApiProtocol::Responses,
            status: "completed".into(),
            incomplete_details: None,
            usage: Some(usage.clone()),
            finish_reason: None,
            response_output_commitment: None,
        });
        let frames = if messages {
            ensure!(matches!(encoded, Err(ModelError::InvalidResponse { .. })));
            let error_frames = encoder.encode_error("final usage unavailable");
            let wire = error_frames
                .iter()
                .map(|frame| frame.to_wire())
                .collect::<std::result::Result<String, _>>()?;
            ensure!(
                wire.contains("\"type\":\"error\"") && !wire.contains("message_stop"),
                "stock Messages clients must not merge initial zero into successful final usage"
            );
            error_frames
        } else {
            encoded?
        };
        let wire = frames
            .iter()
            .map(|frame| frame.to_wire())
            .collect::<std::result::Result<String, _>>()?;
        for field in [
            "\"prompt_tokens\":17",
            "\"input_tokens\":17",
            "\"completion_tokens\":29",
            "\"output_tokens\":29",
        ] {
            ensure!(
                !wire.contains(field),
                "old provider units were rendered after unavailable final usage"
            );
        }
        ensure!(
            !wire.contains("usage_unavailable"),
            "internal availability is not a provider event"
        );
    }
    Ok(())
}

#[test]
fn chat_native_errors_do_not_bypass_counter_validation() -> Result<()> {
    for reported in [
        json!({"prompt_tokens":10,"completion_tokens":4}),
        json!({"prompt_tokens":10,"completion_tokens":5,"prompt_cache_hit_tokens":8,"prompt_cache_miss_tokens":3}),
    ] {
        let mut decoder = ChatCompletionsAdapter.stream_decoder();
        decoder.decode(&chat(json!({"prompt_tokens":10,"completion_tokens":5})))?;
        ensure!(invalid(decoder.decode(&event(
            Some("error"),
            json!({
                "error":{"message":"fixture failure"},"usage":reported
            })
        ))));
        ensure!(decoder.pending_terminal().is_none());
    }
    let mut decoder = ChatCompletionsAdapter.stream_decoder();
    decoder.decode(&chat(json!({"prompt_tokens":10,"completion_tokens":5})))?;
    ensure!(matches!(decoder.decode(&event(Some("error"),json!({
        "error":{"message":"fixture failure"},"usage":{"prompt_tokens":10,"completion_tokens":5}
    }))),Err(ModelError::Provider{..})));
    ensure!(decoder.finish()?.is_empty());
    Ok(())
}

#[test]
fn chat_pending_totals_constrain_later_primary_snapshots() -> Result<()> {
    for pending in [
        json!({"total_tokens":999}),
        json!({"prompt_tokens":10,"completion_tokens":5}),
    ] {
        let mut decoder = ChatCompletionsAdapter.stream_decoder();
        decoder.decode(&chat(pending))?;
        ensure!(invalid(decoder.decode(&chat(
            json!({"prompt_tokens":10,"completion_tokens":4})
        ))));
    }
    let mut decoder = ChatCompletionsAdapter.stream_decoder();
    for raw in [
        json!({"total_tokens":12}),
        json!({"prompt_tokens":10,"completion_tokens":3}),
        json!({"total_tokens":14}),
        json!({"prompt_tokens":10,"completion_tokens":4}),
    ] {
        decoder.decode(&chat(raw))?;
    }
    Ok(())
}

#[test]
fn decreasing_explicit_total_cannot_heal_before_primaries_arrive() -> Result<()> {
    let mut decoder = ChatCompletionsAdapter.stream_decoder();
    decoder.decode(&chat(json!({"total_tokens":999})))?;
    ensure!(invalid(decoder.decode(&chat(json!({"total_tokens":998})))));
    let recovery = decoder.decode(&event(
        None,
        json!({"choices":[{"delta":{},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":1000,"completion_tokens":0,"total_tokens":1000}}),
    ));
    ensure!(recovery.is_err());
    ensure!(decoder.finish()?.is_empty() && decoder.pending_terminal().is_none());
    Ok(())
}

#[test]
fn public_usage_helpers_do_not_turn_partial_failure_into_output_zero() -> Result<()> {
    for (parse, input, output) in [
        (
            bitrouter_ai::conversion::protocol::chat_completions::parse_usage
                as fn(&Value) -> Option<bitrouter_ai::types::Usage>,
            "prompt_tokens",
            "completion_tokens",
        ),
        (
            bitrouter_ai::conversion::protocol::responses::parse_usage
                as fn(&Value) -> Option<bitrouter_ai::types::Usage>,
            "input_tokens",
            "output_tokens",
        ),
    ] {
        for raw in [json!({input:10}), json!({input:10,output:null})] {
            ensure!(parse(&raw).is_none());
        }
        ensure!(
            parse(&json!({input:10,output:0})).is_some_and(|usage| usage.completion_tokens == 0)
        );
        ensure!(
            parse(&json!({input:10,output:5})).is_some_and(|usage| usage.completion_tokens == 5)
        );
    }
    Ok(())
}

#[test]
fn cache_partition_bounds_use_current_facts_not_an_omitted_old_miss() -> Result<()> {
    let mut decoder = ChatCompletionsAdapter.stream_decoder();
    decoder.decode(&chat(json!({"prompt_tokens":10,"completion_tokens":1,"prompt_cache_hit_tokens":8,"prompt_cache_miss_tokens":2})))?;
    let parts = decoder.decode(&event(
        None,
        json!({"choices":[{"delta":{},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":12,"completion_tokens":2,"prompt_cache_hit_tokens":8}}),
    ))?;
    ensure!(
        parts
            .iter()
            .any(|part| matches!(part,StreamPart::Usage{usage}
        if usage.prompt_tokens==12 && usage.completion_tokens==2 && usage.cache_read_tokens==8
        && usage.raw.as_deref().is_some_and(|raw|raw.get("prompt_cache_miss_tokens").is_none())))
    );
    let end = decoder.decode(&SseEvent {
        event: None,
        data: "[DONE]".into(),
    })?;
    ensure!(
        end.iter().any(StreamPart::is_terminal)
            && !end
                .iter()
                .any(|part| matches!(part, StreamPart::UsageUnavailable))
    );
    let mut decoder = ChatCompletionsAdapter.stream_decoder();
    decoder.decode(&chat(json!({"prompt_tokens":10,"completion_tokens":1,"prompt_cache_hit_tokens":2,"prompt_cache_miss_tokens":8})))?;
    ensure!(invalid(decoder.decode(&chat(
        json!({"prompt_tokens":10,"completion_tokens":2,"prompt_cache_hit_tokens":8})
    ))));
    Ok(())
}

#[test]
fn chat_post_done_data_is_unqualified_even_if_its_counters_are_valid() -> Result<()> {
    for raw in [
        json!({"prompt_tokens":1000,"completion_tokens":500}),
        json!({"prompt_tokens":10,"total_tokens":1,"prompt_cache_miss_tokens":2}),
    ] {
        let mut decoder = ChatCompletionsAdapter.stream_decoder();
        decoder.decode(&event(
            None,
            json!({"choices":[{"delta":{},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":10,"completion_tokens":5}}),
        ))?;
        decoder.decode(&SseEvent {
            event: None,
            data: "[DONE]".into(),
        })?;
        ensure!(
            decoder
                .decode(&SseEvent {
                    event: None,
                    data: String::new()
                })?
                .is_empty()
        );
        ensure!(matches!(
            decoder.decode(&chat(raw)),
            Err(ModelError::InvalidResponse { usage: None, .. })
        ));
        ensure!(decoder.finish()?.is_empty());
    }
    Ok(())
}

#[test]
fn same_frame_checker_covers_partial_total_cache_and_reasoning_relationships() -> Result<()> {
    for raw in [
        json!({"prompt_tokens":10,"total_tokens":1,"prompt_cache_miss_tokens":2}),
        json!({"prompt_tokens":10,"completion_tokens":5,"completion_tokens_details":{"reasoning_tokens":6}}),
        json!({"prompt_tokens":10,"prompt_tokens_details":{"cache_write_tokens":11}}),
    ] {
        ensure!(!bitrouter_ai::conversion::protocol::usage::chat_snapshot_consistent(&raw));
        ensure!(invalid(ChatCompletionsAdapter.parse_response(json!({"id":"r","choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":raw}))));
    }
    Ok(())
}
