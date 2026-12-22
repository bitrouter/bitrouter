use super::{chat_completions, messages, responses};

/// Generate the JsonSchema for `T`, pretty-print it, and compare against the
/// fixture at `snapshots/<name>.json`. `BITROUTER_BLESS=1` rewrites the fixture.
fn assert_schema_snapshot<T: schemars::JsonSchema>(
    name: &str,
) -> std::result::Result<(), Box<dyn std::error::Error>> {
    let schema = schemars::schema_for!(T);
    let actual = serde_json::to_string_pretty(&schema)?;
    let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("src/protocol/snapshots")
        .join(format!("{name}.json"));

    if std::env::var_os("BITROUTER_BLESS").is_some() {
        std::fs::write(&path, format!("{actual}\n"))?;
        return Ok(());
    }

    let expected = std::fs::read_to_string(&path)?;
    // Compare *semantically* by parsing both sides to `serde_json::Value`
    // rather than as strings. JSON object key order is not part of the schema
    // contract, and it is sensitive to whether `serde_json`'s `preserve_order`
    // feature is unified into this build — any workspace dependency can toggle
    // that, which reorders the properties schemars emits.
    // `Value` equality is order-insensitive for
    // object keys while staying order-sensitive for arrays (`required`,
    // `oneOf`, …), which *are* meaningful. Parsing also subsumes the old
    // CRLF/whitespace normalisation. Stored snapshots stay human-readable.
    let expected_json: serde_json::Value = serde_json::from_str(&expected)?;
    let actual_json: serde_json::Value = serde_json::from_str(&actual)?;
    assert_eq!(
        expected_json, actual_json,
        "schema snapshot for `{name}` drifted; re-run with BITROUTER_BLESS=1 to update.\n\
         actual schema:\n{actual}"
    );
    Ok(())
}

#[test]
fn messages_request_schema_is_stable() -> std::result::Result<(), Box<dyn std::error::Error>> {
    assert_schema_snapshot::<messages::MessagesRequest>("messages_request")
}

#[test]
fn chat_completions_request_schema_is_stable() -> std::result::Result<(), Box<dyn std::error::Error>>
{
    assert_schema_snapshot::<chat_completions::ChatRequest>("chat_completions_request")
}

#[test]
fn responses_request_schema_is_stable() -> std::result::Result<(), Box<dyn std::error::Error>> {
    assert_schema_snapshot::<responses::ResponsesRequest>("responses_request")
}

