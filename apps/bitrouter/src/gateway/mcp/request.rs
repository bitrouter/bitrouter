//! MCP connections that belong to one model request.
//!
//! A server that a client declares in a request is reached with the client's
//! own credentials. Its connection is therefore opened for that request, never
//! shared or pooled, and closed when the request ends.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use http::{HeaderMap, StatusCode};
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ClientConfig, Implementation,
    JsonObject, ProtocolVersion, Tool,
};
use rmcp::service::{
    ClientInitializeError, ClientLifecycleMode, ClientServiceExt, RoleClient, RunningService,
    ServiceError,
};
use rmcp::transport::streamable_http_client::{
    StreamableHttpClientTransportConfig, StreamableHttpError,
};
use rmcp::transport::{DynamicTransportError, IntoTransport, StreamableHttpClientTransport};
use rmcp::{ClientHandler, ServiceExt};

use super::process::{ProcessOwner, StdioTransport};
use crate::config::mcp::McpTransport;
use crate::gateway::egress::{EgressGuard, GuardedResolver, Trusted, origin_of};

/// Names a server of the operator's `mcp_servers` in place of a URL.
pub(crate) const CONFIGURED_SCHEME: &str = "bitrouter:";
const OPEN_TIMEOUT: Duration = Duration::from_secs(30);
const LIST_TIMEOUT: Duration = Duration::from_secs(30);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_LIST_PAGES: usize = 64;
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Where a declared server is.
pub(crate) enum Endpoint {
    /// A URL the client sent, with the headers the client wants it to get.
    Remote { url: url::Url, headers: HeaderMap },
    /// A server of the operator's `mcp_servers`, by name.
    Configured(String),
}

/// The server without anything that could be a credential.
impl std::fmt::Display for Endpoint {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Remote { url, .. } => {
                let origin = url.origin().ascii_serialization();
                write!(formatter, "{origin}{}", url.path())
            }
            Self::Configured(name) => write!(formatter, "{CONFIGURED_SCHEME}{name}"),
        }
    }
}

/// Why a server could not be used. Only what the server says about a tool call
/// is passed on: everything else names a kind of failure, so a client cannot
/// learn about the operator's network from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The server is not configured, or the address is not allowed.
    Refused(String),
    Http(StatusCode),
    Protocol {
        code: i32,
        message: String,
    },
    Unreachable(&'static str),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(reason) => formatter.write_str(reason),
            Self::Http(status) => write!(formatter, "Http status code: {status}"),
            Self::Protocol { code, message } => write!(formatter, "{message} (code {code})"),
            Self::Unreachable(reason) => formatter.write_str(reason),
        }
    }
}

/// What request-scoped connections may reach.
pub(crate) struct Connector {
    version: ProtocolVersion,
    /// The operator's own servers. Empty where callers are not the operator.
    configured: HashMap<String, McpTransport>,
    egress: Arc<EgressGuard>,
    private: Trusted,
}

impl Connector {
    pub(crate) fn new(
        version: ProtocolVersion,
        configured: HashMap<String, McpTransport>,
        private_hosts: &[String],
    ) -> Self {
        let private = Trusted::hosts(private_hosts.iter().cloned());
        let egress = EgressGuard::default();
        egress.configure(Some(private.clone()));
        Self {
            version,
            configured,
            egress: Arc::new(egress),
            private,
        }
    }

    /// Whether the address may be used at all. Names are checked again when
    /// they are resolved, and the checked address is the one connected to.
    fn check(&self, url: &url::Url) -> Result<(), Failure> {
        let listed = origin_of(url.as_str()).is_some_and(|(host, _)| self.private.names(&host));
        if url.scheme() != "https" && !(listed && url.scheme() == "http") {
            return Err(Failure::Refused(
                "the server URL must start with https://".into(),
            ));
        }
        self.egress
            .check_url(url.as_str())
            .map_err(|_| Failure::Refused("the server URL is not a public address".into()))
    }

    pub(crate) async fn open(&self, endpoint: &Endpoint) -> Result<Connection, Failure> {
        tokio::time::timeout(OPEN_TIMEOUT, self.open_any(endpoint))
            .await
            .unwrap_or(Err(Failure::Unreachable(
                "The server did not answer in time",
            )))
    }

