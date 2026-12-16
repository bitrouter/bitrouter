use anyhow::{Context, Result, ensure};
use bitrouter_ai::conversion::protocol::{
    InboundAdapter, OutboundAdapter, responses::ResponsesAdapter,
};
use serde_json::{Value, json};

pub(super) fn request() -> Value {
    json!({"model":"fixture","tools":[{"type":"video_read","execution":"client"}],
        "input":[{"role":"user","content":[{"type":"input_video_reference","execution":"client","video_id":"checkout"},
            {"type":"input_text","text":"Explain the rally."}]}]})
}

pub(super) fn metadata() -> Value {
    json!({"type":"video_metadata_call_output","call_id":"meta",
        "output":{"duration_seconds":10.0,"width":16,"height":16,"source_fps":30.0,"has_audio":true}})
}

pub(super) fn calls() -> Vec<Value> {
    vec![
        json!({"type":"video_metadata_call","id":"vmc","call_id":"meta","execution":"client","video_id":"checkout"}),
        json!({"type":"video_read_call","id":"vrc","call_id":"read","status":"completed",
            "video_id":"checkout","start_seconds":1.0,"end_seconds":3.0,"modalities":["frames","audio"],
            "frames":{"fps":2.0,"size":{"width":8,"height":8}},"compression":0.05}),
    ]
}

pub(super) fn read_result() -> Value {
    json!({"type":"video_read_call_output","call_id":"read","execution":"client","status":"completed",
        "output":{"frames":[{"timestamp_seconds":1.0,"image_url":"data:image/png;base64,AAAA"}],
            "audio":{"start_seconds":1.0,"audio_url":"data:audio/wav;base64,AAAA"}}})
}

#[test]
fn client_reference_and_result_only_stored_turns_are_native() -> Result<()> {
    let body = request();
    let prompt = ResponsesAdapter.parse_request(body.clone())?;
    ensure!(
        ResponsesAdapter.render_request(&prompt)?["input"][0]["content"]
            == body["input"][0]["content"]
    );
    for result in [metadata(), read_result()] {
        let mut body = request();
        body["store"] = true.into();
        body["previous_response_id"] = "stored-response".into();
        body["input"] = json!([result]);
        let prompt = ResponsesAdapter.parse_request(body)?;
        ResponsesAdapter.render_request(&prompt)?;
    }
    Ok(())
}

#[test]
fn client_sources_metadata_and_media_fail_closed_without_approximation() -> Result<()> {
    for reference in [
        json!({"type":"input_video_reference","execution":"client","video_id":""}),
        json!({"type":"input_video_reference","execution":"client","video_id":"x".repeat(65)}),
        json!({"type":"input_video_reference","execution":"client","video_id":"🦀".repeat(17)}),
        json!({"type":"input_video_reference","execution":"client","video_id":"checkout","file_id":null}),
        json!({"type":"input_video_reference","execution":"server","video_id":"checkout"}),
    ] {
        let mut body = request();
        body["input"][0]["content"][0] = reference;
        ensure!(ResponsesAdapter.parse_request(body).is_err());
    }
    for (key, value) in [
        ("source_fps", Value::Null),
        ("source_fps", json!(0)),
        ("width", json!(0)),
        ("duration_seconds", json!(-1)),
        ("has_audio", Value::Null),
    ] {
        let mut body = request();
        body["store"] = true.into();
        body["previous_response_id"] = "stored".into();
        let mut result = metadata();
        result["output"][key] = value;
        body["input"] = json!([result]);
        ensure!(ResponsesAdapter.parse_request(body).is_err());
    }
    for result in [
        json!({"type":"video_metadata_call_output","call_id":"meta","execution":"client","output":"not available"}),
        json!({"type":"video_metadata_call_output","call_id":"meta","execution":null,
            "output":{"duration_seconds":10,"width":16,"height":16,"source_fps":30,"has_audio":true}}),
        json!({"type":"video_read_call_output","call_id":"read","execution":"client","status":"completed",
            "output":{"audio":{"start_seconds":1,"audio_url":"data:audio/pcm;base64,AAAA"}}}),
        json!({"type":"video_read_call_output","call_id":"read","execution":"client","status":"completed",
            "output":{"frames":[{"timestamp_seconds":1,"image_url":"https://example.invalid/frame.png"}]}}),
    ] {
        let mut body = request();
        body["store"] = true.into();
        body["previous_response_id"] = "stored".into();
        body["input"] = json!([result]);
        ensure!(ResponsesAdapter.parse_request(body).is_err());
    }
    for (pointer, value) in [
        ("/output/audio/start_seconds", json!(1.1)),
        ("/output/frames/0/timestamp_seconds", json!(3.0)),
        ("/output/frames", json!([])),
    ] {
        let mut body = request();
        let mut result = read_result();
        *result.pointer_mut(pointer).context("fixture")? = value;
        let input = body["input"].as_array_mut().context("input")?;
        input.extend([calls()[0].clone(), metadata()]);
        let mut call = calls()[1].clone();
        call["execution"] = "client".into();
        input.extend([call, result]);
        ensure!(ResponsesAdapter.parse_request(body).is_err());
    }
    Ok(())
}

