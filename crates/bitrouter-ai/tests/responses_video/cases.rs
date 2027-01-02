use super::{items, request};
use anyhow::{Context, Result, ensure};
use bitrouter_ai::conversion::protocol::{
    InboundAdapter, OutboundAdapter, SseEvent, StreamDecoder,
    chat_completions::ChatCompletionsAdapter,
    messages::MessagesAdapter,
    responses::{ResponsesAdapter, StreamingAssistantTurnCommitment, assistant_turn_commitment},
};
use bitrouter_ai::conversion::stream::SseFrame;
use bitrouter_ai::protocol::responses::video::{
    ResponsesVideoContent, ResponsesVideoReplay, VideoReadResult, VideoStreamStage,
};
use bitrouter_ai::types::{ApiProtocol, Message, Role, StreamPart};
use serde_json::{Value, json};

fn response(output: Vec<Value>) -> Value {
    json!({"id":"response-video","model":"fixture","object":"response","status":"completed",
        "store":true,"output":output,"usage":{"input_tokens":1200,"output_tokens":10,"total_tokens":1210,
            "input_tokens_details":{"cached_tokens":100,"cache_write_tokens":200}}})
}

fn answer() -> Value {
    json!({"type":"message","id":"answer","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":"A rally.","annotations":[]}]})
}

fn event(kind: &str, index: usize, item: Value) -> Value {
    json!({"type":kind,"output_index":index,"item":item})
}

fn decode(decoder: &mut dyn StreamDecoder, value: Value) -> Result<Vec<StreamPart>> {
    Ok(decoder.decode(&SseEvent {
        event: value["type"].as_str().map(str::to_owned),
        data: value.to_string(),
    })?)
}

fn overlap_events() -> Vec<Value> {
    let output = items();
    let mut events = Vec::new();
    for (index, item) in output.iter().enumerate() {
        let mut partial = item.clone();
        if let Some(fields) = partial.as_object_mut() {
            fields.retain(|key, _| matches!(key.as_str(), "type" | "id" | "call_id" | "status"));
            if fields.contains_key("status") {
                fields.insert("status".into(), "in_progress".into());
            }
        }
        events.push(event("response.output_item.added", index, partial));
    }
    events.push(event(
        "response.output_item.added",
        4,
        json!({
            "type":"message","id":"answer","role":"assistant","status":"in_progress","content":[]
        }),
    ));
    events.push(json!({"type":"response.output_text.delta","output_index":4,"item_id":"answer","delta":"A "}));
    for index in [3, 1, 2, 0] {
        events.push(event(
            "response.output_item.done",
            index,
            output[index].clone(),
        ));
    }
    events.push(json!({"type":"response.output_text.delta","output_index":4,"item_id":"answer","delta":"rally."}));
    events.push(event("response.output_item.done", 4, answer()));
    let mut output = output;
    output.push(answer());
    events.push(json!({"type":"response.completed","response":response(output)}));
    events
}

pub(super) fn parts(events: Vec<Value>) -> Result<Vec<StreamPart>> {
    let mut decoder = ResponsesAdapter.stream_decoder();
    let mut parts = Vec::new();
    for value in events {
        parts.extend(decode(decoder.as_mut(), value)?);
    }
    parts.extend(decoder.finish()?);
    Ok(parts)
}

pub(super) fn encode(parts: &[StreamPart]) -> Result<Vec<SseFrame>> {
    let mut encoder = ResponsesAdapter.stream_encoder("request", "fixture");
    let mut frames = Vec::new();
    for part in parts {
        frames.extend(encoder.encode(part)?);
    }
    frames.extend(encoder.finish()?);
    Ok(frames)
}

pub(super) fn terminal(frames: &[SseFrame]) -> Result<Value> {
    frames
        .iter()
        .find_map(|frame| match frame {
            SseFrame::Event {
                event: Some(event),
                data,
            } if event == "response.completed" => serde_json::from_str::<Value>(data)
                .ok()
                .map(|value| value["response"].clone()),
            _ => None,
        })
        .context("missing successful terminal")
}

