//! [`Executor`] backed by the official [rmcp](https://github.com/modelcontextprotocol/rust-sdk)
//! client.
//!
//! Dispatches `tools/list`, `tools/call`, `resources/list`, `resources/read`,
//! `resources/templates/list`, `prompts/list`, and `prompts/get` to typed rmcp
//! peer methods. The MCP spec method catalogue is at
//! <https://modelcontextprotocol.io/specification/2025-06-18>.
//!
//! Beyond that catalogue, the methods in [`RELAYED_EXTENSION_METHODS`] are
//! capability-gated and relayed via rmcp's `CustomRequest`. Everything else still comes
//! back as JSON-RPC "Method not found" (`-32601`) — the relay is an
//! **allowlist**, not a passthrough, so the gateway never becomes an arbitrary
//! JSON-RPC tunnel into upstreams the inbound caller could not otherwise
//! reach.
//!
//! Connections are pooled per server-name and lazily started through the
//! configured lifecycle: modern `server/discover` with rmcp's classified
//! legacy fallback for the default `auto`, or legacy `initialize` when forced
//! with `latest`.
//! Subsequent requests reuse the same [`RunningService`]. There is no idle
//! eviction in v1.0 — the pool grows to the number of distinct servers reached.
//!
//! **The pool key is the server name alone, which makes upstream credentials
//! daemon-scoped rather than caller-scoped.** Every caller of the daemon shares
//! one connection to a given upstream, authenticated with the static headers
//! from `bitrouter.yaml`. Anyone adding per-caller credentials must re-key this
//! pool by `(server, credential)` first: deriving headers per request without
//! that would be silently ineffective, since the second caller would reuse the
//! first caller's already-authenticated connection. See the connection ownership discussion in
//! `specs/behavior/gateway/README.md`.

use crate::skills::protocol::SkillEntryExt;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use futures::stream::{self, BoxStream, StreamExt};
use rmcp::ServiceExt;
use rmcp::handler::client::ClientHandler;
use rmcp::handler::client::progress::ProgressDispatcher;
use rmcp::model::{
    CallToolRequest, CallToolRequestParams, ClientConfig, ClientRequest, CustomRequest,
    ElicitRequestParams, ElicitResult, ErrorCode, ErrorData as McpError, GetPromptRequestParams,
    Implementation, ProgressNotificationParam, ProtocolVersion, ReadResourceRequestParams,
    ServerResult,
};
#[expect(
    deprecated,
    reason = "rmcp ClientHandler still requires the SEP-2577-deprecated request types"
)]
use rmcp::model::{CreateMessageRequestParams, CreateMessageResult, ListRootsResult};
use rmcp::service::{
    ClientCacheConfig, ClientLifecycleMode, ClientServiceExt, NotificationContext, Peer,
    PeerRequestOptions, RequestContext, RoleClient, RunningService,
};
use tokio::sync::{Mutex, broadcast};

use super::{
    Executor, InvalidationEvent, InvalidationKind, McpRequest, McpResponse, McpStreamPart,
    McpTarget,
};
use crate::config::mcp::McpTransport;
use crate::gateway::error::BitrouterError;
use crate::gateway::error::Result;

/// Extension methods eligible for capability-gated relay via `CustomRequest`.
///
/// All three are SEP-2640 (`io.modelcontextprotocol/skills`): `skills/list`
/// and `skills/get` are mandatory for a server declaring that extension, and
/// `resources/directory/read` is its optional `directoryRead` feature.
///
/// This is an allowlist by design. Forwarding *any* unrecognised method would
/// turn the gateway into a general JSON-RPC tunnel, letting an inbound caller
/// invoke upstream surface that the gateway never meant to expose.
pub const RELAYED_EXTENSION_METHODS: &[&str] = &[
    crate::skills::wire::SKILLS_LIST_METHOD,
    crate::skills::wire::SKILLS_GET_METHOD,
    crate::skills::wire::RESOURCES_DIRECTORY_READ_METHOD,
];

/// [`ClientHandler`] for upstream MCP servers reached through [`RmcpExecutor`].
///
/// Holds a per-connection [`ProgressDispatcher`] so `execute_streaming` can
/// subscribe to `notifications/progress` and forward them as
/// [`McpStreamPart::Notification`]. Also forwards
/// `notifications/tools/list_changed` (and siblings) onto the shared
/// invalidation channel so a [`super::CachingExecutor`] can evict stale
/// entries promptly.
#[derive(Debug, Clone)]
struct BitrouterMcpClient {
    server_name: String,
    progress: Arc<ProgressDispatcher>,
    invalidation: Arc<broadcast::Sender<InvalidationEvent>>,
    /// Version and lifecycle to select when starting the upstream connection.
    protocol_version: ProtocolVersion,
}

impl ClientHandler for BitrouterMcpClient {
    fn get_info(&self) -> ClientConfig {
        let mut info = ClientConfig::default();
        info.client_info = Implementation::new("bitrouter", env!("CARGO_PKG_VERSION"));
        info.protocol_version = self.protocol_version.clone();
        info
    }

    fn on_progress(
        &self,
        params: ProgressNotificationParam,
        _context: NotificationContext<RoleClient>,
    ) -> impl std::future::Future<Output = ()> + Send + '_ {
        let dispatcher = self.progress.clone();
        async move {
            dispatcher.handle_notification(params).await;
        }
    }

    fn on_tool_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl std::future::Future<Output = ()> + Send + '_ {
        let server_name = self.server_name.clone();
        let tx = self.invalidation.clone();
        async move {
            let _ = tx.send(InvalidationEvent {
                server_name,
                kind: InvalidationKind::Tools,
            });
        }
    }

    fn on_resource_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl std::future::Future<Output = ()> + Send + '_ {
        let server_name = self.server_name.clone();
        let tx = self.invalidation.clone();
        async move {
            let _ = tx.send(InvalidationEvent {
                server_name,
                kind: InvalidationKind::Resources,
            });
        }
    }

    fn on_prompt_list_changed(
        &self,
        _context: NotificationContext<RoleClient>,
    ) -> impl std::future::Future<Output = ()> + Send + '_ {
        let server_name = self.server_name.clone();
        let tx = self.invalidation.clone();
        async move {
            let _ = tx.send(InvalidationEvent {
                server_name,
                kind: InvalidationKind::Prompts,
            });
        }
    }

    // Server→client requests — `sampling/createMessage`, `elicitation/create`,
    // `roots/list`. The bitrouter gateway is stateless: the inbound client
    // connected via a single HTTP request, with no channel back through which
    // we could relay a server→client request. Rather than rmcp's silent
    // defaults (the spec's #1 silent-breakage complaint of MCP-through-gateway
    // in 2026), we surface an explicit, spec-shaped `-32601` so the upstream
    // server's tool-call logic sees the rejection and can branch on it.
    #[expect(
        deprecated,
        reason = "rmcp ClientHandler still requires the SEP-2577-deprecated sampling types"
    )]
    fn create_message(
        &self,
        _params: CreateMessageRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> impl std::future::Future<Output = std::result::Result<CreateMessageResult, McpError>> + Send + '_
    {
        let server = self.server_name.clone();
        async move {
            tracing::warn!(
                server = %server,
                method = "sampling/createMessage",
                "mcp gateway rejected server→client request (stateless inbound)",
            );
            Err(deny_error("sampling/createMessage"))
        }
    }

    fn create_elicitation(
        &self,
        _request: ElicitRequestParams,
        _context: RequestContext<RoleClient>,
    ) -> impl std::future::Future<Output = std::result::Result<ElicitResult, McpError>> + Send + '_
    {
        let server = self.server_name.clone();
        async move {
            tracing::warn!(
                server = %server,
                method = "elicitation/create",
                "mcp gateway rejected server→client request (stateless inbound)",
            );
            Err(deny_error("elicitation/create"))
        }
    }

    #[expect(
        deprecated,
        reason = "rmcp ClientHandler still requires the SEP-2577-deprecated roots type"
    )]
    fn list_roots(
        &self,
        _context: RequestContext<RoleClient>,
    ) -> impl std::future::Future<Output = std::result::Result<ListRootsResult, McpError>> + Send + '_
    {
        let server = self.server_name.clone();
        async move {
            tracing::warn!(
                server = %server,
                method = "roots/list",
                "mcp gateway rejected server→client request (stateless inbound)",
            );
            Err(deny_error("roots/list"))
        }
    }
}

