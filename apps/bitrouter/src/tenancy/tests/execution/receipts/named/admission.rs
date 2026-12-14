//! Preflight disclosure and feature admission against real published targets.
use super::*;
use crate::tenancy::tests::resources::pinned_attribution::with_published_target;
use bitrouter_ai::executions::{Protocol, Routing, conversion::Stage, deployment::Deployment};
use bitrouter_ai::tenancy::ordered::GenerationProtocol;

#[tokio::test]
async fn preflight_checks_all_owners_and_preserves_an_unclaimed_id_on_refusal() -> Result<()> {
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
                let rejected = client.preflight_execution(&request, None).await;
                ensure!(matches!(rejected, Err(ExecutionError::Service(e)) if e.status == 403));
            }

            request.routing = Some(Routing::Targets {
                targets: targets.to_vec(),
            });
            let preview = client.preflight_execution(&request, None).await?;
            ensure!(preview.results.len() == targets.len());
            for (eligibility, reference) in preview.results.iter().zip(targets) {
                ensure!(!eligibility.eligible && eligibility.deployment == *reference);
                ensure!(eligibility.target_protocol == Protocol::Responses);
                let error = eligibility.error.as_ref().context("missing refusal")?;
                ensure!(
                    error.stage == Stage::RequestConversion
                        && error.code == "request_unrepresentable"
                );
                ensure!(error.attempt_id.is_none() && error.upstream_status.is_none());
            }
            let rejected = client.put_execution("preflight", &request, None).await;
            ensure!(
                matches!(rejected, Err(ExecutionError::Service(e)) if e.status == 422
                && e.body.as_ref().is_some_and(|api| api.error.code == "request_unrepresentable"))
            );
            let absent = client.get_execution("preflight").await;
            ensure!(matches!(absent, Err(ExecutionError::Service(e)) if e.status == 404));
            ensure!(sends.load(Ordering::SeqCst) == 0);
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
    with_published_provider(Default::default(), provider, GenerationProtocol::Responses, false, "openai-codex", |_| {}, async |client, template, _| {
        let mut request = template.clone();
        for stream in [None, Some(false), Some(true)] {
            let mut body = json!({"model":"pinned-route", "input":"hello"});
            if let Some(stream) = stream { body["stream"] = json!(stream); }
            request.input.body = serde_json::from_value(body)?;
            let preview = client.preflight_execution(&request, None).await?;
            let row = &preview.results[0];
            if stream == Some(true) {
                ensure!(row.eligible);
            } else {
                ensure!(!row.eligible && row.error.as_ref().is_some_and(|e| e.code == "request_unrepresentable"));
                let rejected = client.put_execution("buffered-codex", &request, None).await;
                ensure!(matches!(rejected, Err(ExecutionError::Service(e)) if e.status == 422));
            }
        }
        ensure!(matches!(client.get_execution("buffered-codex").await, Err(ExecutionError::Service(e)) if e.status == 404));
        ensure!(sends.load(Ordering::SeqCst) == 0);
        Ok(())
    }).await
}