#[test]
fn video_and_timing_extensions_refuse_mixed_output_on_json_and_sse() -> Result<()> {
    let video = items()[0].clone();
    let clock = json!({"type":"clock_call","id":"clock","call_id":"clock-call"});
    for reverse in [false, true] {
        let mut output = vec![video.clone(), clock.clone()];
        if reverse {
            output.reverse();
        }
        ensure!(
            ResponsesAdapter
                .parse_response(response(output.clone()))
                .is_err(),
            "JSON admitted mixed native families"
        );
        let mut events = Vec::new();
        for (index, item) in output.iter().enumerate() {
            events.push(event("response.output_item.added", index, item.clone()));
            events.push(event("response.output_item.done", index, item.clone()));
        }
        events.push(json!({"type":"response.completed","response":response(output)}));
        ensure!(
            parts(events).is_err(),
            "SSE decoder admitted mixed families"
        );
        let mut canonical = vec![
            StreamPart::ResponsesVideo {
                output_index: u64::from(reverse),
                stage: VideoStreamStage::Done,
                video: Box::new(serde_json::from_value(video.clone())?),
            },
            StreamPart::ResponsesItem {
                item: clock.clone(),
            },
        ];
        if reverse {
            canonical.reverse();
        }
        canonical.push(StreamPart::Finish {
            reason: bitrouter_ai::types::FinishReason::Stop,
        });
        ensure!(
            encode(&canonical).is_err(),
            "SSE encoder admitted mixed native families"
        );
    }
    Ok(())
}

#[test]
fn video_rejects_persistent_and_timing_history_but_retains_incomplete_details() -> Result<()> {
    let mut persistent = request();
    persistent["reasoning"] = json!({"experimental":{"persistent":{"deadline":"24h"}}});
    ensure!(ResponsesAdapter.parse_request(persistent).is_err());
    let mut history = request();
    history["input"]
        .as_array_mut()
        .context("input array")?
        .push(json!({"type":"current_time_reminder","current_time":"2026-12-15T00:00:00Z"}));
    ensure!(ResponsesAdapter.parse_request(history).is_err());

    let mut source = response(items());
    source["status"] = json!("incomplete");
    source["incomplete_details"] =
        json!({"reason":"reasoning_deadline_exceeded","additional":null});
    let result = ResponsesAdapter.parse_response(source.clone())?;
    let prompt = ResponsesAdapter.parse_request(request())?;
    let rendered = ResponsesAdapter.render_response(&result, &prompt, "request")?;
    ensure!(rendered["incomplete_details"] == source["incomplete_details"]);
    Ok(())
}

#[test]
fn malformed_modes_sources_positions_and_lifecycle_are_refused() -> Result<()> {
    for source in [
        json!({"type":"input_video_reference","execution":"server","file_id":""}),
        json!({"type":"input_video_reference","execution":"server","file_id":"x"}),
        json!({"type":"input_video_reference","execution":"server","file_id":format!("file{}", "x".repeat(61))}),
        json!({"type":"input_video_reference","execution":"server","file_id":"file-video","video_id":null}),
        json!({"type":"input_video_reference","execution":"client","video_id":"local"}),
        json!({"type":"input_video_reference","file_id":"file-video"}),
        json!({"type":"input_video_reference","execution":null,"file_id":"file-video"}),
        json!({"type":"input_video_reference","execution":"server","file_id":null}),
        json!({"type":"input_video_reference","execution":"server","file_id":"file-video","url":"https://example.invalid/video"}),
    ] {
        let mut body = request();
        body["input"][0]["content"][0] = source;
        ensure!(ResponsesAdapter.parse_request(body).is_err());
    }
    for role in ["assistant", "system", "developer", "tool"] {
        let mut body = request();
        body["input"][0]["role"] = role.into();
        ensure!(ResponsesAdapter.parse_request(body).is_err());
    }
    for tools in [
        json!([]),
        json!([{"type":"video_read"}]),
        json!([{"type":"video_read","execution":"client"}]),
        json!([{"type":"video_read","execution":null}]),
        json!([{"type":"video_read","execution":"server","parameters":{}}]),
        json!([{"type":"video_read","execution":"server"},{"type":"video_read","execution":"server"}]),
        json!([{"type":"video_read","execution":"server"},{"type":"function","name":"decode","parameters":{}}]),
    ] {
        let mut body = request();
        body["tools"] = tools;
        ensure!(ResponsesAdapter.parse_request(body).is_err());
    }
    for (key, value) in [
        ("background", json!(true)),
        ("context_management", json!([])),
        ("conversation", json!("conversation")),
        ("multi_agent", json!({"enabled":true})),
    ] {
        let mut body = request();
        body[key] = value;
        ensure!(ResponsesAdapter.parse_request(body).is_err());
    }
    let mut prompt = ResponsesAdapter.parse_request(request())?;
    prompt
        .params
        .supplemental_extra
        .insert("background".into(), true.into());
    ensure!(ResponsesAdapter.render_request(&prompt).is_err());
    let mut body = request();
    body["input"][0]["content"][0]["file_id"] = format!("file{}", "x".repeat(60)).into();
    ResponsesAdapter.parse_request(body)?;
    Ok(())
}