fn deny_error(method: &'static str) -> McpError {
    McpError::new(
        ErrorCode::METHOD_NOT_FOUND,
        format!(
            "bitrouter gateway does not relay server→client requests. The inbound client \
             connected statelessly; configure a direct MCP client connection if you need \
             {method}."
        ),
        None,
    )
}

/// One pooled upstream connection — the running rmcp service plus the
/// progress dispatcher its client holds (cloned-Arc) so the executor can
/// subscribe per call.
#[derive(Clone)]
struct PooledConnection {
    service: Arc<RunningService<RoleClient, BitrouterMcpClient>>,
    progress: Arc<ProgressDispatcher>,
}

/// Pooled rmcp client used by [`RmcpExecutor`], keyed by server name.
///
/// The key is deliberately *only* the server name: upstream credentials come
/// from static per-server config (see [`connect`]), so one pooled connection
/// carries exactly one upstream principal and every downstream caller of that
/// server shares it. Anything that makes the upstream identity vary per caller
/// — forwarding a caller's own token upstream, say — invalidates that and must
/// widen this key, because SEP-2549 `private`-scoped responses and any
/// per-principal upstream state would otherwise be shared across callers.
type Pool = Mutex<HashMap<String, PooledConnection>>;

/// Broadcast capacity for the invalidation channel. Sized to absorb a burst
/// of `notifications/*_list_changed` from a freshly reconnected server
/// without dropping events for the caching subscriber.
const INVALIDATION_CHANNEL_CAPACITY: usize = 256;

/// [`Executor`] that forwards [`McpRequest`]s to upstream MCP servers via
/// rmcp.
pub struct RmcpExecutor {
    pool: Pool,
    invalidation_tx: Arc<broadcast::Sender<InvalidationEvent>>,
    protocol_version: ProtocolVersion,
}

impl Default for RmcpExecutor {
    fn default() -> Self {
        let (tx, _rx) = broadcast::channel(INVALIDATION_CHANNEL_CAPACITY);
        Self {
            pool: Default::default(),
            invalidation_tx: Arc::new(tx),
            protocol_version: ProtocolVersion::LATEST_WITH_INITIALIZE,
        }
    }
}

impl RmcpExecutor {
    /// Fresh executor with an empty connection pool, dialing upstreams at
    /// [`ProtocolVersion::LATEST_WITH_INITIALIZE`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Select `version` and its startup lifecycle instead of
    /// [`ProtocolVersion::LATEST_WITH_INITIALIZE`].
    ///
    /// `LATEST_WITH_INITIALIZE` uses the `initialize` path. `2026-07-28` uses rmcp's
    /// `Auto` lifecycle: it probes with `server/discover`, falls back after the
    /// 10-second discovery timeout or a correlated JSON-RPC error classified
    /// as legacy, and does not fall back for transport failures, malformed or
    /// uncorrelated responses, or modern rejection codes. The modern version
    /// also permits `tools/call` to return MRTR `input_required` or a Tasks
    /// handle, which `map_call_tool_result` turns into explicit errors.
    ///
    /// Applies to connections opened after this call; pooled ones keep the
    /// version they negotiated.
    pub fn with_protocol_version(mut self, version: ProtocolVersion) -> Self {
        self.protocol_version = version;
        self
    }

    /// Subscribe to upstream cache-invalidation notifications. Each
    /// `notifications/tools/list_changed` (or sibling) from any pooled server
    /// produces one event on this channel — typically consumed by a
    /// [`super::caching_executor::CachingExecutor`].
    pub fn invalidation_receiver(&self) -> broadcast::Receiver<InvalidationEvent> {
        self.invalidation_tx.subscribe()
    }

    async fn connection_for(
        &self,
        server_name: &str,
        transport: &McpTransport,
    ) -> Result<PooledConnection> {
        // Fast path: already connected.
        if let Some(existing) = self.pool.lock().await.get(server_name).cloned() {
            return Ok(existing);
        }
        // Slow path: dial. We drop the lock across the network round-trip so
        // a slow startup against one server can't block lookups for
        // another. If two requests race to dial the same server, both will
        // dial; the second one's value silently replaces the first in the
        // pool — fine because either RunningService is correct.
        let progress = Arc::new(ProgressDispatcher::new());
        let client = BitrouterMcpClient {
            server_name: server_name.to_string(),
            progress: progress.clone(),
            invalidation: self.invalidation_tx.clone(),
            protocol_version: self.protocol_version.clone(),
        };
        let service = connect(server_name, transport, client).await?;
        // rmcp 3.x allocates a per-`Peer` SEP-2549 response cache that is
        // *enabled by default*. We already cache upstream results one layer up
        // in `CachingExecutor`, which rmcp's cannot replace: ours evicts on
        // `notifications/*_list_changed`, bounds itself per server with an LRU,
        // and keys by aggregate member. Stacking the two would also inherit
        // rmcp's `serve_stale_on_error: true` — a failed re-fetch silently
        // returning a stale response underneath us. One cache, ours.
        service
            .peer()
            .set_response_cache_config(ClientCacheConfig::disabled())
            .await;
        let entry = PooledConnection {
            service: Arc::new(service),
            progress,
        };
        self.pool
            .lock()
            .await
            .insert(server_name.to_string(), entry.clone());
        Ok(entry)
    }
}

/// How to open a connection for the protocol version the executor is
/// configured to request.
///
/// MCP `2026-07-28` removed the `initialize` handshake (SEP-2575): a client on
/// that version opens with `server/discover` and then sends self-contained
/// requests. Declaring `2026-07-28` inside an `initialize` — a method the
/// version does not define — would be incoherent, and a conformant non-rmcp
/// server would reject it outright.
///
/// So the opt-in switches lifecycle, not just the version string:
///
/// - `latest` keeps rmcp's plain `serve` (the `initialize` handshake).
/// - `auto` and `2026-07-28` use [`ClientLifecycleMode::Auto`], which probes
///   `server/discover` and applies rmcp's classified fallback: a 10-second
///   timeout or a complete, correlated non-modern JSON-RPC error retries with
///   legacy `initialize`; transport failures, malformed or uncorrelated
///   responses, and modern rejection codes remain errors.
///
/// The explicitly forced legacy path never reaches this branch. Keep this
/// wording synchronized with the pinned rmcp implementation: the fallback is
/// broader than `METHOD_NOT_FOUND`, but it is not a catch-all downgrade.
fn lifecycle_for(version: &ProtocolVersion) -> Option<ClientLifecycleMode> {
    (version.as_str() >= ProtocolVersion::V_2026_07_28.as_str()).then(|| {
        ClientLifecycleMode::Auto {
            preferred_versions: vec![version.clone()],
            legacy_version: Some(ProtocolVersion::LATEST_WITH_INITIALIZE),
        }
    })
}

async fn connect(
    server_name: &str,
    transport: &McpTransport,
    client: BitrouterMcpClient,
) -> Result<RunningService<RoleClient, BitrouterMcpClient>> {
    let lifecycle = lifecycle_for(&client.protocol_version);
    match transport {
        McpTransport::Http { url, headers } => {
            // Streamable HTTP transport per the MCP spec
            // <https://modelcontextprotocol.io/specification/2025-06-18/basic/transports#streamable-http>.
            //
            // We construct the transport via `from_config`, which uses rmcp's
            // reqwest client. rmcp and the workspace intentionally resolve to
            // the same reqwest line so transport errors can be downcast below.
            use http::{HeaderName, HeaderValue};
            let mut header_map: std::collections::HashMap<HeaderName, HeaderValue> =
                std::collections::HashMap::new();
            for (k, v) in headers {
                let name: HeaderName = k.parse().map_err(|e| {
                    BitrouterError::internal(format!(
                        "mcp '{server_name}': invalid header name '{k}': {e}"
                    ))
                })?;
                let value: HeaderValue = v.parse().map_err(|e| {
                    BitrouterError::internal(format!(
                        "mcp '{server_name}': invalid header value for '{k}': {e}"
                    ))
                })?;
                header_map.insert(name, value);
            }
            let cfg =
                rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(
                    url.clone(),
                )
                .custom_headers(header_map);
            let transport = rmcp::transport::StreamableHttpClientTransport::from_config(cfg);
            match lifecycle {
                Some(lifecycle) => client.serve_with_lifecycle(transport, lifecycle).await,
                None => client.serve(transport).await,
            }
            .map_err(|e| map_initialize_error(server_name, e))
        }
        McpTransport::Stdio { command, args, env } => {
            // stdio child-process transport per the MCP spec
            // <https://modelcontextprotocol.io/specification/2025-06-18/basic/transports#stdio>.
            let mut cmd = tokio::process::Command::new(command);
            cmd.args(args);
            for (k, v) in env {
                cmd.env(k, v);
            }
            let transport = rmcp::transport::TokioChildProcess::new(cmd)
                .map_err(|e| upstream(server_name, format!("spawning '{command}': {e}")))?;
            match lifecycle {
                Some(lifecycle) => client.serve_with_lifecycle(transport, lifecycle).await,
                None => client.serve(transport).await,
            }
            .map_err(|e| map_initialize_error(server_name, e))
        }
    }
}

