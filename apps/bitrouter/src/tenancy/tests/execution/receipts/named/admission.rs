//! Direct PUT authorization and feature admission against real published targets.
use super::*;
use crate::tenancy::tests::resources::pinned_attribution::with_published_target;
use bitrouter_ai::executions::{Protocol, Routing, conversion::Stage, deployment::Deployment};
use bitrouter_ai::tenancy::ordered::GenerationProtocol;

#[tokio::test]
async fn submit_checks_target_scope_and_leaves_incompatible_input_unclaimed() -> Result<()> {
    let sends = Arc::new(AtomicUsize::new(0));
    let calls = sends.clone();
    let provider = Router::new().route(
        "/v1/responses",
        post(move || {
            calls.fetch_add(1, Ordering::SeqCst);
            async { StatusCode::INTERNAL_SERVER_ERROR }
        }),
    );
    with_published_target(
        Default::default(),
        provider,
        GenerationProtocol::Responses,
        false,
        |_| {},
        async |client, template, targets| {
            let mut request = template.clone();
            request.input.protocol = Protocol::ChatCompletions;
            request.input.body = serde_json::from_value(json!({
                "model":"pinned-route","messages":[{"role":"user","content":"hello"}],"stop":["end"]
            }))?;
            let mut outside = Deployment::decode(&targets[1])?;
            outside.tenant = "another-tenant".try_into()?;
            let mut stale = Deployment::decode(&targets[0])?;
            stale.configuration = "unavailable-revision".try_into()?;
            for references in [
                vec![stale.encode()?, outside.encode()?],
                vec![targets[0].clone(), outside.encode()?],
                vec![outside.encode()?, targets[0].clone()],
            ] {
                request.routing = Some(Routing::Targets {
                    targets: references,
                });
                let rejected = client.put_execution("preflight", &request, None).await;
                ensure!(matches!(rejected, Err(ExecutionError::Service(e)) if e.status == 403));
            }

            request.routing = Some(Routing::Targets {
                targets: targets.to_vec(),
            });
            let Err(ExecutionError::Service(rejected)) =
                client.put_execution("preflight", &request, None).await
            else {
                anyhow::bail!("expected an admission refusal");
            };
            ensure!(rejected.status == 422);
            let error = rejected.body.context("missing refusal")?.error;
            ensure!(
                error.stage == Stage::RequestConversion && error.code == "request_unrepresentable"
            );
            ensure!(error.attempt_id.is_none() && error.upstream_status.is_none());
            let absent = client.get_execution("preflight").await;
            ensure!(matches!(absent, Err(ExecutionError::Service(e)) if e.status == 404));
            ensure!(sends.load(Ordering::SeqCst) == 0);
            request.routing = template.routing.clone();
            request.input.body = serde_json::from_value(json!({
                "model":"pinned-route","messages":[{"role":"user","content":"hello"}]
            }))?;
            let Submitted::Opened(mut events) =
                client.put_execution("preflight", &request, None).await?
            else {
                anyhow::bail!("corrected input should claim the original ID");
            };
            let mut receipt = None;
            while let Some(event) = tokio::time::timeout(TIMEOUT, events.next()).await? {
                if let Event::Receipt(facts) = event? {
                    receipt = Some(facts);
                }
            }
            ensure!(receipt.is_some_and(|r| r.attempts.len() == 1));
            ensure!(sends.load(Ordering::SeqCst) == 1);
            Ok(())
        },
    )
    .await
}

