//! Failure evidence on a Control-published singleton `routing.targets`
//! deployment, with the actual upstream send count.
use super::*;
use bitrouter_ai::control::{
    Version,
    credentials::{CredentialPut, CredentialSource},
};
use bitrouter_ai::executions::{FailureClass, Outcome, Receipt, Routing, State, Submission};
use bitrouter_ai::tenancy::identity::ResourceId;
use bitrouter_sdk::control::ControlClient;
use bitrouter_sdk::gateway::{
    GatewayClient,
    executions::{Event, Submitted},
};
use futures::StreamExt as _;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

const CHUNK: &str = "data: {\"id\":\"chatcmpl-pinned\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"model-a\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hel\"},\"finish_reason\":null}]}\n\n";
const REST: &str = concat!(
    "data: {\"id\":\"chatcmpl-pinned\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"model-a\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: {\"id\":\"chatcmpl-pinned\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"model-a\",\"choices\":[],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":1,\"total_tokens\":5}}\n\n",
    "data: [DONE]\n\n",
);
const TIMEOUT: Duration = Duration::from_secs(15);

/// One scripted upstream response per call, in submission order.
fn provider(calls: Arc<AtomicUsize>) -> axum::Router {
    use axum::response::IntoResponse as _;
    axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move || {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            async move {
                let stream = |body: axum::body::Body| {
                    ([("content-type", "text/event-stream")], body).into_response()
                };
                match call {
                    // Response headers arrive only after the progress floor.
                    0 => {
                        tokio::time::sleep(Duration::from_secs(3)).await;
                        stream(axum::body::Body::from(CHUNK))
                    }
                    1 => (
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                        axum::Json(serde_json::json!({"error":{"message":"seller fault","type":"server_error"}})),
                    )
                        .into_response(),
                    // The native terminal arrives, then EOF waits past the floor.
                    _ => stream(axum::body::Body::from_stream(async_stream::stream! {
                        yield Ok::<_, std::io::Error>(axum::body::Bytes::from_static(CHUNK.as_bytes()));
                        yield Ok(axum::body::Bytes::from_static(REST.as_bytes()));
                        tokio::time::sleep(Duration::from_millis(2500)).await;
                    })),
                }
            }
        }),
    )
}