fn upstream(server: &str, msg: impl Into<String>) -> BitrouterError {
    BitrouterError::Upstream {
        status: 502,
        message: format!("mcp '{server}': {}", msg.into()),
    }
}

fn bad_params(server: &str, method: &str, msg: impl std::fmt::Display) -> BitrouterError {
    BitrouterError::bad_request(format!("mcp '{server}' {method}: {msg}"))
}

/// Consult this exact connection's negotiated declaration on every dispatch.
/// A gateway declaration or a previous pooled connection grants no authority.
fn require_skills_capability(peer: &Peer<RoleClient>, server: &str, method: &str) -> Result<()> {
    let info = peer.peer_info().ok_or_else(|| {
        BitrouterError::NotFound(format!("mcp '{server}': no observed server capabilities"))
    })?;
    let settings = info
        .capabilities
        .extensions
        .as_ref()
        .and_then(|extensions| extensions.get(crate::skills::wire::SKILLS_EXTENSION_ID));
    if info.capabilities.resources.is_none() || settings.is_none() {
        return Err(BitrouterError::NotFound(format!(
            "mcp '{server}': '{method}' requires this connection to declare Resources and {}",
            crate::skills::wire::SKILLS_EXTENSION_ID,
        )));
    }
    if method == crate::skills::wire::RESOURCES_DIRECTORY_READ_METHOD
        && settings.and_then(|value| value.get("directoryRead"))
            != Some(&serde_json::Value::Bool(true))
    {
        return Err(BitrouterError::NotFound(format!(
            "mcp '{server}': '{method}' requires this connection to declare directoryRead=true",
        )));
    }
    Ok(())
}

/// Inspect a transport error for an upstream auth challenge (rmcp
/// classifies these as typed variants). Returns a status-bearing
/// [`BitrouterError::UpstreamAuth`] for `401`/`403` so the cloud can drive
/// token refresh / OAuth step-up; `None` for any other transport error
/// (the caller then falls back to the generic 502 `upstream(...)`).
fn classify_transport_auth_error(
    dte: &rmcp::transport::DynamicTransportError,
) -> Option<BitrouterError> {
    use rmcp::transport::streamable_http_client::StreamableHttpError;
    // rmcp and the SDK intentionally share reqwest 0.13, so the concrete
    // transport error can be downcast through the SDK's direct dependency.
    let err = dte
        .error
        .downcast_ref::<StreamableHttpError<reqwest::Error>>()?;
    match err {
        StreamableHttpError::AuthRequired(e) => Some(BitrouterError::UpstreamAuth {
            status: 401,
            www_authenticate: Some(e.www_authenticate_header.clone()),
            required_scope: None,
        }),
        StreamableHttpError::InsufficientScope(e) => Some(BitrouterError::UpstreamAuth {
            status: 403,
            www_authenticate: Some(e.www_authenticate_header.clone()),
            required_scope: e.required_scope.clone(),
        }),
        _ => None,
    }
}

/// Map a `ServiceError` from a live MCP call to a `BitrouterError`.
///
/// Invalid params remains a downstream bad request: SEP-2640 requires that
/// exact code for an unknown skill/resource, including when the lookup crossed
/// this gateway. Transport auth challenges retain their typed form; other
/// upstream failures become a generic 502.
fn map_service_error(
    server: &str,
    method: &str,
    err: rmcp::service::ServiceError,
) -> BitrouterError {
    if let rmcp::service::ServiceError::McpError(mcp) = &err
        && mcp.code == ErrorCode::INVALID_PARAMS
    {
        return BitrouterError::bad_request(format!("mcp '{server}' {method}: {}", mcp.message));
    }
    if let rmcp::service::ServiceError::TransportSend(dte) = &err
        && let Some(auth) = classify_transport_auth_error(dte)
    {
        return auth;
    }
    upstream(server, format!("{method}: {err}"))
}

/// Map a connect/initialize failure to a `BitrouterError`, preferring a typed
/// `UpstreamAuth` when the underlying transport error is an auth challenge,
/// else the generic 502.
fn map_initialize_error(server: &str, err: rmcp::service::ClientInitializeError) -> BitrouterError {
    if let rmcp::service::ClientInitializeError::TransportError { error, .. } = &err
        && let Some(auth) = classify_transport_auth_error(error)
    {
        return auth;
    }
    upstream(server, format!("connect: {err}"))
}

#[async_trait]
impl Executor for RmcpExecutor {
    async fn execute(&self, target: &McpTarget, request: &McpRequest) -> Result<McpResponse> {
        let (server_name, transport) = direct_target(target)?;
        let conn = self.connection_for(server_name, transport).await?;
        let peer = conn.service.peer().clone();
        let result = dispatch(&peer, server_name, request).await?;
        Ok(McpResponse { result })
    }

    async fn execute_streaming(
        &self,
        target: &McpTarget,
        request: &McpRequest,
    ) -> Result<BoxStream<'static, Result<McpStreamPart>>> {
        // Streaming is only meaningful for `tools/call`: every other dispatched
        // method is a one-shot list/read with no upstream notifications, so
        // the default impl (wrap `execute` as a single `Final`) covers them.
        if request.method != "tools/call" {
            let response = self.execute(target, request).await?;
            return Ok(stream::once(async move { Ok(McpStreamPart::Final(response)) }).boxed());
        }
        let (server_name, transport) = direct_target(target)?;
        let call_params: CallToolRequestParams = serde_json::from_value(request.params.clone())
            .map_err(|error| bad_params(server_name, "tools/call", error))?;
        let conn = self.connection_for(server_name, transport).await?;
        Ok(stream_tools_call(conn, server_name.to_string(), call_params).boxed())
    }
}

fn direct_target(target: &McpTarget) -> Result<(&str, &McpTransport)> {
    match target {
        McpTarget::Direct {
            server_name,
            transport,
        } => Ok((server_name.as_str(), transport)),
        McpTarget::Aggregate { .. } => Err(BitrouterError::internal(
            "RmcpExecutor cannot handle Aggregate targets directly — wrap it in an \
             AggregatingExecutor",
        )),
    }
}

