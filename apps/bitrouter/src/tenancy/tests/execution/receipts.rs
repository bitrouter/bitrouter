//! Actual provider sends and protected receipt reads, never DTO-only authority.
use super::{Fixture, MODEL, draft, failure, headers, provision_protocol};
mod chat_metadata;
mod finish;
use crate::tenancy::receipts::{read, store};
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use bitrouter_ai::tenancy::{
    authority::CredentialIssued,
    configuration::ConfigurationRevision,
    execution::{ExecutionPage, ExecutionReceipt},
    identity::ExecutionId,
};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Semaphore, mpsc};
use tokio_util::task::AbortOnDropHandle;

mod attempts;
mod authority;
mod barrier;
#[cfg(all(unix, any(feature = "otel-http", feature = "otel-grpc")))]
mod calibration;
mod conformance;
mod delivery_finalization;
mod fault_campaign;
mod fragment_followup;
mod ingress_overflow;
mod ingress_socket;
mod isolation;
#[cfg(any(feature = "otel-http", feature = "otel-grpc"))]
pub(in crate::tenancy::tests::execution) mod latency;
mod lifecycle;
mod lifetime;
mod named;
mod refused_stream;
mod soft_stop;
mod terminal;
mod text_tokens;
mod usage_validation;
mod wire;