#[tokio::test]
async fn stream_only_deployment_refuses_buffered_input_before_claiming_or_sending() -> Result<()> {
    use crate::tenancy::tests::resources::pinned_attribution::with_published_provider;
    let sends = Arc::new(AtomicUsize::new(0));
    let calls = sends.clone();
    let provider = Router::new().fallback(move || {
        calls.fetch_add(1, Ordering::SeqCst);
        async { StatusCode::INTERNAL_SERVER_ERROR }
    });
    with_published_provider(Default::default(), provider, GenerationProtocol::Responses, false, ("openai-codex", json!({})), |_| {}, async |client, template, _| {
        let mut request = template.clone();
        for stream in [None, Some(false)] {
            let mut body = json!({"model":"pinned-route", "input":"hello"});
            if let Some(stream) = stream { body["stream"] = json!(stream); }
            request.input.body = serde_json::from_value(body)?;
            let rejected = client.put_execution("codex", &request, None).await;
            ensure!(matches!(rejected, Err(ExecutionError::Service(e)) if e.status == 422
                && e.body.as_ref().is_some_and(|api| api.error.code == "request_unrepresentable")));
        }
        ensure!(matches!(client.get_execution("codex").await, Err(ExecutionError::Service(e)) if e.status == 404));
        ensure!(sends.load(Ordering::SeqCst) == 0);
        request.input.body = serde_json::from_value(json!({
            "model":"pinned-route", "input":"hello", "stream":true
        }))?;
        ensure!(matches!(client.put_execution("codex", &request, None).await?, Submitted::Opened(_)));
        Ok(())
    }).await
}

/// `2026-10-21` keeps its own identity and request rules, then reaches the
/// provider as `2023-06-01`, which every admitted request means the same under.
#[tokio::test]
async fn messages_version_2026_10_21_is_checked_then_sent_as_2023_06_01() -> Result<()> {
    let reply = serde_json::to_string(&json_response("messages", full_usage("messages"))?)?;
    let mut h = Harness::with_reply("messages", StatusCode::OK, reply, false, None).await?;
    let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
    let submission = |body: &Value| -> Result<Submission> {
        Ok(serde_json::from_value(json!({
            "spec_version": bitrouter_ai::executions::SPEC_VERSION,
            "routing": {"policy": h.revision.revision_id},
            "input": {"protocol": "messages", "body": body}
        }))?)
    };
    let version = |version: &str| MessagesHeaders {
        version: Some(version.into()),
        beta: Vec::new(),
    };
    let refused = |result: &std::result::Result<Submitted, ExecutionError>, code: &str| {
        matches!(result, Err(ExecutionError::Service(error))
            if error.status == 422
                && error.body.as_ref().is_some_and(|body| body.error.code == code))
    };
    let mut sampled = h.request.clone();
    sampled["temperature"] = json!(1);
    let request = submission(&h.request)?;
    ensure!(refused(
        &client
            .put_execution(
                "ex_version",
                &submission(&sampled)?,
                Some(&version("2026-10-21"))
            )
            .await,
        "invalid_native_input"
    ));
    ensure!(refused(
        &client
            .put_execution("ex_version", &request, Some(&version("2027-01-01")))
            .await,
        "unsupported_input"
    ));
    ensure!(h.calls.load(Ordering::SeqCst) == 0);

    let Submitted::Opened(mut stream) = client
        .put_execution("ex_version", &request, Some(&version(" 2026-10-21 ")))
        .await?
    else {
        anyhow::bail!("expected the first 2026-10-21 submission");
    };
    tokio::time::timeout(TIMEOUT, h.received.recv())
        .await?
        .context("provider request")?;
    while tokio::time::timeout(TIMEOUT, stream.next())
        .await?
        .is_some()
    {}
    ensure!(
        h.received_messages_headers
            .lock()
            .await
            .get_all("anthropic-version")
            .iter()
            .eq(["2023-06-01"])
    );
    // The submitted value stays in the identity: the same body under the
    // version Core forwarded is different content for this ID.
    let conflict = client
        .put_execution("ex_version", &request, Some(&version("2023-06-01")))
        .await;
    ensure!(matches!(conflict, Err(ExecutionError::Service(error))
        if error.status == 409
            && error.body.as_ref().is_some_and(|body| body.error.code == "id_conflict")));
    ensure!(h.calls.load(Ordering::SeqCst) == 1);
    h.fixture.service.shutdown().await?;
    Ok(())
}
