//! Inline Responses reasoning and credential-bound encrypted replay.
use super::*;

const LOOKUP: &str = r#"[{"type":"function","name":"lookup","description":"Look up a fact","parameters":{"type":"object","properties":{"q":{"type":"string"}},"required":["q"]}}]"#;

/// A provider turn that reasons with encrypted content, then calls `lookup`.
fn reasoning_reply() -> Result<String> {
    Ok(serde_json::to_string(&json!({
        "id":"resp_reasoning","object":"response","created_at":0,"status":"completed",
        "model":"model-a","usage":full_usage("responses"),
        "output":[
            {"id":"rs_1","type":"reasoning","summary":[],"encrypted_content":"opaque-1"},
            {"id":"fc_1","type":"function_call","status":"completed","call_id":"call_1",
             "name":"lookup","arguments":"{\"q\":\"capital\"}"}
        ]
    }))?)
}

/// Submit one turn, wait for its committed receipt and return the provider request.
async fn turn(h: &mut Harness, id: &str, input: Value) -> Result<(Value, Submission)> {
    h.request["input"] = input;
    let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
    let submission: Submission = serde_json::from_value(json!({
        "spec_version": bitrouter_ai::executions::SPEC_VERSION,
        "routing": {"policy": h.revision.revision_id},
        "input": {"protocol": "responses", "body": h.request}
    }))?;
    let Submitted::Opened(mut stream) = client.put_execution(id, &submission, None).await? else {
        anyhow::bail!("expected first submission of {id}");
    };
    let sent = tokio::time::timeout(TIMEOUT, h.received.recv())
        .await?
        .context("provider request")?;
    let mut receipt = None;
    while let Some(event) = tokio::time::timeout(TIMEOUT, stream.next()).await? {
        if let Event::Receipt(committed) = event? {
            receipt = Some(committed);
        }
    }
    let receipt = receipt.context("committed receipt")?;
    ensure!(
        receipt.state == bitrouter_ai::executions::Outcome::Succeeded,
        "{id}: {receipt:?}"
    );
    Ok((sent, submission))
}