/// Drive `tools/call` with a parallel progress-notification stream.
///
/// rmcp's `Peer::call_tool` shorthand goes through `send_request`, which
/// **unconditionally overwrites** `_meta.progressToken` with the service's own
/// provider value (see `service.rs::send_request_with_option`). That means
/// any token we inject at the params layer is silently clobbered before the
/// request hits the wire. We use `send_cancellable_request` instead so the
/// returned `RequestHandle` tells us the token rmcp actually chose, then
/// subscribe to it on the [`ProgressDispatcher`] before awaiting the response.
/// Parameter validation and connection setup happen before this stream is
/// returned; the JSON-RPC call itself starts on first poll so dropping an
/// unconsumed downstream response never leaves a detached upstream call.
fn stream_tools_call(
    conn: PooledConnection,
    server_name: String,
    call_params: CallToolRequestParams,
) -> impl futures::Stream<Item = Result<McpStreamPart>> + Send + 'static {
    async_stream::stream! {
        let call_request = ClientRequest::CallToolRequest(CallToolRequest::new(call_params));
        let peer = conn.service.peer().clone();
        let handle = match peer
            .send_cancellable_request(call_request, PeerRequestOptions::no_options())
            .await
        {
            Ok(handle) => handle,
            Err(error) => {
                yield Err(map_service_error(&server_name, "tools/call", error));
                return;
            }
        };
        let mut subscriber = Some(conn.progress.subscribe(handle.progress_token.clone()).await);
        let server = server_name.clone();
        let call_fut = async move {
            handle
                .await_response()
                .await
                .map_err(|error| map_service_error(&server, "tools/call", error))
        };
        tokio::pin!(call_fut);

        loop {
            // The progress arm awaits `pending()` once the subscriber has
            // closed — that future is `Poll::Pending` forever, so the `biased`
            // select stops hot-polling this branch and waits cleanly for
            // `call_fut` to resolve. (A bare `subscriber.next().await` would
            // resolve to `None` instantly each tick and burn CPU.)
            let next_notif = async {
                match subscriber.as_mut() {
                    Some(s) => s.next().await,
                    None => std::future::pending::<Option<_>>().await,
                }
            };
            tokio::select! {
                biased;
                notif = next_notif => {
                    match notif {
                        Some(n) => {
                            let params = serde_json::to_value(&n).unwrap_or(serde_json::Value::Null);
                            yield Ok(McpStreamPart::Notification {
                                method: "notifications/progress".to_string(),
                                params,
                            });
                        }
                        None => {
                            // Subscriber closed before the call returned —
                            // drop it so subsequent iterations sit on
                            // `pending()` instead of re-polling a closed stream.
                            subscriber = None;
                        }
                    }
                }
                call_result = &mut call_fut => {
                    match call_result.and_then(|r| map_call_tool_result(&server_name, r)) {
                        Ok(value) => {
                            yield Ok(McpStreamPart::Final(McpResponse {
                                result: value,
                            }));
                        }
                        Err(e) => yield Err(e),
                    }
                    return;
                }
            }
        }
    }
}

/// Map a `tools/call` response into the final result JSON, or a typed error.
///
/// Shared by the streaming and non-streaming paths so they agree exactly — at
/// MCP `2026-07-28` a server may answer `tools/call` with something other than
/// a `CallToolResult`, and the two paths would otherwise diverge (rmcp's
/// high-level `call_tool` silently drives MRTR rounds, while the raw
/// `send_cancellable_request` the streaming path needs for its progress token
/// does not).
///
/// Neither non-final shape is one this gateway can carry:
///
/// - **MRTR `input_required` (SEP-2322)** asks the client to fulfil
///   `sampling/createMessage`, `elicitation/create`, or `roots/list` and retry.
///   Those are precisely the three server→client requests
///   [`BitrouterMcpClient`] rejects with `-32601`, for the same reason: the
///   inbound client connected statelessly, with no channel back. Driving the
///   rounds would only produce a rejection per input request and then fail, so
///   we say so directly instead.
/// - **Tasks `resultType: "task"` (SEP-2663)** hands back a task id to poll.
///   Polling is a lifecycle this executor does not implement yet — see
///   `specs/behavior/gateway/README.md` — so we surface the task id rather
///   than stranding the caller on an opaque failure.
///
/// Both follow the module's existing stance on server→client relaying: an
/// explicit, diagnosable rejection beats a silent default.
fn map_call_tool_result(server: &str, result: ServerResult) -> Result<serde_json::Value> {
    match result {
        ServerResult::CallToolResult(result) => serde_json::to_value(&result)
            .map_err(|e| BitrouterError::internal(format!("mcp '{server}' tools/call: {e}"))),
        ServerResult::InputRequiredResult(_) => Err(upstream(
            server,
            "tools/call returned an MRTR 'input_required' result (SEP-2322). The bitrouter \
             gateway cannot fulfil server→client requests — the inbound client connected \
             statelessly — so the round cannot be completed. Configure a direct MCP client \
             connection if you need multi-round-trip tools.",
        )),
        ServerResult::CreateTaskResult(result) => Err(upstream(
            server,
            format!(
                "tools/call was materialized as task '{}' (SEP-2663 Tasks extension). The \
                 bitrouter gateway does not poll tasks; the call was not completed.",
                result.task.task_id
            ),
        )),
        other => Err(upstream(
            server,
            format!("tools/call: unexpected server result {other:?}"),
        )),
    }
}

/// Fold one page's cache policy into the aggregate policy for a paginated
/// result. The aggregate can never be shared or kept fresh more broadly than
/// any page it contains.
fn merge_paginated_cache_hints(
    ttl_ms: &mut Option<u64>,
    cache_scope: &mut Option<rmcp::model::CacheScope>,
    page_ttl_ms: Option<u64>,
    page_cache_scope: Option<rmcp::model::CacheScope>,
) {
    if let Some(page_ttl_ms) = page_ttl_ms {
        *ttl_ms = Some(match *ttl_ms {
            Some(current) => current.min(page_ttl_ms),
            None => page_ttl_ms,
        });
    }
    // `CacheScope` is non-exhaustive. Keep private dominant, let public fill
    // only an absent policy, and preserve any future non-public page scope as
    // restrictive instead of silently treating it as public or ignoring it.
    if !matches!(*cache_scope, Some(rmcp::model::CacheScope::Private)) {
        match page_cache_scope {
            None => {}
            Some(rmcp::model::CacheScope::Private) => {
                *cache_scope = Some(rmcp::model::CacheScope::Private);
            }
            Some(rmcp::model::CacheScope::Public) if cache_scope.is_none() => {
                *cache_scope = Some(rmcp::model::CacheScope::Public);
            }
            Some(rmcp::model::CacheScope::Public) => {}
            Some(restrictive) => *cache_scope = Some(restrictive),
        }
    }
}

/// Normalize one typed page before it participates in a merged result.
/// Missing hints are unknown, not permission to inherit a reusable policy from
/// another page.
fn normalize_paginated_cache_hints(
    ttl_ms: &mut Option<u64>,
    cache_scope: &mut Option<rmcp::model::CacheScope>,
) {
    if ttl_ms.is_none() {
        *ttl_ms = Some(0);
    }
    if !matches!(
        cache_scope.as_ref(),
        Some(rmcp::model::CacheScope::Public | rmcp::model::CacheScope::Private)
    ) {
        *cache_scope = Some(rmcp::model::CacheScope::Private);
    }
}

fn take_custom_list_cursor(
    result: &mut serde_json::Value,
) -> std::result::Result<Option<String>, String> {
    let object = result
        .as_object_mut()
        .ok_or_else(|| "skills/list result is not an object".to_string())?;
    match object.remove("nextCursor") {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::String(cursor)) => Ok(Some(cursor)),
        Some(_) => Err("skills/list nextCursor is not a string".to_string()),
    }
}

/// Fill the synchronous Skills result envelope that SEP-2640 requires.
///
/// Older or partially implemented upstreams can omit the draft cache hints.
/// The gateway may still relay their payload, but it must not invent reusable
/// freshness or cross-caller visibility: absent/unknown hints normalize to
/// `ttlMs: 0` and `cacheScope: "private"`.
fn normalize_cacheable_result_envelope(
    result: &mut serde_json::Value,
    method: &str,
) -> std::result::Result<(), String> {
    let object = result
        .as_object_mut()
        .ok_or_else(|| format!("{method} result is not an object"))?;
    match object.get("resultType") {
        None => {
            object.insert("resultType".to_string(), "complete".into());
        }
        Some(serde_json::Value::String(kind)) if kind == "complete" => {}
        Some(_) => return Err(format!("{method} resultType is not 'complete'")),
    }
    match object.get("ttlMs") {
        None => {
            object.insert("ttlMs".to_string(), 0.into());
        }
        Some(value) if value.as_u64().is_some() => {}
        Some(_) => return Err(format!("{method} ttlMs is not an unsigned integer")),
    }
    let scope = object.get("cacheScope").and_then(|value| value.as_str());
    if scope != Some("public") {
        object.insert("cacheScope".to_string(), "private".into());
    }
    Ok(())
}

