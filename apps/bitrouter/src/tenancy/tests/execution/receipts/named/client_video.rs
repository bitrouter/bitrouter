//! Caller-addressed, one-generation turns reuse existing reasoning provenance.
use super::*;
use crate::tenancy::tests::execution::video_client as flow;

async fn harness(stream: bool) -> Result<Harness> {
    let sequence = Arc::new(AtomicUsize::new(0));
    let body: Script = Arc::new(move || {
        let step = sequence.fetch_add(1, Ordering::SeqCst) + 1;
        axum::body::Body::from(flow::encode(&flow::response(step), stream))
    });
    Harness::with_storage(
        "responses",
        StatusCode::OK,
        String::new(),
        stream,
        None,
        false,
        (
            crate::telemetry::receipt_latency::Sink::default(),
            None,
            None,
            Some(Scripted {
                body,
                progress_floor_secs: None,
                model: Some(
                    json!({"id":"model-a","capabilities":["tools","video_input"],
                "compatibility":{"responses":{"client_video":true}}}),
                ),
            }),
        ),
    )
    .await
}

async fn turn(
    h: &mut Harness,
    id: &str,
    input: Value,
    expected: bitrouter_ai::executions::FinishReason,
) -> Result<Value> {
    h.request["input"] = input;
    let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
    let submission: Submission = serde_json::from_value(json!({
        "spec_version":bitrouter_ai::executions::SPEC_VERSION,"routing":{"policy":h.revision.revision_id},
        "input":{"protocol":"responses","body":h.request}
    }))?;
    let Submitted::Opened(mut events) = client.put_execution(id, &submission, None).await? else {
        anyhow::bail!("new client video execution required");
    };
    let sent = tokio::time::timeout(TIMEOUT, h.received.recv())
        .await?
        .context("provider request")?;
    let mut receipt = None;
    while let Some(event) = tokio::time::timeout(TIMEOUT, events.next()).await? {
        if let Event::Receipt(value) = event? {
            receipt = Some(value);
        }
    }
    let receipt = receipt.context("committed receipt")?;
    ensure!(
        receipt.state == bitrouter_ai::executions::Outcome::Succeeded,
        "{receipt:?}"
    );
    ensure!(
        receipt.attempts.len() == 1,
        "client video invoked more than one generation"
    );
    ensure!(
        receipt.attempts[0].finish_reason == Some(expected),
        "{receipt:?}"
    );
    ensure!(sent["model"] == "model-a" && sent["store"] == false);
    Ok(sent)
}

#[tokio::test]
async fn named_client_video_does_not_admit_hosted_history_files_or_stored_parent_ids() -> Result<()>
{
    let h = harness(false).await?;
    let mut cases = Vec::new();
    let mut hosted = flow::request(false, false);
    hosted["tools"] = json!([{"type":"video_read","execution":"server"}]);
    hosted["input"] = json!([{"role":"user","content":[{"type":"input_video_reference","execution":"server","file_id":"file-other"}]}]);
    cases.push(hosted);
    let mut undeclared = flow::request(false, false);
    undeclared["tools"] = json!([]);
    undeclared["input"] = json!([{"type":"video_metadata_call","id":"server-item","call_id":"server-call","execution":"server","file_id":"file-other"}]);
    cases.push(undeclared);
    let mut provider_file = flow::request(false, false);
    provider_file["input"][0]["content"]
        .as_array_mut()
        .context("content")?
        .push(json!({"type":"input_file","file_id":"file-other"}));
    cases.push(provider_file);
    let mut previous = flow::request(false, false);
    previous["previous_response_id"] = "resp-other".into();
    cases.push(previous);
    let mut namespace = flow::request(false, false);
    namespace["input"] = "hello".into();
    namespace["tools"] = json!([{"type":"namespace","name":"nested","tools":[{"type":"video_read","execution":"client"}]}]);
    cases.push(namespace);
    let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
    for (index, body) in cases.into_iter().enumerate() {
        let submission: Submission = serde_json::from_value(json!({
            "spec_version":bitrouter_ai::executions::SPEC_VERSION,"routing":{"policy":h.revision.revision_id},
            "input":{"protocol":"responses","body":body}
        }))?;
        let result = client
            .put_execution(&format!("ex_client_refused_{index}"), &submission, None)
            .await;
        ensure!(
            matches!(result,Err(ExecutionError::Service(error)) if (400..500).contains(&error.status))
        );
        ensure!(h.calls.load(Ordering::SeqCst) == 0);
    }
    h.fixture.service.shutdown().await?;
    Ok(())
}