#[test]
fn observation_and_replay_have_distinct_contracts() -> Result<()> {
    let expected = items();
    let result = ResponsesAdapter.parse_response(response(expected.clone()))?;
    let mut prompt = ResponsesAdapter.parse_request(request())?;
    prompt.messages.push(Message {
        role: Role::Assistant,
        content: result.content.clone(),
        prefix: None,
    });
    let replay = ResponsesAdapter.render_request(&prompt)?;
    ensure!(replay["input"][3]["execution"] == "server");
    ensure!(expected[2].get("execution").is_none());
    ensure!(
        ResponsesAdapter.render_response(&result, &prompt, "request")?["output"][2]
            .get("execution")
            .is_none()
    );
    ensure!(serde_json::from_value::<ResponsesVideoReplay>(expected[2].clone()).is_err());
    ResponsesAdapter.parse_request(replay)?;
    for output in [
        None,
        Some(Value::Null),
        Some(json!({"frames":[{"timestamp_seconds":1.0}]})),
    ] {
        let mut source = expected.clone();
        if let Some(output) = output {
            source[3]["output"] = output;
        } else if let Some(fields) = source[3].as_object_mut() {
            fields.remove("output");
        }
        let result = ResponsesAdapter.parse_response(response(source))?;
        let mut prompt = ResponsesAdapter.parse_request(request())?;
        prompt.messages.push(Message {
            role: Role::Assistant,
            content: result.content,
            prefix: None,
        });
        ensure!(ResponsesAdapter.render_request(&prompt).is_err());
    }
    Ok(())
}

#[test]
fn hosted_replay_preserves_diagnostics_optional_ids_and_available_tracks() -> Result<()> {
    for output in [
        json!("Video interval unavailable."),
        json!({
            "audio":{"start_seconds":1.125,"audio_url":"data:audio/pcm;base64,AAAA"}
        }),
    ] {
        let mut history = items();
        history[2]["execution"] = "server".into();
        history[3]["output"] = output;
        history[3]["id"] = Value::Null;
        let mut body = request();
        body["input"]
            .as_array_mut()
            .context("input")?
            .extend(history.clone());
        let prompt = ResponsesAdapter.parse_request(body)?;
        ensure!(ResponsesAdapter.render_request(&prompt)?["input"][4] == history[3]);
    }
    let mut history = items();
    history[2]["execution"] = "server".into();
    history[1]["output"] = json!("Metadata unavailable.");
    if let Some(fields) = history[1].as_object_mut() {
        fields.remove("id");
    }
    let mut body = request();
    body["input"]
        .as_array_mut()
        .context("input")?
        .extend(history);
    let prompt = ResponsesAdapter.parse_request(body)?;
    ensure!(
        ResponsesAdapter.render_request(&prompt)?["input"][2]
            .get("id")
            .is_none()
    );
    Ok(())
}

#[test]
fn replay_refuses_unpaired_stale_ranges_and_unusable_media() -> Result<()> {
    for (index, key, value) in [
        (0, "file_id", json!("file-other")),
        (1, "call_id", json!("other")),
        (2, "end_seconds", json!(1.0)),
        (2, "compression", json!(1.01)),
        (2, "modalities", json!(["audio", "audio"])),
        (3, "status", json!("incomplete")),
        (
            3,
            "output",
            json!({"frames":[{"timestamp_seconds":3.0,"image_url":"data:image/png;base64,AAAA"}]}),
        ),
        (
            3,
            "output",
            json!({"audio":{"start_seconds":1.0,"audio_url":"data:audio/wav;base64,AAAA"}}),
        ),
        (
            3,
            "output",
            json!({"frames":[{"timestamp_seconds":1.0,"image_url":"https://example.invalid/frame.png"}]}),
        ),
    ] {
        let mut history = items();
        history[2]["execution"] = "server".into();
        history[index][key] = value;
        let mut body = request();
        body["input"]
            .as_array_mut()
            .context("input")?
            .extend(history);
        ensure!(ResponsesAdapter.parse_request(body).is_err());
    }
    let mut body = request();
    body["input"]
        .as_array_mut()
        .context("input")?
        .push(items()[0].clone());
    ensure!(ResponsesAdapter.parse_request(body).is_err());
    Ok(())
}

