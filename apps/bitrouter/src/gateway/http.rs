//! Application-owned axum HTTP server, available in every gateway build.
//!
//! Wires generation and Decisions inbound protocols to the `language_model` pipeline:
//! - `POST /v1/messages` — Messages
//! - `POST /v1/chat/completions` — Chat Completions
//! - `POST /v1/responses` — Responses
//! - `GET /v1/responses` — Responses WebSocket mode
//! - `POST /v1/decisions` — native Decisions
//!
//! Each handler parses the inbound body with that protocol's adapter, runs the
//! pipeline, and renders the result back in the **same** inbound protocol —
//! the outbound (provider) protocol is chosen per routing target.

pub(crate) mod conversations;
#[cfg(all(test, feature = "server-tools"))]
mod mcp_tests;
pub(crate) mod message_threads;
mod responses_ws;
pub(crate) mod stored_responses;
mod tenant_receipts;

use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Json, serve};
use futures::StreamExt;

use crate::gateway::assembly::{App, prepare_model_prompt};
use crate::gateway::caller::CallerContext;
use crate::gateway::error::{BitrouterError, Result};
use crate::gateway::pipeline::execution::Pipeline;
use crate::gateway::pipeline::stream::SseKeepaliveStream;

use crate::gateway::mcp;
use crate::gateway::model::protocol::chat_completions::StreamUsage;
use crate::gateway::model::protocol::decisions::DecisionsCodec;
use crate::gateway::model::protocol::{inbound_adapter_for, sanitize_model_name};
use crate::gateway::observability::metrics::MetricsRenderer;
use crate::gateway::pipeline::types::{PipelineInput, PipelineRequest};
use bitrouter_ai::conversion::protocol::messages::MessagesDialect;
use bitrouter_ai::conversion::protocol::responses::encode_gateway_continuation_id;
use bitrouter_ai::conversion::stream::SseFrame;
use bitrouter_ai::types::ApiProtocol;

const BITROUTER_REQUEST_ID_HEADER: &str = "x-bitrouter-request-id";
const REQUIRED_SHUTDOWN_RETRY_DELAY: Duration = Duration::from_millis(250);

/// Shared axum state.
#[derive(Clone)]
pub struct AppState {
    /// The `language_model` pipeline.
    pub language_model: Arc<Pipeline>,
    /// Optional `mcp` pipeline — `POST /mcp/{name}` is mounted only when set.
    pub mcp: Option<Arc<mcp::Pipeline>>,
    /// Application-level `skip_auth`: when `true`, a credential-less request is given a
    /// synthesised local caller; otherwise a pre-auth anonymous placeholder
    /// (an `AuthHook` is then expected to validate / reject).
    pub skip_auth: bool,
    /// Optional Prometheus-style metrics renderer; `GET /metrics` reads this.
    pub metrics_renderer: Option<Arc<dyn MetricsRenderer>>,
    /// Ingress-time prompt transforms, applied in order after protocol parsing
    /// and before a request enters the pipeline (e.g. the `bitrouter/fusion`
    /// model alias).
    pub prompt_transforms: Vec<Arc<dyn crate::gateway::assembly::PromptTransform>>,
}

impl App {
    /// Serve this app's HTTP API on `listen` (e.g. `"0.0.0.0:4356"`).
    pub async fn serve(&self, listen: &str) -> Result<()> {
        self.serve_inner(listen, None, shutdown_signal()).await
    }

    /// Like [`App::serve`], but with a host-supplied router wrapper applied
    /// after the application has mounted every route. Application telemetry
    /// uses this boundary to open an OpenTelemetry SERVER span at HTTP ingress;
    /// custom hosts can install additional middleware through the same boundary.
    pub async fn serve_with_router_wrapper<F>(&self, listen: &str, wrapper: F) -> Result<()>
    where
        F: Fn(Router) -> Router + Send + Sync + 'static,
    {
        self.serve_inner(listen, Some(Arc::new(wrapper)), shutdown_signal())
            .await
    }

    /// Serve until a host-owned shutdown future resolves.
    ///
    /// This additive entry point lets an embedding process coordinate other
    /// listeners without racing or dropping the HTTP server's graceful drain.
    pub async fn serve_with_shutdown<S>(&self, listen: &str, shutdown: S) -> Result<()>
    where
        S: Future<Output = ()> + Send + 'static,
    {
        self.serve_inner(listen, None, shutdown).await
    }

    /// Like [`Self::serve_with_shutdown`], with a host router wrapper.
    pub async fn serve_with_router_wrapper_and_shutdown<F, S>(
        &self,
        listen: &str,
        wrapper: F,
        shutdown: S,
    ) -> Result<()>
    where
        F: Fn(Router) -> Router + Send + Sync + 'static,
        S: Future<Output = ()> + Send + 'static,
    {
        self.serve_inner(listen, Some(Arc::new(wrapper)), shutdown)
            .await
    }

    /// Serve an already-bound listener with the normal router and shutdown drain.
    ///
    /// Hosts with multiple listeners can bind every required endpoint before
    /// publishing readiness, while retaining the gateway's HTTP lifecycle.
    pub async fn serve_listener_with_router_wrapper_and_shutdown<F, S>(
        &self,
        listener: tokio::net::TcpListener,
        wrapper: F,
        shutdown: S,
    ) -> Result<()>
    where
        F: Fn(Router) -> Router + Send + Sync + 'static,
        S: Future<Output = ()> + Send + 'static,
    {
        self.serve_listener_inner(listener, Some(Arc::new(wrapper)), shutdown)
            .await
    }

    async fn serve_inner<S>(
        &self,
        listen: &str,
        wrapper: Option<RouterWrapper>,
        shutdown: S,
    ) -> Result<()>
    where
        S: Future<Output = ()> + Send + 'static,
    {
        let listener = tokio::net::TcpListener::bind(listen)
            .await
            .map_err(|e| BitrouterError::internal(format!("bind {listen}: {e}")))?;
        self.serve_listener_inner(listener, wrapper, shutdown).await
    }

    async fn serve_listener_inner<S>(
        &self,
        listener: tokio::net::TcpListener,
        wrapper: Option<RouterWrapper>,
        shutdown: S,
    ) -> Result<()>
    where
        S: Future<Output = ()> + Send + 'static,
    {
        let pipeline = self
            .language_model()
            .ok_or_else(|| {
                BitrouterError::internal("App::serve: no language_model pipeline configured")
            })?
            .clone();
        let state = AppState {
            language_model: pipeline.clone(),
            mcp: self.mcp().cloned(),
            skip_auth: self.skip_auth(),
            metrics_renderer: self.metrics_renderer().cloned(),
            prompt_transforms: self.prompt_transforms().to_vec(),
        };
        let responses_sessions = responses_ws::Sessions::default();
        let options = RouterOptions {
            omit_v1_models: false,
            mcp_aggregate_route: self.mcp_aggregate_route().map(String::from),
            router_wrapper: None,
            responses_sessions: responses_sessions.clone(),
        };
        let router = self.owned_inference_router(build_router_with_options(state, options));
        let router = match wrapper {
            Some(wrapper) => wrapper(router),
            None => router,
        };
        tracing::info!(listen = ?listener.local_addr(), "bitrouter listening");
        // Graceful shutdown: on SIGINT/SIGTERM
        // stop accepting new connections and let in-flight requests finish.
        let drain_pipeline = pipeline.clone();
        let transport = self.owned_transport_limits();
        let closing = responses_sessions.clone();
        let shutdown = async move {
            shutdown.await;
            closing.close();
        };
        let server = async move {
            let served = match transport {
                Some(limits) => {
                    super::transport::serve_local(listener, router, limits, shutdown).await
                }
                None => {
                    serve(listener, router)
                        .with_graceful_shutdown(shutdown)
                        .await
                }
            }
            .map_err(|error| BitrouterError::internal(format!("serve: {error}")));
            // Upgraded connections outlive the HTTP server that accepted them.
            responses_sessions.close();
            responses_sessions.finished().await;
            served
        };
        // Only after axum stops accepting connections and drains every handler
        // do we close detached execution and require success-critical
        // reconciliation. A failed attempt retains its evidence and is retried
        // serially; an external hard kill remains the only way to interrupt it.
        let drained = complete_graceful_shutdown(
            server,
            move || {
                let pipeline = drain_pipeline.clone();
                async move { pipeline.drain_required_pending_settlements().await }
            },
            REQUIRED_SHUTDOWN_RETRY_DELAY,
        )
        .await?;
        if drained > 0 {
            tracing::info!(drained, "drained pending settlements on shutdown");
        }
        Ok(())
    }
}

async fn complete_graceful_shutdown<S, D, DrainFuture>(
    server: S,
    mut drain: D,
    retry_delay: Duration,
) -> Result<usize>
where
    S: Future<Output = Result<()>>,
    D: FnMut() -> DrainFuture,
    DrainFuture: Future<Output = Result<usize>>,
{
    server.await?;
    loop {
        match drain().await {
            Ok(drained) => return Ok(drained),
            Err(_) => {
                tracing::warn!(
                    reason = "required_shutdown_drain_failed",
                    "required shutdown drain failed; retrying"
                );
                tokio::time::sleep(retry_delay).await;
            }
        }
    }
}

/// Resolves when the process receives `SIGINT` (Ctrl-C) or `SIGTERM`.
async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut sig) => {
                sig.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
    tracing::info!("shutdown signal received — draining in-flight requests");
}

/// Inbound request body ceiling. LLM prompts can be large (long context, image
/// data-URLs), so the limit is generous — but bounded, so a request body can
/// never be an unbounded allocation.
pub(super) const MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Native generation requests can include inline images. Keep their bounded
/// allowance separate from MCP, Decisions and tenant-service request limits.
const MAX_INFERENCE_BODY_BYTES: usize = 48 * 1024 * 1024;

/// A router-wrapper closure. The wrapper runs after the application has mounted
/// every route and applied every built-in layer, so a host can wrap the
/// whole router in additional middleware (e.g. the layer that creates the
/// SERVER span at HTTP ingress).
///
/// Held behind an `Arc<dyn Fn>` so [`RouterOptions`] remains `Clone`.
/// `Fn` (not `FnOnce`) lets the same options be applied more than once.
pub type RouterWrapper = Arc<dyn Fn(Router) -> Router + Send + Sync>;

/// Options controlling which routes the gateway mounts. Hosts that ship their
/// own richer variant of a built-in route opt out of the gateway's default
/// version here so [`axum::Router::merge`] does not panic on the duplicate
/// path.
#[derive(Default, Clone)]
pub struct RouterOptions {
    /// When `true`, omit `GET /v1/models` from the returned router.
    pub omit_v1_models: bool,
    /// Path for the aggregate MCP endpoint (`Some("/mcp")` by typical
    /// convention). `None` omits the aggregate route — only per-server routes
    /// (`/mcp/{server}`) are mounted.
    pub mcp_aggregate_route: Option<String>,
    /// Optional wrapper applied to the fully-built router.
    pub router_wrapper: Option<RouterWrapper>,
    /// WebSocket sessions accepted by this router.
    pub responses_sessions: responses_ws::Sessions,
}

/// Build the router with explicit host route and middleware options.
pub fn build_router_with_options(state: AppState, options: RouterOptions) -> Router {
    let mut router = Router::new()
        .route(
            "/v1/messages",
            post(messages).layer(axum::extract::DefaultBodyLimit::max(
                MAX_INFERENCE_BODY_BYTES,
            )),
        )
        .route(
            "/v1/chat/completions",
            post(chat_completions).layer(axum::extract::DefaultBodyLimit::max(
                MAX_INFERENCE_BODY_BYTES,
            )),
        )
        .route(
            "/v1/responses",
            post(responses).get(responses_ws::upgrade).layer((
                axum::Extension(options.responses_sessions),
                axum::extract::DefaultBodyLimit::max(MAX_INFERENCE_BODY_BYTES),
            )),
        )
        .route("/v1/decisions", post(decisions));
    if !options.omit_v1_models {
        router = router.route("/v1/models", get(list_models));
    }
    router = router.route("/mcp/{server}", post(mcp_invoke));
    if let Some(path) = options.mcp_aggregate_route {
        router = router.route(&path, post(mcp_invoke_aggregate));
    }
    let router = router
        .route("/metrics", get(prometheus_metrics))
        .route("/health", get(health))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state);
    match options.router_wrapper {
        Some(wrapper) => wrapper(router),
        None => router,
    }
}

async fn health() -> impl IntoResponse {
    (StatusCode::OK, Json(serde_json::json!({ "status": "ok" })))
}

/// `GET /metrics` — Prometheus text-exposition. Returns 404 when
/// no [`MetricsRenderer`] is wired into the app, so scrapers can probe.
pub(crate) async fn prometheus_metrics(State(state): State<AppState>) -> Response {
    match &state.metrics_renderer {
        Some(renderer) => Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, renderer.content_type())
            .body(Body::from(renderer.render()))
            .unwrap_or_else(|e| {
                BitrouterError::internal(format!("rendering metrics: {e}")).into_response()
            }),
        None => (StatusCode::NOT_FOUND, "metrics renderer not configured\n").into_response(),
    }
}