#[tokio::test]
async fn named_responses_forwards_inline_reasoning_and_tool_history_without_item_id() -> Result<()>
{
    let mut h =
        Harness::with_reply("responses", StatusCode::OK, reasoning_reply()?, false, None).await?;
    h.request["tools"] = serde_json::from_str(LOOKUP)?;
    let content = json!([{"type":"reasoning_text","text":"Look up the capital."}]);
    let call = json!({"type":"function_call","call_id":"call_1","name":"lookup","arguments":"{}"});
    let result = json!({"type":"function_call_output","call_id":"call_1","output":"Paris"});
    let reasoning = json!({"type":"reasoning","id":"rs_step","summary":[],"content":content});
    let (sent, _) = turn(&mut h, "ex_inline", json!([reasoning, call, result])).await?;
    ensure!(
        sent["input"]
            == json!([
                {"type":"reasoning","summary":[],"content":content}, call, result
            ])
    );
    h.fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn codex_second_turn_replays_reasoning_to_its_producing_credential() -> Result<()> {
    let mut h =
        Harness::with_reply("responses", StatusCode::OK, reasoning_reply()?, false, None).await?;
    h.request["store"] = json!(false);
    h.request["include"] = json!(["reasoning.encrypted_content"]);
    h.request["tools"] = serde_json::from_str(LOOKUP)?;
    let user = json!({"type":"message","role":"user","content":[{"type":"input_text","text":"What is the capital?"}]});
    turn(&mut h, "ex_turn_1", json!([user])).await?;

    // Codex sends the reasoning without its ID, the call and its output.
    let reasoning = json!({"type":"reasoning","summary":[],"encrypted_content":"opaque-1"});
    let history = json!([
        user,
        reasoning,
        {"type":"function_call","call_id":"call_1","name":"lookup","arguments":"{\"q\":\"capital\"}"},
        {"type":"function_call_output","call_id":"call_1","output":"Paris"}
    ]);
    let (sent, submission) = turn(&mut h, "ex_turn_2", history.clone()).await?;
    ensure!(
        sent["input"][1] == reasoning,
        "not replayed verbatim: {sent}"
    );
    ensure!(sent["input"][2]["type"] == "function_call" && sent["input"][2].get("id").is_none());
    ensure!(sent["store"] == json!(false));
    ensure!(h.calls.load(Ordering::SeqCst) == 2);

    // Identity is the submitted body: the same body is the same execution.
    let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
    ensure!(matches!(
        client.put_execution("ex_turn_2", &submission, None).await?,
        Submitted::Existing
    ));
    ensure!(h.calls.load(Ordering::SeqCst) == 2);

    // Reasoning no credential of this tenant produced is dropped, not refused.
    let mut unknown = history;
    unknown[1]["encrypted_content"] = json!("opaque-other");
    let (sent, _) = turn(&mut h, "ex_turn_3", unknown).await?;
    let input = sent["input"].as_array().context("input")?;
    ensure!(
        input.len() == 3 && input.iter().all(|item| item["type"] != "reasoning"),
        "unknown reasoning forwarded: {sent}"
    );
    ensure!(h.calls.load(Ordering::SeqCst) == 3);
    h.fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn another_tenants_reasoning_origin_is_not_used() -> Result<()> {
    let mut h =
        Harness::with_reply("responses", StatusCode::OK, reasoning_reply()?, false, None).await?;
    // Another tenant recorded this content with the same credential slot.
    ensure!(h.fixture.tenant.as_str() != "tenant-other");
    let route_credential = crate::tenancy::receipts::journal::project_target(
        &h.fixture.installation,
        &h.route,
        &h.slot,
        "mock",
        "model-a",
        None,
    )?;
    let shared = (
        h.fixture.db.clone(),
        h.fixture.installation.clone(),
        crate::tenancy::executions::provenance::Origin::of(&route_credential),
    );
    let record = move |tenant: bitrouter_ai::tenancy::identity::TenantId| {
        let (db, installation, origin) = shared.clone();
        async move {
            crate::tenancy::executions::provenance::record(
                &db,
                &crate::tenancy::receipts::owner::Identity {
                    installation,
                    tenant,
                    principal: "principal".try_into()?,
                    execution: "execution".try_into()?,
                    correlation: "ex_other".try_into()?,
                    revision: "revision".try_into()?,
                    named: true,
                    ordered: None,
                },
                &[crate::tenancy::executions::provenance::Produced {
                    digest: crate::tenancy::executions::provenance::digest("opaque-1"),
                    origin,
                }],
                chrono::Utc::now(),
            )
            .await?;
            Ok::<_, anyhow::Error>(())
        }
    };
    record("tenant-other".try_into()?).await?;
    h.request["store"] = json!(false);
    let input = json!([
        {"type":"message","role":"user","content":[{"type":"input_text","text":"Hello"}]},
        {"type":"reasoning","summary":[],"encrypted_content":"opaque-1"},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"Again"}]}
    ]);
    let (sent, _) = turn(&mut h, "ex_isolated", input.clone()).await?;
    ensure!(
        !sent["input"].to_string().contains("opaque-1"),
        "another tenant's origin was used: {sent}"
    );
    // The same origin recorded for this tenant is used.
    record(h.fixture.tenant.clone()).await?;
    let (sent, _) = turn(&mut h, "ex_owned", input).await?;
    ensure!(
        sent["input"][1]["encrypted_content"] == "opaque-1",
        "{sent}"
    );
    h.fixture.service.shutdown().await?;
    Ok(())
}

/// The `reasoning_reply` turn as a Responses event stream. The first call
/// holds its transport open after `response.completed` until `release` gets a
/// permit, so its receipt cannot commit before then.
fn held_reasoning_stream(release: Arc<Semaphore>) -> Result<Script> {
    let reasoning =
        json!({"id":"rs_1","type":"reasoning","summary":[],"encrypted_content":"opaque-1"});
    let call = json!({"id":"fc_1","type":"function_call","status":"completed","call_id":"call_1",
        "name":"lookup","arguments":"{\"q\":\"capital\"}"});
    let response = json!({"id":"resp_reasoning","object":"response","created_at":0,
        "status":"completed","model":"model-a","usage":full_usage("responses"),
        "output":[reasoning, call]});
    let body = [
        json!({"type":"response.created","response":{"id":"resp_reasoning","status":"in_progress"}}),
        json!({"type":"response.output_item.added","output_index":0,
            "item":{"id":"rs_1","type":"reasoning","summary":[]}}),
        json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
        json!({"type":"response.output_item.added","output_index":1,
            "item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"lookup","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","output_index":1,"item_id":"fc_1",
            "delta":"{\"q\":\"capital\"}"}),
        json!({"type":"response.output_item.done","output_index":1,"item":call}),
        json!({"type":"response.completed","response":response}),
    ]
    .iter()
    .map(|event| {
        Ok(format!(
            "event: {}\ndata: {}\n\n",
            event["type"].as_str().context("event type")?,
            serde_json::to_string(event)?
        ))
    })
    .collect::<Result<String>>()?;
    let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
    Ok(Arc::new(move || {
        let held = first.swap(false, Ordering::SeqCst).then(|| release.clone());
        let frames = futures::stream::iter([Ok::<_, std::io::Error>(axum::body::Bytes::from(
            body.clone(),
        ))]);
        let end = futures::stream::once(async move {
            if let Some(release) = held {
                drop(release.acquire().await);
            }
        })
        .filter_map(|()| async { None::<std::result::Result<axum::body::Bytes, std::io::Error>> });
        axum::body::Body::from_stream(frames.chain(end))
    }))
}