#[test]
fn client_history_binds_call_kind_source_mode_and_typed_replay_mutations() -> Result<()> {
    use bitrouter_ai::protocol::responses::video::ResponsesVideoContent;
    let mut good = request();
    let input = good["input"].as_array_mut().context("input")?;
    let mut read = calls()[1].clone();
    read["execution"] = "client".into();
    input.extend([calls()[0].clone(), metadata(), read, read_result()]);
    ResponsesAdapter.parse_request(good.clone())?;
    for (pointer, value) in [
        ("/input/2/call_id", json!("not-meta")),
        ("/input/3/video_id", json!("other-source")),
        ("/input/3/execution", json!("server")),
        ("/input/3/execution", Value::Null),
        ("/input/3/status", json!("in_progress")),
        ("/input/3/call_id", json!("meta")),
        ("/input/4/call_id", json!("not-read")),
    ] {
        let mut invalid = good.clone();
        *invalid.pointer_mut(pointer).context("fixture")? = value;
        ensure!(ResponsesAdapter.parse_request(invalid).is_err());
    }
    let mut omitted = good.clone();
    omitted["input"][3]
        .as_object_mut()
        .context("read call")?
        .remove("execution");
    ensure!(
        ResponsesAdapter.parse_request(omitted).is_err(),
        "raw input requires explicit read execution"
    );
    for execution in [None, Some(Value::Null)] {
        let mut wire = calls()[1].clone();
        if let Some(execution) = execution {
            wire["execution"] = execution;
        }
        let mut observed: ResponsesVideoContent = serde_json::from_value(wire.clone())?;
        let replay = serde_json::to_value(observed.replay().map_err(anyhow::Error::msg)?)?;
        ensure!(replay["execution"] == "client");
        ensure!(
            serde_json::to_value(&observed)? == wire,
            "normalization mutated observation"
        );
        if let ResponsesVideoContent::ReadCall(call) = &mut observed {
            call.file_id = Some(Some("file-other".into()));
        }
        ensure!(
            observed.validate_partial().is_err(),
            "typed mutation bypassed source exclusivity"
        );
    }
    let mut meta: ResponsesVideoContent = serde_json::from_value(metadata())?;
    if let ResponsesVideoContent::MetadataOutput(value) = &mut meta
        && let Some(Some(bitrouter_ai::protocol::responses::video::VideoMetadataResult::Metadata(
            output,
        ))) = &mut value.output
    {
        output.source_fps = None;
    }
    ensure!(
        meta.replay().is_err(),
        "typed mutation bypassed client source FPS"
    );
    Ok(())
}