#[test]
fn compaction_schema_retains_input_messages_and_requires_complete_usage()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use serde_json::json;
    let response = json!({"id":"cmp-example","object":"response.compaction","created_at":1,
        "output":[{"id":"msg-input","type":"message","status":"completed","role":"user","content":[{"type":"input_text","text":"Preserve constraint A-117."}]},{"type":"compaction","id":"cmp-memory","encrypted_content":"opaque"}],
        "usage":{"input_tokens":100,"output_tokens":20,"total_tokens":120,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0},"output_tokens_details":{"reasoning_tokens":0}}});
    let schema = serde_json::to_value(schemars::schema_for!(responses::ResponsesCompaction))?;
    let validator = jsonschema::validator_for(&schema)?;
    assert!(validator.is_valid(&response));
    let typed: responses::ResponsesCompaction = serde_json::from_value(response.clone())?;
    assert_eq!(serde_json::to_value(typed)?, response);
    for pointer in [
        "/usage/input_tokens_details/cached_tokens",
        "/usage/input_tokens_details/cache_write_tokens",
        "/usage/output_tokens_details/reasoning_tokens",
    ] {
        let mut missing = response.clone();
        let (parent, key) = pointer.rsplit_once('/').ok_or("bad fixture pointer")?;
        missing
            .pointer_mut(parent)
            .and_then(serde_json::Value::as_object_mut)
            .ok_or("missing fixture details")?
            .remove(key);
        assert!(!validator.is_valid(&missing));
        assert!(serde_json::from_value::<responses::ResponsesCompaction>(missing).is_err());
    }
    let mut wrong = response;
    wrong["object"] = json!("response");
    assert!(!validator.is_valid(&wrong));
    assert!(
        serde_json::from_value::<responses::ResponsesCompactRequest>(
            json!({"model":"fixture","input":"hello","store":true})
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn responses_audio_schema_constrains_sources_pcm_and_roles()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use serde_json::json;
    let schema = serde_json::to_value(schemars::schema_for!(responses::ResponsesRequest))?;
    let validator = jsonschema::validator_for(&schema)?;
    let request = |part| json!({"model":"fixture","input":[{"role":"user","content":[part]}]});
    for part in [
        json!({"type":"input_audio","file_id":"file-recording"}),
        json!({"type":"input_audio","audio_url":"data:audio/wav;base64,AAAA"}),
        json!({"type":"input_audio","audio_url":"data:audio/pcm;base64,AAAA","format":{"type":"audio/pcm","sample_rate":8000}}),
    ] {
        let valid = request(part);
        assert!(validator.is_valid(&valid));
        let mut wrong_role = valid;
        wrong_role["input"][0]["role"] = "assistant".into();
        assert!(!validator.is_valid(&wrong_role));
    }
    for part in [
        json!({"type":"input_audio","file_id":"file-recording","audio_url":"data:audio/wav;base64,AAAA"}),
        json!({"type":"input_audio","file_id":""}),
        json!({"type":"input_audio","audio_url":"https://example.invalid/recording.wav"}),
        json!({"type":"input_audio","audio_url":"data:audio/pcm;base64,AAAA"}),
        json!({"type":"input_audio","audio_url":"data:audio/pcm;base64,AAAA","format":{"type":"audio/pcm","sample_rate":48001}}),
        json!({"type":"input_audio","audio_url":"data:audio/wav;base64,AAAA","format":{"type":"audio/mp4"}}),
        json!({"type":"input_audio","file_id":"file-recording","format":{"type":"audio/wav","sample_rate":16000}}),
    ] {
        assert!(!validator.is_valid(&request(part)));
    }
    Ok(())
}

#[test]
fn hosted_video_schema_matches_native_reference_and_replay_lanes()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    use serde_json::json;
    let schema = serde_json::to_value(schemars::schema_for!(responses::ResponsesRequest))?;
    let validator = jsonschema::validator_for(&schema)?;
    let valid = json!({"model":"fixture","tools":[{"type":"video_read","execution":"server"}],
        "input":[{"role":"user","content":[{"type":"input_video_reference","execution":"server","file_id":"file-video"}]}]});
    assert!(validator.is_valid(&valid));
    for (pointer, value) in [
        ("/input/0/role", json!("assistant")),
        (
            "/input/0/content/0/file_id",
            json!("file".to_owned() + &"x".repeat(61)),
        ),
        ("/input/0/content/0/execution", json!("client")),
        ("/tools", json!([])),
        (
            "/tools",
            json!([{"type":"video_read","execution":"server"},{"type":"video_read","execution":"server"}]),
        ),
        ("/tools/0/execution", json!(null)),
    ] {
        let mut invalid = valid.clone();
        let Some(field) = invalid.pointer_mut(pointer) else {
            return Err("schema fixture pointer missing".into());
        };
        *field = value;
        assert!(
            !validator.is_valid(&invalid),
            "{pointer} should be rejected"
        );
    }
    let mut replay = valid.clone();
    let Some(input) = replay["input"].as_array_mut() else {
        return Err("input fixture missing".into());
    };
    input.extend([
        json!({"type":"video_read_call","id":"vrc","call_id":"read","execution":"server","file_id":"file-video",
            "status":"completed","start_seconds":1,"end_seconds":2,"modalities":["frames"],"frames":{"fps":2}}),
        json!({"type":"video_read_call_output","call_id":"read","execution":"server","status":"completed",
            "output":{"frames":[{"timestamp_seconds":1,"image_url":"data:image/jpeg;base64,AAAA"}]}}),
    ]);
    assert!(validator.is_valid(&replay));
    for (pointer, value) in [
        ("/input/1/frames/fps", json!(0)),
        ("/input/1/status", json!("in_progress")),
        ("/input/2/output/frames/0/image_url", json!(null)),
        (
            "/input/2/output/frames/0/image_url",
            json!("https://example.invalid/frame.png"),
        ),
    ] {
        let mut invalid = replay.clone();
        let Some(field) = invalid.pointer_mut(pointer) else {
            return Err("replay fixture pointer missing".into());
        };
        *field = value;
        assert!(
            !validator.is_valid(&invalid),
            "{pointer} should be rejected"
        );
    }
    Ok(())
}

#[test]
fn client_video_schema_covers_default_metadata_and_exclusive_client_sources()
-> std::result::Result<(), Box<dyn std::error::Error>> {
    let schema = serde_json::to_value(schemars::schema_for!(responses::ResponsesRequest))?;
    let validator = jsonschema::validator_for(&schema)?;
    let valid = serde_json::json!({"model":"fixture","tools":[{"type":"video_read","execution":"client"}],
        "input":[{"role":"user","content":[{"type":"input_video_reference","execution":"client","video_id":"checkout"}]},
            {"type":"video_metadata_call_output","call_id":"meta",
                "output":{"duration_seconds":10,"width":16,"height":16,"source_fps":30,"has_audio":true}}]});
    assert!(validator.is_valid(&valid));
    for (pointer, value) in [
        ("/input/0/content/0/video_id", serde_json::json!("")),
        ("/input/0/content/0/execution", serde_json::json!("server")),
        ("/input/1/output/source_fps", serde_json::Value::Null),
        ("/input/1/output", serde_json::json!("diagnostic")),
    ] {
        let mut invalid = valid.clone();
        let Some(field) = invalid.pointer_mut(pointer) else {
            return Err("schema fixture missing".into());
        };
        *field = value;
        assert!(!validator.is_valid(&invalid));
    }
    Ok(())
}

#[test]
fn extra_passthrough_field_is_not_in_schema() -> std::result::Result<(), Box<dyn std::error::Error>>
{
    let s = serde_json::to_value(schemars::schema_for!(messages::MessagesRequest))?;
    assert!(
        s.get("properties").and_then(|p| p.get("extra")).is_none(),
        "MessagesRequest schema must not expose `extra` (pass-through field)",
    );
    let s = serde_json::to_value(schemars::schema_for!(chat_completions::ChatRequest))?;
    assert!(
        s.get("properties").and_then(|p| p.get("extra")).is_none(),
        "Chat CompletionsRequest schema must not expose `extra` (pass-through field)",
    );
    let s = serde_json::to_value(schemars::schema_for!(responses::ResponsesRequest))?;
    assert!(
        s.get("properties").and_then(|p| p.get("extra")).is_none(),
        "ResponsesRequest schema must not expose `extra` (pass-through field)",
    );
    Ok(())
}
