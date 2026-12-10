//! Replayed Responses reasoning reaches only the credential that produced it.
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