#[test]
fn client_handoff_with_encrypted_reasoning_keeps_native_json_and_sse_output() -> Result<()> {
    let output = json!([
        {"type":"reasoning","id":"rs_client1","summary":[],"encrypted_content":"video-opaque-1"},
        {"type":"video_metadata_call","id":"vmc1","call_id":"meta","execution":"client","video_id":"checkout"}
    ]);
    let source = json!({"id":"response","status":"completed","output":output});
    let result = ResponsesAdapter.parse_response(source.clone())?;
    let prompt = ResponsesAdapter.parse_request(request())?;
    let encoded = ResponsesAdapter.render_response(&result, &prompt, "request")?;
    ensure!(encoded["output"] == output);
    let mut events = Vec::new();
    for (index, item) in output.as_array().context("output")?.iter().enumerate() {
        events.push(json!({"type":"response.output_item.added","output_index":index,"item":item}));
        events.push(json!({"type":"response.output_item.done","output_index":index,"item":item}));
    }
    events.push(json!({"type":"response.completed","response":source}));
    let parts = super::cases::parts(events)?;
    super::cases::terminal(&super::cases::encode(&parts)?)?;
    Ok(())
}

#[test]
fn client_observations_preserve_handoffs_and_full_ordered_replay() -> Result<()> {
    let output = calls();
    let result = ResponsesAdapter
        .parse_response(json!({"id":"response","status":"completed","output":output}))?;
    let prompt = ResponsesAdapter.parse_request(request())?;
    ensure!(result.finish_reason == Some(bitrouter_ai::types::FinishReason::ToolCalls));
    ensure!(
        ResponsesAdapter.render_response(&result, &prompt, "request")?["output"] == json!(output)
    );
    let mut body = request();
    body["store"] = false.into();
    let input = body["input"].as_array_mut().context("input")?;
    input.push(output[0].clone());
    input.push(metadata());
    let mut read = output[1].clone();
    read["execution"] = "client".into();
    input.push(read);
    input.push(read_result());
    let prompt = ResponsesAdapter.parse_request(body)?;
    ResponsesAdapter.render_request(&prompt)?;
    Ok(())
}

#[test]
fn client_calls_json_sse_commitments_and_small_transport_caps_stay_consistent() -> Result<()> {
    use bitrouter_ai::conversion::protocol::responses::{
        StreamingAssistantTurnCommitment, assistant_turn_commitment,
    };
    use bitrouter_ai::types::{ResponseOutputCommitment, StreamPart};
    let output = calls();
    let source = json!({"id":"response","status":"completed","output":output});
    let parts = super::cases::parts(vec![
        json!({"type":"response.completed","response":source.clone()}),
    ])?;
    let wire = super::cases::terminal(&super::cases::encode(&parts)?)?;
    ensure!(wire["status"] == "completed");
    ensure!(wire["output"] == json!(output));
    let result = ResponsesAdapter.parse_response(source.clone())?;
    let expected =
        assistant_turn_commitment(&result.content).context("client handoff commitment")?;
    let mut observed = StreamingAssistantTurnCommitment::default();
    for part in &parts {
        observed.observe(part);
    }
    ensure!(observed.finish() == Some(expected.clone()));
    ensure!(parts.iter().any(|part|matches!(part,StreamPart::ResponseCompleted {
        response_output_commitment:Some(value),..} if ResponseOutputCommitment::as_str(value)==expected.as_str())));
    let initial = request();
    let initial_size = bitrouter_ai::conversion::wire::json(&initial, 4096)?.len();
    let mut accumulated = initial.clone();
    accumulated["input"]
        .as_array_mut()
        .context("input")?
        .extend([metadata(), read_result()]);
    ensure!(matches!(
        bitrouter_ai::conversion::wire::json(&accumulated, initial_size),
        Err(bitrouter_ai::conversion::wire::Error::Limit)
    ));
    let serialized = source.to_string();
    ensure!(matches!(
        bitrouter_ai::conversion::wire::Frame::Event {
            event: Some("response.completed"),
            id: None,
            data: &serialized,
        }
        .encode(64),
        Err(bitrouter_ai::conversion::wire::Error::Limit)
    ));
    Ok(())
}