/// Submit, read to EOF, and check the inline receipt against `GET`.
pub(super) async fn run(
    client: &GatewayClient,
    id: &str,
    submission: &Submission,
) -> Result<Receipt> {
    let Submitted::Opened(mut stream) = client.put_execution(id, submission, None).await? else {
        anyhow::bail!("expected a new execution");
    };
    let mut inline = None;
    while let Some(item) = tokio::time::timeout(TIMEOUT, stream.next()).await? {
        match item {
            Ok(Event::ExecutionError(_)) => {}
            Ok(Event::SourceEvidence(_)) => anyhow::bail!("unrequested private source evidence"),
            Ok(Event::Receipt(receipt)) => inline = Some(*receipt),
            Ok(Event::Output(_)) => {}
            Err(_) => break,
        }
    }
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        let view = client.get_execution(id).await?;
        if view.ended_at.is_some() {
            let receipt = view.receipt.context("terminal receipt")?;
            ensure!(inline.as_ref().is_none_or(|inline| inline == &receipt));
            return Ok(receipt);
        }
        ensure!(tokio::time::Instant::now() < deadline, "{id} not settled");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Publish a two-target `protocol` deployment through Control, whose provider
/// speaks the same protocol, adjusting its configuration with `configure`,
/// then run `check` against its targets with a native `protocol` request.
pub(in crate::tenancy::tests) async fn with_published_target(
    config: crate::config::tenancy::TenancyConfig,
    router: axum::Router,
    protocol: bitrouter_ai::tenancy::ordered::GenerationProtocol,
    streaming: bool,
    configure: impl FnOnce(&mut bitrouter_ai::tenancy::configuration::ConfigurationPut),
    check: impl AsyncFnOnce(&GatewayClient, &Submission, &[String]) -> Result<()>,
) -> Result<()> {
    with_published_provider(
        config,
        router,
        protocol,
        streaming,
        ("mock", serde_json::json!({})),
        configure,
        check,
    )
    .await
}

pub(in crate::tenancy::tests) async fn with_published_provider(
    config: crate::config::tenancy::TenancyConfig,
    router: axum::Router,
    protocol: bitrouter_ai::tenancy::ordered::GenerationProtocol,
    streaming: bool,
    (provider, compatibility): (&str, serde_json::Value),
    configure: impl FnOnce(&mut bitrouter_ai::tenancy::configuration::ConfigurationPut),
    check: impl AsyncFnOnce(&GatewayClient, &Submission, &[String]) -> Result<()>,
) -> Result<()> {
    let wire = serde_json::to_value(protocol)?;
    let home = tempfile::tempdir()?;
    let fixture = owned_fixture(home.path(), &config).await?;
    let token = "o".repeat(32);
    let discovery_token = "d".repeat(32);
    let server = control_server(home.path(), &fixture.service, &token, &discovery_token).await?;
    let endpoint = format!("http://{}", server.listen());
    let shutdown = tokio_util::sync::CancellationToken::new();
    let _cleanup = shutdown.clone().drop_guard();
    let serving = tokio::spawn(server.serve_with_shutdown(shutdown.clone().cancelled_owned()));
    let control = ControlClient::new(&endpoint, &token)?;

    let slot: ResourceId = "slot".try_into()?;
    control
        .put_upstream_credential(
            &fixture.tenant,
            &slot,
            &CredentialPut {
                spec_version: Version::Beta3,
                installation_id: fixture.installation.clone(),
                operation_id: "create-slot".try_into()?,
                expected_revision: None,
                source: CredentialSource::Secret("PINNED_PROVIDER_SECRET".into()),
            },
        )
        .await?;
    let credential = control
        .upstream_credential_head(&fixture.installation, &fixture.tenant, &slot)
        .await?
        .reference;

    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let upstream_base = format!("http://{}/v1", upstream.local_addr()?);
    let _upstream = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(upstream, router).await
    }));

    let route_id: ResourceId = "pinned-route".try_into()?;
    let route = control
        .put_route(
            &fixture.tenant,
            &route_id,
            &bitrouter_ai::control::resources::ResourceWrite {
                operation_id: "put-route".try_into()?,
                installation_id: fixture.installation.clone(),
                expected_revision: None,
                definition: Definition::Route {
                    routing: serde_json::json!({
                        "providers": {(provider): {"api_base": upstream_base, "api_protocol": [{"*": wire}], "models": [
                            {"id": "model-a", "compatibility": compatibility},
                            {"id": "model-b", "compatibility": compatibility}
                        ]}},
                        "models": {"pinned-chain": {"strategy": "priority", "endpoints": [
                            {"provider":provider,"service_id":"model-a"},
                            {"provider":provider,"service_id":"model-b"}
                        ]}}
                    }),
                    selector: "pinned-chain".into(),
                    policy: None,
                    credentials: vec![bitrouter_ai::tenancy::resources::CredentialBinding {
                        provider: provider.into(),
                        account: "default".into(),
                        credential,
                    }],
                },
            },
        )
        .await?;
    let route_ref = ResourceRef {
        owner_kind: OwnerKind::Tenant,
        owner_id: fixture.tenant.as_str().try_into()?,
        resource_kind: ResourceKind::Route,
        resource_id: route_id.clone(),
        revision_id: route.resource_revision.context("route revision")?,
    };
    let mut configuration = fixture.configuration_input("publish-pinned")?;
    configuration.document.routes = vec![route_ref];
    configure(&mut configuration);
    let published = control
        .publish_deployment(
            &fixture.tenant,
            &route_id,
            &bitrouter_ai::control::deployment::DeploymentPut {
                configuration,
                protocol,
            },
        )
        .await?;
    let [first, _] = published.deployment_refs.as_slice() else {
        anyhow::bail!("expected two distinct published targets");
    };
    let active = control
        .active_revision(&fixture.installation, &fixture.tenant)
        .await?;
    control
        .activate(
            &fixture.tenant,
            &bitrouter_ai::tenancy::configuration::Activation {
                operation_id: "activate-pinned".try_into()?,
                installation_id: fixture.installation.clone(),
                expected_authority_revision: active.authority_revision,
                expected_active_revision: active.revision_id,
                revision_id: published.revision_id.clone(),
            },
        )
        .await?;

    let tenant_token = fixture
        .issue("pinned-executor")
        .await?
        .secret
        .context("tenant token")?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let gateway = format!("http://{}", listener.local_addr()?);
    let inference =
        crate::tenancy::http::inference_router(axum::Router::new(), fixture.service.clone());
    fixture
        .service
        .dispatch_test_ready
        .store(true, std::sync::atomic::Ordering::Release);
    let _inference = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(listener, inference).await
    }));
    let client = GatewayClient::new(&gateway, Some(&tenant_token))?;
    let submission: Submission = serde_json::from_value(serde_json::json!({
        "spec_version": "executions/1.0.0-beta.5",
        "routing": {"targets": [first]},
        "input": {"protocol": wire, "body": {
            "model": route_id,
            "messages": [{"role": "user", "content": "hello"}],
            "stream": streaming
        }}
    }))?;

    check(&client, &submission, &published.deployment_refs).await?;
    shutdown.cancel();
    serving.await??;
    fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn control_published_target_attributes_failures_with_one_send() -> Result<()> {
    let config = crate::config::tenancy::TenancyConfig {
        progress_floor_secs: Some(1),
        ..Default::default()
    };
    let calls = Arc::new(AtomicUsize::new(0));
    with_published_target(
        config,
        provider(calls.clone()),
        bitrouter_ai::tenancy::ordered::GenerationProtocol::ChatCompletions,
        true,
        |_| {},
        async |client, submission, deployments| {
            for (id, expected) in [
                ("pinned-header-stall", Some(FailureClass::UpstreamStall)),
                ("pinned-seller-error", Some(FailureClass::UpstreamError)),
                ("pinned-late-eof", None),
            ] {
                let before = calls.load(Ordering::SeqCst);
                let receipt = run(client, id, submission).await?;
                // A pinned deployment makes exactly one upstream send per execution.
                ensure!(
                    calls.load(Ordering::SeqCst) == before + 1,
                    "{id}: upstream sends"
                );
                let [attempt] = receipt.attempts.as_slice() else {
                    anyhow::bail!("{id}: expected one attempt");
                };
                ensure!(attempt.deployment == deployments[0], "{id}: {attempt:?}");
                let output = receipt.output.as_ref().context("output progress")?;
                match expected {
                    Some(class) => {
                        ensure!(receipt.state == Outcome::Failed, "{id}: {receipt:?}");
                        let failure = receipt.failure.as_ref().context("failure evidence")?;
                        ensure!(
                            failure.class == class
                                && failure.attempt_id.as_deref()
                                    == Some(attempt.attempt_id.as_str()),
                            "{id}: {failure:?}"
                        );
                        ensure!(output.events == 0, "{id}: {output:?}");
                        match class {
                            FailureClass::UpstreamStall => ensure!(
                                failure.upstream_status.is_none()
                                    && failure.progress_floor_secs == Some(1),
                                "{id}: {failure:?}"
                            ),
                            _ => ensure!(failure.upstream_status == Some(500), "{id}: {failure:?}"),
                        }
                    }
                    None => {
                        // Timing stops at the native terminal; a late EOF is not a stall.
                        ensure!(receipt.state == Outcome::Succeeded && receipt.failure.is_none());
                        ensure!(output.events == 4, "{id}: {output:?}");
                    }
                }
            }
            ensure!(client.get_execution("pinned-late-eof").await?.state == State::Succeeded);

            Ok(())
        },
    )
    .await
}