/// `POST /mcp/{server}` — Model Context Protocol invocation.
///
/// Implements legacy initialized sessions and the self-contained stateless
/// `2026-07-28` lifecycle, including the Streamable HTTP SSE response variant.
/// Spec refs:
/// - JSON-RPC envelope: <https://modelcontextprotocol.io/specification/2025-06-18/basic>
///   ("Result responses MUST include the same ID as the request they
///   correspond to"). The MCP Streamable HTTP transport (Origin /
///   `MCP-Protocol-Version` / `MCP-Session-Id` requirements) is at
///   <https://modelcontextprotocol.io/specification/2025-06-18/basic/transports>.
async fn mcp_invoke(
    State(state): State<AppState>,
    Path(server): Path<String>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Response {
    mcp_invoke_inner(state, mcp::ServerSelector::Direct(server), headers, body).await
}

/// `POST /mcp` — the aggregate (fan-out) MCP endpoint. Mounted only when
/// `RouterOptions.mcp_aggregate_route` is `Some(path)`.
async fn mcp_invoke_aggregate(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Response {
    mcp_invoke_inner(state, mcp::ServerSelector::Aggregate, headers, body).await
}

async fn mcp_invoke_inner(
    state: AppState,
    selector: mcp::ServerSelector,
    headers: HeaderMap,
    body: serde_json::Value,
) -> Response {
    let Some(pipeline) = state.mcp.clone() else {
        return BitrouterError::NotFound("mcp pipeline not configured".to_string()).into_response();
    };

    // Validate the transport-level Origin before interpreting the message.
    // Protocol-version failures need the JSON-RPC id and the structured
    // `-32022` data payload, so they are handled after envelope validation.
    if let Err(e) = validate_mcp_transport_headers(&headers) {
        return e.into_response();
    }

    // Capture the inbound JSON-RPC envelope so we can echo `id` correctly even
    // for envelope-level rejections. Per JSON-RPC 2.0: `jsonrpc` MUST be exactly
    // "2.0"; `id` is string|number|null.
    let inbound_id = body.get("id").cloned().unwrap_or(serde_json::Value::Null);
    let jsonrpc = body.get("jsonrpc").and_then(|v| v.as_str()).unwrap_or("");
    if jsonrpc != "2.0" {
        return mcp_error_response(
            inbound_id,
            -32600,
            "Invalid Request: missing or wrong 'jsonrpc' (MUST be \"2.0\")",
        );
    }

    let method = body
        .get("method")
        .and_then(|m| m.as_str())
        .unwrap_or_default()
        .to_string();
    if method.is_empty() {
        return mcp_error_response(inbound_id, -32600, "Invalid Request: missing 'method'");
    }
    if let Some(version) = headers
        .get("mcp-protocol-version")
        .and_then(|value| value.to_str().ok())
        && !MCP_SUPPORTED_PROTOCOL_VERSIONS.contains(&version)
    {
        return mcp_error_response_with_data(
            inbound_id,
            -32022,
            &format!("unsupported MCP protocol version `{version}`"),
            serde_json::json!({
                "requested": version,
                "supported": MCP_SUPPORTED_PROTOCOL_VERSIONS,
            }),
        );
    }
    let params = body
        .get("params")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let modern_request =
        match validate_mcp_request_protocol(&headers, &method, &params, body.get("id").is_some()) {
            Ok(modern) => modern,
            Err((code, message, Some(data))) => {
                return mcp_error_response_with_data(inbound_id, code, &message, data);
            }
            Err((code, message, None)) => return mcp_error_response(inbound_id, code, &message),
        };
    if modern_request
        && let Err(message) = validate_mcp_standard_headers(&headers, &method, &params)
    {
        return mcp_error_response(inbound_id, -32020, &message);
    }

    // MCP lifecycle methods are answered by the gateway itself — they negotiate
    // the client<->gateway session and MUST NOT be proxied to an upstream
    // executor (which dispatches only `tools/*`, `resources/*`, `prompts/*` and
    // rejects everything else as "method not found"). Without this, every
    // spec-compliant client (Claude clients, opencode, the MCP SDK) fails its
    // opening `initialize` over Streamable HTTP and never reaches a tool call;
    // only handshake-skipping callers (curl, `bitrouter tools`) worked before.
    // See <https://modelcontextprotocol.io/specification/2025-11-25/basic/lifecycle>.
    match method.as_str() {
        "server/discover" => {
            return Json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": inbound_id,
                "result": {
                    "resultType": "complete",
                    "supportedVersions": MCP_SUPPORTED_PROTOCOL_VERSIONS,
                    "capabilities": mcp_gateway_capabilities(),
                    "ttlMs": 0,
                    "cacheScope": "private",
                    "_meta": {
                        "io.modelcontextprotocol/serverInfo": {
                            "name": "bitrouter-mcp-gateway",
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                    },
                },
            }))
            .into_response();
        }
        "initialize" => {
            // Spec: echo the client's protocol version when we support it,
            // otherwise answer with our latest. `params.protocolVersion` is the
            // client's requested version.
            let protocol_version = params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .filter(|v| MCP_LEGACY_PROTOCOL_VERSIONS.contains(v))
                .unwrap_or(MCP_LATEST_LEGACY_PROTOCOL_VERSION);
            return Json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": inbound_id,
                "result": {
                    "protocolVersion": protocol_version,
                    // `resources` is advertised because Agent Skills served
                    // over MCP (SEP-2640) ride entirely on `resources/read`: a
                    // compliant client that sees no `resources` capability
                    // never issues one, so withholding it makes skills
                    // unreachable through the gateway.
                    //
                    // The earlier reasoning for withholding it — that clients
                    // would probe upstreams which may not implement resources
                    // — is answered by the fan-out contract rather than by
                    // silence: a member without resources contributes an empty
                    // list and an entry under `_bitrouterErrors`, which is the
                    // correct answer to "what resources do you have".
                    //
                    // The skills extension (SEP-2640) is declared
                    // **optimistically**. The gateway answers `initialize`
                    // synchronously but discovers upstream capabilities lazily
                    // on first connect, so at this point it cannot know
                    // whether any member serves skills. Declaring costs a
                    // client one `skills/list` round trip that comes back
                    // empty; the alternative — probing every upstream at
                    // daemon start — would spawn every stdio child at boot.
                    //
                    // `directoryRead` is left absent (it defaults to `false`).
                    // The SEP forbids a client calling
                    // `resources/directory/read` against a server that has not
                    // declared it, so `false` is the safe answer for a gateway
                    // that cannot know whether its members implement it.
                    "capabilities": mcp_gateway_capabilities(),
                    "serverInfo": {
                        "name": "bitrouter-mcp-gateway",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                },
            }))
            .into_response();
        }
        // JSON-RPC notifications carry no `id` and expect no result body — ack
        // with 202 Accepted per the Streamable HTTP transport.
        "notifications/initialized" | "notifications/cancelled" => {
            return axum::http::StatusCode::ACCEPTED.into_response();
        }
        "ping" => {
            let mut result = serde_json::json!({});
            shape_mcp_result_for_peer(&method, modern_request, &mut result);
            return Json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": inbound_id,
                "result": result,
            }))
            .into_response();
        }
        _ => {}
    }

    // Default caller: `local` when auth is disabled, otherwise an `anonymous`
    // placeholder that a downstream `mcp::PreRequestHook` may upgrade to the
    // real identity by reading `ctx.headers()` and calling `ctx.set_caller()`.
    let caller = if state.skip_auth {
        CallerContext::local()
    } else {
        CallerContext::anonymous()
    };
    let client_context = modern_request
        .then(|| downstream_mcp_client_context(&params))
        .flatten();
    let upstream_params = strip_downstream_request_context(params);
    let mut request = match selector {
        mcp::ServerSelector::Direct(server) => {
            mcp::McpRequest::direct(server, method.clone(), upstream_params, caller)
        }
        mcp::ServerSelector::Aggregate => {
            mcp::McpRequest::aggregate(method.clone(), upstream_params, caller)
        }
    }
    .with_headers(headers.clone());
    if let Some(client_context) = client_context {
        request = request.with_client_context(client_context);
    }

    // A modern tools/call must be checked against the schema BitRouter
    // publishes on this same downstream route. Fetching through the pipeline
    // deliberately runs auth before schema lookup, then the shared cache keeps
    // the ordinary case cheap. The upstream hop will construct its own
    // headers; validating here prevents a caller from presenting one value to
    // downstream middleware while asking BitRouter to execute another.
    if modern_request && method == "tools/call" {
        let mut list_request = request.clone();
        list_request.method = "tools/list".to_string();
        list_request.params = serde_json::json!({});
        let listed = match pipeline.execute(list_request).await {
            Ok(response) => response,
            Err(error) => return mcp_pipeline_error_response(inbound_id, &error),
        };
        if let Err(message) =
            validate_mcp_tool_parameter_headers(&headers, &request.params, &listed.result)
        {
            return mcp_error_response(inbound_id, -32020, &message);
        }
    }

    // SSE branch per the MCP Streamable HTTP spec — if the client opts in via
    // `Accept: text/event-stream` we return the JSON-RPC frames as `data:`
    // events. JSON clients get the buffered JSON shape (the existing path).
    if accepts_event_stream(&headers) {
        return match pipeline.execute_streaming(request).await {
            Ok(stream) => sse_response(inbound_id, method, modern_request, stream),
            Err(e) => mcp_pipeline_error_response(inbound_id, &e),
        };
    }

    match pipeline.execute(request).await {
        Ok(mut response) => {
            shape_mcp_result_for_peer(&method, modern_request, &mut response.result);
            Json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": inbound_id,
                "result": response.result,
            }))
            .into_response()
        }
        Err(e) => mcp_pipeline_error_response(inbound_id, &e),
    }
}

/// Map a [`BitrouterError`] from the MCP pipeline into the JSON-RPC error
/// envelope. Pipeline failures are returned with `error.code` mapped from the
/// `BitrouterError` variant; unknown-server (`NotFound` from
/// `RoutingTable::resolve`) maps to JSON-RPC "Method not found" (-32601).
/// Pre-request denies / upstream errors keep their HTTP status so MCP-unaware
/// proxies still surface them — but the body remains a JSON-RPC error object
/// for the spec-aware client.
fn mcp_pipeline_error_response(inbound_id: serde_json::Value, e: &BitrouterError) -> Response {
    let status = StatusCode::from_u16(e.status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let code = match e {
        BitrouterError::NotFound(_) => -32601,
        BitrouterError::BadRequest { .. } => -32602,
        BitrouterError::Unauthorized(_)
        | BitrouterError::Forbidden(_)
        | BitrouterError::PaymentRequired(_) => -32000,
        _ => -32603,
    };
    let mut response = (
        status,
        Json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": inbound_id,
            "error": { "code": code, "message": e.public_message() },
        })),
    )
        .into_response();
    apply_error_headers(&mut response, e);
    response
}

/// True if the client opted into the SSE response variant.
fn accepts_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(axum::http::header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|s| {
            s.split(',')
                .any(|p| p.trim().starts_with("text/event-stream"))
        })
}

/// Build an `Sse` response from a stream of [`mcp::McpStreamPart`]s. Each part
/// becomes one SSE `data:` event carrying the JSON-RPC notification or
/// response. The stream closes after the terminating frame — either the
/// `Final` result or the first error — so JSON-RPC semantics hold (one
/// terminal frame per `id`) and a client that has already seen the answer
/// never sits on an open connection waiting for nothing.
fn sse_response(
    inbound_id: serde_json::Value,
    method: String,
    modern: bool,
    stream: futures::stream::BoxStream<'static, crate::gateway::error::Result<mcp::McpStreamPart>>,
) -> Response {
    use axum::response::sse::{Event, KeepAlive, Sse};
    let inbound_id = Arc::new(inbound_id);
    // `scan` carries a "have we emitted the terminal frame?" flag. Once true,
    // the next poll returns `None` and the SSE stream closes — `take_while`
    // would drop the terminal frame itself, and `futures` has no
    // `take_while_inclusive`, so this is the portable equivalent.
    let terminated_stream = stream.scan(false, |done, item| {
        if *done {
            return std::future::ready(None);
        }
        if matches!(item, Ok(mcp::McpStreamPart::Final(_)) | Err(_)) {
            *done = true;
        }
        std::future::ready(Some(item))
    });
    let event_stream = terminated_stream.map(move |item| {
        let inbound_id = inbound_id.clone();
        match item {
            #[cfg(feature = "mcp")]
            Ok(mcp::McpStreamPart::Notification { method, params }) => {
                let payload = serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": method,
                    "params": params,
                });
                Ok(Event::default().data(payload.to_string()))
            }
            Ok(mcp::McpStreamPart::Final(mut response)) => {
                shape_mcp_result_for_peer(&method, modern, &mut response.result);
                let payload = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": &*inbound_id,
                    "result": response.result,
                });
                Ok::<_, Infallible>(Event::default().data(payload.to_string()))
            }
            Err(e) => {
                let payload = serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": &*inbound_id,
                    "error": { "code": -32603, "message": e.public_message() },
                });
                Ok(Event::default().data(payload.to_string()))
            }
        }
    });
    Sse::new(event_stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// MCP supported transport protocol versions. Update when adding spec revisions.
/// See <https://modelcontextprotocol.io/specification/2025-11-25/basic/lifecycle>.
const MCP_MODERN_PROTOCOL_VERSION: &str = "2026-07-28";
const MCP_LATEST_LEGACY_PROTOCOL_VERSION: &str = "2025-11-25";
const MCP_LEGACY_PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const MCP_SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &[
    MCP_MODERN_PROTOCOL_VERSION,
    MCP_LATEST_LEGACY_PROTOCOL_VERSION,
    MCP_LEGACY_PROTOCOL_VERSIONS[1],
    MCP_LEGACY_PROTOCOL_VERSIONS[2],
    MCP_LEGACY_PROTOCOL_VERSIONS[3],
];

fn mcp_gateway_capabilities() -> serde_json::Value {
    serde_json::json!({
        "tools": {},
        "resources": {},
        "extensions": { "io.modelcontextprotocol/skills": {} },
    })
}

/// Validate SEP-2575 per-request context and the Streamable HTTP protocol
/// header. Returns whether this request uses the stateless 2026 lifecycle.
fn validate_mcp_request_protocol(
    headers: &HeaderMap,
    method: &str,
    params: &serde_json::Value,
    has_id: bool,
) -> std::result::Result<bool, (i64, String, Option<serde_json::Value>)> {
    let header_version = headers
        .get("mcp-protocol-version")
        .and_then(|value| value.to_str().ok());

    if method == "initialize" {
        if let (Some(header), Some(body)) = (
            header_version,
            params
                .get("protocolVersion")
                .and_then(|value| value.as_str()),
        ) && header != body
        {
            return Err((
                -32600,
                format!(
                    "Invalid Request: MCP-Protocol-Version header ({header}) does not match initialize params.protocolVersion ({body})"
                ),
                None,
            ));
        }
        return Ok(false);
    }

    // Notifications do not carry per-request context and receive no result.
    if !has_id {
        return Ok(header_version == Some(MCP_MODERN_PROTOCOL_VERSION));
    }

    let meta = params.get("_meta").and_then(serde_json::Value::as_object);
    let meta_version = meta
        .and_then(|value| value.get("io.modelcontextprotocol/protocolVersion"))
        .and_then(serde_json::Value::as_str);
    let modern = method == "server/discover"
        || meta_version.is_some()
        || header_version == Some(MCP_MODERN_PROTOCOL_VERSION);
    if !modern {
        return Ok(false);
    }

    let mut missing = Vec::new();
    if meta_version.is_none() {
        missing.push("io.modelcontextprotocol/protocolVersion");
    }
    if !meta
        .and_then(|value| value.get("io.modelcontextprotocol/clientCapabilities"))
        .is_some_and(serde_json::Value::is_object)
    {
        missing.push("io.modelcontextprotocol/clientCapabilities");
    }
    if !missing.is_empty() {
        return Err((
            -32602,
            format!(
                "Invalid params: request _meta is missing or has malformed required fields: {}",
                missing.join(", ")
            ),
            None,
        ));
    }
    let Some(header_version) = header_version else {
        return Err((
            -32020,
            "request _meta protocolVersion requires MCP-Protocol-Version header".to_string(),
            None,
        ));
    };
    let meta_version = meta_version.unwrap_or(MCP_MODERN_PROTOCOL_VERSION);
    if header_version != meta_version {
        return Err((
            -32020,
            format!(
                "MCP-Protocol-Version header ({header_version}) does not match request _meta protocolVersion ({meta_version})"
            ),
            None,
        ));
    }
    if meta_version != MCP_MODERN_PROTOCOL_VERSION {
        return Err((
            -32022,
            format!("protocol version `{meta_version}` does not support stateless requests"),
            Some(serde_json::json!({
                "requested": meta_version,
                "supported": [MCP_MODERN_PROTOCOL_VERSION],
            })),
        ));
    }
    Ok(true)
}

/// Per-request identity belongs to the downstream hop. The rmcp client adds
/// BitRouter's own protocol/client context for the upstream hop, so forwarding
/// the caller's reserved fields would conflate two MCP peers.
fn strip_downstream_request_context(mut params: serde_json::Value) -> serde_json::Value {
    let Some(params_object) = params.as_object_mut() else {
        return params;
    };
    let Some(meta) = params_object
        .get_mut("_meta")
        .and_then(serde_json::Value::as_object_mut)
    else {
        return params;
    };
    for key in [
        "io.modelcontextprotocol/protocolVersion",
        "io.modelcontextprotocol/clientInfo",
        "io.modelcontextprotocol/clientCapabilities",
    ] {
        meta.remove(key);
    }
    if meta.is_empty() {
        params_object.remove("_meta");
    }
    params
}

fn downstream_mcp_client_context(params: &serde_json::Value) -> Option<mcp::McpClientContext> {
    let meta = params.get("_meta")?.as_object()?;
    Some(mcp::McpClientContext {
        protocol_version: meta
            .get("io.modelcontextprotocol/protocolVersion")?
            .as_str()?
            .to_string(),
        client_info: meta.get("io.modelcontextprotocol/clientInfo").cloned(),
        client_capabilities: meta
            .get("io.modelcontextprotocol/clientCapabilities")?
            .clone(),
    })
}

/// Validate the SEP-2243 standard routing headers introduced with
/// `2026-07-28`. Tool-parameter headers are validated separately after the
/// authenticated pipeline resolves the schema published on this route.
fn validate_mcp_standard_headers(
    headers: &HeaderMap,
    method: &str,
    params: &serde_json::Value,
) -> std::result::Result<(), String> {
    match headers
        .get("mcp-method")
        .and_then(|value| value.to_str().ok())
    {
        None => return Err("missing required Mcp-Method header".to_string()),
        Some(value) if value != method => {
            return Err(format!(
                "Mcp-Method header `{value}` does not match body method `{method}`"
            ));
        }
        Some(_) => {}
    }
    let name_key = if matches!(method, "tools/call" | "prompts/get") {
        Some("name")
    } else if matches!(
        method,
        "resources/read" | "resources/subscribe" | "resources/unsubscribe"
    ) {
        Some("uri")
    } else if matches!(method, "tasks/get" | "tasks/update" | "tasks/cancel") {
        Some("taskId")
    } else {
        None
    };
    let Some(expected) = name_key
        .and_then(|key| params.get(key))
        .and_then(serde_json::Value::as_str)
    else {
        return Ok(());
    };
    let raw = headers
        .get("mcp-name")
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| format!("missing required Mcp-Name header for `{method}`"))?;
    let decoded = decode_mcp_header_value(raw)
        .ok_or_else(|| "Mcp-Name header is not valid Base64".to_string())?;
    if decoded != expected {
        return Err(format!(
            "Mcp-Name header `{decoded}` does not match body value `{expected}`"
        ));
    }
    Ok(())
}