#[test]
fn metadata_never_acquires_status_and_missing_details_stay_missing() -> Result<()> {
    for index in [0, 1] {
        let mut source = items();
        source[index]["status"] = "completed".into();
        ensure!(ResponsesAdapter.parse_response(response(source)).is_err());
    }
    let mut source = items();
    if let Some(fields) = source[0].as_object_mut() {
        fields.remove("file_id");
    }
    for key in [
        "start_seconds",
        "end_seconds",
        "modalities",
        "frames",
        "compression",
        "file_id",
    ] {
        if let Some(fields) = source[2].as_object_mut() {
            fields.remove(key);
        }
    }
    source[2]["execution"] = Value::Null;
    let result = ResponsesAdapter.parse_response(response(source.clone()))?;
    let prompt = ResponsesAdapter.parse_request(request())?;
    ensure!(
        ResponsesAdapter.render_response(&result, &prompt, "request")?["output"] == json!(source)
    );
    Ok(())
}

#[test]
fn overlapping_video_keeps_order_and_commitment_parity() -> Result<()> {
    let parts = parts(overlap_events())?;
    let frames = encode(&parts)?;
    let wire = terminal(&frames)?;
    ensure!(wire["output"].as_array().context("output")?.len() == 5);
    for (index, item) in items().iter().enumerate() {
        ensure!(wire["output"][index] == *item);
    }
    ensure!(wire["output"][4]["content"][0]["text"] == "A rally.");
    let mut source = items();
    source.push(answer());
    let result = ResponsesAdapter.parse_response(response(source))?;
    let expected =
        assistant_turn_commitment(&result.content).context("nonstream video commitment")?;
    let mut observed = StreamingAssistantTurnCommitment::default();
    for part in &parts {
        observed.observe(part);
    }
    ensure!(observed.finish().as_ref() == Some(&expected));
    let done = frames
        .iter()
        .filter(|frame| match frame {
            SseFrame::Event {
                event: Some(event),
                data,
            } if event == "response.output_item.done" => serde_json::from_str::<Value>(data)
                .ok()
                .is_some_and(|value| {
                    value["item"]["type"]
                        .as_str()
                        .is_some_and(|kind| kind.starts_with("video_"))
                }),
            _ => false,
        })
        .count();
    ensure!(done == 4, "terminal snapshot duplicated video completion");
    Ok(())
}

#[test]
fn terminal_only_video_does_not_synthesize_native_item_done() -> Result<()> {
    let mut output = items();
    output.push(answer());
    let parts = parts(vec![
        json!({"type":"response.completed","response":response(output)}),
    ])?;
    let frames = encode(&parts)?;
    let wire = terminal(&frames)?;
    for (index, item) in items().iter().enumerate() {
        ensure!(wire["output"][index] == *item);
    }
    ensure!(
        parts
            .iter()
            .filter(|part| matches!(
                part,
                StreamPart::ResponsesVideo {
                    stage: VideoStreamStage::Terminal,
                    ..
                }
            ))
            .count()
            == 4
    );
    let mut observed = StreamingAssistantTurnCommitment::default();
    for part in &parts {
        observed.observe(part);
    }
    ensure!(observed.finish().is_some());
    Ok(())
}

#[test]
fn contradiction_truncation_and_marker_only_never_release_success() -> Result<()> {
    let events = overlap_events();
    let mut decoder = ResponsesAdapter.stream_decoder();
    for value in events.iter().take(events.len() - 1) {
        decode(decoder.as_mut(), value.clone())?;
    }
    ensure!(
        decoder.finish().is_err(),
        "item completion is not a response terminal"
    );
    let mut decoder = ResponsesAdapter.stream_decoder();
    for value in events.iter().take(events.len() - 1) {
        decode(decoder.as_mut(), value.clone())?;
    }
    let mut terminal = events.last().context("terminal")?.clone();
    terminal["response"]["output"][3]["output"]["audio"]["start_seconds"] = 2.0.into();
    ensure!(decode(decoder.as_mut(), terminal).is_err());
    let mut observed = StreamingAssistantTurnCommitment::default();
    observed.observe(&StreamPart::ResponsesOutputItemStart {
        output_index: 0,
        id: "item".into(),
    });
    ensure!(observed.finish().is_none());
    Ok(())
}

#[test]
fn post_hook_media_is_authoritative_and_dropped_done_is_not_restored() -> Result<()> {
    let mut parts = parts(overlap_events())?;
    let source = parts
        .iter()
        .find_map(|part| match part {
            StreamPart::ResponseCompleted {
                response_output_commitment: Some(value),
                ..
            } => Some(value.as_str().to_owned()),
            _ => None,
        })
        .context("source commitment")?;
    for part in &mut parts {
        if let StreamPart::ResponsesVideo {
            video,
            stage: VideoStreamStage::Done,
            ..
        } = part
            && let ResponsesVideoContent::ReadOutput(output) = video.as_mut()
            && let Some(Some(VideoReadResult::Media(media))) = &mut output.output
            && let Some(Some(audio)) = &mut media.audio
        {
            audio.start_seconds = 1.5;
        }
    }
    let frames = encode(&parts)?;
    ensure!(terminal(&frames)?["output"][3]["output"]["audio"]["start_seconds"] == 1.5);
    let mut observed = StreamingAssistantTurnCommitment::default();
    for part in &parts {
        observed.observe(part);
    }
    ensure!(observed.finish().context("edited commitment")?.as_str() != source);
    parts.retain(|part| {
        !matches!(
            part,
            StreamPart::ResponsesVideo {
                output_index: 3,
                stage: VideoStreamStage::Done,
                ..
            }
        )
    });
    ensure!(encode(&parts).is_err());
    Ok(())
}