    async fn open_any(&self, endpoint: &Endpoint) -> Result<Connection, Failure> {
        match endpoint {
            Endpoint::Remote { url, headers } => {
                self.check(url)?;
                let client = reqwest::Client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never())
                    .no_proxy()
                    .dns_resolver(GuardedResolver::new(Arc::clone(&self.egress)))
                    .connect_timeout(OPEN_TIMEOUT)
                    .build()
                    .map_err(|_| Failure::Unreachable("The connection could not be prepared"))?;
                let headers = headers
                    .iter()
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect();
                let config = transport_config(url.as_str(), headers);
                self.serve(
                    StreamableHttpClientTransport::with_client(client, config),
                    None,
                )
                .await
            }
            Endpoint::Configured(name) => match self.configured.get(name) {
                None => Err(Failure::Refused(format!(
                    "no MCP server named '{name}' is configured here"
                ))),
                Some(McpTransport::Http { url, headers }) => {
                    let headers = HeaderMap::try_from(headers).map_err(|_| {
                        Failure::Unreachable("The configured headers are not valid")
                    })?;
                    let headers = headers
                        .into_iter()
                        .filter_map(|(name, value)| Some((name?, value)))
                        .collect();
                    self.serve(
                        StreamableHttpClientTransport::from_config(transport_config(url, headers)),
                        None,
                    )
                    .await
                }
                Some(McpTransport::Stdio { command, args, env }) => {
                    let mut child = tokio::process::Command::new(command);
                    child.args(args).envs(env).kill_on_drop(true);
                    let owner = ProcessOwner::new();
                    let transport = StdioTransport::spawn(child, owner.clone())
                        .map_err(|_| Failure::Unreachable("The server could not be started"))?;
                    self.serve(transport, Some(owner)).await
                }
            },
        }
    }

    async fn serve<T, E, A>(
        &self,
        transport: T,
        process: Option<ProcessOwner>,
    ) -> Result<Connection, Failure>
    where
        T: IntoTransport<RoleClient, E, A>,
        E: std::error::Error + Send + Sync + 'static,
    {
        let handler = Handler {
            version: self.version.clone(),
        };
        let service = if self.version >= ProtocolVersion::V_2026_07_28 {
            let mode = ClientLifecycleMode::Auto {
                preferred_versions: vec![self.version.clone()],
                legacy_version: Some(ProtocolVersion::LATEST_WITH_INITIALIZE),
            };
            handler.serve_with_lifecycle(transport, mode).await
        } else {
            handler.serve(transport).await
        };
        match service {
            Ok(service) => Ok(Connection { service, process }),
            Err(error) => {
                if let Some(process) = process {
                    let _ = process.stop().await;
                }
                Err(initialize_failure(error))
            }
        }
    }
}

fn transport_config(
    url: &str,
    headers: HashMap<http::HeaderName, http::HeaderValue>,
) -> StreamableHttpClientTransportConfig {
    StreamableHttpClientTransportConfig::with_uri(url)
        .custom_headers(headers)
        .max_sse_event_size(MAX_RESPONSE_BYTES)
        .max_json_response_size(MAX_RESPONSE_BYTES)
        // A new session would send the same call again.
        .reinit_on_expired_session(false)
}

struct Handler {
    version: ProtocolVersion,
}

/// No capability is declared, so a server cannot ask for sampling, input or
/// roots: nobody is there to answer.
impl ClientHandler for Handler {
    fn get_info(&self) -> ClientConfig {
        let mut info = ClientConfig::default();
        info.client_info = Implementation::new("bitrouter", env!("CARGO_PKG_VERSION"));
        info.protocol_version = self.version.clone();
        info
    }
}

pub(crate) struct Connection {
    service: RunningService<RoleClient, Handler>,
    process: Option<ProcessOwner>,
}

impl Connection {
    pub(crate) async fn list(&self) -> Result<Vec<Tool>, Failure> {
        let list = self
            .service
            .peer()
            .list_all_tools_with_max_pages(MAX_LIST_PAGES);
        match tokio::time::timeout(LIST_TIMEOUT, list).await {
            Ok(Ok(list)) => Ok(list.items),
            Ok(Err(error)) => Err(service_failure(error)),
            Err(_) => Err(Failure::Unreachable("The server did not answer in time")),
        }
    }