async fn record_foreign_reasoning(h: &Harness) -> Result<()> {
    let target = crate::tenancy::receipts::journal::project_target(
        &h.fixture.installation,
        &h.route,
        &h.slot,
        "mock",
        "model-a",
        None,
    )?;
    crate::tenancy::executions::provenance::record(
        &h.fixture.db,
        &crate::tenancy::receipts::owner::Identity {
            installation: h.fixture.installation.clone(),
            tenant: "tenant-other".try_into()?,
            principal: "principal-other".try_into()?,
            execution: "execution-other".try_into()?,
            correlation: "ex_client_foreign_origin".try_into()?,
            revision: "revision-other".try_into()?,
            named: true,
            ordered: None,
        },
        &[crate::tenancy::executions::provenance::Produced {
            digest: crate::tenancy::executions::provenance::digest("foreign-video-opaque"),
            origin: crate::tenancy::executions::provenance::Origin::of(&target),
        }],
        chrono::Utc::now(),
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn named_client_video_full_history_replays_only_proven_encrypted_reasoning_json_and_sse()
-> Result<()> {
    for stream in [false, true] {
        let mut h = harness(stream).await?;
        h.request = flow::request(stream, false);
        let mut history = h.request["input"].as_array().context("input")?.clone();
        for step in 1..=3 {
            let expected = if step < 3 {
                bitrouter_ai::executions::FinishReason::ToolCalls
            } else {
                bitrouter_ai::executions::FinishReason::Stop
            };
            let sent = turn(
                &mut h,
                &format!("ex_client_video_{step}"),
                json!(history),
                expected,
            )
            .await
            .with_context(|| format!("stream={stream}, client generation{step}"))?;
            ensure!(h.calls.load(Ordering::SeqCst) == step);
            let wire = sent["input"].as_array().context("forwarded input")?;
            if step >= 2 {
                ensure!(
                    wire.iter().any(|item| item["type"] == "reasoning"
                        && item["encrypted_content"] == "video-opaque-1"),
                    "producing reasoning was dropped rather than proven: {sent}"
                );
            }
            if step == 3 {
                ensure!(wire.iter().any(|item| item["type"] == "reasoning"
                    && item["encrypted_content"] == "video-opaque-2"));
            }
            if step < 3 {
                history.extend(flow::output(step));
                history.push(flow::result(step));
            }
        }
        let mut unknown = history.clone();
        for item in &mut unknown {
            if item["encrypted_content"] == "video-opaque-1" {
                item["encrypted_content"] = "unproven-video-opaque".into();
            }
        }
        let sent = turn(
            &mut h,
            "ex_client_video_unknown",
            json!(unknown),
            bitrouter_ai::executions::FinishReason::Stop,
        )
        .await?;
        ensure!(
            !sent["input"].to_string().contains("unproven-video-opaque"),
            "unknown provenance was authorized"
        );
        ensure!(h.calls.load(Ordering::SeqCst) == 4);
        record_foreign_reasoning(&h).await?;
        let mut foreign = history;
        for item in &mut foreign {
            if item["encrypted_content"] == "video-opaque-1" {
                item["encrypted_content"] = "foreign-video-opaque".into();
            }
        }
        let sent = turn(
            &mut h,
            "ex_client_video_foreign",
            json!(foreign),
            bitrouter_ai::executions::FinishReason::Stop,
        )
        .await?;
        ensure!(
            !sent["input"].to_string().contains("foreign-video-opaque"),
            "foreign tenant provenance was authorized"
        );
        ensure!(h.calls.load(Ordering::SeqCst) == 5);
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}