#[test]
fn foreign_video_is_refused_but_structural_markers_are_not() -> Result<()> {
    let prompt = ResponsesAdapter.parse_request(request())?;
    ensure!(ChatCompletionsAdapter.render_request(&prompt).is_err());
    ensure!(MessagesAdapter.render_request(&prompt).is_err());
    let result = ResponsesAdapter.parse_response(response(items()))?;
    ensure!(
        ChatCompletionsAdapter
            .render_response(&result, &prompt, "request")
            .is_err()
    );
    ensure!(
        MessagesAdapter
            .render_response(&result, &prompt, "request")
            .is_err()
    );
    let marker = StreamPart::ResponsesOutputItemStart {
        output_index: 0,
        id: "id".into(),
    };
    for mut encoder in [
        ChatCompletionsAdapter.stream_encoder("request", "fixture"),
        MessagesAdapter.stream_encoder("request", "fixture"),
    ] {
        encoder.encode(&marker)?;
        let video = StreamPart::ResponsesVideo {
            output_index: 0,
            stage: VideoStreamStage::Done,
            video: Box::new(serde_json::from_value(items()[0].clone())?),
        };
        ensure!(encoder.encode(&video).is_err());
    }
    ensure!(!format!("{result:?}").contains("data:audio/pcm"));
    ensure!(
        bitrouter_ai::conversion::protocol::responses::ContinuationSeed::new(
            &prompt.messages,
            None
        )
        .is_none()
    );
    ensure!(!bitrouter_ai::conversion::protocol::responses::output_replayable(&response(items())));
    ensure!(
        !bitrouter_ai::conversion::admission::request_admission(
            &prompt,
            &ApiProtocol::Custom("generate_content".into())
        )
        .issues
        .is_empty()
    );
    Ok(())
}

#[test]
fn terminal_only_video_precedes_text_that_already_streamed() -> Result<()> {
    let metadata = items()[0].clone();
    let events = vec![
        event(
            "response.output_item.added",
            1,
            json!({"type":"message","id":"answer","role":"assistant","content":[]}),
        ),
        json!({"type":"response.output_text.delta","output_index":1,"item_id":"answer","delta":"A rally."}),
        event("response.output_item.done", 1, answer()),
        json!({"type":"response.completed","response":response(vec![metadata.clone(),answer()])}),
    ];
    let parts = parts(events)?;
    let frames = encode(&parts)?;
    let wire = terminal(&frames)?;
    ensure!(wire["output"][0] == metadata);
    ensure!(wire["output"][1]["content"][0]["text"] == "A rally.");
    let expected = ResponsesAdapter.parse_response(response(vec![metadata, answer()]))?;
    let mut observed = StreamingAssistantTurnCommitment::default();
    for part in &parts {
        observed.observe(part);
    }
    ensure!(observed.finish() == assistant_turn_commitment(&expected.content));
    Ok(())
}

