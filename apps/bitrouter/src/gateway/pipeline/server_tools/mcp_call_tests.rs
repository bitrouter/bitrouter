//! Calls to an MCP server that stops answering. The server speaks JSON-RPC over
//! HTTP by hand, so the tests see what BitRouter really sends.

use std::future::Future;

use anyhow::{Context as _, Result, bail, ensure};
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::task::TaskTracker;

use super::*;
use crate::config::mcp::McpTransport;
use crate::gateway::caller::CallerContext;
use crate::gateway::mcp::rmcp_executor::RmcpExecutor;
use crate::gateway::mcp::{McpTarget, ServerSelector};
use crate::gateway::pipeline::context::PipelineContext;
use crate::gateway::pipeline::server_tools::toolset::HostTasks;
use crate::gateway::pipeline::types::PipelineRequest;

/// Longer than any step of these tests takes.
const PATIENCE: Duration = Duration::from_secs(20);

#[derive(Clone)]
struct Script {
    /// The method the server receives and never answers.
    silent: &'static str,
    received: mpsc::UnboundedSender<Value>,
}

async fn answer(State(script): State<Script>, Json(message): Json<Value>) -> Response {
    let _ = script.received.send(message.clone());
    if message["method"] == script.silent {
        std::future::pending::<()>().await;
    }
    let Some(id) = message.get("id") else {
        return StatusCode::ACCEPTED.into_response();
    };
    Json(json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "protocolVersion": message["params"]["protocolVersion"],
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "silent", "version": "1" },
        },
    }))
    .into_response()
}

struct SilentServer {
    url: String,
    received: mpsc::UnboundedReceiver<Value>,
    serving: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl SilentServer {
    async fn start(silent: &'static str) -> Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/mcp", listener.local_addr()?);
        let (sender, received) = mpsc::unbounded_channel();
        let router = axum::Router::new()
            .route("/mcp", axum::routing::post(answer))
            .with_state(Script {
                silent,
                received: sender,
            });
        let serving = tokio::spawn(async move { axum::serve(listener, router).await });
        Ok(Self {
            url,
            received,
            serving,
        })
    }

    /// The next message with this method.
    async fn receive(&mut self, method: &str) -> Result<Value> {
        let message = async {
            loop {
                let message = self.received.recv().await.context("the server stopped")?;
                if message["method"] == method {
                    return Ok(message);
                }
            }
        };
        tokio::time::timeout(PATIENCE, message)
            .await
            .with_context(|| format!("the server received no {method}"))?
    }

    /// Drive `call` until the server has received `method`.
    async fn receive_during(
        &mut self,
        method: &str,
        call: impl Future<Output = crate::gateway::error::Result<ToolResultOutput>>,
    ) -> Result<Value> {
        tokio::select! {
            output = call => bail!("the call ended early: {output:?}"),
            message = self.receive(method) => message,
        }
    }

    fn toolset(&self) -> McpRouterToolset {
        McpRouterToolset::new(
            Arc::new(RmcpExecutor::new()),
            Arc::new(OneServer(self.url.clone())),
            "docs",
            None,
        )
    }
}

impl Drop for SilentServer {
    fn drop(&mut self) {
        self.serving.abort();
    }
}

struct OneServer(String);

#[async_trait]
impl McpRoutingTable for OneServer {
    async fn resolve(
        &self,
        _: &ServerSelector,
        _: &CallerContext,
    ) -> crate::gateway::error::Result<McpTarget> {
        Ok(McpTarget::Direct {
            server_name: "docs".into(),
            transport: McpTransport::Http {
                url: self.0.clone(),
                headers: Default::default(),
            },
        })
    }
}

/// A call context whose host tasks the test can wait for.
fn context(tasks: &TaskTracker) -> ToolContext {
    let request = PipelineRequest::new(
        "m",
        CallerContext::local(),
        bitrouter_ai::types::Prompt {
            model: "m".into(),
            system: None,
            system_provider_metadata: Default::default(),
            messages: Vec::new(),
            tools: Vec::new(),
            params: Default::default(),
            response_format: None,
            tool_choice: None,
            stream: false,
        },
    );
    ToolContext::from_pipeline(
        &PipelineContext::new(request),
        HostTasks::new(None, tasks.clone()),
    )
}

/// Shutdown waits for host tasks without a limit, so each of them has to end.
async fn all_end(tasks: &TaskTracker) -> Result<()> {
    tasks.close();
    tokio::time::timeout(PATIENCE, tasks.wait())
        .await
        .context("a host task goes on after its call")
}

#[tokio::test]
async fn a_call_over_its_limit_fails_and_tells_the_server() -> Result<()> {
    let mut server = SilentServer::start("tools/call").await?;
    let toolset = server.toolset();
    let tasks = TaskTracker::new();
    let ctx = context(&tasks);
    let mut call = Box::pin(toolset.call_tool("slow", "{}", &ctx));
    let request = server.receive_during("tools/call", &mut call).await?;

    tokio::time::pause();
    tokio::time::advance(CALL_TIMEOUT).await;
    let output = call.await?;
    tokio::time::resume();

    ensure!(
        output
            == ToolResultOutput::ErrorText {
                value: "the tool did not answer within 30 seconds".into()
            },
        "{output:?}"
    );
    let cancelled = server.receive("notifications/cancelled").await?;
    ensure!(
        cancelled["params"]["requestId"] == request["id"],
        "{cancelled} does not name {request}"
    );
    all_end(&tasks).await
}

#[tokio::test]
async fn a_dropped_call_tells_the_server() -> Result<()> {
    let mut server = SilentServer::start("tools/call").await?;
    let toolset = server.toolset();
    let tasks = TaskTracker::new();
    let ctx = context(&tasks);
    let request = server
        .receive_during("tools/call", toolset.call_tool("slow", "{}", &ctx))
        .await?;

    let cancelled = server.receive("notifications/cancelled").await?;
    ensure!(
        cancelled["params"]["requestId"] == request["id"],
        "{cancelled} does not name {request}"
    );
    all_end(&tasks).await
}

#[tokio::test]
async fn a_dropped_call_gives_up_an_unfinished_handshake() -> Result<()> {
    let mut server = SilentServer::start("initialize").await?;
    let toolset = server.toolset();
    let tasks = TaskTracker::new();
    let ctx = context(&tasks);
    server
        .receive_during("initialize", toolset.call_tool("slow", "{}", &ctx))
        .await?;

    all_end(&tasks).await
}

#[tokio::test]
async fn a_call_to_an_unreachable_server_shows_no_address() -> Result<()> {
    // The port was free a moment ago and nothing listens on it.
    let address = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await?
        .local_addr()?;
    let toolset = McpRouterToolset::new(
        Arc::new(RmcpExecutor::new()),
        Arc::new(OneServer(format!("http://{address}/mcp"))),
        "docs",
        None,
    );
    let tasks = TaskTracker::new();
    let Err(error) = toolset.call_tool("search", "{}", &context(&tasks)).await else {
        bail!("a call without a server succeeded");
    };
    ensure!(
        error.to_string() == r#"upstream error (502): the tool server "docs" is not available"#,
        "{error}"
    );
    all_end(&tasks).await
}
