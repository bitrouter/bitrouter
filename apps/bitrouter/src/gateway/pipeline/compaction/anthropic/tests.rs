use super::*;

fn message() -> Value {
    json!({"id":"msg-native","type":"message","role":"assistant","model":"fixture",
        "content":[{"type":"compaction","content":"remember A-117","encrypted_content":"opaque-native-context","signature":"signed-fixture"}],
        "stop_reason":"compaction","usage":{"input_tokens":0,"output_tokens":0,
        "iterations":[{"type":"compaction","input_tokens":100,"output_tokens":11,
            "cache_read_input_tokens":3,"cache_creation_input_tokens":2}]}})
}

#[test]
fn signed_replay_is_exact_and_threshold_cannot_consume_it() -> Result<()> {
    let control = Dispatch::new(None);
    observe(&control, 200, &message())?;
    let reply = control
        .evidence
        .lock()
        .map_err(|_| bad("lock"))?
        .native
        .clone()
        .ok_or_else(|| bad("missing reply"))?;
    let memory = reply.memory(Kind::OnDemand, None)?;
    let mut request = json!({"input":[memory.item(),{"role":"user","content":"continue"}]});
    let call = Call::take(Action::Task, &mut request)?;
    let mut body = json!({"messages":[{"role":"user","content":"continue"}]});
    call.render(&mut body)?;
    assert!(
        body.get("output_config").is_none(),
        "absent options must stay absent"
    );
    assert_eq!(body["messages"][0]["content"][0], message()["content"][0]);
    assert_eq!(body["thinking"]["type"], "disabled");
    let threshold = Call {
        action: Action::Threshold(50_000),
        ..call
    };
    assert!(threshold.render(&mut json!({"messages":[]})).is_err());
    assert_eq!(request["input"].as_array().map(Vec::len), Some(1));
    Ok(())
}

#[test]
fn unqualified_reasoning_instructions_and_partial_summaries_reject() -> Result<()> {
    let call = Call::take(
        Action::Task,
        &mut json!({"input":[{"role":"developer","content":"mid-turn"}]}),
    )?;
    assert!(call.render(&mut json!({"messages":[]})).is_err());
    assert!(
        Call::default()
            .render(&mut json!({"messages":[],"output_config":{"effort":"low"}}))
            .is_err()
    );
    assert!(
        Call::default()
            .render(&mut json!({"messages":[],"cache_control":{"type":"ephemeral"}}))
            .is_err()
    );
    for invalid in [
        json!({"type":"compaction","content":"","signature":"s"}),
        json!({"type":"compaction","content":"memory"}),
        json!({"type":"compaction","content":"memory","signature":"s","encrypted_content":17}),
    ] {
        let reply = Reply {
            blocks: vec![invalid],
            stop_reason: "compaction".into(),
            unsupported_content: false,
        };
        assert!(reply.memory(Kind::OnDemand, None).is_err());
    }
    Ok(())
}

#[test]
fn native_iteration_evidence_does_not_invent_cache_counts() -> Result<()> {
    let mut body = message();
    assert_eq!(
        normalized_usage(&body).map(|usage| usage["total_tokens"].clone()),
        Some(json!(116))
    );
    body["usage"]["iterations"][0]
        .as_object_mut()
        .map(|o| o.remove("cache_read_input_tokens"));
    assert!(normalized_usage(&body).is_none());
    let control = Dispatch::new(None);
    observe(&control, 200, &body)?;
    assert_eq!(control.certainty(), super::super::Certainty::Observed);
    assert!(
        control
            .evidence
            .lock()
            .map_err(|_| bad("lock"))?
            .usage
            .is_none()
    );
    Ok(())
}

fn events() -> Vec<Value> {
    let body = message();
    let mut start = body.clone();
    start["content"] = json!([]);
    start["stop_reason"] = Value::Null;
    start["usage"] = json!({"input_tokens":0,"output_tokens":0});
    vec![
        json!({"type":"message_start","message":start}),
        json!({"type":"content_block_start","index":0,"content_block":body["content"][0]}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"compaction"},"usage":body["usage"]}),
        json!({"type":"message_stop"}),
    ]
}