fn decode_mcp_header_value(value: &str) -> Option<String> {
    use base64::{Engine, prelude::BASE64_STANDARD};

    match value
        .strip_prefix("=?base64?")
        .and_then(|inner| inner.strip_suffix("?="))
    {
        Some(inner) => String::from_utf8(BASE64_STANDARD.decode(inner).ok()?).ok(),
        None => Some(value.to_string()),
    }
}

#[derive(Clone, Copy)]
enum McpParameterKind {
    String,
    Integer,
    Boolean,
}

struct McpParameterHeader {
    name: HeaderName,
    display_name: String,
    path: Vec<String>,
    kind: McpParameterKind,
}

fn validate_mcp_tool_parameter_headers(
    headers: &HeaderMap,
    params: &serde_json::Value,
    tools_result: &serde_json::Value,
) -> std::result::Result<(), String> {
    let Some(tool_name) = params.get("name").and_then(serde_json::Value::as_str) else {
        return Ok(());
    };
    let Some(tool) = tools_result
        .get("tools")
        .and_then(serde_json::Value::as_array)
        .and_then(|tools| {
            tools.iter().find(|tool| {
                tool.get("name").and_then(serde_json::Value::as_str) == Some(tool_name)
            })
        })
    else {
        return Ok(());
    };
    let Some(schema) = tool.get("inputSchema") else {
        return Ok(());
    };
    let bindings = collect_mcp_parameter_headers(schema).map_err(|error| {
        format!("tool `{tool_name}` has invalid x-mcp-header metadata: {error}")
    })?;
    let null_arguments = serde_json::Value::Null;
    let arguments = params.get("arguments").unwrap_or(&null_arguments);
    for binding in bindings {
        let value = value_at_property_path(arguments, &binding.path);
        let raw = headers
            .get(&binding.name)
            .map(|header| header.to_str())
            .transpose()
            .map_err(|_| format!("{} contains invalid bytes", binding.display_name))?;
        match value {
            None | Some(serde_json::Value::Null) => {
                if raw.is_some() {
                    return Err(format!(
                        "{} is present but its tool argument is absent or null",
                        binding.display_name
                    ));
                }
            }
            Some(value) => {
                let raw = raw.ok_or_else(|| {
                    format!(
                        "missing required {} for argument `{}`",
                        binding.display_name,
                        binding.path.join(".")
                    )
                })?;
                let decoded = decode_mcp_header_value(raw)
                    .ok_or_else(|| format!("{} is not valid Base64", binding.display_name))?;
                if !mcp_parameter_value_matches(binding.kind, value, &decoded) {
                    return Err(format!(
                        "{} does not match argument `{}`",
                        binding.display_name,
                        binding.path.join(".")
                    ));
                }
            }
        }
    }
    Ok(())
}

fn collect_mcp_parameter_headers(
    schema: &serde_json::Value,
) -> std::result::Result<Vec<McpParameterHeader>, String> {
    fn count_annotations(value: &serde_json::Value) -> usize {
        match value {
            serde_json::Value::Object(object) => {
                usize::from(object.contains_key("x-mcp-header"))
                    + object.values().map(count_annotations).sum::<usize>()
            }
            serde_json::Value::Array(values) => values.iter().map(count_annotations).sum(),
            _ => 0,
        }
    }

    fn visit_properties(
        schema: &serde_json::Value,
        path: &mut Vec<String>,
        seen_names: &mut std::collections::BTreeSet<String>,
        bindings: &mut Vec<McpParameterHeader>,
        visited: &mut usize,
    ) -> std::result::Result<(), String> {
        let Some(properties) = schema
            .get("properties")
            .and_then(serde_json::Value::as_object)
        else {
            return Ok(());
        };
        for (property_name, property_schema) in properties {
            path.push(property_name.clone());
            if let Some(annotation) = property_schema.get("x-mcp-header") {
                *visited += 1;
                let annotation = annotation
                    .as_str()
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| "annotation name must be a non-empty string".to_string())?;
                let canonical = annotation.to_ascii_lowercase();
                let wire_name = format!("mcp-param-{canonical}");
                if !seen_names.insert(canonical) {
                    return Err(format!(
                        "duplicate case-insensitive annotation name `{annotation}`"
                    ));
                }
                let display_name = format!("Mcp-Param-{annotation}");
                let name = HeaderName::from_bytes(wire_name.as_bytes())
                    .map_err(|_| format!("`{annotation}` is not a valid HTTP field-name token"))?;
                let kind = match property_schema
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                {
                    Some("string") => McpParameterKind::String,
                    Some("integer") => McpParameterKind::Integer,
                    Some("boolean") => McpParameterKind::Boolean,
                    _ => {
                        return Err(format!(
                            "annotation `{annotation}` is not on a string, integer, or boolean"
                        ));
                    }
                };
                bindings.push(McpParameterHeader {
                    name,
                    display_name,
                    path: path.clone(),
                    kind,
                });
            }
            visit_properties(property_schema, path, seen_names, bindings, visited)?;
            path.pop();
        }
        Ok(())
    }

    let total = count_annotations(schema);
    let mut bindings = Vec::new();
    let mut visited = 0;
    visit_properties(
        schema,
        &mut Vec::new(),
        &mut std::collections::BTreeSet::new(),
        &mut bindings,
        &mut visited,
    )?;
    if visited != total {
        return Err(
            "annotation is not reachable from the schema root through properties only".to_string(),
        );
    }
    Ok(bindings)
}

fn value_at_property_path<'a>(
    arguments: &'a serde_json::Value,
    path: &[String],
) -> Option<&'a serde_json::Value> {
    path.iter().try_fold(arguments, |value, segment| {
        value.as_object().and_then(|object| object.get(segment))
    })
}

fn mcp_parameter_value_matches(
    kind: McpParameterKind,
    value: &serde_json::Value,
    header: &str,
) -> bool {
    match kind {
        McpParameterKind::String => value.as_str() == Some(header),
        McpParameterKind::Boolean => match value.as_bool() {
            Some(true) => header == "true",
            Some(false) => header == "false",
            None => false,
        },
        McpParameterKind::Integer => {
            const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
            let Some(body) = value.as_f64().filter(|number| {
                number.is_finite() && number.fract() == 0.0 && number.abs() <= MAX_SAFE_INTEGER
            }) else {
                return false;
            };
            header.parse::<f64>().is_ok_and(|candidate| {
                candidate.is_finite()
                    && candidate.fract() == 0.0
                    && candidate.abs() <= MAX_SAFE_INTEGER
                    && candidate == body
            })
        }
    }
}

fn shape_mcp_result_for_peer(method: &str, modern: bool, result: &mut serde_json::Value) {
    let Some(object) = result.as_object_mut() else {
        return;
    };
    if modern {
        object
            .entry("resultType".to_string())
            .or_insert_with(|| "complete".into());
        if matches!(
            method,
            "tools/list"
                | "resources/list"
                | "resources/templates/list"
                | "resources/read"
                | "prompts/list"
                | "skills/list"
                | "skills/get"
        ) {
            object
                .entry("ttlMs".to_string())
                .or_insert_with(|| 0.into());
            object
                .entry("cacheScope".to_string())
                .or_insert_with(|| "private".into());
        }
        let meta = object
            .entry("_meta".to_string())
            .or_insert_with(|| serde_json::json!({}));
        if !meta.is_object() {
            *meta = serde_json::json!({});
        }
        if let Some(meta) = meta.as_object_mut() {
            meta.insert(
                "io.modelcontextprotocol/serverInfo".to_string(),
                serde_json::json!({
                    "name": "bitrouter-mcp-gateway",
                    "version": env!("CARGO_PKG_VERSION"),
                }),
            );
        }
    } else if !matches!(method, "skills/list" | "skills/get") {
        object.remove("resultType");
        object.remove("ttlMs");
        object.remove("cacheScope");
    }
}

/// Validates the MCP Streamable HTTP transport headers per the spec at
/// <https://modelcontextprotocol.io/specification/2025-06-18/basic/transports>.
/// `Origin`: MUST be validated by the server to defeat DNS rebinding — we accept
/// localhost / 127.0.0.1 / [::1] by default (the only safe default for a local
/// daemon binding to loopback). Protocol-version validation happens after the
/// JSON-RPC envelope is parsed so failures can carry the request id and the
/// structured `UnsupportedProtocolVersion` data.
fn validate_mcp_transport_headers(headers: &HeaderMap) -> Result<()> {
    if let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok())
        && !is_safe_mcp_origin(origin)
    {
        return Err(BitrouterError::Forbidden(format!(
            "MCP Origin not allowed: '{origin}'. Local daemons accept only loopback origins."
        )));
    }
    Ok(())
}

/// Loopback-only Origin allow-list; covers the browser shape (`http://...`),
/// the file:// shape, and the bare-host shape some MCP clients use.
fn is_safe_mcp_origin(origin: &str) -> bool {
    // null-Origin (e.g. file://) and same-origin requests with no Origin header
    // already pass — this only inspects values that *did* arrive.
    if origin == "null" {
        return true;
    }
    let host = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))
        .unwrap_or(origin);
    let host = host.split('/').next().unwrap_or(host);
    let host = host.split(':').next().unwrap_or(host);
    matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "::1")
}

/// Build a JSON-RPC error response with HTTP 400 (transport-level rejection).
fn mcp_error_response(id: serde_json::Value, code: i64, message: &str) -> Response {
    (
        axum::http::StatusCode::BAD_REQUEST,
        Json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message },
        })),
    )
        .into_response()
}

/// Build a JSON-RPC protocol error whose machine-readable payload is required
/// for version negotiation.
fn mcp_error_response_with_data(
    id: serde_json::Value,
    code: i64,
    message: &str,
    data: serde_json::Value,
) -> Response {
    (
        axum::http::StatusCode::BAD_REQUEST,
        Json(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message, "data": data },
        })),
    )
        .into_response()
}

pub(crate) async fn list_models(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let models = state.language_model.routing_table().list_models();
    let data: Vec<_> = models
        .into_iter()
        .map(|m| serde_json::json!({ "id": m.id, "object": "model", "providers": m.providers }))
        .collect();
    model_list(&headers, data)
}

pub(crate) fn model_list(
    headers: &HeaderMap,
    data: Vec<serde_json::Value>,
) -> Json<serde_json::Value> {
    let mut body = serde_json::json!({ "object": "list", "data": data });
    if is_codex_user_agent(headers)
        && let Some(obj) = body.as_object_mut()
        && let Some(data) = obj.get("data").cloned()
    {
        obj.insert("models".to_string(), data);
    }
    Json(body)
}

fn is_codex_user_agent(headers: &HeaderMap) -> bool {
    headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ua| ua.to_ascii_lowercase().contains("codex"))
}

// ===== inbound protocol handlers =====