#[tokio::test]
async fn a_turn_sent_before_its_producer_receipt_commits_still_replays() -> Result<()> {
    let release = Arc::new(Semaphore::new(0));
    let mut h = Harness::scripted(
        "responses",
        held_reasoning_stream(release.clone())?,
        None,
        None,
    )
    .await?;
    h.request["store"] = json!(false);
    h.request["include"] = json!(["reasoning.encrypted_content"]);
    h.request["tools"] = serde_json::from_str(LOOKUP)?;
    let user = json!({"type":"message","role":"user","content":[{"type":"input_text","text":"What is the capital?"}]});
    let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
    let submission = |input: Value| -> Result<Submission> {
        let mut body = h.request.clone();
        body["input"] = input;
        Ok(serde_json::from_value(json!({
            "spec_version": bitrouter_ai::executions::SPEC_VERSION,
            "routing": {"policy": h.revision.revision_id},
            "input": {"protocol": "responses", "body": body}
        }))?)
    };
    let Submitted::Opened(mut first) = client
        .put_execution("ex_stream_1", &submission(json!([user]))?, None)
        .await?
    else {
        anyhow::bail!("expected first submission");
    };
    tokio::time::timeout(TIMEOUT, h.received.recv())
        .await?
        .context("first provider request")?;
    // Codex starts its next turn as soon as it reads the native terminal.
    loop {
        match tokio::time::timeout(TIMEOUT, first.next()).await? {
            Some(Ok(Event::Output(frame)))
                if frame.event.as_deref() == Some("response.completed") =>
            {
                break;
            }
            Some(Ok(Event::Output(_))) => {}
            other => anyhow::bail!(
                "turn 1 ended before its native terminal: {:?}",
                other.is_some()
            ),
        }
    }
    let reasoning = json!({"type":"reasoning","summary":[],"encrypted_content":"opaque-1"});
    let history = json!([
        user,
        reasoning,
        {"type":"function_call","call_id":"call_1","name":"lookup","arguments":"{\"q\":\"capital\"}"},
        {"type":"function_call_output","call_id":"call_1","output":"Paris"}
    ]);
    let Submitted::Opened(mut second) = client
        .put_execution("ex_stream_2", &submission(history)?, None)
        .await?
    else {
        anyhow::bail!("expected second submission");
    };
    // Turn 2 waits for turn 1's receipt instead of dropping the item.
    ensure!(
        tokio::time::timeout(Duration::from_millis(300), h.received.recv())
            .await
            .is_err(),
        "turn 2 dispatched before turn 1's receipt committed"
    );
    release.add_permits(1);
    let sent = tokio::time::timeout(TIMEOUT, h.received.recv())
        .await?
        .context("second provider request")?;
    ensure!(sent["input"][1] == reasoning, "not replayed: {sent}");
    for stream in [&mut first, &mut second] {
        let mut receipt = None;
        while let Some(event) = tokio::time::timeout(TIMEOUT, stream.next()).await? {
            if let Event::Receipt(committed) = event? {
                receipt = Some(committed);
            }
        }
        let receipt = receipt.context("committed receipt")?;
        ensure!(
            receipt.state == bitrouter_ai::executions::Outcome::Succeeded,
            "{receipt:?}"
        );
    }
    ensure!(h.calls.load(Ordering::SeqCst) == 2);
    h.fixture.service.shutdown().await?;
    Ok(())
}