    /// Call a tool once. The caller limits the time.
    pub(crate) async fn call(
        &self,
        tool: &str,
        arguments: JsonObject,
    ) -> Result<CallToolResult, Failure> {
        let params = CallToolRequestParams::new(tool.to_owned()).with_arguments(arguments);
        match self.service.peer().call_tool_once(params).await {
            Ok(CallToolResponse::Complete(result)) => Ok(result),
            Ok(CallToolResponse::InputRequired(_)) => Err(Failure::Refused(
                "The tool asked for more input, which is not supported".into(),
            )),
            Ok(_) => Err(Failure::Refused(
                "The tool started a background task, which is not supported".into(),
            )),
            Err(error) => Err(service_failure(error)),
        }
    }

    fn close(self) -> BoxFuture<'static, ()> {
        Box::pin(async move {
            let _ = tokio::time::timeout(CLOSE_TIMEOUT, self.service.cancel()).await;
            if let Some(process) = self.process
                && let Err(error) = process.stop().await
            {
                tracing::warn!(%error, "an MCP server process may still be running");
            }
        })
    }
}

/// The connections of one request, one per declared server. Each opens when it
/// is first needed. They close when this is dropped, without delaying the reply.
pub(crate) struct Connections {
    connector: Arc<Connector>,
    open: Vec<tokio::sync::OnceCell<Connection>>,
}

impl Connections {
    pub(crate) fn new(connector: Arc<Connector>, servers: usize) -> Self {
        Self {
            connector,
            open: std::iter::repeat_with(tokio::sync::OnceCell::new)
                .take(servers)
                .collect(),
        }
    }

    pub(crate) async fn get(
        &self,
        server: usize,
        endpoint: &Endpoint,
    ) -> Result<&Connection, Failure> {
        match self.open.get(server) {
            Some(cell) => cell.get_or_try_init(|| self.connector.open(endpoint)).await,
            None => Err(Failure::Unreachable("The server is not declared")),
        }
    }
}

impl Drop for Connections {
    fn drop(&mut self) {
        let open: Vec<_> = self
            .open
            .iter_mut()
            .filter_map(tokio::sync::OnceCell::take)
            .map(Connection::close)
            .collect();
        if !open.is_empty()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(futures::future::join_all(open));
        }
    }
}

fn service_failure(error: ServiceError) -> Failure {
    match error {
        ServiceError::McpError(error) => Failure::Protocol {
            code: error.code.0,
            message: error.message.into_owned(),
        },
        ServiceError::TransportSend(error) => transport_failure(&error),
        _ => Failure::Unreachable("The server did not complete the request"),
    }
}

fn initialize_failure(error: ClientInitializeError) -> Failure {
    match error {
        ClientInitializeError::TransportError { error, .. } => transport_failure(&error),
        ClientInitializeError::JsonRpcError(error) => Failure::Protocol {
            code: error.code.0,
            message: error.message.into_owned(),
        },
        _ => Failure::Unreachable("The server does not speak a supported MCP version"),
    }
}

/// rmcp and this crate share one reqwest version, so the error can be read.
fn transport_failure(error: &DynamicTransportError) -> Failure {
    match error
        .error
        .downcast_ref::<StreamableHttpError<reqwest::Error>>()
    {
        Some(StreamableHttpError::AuthRequired(_)) => Failure::Http(StatusCode::UNAUTHORIZED),
        Some(StreamableHttpError::InsufficientScope(_)) => Failure::Http(StatusCode::FORBIDDEN),
        Some(StreamableHttpError::SessionExpired) => Failure::Http(StatusCode::NOT_FOUND),
        Some(StreamableHttpError::HttpStatus(error)) => status_failure(error.status),
        // Other statuses are only in the message: "HTTP 404 Not Found: …".
        Some(StreamableHttpError::UnexpectedServerResponse(message)) => message
            .strip_prefix("HTTP ")
            .and_then(|message| message.get(..3)?.parse().ok())
            .map_or(
                Failure::Unreachable("The server did not answer with MCP"),
                status_failure,
            ),
        Some(StreamableHttpError::Client(error)) => error.status().map_or(
            Failure::Unreachable("The server could not be reached"),
            Failure::Http,
        ),
        _ => Failure::Unreachable("The server did not answer with MCP"),
    }
}

fn status_failure(status: u16) -> Failure {
    StatusCode::from_u16(status).map_or(
        Failure::Unreachable("The server did not answer with MCP"),
        Failure::Http,
    )
}