fn merge_custom_skills_page(
    aggregate: &mut serde_json::Value,
    mut page: serde_json::Value,
) -> std::result::Result<(), String> {
    let page_object = page
        .as_object_mut()
        .ok_or_else(|| "skills/list page is not an object".to_string())?;
    let mut page_skills = page_object
        .remove("skills")
        .and_then(|value| value.as_array().cloned())
        .ok_or_else(|| "skills/list page has no array 'skills'".to_string())?;
    let page_ttl = match page_object.get("ttlMs") {
        None => None,
        Some(value) => Some(
            value
                .as_u64()
                .ok_or_else(|| "skills/list ttlMs is not an unsigned integer".to_string())?,
        ),
    };
    let page_scope = match page_object.get("cacheScope") {
        None => None,
        Some(value) => Some(
            value
                .as_str()
                .ok_or_else(|| "skills/list cacheScope is not a string".to_string())?
                .to_string(),
        ),
    };

    let aggregate_object = aggregate
        .as_object_mut()
        .ok_or_else(|| "skills/list result is not an object".to_string())?;
    aggregate_object
        .get_mut("skills")
        .and_then(|value| value.as_array_mut())
        .ok_or_else(|| "skills/list result has no array 'skills'".to_string())?
        .append(&mut page_skills);

    if let Some(page_ttl) = page_ttl {
        let ttl = aggregate_object
            .get("ttlMs")
            .map(|value| {
                value
                    .as_u64()
                    .ok_or_else(|| "skills/list ttlMs is not an unsigned integer".to_string())
            })
            .transpose()?
            .map_or(page_ttl, |current| current.min(page_ttl));
        aggregate_object.insert("ttlMs".to_string(), ttl.into());
    }
    if let Some(page_scope) = page_scope {
        let current_scope = aggregate_object
            .get("cacheScope")
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| "skills/list cacheScope is not a string".to_string())
            })
            .transpose()?;
        let replace = match current_scope {
            None => true,
            Some("private") => false,
            Some(_) => page_scope != "public",
        };
        if replace {
            aggregate_object.insert("cacheScope".to_string(), page_scope.into());
        }
    }
    Ok(())
}

async fn send_custom_request(
    peer: &Peer<RoleClient>,
    server: &str,
    method: &str,
    params: Option<serde_json::Value>,
) -> Result<serde_json::Value> {
    let result = peer
        .send_request(ClientRequest::CustomRequest(CustomRequest::new(
            method, params,
        )))
        .await
        .map_err(|e| map_service_error(server, method, e))?;
    extension_result_value(method, result).map_err(|message| upstream(server, message))
}

/// Recover the JSON of a relayed extension reply.
///
/// rmcp decodes every reply into its untagged result union, which tries the
/// typed shapes before `CustomResult`. A reply that fits rmcp's Skills or
/// Resources model therefore arrives typed, and members rmcp does not model
/// are already gone. A reply that does not fit arrives verbatim as
/// `CustomResult`, so our own validation still reports what is wrong with it.
fn extension_result_value(
    method: &str,
    result: ServerResult,
) -> std::result::Result<serde_json::Value, String> {
    use crate::skills::wire::{
        RESOURCES_DIRECTORY_READ_METHOD, SKILLS_GET_METHOD, SKILLS_LIST_METHOD,
    };
    match result {
        ServerResult::CustomResult(value) => return Ok(value.0),
        ServerResult::ListSkillsResult(value) if method == SKILLS_LIST_METHOD => {
            serde_json::to_value(value)
        }
        ServerResult::GetSkillResult(value) if method == SKILLS_GET_METHOD => {
            serde_json::to_value(value)
        }
        ServerResult::ListResourcesResult(value) if method == RESOURCES_DIRECTORY_READ_METHOD => {
            serde_json::to_value(value)
        }
        other => return Err(format!("{method}: unexpected server result {other:?}")),
    }
    .map_err(|error| format!("{method}: serialise result: {error}"))
}

fn validate_skills_metadata(server: &str, result: &serde_json::Value, method: &str) -> Result<()> {
    let validate = |entry: &serde_json::Value| -> Result<()> {
        let entry: crate::skills::wire::SkillEntry = serde_json::from_value(entry.clone())
            .map_err(|error| upstream(server, format!("{method}: invalid entry: {error}")))?;
        entry
            .validate_metadata()
            .map_err(|error| upstream(server, format!("{method}: {error}")))
    };
    if method == crate::skills::wire::SKILLS_LIST_METHOD {
        let entries = result
            .get("skills")
            .and_then(|value| value.as_array())
            .ok_or_else(|| upstream(server, "skills/list result has no skills array"))?;
        for entry in entries {
            validate(entry)?;
        }
    } else {
        validate(
            result
                .get("skill")
                .ok_or_else(|| upstream(server, "skills/get result has no skill entry"))?,
        )?;
    }
    Ok(())
}