#[test]
fn unknown_video_family_and_changed_known_partial_fields_fail_closed() -> Result<()> {
    let unknown =
        json!({"type":"video_future_call","id":"unknown","call_id":"call","execution":"server"});
    ensure!(
        ResponsesAdapter
            .parse_response(response(vec![unknown.clone()]))
            .is_err()
    );
    let mut decoder = ResponsesAdapter.stream_decoder();
    ensure!(
        decode(
            decoder.as_mut(),
            event("response.output_item.added", 0, unknown)
        )
        .is_err()
    );
    let mut decoder = ResponsesAdapter.stream_decoder();
    let metadata = items()[0].clone();
    decode(
        decoder.as_mut(),
        event("response.output_item.added", 0, metadata.clone()),
    )?;
    let mut changed = metadata;
    changed["file_id"] = "file-other".into();
    ensure!(
        decode(
            decoder.as_mut(),
            event("response.output_item.done", 0, changed)
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn terminal_only_scalar_before_already_streamed_video_keeps_reserved_index() -> Result<()> {
    for scalar in [
        answer(),
        json!({"type":"reasoning","id":"reasoning",
        "summary":[{"type":"summary_text","text":"thought"}],"encrypted_content":"opaque-fixture"}),
    ] {
        let video = items()[0].clone();
        let output = vec![scalar, video.clone()];
        let parts = parts(vec![
            event("response.output_item.added", 1, video.clone()),
            event("response.output_item.done", 1, video),
            json!({"type":"response.completed","response":response(output.clone())}),
        ])?;
        let frames = encode(&parts)?;
        let wire = terminal(&frames)?;
        ensure!(wire["output"][0]["type"] == output[0]["type"]);
        ensure!(wire["output"][1] == output[1]);
        let expected = ResponsesAdapter.parse_response(response(output))?;
        let mut observed = StreamingAssistantTurnCommitment::default();
        for part in &parts {
            observed.observe(part);
        }
        ensure!(observed.finish() == assistant_turn_commitment(&expected.content));
        let decoded = ResponsesAdapter.parse_response(wire)?;
        ensure!(
            assistant_turn_commitment(&decoded.content)
                == assistant_turn_commitment(&expected.content)
        );
    }
    Ok(())
}

#[test]
fn terminal_cannot_replace_video_with_another_kind_using_the_same_id() -> Result<()> {
    for done in [false, true] {
        let mut decoder = ResponsesAdapter.stream_decoder();
        let video = items()[0].clone();
        decode(
            decoder.as_mut(),
            event("response.output_item.added", 0, video.clone()),
        )?;
        if done {
            decode(
                decoder.as_mut(),
                event("response.output_item.done", 0, video.clone()),
            )?;
        }
        let mut replacement = answer();
        replacement["id"] = video["id"].clone();
        ensure!(
            decode(
                decoder.as_mut(),
                json!({"type":"response.completed",
            "response":response(vec![replacement])})
            )
            .is_err()
        );
        ensure!(decoder.finish().is_err());
    }
    Ok(())
}

#[test]
fn typed_hooks_cannot_add_client_sources_to_hosted_calls() -> Result<()> {
    for index in [0, 2] {
        let mut result = ResponsesAdapter.parse_response(response(items()))?;
        let Some(bitrouter_ai::types::Content::ResponsesVideo { video }) =
            result.content.get_mut(index)
        else {
            return Err(anyhow::anyhow!("missing video fixture"));
        };
        match video.as_mut() {
            ResponsesVideoContent::MetadataCall(call) => call.video_id = Some(Some("local".into())),
            ResponsesVideoContent::ReadCall(call) => call.video_id = Some(Some("local".into())),
            _ => return Err(anyhow::anyhow!("unexpected fixture")),
        }
        ensure!(video.validate_partial().is_err());
        ensure!(video.validate_output().is_err());
        ensure!(video.replay().is_err());
        let mut prompt = ResponsesAdapter.parse_request(request())?;
        ensure!(
            ResponsesAdapter
                .render_response(&result, &prompt, "request")
                .is_err()
        );
        prompt.messages.push(Message {
            role: Role::Assistant,
            content: result.content,
            prefix: None,
        });
        ensure!(ResponsesAdapter.render_request(&prompt).is_err());
    }
    Ok(())
}

#[test]
fn native_position_marker_debug_never_prints_nonvideo_ids() {
    let sentinel = "private-nonvideo-item-id";
    let marker = StreamPart::ResponsesOutputItemStart {
        output_index: 0,
        id: sentinel.into(),
    };
    assert!(!format!("{marker:?}").contains(sentinel));
}

#[test]
fn video_and_server_discovery_compose_their_semantic_commitments() -> Result<()> {
    let mut output = vec![
        json!({"type":"tool_search_call","id":"search-call","execution":"server","call_id":null,
            "status":"completed","arguments":{"paths":["weather"]}}),
        json!({"type":"tool_search_output","id":"search-output","execution":"server","call_id":null,
            "status":"completed","tools":[{"type":"function","name":"zero"}]}),
    ];
    output.extend(items());
    output.push(answer());
    let expected = ResponsesAdapter.parse_response(response(output.clone()))?;
    let commitment =
        assistant_turn_commitment(&expected.content).context("mixed delivered commitment")?;
    let mut events = Vec::new();
    for (index, item) in output.iter().enumerate().take(output.len() - 1) {
        events.push(event("response.output_item.added", index, item.clone()));
        events.push(event("response.output_item.done", index, item.clone()));
    }
    events.push(json!({"type":"response.completed","response":response(output)}));
    let parts = parts(events)?;
    let mut observed = StreamingAssistantTurnCommitment::default();
    for part in &parts {
        observed.observe(part);
    }
    ensure!(observed.finish() == Some(commitment.clone()));
    let wire = terminal(&encode(&parts)?)?;
    let delivered = ResponsesAdapter.parse_response(wire)?;
    ensure!(assistant_turn_commitment(&delivered.content) == Some(commitment));
    Ok(())
}

#[test]
fn omitted_nonvideo_builtins_leave_dense_message_events_and_terminal_output() -> Result<()> {
    // Hosted search calls and MCP items are re-emitted natively (see
    // `responses_native_items` and `mcp_history`).
    for kind in ["compaction", "future_call"] {
        let omitted = json!({"type":kind,"id":"omitted","status":"completed"});
        let events = vec![
            event("response.output_item.added", 0, omitted.clone()),
            event("response.output_item.done", 0, omitted.clone()),
            event(
                "response.output_item.added",
                1,
                json!({"type":"message","id":"answer",
                "role":"assistant","status":"in_progress","content":[]}),
            ),
            json!({"type":"response.output_text.delta","output_index":1,"item_id":"answer","delta":"A rally."}),
            event("response.output_item.done", 1, answer()),
            json!({"type":"response.completed","response":response(vec![omitted,answer()])}),
        ];
        let frames = encode(&parts(events)?)?;
        for frame in &frames {
            if let SseFrame::Event { data, .. } = frame {
                let value: Value = serde_json::from_str(data)?;
                if let Some(index) = value.get("output_index") {
                    ensure!(
                        index.as_u64() == Some(0),
                        "omitted {kind} left a sparse message event"
                    );
                }
            }
        }
        let output = terminal(&frames)?;
        ensure!(output["output"].as_array().context("output")?.len() == 1);
        ensure!(output["output"][0]["type"] == "message");
        ensure!(output["output"][0]["content"][0]["text"] == "A rally.");
    }
    Ok(())
}

#[test]
fn video_and_unrepresented_items_or_unknown_holes_never_release_success() -> Result<()> {
    let omitted = json!({"type":"mcp_list_tools","id":"omitted","server_label":"docs","tools":[]});
    ensure!(
        ResponsesAdapter
            .parse_response(response(vec![omitted.clone(), items()[0].clone()]))
            .is_err()
    );
    for tool in ["web_search", "file_search", "code_interpreter", "mcp"] {
        let mut request = request();
        request["tools"]
            .as_array_mut()
            .context("tools")?
            .push(json!({
                "type":tool,"require_approval":"never"
            }));
        ensure!(ResponsesAdapter.parse_request(request).is_err());
    }
    let mut late = ResponsesAdapter.stream_decoder();
    decode(
        late.as_mut(),
        event(
            "response.output_item.added",
            1,
            json!({"type":"message","id":"answer","content":[]}),
        ),
    )?;
    ensure!(
        decode(
            late.as_mut(),
            event("response.output_item.added", 0, omitted.clone())
        )
        .is_err()
    );
    for video_first in [false, true] {
        let mut decoder = ResponsesAdapter.stream_decoder();
        let (first, second) = if video_first {
            (items()[0].clone(), omitted.clone())
        } else {
            (omitted.clone(), items()[0].clone())
        };
        decode(
            decoder.as_mut(),
            event("response.output_item.added", 0, first.clone()),
        )?;
        decode(
            decoder.as_mut(),
            event("response.output_item.done", 0, first),
        )?;
        ensure!(
            decode(
                decoder.as_mut(),
                event("response.output_item.added", 1, second)
            )
            .is_err()
        );
        ensure!(decoder.finish().is_err());
    }
    let mut decoder = ResponsesAdapter.stream_decoder();
    let video = items()[0].clone();
    decode(
        decoder.as_mut(),
        event("response.output_item.added", 1, video.clone()),
    )?;
    decode(
        decoder.as_mut(),
        event("response.output_item.done", 1, video.clone()),
    )?;
    ensure!(
        decode(
            decoder.as_mut(),
            json!({"type":"response.completed",
        "response":response(vec![omitted.clone(),video])})
        )
        .is_err()
    );
    // No proof says what occupies source slot0. A successful terminal cannot
    // compact the emitted slot1 into array0 after those events reached a client.
    let parts = parts(vec![
        event(
            "response.output_item.added",
            1,
            json!({"type":"message","id":"answer","content":[]}),
        ),
        json!({"type":"response.output_text.delta","output_index":1,"item_id":"answer","delta":"A rally."}),
        event("response.output_item.done", 1, answer()),
        json!({"type":"response.completed","response":response(vec![omitted,answer()])}),
    ])?;
    ensure!(encode(&parts).is_err());
    Ok(())
}

fn mcp_parts() -> Vec<StreamPart> {
    vec![
        StreamPart::ServerToolCall {
            id: "mcp".into(),
            name: "inspect".into(),
            arguments: "{}".into(),
            server_name: Some("fixture".into()),
            dynamic: true,
            provider_metadata: Default::default(),
        },
        StreamPart::ServerToolResult {
            call_id: "mcp".into(),
            tool_name: Some("inspect".into()),
            output: bitrouter_ai::types::ToolResultOutput::Text {
                value: "result".into(),
            },
            dynamic: true,
            provider_metadata: Default::default(),
        },
    ]
}

fn file_part() -> StreamPart {
    StreamPart::File {
        media_type: "image/png".into(),
        data: bitrouter_ai::types::DataContent::Base64 {
            data: "AAAA".into(),
        },
    }
}

#[test]
fn canonical_stream_family_matches_json_for_mcp_and_skipped_files_in_any_order() -> Result<()> {
    for status in ["completed", "incomplete"] {
        for before in [false, true] {
            for mcp in [false, true] {
                let unsupported = if mcp { mcp_parts() } else { vec![file_part()] };
                let video = StreamPart::ResponsesVideo {
                    output_index: u64::from(before && mcp),
                    stage: VideoStreamStage::Done,
                    video: Box::new(serde_json::from_value(items()[0].clone())?),
                };
                let end = StreamPart::ResponseCompleted {
                    id: "response-video".into(),
                    source_protocol: ApiProtocol::Responses,
                    status: status.into(),
                    usage: None,
                    finish_reason: None,
                    incomplete_details: None,
                    response_output_commitment: None,
                };
                let mut source = Vec::new();
                if before {
                    source.extend(unsupported.clone());
                }
                source.push(video);
                if !before {
                    source.extend(unsupported.clone());
                }
                source.push(end.clone());
                ensure!(
                    encode(&source).is_err(),
                    "mixed canonical family released {status}"
                );
                let mut ordinary = unsupported;
                ordinary.push(end);
                ensure!(
                    encode(&ordinary).is_ok(),
                    "ordinary nonvideo behavior changed"
                );
            }
        }
    }
    let result = ResponsesAdapter.parse_response(response(items()))?;
    let mut mixed = result.clone();
    mixed.content.push(bitrouter_ai::types::Content::File {
        media_type: "image/png".into(),
        data: bitrouter_ai::types::DataContent::Base64 {
            data: "AAAA".into(),
        },
        filename: None,
        provider_metadata: Default::default(),
    });
    let prompt = ResponsesAdapter.parse_request(request())?;
    ensure!(
        ResponsesAdapter
            .render_response(&mixed, &prompt, "request")
            .is_err()
    );
    Ok(())
}

#[test]
fn hooks_cannot_insert_an_unsupported_family_before_a_successful_video_terminal() -> Result<()> {
    for inserted in [vec![file_part()], mcp_parts()] {
        let source = parts(overlap_events())?;
        let mut hooked = Vec::new();
        for part in source {
            if matches!(part, StreamPart::ResponseCompleted { .. }) {
                hooked.extend(inserted.clone());
            }
            hooked.push(part);
        }
        ensure!(
            encode(&hooked).is_err(),
            "post-hook unsupported output released success"
        );
    }
    Ok(())
}

#[test]
fn code_only_audio_limit_errors_remain_native_bad_requests() -> Result<()> {
    let error =
        json!({"code":"audio_too_large","message":"Decoded audio budget exceeded.","param":null});
    let failed = json!({"id":"response-failed","status":"failed","error":error});
    let (failure, _) = bitrouter_ai::conversion::protocol::responses::failed_terminal(&failed)
        .context("failed terminal")?;
    ensure!(
        matches!(failure,bitrouter_ai::conversion::error::ModelError::ProviderBadRequest {error:ref payload} if payload==&error)
    );
    for value in [
        json!({"type":"response.failed","response":failed}),
        json!({"type":"error","code":"audio_too_large","message":"Decoded audio budget exceeded.","param":null}),
    ] {
        let mut decoder = ResponsesAdapter.stream_decoder();
        let failure = decode(decoder.as_mut(), value)
            .err()
            .context("missing failure")?;
        let native = failure
            .downcast_ref::<bitrouter_ai::conversion::error::ModelError>()
            .context("native error")?;
        ensure!(
            matches!(native,bitrouter_ai::conversion::error::ModelError::ProviderBadRequest {error} if error["code"]=="audio_too_large")
        );
        ensure!(decoder.finish().is_err());
    }
    Ok(())
}