/// Produce a fresh provider body per call, for streams that break or stall.
type Script = Arc<dyn Fn() -> axum::body::Body + Send + Sync>;
/// A scripted provider body and the gateway progress floor it runs under.
struct Scripted {
    body: Script,
    progress_floor_secs: Option<u64>,
    model: Option<Value>,
}
#[derive(Default)]
struct Storage<'a> {
    observer: crate::telemetry::receipt_latency::Sink,
    storage_path: Option<&'a std::path::Path>,
    initial: Option<(Fixture, crate::tenancy::ownership::Lease)>,
    scripted: Option<Scripted>,
    ingress_limit: Option<usize>,
}
const TIMEOUT: Duration = Duration::from_secs(10);
#[derive(Clone)]
struct Reply {
    status: StatusCode,
    content_type: &'static str,
    body: String,
    script: Option<Script>,
    received: mpsc::Sender<Value>,
    received_messages_headers: Arc<tokio::sync::Mutex<HeaderMap>>,
    calls: Arc<AtomicUsize>,
    gate: Option<Arc<Semaphore>>,
}
async fn provider(
    State(reply): State<Reply>,
    headers: HeaderMap,
    Json(request): Json<Value>,
) -> Response {
    let authenticated = headers
        .get("authorization")
        .is_some_and(|v| v == "Bearer owned-upstream-secret")
        || headers
            .get("x-api-key")
            .is_some_and(|v| v == "owned-upstream-secret");
    if !authenticated {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if headers.contains_key("anthropic-version") || headers.contains_key("anthropic-beta") {
        let mut received = reply.received_messages_headers.lock().await;
        received.clear();
        for name in ["anthropic-version", "anthropic-beta"] {
            for value in headers.get_all(name) {
                received.append(name, value.clone());
            }
        }
    }
    reply.calls.fetch_add(1, Ordering::SeqCst);
    if reply.received.try_send(request).is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    if let Some(gate) = reply.gate {
        match gate.acquire().await {
            Ok(permit) => permit.forget(),
            Err(_) => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
        }
    }
    if let Some(script) = &reply.script {
        return (
            reply.status,
            [("content-type", reply.content_type)],
            script(),
        )
            .into_response();
    }
    (
        reply.status,
        [("content-type", reply.content_type)],
        reply.body,
    )
        .into_response()
}
struct Harness {
    fixture: Fixture,
    revision: ConfigurationRevision,
    credential: CredentialIssued,
    headers: HeaderMap,
    base: String,
    path: &'static str,
    request: Value,
    route: bitrouter_ai::tenancy::configuration::ResourceRef,
    slot: bitrouter_ai::tenancy::configuration::ResourceRef,
    calls: Arc<AtomicUsize>,
    received: mpsc::Receiver<Value>,
    received_messages_headers: Arc<tokio::sync::Mutex<HeaderMap>>,
    _provider: AbortOnDropHandle<std::io::Result<()>>,
    _gateway: AbortOnDropHandle<std::io::Result<()>>,
}
impl Harness {
    async fn new(protocol: &str, status: StatusCode, body: Value) -> Result<Self> {
        Self::with_reply(protocol, status, serde_json::to_string(&body)?, false, None).await
    }
    /// Serve a scripted streaming body under the given progress floor. A gate
    /// holds the response headers until it releases a permit.
    async fn scripted(
        protocol: &str,
        body: Script,
        progress_floor_secs: Option<u64>,
        gate: Option<Arc<Semaphore>>,
    ) -> Result<Self> {
        Self::with_storage(
            protocol,
            StatusCode::OK,
            String::new(),
            true,
            gate,
            false,
            Storage {
                scripted: Some(Scripted {
                    body,
                    progress_floor_secs,
                    model: None,
                }),
                ..Default::default()
            },
        )
        .await
    }
    async fn with_reply(
        protocol: &str,
        status: StatusCode,
        body: String,
        stream: bool,
        gate: Option<Arc<Semaphore>>,
    ) -> Result<Self> {
        Self::with_namespace_resources(protocol, status, body, stream, gate, false).await
    }
    async fn with_namespace_resources(
        protocol: &str,
        status: StatusCode,
        body: String,
        stream: bool,
        gate: Option<Arc<Semaphore>>,
        additional_resources: bool,
    ) -> Result<Self> {
        Self::with_observer(
            protocol,
            status,
            body,
            stream,
            gate,
            additional_resources,
            crate::telemetry::receipt_latency::Sink::default(),
        )
        .await
    }
    async fn with_observer(
        protocol: &str,
        status: StatusCode,
        body: String,
        stream: bool,
        gate: Option<Arc<Semaphore>>,
        additional_resources: bool,
        observer: crate::telemetry::receipt_latency::Sink,
    ) -> Result<Self> {
        Self::with_observed_storage(
            protocol,
            status,
            body,
            stream,
            gate,
            additional_resources,
            (observer, None),
        )
        .await
    }
    async fn with_observed_storage(
        protocol: &str,
        status: StatusCode,
        body: String,
        stream: bool,
        gate: Option<Arc<Semaphore>>,
        additional_resources: bool,
        observation: (
            crate::telemetry::receipt_latency::Sink,
            Option<&std::path::Path>,
        ),
    ) -> Result<Self> {
        Self::with_storage(
            protocol,
            status,
            body,
            stream,
            gate,
            additional_resources,
            Storage {
                observer: observation.0,
                storage_path: observation.1,
                ..Default::default()
            },
        )
        .await
    }
    #[cfg(unix)]
    async fn with_initial(
        protocol: &str,
        status: StatusCode,
        body: String,
        stream: bool,
        gate: Option<Arc<Semaphore>>,
        additional_resources: bool,
        initial: Option<(Fixture, crate::tenancy::ownership::Lease)>,
    ) -> Result<Self> {
        Self::with_storage(
            protocol,
            status,
            body,
            stream,
            gate,
            additional_resources,
            Storage {
                initial,
                ..Default::default()
            },
        )
        .await
    }
    async fn with_storage(
        protocol: &str,
        status: StatusCode,
        body: String,
        stream: bool,
        gate: Option<Arc<Semaphore>>,
        additional_resources: bool,
        observation: Storage<'_>,
    ) -> Result<Self> {
        let Storage {
            observer,
            storage_path,
            initial,
            scripted,
            ingress_limit,
        } = observation;
        let (path, request) = match protocol {
            "chat_completions" => (
                "/v1/chat/completions",
                json!({"model":MODEL,"messages":[{"role":"user","content":"hello"}],"stream":stream}),
            ),
            "messages" => (
                "/v1/messages",
                json!({"model":MODEL,"messages":[{"role":"user","content":"hello"}],"max_tokens":25,"stream":stream}),
            ),
            "responses" => (
                "/v1/responses",
                json!({"model":MODEL,"input":"hello","stream":stream}),
            ),
            "decisions" => (
                "/v1/decisions",
                json!({"model":MODEL,"input":"evidence","questions":[{"type":"predicate","name":"q","instructions":"Evaluate evidence"}]}),
            ),
            _ => anyhow::bail!("unknown fixture protocol"),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}/v1", listener.local_addr()?);
        let (received, receive) = mpsc::channel(16);
        let calls = Arc::new(AtomicUsize::new(0));
        let received_messages_headers = Arc::new(tokio::sync::Mutex::new(HeaderMap::new()));
        let router = Router::new().route(path, post(provider)).with_state(Reply {
            status,
            content_type: if stream {
                "text/event-stream"
            } else {
                "application/json"
            },
            body,
            received,
            received_messages_headers: received_messages_headers.clone(),
            calls: calls.clone(),
            gate,
            script: scripted.as_ref().map(|scripted| scripted.body.clone()),
        });
        let provider =
            AbortOnDropHandle::new(tokio::spawn(
                async move { axum::serve(listener, router).await },
            ));
        let owner = storage_path
            .map(|path| crate::tenancy::ownership::acquire_path(path, true))
            .transpose()?;
        let (mut fixture, route, slot) =
            if let Some(model) = scripted.as_ref().and_then(|script| script.model.clone()) {
                super::provision_protocol_model_observed(
                    Fixture::new().await?,
                    &base,
                    protocol,
                    &mut |_| {},
                    None,
                    (observer.clone(), owner.clone()),
                    model,
                )
                .await?
            } else if let Some((fixture, owner)) = initial {
                let (mut fixture, route, slot) =
                    super::provision_protocol_with_fixture(fixture, &base, protocol, &mut |_| {})
                        .await?;
                fixture.service.shutdown().await?;
                fixture.service = crate::tenancy::Service::start_prepared(
                    fixture.db.clone(),
                    Some(owner),
                    crate::tenancy::store::load(&fixture.db, chrono::Utc::now()).await?,
                    Arc::new(crate::tenancy::resources::Resources::with_key(
                        fixture.installation.clone(),
                        fixture.wrapping_key,
                    )?),
                )
                .await?;
                (fixture, route, slot)
            } else if observer.enabled() || owner.is_some() {
                let fixture = if let Some(owner) = &owner {
                    let db = crate::db::connect_tenancy(
                        &format!("sqlite://{}", owner.path.display()),
                        owner,
                    )
                    .await?;
                    Fixture::with_database(db, &mut |_| {}).await?
                } else {
                    Fixture::new().await?
                };
                super::provision_protocol_observed(
                    fixture,
                    &base,
                    protocol,
                    &mut |_| {},
                    None,
                    (
                        if additional_resources {
                            crate::telemetry::receipt_latency::Sink::default()
                        } else {
                            observer.clone()
                        },
                        owner.clone(),
                    ),
                )
                .await?
            } else {
                provision_protocol(&base, protocol).await?
            };
        if additional_resources {
            authority::provision_resources(&mut fixture, &route, &slot, &base).await?;
            if observer.enabled() {
                // The observer binds once to the actual serving admission owner.
                // Resource provisioning above replaces its preparation Service.
                fixture.service.shutdown().await?;
                fixture.service = crate::tenancy::Service::start_resources_with_continuations(
                    fixture.db.clone(),
                    owner,
                    crate::tenancy::store::load(&fixture.db, chrono::Utc::now()).await?,
                    fixture.service.resources.clone(),
                    crate::tenancy::Provisioning {
                        import: None,
                        continuations: &crate::config::ContinuationConfig::default(),
                        claim: None,
                        receipt_observer: observer,
                        config: &crate::config::tenancy::TenancyConfig::default(),
                    },
                    None,
                )
                .await?;
            }
        }
        if let Some(limit) = ingress_limit {
            let mut config = crate::config::tenancy::capacity::CapacityConfig::default();
            config.ingress.requests = Some(limit);
            fixture.restart_with_capacity(config).await?;
        }
        if let Some(scripted) = &scripted {
            fixture.service.execution_settings.progress_floor_secs = scripted.progress_floor_secs;
        }
        let revision = draft(&fixture, &route, "receipt-draft", 25).await?;
        let credential = fixture.issue("receipt-client").await?;
        fixture
            .service
            .dispatch_test_ready
            .store(true, Ordering::Release);
        let headers = headers(
            &fixture,
            credential.secret.as_deref().context("credential")?,
            &revision.revision_id,
        )?;
        let dispatch = Router::new()
            .route(path, post(|| async { StatusCode::NOT_FOUND }))
            .layer(axum::middleware::from_fn_with_state(
                fixture.service.clone(),
                crate::tenancy::http::dispatch,
            ));
        let router = dispatch.merge(crate::tenancy::http::inference_router(
            Router::new(),
            fixture.service.clone(),
        ));
        let operators = crate::remote_control::auth::ControlAuth::from_lookup(
            &crate::config::ControlConfig::default(),
            |_| Some("receipt-fixture-operator-token-at-least-32-bytes".into()),
        )?;
        let router = crate::tenancy::http::router(fixture.service.clone(), operators).merge(router);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let gateway =
            AbortOnDropHandle::new(tokio::spawn(
                async move { axum::serve(listener, router).await },
            ));
        Ok(Self {
            fixture,
            revision,
            credential,
            headers,
            base,
            path,
            request,
            route,
            slot,
            calls,
            received: receive,
            received_messages_headers,
            _provider: provider,
            _gateway: gateway,
        })
    }
    fn client(http2: bool) -> Result<reqwest::Client> {
        let builder = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(TIMEOUT);
        #[cfg(feature = "http2")]
        let builder = if http2 {
            builder.http2_prior_knowledge()
        } else {
            builder.http1_only()
        };
        #[cfg(not(feature = "http2"))]
        ensure!(!http2);
        Ok(builder.build()?)
    }
    fn send(&self, client: &reqwest::Client) -> reqwest::RequestBuilder {
        client
            .post(format!("{}{}", self.base, self.path))
            .headers(self.headers.clone())
            .json(&self.request)
    }
    async fn receipt(
        &self,
        _client: &reqwest::Client,
        id: &ExecutionId,
    ) -> Result<ExecutionReceipt> {
        let service = &self.fixture.service;
        let caller = service
            .authenticate(self.credential.secret.as_deref().context("secret")?)
            .await
            .map_err(failure)?;
        let bytes = service
            .read_receipt(
                caller,
                self.fixture.tenant.clone(),
                read::Request::One(id.clone()),
            )
            .await
            .map_err(failure)?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    async fn page(&self) -> Result<ExecutionPage> {
        let caller = self
            .fixture
            .service
            .authenticate(self.credential.secret.as_deref().context("secret")?)
            .await
            .map_err(failure)?;
        let bytes = self
            .fixture
            .service
            .read_receipt(
                caller,
                self.fixture.tenant.clone(),
                read::Request::Page {
                    correlation: "same-correlation".try_into()?,
                    after: None,
                    limit: 100,
                },
            )
            .await
            .map_err(failure)?;
        Ok(serde_json::from_slice(&bytes)?)
    }
}
fn provider_stream(protocol: &str, usage: Value) -> Result<String> {
    let events = match protocol {
        "messages" => vec![
            json!({"type":"message_start","message":{"id":"msg_receipts","type":"message","role":"assistant","model":"model-0","content":[],"stop_reason":null,"stop_sequence":null,"usage":usage}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"receipt reply"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":7}}),
            json!({"type":"message_stop"}),
        ],
        "responses" => vec![
            json!({"type":"response.created","response":{"id":"resp_receipts","status":"in_progress"}}),
            json!({"type":"response.output_text.delta","delta":"receipt reply"}),
            json!({"type":"response.completed","response":json_response(protocol,usage)?}),
        ],
        _ => return wire::chat_stream(usage, true),
    };
    events
        .iter()
        .map(|event| {
            Ok(format!(
                "event: {}\ndata: {}\n\n",
                event["type"].as_str().context("event type")?,
                serde_json::to_string(event)?
            ))
        })
        .collect::<Result<Vec<_>>>()
        .map(|events| events.concat())
}

fn json_response(protocol: &str, usage: Value) -> Result<Value> {
    Ok(match protocol {
        "chat_completions" => {
            json!({"id":"chatcmpl-receipts","object":"chat.completion","created":0,"model":"model-a","choices":[{"index":0,"message":{"role":"assistant","content":"receipt reply"},"finish_reason":"stop"}],"usage":usage})
        }
        "responses" => {
            json!({"id":"resp_receipts","object":"response","created_at":0,"status":"completed","model":"model-a","output":[{"id":"msg_receipts","type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":"receipt reply","annotations":[]}]}],"usage":usage})
        }
        "messages" => {
            json!({"id":"msg_receipts","type":"message","role":"assistant","model":"model-a","content":[{"type":"text","text":"receipt reply"}],"stop_reason":"end_turn","stop_sequence":null,"usage":usage})
        }
        "decisions" => {
            json!({"model":"model-a","answers":[{"type":"predicate","name":"q","probability":0.7}],"usage":usage})
        }
        _ => anyhow::bail!("unknown fixture protocol"),
    })
}
fn full_usage(protocol: &str) -> Value {
    if protocol == "messages" {
        json!({"input_tokens":11,"output_tokens":7,"cache_read_input_tokens":3,"cache_creation_input_tokens":2})
    } else if protocol == "chat_completions" {
        json!({"prompt_tokens":11,"completion_tokens":7,"total_tokens":18,"prompt_tokens_details":{"cached_tokens":3,"cache_write_tokens":2},"completion_tokens_details":{"reasoning_tokens":4}})
    } else {
        json!({"input_tokens":11,"output_tokens":7,"total_tokens":18,"input_tokens_details":{"cached_tokens":3,"cache_write_tokens":2},"output_tokens_details":{"reasoning_tokens":4}})
    }
}
fn execution_id(response: &reqwest::Response) -> Result<ExecutionId> {
    Ok(response
        .headers()
        .get("x-bitrouter-request-id")
        .context("admitted response identity")?
        .to_str()?
        .try_into()?)
}

/// Reuse the serving harness with the connector's real database and lease.
#[cfg(unix)]
pub(in crate::tenancy::tests) async fn owned_backend_dispatch(
    fixture: Fixture,
    owner: crate::tenancy::ownership::Lease,
) -> Result<(Fixture, ExecutionId)> {
    let h = Harness::with_initial(
        "chat_completions",
        StatusCode::OK,
        serde_json::to_string(&json_response(
            "chat_completions",
            full_usage("chat_completions"),
        )?)?,
        false,
        None,
        false,
        Some((fixture, owner)),
    )
    .await?;
    let client = Harness::client(false)?;
    let response = h.send(&client).send().await?;
    if response.status() != StatusCode::OK {
        let status = response.status();
        anyhow::bail!(
            "owned backend inference failed: {status}, {}",
            response.text().await?
        );
    }
    let execution = execution_id(&response)?;
    let body: Value = response.json().await?;
    ensure!(body["choices"][0]["message"]["content"] == "receipt reply");
    let receipt = h.receipt(&client, &execution).await?;
    ensure!(receipt.execution_id == execution && receipt.attempts.len() == 1);
    let replay = h.receipt(&client, &execution).await?;
    ensure!(serde_json::to_vec(&receipt)? == serde_json::to_vec(&replay)?);
    ensure!(h.calls.load(Ordering::SeqCst) == 1);
    let Harness {
        fixture,
        _gateway: gateway,
        _provider: provider,
        ..
    } = h;
    gateway.abort();
    if let Err(error) = gateway.await {
        ensure!(error.is_cancelled(), "gateway fixture join failed");
    }
    provider.abort();
    if let Err(error) = provider.await {
        ensure!(error.is_cancelled(), "provider fixture join failed");
    }
    Ok((fixture, execution))
}