async fn messages(
    State(state): State<AppState>,
    threads: Option<Extension<Arc<message_threads::Service>>>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Response {
    match threads {
        Some(Extension(threads)) if message_threads::requested(&body) => {
            threads.respond(state, headers, body).await
        }
        _ => handle(state, headers, ApiProtocol::Messages, body).await,
    }
}

async fn chat_completions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Response {
    handle(state, headers, ApiProtocol::ChatCompletions, body).await
}

async fn responses(
    State(state): State<AppState>,
    stored: Option<Extension<Arc<stored_responses::Service>>>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Response {
    if headers.contains_key("bitrouter-beta") {
        return BitrouterError::bad_request("unsupported Responses header").into_response();
    }
    match stored {
        Some(Extension(stored)) => stored.respond(state, headers, body).await,
        None => handle(state, headers, ApiProtocol::Responses, body).await,
    }
}

async fn decisions(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<Box<serde_json::value::RawValue>>,
) -> Response {
    let input = DecisionsCodec::parse_request_json(body.get())
        .map(PipelineInput::Decisions)
        .map_err(BitrouterError::from);
    handle_input(state, headers, ApiProtocol::Decisions, input, None).await
}

/// Shared handler: parse with the inbound adapter, run the pipeline, render the
/// reply back in the same inbound protocol.
async fn handle(
    state: AppState,
    headers: HeaderMap,
    inbound: ApiProtocol,
    body: serde_json::Value,
) -> Response {
    let input = parse_input(&inbound, body);
    handle_input(state, headers, inbound, input, None).await
}

async fn handle_input(
    state: AppState,
    mut headers: HeaderMap,
    inbound: ApiProtocol,
    input: Result<PipelineInput>,
    recorder: Option<Arc<conversations::Recorder>>,
) -> Response {
    if crate::tenancy::http::retired_execution_headers(&headers) {
        return BitrouterError::bad_request("retired execution directives are no longer accepted")
            .into_response();
    }
    add_inbound_protocol_hint(&mut headers, &inbound);
    let client_request_id = headers.contains_key(BITROUTER_REQUEST_ID_HEADER);
    let request_id = match add_request_id_hint(&mut headers) {
        Ok(request_id) => request_id,
        Err(error) => return error.into_response(),
    };
    if inbound == ApiProtocol::Responses
        && let Err(error) = encode_gateway_continuation_id(&request_id)
    {
        return BitrouterError::from(error).into_response();
    }
    let input = match input {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    execute_input(
        state,
        headers,
        inbound,
        input,
        request_id,
        client_request_id,
        recorder,
    )
    .await
}

/// Anthropic's public refusal of a message thread, where no conversations are
/// stored: for tenants, and in hosts without [`message_threads::Service`]. The
/// official SDKs recognize the code and send the full conversation instead. A
/// continued thread carries only its new messages, so routing one would silently
/// drop the earlier conversation.
fn message_threads_unsupported() -> BitrouterError {
    BitrouterError::UpstreamBadRequest {
        error: serde_json::json!({
            "type": "invalid_request_error",
            "message": "Message threads are not available here. Send the full conversation without `thread`.",
            "details": { "error_code": "thread_unsupported_request" },
        }),
    }
}

/// Validate the original protocol document before shared admission. Configurable
/// prompt transforms and route/default expansion run only after that boundary.
pub(crate) fn parse_input(inbound: &ApiProtocol, body: serde_json::Value) -> Result<PipelineInput> {
    if crate::tenancy::http::retired_execution_body(&body) {
        return Err(BitrouterError::bad_request(
            "retired execution directives are no longer accepted",
        ));
    }
    if *inbound == ApiProtocol::Responses
        && (body.get("bitrouter").is_some() || body["multi_agent"]["enabled"] == true)
    {
        return Err(BitrouterError::bad_request("unsupported Responses members"));
    }
    if *inbound == ApiProtocol::Messages && message_threads::requested(&body) {
        return Err(message_threads_unsupported());
    }
    if *inbound == ApiProtocol::Decisions {
        DecisionsCodec::parse_request(body)
            .map(PipelineInput::Decisions)
            .map_err(BitrouterError::from)
    } else {
        // Preserve source-native Messages data before routing. This does not
        // authorize replay: the selected target must still admit its dialect.
        let adapter = if *inbound == ApiProtocol::Messages {
            Some(
                crate::gateway::model::protocol::messages::inbound_for_dialect(
                    MessagesDialect::Deepseek,
                ),
            )
        } else {
            inbound_adapter_for(inbound)
        };
        adapter
            .ok_or_else(|| BitrouterError::bad_request("unsupported inbound model protocol"))?
            .parse_request(body)
            .map(|prompt| PipelineInput::Generation(Box::new(prompt)))
            .map_err(BitrouterError::from)
    }
}

async fn execute_input(
    state: AppState,
    headers: HeaderMap,
    inbound: ApiProtocol,
    input: PipelineInput,
    request_id: String,
    client_request_id: bool,
    recorder: Option<Arc<conversations::Recorder>>,
) -> Response {
    let (mut req, input) = pipeline_request(
        &state,
        headers,
        &inbound,
        input,
        &request_id,
        client_request_id,
    );
    if let Some(recorder) = recorder {
        if let conversations::Recorder::Response(response) = recorder.as_ref() {
            req.extensions.insert(Arc::clone(&response.origins));
        }
        req.extensions.insert(recorder);
    }
    render_execution(state.language_model, req, inbound, input, request_id).await
}

fn pipeline_request(
    state: &AppState,
    headers: HeaderMap,
    inbound: &ApiProtocol,
    input: PipelineInput,
    request_id: &str,
    client_request_id: bool,
) -> (PipelineRequest, PipelineInput) {
    let usage = StreamUsage::new(state.language_model.chat_stream_usage, &input);
    let (input, original_model) = match input {
        PipelineInput::Generation(prompt) => {
            let (prompt, original_model) =
                prepare_model_prompt(*prompt, &headers, &state.prompt_transforms);
            (PipelineInput::Generation(Box::new(prompt)), original_model)
        }
        PipelineInput::Decisions(mut request) => {
            request.model = sanitize_model_name(&request.model);
            let original_model = request.model.clone();
            (PipelineInput::Decisions(request), original_model)
        }
    };

    // `skip_auth` decides the starting caller: a synthesised local caller when
    // on, else a pre-auth anonymous placeholder for `AuthHook` to upgrade or
    // reject.
    //
    // On the `skip_auth` path only, a credential `bro launch` minted
    // tags the caller with its session, so per-launch spend is answerable on
    // the zero-config install that cannot answer it any other way. This never
    // grants anything — see `caller::launch_tag` — and a real key falls
    // through it untouched into the `AuthHook` path below.
    let caller = if state.skip_auth {
        let authorization = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok());
        match crate::gateway::caller::launch_tag(authorization) {
            Some(launch_id) => CallerContext::local_launch(launch_id),
            None => CallerContext::local(),
        }
    } else {
        CallerContext::anonymous()
    };
    let mut req = match &input {
        PipelineInput::Generation(prompt) => {
            PipelineRequest::new(prompt.model.clone(), caller, prompt.as_ref().clone())
        }
        PipelineInput::Decisions(request) => {
            PipelineRequest::new_decisions(request.model.clone(), caller, request.clone())
        }
    };
    if input.stream() {
        req.extensions.insert(Arc::new(usage));
    }
    if client_request_id {
        req.extensions
            .insert(crate::gateway::metering::replay::ClientRequestIdClaim);
    } else {
        req.extensions.insert(Arc::new(
            crate::gateway::pipeline::types::AllocatedRequestId::new(request_id.to_owned()),
        ));
    }
    req.request_id = request_id.to_owned();
    req.original_model = original_model;
    req.headers = headers;
    // Carry the inbound wire protocol so route resolution can prefer a native,
    // same-protocol upstream — a faithful round-trip instead of a lossy
    // cross-protocol translation.
    req.inbound_protocol = Some(inbound.clone());
    (req, input)
}

/// Who assembled the conversation that a tenant request replays.
pub(crate) enum Replay {
    Client,
    /// A WebSocket session. Its encrypted reasoning may come from another
    /// credential than the one selected now, so its origin is checked. The turn
    /// is present if the session may use WebSocket mode upstream.
    Session(Option<Arc<crate::gateway::pipeline::executor::responses_ws::Turn>>),
}

/// The tenant ingress has already checked its literal route namespace. Keep it
/// separate from host aliases/transforms, then share the exact response renderer
/// and detached/streaming lifecycle used by ordinary inference.
pub(crate) async fn handle_tenant(
    service: &crate::tenancy::Service,
    submission: crate::tenancy::execution::Submission,
    headers: HeaderMap,
    inbound: ApiProtocol,
    mut input: PipelineInput,
    ingress: impl Send,
    replay: Replay,
) -> Response {
    let files = match service
        .prepare_http_files(
            &headers,
            &mut input,
            inbound == ApiProtocol::ChatCompletions,
        )
        .await
    {
        Ok(files) => files,
        Err(error) => return BitrouterError::from(error).into_response(),
    };
    let raw_model: &str = match &input {
        PipelineInput::Generation(prompt) => &prompt.model,
        PipelineInput::Decisions(request) => &request.model,
    };
    let execution = match service.admit_http_input(submission, &input, &inbound).await {
        Ok(execution) => execution,
        Err(error) => return error.into_response(),
    };
    if files.is_some() {
        execution.uses_managed_files();
    }
    drop(ingress);
    let pipeline = match execution.pipeline() {
        Ok(pipeline) => pipeline,
        Err(error) => {
            drop(input);
            return tenant_setup_failure(&execution, error).await;
        }
    };
    let mut req = match &input {
        PipelineInput::Generation(prompt) => PipelineRequest::new(
            raw_model.to_owned(),
            execution.caller(),
            prompt.as_ref().clone(),
        ),
        PipelineInput::Decisions(request) => PipelineRequest::new_decisions(
            raw_model.to_owned(),
            execution.caller(),
            request.clone(),
        ),
    };
    let request_id = execution.id().to_string();
    req.request_id = request_id.clone();
    req.original_model = raw_model.to_owned();
    req.headers = headers;
    req.inbound_protocol = Some(inbound.clone());
    if input.stream() {
        req.extensions.insert(Arc::new(StreamUsage::new(
            service.chat_stream_usage,
            &input,
        )));
    }
    let session = matches!(replay, Replay::Session(_));
    if let Replay::Session(Some(turn)) = replay {
        req.extensions.insert(turn);
    }
    if let Err(error) = execution.attach(pipeline.clone(), &mut req) {
        drop((req, input));
        return tenant_setup_failure(&execution, error).await;
    }
    let registration = match req
        .extensions
        .get::<Arc<crate::tenancy::execution::lifecycle::Registration>>()
        .cloned()
    {
        Some(registration) => registration,
        None => {
            drop((req, input));
            return tenant_setup_failure(&execution, BitrouterError::UpstreamUnavailable).await;
        }
    };
    let receipt = match execution.receipt_owner() {
        Ok(receipt) => receipt.clone(),
        Err(error) => {
            drop((req, input));
            return tenant_setup_failure(&execution, error).await;
        }
    };
    let (sender, mut receiver) = match crate::tenancy::receipts::output::channel(&receipt) {
        Ok(channel) => channel,
        Err(error) => {
            drop((req, input, registration));
            return tenant_setup_failure(&execution, error).await;
        }
    };
    let Some(tasks) = pipeline.owned_tasks().cloned() else {
        drop((req, input, registration));
        return tenant_setup_failure(&execution, BitrouterError::UpstreamUnavailable).await;
    };
    let waiting_receipt = receipt.clone();
    let waiting_id = request_id.clone();
    let service = service.clone();
    tasks.spawn_execution(async move {
        let _files = files;
        let streamed = input.stream();
        let prepared = tokio::select! {
            biased;
            () = receipt.cancelled.cancelled() => return,
            () = sender.closed() => {
                receipt.cancel();
                return;
            }
            prepared = async {
                if session {
                    execution.track_reasoning(&service, &input).await;
                }
                prepare_http_response(pipeline.clone(), req, inbound, input, request_id).await
            } => prepared,
        };
        let PreparedHttpResponse {
            response,
            mut delivery,
            ..
        } = prepared;
        let response = if !response.status().is_success() && delivery.is_none() {
            match receipt
                .finish_or_join(bitrouter_ai::tenancy::execution::Outcome::Failed)
                .await
            {
                Ok(()) => response,
                Err(code) => execution.reject(code).into_response(),
            }
        } else {
            response
        };
        let response = tenant_failure(&execution, response);
        let response_id = HeaderValue::from_str(execution.id().as_str()).ok();
        let mut response = if streamed && response.status().is_success() {
            response
        } else {
            match tenant_receipts::bounded_json(response, &pipeline, execution, registration) {
                Ok(response) => response,
                Err(error) => {
                    if let Some(HttpDelivery::Success(permit) | HttpDelivery::Failed(permit, _)) =
                        delivery.take()
                    {
                        delivery = Some(HttpDelivery::Failed(permit, error.clone()));
                    }
                    error.into_response()
                }
            }
        };
        if let Some(id) = response_id {
            response
                .headers_mut()
                .insert(BITROUTER_REQUEST_ID_HEADER, id);
        }
        let _ = sender
            .send(PreparedHttpResponse {
                response,
                delivery,
                receipt: Some(Arc::downgrade(&receipt)),
            })
            .await;
    });
    match receiver.recv().await {
        Some(prepared) => prepared.finish().await,
        None => {
            let _ = waiting_receipt
                .finish_or_join(bitrouter_ai::tenancy::execution::Outcome::Failed)
                .await;
            let mut response = waiting_receipt.http_failure().map_or_else(
                || BitrouterError::UpstreamUnavailable.into_response(),
                IntoResponse::into_response,
            );
            if let Ok(id) = HeaderValue::from_str(&waiting_id) {
                response
                    .headers_mut()
                    .insert(BITROUTER_REQUEST_ID_HEADER, id);
            }
            response
        }
    }
}

/// Consume the same tenant pipeline and permit as ordinary inference. The
/// executor publishes original output to the independent named wire while
/// this task continues to drive the attempts and durable completion.
pub(crate) async fn drive_named_execution(
    execution: &Arc<crate::tenancy::execution::TenantExecution>,
    pipeline: Arc<Pipeline>,
    headers: HeaderMap,
    inbound: ApiProtocol,
    input: PipelineInput,
) -> Result<()> {
    // Attribute the failure before a permit or the caller settles its receipt.
    let attribute = |error: BitrouterError| {
        if let Some(output) = execution.named_output() {
            output.record_error(&error, execution.failure().is_some());
        }
        error
    };
    let streamed = input.stream();
    let PipelineInput::Generation(prompt) = input else {
        return Err(attribute(BitrouterError::bad_request(
            "named execution requires generation input",
        )));
    };
    let model = prompt.model.clone();
    let mut request = PipelineRequest::new(model.clone(), execution.caller(), *prompt);
    request.request_id = execution.id().to_string();
    request.original_model = model;
    request.headers = headers;
    request.inbound_protocol = Some(inbound);
    execution
        .attach(pipeline.clone(), &mut request)
        .map_err(attribute)?;
    if !streamed {
        let prepared = pipeline
            .execute_detached_prepared_with_mode(
                request,
                #[cfg(feature = "server-tools")]
                false,
            )
            .await
            .map_err(attribute)?;
        if let Err(error) = execution
            .check_named_delivery()
            .map_err(attribute)?
            .finish_json()
            .await
        {
            let error = attribute(error);
            prepared.delivery.fail(error.clone()).await?;
            return Err(error);
        }
        return prepared.delivery.deliver().await;
    }
    let mut prepared = pipeline
        .execute_stream_prepared_with_mode(
            request,
            #[cfg(feature = "server-tools")]
            false,
        )
        .await
        .map_err(attribute)?;
    let mut delivery = None;
    while let Some(item) = prepared.parts.next().await {
        match item {
            Ok(part) if delivery.is_none() => delivery = part.delivery,
            Ok(_) => {
                let error = attribute(BitrouterError::internal(
                    "stream continued after prepared terminal",
                ));
                if let Some(permit) = delivery {
                    permit.fail(error.clone()).await?;
                }
                return Err(error);
            }
            Err(error) => {
                let error = attribute(error);
                if let Some(permit) = delivery {
                    permit.fail(error.clone()).await?;
                }
                return Err(error);
            }
        }
    }
    match delivery {
        Some(permit) => permit.deliver().await,
        None => Err(attribute(BitrouterError::UpstreamUnavailable)),
    }
}

async fn tenant_setup_failure(
    execution: &crate::tenancy::execution::TenantExecution,
    error: BitrouterError,
) -> Response {
    let result = execution
        .terminal_receipt(bitrouter_ai::tenancy::execution::Outcome::Failed)
        .await;
    let mut response = tenant_failure(execution, result.err().unwrap_or(error).into_response());
    if let Ok(id) = HeaderValue::from_str(execution.id().as_str()) {
        response
            .headers_mut()
            .insert(BITROUTER_REQUEST_ID_HEADER, id);
    }
    response
}

fn tenant_failure(
    execution: &crate::tenancy::execution::TenantExecution,
    response: Response,
) -> Response {
    if response.status().is_success() {
        return response;
    }
    let Some(failure) = execution.failure() else {
        return response;
    };
    let mut rejected = failure.into_response();
    if let Some(request_id) = response.headers().get(BITROUTER_REQUEST_ID_HEADER) {
        rejected
            .headers_mut()
            .insert(BITROUTER_REQUEST_ID_HEADER, request_id.clone());
    }
    rejected
}

enum HttpDelivery {
    Success(crate::gateway::pipeline::execution::DeliveryPermit),
    Failed(
        crate::gateway::pipeline::execution::DeliveryPermit,
        BitrouterError,
    ),
}
struct PreparedHttpResponse {
    response: Response,
    delivery: Option<HttpDelivery>,
    receipt: Option<std::sync::Weak<crate::tenancy::receipts::owner::Owner>>,
}
impl PreparedHttpResponse {
    async fn finish(self) -> Response {
        let result = match self.delivery {
            Some(HttpDelivery::Success(permit)) => permit.deliver().await,
            Some(HttpDelivery::Failed(permit, error)) => permit.fail(error).await,
            None => Ok(()),
        };
        match result {
            Ok(()) => self.response,
            Err(error) => {
                let mut response = match self.receipt.as_ref().and_then(std::sync::Weak::upgrade) {
                    Some(receipt) => receipt
                        .http_failure()
                        .map_or_else(|| error.into_response(), IntoResponse::into_response),
                    None => error.into_response(),
                };
                if let Some(id) = self.response.headers().get(BITROUTER_REQUEST_ID_HEADER) {
                    response
                        .headers_mut()
                        .insert(BITROUTER_REQUEST_ID_HEADER, id.clone());
                }
                response
            }
        }
    }
}
async fn render_execution(
    pipeline: Arc<Pipeline>,
    req: PipelineRequest,
    inbound: ApiProtocol,
    input: PipelineInput,
    request_id: String,
) -> Response {
    prepare_http_response(pipeline, req, inbound, input, request_id)
        .await
        .finish()
        .await
}

fn response_adapter(
    inbound: &ApiProtocol,
    messages_dialect: MessagesDialect,
    responses_stateless: bool,
) -> Option<Box<dyn crate::gateway::model::protocol::InboundAdapter>> {
    if *inbound == ApiProtocol::Messages {
        Some(crate::gateway::model::protocol::messages::inbound_for_dialect(messages_dialect))
    } else if *inbound == ApiProtocol::Responses && responses_stateless {
        Some(crate::gateway::model::protocol::responses::inbound_stateless())
    } else {
        crate::gateway::model::protocol::tenant_adapter_for(inbound)
    }
}

async fn prepare_http_response(
    pipeline: Arc<Pipeline>,
    mut req: PipelineRequest,
    inbound: ApiProtocol,
    input: PipelineInput,
    request_id: String,
) -> PreparedHttpResponse {
    let adapter = if inbound == ApiProtocol::Decisions {
        None
    } else {
        match response_adapter(&inbound, MessagesDialect::Anthropic, false) {
            Some(adapter) => Some(adapter),
            None => {
                return PreparedHttpResponse {
                    response: BitrouterError::bad_request("unsupported inbound model protocol")
                        .into_response(),
                    delivery: None,
                    receipt: None,
                };
            }
        }
    };

    let tenant = req
        .extensions
        .get::<Arc<crate::tenancy::execution::TenantExecution>>()
        .is_some();
    let remote = Arc::new(super::pipeline::executor::executions::RemoteExecutionId::default());
    req.extensions.insert(remote.clone());
    #[cfg(feature = "server-tools")]
    let called = Arc::new(super::pipeline::server_tools::request_mcp::Called::default());
    #[cfg(feature = "server-tools")]
    req.extensions.insert(Arc::clone(&called));
    let recorder = req
        .extensions
        .get::<Arc<conversations::Recorder>>()
        .cloned();
    let mut delivery = None;
    let mut response = if input.stream() {
        stream_response(pipeline.clone(), req, inbound.clone()).await
    } else {
        // `execute_detached`, not `execute`: a non-streaming request must run to
        // completion and settle even if the client disconnects (axum drops this
        // handler future on disconnect). The upstream bills us for the accepted
        // request regardless, so the customer must be billed too.
        match pipeline.execute_detached_prepared(req).await {
            Ok(prepared) => {
                let adapter = if inbound == ApiProtocol::Messages
                    || (inbound == ApiProtocol::Responses && prepared.responses_stateless)
                {
                    response_adapter(
                        &inbound,
                        prepared.messages_dialect,
                        prepared.responses_stateless,
                    )
                } else {
                    adapter
                };
                let rendered = match &input {
                    PipelineInput::Generation(prompt) => {
                        let mut response_prompt = prompt.clone();
                        response_prompt.model = prepared.model_id.clone();
                        prepared
                            .response
                            .result
                            .generation()
                            .zip(adapter.as_ref())
                            .ok_or_else(|| {
                                BitrouterError::internal(
                                    "generation endpoint result operation mismatch",
                                )
                            })
                            .and_then(|(result, adapter)| {
                                adapter
                                    .render_response(
                                        result,
                                        &response_prompt,
                                        &prepared.response.request_id,
                                    )
                                    .map_err(BitrouterError::from)
                            })
                    }
                    PipelineInput::Decisions(request) => prepared
                        .response
                        .result
                        .decisions()
                        .ok_or_else(|| {
                            BitrouterError::internal("Decisions endpoint result operation mismatch")
                        })
                        .and_then(|result| {
                            DecisionsCodec::render_response(result, request)
                                .map_err(BitrouterError::from)
                        }),
                };
                if let (Some(recorder), Ok(reply)) = (&recorder, &rendered) {
                    recorder.save(reply).await;
                }
                let rendered = rendered.and_then(|json| {
                    if tenant {
                        tenant_receipts::json(&json)
                    } else {
                        Ok(Json(json).into_response())
                    }
                });
                match rendered {
                    Ok(response) => {
                        delivery = Some(HttpDelivery::Success(prepared.delivery));
                        response
                    }
                    Err(error) => {
                        delivery = Some(HttpDelivery::Failed(prepared.delivery, error.clone()));
                        error.into_response()
                    }
                }
            }
            Err(e) => e.into_response(),
        }
    };
    #[cfg(feature = "server-tools")]
    if !response.status().is_success() && called.get() {
        response.headers_mut().insert(
            header::HeaderName::from_static("x-should-retry"),
            HeaderValue::from_static("false"),
        );
    }
    // Every admitted pipeline result, including a pre-request rejection,
    // exposes the caller-visible correlation ID.
    if let Ok(value) = HeaderValue::from_str(&request_id) {
        response
            .headers_mut()
            .insert(BITROUTER_REQUEST_ID_HEADER, value);
    }
    if let Some(id) = remote.get() {
        response.headers_mut().insert("bitrouter-execution-id", id);
    }
    PreparedHttpResponse {
        response,
        delivery,
        receipt: None,
    }
}

fn add_inbound_protocol_hint(headers: &mut HeaderMap, inbound: &ApiProtocol) {
    if let Ok(value) = HeaderValue::from_str(inbound.as_str()) {
        headers.insert("x-bitrouter-inbound-protocol", value);
    }
}

fn add_request_id_hint(headers: &mut HeaderMap) -> Result<String> {
    if let Some(value) = headers.get(BITROUTER_REQUEST_ID_HEADER) {
        let request_id = value
            .to_str()
            .map_err(|_| BitrouterError::bad_request("request id header is not valid text"))?
            .trim();
        crate::gateway::pipeline::types::validate_client_request_id(request_id)?;
        return Ok(request_id.to_string());
    }

    let request_id = crate::gateway::pipeline::types::new_request_id();
    if let Ok(value) = HeaderValue::from_str(&request_id) {
        headers.insert(BITROUTER_REQUEST_ID_HEADER, value);
    }
    Ok(request_id)
}

fn response_stream_encoder(
    adapter: &dyn crate::gateway::model::protocol::InboundAdapter,
    inbound: &ApiProtocol,
    request_id: &str,
    model: &str,
    emit_usage: bool,
) -> Box<dyn crate::gateway::model::protocol::StreamEncoder> {
    if *inbound == ApiProtocol::ChatCompletions {
        crate::gateway::model::protocol::chat_completions::stream_encoder(
            request_id, model, emit_usage,
        )
    } else {
        adapter.stream_encoder(request_id, model)
    }
}

/// Build a `text/event-stream` response: pipe the canonical part stream through
/// the inbound protocol's `StreamEncoder`, wrap it in `SseKeepaliveStream`, and
/// stream the wire bytes.
async fn stream_response(
    pipeline: Arc<Pipeline>,
    req: PipelineRequest,
    inbound: ApiProtocol,
) -> Response {
    let adapter = match crate::gateway::model::protocol::tenant_adapter_for(&inbound) {
        Some(a) => a,
        None => {
            return BitrouterError::internal(format!(
                "no inbound adapter for protocol '{inbound}' — Custom protocols are \
                 outbound-only by design"
            ))
            .into_response();
        }
    };
    let request_id = req.request_id.clone();
    let tenant = req
        .extensions
        .get::<Arc<crate::tenancy::execution::TenantExecution>>()
        .cloned();
    let registration = req
        .extensions
        .get::<Arc<crate::tenancy::execution::lifecycle::Registration>>()
        .cloned();
    let recorder = req
        .extensions
        .get::<Arc<conversations::Recorder>>()
        .cloned();
    let keepalive = pipeline.keepalive_interval();
    let emit_usage = req
        .extensions
        .get::<Arc<StreamUsage>>()
        .is_none_or(|usage| usage.expose());

    // Route resolution and the upstream HTTP handshake happen before the SSE
    // response is constructed. Pre-stream failures therefore retain their real
    // HTTP status (notably upstream 429) instead of being trapped inside an
    // already-committed HTTP 200 event stream.
    let prepared = match Arc::clone(&pipeline).execute_stream_prepared(req).await {
        Ok(prepared) => prepared,
        Err(error) => return error.into_response(),
    };
    if let Some(execution) = tenant {
        let Some(registration) = registration else {
            return BitrouterError::UpstreamUnavailable.into_response();
        };
        return tenant_receipts::stream(
            pipeline,
            prepared,
            execution,
            registration,
            inbound,
            request_id,
            emit_usage,
        )
        .unwrap_or_else(IntoResponse::into_response);
    }
    let adapter = if inbound == ApiProtocol::Messages
        || (inbound == ApiProtocol::Responses && prepared.responses_stateless)
    {
        match response_adapter(
            &inbound,
            prepared.messages_dialect,
            prepared.responses_stateless,
        ) {
            Some(adapter) => adapter,
            None => return BitrouterError::UpstreamUnavailable.into_response(),
        }
    } else {
        adapter
    };
    let encoder = response_stream_encoder(
        adapter.as_ref(),
        &inbound,
        &request_id,
        &prepared.model_id,
        emit_usage,
    );
    let frames = wire_frames(encoder, prepared.parts, |frame| {
        let bytes = frame.to_wire()?.into_bytes();
        Ok((frame, bytes))
    });
    let frame_stream = Box::pin(conversations::record(frames, recorder));
    let with_keepalive = SseKeepaliveStream::with_frame(frame_stream, keepalive, || {
        SseFrame::Comment("keepalive".into())
            .to_wire()
            .map(String::into_bytes)
    });
    crate::gateway::http_adapter::response::Reply::sse_body(Body::from_stream(with_keepalive))
        .into_response()
}

/// Encode canonical parts for one downstream transport. A successful terminal
/// is authorized immediately before its last frame is yielded.
fn wire_frames<T: Send + 'static>(
    mut encoder: Box<dyn crate::gateway::model::protocol::StreamEncoder>,
    mut parts: std::pin::Pin<
        Box<
            dyn futures::Stream<
                    Item = Result<crate::gateway::pipeline::execution::PreparedStreamPart>,
                > + Send,
        >,
    >,
    wire: fn(SseFrame) -> std::result::Result<T, bitrouter_ai::conversion::wire::Error>,
) -> impl futures::Stream<Item = std::result::Result<T, bitrouter_ai::conversion::wire::Error>> + Send
{
    async_stream::try_stream! {
        while let Some(item) = parts.next().await {
            match item {
                Ok(prepared) => {
                    let crate::gateway::pipeline::execution::PreparedStreamPart {
                        part,
                        mut delivery,
                    } = prepared;
                    match encoder.encode(&part).map_err(BitrouterError::from) {
                        Ok(mut frames) => {
                            if let Some(permit) = delivery.take() {
                                // A canonical success terminal ends the
                                // prepared stream. Expand both that part and
                                // `encoder.finish()` first, then authorize only
                                // the final wire frame. Earlier expansion
                                // frames remain provisional if the body drops.
                                match parts.next().await {
                                    None => {}
                                    Some(Err(error)) => {
                                        if let Err(authorization_error) =
                                            permit.fail(error.clone()).await
                                        {
                                            for frame in encoder
                                                .encode_stream_error(&authorization_error.stream_error())
                                            {
                                                yield wire(frame)?;
                                            }
                                            return;
                                        }
                                        for frame in encoder.encode_stream_error(&error.stream_error()) {
                                            yield wire(frame)?;
                                        }
                                        return;
                                    }
                                    Some(Ok(_)) => {
                                        let error = BitrouterError::internal(
                                            "prepared stream continued after success terminal",
                                        );
                                        if let Err(authorization_error) =
                                            permit.fail(error.clone()).await
                                        {
                                            for frame in encoder
                                                .encode_stream_error(&authorization_error.stream_error())
                                            {
                                                yield wire(frame)?;
                                            }
                                            return;
                                        }
                                        for frame in encoder.encode_stream_error(&error.stream_error()) {
                                            yield wire(frame)?;
                                        }
                                        return;
                                    }
                                }
                                match encoder.finish().map_err(BitrouterError::from) {
                                    Ok(finish_frames) => frames.extend(finish_frames),
                                    Err(error) => {
                                        if let Err(authorization_error) =
                                            permit.fail(error.clone()).await
                                        {
                                            for frame in encoder
                                                .encode_stream_error(&authorization_error.stream_error())
                                            {
                                                yield wire(frame)?;
                                            }
                                            return;
                                        }
                                        for frame in encoder.encode_stream_error(&error.stream_error()) {
                                            yield wire(frame)?;
                                        }
                                        return;
                                    }
                                }
                                // Encode every byte before authorizing the last frame.
                                let frames = match frames
                                    .into_iter()
                                    .map(wire)
                                    .collect::<std::result::Result<Vec<_>, _>>()
                                {
                                    Ok(frames) => frames,
                                    Err(_) => {
                                        let error = BitrouterError::UpstreamInvalidResponse {
                                            message: "terminal wire encoding failed".into(),
                                            usage: None,
                                        };
                                        let error = match permit.fail(error.clone()).await {
                                            Ok(()) => error,
                                            Err(error) => error,
                                        };
                                        for frame in encoder.encode_stream_error(&error.stream_error()) {
                                            yield wire(frame)?;
                                        }
                                        return;
                                    }
                                };
                                let Some(last) = frames.len().checked_sub(1) else {
                                    // Zero wire frames cannot prove delivery.
                                    let error = BitrouterError::internal(
                                        "successful terminal encoded to zero wire frames",
                                    );
                                    if let Err(authorization_error) = permit.fail(error.clone()).await
                                    {
                                        for frame in
                                            encoder.encode_stream_error(&authorization_error.stream_error())
                                        {
                                            yield wire(frame)?;
                                        }
                                        return;
                                    }
                                    for frame in encoder.encode_stream_error(&error.stream_error()) {
                                        yield wire(frame)?;
                                    }
                                    return;
                                };
                                let mut permit = Some(permit);
                                for (index, frame) in frames.into_iter().enumerate() {
                                    if index == last
                                        && let Some(permit) = permit.take()
                                        && let Err(error) = permit.deliver().await
                                    {
                                        for error_frame in encoder.encode_stream_error(&error.stream_error()) {
                                            yield wire(error_frame)?;
                                        }
                                        return;
                                    }
                                    yield frame;
                                }
                                return;
                            }
                            for frame in frames {
                                yield wire(frame)?;
                            }
                        }
                        Err(error) => {
                            if let Some(permit) = delivery.take() {
                                // Consume prepared EOF on both terminal encoding
                                // paths before joining delivery. This releases
                                // upstream custody; the permit still owns failure
                                // attribution and finalizer compensation.
                                let failure = match parts.next().await {
                                    None => error.clone(),
                                    Some(Err(failure)) => failure,
                                    Some(Ok(_)) => BitrouterError::internal(
                                        "prepared stream continued after success terminal",
                                    ),
                                };
                                if let Err(authorization_error) = permit.fail(failure).await {
                                    for frame in encoder.encode_stream_error(&authorization_error.stream_error()) {
                                        yield wire(frame)?;
                                    }
                                    return;
                                }
                            }
                            for f in encoder.encode_stream_error(&error.stream_error()) {
                                yield wire(f)?;
                            }
                            return;
                        }
                    }
                },
                Err(e) => {
                    // HTTP status is immutable after streaming begins. Emit a
                    // typed protocol-shaped terminal event instead.
                    for f in encoder.encode_stream_error(&e.stream_error()) {
                        yield wire(f)?;
                    }
                    return;
                }
            }
        }
        match encoder.finish().map_err(BitrouterError::from) {
            Ok(frames) => {
                for f in frames {
                    yield wire(f)?;
                }
            }
            Err(error) => {
                for f in encoder.encode_stream_error(&error.stream_error()) {
                    yield wire(f)?;
                }
            }
        }
    }
}

/// The public `error` object, shared by every transport.
fn error_object(error: &BitrouterError) -> serde_json::Value {
    match error {
        BitrouterError::UpstreamBadRequest { error } => error.clone(),
        error => serde_json::json!({
            "message": error.public_message(),
            "type": error.error_type(),
            "code": error.error_code(),
        }),
    }
}

impl IntoResponse for BitrouterError {
    fn into_response(self) -> Response {
        let body = Json(serde_json::json!({"error": error_object(&self)}));
        match self {
            BitrouterError::UpstreamBadRequest { .. } => {
                (StatusCode::BAD_REQUEST, body).into_response()
            }
            error => {
                let status = StatusCode::from_u16(error.status())
                    .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
                //.4 — payment / rate-limit responses must carry the headers
                // that auto-paying clients (e.g. the MPP autopay flow,) and
                // well-behaved API consumers expect. RFC 7235 §4.1 for
                // WWW-Authenticate, RFC 7231 §7.1.3 for Retry-After.
                let mut response = (status, body).into_response();
                apply_error_headers(&mut response, &error);
                response
            }
        }
    }
}

fn apply_error_headers(response: &mut Response, error: &BitrouterError) {
    match error {
        BitrouterError::Unauthorized(_) => {
            // RFC 7235 §3.1: a 401 MUST include a `WWW-Authenticate`
            // header field containing at least one challenge applicable
            // to the resource. BitRouter's primary credential is a virtual
            // API key (`Authorization: Bearer <brvk_...>`).
            if let Ok(v) = header::HeaderValue::from_str("Bearer realm=\"bitrouter\"") {
                response.headers_mut().insert(header::WWW_AUTHENTICATE, v);
            }
        }
        BitrouterError::PaymentRequired(_) => {
            // 402 + WWW-Authenticate: our scheme name (`Bitrouter-MPP`)
            // and params predate the mpp.dev finalised wire format and
            // remain compatible with v0 clients ( will revisit
            // alignment with <https://mpp.dev/protocol/http-402>).
            if let Ok(v) = header::HeaderValue::from_str(
                "Bitrouter-MPP realm=\"bitrouter\", scheme=\"tempo-voucher\"",
            ) {
                response.headers_mut().insert(header::WWW_AUTHENTICATE, v);
            }
        }
        BitrouterError::UpstreamAuth {
            www_authenticate: Some(challenge),
            ..
        } => {
            if let Ok(value) = header::HeaderValue::from_str(challenge) {
                response
                    .headers_mut()
                    .insert(header::WWW_AUTHENTICATE, value);
            }
        }
        BitrouterError::RateLimited {
            retry_after: Some(secs),
        } => {
            if let Ok(v) = header::HeaderValue::from_str(&secs.to_string()) {
                response.headers_mut().insert(header::RETRY_AFTER, v);
            }
        }
        BitrouterError::UpstreamRateLimited { retry_after, .. } => {
            if let Some(secs) = retry_after
                && let Ok(v) = header::HeaderValue::from_str(&secs.to_string())
            {
                response.headers_mut().insert(header::RETRY_AFTER, v);
            }
            response.headers_mut().insert(
                header::HeaderName::from_static("x-bitrouter-error-source"),
                header::HeaderValue::from_static("upstream"),
            );
        }
        _ => {}
    }
}

#[cfg(test)]
pub(crate) mod tests {
    pub(crate) fn build_router(state: super::AppState) -> axum::Router {
        super::build_router_with_options(state, super::RouterOptions::default())
    }

    use super::*;
    use crate::gateway::assembly::PromptTransform;
    use crate::gateway::pipeline::executor::{Executor, MockExecutor, MockResponse};
    use crate::gateway::pipeline::routing::StaticRoutingTable;
    use crate::gateway::pipeline::settlement::{
        RequiredFinalizationContext, RequiredFinalizer, SettlementContext, SettlementRecorder,
    };

    use crate::gateway::pipeline::types::{ExecutionResult, RoutingTarget};

    use crate::gateway::model::target::AuthScheme;
    use crate::gateway::pipeline::builder::PipelineBuilder;
    use crate::gateway::pipeline::context::PipelineContext;
    use crate::gateway::pipeline::executor::StreamPartStream;
    use crate::gateway::pipeline::hooks::{HookDecision, PreRequestHook};
    use async_trait::async_trait;
    use axum::body::to_bytes;
    use axum::http::{Request, header};
    use bitrouter_ai::types::{ApiProtocol, Prompt};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use tower::ServiceExt;

    fn annotated_tool_result(schema: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "tools": [{
                "name": "deploy",
                "inputSchema": schema
            }]
        })
    }

    #[test]
    fn mcp_parameter_headers_validate_nested_primitive_arguments() {
        let tools = annotated_tool_result(serde_json::json!({
            "type": "object",
            "properties": {
                "target": {
                    "type": "object",
                    "properties": {
                        "region": {"type": "string", "x-mcp-header": "Region"}
                    }
                },
                "count": {"type": "integer", "x-mcp-header": "Count"},
                "enabled": {"type": "boolean", "x-mcp-header": "Enabled"}
            }
        }));
        let params = serde_json::json!({
            "name": "deploy",
            "arguments": {
                "target": {"region": "us-east"},
                "count": 42,
                "enabled": true
            }
        });
        let mut headers = HeaderMap::new();
        headers.insert(
            "mcp-param-region",
            "=?base64?dXMtZWFzdA==?=".parse().unwrap(),
        );
        headers.insert("mcp-param-count", "42.0".parse().unwrap());
        headers.insert("mcp-param-enabled", "true".parse().unwrap());

        validate_mcp_tool_parameter_headers(&headers, &params, &tools)
            .expect("matching parameter headers are valid");
    }

    #[test]
    fn mcp_parameter_headers_reject_missing_mismatched_and_spurious_values() {
        let tools = annotated_tool_result(serde_json::json!({
            "type": "object",
            "properties": {
                "tenant": {"type": "string", "x-mcp-header": "Tenant"}
            }
        }));
        let params = serde_json::json!({
            "name": "deploy",
            "arguments": {"tenant": "alpha"}
        });
        let missing = validate_mcp_tool_parameter_headers(&HeaderMap::new(), &params, &tools)
            .expect_err("body value requires a header");
        assert!(missing.contains("missing required Mcp-Param-Tenant"));

        let mut mismatched = HeaderMap::new();
        mismatched.insert("mcp-param-tenant", "beta".parse().unwrap());
        let mismatch = validate_mcp_tool_parameter_headers(&mismatched, &params, &tools)
            .expect_err("header and body must match");
        assert!(mismatch.contains("does not match"));

        let params_without_tenant = serde_json::json!({
            "name": "deploy",
            "arguments": {"tenant": null}
        });
        let spurious =
            validate_mcp_tool_parameter_headers(&mismatched, &params_without_tenant, &tools)
                .expect_err("header must be absent for null arguments");
        assert!(spurious.contains("absent or null"));
    }

    #[test]
    fn mcp_parameter_header_annotations_must_be_reachable_and_unique() {
        let unreachable = annotated_tool_result(serde_json::json!({
            "type": "object",
            "properties": {
                "values": {
                    "type": "array",
                    "items": {"type": "string", "x-mcp-header": "Value"}
                }
            }
        }));
        let params = serde_json::json!({"name": "deploy", "arguments": {}});
        let error = validate_mcp_tool_parameter_headers(&HeaderMap::new(), &params, &unreachable)
            .expect_err("array annotations are not statically reachable");
        assert!(error.contains("properties only"));

        let duplicate = annotated_tool_result(serde_json::json!({
            "type": "object",
            "properties": {
                "a": {"type": "string", "x-mcp-header": "Tenant"},
                "b": {"type": "string", "x-mcp-header": "tenant"}
            }
        }));
        let error = validate_mcp_tool_parameter_headers(&HeaderMap::new(), &params, &duplicate)
            .expect_err("header annotation names are case-insensitively unique");
        assert!(error.contains("duplicate case-insensitive"));
    }

    struct CountingExecutor {
        calls: Arc<AtomicUsize>,
        inner: MockExecutor,
    }

    #[tokio::test]
    async fn ingress_conversion_refusals_are_http_400_before_any_executor_call() -> Result<()> {
        for stream in [false, true] {
            let cases = [
                (
                    "/v1/chat/completions".to_owned(),
                    serde_json::json!({"model":"gpt-5.5","stream":stream,"messages":[{"role":"user","content":[{"type":"text","text":"keep"},{"type":"future-secret","data":"opaque-secret"}]}]}),
                ),
                (
                    "/v1/responses".to_owned(),
                    serde_json::json!({"model":"gpt-5.5","stream":stream,"input":[{"role":"user","content":"keep"},{"type":"future-secret","id":"opaque-secret"}]}),
                ),
                (
                    "/v1/messages".to_owned(),
                    serde_json::json!({"model":"gpt-5.5","stream":stream,"max_tokens":8,"messages":[{"role":"user","content":[{"type":"text","text":"keep"},{"type":"future-secret","data":"opaque-secret"}]}]}),
                ),
                (
                    "/v1/chat/completions".to_owned(),
                    serde_json::json!({"model":"gpt-5.5","stream":stream,"messages":[{"role":"tool","tool_call_id":"c","content":[{"type":"file","file":{"file_data":"data:application/pdf;base64,payload-secret","filename":"name-secret"}}]}]}),
                ),
                (
                    "/v1/responses".to_owned(),
                    serde_json::json!({"model":"gpt-5.5","stream":stream,"input":[{"type":"function_call_output","call_id":"c","output":[{"type":"input_file","file_id":"file-secret","filename":"name-secret"}]}]}),
                ),
                (
                    "/v1/messages".to_owned(),
                    serde_json::json!({"model":"gpt-5.5","stream":stream,"max_tokens":8,"messages":[{"role":"user","content":[{"type":"document","source":{"type":"base64","media_type":"application/pdf","data":"payload-secret"},"context":"context-secret"}]}]}),
                ),
            ];
            for (url, body) in cases {
                let calls = Arc::new(AtomicUsize::new(0));
                let executor = Arc::new(CountingExecutor {
                    calls: calls.clone(),
                    inner: MockExecutor::always_text("must not run"),
                });
                let response = build_router(test_state_with_executor(executor))
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri(url)
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from(
                                serde_json::to_vec(&body).map_err(BitrouterError::internal)?,
                            ))
                            .map_err(BitrouterError::internal)?,
                    )
                    .await
                    .map_err(BitrouterError::internal)?;
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                let bytes = to_bytes(response.into_body(), 64 * 1024)
                    .await
                    .map_err(BitrouterError::internal)?;
                let wire: serde_json::Value =
                    serde_json::from_slice(&bytes).map_err(BitrouterError::internal)?;
                assert_eq!(wire["error"]["code"], "model_conversion_incompatible");
                assert!(!wire.to_string().contains("secret"));
                assert_eq!(calls.load(Ordering::SeqCst), 0);
            }
        }
        Ok(())
    }

    struct RecoveringDrainFinalizer {
        attempts: Arc<AtomicUsize>,
        recovered: Arc<AtomicBool>,
    }

    struct RewriteModel(&'static str);

    impl PromptTransform for RewriteModel {
        fn apply(&self, prompt: &mut Prompt) {
            prompt.model = self.0.to_string();
        }
    }

    struct RecordModelIntent(Arc<std::sync::Mutex<Option<(String, String)>>>);

    struct CountSettlements(Arc<AtomicUsize>);

    type RecordedSettlement = (String, String, Option<String>, u64, u64);

    struct RecordSettlement(Arc<std::sync::Mutex<Vec<RecordedSettlement>>>);

    #[async_trait]
    impl SettlementRecorder for RecordSettlement {
        async fn record(&self, ctx: &mut SettlementContext) -> Result<()> {
            let entry = (
                ctx.provider_id.clone(),
                ctx.model_id.clone(),
                ctx.reasoning_effort.map(|effort| effort.to_string()),
                ctx.prompt_tokens,
                ctx.completion_tokens,
            );
            match self.0.lock() {
                Ok(mut entries) => entries.push(entry),
                Err(poisoned) => poisoned.into_inner().push(entry),
            }
            Ok(())
        }
    }

    #[async_trait]
    impl SettlementRecorder for CountSettlements {
        async fn record(&self, _ctx: &mut SettlementContext) -> Result<()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct RejectHttp;

    #[async_trait]
    impl PreRequestHook for RejectHttp {
        async fn check(&self, _ctx: &mut PipelineContext) -> Result<HookDecision> {
            Ok(HookDecision::Deny(
                crate::gateway::pipeline::hooks::DenyReason::Unauthorized(
                    "blocked by policy".into(),
                ),
            ))
        }
    }

    #[async_trait]
    impl PreRequestHook for RecordModelIntent {
        async fn check(&self, ctx: &mut PipelineContext) -> Result<HookDecision> {
            let observed = (ctx.original_model().to_string(), ctx.model().to_string());
            match self.0.lock() {
                Ok(mut slot) => *slot = Some(observed),
                Err(poisoned) => *poisoned.into_inner() = Some(observed),
            }
            Ok(HookDecision::Allow)
        }
    }

    #[async_trait]
    impl RequiredFinalizer for RecoveringDrainFinalizer {
        async fn finalize(&self, _ctx: &RequiredFinalizationContext) -> Result<()> {
            Ok(())
        }

        async fn drain_pending_work(&self) -> Result<()> {
            self.attempts.fetch_add(1, Ordering::SeqCst);
            if self.recovered.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(BitrouterError::internal(
                    "private production required drain failure",
                ))
            }
        }
    }

    #[async_trait]
    impl Executor for CountingExecutor {
        async fn execute(
            &self,
            target: &RoutingTarget,
            prompt: &Prompt,
            ctx: &PipelineContext,
        ) -> Result<ExecutionResult> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.inner.execute(target, prompt, ctx).await
        }

        async fn execute_stream(
            &self,
            target: &RoutingTarget,
            prompt: &Prompt,
            ctx: &PipelineContext,
        ) -> Result<StreamPartStream> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.inner.execute_stream(target, prompt, ctx).await
        }
    }

    fn test_state_with_models() -> AppState {
        test_state_with_executor(Arc::new(MockExecutor::always_text("ok")))
    }

    #[tokio::test]
    async fn retired_google_endpoints_never_execute()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = build_router(test_state_with_executor(Arc::new(CountingExecutor {
            calls: calls.clone(),
            inner: MockExecutor::always_text("must not execute"),
        })));
        for selector in ["bitrouter/coding", "bitrouter%2Fcoding", "gemini-fixture"] {
            for action in ["generateContent", "streamGenerateContent"] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri(format!("/v1beta/models/{selector}:{action}"))
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from("{}"))?,
                    )
                    .await?;
                assert_eq!(response.status(), axum::http::StatusCode::NOT_FOUND);
            }
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        Ok(())
    }

    #[tokio::test]
    async fn message_threads_are_refused_before_routing() -> anyhow::Result<()> {
        let calls = Arc::new(AtomicUsize::new(0));
        let app = build_router(test_state_with_executor(Arc::new(CountingExecutor {
            calls: calls.clone(),
            inner: MockExecutor::always_text("must not execute"),
        })));
        let send = |thread: serde_json::Value, stream: bool| -> anyhow::Result<_> {
            let body = serde_json::json!({
                "model": "gpt-5.5", "max_tokens": 16, "stream": stream, "thread": thread,
                "messages": [{"role": "user", "content": "hi"}],
            });
            let request = Request::post("/v1/messages")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))?;
            Ok(app.clone().oneshot(request))
        };
        for thread in [
            serde_json::json!({"type": "create"}),
            serde_json::json!({"type": "continue", "previous_message_id": "msg_1"}),
            serde_json::json!("malformed"),
        ] {
            for stream in [false, true] {
                let response = send(thread.clone(), stream)?.await?;
                assert_eq!(response.status(), StatusCode::BAD_REQUEST);
                let body: serde_json::Value =
                    serde_json::from_slice(&to_bytes(response.into_body(), 64 * 1024).await?)?;
                let error = &body["error"];
                assert_eq!(error["type"], "invalid_request_error");
                assert_eq!(
                    error["details"],
                    serde_json::json!({"error_code": "thread_unsupported_request"})
                );
            }
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        Ok(())
    }

    pub(super) fn test_state_with_executor(executor: Arc<dyn Executor>) -> AppState {
        test_state_with(executor, |_| {})
    }

    #[cfg(feature = "server-tools")]
    fn test_state_with_server_tools(executor: Arc<dyn Executor>) -> AppState {
        use crate::gateway::pipeline::server_tools::{
            approval::AllowAll, config::ServerToolLoopConfig, loop_controller::ServerToolLoop,
            toolset::ToolsetRegistry,
        };
        test_state_with(executor, |builder| {
            builder.server_tool_loop(Arc::new(ServerToolLoop::new(
                ToolsetRegistry::new(Vec::new()),
                ServerToolLoopConfig::default(),
                Arc::new(AllowAll),
            )));
        })
    }

    pub(super) fn test_state_with(
        executor: Arc<dyn Executor>,
        configure: impl FnOnce(&mut PipelineBuilder),
    ) -> AppState {
        let table = StaticRoutingTable::new();
        table.insert(
            "gpt-5.5",
            vec![RoutingTarget {
                executions: None,
                registry: None,
                provider_name: "openai-codex".to_string(),
                service_id: "gpt-5.5".to_string(),
                api_base: "https://example.invalid".to_string(),
                api_key: "test-key".to_string(),
                api_protocol: ApiProtocol::Responses,
                chat_token_limit_field: None,
                chat_supports_store: None,
                chat_supports_stream_options: None,
                chat_google_extensions: false,
                compatibility: Default::default(),
                reasoning_effort: None,
                model_constraints: Default::default(),
                account_label: None,
                api_key_override: None,
                api_base_override: None,
                auth_scheme: AuthScheme::XApiKey,
                headers: Vec::new(),
            }],
        );
        let mut builder = PipelineBuilder::new();
        builder.routing_table(Arc::new(table)).executor(executor);
        configure(&mut builder);
        let pipeline = builder.build().unwrap();
        AppState {
            language_model: Arc::new(pipeline),
            mcp: None,
            skip_auth: true,
            metrics_renderer: None,
            prompt_transforms: vec![],
        }
    }

    #[tokio::test]
    async fn http_ingress_preserves_model_before_prompt_transforms() {
        let table = StaticRoutingTable::new();
        table.insert(
            "gpt-5.5",
            vec![RoutingTarget {
                executions: None,
                registry: None,
                provider_name: "openai-codex".to_string(),
                service_id: "gpt-5.5".to_string(),
                api_base: "https://example.invalid".to_string(),
                api_key: "test-key".to_string(),
                api_protocol: ApiProtocol::Responses,
                chat_token_limit_field: None,
                chat_supports_store: None,
                chat_supports_stream_options: None,
                chat_google_extensions: false,
                compatibility: Default::default(),
                reasoning_effort: None,
                model_constraints: Default::default(),
                account_label: None,
                api_key_override: None,
                api_base_override: None,
                auth_scheme: AuthScheme::XApiKey,
                headers: Vec::new(),
            }],
        );
        let observed = Arc::new(std::sync::Mutex::new(None));
        let mut builder = PipelineBuilder::new();
        builder
            .routing_table(Arc::new(table))
            .executor(Arc::new(MockExecutor::always_text("ok")))
            .pre_request_hook(RecordModelIntent(Arc::clone(&observed)));
        let state = AppState {
            language_model: Arc::new(builder.build().unwrap()),
            mcp: None,
            skip_auth: true,
            metrics_renderer: None,
            prompt_transforms: vec![Arc::new(RewriteModel("gpt-5.5"))],
        };
        let request = Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::json!({
                    "model":"caller-model",
                    "messages":[{"role":"user","content":"hello"}]
                })
                .to_string(),
            ))
            .unwrap();

        let _response = build_router(state).oneshot(request).await.unwrap();

        let captured = match observed.lock() {
            Ok(slot) => slot.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        assert_eq!(
            captured,
            Some(("caller-model".to_string(), "gpt-5.5".to_string()))
        );
    }

    #[tokio::test]
    async fn http_turns_preserve_transform_policy_and_settlement()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use bitrouter_ai::types::{Content, FinishReason, GenerateResult, Usage};

        let table = StaticRoutingTable::new();
        table.insert(
            "gpt-5.5",
            vec![RoutingTarget {
                executions: None,
                registry: None,
                provider_name: "test-provider".into(),
                service_id: "gpt-5.5".into(),
                api_base: "https://example.invalid".into(),
                api_key: "test-key".into(),
                api_protocol: ApiProtocol::ChatCompletions,
                chat_token_limit_field: None,
                chat_supports_store: None,
                chat_supports_stream_options: None,
                chat_google_extensions: false,
                compatibility: Default::default(),
                reasoning_effort: None,
                model_constraints: Default::default(),
                account_label: None,
                api_key_override: None,
                api_base_override: None,
                auth_scheme: AuthScheme::Bearer,
                headers: Vec::new(),
            }],
        );
        let result = GenerateResult {
            content: vec![Content::Text {
                text: "ok".into(),
                provider_metadata: Default::default(),
            }],
            usage: Some(Usage {
                prompt_tokens: 10,
                completion_tokens: 5,
                ..Default::default()
            }),
            finish_reason: Some(FinishReason::Stop),
            response_id: None,
            stop_details: None,
            provider_metadata: Default::default(),
        };
        let provider_calls = Arc::new(AtomicUsize::new(0));
        let settlements = Arc::new(AtomicUsize::new(0));
        let settled_routes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = Arc::new(std::sync::Mutex::new(None));
        let app = App::builder()
            .skip_auth(true)
            .prompt_transform(Arc::new(RewriteModel("gpt-5.5")))
            .language_model(|lm| {
                lm.routing_table(Arc::new(table))
                    .executor(Arc::new(CountingExecutor {
                        calls: Arc::clone(&provider_calls),
                        inner: MockExecutor::new(vec![MockResponse::Generate(result)]),
                    }))
                    .pre_request_hook(RecordModelIntent(Arc::clone(&observed)))
                    .settlement_recorder(CountSettlements(Arc::clone(&settlements)))
                    .settlement_recorder(RecordSettlement(Arc::clone(&settled_routes)));
            })
            .build()?;
        let state = AppState {
            language_model: app
                .language_model()
                .cloned()
                .ok_or_else(|| BitrouterError::internal("missing test pipeline"))?,
            mcp: None,
            skip_auth: app.skip_auth(),
            metrics_renderer: None,
            prompt_transforms: app.prompt_transforms().to_vec(),
        };
        let body = serde_json::json!({
            "model": "caller-model",
            "reasoning_effort": "low",
            "messages": [{"role": "user", "content": "hello"}]
        });
        let response = build_router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .header("Idempotency-Key", "ordinary-client-request")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))?,
            )
            .await?;
        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), 1024 * 1024).await?;
        let body: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(body["choices"][0]["message"]["content"], "ok");
        assert_eq!(provider_calls.load(Ordering::SeqCst), 1);
        assert_eq!(settlements.load(Ordering::SeqCst), 1);
        let routes = match settled_routes.lock() {
            Ok(entries) => entries.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        assert_eq!(
            routes,
            vec![(
                "test-provider".into(),
                "gpt-5.5".into(),
                Some("low".into()),
                10,
                5
            ),]
        );
        let captured = match observed.lock() {
            Ok(slot) => slot.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        assert_eq!(
            captured,
            Some(("caller-model".to_string(), "gpt-5.5".to_string()))
        );
        Ok(())
    }

    #[tokio::test]
    async fn rejected_http_turns_do_not_call_provider()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let calls = Arc::new(AtomicUsize::new(0));
        let table = StaticRoutingTable::new();
        let app = App::builder()
            .skip_auth(true)
            .language_model(|lm| {
                lm.routing_table(Arc::new(table))
                    .executor(Arc::new(CountingExecutor {
                        calls: Arc::clone(&calls),
                        inner: MockExecutor::always_text("should not run"),
                    }))
                    .pre_request_hook(RejectHttp);
            })
            .build()?;
        let state = AppState {
            language_model: app
                .language_model()
                .cloned()
                .ok_or_else(|| BitrouterError::internal("missing test pipeline"))?,
            mcp: None,
            skip_auth: true,
            metrics_renderer: None,
            prompt_transforms: Vec::new(),
        };
        let response = build_router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "model": "blocked",
                            "messages": [{"role": "user", "content": "hello"}]
                        })
                        .to_string(),
                    ))?,
            )
            .await?;
        assert!(!response.status().is_success());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        Ok(())
    }

    async fn models_json(user_agent: Option<&str>) -> serde_json::Value {
        let mut builder = Request::builder().uri("/v1/models");
        if let Some(ua) = user_agent {
            builder = builder.header(header::USER_AGENT, ua);
        }
        let response = build_router(test_state_with_models())
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn v1_models_keeps_openai_shape_for_generic_clients() {
        let body = models_json(None).await;
        assert_eq!(body["object"], serde_json::json!("list"));
        assert!(body.get("data").is_some());
        assert!(
            body.get("models").is_none(),
            "generic OpenAI-compatible clients should keep the existing response shape: {body}"
        );
    }

    #[tokio::test]
    async fn v1_models_adds_codex_models_field_for_codex_user_agent() {
        let body = models_json(Some("codex-cli/0.142.5")).await;
        assert_eq!(body["object"], serde_json::json!("list"));
        assert_eq!(body["data"][0]["id"], serde_json::json!("gpt-5.5"));
        assert_eq!(
            body["models"][0]["id"],
            serde_json::json!("gpt-5.5"),
            "Codex CLI expects a top-level models field while the OpenAI data field remains present"
        );
    }

    #[test]
    fn payment_required_emits_www_authenticate() {
        let response =
            BitrouterError::PaymentRequired("send a Tempo voucher".to_string()).into_response();
        assert_eq!(response.status().as_u16(), 402);
        let www_auth = response
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .expect("402 must carry WWW-Authenticate")
            .to_str()
            .unwrap();
        assert!(www_auth.contains("Bitrouter-MPP"));
        assert!(www_auth.contains("tempo-voucher"));
    }

    #[tokio::test]
    async fn upstream_diagnostics_are_not_exposed_in_http_errors() {
        let response = BitrouterError::Upstream {
            status: 500,
            message: "provider secret stack trace".to_string(),
        }
        .into_response();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["error"]["message"], "upstream request failed");
        assert_eq!(body["error"]["code"], "upstream_bad_gateway");
        assert!(!String::from_utf8_lossy(&bytes).contains("secret"));
    }

    #[tokio::test]
    async fn mcp_preflight_rate_limit_keeps_status_headers_and_safe_message()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let response = mcp_pipeline_error_response(
            serde_json::json!(7),
            &BitrouterError::UpstreamRateLimited {
                retry_after: Some(12),
                detail: None,
            },
        );

        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[header::RETRY_AFTER], "12");
        assert_eq!(response.headers()["x-bitrouter-error-source"], "upstream");
        let bytes = to_bytes(response.into_body(), 64 * 1024).await?;
        let value: serde_json::Value = serde_json::from_slice(&bytes)?;
        assert_eq!(value["error"]["message"], "upstream rate limited");
        Ok(())
    }

    #[tokio::test]
    async fn mcp_preflight_upstream_diagnostics_are_not_exposed()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let response = mcp_pipeline_error_response(
            serde_json::json!(7),
            &BitrouterError::Upstream {
                status: 502,
                message: "provider secret stack trace".into(),
            },
        );

        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let bytes = to_bytes(response.into_body(), 64 * 1024).await?;
        let value: serde_json::Value = serde_json::from_slice(&bytes)?;
        assert_eq!(value["error"]["message"], "upstream request failed");
        assert!(!String::from_utf8_lossy(&bytes).contains("secret"));
        Ok(())
    }

    #[test]
    fn mcp_preflight_upstream_auth_preserves_valid_challenges() {
        for status in [401, 403] {
            let response = mcp_pipeline_error_response(
                serde_json::json!(7),
                &BitrouterError::UpstreamAuth {
                    status,
                    www_authenticate: Some(
                        "Bearer realm=\"upstream\", scope=\"files:read\"".into(),
                    ),
                    required_scope: Some("files:read".into()),
                },
            );

            assert_eq!(response.status().as_u16(), status);
            assert_eq!(
                response.headers()[header::WWW_AUTHENTICATE],
                "Bearer realm=\"upstream\", scope=\"files:read\""
            );
        }
    }

    #[test]
    fn mcp_preflight_upstream_auth_omits_malformed_challenge() {
        let response = mcp_pipeline_error_response(
            serde_json::json!(7),
            &BitrouterError::UpstreamAuth {
                status: 401,
                www_authenticate: Some("Bearer\nsecret".into()),
                required_scope: None,
            },
        );

        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(response.headers().get(header::WWW_AUTHENTICATE).is_none());
    }

    #[tokio::test]
    async fn mcp_midstream_upstream_diagnostics_are_not_exposed()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let stream = futures::stream::once(async {
            Err(BitrouterError::Upstream {
                status: 502,
                message: "provider secret stack trace".into(),
            })
        })
        .boxed();
        let response = sse_response(
            serde_json::json!(7),
            "tools/call".to_string(),
            false,
            stream,
        );

        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 64 * 1024).await?;
        let body = String::from_utf8_lossy(&bytes);
        assert!(body.contains("upstream request failed"));
        assert!(!body.contains("secret"));
        Ok(())
    }

    #[test]
    fn unauthorized_emits_www_authenticate_bearer() {
        // RFC 7235 §3.1: 401 MUST include WWW-Authenticate.
        let response = BitrouterError::Unauthorized("no key".to_string()).into_response();
        assert_eq!(response.status().as_u16(), 401);
        let www_auth = response
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .expect("401 must carry WWW-Authenticate (RFC 7235 §3.1)")
            .to_str()
            .unwrap();
        assert!(
            www_auth.starts_with("Bearer "),
            "401 challenge should be Bearer, got: {www_auth}"
        );
    }

    #[test]
    fn rate_limited_emits_retry_after_when_present() {
        let response = BitrouterError::RateLimited {
            retry_after: Some(42),
        }
        .into_response();
        assert_eq!(response.status().as_u16(), 429);
        let retry = response
            .headers()
            .get(header::RETRY_AFTER)
            .expect("429 with retry_after must carry Retry-After")
            .to_str()
            .unwrap();
        assert_eq!(retry, "42");
    }

    #[test]
    fn rate_limited_omits_retry_after_when_unknown() {
        let response = BitrouterError::RateLimited { retry_after: None }.into_response();
        assert_eq!(response.status().as_u16(), 429);
        assert!(
            response.headers().get(header::RETRY_AFTER).is_none(),
            "no Retry-After when the daemon doesn't know how long to wait"
        );
    }

    #[test]
    fn inbound_protocol_hint_is_added_for_prompt_transforms_and_observers() {
        let mut headers = HeaderMap::new();
        headers.insert("x-bitrouter-protocol", "responses".parse().unwrap());

        add_inbound_protocol_hint(&mut headers, &ApiProtocol::Messages);

        assert_eq!(
            headers
                .get("x-bitrouter-inbound-protocol")
                .and_then(|v| v.to_str().ok()),
            Some("messages")
        );
        assert_eq!(
            headers
                .get("x-bitrouter-protocol")
                .and_then(|v| v.to_str().ok()),
            Some("responses"),
            "operator/client explicit protocol hint should remain available"
        );
    }

    #[test]
    fn request_id_hint_prefers_existing_capture_header_and_is_preserved() {
        let mut headers = HeaderMap::new();
        headers.insert("x-bitrouter-request-id", "bench-req-001".parse().unwrap());

        let request_id = add_request_id_hint(&mut headers).unwrap();

        assert_eq!(request_id, "bench-req-001");
        assert_eq!(
            headers
                .get("x-bitrouter-request-id")
                .and_then(|v| v.to_str().ok()),
            Some("bench-req-001")
        );
    }

    #[test]
    fn request_id_hint_inserts_generated_id_when_missing() {
        let mut headers = HeaderMap::new();

        let request_id = add_request_id_hint(&mut headers).unwrap();

        assert!(request_id.starts_with(crate::gateway::pipeline::types::GENERATED_REQUEST_PREFIX));
        assert!(
            add_request_id_hint(&mut headers).is_err(),
            "a client cannot claim the server namespace"
        );
        assert_eq!(
            headers
                .get("x-bitrouter-request-id")
                .and_then(|v| v.to_str().ok()),
            Some(request_id.as_str())
        );
    }

    #[tokio::test]
    async fn responses_rejects_overlong_request_id_before_upstream_for_both_modes() {
        for stream in [false, true] {
            let calls = Arc::new(AtomicUsize::new(0));
            let executor = Arc::new(CountingExecutor {
                calls: calls.clone(),
                inner: MockExecutor::always_text("must not run"),
            });
            let response = build_router(test_state_with_executor(executor))
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/v1/responses")
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(BITROUTER_REQUEST_ID_HEADER, "x".repeat(129))
                        .body(Body::from(
                            serde_json::json!({
                                "model": "gpt-5.5",
                                "input": "ping",
                                "stream": stream
                            })
                            .to_string(),
                        ))
                        .unwrap(),
                )
                .await
                .unwrap();

            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn upstream_rate_limit_has_wrapped_code_source_and_retry_after() {
        let response = BitrouterError::UpstreamRateLimited {
            retry_after: Some(12),
            detail: None,
        }
        .into_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()[header::RETRY_AFTER], "12");
        assert_eq!(response.headers()["x-bitrouter-error-source"], "upstream");
        let value: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 64 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(value["error"]["type"], "rate_limit_error");
        assert_eq!(value["error"]["code"], "upstream_rate_limited");
        assert_eq!(value["error"]["message"], "upstream rate limited");
    }

    #[tokio::test]
    async fn upstream_bad_request_passthroughs_object_without_invented_metadata() {
        let response = BitrouterError::UpstreamBadRequest {
            error: serde_json::json!({
                "message": "max_tokens rejected",
                "param": "max_tokens"
            }),
        }
        .into_response();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(response.headers().get("x-bitrouter-error-source").is_none());
        let value: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 64 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "error": {
                    "message": "max_tokens rejected",
                    "param": "max_tokens"
                }
            })
        );
    }

    #[tokio::test]
    async fn upstream_bad_request_passthroughs_string() {
        let response = BitrouterError::UpstreamBadRequest {
            error: serde_json::json!("bad temperature"),
        }
        .into_response();

        let value: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 64 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(value, serde_json::json!({"error": "bad temperature"}));
    }

    #[tokio::test]
    async fn wire_encoding_failure_ends_body_before_later_success() -> anyhow::Result<()> {
        use bitrouter_ai::types::{FinishReason, StreamPart};
        let executor = MockExecutor::new(vec![MockResponse::Stream(vec![
            StreamPart::TextDelta {
                text: "\0".repeat(bitrouter_ai::conversion::wire::DEFAULT_JSON_LIMIT / 6),
            },
            StreamPart::Finish {
                reason: FinishReason::Stop,
            },
        ])]);
        let response = build_router(test_state_with_executor(Arc::new(executor)))
            .oneshot(
                Request::post("/v1/chat/completions")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({"model":"gpt-5.5", "messages":[], "stream":true})
                            .to_string(),
                    ))?,
            )
            .await?;
        anyhow::ensure!(response.status() == StatusCode::OK);
        let mut body = response.into_body().into_data_stream();
        let mut saw_error = false;
        while let Some(frame) = body.next().await {
            match frame {
                Ok(bytes) => anyhow::ensure!(!bytes.windows(6).any(|window| window == b"[DONE]")),
                Err(_) => {
                    saw_error = true;
                    break;
                }
            }
        }
        anyhow::ensure!(saw_error, "oversized encoded output must fail the body");
        anyhow::ensure!(
            body.next().await.is_none(),
            "body resumed after wire failure"
        );
        Ok(())
    }

    #[tokio::test]
    async fn oversized_terminal_is_replaced_before_success_delivery() -> anyhow::Result<()> {
        use bitrouter_ai::types::{FinishReason, StreamPart};
        // The ordinary delta fits. Only serialization of the terminal's
        // escaped finish reason exceeds the wire bound.
        let executor = MockExecutor::new(vec![MockResponse::Stream(vec![
            StreamPart::TextDelta {
                text: "prefix".into(),
            },
            StreamPart::Finish {
                reason: FinishReason::Other(
                    "\0".repeat(bitrouter_ai::conversion::wire::DEFAULT_JSON_LIMIT / 6),
                ),
            },
        ])]);
        let response = build_router(test_state_with_executor(Arc::new(executor)))
            .oneshot(
                Request::post("/v1/chat/completions")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({"model":"gpt-5.5", "messages":[], "stream":true})
                            .to_string(),
                    ))?,
            )
            .await?;
        anyhow::ensure!(response.status() == StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 64 * 1024).await?;
        let wire = std::str::from_utf8(&bytes)?;
        anyhow::ensure!(wire.contains("prefix"));
        anyhow::ensure!(wire.contains("upstream_invalid_response"));
        for data in wire.lines().filter_map(|line| line.strip_prefix("data: ")) {
            // The application retains its error-then-DONE compatibility trailer.
            if data == "[DONE]" {
                continue;
            }
            let value: serde_json::Value = serde_json::from_str(data)?;
            if let Some(choices) = value["choices"].as_array() {
                anyhow::ensure!(
                    choices
                        .iter()
                        .all(|choice| choice["finish_reason"].is_null())
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn streaming_preflight_rate_limit_keeps_http_429() {
        let state =
            test_state_with_executor(Arc::new(MockExecutor::new(vec![MockResponse::Error(
                BitrouterError::UpstreamRateLimited {
                    retry_after: Some(7),
                    detail: None,
                },
            )])));
        let response = build_router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "model": "gpt-5.5",
                            "messages": [{"role": "user", "content": "ping"}],
                            "stream": true
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_ne!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/event-stream")
        );
        assert_eq!(response.headers()[header::RETRY_AFTER], "7");
    }

    #[tokio::test]
    async fn streaming_preflight_upstream_bad_request_keeps_http_400() {
        let state =
            test_state_with_executor(Arc::new(MockExecutor::new(vec![MockResponse::Error(
                BitrouterError::UpstreamBadRequest {
                    error: serde_json::json!({
                        "message": "temperature is unsupported",
                        "param": "temperature"
                    }),
                },
            )])));
        let response = build_router(state)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/chat/completions")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(
                        serde_json::json!({
                            "model": "gpt-5.5",
                            "messages": [{"role": "user", "content": "ping"}],
                            "stream": true
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();

        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_ne!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("text/event-stream")
        );
        assert!(response.headers().get("x-bitrouter-error-source").is_none());
        let value: serde_json::Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 64 * 1024).await.unwrap())
                .unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "error": {
                    "message": "temperature is unsupported",
                    "param": "temperature"
                }
            })
        );
    }

    #[cfg(feature = "server-tools")]
    #[tokio::test]
    async fn streaming_preflight_rate_limit_with_server_tools_keeps_http_429()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let state =
            test_state_with_server_tools(Arc::new(MockExecutor::new(vec![MockResponse::Error(
                BitrouterError::UpstreamRateLimited {
                    retry_after: Some(7),
                    detail: None,
                },
            )])));
        let request = Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                serde_json::json!({
                    "model": "gpt-5.5",
                    "messages": [{"role": "user", "content": "ping"}],
                    "stream": true
                })
                .to_string(),
            ))?;
        let response = build_router(state).oneshot(request).await?;
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_ne!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok()),
            Some("text/event-stream")
        );
        assert_eq!(response.headers()[header::RETRY_AFTER], "7");
        assert_eq!(response.headers()["x-bitrouter-error-source"], "upstream");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn graceful_shutdown_waits_for_required_drain_recovery_after_server_stops()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let accepting = Arc::new(AtomicBool::new(true));
        let attempts = Arc::new(AtomicUsize::new(0));
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel();
        let server_accepting = accepting.clone();
        let server = async move {
            stop_rx
                .await
                .map_err(|_| BitrouterError::internal("test server shutdown sender disappeared"))?;
            server_accepting.store(false, Ordering::SeqCst);
            Ok(())
        };
        let drain_attempts = attempts.clone();
        let drain_accepting = accepting.clone();
        let shutdown = tokio::spawn(complete_graceful_shutdown(
            server,
            move || {
                let attempt = drain_attempts.fetch_add(1, Ordering::SeqCst);
                let accepting = drain_accepting.load(Ordering::SeqCst);
                async move {
                    assert!(
                        !accepting,
                        "required drain ran while requests were accepted"
                    );
                    if attempt == 0 {
                        Err(BitrouterError::internal("private required drain failure"))
                    } else {
                        Ok(7)
                    }
                }
            },
            std::time::Duration::from_millis(250),
        ));

        tokio::task::yield_now().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 0);
        stop_tx
            .send(())
            .map_err(|_| "test server shutdown receiver disappeared")?;
        tokio::task::yield_now().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        assert!(
            !shutdown.is_finished(),
            "one drain error completed shutdown"
        );

        tokio::time::advance(std::time::Duration::from_millis(249)).await;
        tokio::task::yield_now().await;
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
        tokio::time::advance(std::time::Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(shutdown.await??, 7);
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[tokio::test]
    async fn external_shutdown_entrypoint_uses_required_pipeline_drain()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let attempts = Arc::new(AtomicUsize::new(0));
        let recovered = Arc::new(AtomicBool::new(false));
        let finalizer = RecoveringDrainFinalizer {
            attempts: attempts.clone(),
            recovered: recovered.clone(),
        };
        let app = App::builder()
            .language_model(move |builder| {
                builder
                    .routing_table(Arc::new(StaticRoutingTable::new()))
                    .executor(Arc::new(MockExecutor::always_text("unused")))
                    .required_finalizer(finalizer);
            })
            .build()?;
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            app.serve_with_shutdown("127.0.0.1:0", async move {
                let _ = shutdown_rx.await;
            })
            .await
        });
        shutdown_tx
            .send(())
            .map_err(|_| "external shutdown receiver disappeared")?;
        tokio::time::timeout(Duration::from_secs(2), async {
            while attempts.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .map_err(|_| "required pipeline drain did not start")?;
        assert!(
            !server.is_finished(),
            "the external shutdown entry point swallowed the required drain error"
        );

        recovered.store(true, Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(2), server)
            .await
            .map_err(|_| "server did not finish after required drain recovery")???;
        assert!(attempts.load(Ordering::SeqCst) >= 2);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn persistent_required_drain_failure_stays_serial_and_pending()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let accepting = Arc::new(AtomicBool::new(true));
        let attempts = Arc::new(AtomicUsize::new(0));
        let active = Arc::new(AtomicUsize::new(0));
        let max_active = Arc::new(AtomicUsize::new(0));
        let server_accepting = accepting.clone();
        let server = async move {
            server_accepting.store(false, Ordering::SeqCst);
            Ok(())
        };
        let drain_attempts = attempts.clone();
        let drain_active = active.clone();
        let drain_max_active = max_active.clone();
        let drain_accepting = accepting.clone();
        let shutdown = tokio::spawn(complete_graceful_shutdown(
            server,
            move || {
                drain_attempts.fetch_add(1, Ordering::SeqCst);
                let concurrent = drain_active.fetch_add(1, Ordering::SeqCst) + 1;
                drain_max_active.fetch_max(concurrent, Ordering::SeqCst);
                let accepting = drain_accepting.load(Ordering::SeqCst);
                let active = drain_active.clone();
                async move {
                    assert!(
                        !accepting,
                        "required drain ran while requests were accepted"
                    );
                    active.fetch_sub(1, Ordering::SeqCst);
                    Err(BitrouterError::internal("private persistent drain failure"))
                }
            },
            std::time::Duration::from_millis(250),
        ));

        tokio::task::yield_now().await;
        let retained_active_references = Arc::strong_count(&active);
        for _ in 0..64 {
            tokio::time::advance(std::time::Duration::from_millis(250)).await;
            tokio::task::yield_now().await;
        }
        assert!(!shutdown.is_finished());
        assert_eq!(attempts.load(Ordering::SeqCst), 65);
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(max_active.load(Ordering::SeqCst), 1);
        assert_eq!(Arc::strong_count(&active), retained_active_references);
        assert!(!accepting.load(Ordering::SeqCst));
        shutdown.abort();
        assert!(shutdown.await.is_err());
        Ok(())
    }
}