#[test]
fn native_stream_requires_closed_unique_blocks_and_authoritative_terminal() -> Result<()> {
    let control = Dispatch::new(None);
    control.record(|e| e.sent = true)?;
    for event in events() {
        control.observe_messages_event(&event)?;
    }
    assert_eq!(control.certainty(), super::super::Certainty::Observed);
    let evidence = control.evidence.lock().map_err(|_| bad("lock"))?;
    assert_eq!(
        evidence.usage.as_ref().map(|u| u["total_tokens"].clone()),
        Some(json!(116))
    );
    assert_eq!(
        evidence.native.as_ref().map(|n| n.blocks.clone()),
        Some(vec![message()["content"][0].clone()])
    );
    drop(evidence);
    for mutated in [
        {
            let mut e = events();
            e.remove(2);
            e
        },
        {
            let mut e = events();
            e.insert(2, e[1].clone());
            e
        },
        {
            let mut e = events();
            e.insert(3,json!({"type":"content_block_delta","index":0,"delta":{"type":"compaction_delta","content":"late"}}));
            e
        },
        {
            let mut e = events();
            e.pop();
            e
        },
        {
            let mut e = events();
            e.push(json!({"type":"message_stop"}));
            e
        },
    ] {
        let control = Dispatch::new(None);
        control.record(|e| e.sent = true)?;
        for event in mutated {
            control.observe_messages_event(&event)?;
        }
        assert_eq!(control.certainty(), super::super::Certainty::Unconfirmed);
    }
    Ok(())
}

#[test]
fn count_estimate_variance_does_not_relax_body_or_authority_binding() {
    let before = super::super::Admission {
        target: "authority".into(),
        body: "body".into(),
        input_tokens: 100,
        safe_input: 1000,
        output_tokens: 100,
        backend: Some(crate::config::model::CompactionBackend::AnthropicOnDemand),
        estimated: true,
    };
    let mut after = before.clone();
    after.input_tokens = 103;
    assert!(before.permits(&after));
    after.body = "different".into();
    assert!(!before.permits(&after));
    after = before.clone();
    after.target = "different".into();
    assert!(!before.permits(&after));
    after = before.clone();
    after.input_tokens = 1001;
    assert!(!before.permits(&after));
}

#[test]
fn native_reply_cannot_borrow_responses_terminal_evidence() -> Result<()> {
    let admission = super::super::Admission {
        target: "authority".into(),
        body: "body".into(),
        input_tokens: 100,
        safe_input: 1000,
        output_tokens: 100,
        backend: Some(crate::config::model::CompactionBackend::AnthropicOnDemand),
        estimated: true,
    };
    let control = Dispatch::new(Some(admission));
    control.record(|evidence| evidence.sent = true)?;
    control.observe_native(
        200,
        &json!({"id":"wrong-wire","status":"completed","output":[]}),
    )?;
    assert_eq!(control.certainty(), super::super::Certainty::Unconfirmed);
    Ok(())
}

#[test]
fn compaction_delta_replaces_snapshot_and_preserves_omitted_opaque_metadata() -> Result<()> {
    for (content, metadata, expected) in [
        (json!("replacement"), None, json!("original-opaque")),
        (json!("replacement"), Some(Value::Null), Value::Null),
        (
            json!("replacement"),
            Some(json!("new-opaque")),
            json!("new-opaque"),
        ),
        (Value::Null, None, json!("original-opaque")),
    ] {
        let control = Dispatch::new(None);
        control.record(|evidence| evidence.sent = true)?;
        let mut stream = events();
        stream[1]["content_block"] =
            json!({"type":"compaction","content":null,"encrypted_content":null});
        stream.insert(2, json!({"type":"content_block_delta","index":0,"delta":{"type":"compaction_delta","content":"first snapshot","encrypted_content":"original-opaque"}}));
        let mut delta = json!({"type":"compaction_delta","content":content});
        if let Some(metadata) = metadata {
            delta["encrypted_content"] = metadata;
        }
        stream.insert(
            3,
            json!({"type":"content_block_delta","index":0,"delta":delta}),
        );
        for event in stream {
            control.observe_messages_event(&event)?;
        }
        assert_eq!(control.certainty(), super::super::Certainty::Observed);
        let evidence = control.evidence.lock().map_err(|_| bad("lock"))?;
        let reply = evidence
            .native
            .as_ref()
            .ok_or_else(|| bad("missing native reply"))?;
        assert_eq!(reply.blocks[0]["content"], content);
        assert_eq!(reply.blocks[0]["encrypted_content"], expected);
        assert_eq!(
            reply.memory(Kind::Threshold, Some(50_000)).is_ok(),
            !content.is_null()
        );
    }
    Ok(())
}