#[tokio::test]
async fn pinned_json_body_timeout_recovers_failed_receipt_without_resending() -> Result<()> {
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    let router = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move || {
            observed.fetch_add(1, Ordering::SeqCst);
            async {
                let body = async_stream::stream! {
                    yield Ok::<_, std::io::Error>(axum::body::Bytes::from_static(b" "));
                    std::future::pending::<()>().await;
                };
                (
                    [("content-type", "application/json")],
                    axum::body::Body::from_stream(body),
                )
            }
        }),
    );
    let config = crate::config::tenancy::TenancyConfig {
        stream_idle_timeout_secs: 1,
        ..Default::default()
    };
    with_published_target(
        config,
        router,
        bitrouter_ai::tenancy::ordered::GenerationProtocol::ChatCompletions,
        false,
        |_| {},
        async |client, submission, deployments| {
            let mut with_fallback = submission.clone();
            with_fallback.routing = Some(Routing::Targets {
                targets: deployments.to_vec(),
            });
            for (id, submission) in [
                ("pinned-read-timeout", submission),
                ("timeout-with-fallback", &with_fallback),
            ] {
                let before = calls.load(Ordering::SeqCst);
                let receipt = run(client, id, submission).await?;
                ensure!(receipt.state == Outcome::Failed, "{receipt:?}");
                let [attempt] = receipt.attempts.as_slice() else {
                    anyhow::bail!("expected one attempt");
                };
                ensure!(attempt.deployment == deployments[0] && attempt.outcome == Outcome::Failed);
                let failure = receipt.failure.as_ref().context("failure evidence")?;
                ensure!(
                    failure.class == FailureClass::UpstreamTimeout
                        && failure.upstream_status == Some(200)
                );
                ensure!(
                    failure.attempt_id.as_deref() == Some(attempt.attempt_id.as_str())
                        && failure.progress_floor_secs.is_none()
                );
                let output = receipt.output.as_ref().context("output progress")?;
                ensure!(output.events == 0 && output.bytes == 0 && output.last_output_at.is_none());
                ensure!(receipt.first_output_at.is_none() && attempt.usage.is_none());
                ensure!(matches!(
                    client.put_execution(id, submission, None).await?,
                    Submitted::Existing
                ));
                ensure!(client.get_execution(id).await?.receipt.as_ref() == Some(&receipt));
                ensure!(calls.load(Ordering::SeqCst) == before + 1);
            }
            Ok(())
        },
    )
    .await
}