async fn dispatch(
    peer: &Peer<RoleClient>,
    server: &str,
    request: &McpRequest,
) -> Result<serde_json::Value> {
    let method = request.method.as_str();

    /// Aggregate every page of a paginated list method while **preserving the
    /// rest of the result envelope**.
    ///
    /// rmcp's `list_all_*` helpers return only the item `Vec`, which meant we
    /// used to rebuild the response as a bare `{"tools": [...]}` — silently
    /// dropping the SEP-2549 `ttlMs` / `cacheScope` hints that `2026-07-28`
    /// *requires* on exactly these methods, along with `resultType` and
    /// `_meta`. `CachingExecutor` reads those hints, so the gateway was
    /// discarding the upstream's cache policy before anything could honour it.
    ///
    /// The pages compose into one logical result, so their cache policies are
    /// merged conservatively: private scope wins and the shortest TTL governs
    /// the whole aggregate. `next_cursor` is cleared because the aggregate has
    /// no further pages.
    macro_rules! list_all_preserving {
        ($call:ident, $items:ident) => {{
            let mut result = peer
                .$call(None)
                .await
                .map_err(|e| map_service_error(server, method, e))?;
            normalize_paginated_cache_hints(&mut result.ttl_ms, &mut result.cache_scope);
            let mut policy_at = Instant::now();
            let mut cursor = result.next_cursor.take();
            while let Some(next) = cursor {
                let mut page = peer
                    .$call(Some(
                        rmcp::model::PaginatedRequestParams::default().with_cursor(Some(next)),
                    ))
                    .await
                    .map_err(|e| map_service_error(server, method, e))?;
                let received_at = Instant::now();
                super::age_optional_ttl_ms(
                    &mut result.ttl_ms,
                    received_at.duration_since(policy_at),
                );
                normalize_paginated_cache_hints(&mut page.ttl_ms, &mut page.cache_scope);
                merge_paginated_cache_hints(
                    &mut result.ttl_ms,
                    &mut result.cache_scope,
                    page.ttl_ms,
                    page.cache_scope,
                );
                result.$items.append(&mut page.$items);
                cursor = page.next_cursor;
                policy_at = received_at;
            }
            super::age_optional_ttl_ms(&mut result.ttl_ms, policy_at.elapsed());
            let serialize_at = Instant::now();
            let mut value = serde_json::to_value(&result).map_err(|e| {
                BitrouterError::internal(format!("mcp '{server}' {method} serialise: {e}"))
            })?;
            normalize_cacheable_result_envelope(&mut value, method)
                .map_err(|e| upstream(server, e))?;
            super::age_cacheable_result(&mut value, serialize_at.elapsed());
            Ok(value)
        }};
    }

    match method {
        "tools/list" => list_all_preserving!(list_tools, tools),
        "tools/call" => {
            let params: CallToolRequestParams = serde_json::from_value(request.params.clone())
                .map_err(|e| bad_params(server, method, e))?;
            // Deliberately *not* rmcp's high-level `call_tool`: that drives
            // MRTR rounds through the local handler (which rejects every one)
            // and reports a bare `UnexpectedResponse` for tasks. Sending the
            // request directly lets `map_call_tool_result` give both this path
            // and the streaming path the same explanation.
            let result = peer
                .send_request(ClientRequest::CallToolRequest(CallToolRequest::new(params)))
                .await
                .map_err(|e| map_service_error(server, method, e))?;
            map_call_tool_result(server, result)
        }
        "resources/list" => list_all_preserving!(list_resources, resources),
        "resources/read" => {
            let params: ReadResourceRequestParams = serde_json::from_value(request.params.clone())
                .map_err(|e| bad_params(server, method, e))?;
            let result = peer
                .read_resource(params)
                .await
                .map_err(|e| map_service_error(server, method, e))?;
            let mut value = serde_json::to_value(&result).map_err(|e| {
                BitrouterError::internal(format!("mcp '{server}' resources/read serialise: {e}"))
            })?;
            normalize_cacheable_result_envelope(&mut value, method)
                .map_err(|e| upstream(server, e))?;
            Ok(value)
        }
        "resources/templates/list" => {
            list_all_preserving!(list_resource_templates, resource_templates)
        }
        "prompts/list" => list_all_preserving!(list_prompts, prompts),
        "prompts/get" => {
            let params: GetPromptRequestParams = serde_json::from_value(request.params.clone())
                .map_err(|e| bad_params(server, method, e))?;
            let result = peer
                .get_prompt(params)
                .await
                .map_err(|e| map_service_error(server, method, e))?;
            serde_json::to_value(&result).map_err(|e| {
                BitrouterError::internal(format!("mcp '{server}' prompts/get serialise: {e}"))
            })
        }
        // Extension methods on the relay allowlist go out as `CustomRequest`,
        // rmcp's catch-all that carries `method` and `params` verbatim. rmcp
        // picks the reply's type from its shape; `extension_result_value`
        // turns whichever one it chose back into JSON.
        relayed if RELAYED_EXTENSION_METHODS.contains(&relayed) => {
            require_skills_capability(peer, server, relayed)?;
            let params = match &request.params {
                serde_json::Value::Null => None,
                params => Some(params.clone()),
            };
            let mut result = send_custom_request(peer, server, relayed, params).await?;
            if relayed == crate::skills::wire::SKILLS_LIST_METHOD {
                normalize_cacheable_result_envelope(&mut result, relayed)
                    .map_err(|e| upstream(server, e))?;
                validate_skills_metadata(server, &result, relayed)?;
                let mut policy_at = Instant::now();
                let mut cursor = take_custom_list_cursor(&mut result)
                    .map_err(|e| upstream(server, format!("{method}: {e}")))?;
                let mut seen = std::collections::BTreeSet::new();
                while let Some(next) = cursor {
                    if !seen.insert(next.clone()) {
                        return Err(upstream(
                            server,
                            format!("{method}: upstream repeated pagination cursor '{next}'"),
                        ));
                    }
                    let mut page_params = match &request.params {
                        serde_json::Value::Null => serde_json::Map::new(),
                        serde_json::Value::Object(params) => params.clone(),
                        _ => {
                            return Err(upstream(
                                server,
                                format!("{method}: paginated request params are not an object"),
                            ));
                        }
                    };
                    page_params.insert("cursor".to_string(), next.into());
                    let mut page =
                        send_custom_request(peer, server, relayed, Some(page_params.into()))
                            .await?;
                    normalize_cacheable_result_envelope(&mut page, relayed)
                        .map_err(|e| upstream(server, e))?;
                    validate_skills_metadata(server, &page, relayed)?;
                    let received_at = Instant::now();
                    super::age_cacheable_result(&mut result, received_at.duration_since(policy_at));
                    cursor = take_custom_list_cursor(&mut page)
                        .map_err(|e| upstream(server, format!("{method}: {e}")))?;
                    merge_custom_skills_page(&mut result, page)
                        .map_err(|e| upstream(server, format!("{method}: {e}")))?;
                    policy_at = received_at;
                }
                super::age_cacheable_result(&mut result, policy_at.elapsed());
            } else if relayed == crate::skills::wire::SKILLS_GET_METHOD {
                normalize_cacheable_result_envelope(&mut result, relayed)
                    .map_err(|e| upstream(server, e))?;
                validate_skills_metadata(server, &result, relayed)?;
                if request.params.get("uri")
                    != result.get("skill").and_then(|entry| entry.get("uri"))
                {
                    return Err(upstream(
                        server,
                        "skills/get returned a different skill URI",
                    ));
                }
            }
            Ok(result)
        }
        // Anything else is not relayed: surface it as a JSON-RPC "Method not
        // found" rather than forwarding it blind.
        other => Err(BitrouterError::NotFound(format!(
            "mcp '{server}': method '{other}' not supported by v1.0 RmcpExecutor"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::caller::CallerContext;
    use std::collections::HashMap;

    fn req(server: &str, method: &str) -> McpRequest {
        McpRequest::direct(
            server,
            method,
            serde_json::json!({}),
            CallerContext::new("k", "u"),
        )
    }

    #[test]
    fn executor_constructs_with_empty_pool() {
        let _ = RmcpExecutor::new();
    }

    fn relay_decoded(
        method: &str,
        payload: &serde_json::Value,
    ) -> std::result::Result<serde_json::Value, String> {
        let decoded: ServerResult =
            serde_json::from_value(payload.clone()).map_err(|error| error.to_string())?;
        extension_result_value(method, decoded)
    }

    fn sdk_shaped_skill() -> serde_json::Value {
        serde_json::json!({
            "uri": "skill://git-workflow/SKILL.md",
            "frontmatter": {
                "name": "git-workflow",
                "description": "d",
                "metadata": { "custom": "kept" },
                "allowed-tools": "shell",
                "futureField": { "nested": [1, 2] }
            },
            "resources": [{
                "uri": "skill://git-workflow/SKILL.md",
                "digest": format!("sha256:{}", "a".repeat(64)),
                "size": 12
            }],
            "_meta": { "vendor/flag": true }
        })
    }

    /// `ServerResult` is an *untagged* union, so which variant a Skills reply
    /// lands in depends on rmcp's variant order and types. Whatever it picks,
    /// every member the Skills extension defines must survive, including
    /// unmodelled frontmatter and `_meta`.
    #[test]
    fn skills_replies_keep_specified_members_through_the_sdk() -> std::result::Result<(), String> {
        let list = serde_json::json!({
            "resultType": "complete",
            "skills": [sdk_shaped_skill()],
            "nextCursor": "page-2",
            "ttlMs": 600,
            "cacheScope": "public",
            "_meta": { "vendor/page": 1 }
        });
        assert_eq!(relay_decoded("skills/list", &list)?, list);

        let get = serde_json::json!({
            "resultType": "complete",
            "skill": sdk_shaped_skill(),
            "ttlMs": 600,
            "cacheScope": "public"
        });
        assert_eq!(relay_decoded("skills/get", &get)?, get);
        Ok(())
    }

    /// Entry members outside the extension are dropped by rmcp's typed decode.
    /// This pins the documented loss: if an upgrade starts keeping them, the
    /// gateway specification has to change with it.
    #[test]
    fn skills_replies_drop_unspecified_entry_members() -> std::result::Result<(), String> {
        let mut skill = sdk_shaped_skill();
        skill["unspecified"] = true.into();
        let reply = relay_decoded(
            "skills/get",
            &serde_json::json!({ "skill": skill, "ttlMs": 0, "cacheScope": "private" }),
        )?;
        assert_eq!(reply["skill"], sdk_shaped_skill());
        Ok(())
    }

    /// An entry rmcp cannot model must reach our validation unchanged instead
    /// of being refused as an unexpected result.
    #[test]
    fn malformed_skills_replies_reach_gateway_validation() -> std::result::Result<(), String> {
        let list = serde_json::json!({
            "skills": [{
                "uri": "skill://pdf/SKILL.md",
                "frontmatter": { "name": "pdf", "description": "d" }
            }]
        });
        assert_eq!(relay_decoded("skills/list", &list)?, list);
        assert!(validate_skills_metadata("srv", &list, "skills/list").is_err());
        Ok(())
    }

    #[test]
    fn a_typed_reply_for_another_method_is_refused() {
        let payload = serde_json::json!({
            "skill": sdk_shaped_skill(), "ttlMs": 0, "cacheScope": "private"
        });
        assert!(relay_decoded("skills/list", &payload).is_err());
    }

    #[test]
    fn skills_pages_merge_entries_and_cache_hints_conservatively() {
        let mut aggregate = serde_json::json!({
            "skills": [{"uri": "skill://a/SKILL.md"}],
            "ttlMs": 600,
            "cacheScope": "public",
            "nextCursor": "page-2"
        });
        let cursor = take_custom_list_cursor(&mut aggregate).expect("valid cursor");
        assert_eq!(cursor.as_deref(), Some("page-2"));
        let mut page = serde_json::json!({
            "skills": [{"uri": "skill://b/SKILL.md"}],
            "ttlMs": 100,
            "cacheScope": "private"
        });
        let next = take_custom_list_cursor(&mut page).expect("last page");
        assert!(next.is_none());

        merge_custom_skills_page(&mut aggregate, page).expect("merge page");

        assert_eq!(aggregate["skills"].as_array().expect("skills").len(), 2);
        assert_eq!(aggregate["ttlMs"], 100);
        assert_eq!(aggregate["cacheScope"], "private");
        assert!(aggregate.get("nextCursor").is_none());
    }

    #[test]
    fn typed_pages_with_missing_hints_fail_closed_in_either_order() {
        let mut first_ttl = Some(600);
        let mut first_scope = Some(rmcp::model::CacheScope::Public);
        let mut missing_ttl = None;
        let mut missing_scope = None;
        normalize_paginated_cache_hints(&mut missing_ttl, &mut missing_scope);
        merge_paginated_cache_hints(&mut first_ttl, &mut first_scope, missing_ttl, missing_scope);
        assert_eq!(first_ttl, Some(0));
        assert!(matches!(
            first_scope,
            Some(rmcp::model::CacheScope::Private)
        ));

        let mut first_ttl = None;
        let mut first_scope = None;
        normalize_paginated_cache_hints(&mut first_ttl, &mut first_scope);
        merge_paginated_cache_hints(
            &mut first_ttl,
            &mut first_scope,
            Some(600),
            Some(rmcp::model::CacheScope::Public),
        );
        assert_eq!(first_ttl, Some(0));
        assert!(matches!(
            first_scope,
            Some(rmcp::model::CacheScope::Private)
        ));
    }

    /// The relay is an allowlist. A method outside it must still be rejected
    /// rather than tunnelled to the upstream.
    #[test]
    fn relay_allowlist_covers_only_the_skills_extension() {
        assert_eq!(
            RELAYED_EXTENSION_METHODS,
            ["skills/list", "skills/get", "resources/directory/read"]
        );
        for denied in ["logging/setLevel", "completion/complete", "anything/else"] {
            assert!(!RELAYED_EXTENSION_METHODS.contains(&denied), "{denied}");
        }
    }

    fn client_for(exec: &RmcpExecutor) -> BitrouterMcpClient {
        BitrouterMcpClient {
            server_name: "srv".into(),
            progress: Arc::new(ProgressDispatcher::new()),
            invalidation: exec.invalidation_tx.clone(),
            protocol_version: exec.protocol_version.clone(),
        }
    }

    /// The default must stay on the `initialize` handshake, which rmcp's own
    /// `LATEST` no longer is: opting an upstream into `2026-07-28` lets it
    /// answer `tools/call` with shapes this gateway can only turn into errors,
    /// so it has to be a choice someone makes.
    #[test]
    fn upstream_startup_uses_initialize_by_default() {
        let exec = RmcpExecutor::new();
        assert_eq!(
            client_for(&exec).get_info().protocol_version,
            ProtocolVersion::LATEST_WITH_INITIALIZE,
        );
    }

    #[test]
    fn configured_protocol_version_is_carried_into_client_info() {
        let exec = RmcpExecutor::new().with_protocol_version(ProtocolVersion::V_2026_07_28);
        assert_eq!(
            client_for(&exec).get_info().protocol_version,
            ProtocolVersion::V_2026_07_28,
        );
    }

    #[test]
    fn modern_protocol_uses_rmcp_auto_lifecycle() {
        assert!(matches!(
            lifecycle_for(&ProtocolVersion::V_2026_07_28),
            Some(ClientLifecycleMode::Auto { .. })
        ));
        assert!(lifecycle_for(&ProtocolVersion::LATEST_WITH_INITIALIZE).is_none());
    }

    /// Build a `ServerResult` from JSON. The rmcp result types are
    /// `#[non_exhaustive]` with custom `resultType`-discriminating
    /// deserializers, so going through the wire shape is both the only
    /// cross-crate route and a faithful match for what a real upstream sends.
    fn server_result(json: serde_json::Value) -> ServerResult {
        serde_json::from_value(json).expect("valid ServerResult")
    }

    #[test]
    fn tools_call_maps_a_complete_result_to_its_json() {
        let result = server_result(serde_json::json!({
            "resultType": "complete",
            "content": [{ "type": "text", "text": "hi" }],
        }));
        let value = map_call_tool_result("srv", result).expect("complete result maps to json");
        assert_eq!(value["content"][0]["text"], "hi");
    }

    /// MRTR asks us to fulfil a server→client request and retry. This gateway
    /// rejects all three such requests by design, so the round can never
    /// complete — the caller deserves that explanation, not a bare
    /// "unexpected server result".
    #[test]
    fn tools_call_maps_mrtr_input_required_to_an_explained_error() {
        let result = server_result(serde_json::json!({
            "resultType": "input_required",
            "inputRequests": {
                "confirm": {
                    "method": "elicitation/create",
                    // `properties` is required on an elicitation schema —
                    // omit it and the whole result silently degrades to
                    // `CustomResult` via the untagged union.
                    "params": {
                        "message": "ok?",
                        "requestedSchema": { "type": "object", "properties": {} }
                    }
                }
            },
            "requestState": "opaque",
        }));
        let err = map_call_tool_result("srv", result).expect_err("input_required is an error");
        let msg = err.to_string();
        // Assert on text unique to the MRTR arm — the catch-all would also
        // mention "input_required" via the result's `Debug`, so a looser
        // assertion would pass even if the variant fell through.
        assert!(msg.contains("SEP-2322"), "{msg}");
        assert!(
            msg.contains("cannot fulfil server→client requests"),
            "{msg}"
        );
        assert!(msg.contains("srv"), "{msg}");
    }

    /// SEP-2663: the task id is the one thing that makes the failure
    /// actionable, so it must survive into the error.
    #[test]
    fn tools_call_maps_a_task_result_to_an_error_naming_the_task() {
        let result = server_result(serde_json::json!({
            "resultType": "task",
            "taskId": "task-42",
            "status": "working",
            "createdAt": "2026-07-28T00:00:00Z",
            "lastUpdatedAt": "2026-07-28T00:00:00Z",
            "ttlMs": 60000,
        }));
        let err = map_call_tool_result("srv", result).expect_err("task is an error");
        let msg = err.to_string();
        // As above: "task-42" alone would also appear in the catch-all's
        // `Debug` output, so pin text only the Tasks arm produces.
        assert!(msg.contains("SEP-2663"), "{msg}");
        assert!(msg.contains("materialized as task 'task-42'"), "{msg}");
        assert!(msg.contains("srv"), "{msg}");
    }

    #[tokio::test]
    async fn streaming_tools_call_validates_params_before_connecting() {
        let exec = RmcpExecutor::new();
        let target = McpTarget::Direct {
            server_name: "ghost".into(),
            transport: McpTransport::Stdio {
                command: "/bin/false".into(),
                args: vec![],
                env: HashMap::new(),
            },
        };
        let request = McpRequest::direct(
            "ghost",
            "tools/call",
            serde_json::json!({"arguments": {}}),
            CallerContext::new("k", "u"),
        );

        let result = exec.execute_streaming(&target, &request).await;
        assert!(matches!(result, Err(BitrouterError::BadRequest { .. })));
    }

    /// `/bin/false` exits immediately with status 1 — rmcp's `serve()` sees
    /// EOF before the `initialize` handshake completes and surfaces a
    /// transport error. We assert the executor maps that to a 502 Upstream,
    /// not a panic or a 500.
    #[tokio::test]
    async fn stdio_connect_failure_surfaces_as_502_upstream() {
        let exec = RmcpExecutor::new();
        let target = McpTarget::Direct {
            server_name: "ghost".into(),
            transport: McpTransport::Stdio {
                command: "/bin/false".into(),
                args: vec![],
                env: HashMap::new(),
            },
        };
        let err = exec
            .execute(&target, &req("ghost", "tools/list"))
            .await
            .unwrap_err();
        assert_eq!(err.status(), 502, "unexpected error: {err}");
        assert!(
            err.to_string().contains("mcp 'ghost'"),
            "error should be server-tagged: {err}"
        );
    }

    /// Stdio with a command that does not exist — the spawn itself fails.
    /// Same 502 mapping.
    #[tokio::test]
    async fn stdio_spawn_failure_surfaces_as_502_upstream() {
        let exec = RmcpExecutor::new();
        let target = McpTarget::Direct {
            server_name: "ghost".into(),
            transport: McpTransport::Stdio {
                command: "/definitely/does/not/exist/bitrouter-mcp-test".into(),
                args: vec![],
                env: HashMap::new(),
            },
        };
        let err = exec
            .execute(&target, &req("ghost", "tools/list"))
            .await
            .unwrap_err();
        assert_eq!(err.status(), 502, "unexpected error: {err}");
    }

    /// Configured headers can carry credentials, so a redirect may move a
    /// request within its own origin but never to another one.
    #[tokio::test]
    async fn redirects_keep_configured_headers_within_the_origin()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use serde_json::{Value, json};
        use wiremock::matchers::{header, path};
        use wiremock::{Mock, MockServer, Request, ResponseTemplate};

        let upstream = MockServer::start().await;
        let elsewhere = MockServer::start().await;
        Mock::given(path("/mcp"))
            .and(header("x-fixture", "configured"))
            .respond_with(|request: &Request| {
                let Ok(body) = serde_json::from_slice::<Value>(&request.body) else {
                    return ResponseTemplate::new(405);
                };
                let Some(id) = body.get("id") else {
                    return ResponseTemplate::new(202);
                };
                let result = match body["method"].as_str() {
                    Some("initialize") => json!({
                        "protocolVersion": "2025-11-25",
                        "capabilities": { "tools": {} },
                        "serverInfo": { "name": "fixture", "version": "1" }
                    }),
                    _ => json!({ "tools": [] }),
                };
                ResponseTemplate::new(200)
                    .set_body_json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
            })
            .mount(&upstream)
            .await;
        for (from, to) in [
            ("/moved", format!("{}/mcp", upstream.uri())),
            ("/away", format!("{}/mcp", elsewhere.uri())),
        ] {
            Mock::given(path(from))
                .respond_with(ResponseTemplate::new(307).insert_header("location", to.as_str()))
                .mount(&upstream)
                .await;
        }
        let list = |from: &str| {
            let target = McpTarget::Direct {
                server_name: from.to_string(),
                transport: McpTransport::Http {
                    url: format!("{}{from}", upstream.uri()),
                    headers: [("x-fixture".to_string(), "configured".to_string())].into(),
                },
            };
            async move {
                RmcpExecutor::new()
                    .execute(
                        &target,
                        &McpRequest::direct(
                            "moved",
                            "tools/list",
                            json!({}),
                            CallerContext::new("k", "u"),
                        ),
                    )
                    .await
            }
        };

        assert_eq!(list("/moved").await?.result["tools"], json!([]));
        assert!(list("/away").await.is_err());
        let leaked = elsewhere.received_requests().await.ok_or("requests")?;
        assert!(leaked.is_empty(), "redirect reached another origin");
        Ok(())
    }

    #[tokio::test]
    async fn executor_rejects_aggregate_targets() {
        let exec = RmcpExecutor::new();
        let target = McpTarget::Aggregate { members: vec![] };
        let err = exec
            .execute(&target, &req("anything", "tools/list"))
            .await
            .unwrap_err();
        // Internal — RmcpExecutor without an AggregatingExecutor wrapper is
        // a programming bug, not a transport failure.
        assert_eq!(err.status(), 500, "unexpected error: {err}");
    }

    #[test]
    fn classifies_insufficient_scope_transport_error() {
        use rmcp::transport::DynamicTransportError;
        use rmcp::transport::streamable_http_client::{
            InsufficientScopeError, StreamableHttpError,
        };

        let inner: StreamableHttpError<reqwest::Error> =
            StreamableHttpError::InsufficientScope(InsufficientScopeError::new(
                "Bearer error=\"insufficient_scope\", scope=\"read:files\"".to_string(),
                Some("read:files".to_string()),
            ));
        let dte = DynamicTransportError::from_parts(
            "test",
            std::any::TypeId::of::<()>(),
            Box::new(inner),
        );

        let classified = classify_transport_auth_error(&dte).expect("should classify");
        match classified {
            BitrouterError::UpstreamAuth {
                status,
                required_scope,
                ..
            } => {
                assert_eq!(status, 403);
                assert_eq!(required_scope.as_deref(), Some("read:files"));
            }
            other => panic!("expected UpstreamAuth, got {other:?}"),
        }
    }

    #[test]
    fn upstream_invalid_params_remains_a_bad_request() {
        let upstream = rmcp::service::ServiceError::McpError(McpError::new(
            ErrorCode::INVALID_PARAMS,
            "unknown skill",
            None,
        ));
        let mapped = map_service_error("skills", "skills/get", upstream);
        assert_eq!(mapped.status(), 400);
        assert!(mapped.to_string().contains("unknown skill"));
    }

    #[test]
    fn classifies_auth_required_transport_error() {
        use rmcp::transport::DynamicTransportError;
        use rmcp::transport::streamable_http_client::{AuthRequiredError, StreamableHttpError};

        let inner: StreamableHttpError<reqwest::Error> =
            StreamableHttpError::AuthRequired(AuthRequiredError::new("Bearer".to_string()));
        let dte = DynamicTransportError::from_parts(
            "test",
            std::any::TypeId::of::<()>(),
            Box::new(inner),
        );
        let classified = classify_transport_auth_error(&dte).expect("should classify");
        assert!(matches!(
            classified,
            BitrouterError::UpstreamAuth { status: 401, .. }
        ));
    }

    #[test]
    fn non_auth_transport_error_is_not_classified() {
        use rmcp::transport::DynamicTransportError;
        use rmcp::transport::streamable_http_client::StreamableHttpError;
        let inner: StreamableHttpError<reqwest::Error> = StreamableHttpError::UnexpectedEndOfStream;
        let dte = DynamicTransportError::from_parts(
            "test",
            std::any::TypeId::of::<()>(),
            Box::new(inner),
        );
        assert!(classify_transport_auth_error(&dte).is_none());
    }

    #[test]
    fn service_transport_send_auth_maps_to_upstream_auth() {
        use rmcp::service::ServiceError;
        use rmcp::transport::DynamicTransportError;
        use rmcp::transport::streamable_http_client::{
            InsufficientScopeError, StreamableHttpError,
        };

        let inner: StreamableHttpError<reqwest::Error> =
            StreamableHttpError::InsufficientScope(InsufficientScopeError::new(
                "Bearer error=\"insufficient_scope\", scope=\"x\"".into(),
                Some("x".into()),
            ));
        let svc_err = ServiceError::TransportSend(DynamicTransportError::from_parts(
            "test",
            std::any::TypeId::of::<()>(),
            Box::new(inner),
        ));
        let mapped = map_service_error("srv", "tools/call", svc_err);
        assert!(matches!(
            mapped,
            BitrouterError::UpstreamAuth {
                status: 403,
                required_scope: Some(_),
                ..
            }
        ));
    }

    #[test]
    fn initialize_transport_auth_maps_to_upstream_auth() {
        use rmcp::service::ClientInitializeError;
        use rmcp::transport::DynamicTransportError;
        use rmcp::transport::streamable_http_client::{
            InsufficientScopeError, StreamableHttpError,
        };

        let inner: StreamableHttpError<reqwest::Error> =
            StreamableHttpError::InsufficientScope(InsufficientScopeError::new(
                "Bearer error=\"insufficient_scope\", scope=\"a\"".into(),
                Some("a".into()),
            ));
        let init_err = ClientInitializeError::TransportError {
            error: DynamicTransportError::from_parts(
                "test",
                std::any::TypeId::of::<()>(),
                Box::new(inner),
            ),
            context: "send initialize request".into(),
        };
        let mapped = map_initialize_error("srv", init_err);
        assert!(matches!(
            mapped,
            BitrouterError::UpstreamAuth { status: 403, .. }
        ));
    }
}
