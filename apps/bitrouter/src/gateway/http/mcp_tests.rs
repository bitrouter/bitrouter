//! Requests that declare MCP servers, from the client's JSON to its reply.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, header};
use axum::{Extension, Router};
use bitrouter_ai::types::{
    Content, FinishReason, GenerateResult, Prompt, Role, StreamPart, Tool, ToolChoice,
    ToolResultOutput, Usage,
};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::conversations::Services;
use super::message_threads::StreamedReply;
use super::tests::{build_router, test_state_with};
use crate::config::mcp::McpTransport;
use crate::continuation::{ContinuationKey, ContinuationKeySource};
use crate::gateway::error::{BitrouterError, Result as GatewayResult};
use crate::gateway::pipeline::context::PipelineContext;
use crate::gateway::pipeline::executor::{Executor, StreamPartStream};
use crate::gateway::pipeline::server_tools::request_mcp::RequestMcp;
use crate::gateway::pipeline::types::{ExecutionResult, RoutingTarget};

const TOKEN: &str = "client-secret";
const LISTINGS: &str = "mcp-client-2026-09-15";
const IMAGES: &str = "mcp-client-2026-11-21";

/// An MCP server over Streamable HTTP.
struct Server {
    url: String,
    seen: Arc<Mutex<Vec<(HeaderMap, Value)>>>,
}

impl Server {
    async fn start() -> Result<Self> {
        let seen: Arc<Mutex<Vec<(HeaderMap, Value)>>> = Arc::default();
        let record = Arc::clone(&seen);
        let app = Router::new().route(
            "/mcp",
            axum::routing::post(move |headers: HeaderMap, body: axum::Json<Value>| {
                let record = Arc::clone(&record);
                async move { answer(&record, headers, body.0) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/mcp", listener.local_addr()?);
        tokio::spawn(async move { axum::serve(listener, app).await });
        Ok(Self { url, seen })
    }

    /// The parameters of each request with this method.
    fn requests(&self, method: &str) -> Result<Vec<Value>> {
        let seen = self.seen.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
        Ok(seen
            .iter()
            .filter(|(_, request)| request["method"] == method)
            .map(|(_, request)| json!([request["params"]["name"], request["params"]["arguments"]]))
            .collect())
    }

    fn credentials(&self) -> Result<Vec<Option<String>>> {
        let seen = self.seen.lock().map_err(|_| anyhow::anyhow!("poisoned"))?;
        Ok(seen
            .iter()
            .map(|(headers, _)| {
                Some(
                    headers
                        .get(header::AUTHORIZATION)?
                        .to_str()
                        .ok()?
                        .to_owned(),
                )
            })
            .collect())
    }
}

fn answer(
    seen: &Mutex<Vec<(HeaderMap, Value)>>,
    headers: HeaderMap,
    request: Value,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let id = request.get("id").cloned();
    let result = match request["method"].as_str() {
        Some("initialize") => json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fixture", "version": "1"},
        }),
        Some("tools/list") => json!({"tools": [
            {
                "name": "search",
                "description": "Search the documents.",
                "inputSchema": {"type": "object", "properties": {"query": {"type": "string"}}},
                "annotations": {"readOnlyHint": true},
            },
            {"name": "delete", "inputSchema": {"type": "object"}},
        ]}),
        Some("tools/call") => match request["params"]["name"].as_str() {
            Some("search") => json!({"content": [
                {"type": "text", "text": format!("found {}", request["params"]["arguments"]["query"])},
                {"type": "image", "data": "aW1n", "mimeType": "image/png"},
            ]}),
            Some("delete") => {
                json!({"content": [{"type": "text", "text": "disk is read-only"}], "isError": true})
            }
            _ => {
                json!({"resultType": "task", "taskId": "1", "status": "working", "createdAt": "2026-07-28T00:00:00Z", "lastUpdatedAt": "2026-07-28T00:00:00Z", "ttlMs": 1})
            }
        },
        _ => Value::Null,
    };
    if let Ok(mut seen) = seen.lock() {
        seen.push((headers, request));
    }
    match (id, result) {
        (None, _) => axum::http::StatusCode::ACCEPTED.into_response(),
        (Some(id), Value::Null) => axum::Json(json!({
            "jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"},
        }))
        .into_response(),
        (Some(id), result) => {
            axum::Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
        }
    }
}

/// One scripted upstream turn.
#[derive(Clone)]
struct Turn(Vec<Content>, FinishReason);

fn say(text: &str) -> Turn {
    Turn(vec![text_block(text)], FinishReason::Stop)
}

fn text_block(text: &str) -> Content {
    Content::Text {
        text: text.into(),
        provider_metadata: Default::default(),
    }
}

fn call(id: &str, name: &str, arguments: Value) -> Content {
    Content::ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: arguments.to_string(),
        provider_executed: false,
        dynamic: false,
        provider_metadata: Default::default(),
    }
}

fn calls(calls: Vec<Content>) -> Turn {
    Turn(calls, FinishReason::ToolCalls)
}

/// An upstream that follows a script and records its prompts.
struct Upstream {
    script: Mutex<VecDeque<Turn>>,
    prompts: Arc<Mutex<Vec<Prompt>>>,
}

impl Upstream {
    fn next(&self, prompt: &Prompt) -> GatewayResult<Turn> {
        self.prompts
            .lock()
            .map_err(|_| BitrouterError::internal("poisoned"))?
            .push(prompt.clone());
        self.script
            .lock()
            .map_err(|_| BitrouterError::internal("poisoned"))?
            .pop_front()
            .ok_or_else(|| BitrouterError::internal("the script has no more turns"))
    }
}

fn usage() -> Usage {
    Usage {
        prompt_tokens: 10,
        completion_tokens: 1,
        ..Default::default()
    }
}

#[async_trait]
impl Executor for Upstream {
    async fn execute(
        &self,
        target: &RoutingTarget,
        prompt: &Prompt,
        _ctx: &PipelineContext,
    ) -> GatewayResult<ExecutionResult> {
        let Turn(content, finish) = self.next(prompt)?;
        Ok(ExecutionResult {
            provider_id: target.provider_name.clone(),
            model_id: target.service_id.clone(),
            account_label: None,
            result: GenerateResult {
                content,
                usage: Some(usage()),
                finish_reason: Some(finish),
                response_id: None,
                stop_details: None,
                provider_metadata: Default::default(),
            }
            .into(),
            request_duration_ms: 1,
            upstream_duration_ms: None,
            server_tool_calls: Vec::new(),
        })
    }

    async fn execute_stream(
        &self,
        _target: &RoutingTarget,
        prompt: &Prompt,
        _ctx: &PipelineContext,
    ) -> GatewayResult<StreamPartStream> {
        let Turn(content, reason) = self.next(prompt)?;
        let mut parts = Vec::new();
        for content in content {
            match content {
                Content::Text { text, .. } => parts.push(StreamPart::TextDelta { text }),
                Content::ToolCall {
                    id,
                    name,
                    arguments,
                    ..
                } => {
                    let (head, tail) = arguments.split_at(1);
                    for (name, arguments) in [(Some(name), head), (None, tail)] {
                        parts.push(StreamPart::ToolCallDelta {
                            id: id.clone(),
                            name,
                            arguments: arguments.into(),
                            provider_metadata: Default::default(),
                        });
                    }
                }
                _ => return Err(BitrouterError::internal("not scriptable")),
            }
        }
        parts.push(StreamPart::Usage { usage: usage() });
        parts.push(StreamPart::Finish { reason });
        Ok(Box::pin(futures::stream::iter(parts.into_iter().map(Ok))))
    }
}

/// A gateway in front of a scripted upstream.
struct Gateway {
    app: Router,
    prompts: Arc<Mutex<Vec<Prompt>>>,
    /// Ask for streams and assemble them like a client does.
    stream: bool,
}

/// A reply with its status.
type Reply = (u16, Value);

impl Gateway {
    fn new(script: Vec<Turn>, stream: bool) -> Self {
        Self::with(script, stream, &["127.0.0.1".into()], Vec::new())
    }

    fn with(
        script: Vec<Turn>,
        stream: bool,
        private_hosts: &[String],
        configured: Vec<(String, McpTransport)>,
    ) -> Self {
        let prompts = Arc::default();
        let upstream = Upstream {
            script: Mutex::new(script.into()),
            prompts: Arc::clone(&prompts),
        };
        let mcp = RequestMcp::new(
            rmcp::model::ProtocolVersion::V_2026_07_28,
            configured.into_iter().collect(),
            private_hosts,
            3,
        );
        let state = test_state_with(Arc::new(upstream), |builder| {
            builder.request_mcp(Arc::new(mcp));
        });
        Self {
            app: build_router(state),
            prompts,
            stream,
        }
    }

    /// Keep conversations.
    fn stored(mut self, services: &Services) -> Self {
        self.app = self
            .app
            .layer(Extension(services.threads.clone()))
            .layer(Extension(services.responses.clone()));
        self
    }

    async fn send(
        &self,
        path: &str,
        betas: Option<&str>,
        mut body: Value,
    ) -> Result<axum::response::Response> {
        body["model"] = "gpt-5.5".into();
        body["stream"] = self.stream.into();
        let mut request = Request::post(path).header(header::CONTENT_TYPE, "application/json");
        if let Some(betas) = betas {
            request = request.header("anthropic-beta", betas);
        }
        let request = request.body(Body::from(body.to_string()))?;
        Ok(self.app.clone().oneshot(request).await?)
    }

    async fn post(&self, path: &str, betas: Option<&str>, body: Value) -> Result<Reply> {
        let response = self.send(path, betas, body).await?;
        let status = response.status().as_u16();
        let bytes = to_bytes(response.into_body(), 1024 * 1024).await?;
        let text = String::from_utf8(bytes.to_vec())?;
        ensure!(!text.contains(TOKEN), "{text}");
        if status != 200 || !self.stream {
            return Ok((status, serde_json::from_str(&text)?));
        }
        let events = text
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(serde_json::from_str)
            .collect::<std::result::Result<Vec<Value>, _>>()?;
        let reply = if path == "/v1/responses" {
            events.last().context("no events")?["response"].clone()
        } else {
            assembled(&events)?
        };
        Ok((status, reply))
    }

    async fn responses(&self, tools: Value, input: Value) -> Result<Reply> {
        let body = json!({"tools": tools, "input": input});
        self.post("/v1/responses", None, body).await
    }

    /// The prompts that the model got.
    fn prompts(&self) -> Result<Vec<Prompt>> {
        let prompts = self
            .prompts
            .lock()
            .map_err(|_| anyhow::anyhow!("poisoned"))?
            .clone();
        for prompt in &prompts {
            let prompt = format!("{prompt:?}");
            ensure!(!prompt.contains(TOKEN), "{prompt}");
            ensure!(!prompt.contains("127.0.0.1"), "{prompt}");
        }
        Ok(prompts)
    }
}

/// The message that a client assembles from a stream.
fn assembled(events: &[Value]) -> Result<Value> {
    let mut reply = StreamedReply::default();
    let mut usage = Value::Null;
    for event in events {
        ensure!(reply.apply(&event.to_string()).is_some(), "{event}");
        if event["type"] == "message_delta" {
            usage = event["usage"].clone();
        }
    }
    reply.message["usage"] = usage;
    Ok(reply.message)
}

fn types(items: &Value) -> Vec<&str> {
    let items = items.as_array().map(Vec::as_slice).unwrap_or_default();
    items
        .iter()
        .filter_map(|item| item["type"].as_str())
        .collect()
}

fn tool_names(prompt: &Prompt) -> Vec<&str> {
    prompt.tools.iter().map(Tool::name).collect()
}

/// The messages that the model got, in short.
fn outline(prompt: &Prompt) -> Vec<String> {
    let mut outline = Vec::new();
    for message in &prompt.messages {
        let mut parts = Vec::new();
        for content in &message.content {
            parts.push(match content {
                Content::Text { text, .. } => text.clone(),
                Content::ToolCall { id, name, .. } => format!("{id}={name}"),
                Content::ToolResult {
                    call_id,
                    output: ToolResultOutput::Text { value } | ToolResultOutput::ErrorText { value },
                    ..
                } => format!("{call_id}: {value}"),
                Content::ToolResult { call_id, .. } => format!("{call_id}: other"),
                other => format!("{other:?}"),
            });
        }
        let role = match message.role {
            Role::Assistant => "assistant",
            Role::Tool => "tool",
            _ => "user",
        };
        outline.push(format!("{role} {}", parts.join(" + ")));
    }
    outline
}

fn docs(server: &Server, approval: Value) -> Value {
    json!({
        "type": "mcp",
        "server_label": "docs",
        "server_url": server.url,
        "authorization": TOKEN,
        "require_approval": approval,
    })
}

#[tokio::test]
async fn responses_runs_allowed_tools_and_reports_them() -> Result<()> {
    for stream in [false, true] {
        let server = Server::start().await?;
        let gateway = Gateway::new(
            vec![
                Turn(
                    vec![
                        text_block("Let me look."),
                        call("call_1", "mcp__docs__search", json!({"query": "a"})),
                        call("call_2", "mcp__docs__delete", json!({})),
                    ],
                    FinishReason::ToolCalls,
                ),
                // Some upstreams number their calls from the start each turn.
                calls(vec![call(
                    "call_1",
                    "mcp__docs__search",
                    json!({"query": "b"}),
                )]),
                say("Done."),
            ],
            stream,
        );
        let tools = json!([
            docs(&server, json!("never")),
            {"type": "function", "name": "local", "parameters": {"type": "object"}},
        ]);
        let question = json!([{"role": "user", "content": "find it"}]);
        let (status, reply) = gateway.responses(tools.clone(), question.clone()).await?;
        ensure!(status == 200, "{reply}");
        ensure!(reply["status"] == "completed", "{reply}");
        let output = &reply["output"];
        ensure!(
            types(output)
                == [
                    "mcp_list_tools",
                    "message",
                    "mcp_call",
                    "mcp_call",
                    "mcp_call",
                    "message"
                ],
            "{output}"
        );
        ensure!(
            output[0]["tools"][0]
                == json!({
                    "name": "search",
                    "description": "Search the documents.",
                    "input_schema": {"type": "object", "properties": {"query": {"type": "string"}}},
                    "annotations": {"read_only": true},
                }),
            "{output}"
        );
        ensure!(
            output[2]
                == json!({
                    "id": "mcp_call_1", "type": "mcp_call", "status": "completed",
                    "server_label": "docs", "name": "search", "arguments": "{\"query\":\"a\"}",
                    "output": "found \"a\"\n[image not shown: image/png]", "error": null,
                    "approval_request_id": null,
                }),
            "{output}"
        );
        ensure!(output[3]["status"] == "failed", "{output}");
        ensure!(
            output[3]["error"]
                == json!({
                    "type": "mcp_tool_execution_error",
                    "content": [{"type": "text", "text": "disk is read-only"}],
                }),
            "{output}"
        );
        ensure!(output[4]["id"] == "mcp_call_1_2", "{output}");
        ensure!(reply["usage"]["input_tokens"] == 30, "{reply}");

        let prompts = gateway.prompts()?;
        ensure!(prompts.len() == 3);
        for prompt in &prompts {
            ensure!(tool_names(prompt) == ["mcp__docs__search", "mcp__docs__delete", "local"]);
        }
        let conversation = [
            "user find it",
            "assistant Let me look. + call_1=mcp__docs__search + call_2=mcp__docs__delete",
            "tool call_1: found \"a\"\n[image not shown: image/png] + call_2: disk is read-only",
            "assistant call_1_2=mcp__docs__search",
            "tool call_1_2: found \"b\"\n[image not shown: image/png]",
        ];
        ensure!(
            outline(&prompts[2]) == conversation,
            "{:?}",
            outline(&prompts[2])
        );
        ensure!(server.requests("tools/list")?.len() == 1);
        ensure!(server.requests("tools/call")?.len() == 3);
        let expected = format!("Bearer {TOKEN}");
        ensure!(
            server
                .credentials()?
                .iter()
                .all(|credential| credential.as_deref() == Some(expected.as_str()))
        );

        // The reply can be sent back, and the server is not asked again.
        let gateway = Gateway::new(vec![say("Yes.")], stream);
        let mut input = question.as_array().context("input")?.clone();
        input.extend(output.as_array().context("output")?.clone());
        input.push(json!({"role": "user", "content": "sure?"}));
        let (status, reply) = gateway.responses(tools, input.into()).await?;
        ensure!(status == 200, "{reply}");
        ensure!(types(&reply["output"]) == ["message"], "{reply}");
        // Its items do not say which calls were made together.
        let replayed = [
            conversation[0],
            "assistant Let me look. + call_1=mcp__docs__search",
            "tool call_1: found \"a\"\n[image not shown: image/png]",
            "assistant call_2=mcp__docs__delete",
            "tool call_2: disk is read-only",
            conversation[3],
            conversation[4],
            "assistant Done.",
            "user sure?",
        ];
        let prompts = gateway.prompts()?;
        ensure!(
            outline(&prompts[0]) == replayed,
            "{:?}",
            outline(&prompts[0])
        );
        ensure!(server.requests("tools/list")?.len() == 1);
    }
    Ok(())
}

#[tokio::test]
async fn responses_asks_for_approval_and_continues_with_the_answer() -> Result<()> {
    for stream in [false, true] {
        let server = Server::start().await?;
        let gateway = Gateway::new(
            vec![calls(vec![
                call("call_1", "mcp__docs__search", json!({"query": "a"})),
                call("call_2", "mcp__docs__delete", json!({"id": 1})),
            ])],
            stream,
        );
        let tools = json!([docs(&server, json!({"never": {"read_only": true}}))]);
        let question = json!({"role": "user", "content": "clean up"});
        let (status, reply) = gateway.responses(tools.clone(), json!([question])).await?;
        ensure!(status == 200 && reply["status"] == "completed", "{reply}");
        let output = reply["output"].as_array().context("output")?.clone();
        ensure!(
            types(&reply["output"]) == ["mcp_list_tools", "mcp_call", "mcp_approval_request"],
            "{reply}"
        );
        ensure!(
            output[2]
                == json!({
                    "id": "mcpr_call_2", "type": "mcp_approval_request", "server_label": "docs",
                    "name": "delete", "arguments": "{\"id\":1}",
                }),
            "{reply}"
        );
        ensure!(server.requests("tools/call")?.len() == 1);

        let answered = |answer: Option<Value>| {
            let mut input = vec![question.clone()];
            input.extend(output.clone());
            input.extend(answer);
            Value::from(input)
        };
        let approval = |id: &str, approve: bool| json!({"type": "mcp_approval_response", "approval_request_id": id, "approve": approve});

        let gateway = Gateway::new(vec![say("Could not delete.")], stream);
        let input = answered(Some(approval("mcpr_call_2", true)));
        let (status, reply) = gateway.responses(tools.clone(), input.clone()).await?;
        ensure!(status == 200, "{reply}");
        ensure!(
            types(&reply["output"]) == ["mcp_call", "message"],
            "{reply}"
        );
        ensure!(
            reply["output"][0]["approval_request_id"] == "mcpr_call_2"
                && reply["output"][0]["id"] == "mcp_call_2",
            "{reply}"
        );
        ensure!(server.requests("tools/call")?[1] == json!(["delete", {"id": 1}]));
        let conversation = [
            "user clean up",
            "assistant call_1=mcp__docs__search",
            "tool call_1: found \"a\"\n[image not shown: image/png]",
            "assistant call_2=mcp__docs__delete",
            "tool call_2: disk is read-only",
        ];
        let prompts = gateway.prompts()?;
        ensure!(
            outline(&prompts[0]) == conversation,
            "{:?}",
            outline(&prompts[0])
        );
        // Later the whole exchange is history.
        let mut later = input.as_array().context("input")?.clone();
        later.extend(reply["output"].as_array().context("output")?.clone());
        later.push(json!({"role": "user", "content": "ok"}));
        let gateway = Gateway::new(vec![say("Bye.")], stream);
        let (status, reply) = gateway.responses(json!([]), later.into()).await?;
        ensure!(status == 200, "{reply}");
        let prompts = gateway.prompts()?;
        let mut expected = conversation.map(str::to_owned).to_vec();
        expected.extend([
            "assistant Could not delete.".to_owned(),
            "user ok".to_owned(),
        ]);
        ensure!(
            outline(&prompts[0]) == expected,
            "{:?}",
            outline(&prompts[0])
        );
        ensure!(tool_names(&prompts[0]) == ["mcp__docs__delete", "mcp__docs__search"]);
        ensure!(prompts[0].tool_choice == Some(ToolChoice::None));
        ensure!(server.requests("tools/call")?.len() == 2);

        let gateway = Gateway::new(vec![say("Left alone.")], stream);
        let mut denial = approval("mcpr_call_2", false);
        denial["reason"] = "too risky".into();
        let (status, reply) = gateway
            .responses(tools.clone(), answered(Some(denial)))
            .await?;
        ensure!(status == 200, "{reply}");
        ensure!(types(&reply["output"]) == ["message"], "{reply}");
        let last = outline(&gateway.prompts()?[0]).pop();
        ensure!(
            last.as_deref()
                == Some("tool call_2: The user did not allow this tool call. Reason: too risky"),
            "{last:?}"
        );
        ensure!(server.requests("tools/call")?.len() == 2);

        for (tools, input, message) in [
            (
                tools.clone(),
                answered(None),
                "The following MCP approval requests do not have an approval: mcpr_call_2",
            ),
            (
                tools.clone(),
                json!([question, approval("mcpr_x", true)]),
                "The following MCP approval requests have approval responses but weren't passed as input: mcpr_x",
            ),
            (
                json!([]),
                answered(Some(approval("mcpr_call_2", true))),
                "Approval request mcpr_call_2 is for an MCP server that is not enabled (server_label=docs)",
            ),
        ] {
            let gateway = Gateway::new(Vec::new(), stream);
            let (status, reply) = gateway.responses(tools, input).await?;
            ensure!(
                status == 400 && reply["error"]["message"] == format!("bad request: {message}"),
                "{reply}"
            );
        }
    }
    Ok(())
}

fn connector(server: &Server, toolset: Value) -> Value {
    let mut toolset = toolset;
    toolset["type"] = "mcp_toolset".into();
    toolset["mcp_server_name"] = "docs".into();
    json!({
        "max_tokens": 64,
        "mcp_servers": [
            {"type": "url", "name": "docs", "url": server.url, "authorization_token": TOKEN},
        ],
        "tools": [toolset],
        "messages": [{"role": "user", "content": "find it"}],
    })
}

/// The next request after `reply`.
fn follow_up(body: &Value, reply: &Value, content: Value) -> Result<Value> {
    let mut body = body.clone();
    let messages = body["messages"].as_array_mut().context("messages")?;
    messages.push(json!({"role": "assistant", "content": reply["content"]}));
    if !content.is_null() {
        messages.push(json!({"role": "user", "content": content}));
    }
    Ok(body)
}

#[tokio::test]
async fn messages_runs_tools_and_reports_them() -> Result<()> {
    for stream in [false, true] {
        for betas in [None, Some(LISTINGS), Some(IMAGES)] {
            let server = Server::start().await?;
            let gateway = Gateway::new(
                vec![
                    Turn(
                        vec![
                            text_block("Let me look."),
                            call("toolu_1", "mcp__docs__search", json!({"query": "a"})),
                            call("toolu_2", "mcp__docs__delete", json!({})),
                        ],
                        FinishReason::ToolCalls,
                    ),
                    say("Done."),
                ],
                stream,
            );
            let body = connector(&server, json!({}));
            let (status, reply) = gateway.post("/v1/messages", betas, body.clone()).await?;
            ensure!(status == 200, "{reply}");
            ensure!(reply["stop_reason"] == "end_turn", "{reply}");
            ensure!(reply["usage"]["input_tokens"] == 20, "{reply}");
            let mut content = reply["content"].as_array().context("content")?.clone();
            if betas.is_some() {
                let listing = content.remove(0);
                ensure!(
                    listing["type"] == "mcp_tool_listing"
                        && listing["mcp_server_name"] == "docs"
                        && listing["tools"][1]
                            == json!({"name": "delete", "input_schema": {"type": "object"}}),
                    "{listing}"
                );
            }
            let image = if betas == Some(IMAGES) {
                json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "aW1n"}})
            } else {
                json!({"type": "text", "text": "[image not shown: image/png]"})
            };
            ensure!(
                Value::from(content)
                    == json!([
                        {"type": "text", "text": "Let me look."},
                        {"type": "mcp_tool_use", "id": "toolu_1", "name": "search", "server_name": "docs", "input": {"query": "a"}},
                        {"type": "mcp_tool_use", "id": "toolu_2", "name": "delete", "server_name": "docs", "input": {}},
                        {"type": "mcp_tool_result", "tool_use_id": "toolu_1", "is_error": false, "content": [
                            {"type": "text", "text": "found \"a\""}, image,
                        ]},
                        {"type": "mcp_tool_result", "tool_use_id": "toolu_2", "is_error": true, "content": [
                            {"type": "text", "text": "disk is read-only"},
                        ]},
                        {"type": "text", "text": "Done."},
                    ]),
                "{reply}"
            );

            let in_loop = gateway.prompts()?.pop().context("prompt")?;
            let gateway = Gateway::new(vec![say("Yes.")], stream);
            let body = follow_up(&body, &reply, json!("sure?"))?;
            let (status, reply) = gateway.post("/v1/messages", betas, body.clone()).await?;
            ensure!(status == 200, "{reply}");
            let replayed = gateway.prompts()?.pop().context("prompt")?;
            let mut expected = outline(&in_loop);
            expected.extend(["assistant Done.".to_owned(), "user sure?".to_owned()]);
            ensure!(outline(&replayed) == expected, "{:?}", outline(&replayed));
            // Without a recorded listing the server is asked again.
            let asked = if betas.is_some() { 1 } else { 2 };
            ensure!(server.requests("tools/list")?.len() == asked);
            ensure!(server.requests("tools/call")?.len() == 2);

            if betas == Some(IMAGES) {
                let (status, reply) = gateway.post("/v1/messages", Some(LISTINGS), body).await?;
                ensure!(status == 400, "{reply}");
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn messages_waits_for_confirmations() -> Result<()> {
    for stream in [false, true] {
        let server = Server::start().await?;
        let gateway = Gateway::new(
            vec![calls(vec![
                call("toolu_1", "mcp__docs__search", json!({"query": "a"})),
                call("toolu_2", "mcp__docs__delete", json!({"id": 1})),
            ])],
            stream,
        );
        let body = connector(
            &server,
            json!({
                "default_config": {"permission_policy": {"type": "always_ask"}},
                "configs": {"search": {"permission_policy": {"type": "always_allow"}}},
            }),
        );
        let (status, reply) = gateway.post("/v1/messages", None, body.clone()).await?;
        ensure!(
            status == 200 && reply["stop_reason"] == "tool_use",
            "{reply}"
        );
        ensure!(
            types(&reply["content"]) == ["mcp_tool_use", "mcp_tool_use", "mcp_tool_result"],
            "{reply}"
        );
        ensure!(
            reply["content"][1]["evaluated_permission"] == "ask"
                && reply["content"][0].get("evaluated_permission").is_none(),
            "{reply}"
        );

        let allow =
            json!([{"type": "mcp_tool_confirmation", "tool_use_id": "toolu_2", "result": "allow"}]);
        let gateway = Gateway::new(vec![say("Could not delete.")], stream);
        let next = follow_up(&body, &reply, allow)?;
        let (status, done) = gateway.post("/v1/messages", None, next.clone()).await?;
        ensure!(status == 200, "{done}");
        ensure!(
            types(&done["content"]) == ["mcp_tool_result", "text"],
            "{done}"
        );
        let conversation = [
            "user find it",
            "assistant toolu_1=mcp__docs__search + toolu_2=mcp__docs__delete",
            "tool toolu_1: found \"a\"\n[image not shown: image/png] + toolu_2: disk is read-only",
        ];
        let prompts = gateway.prompts()?;
        ensure!(
            outline(&prompts[0]) == conversation,
            "{:?}",
            outline(&prompts[0])
        );
        let gateway = Gateway::new(vec![say("Bye.")], stream);
        let later = follow_up(&next, &done, json!("ok"))?;
        let (status, last) = gateway.post("/v1/messages", None, later).await?;
        ensure!(status == 200, "{last}");
        let mut expected = conversation.map(str::to_owned).to_vec();
        expected.extend([
            "assistant Could not delete.".to_owned(),
            "user ok".to_owned(),
        ]);
        let prompts = gateway.prompts()?;
        ensure!(
            outline(&prompts[0]) == expected,
            "{:?}",
            outline(&prompts[0])
        );
        ensure!(server.requests("tools/call")?.len() == 2);

        let deny = json!([{
            "type": "mcp_tool_confirmation", "tool_use_id": "toolu_2", "result": "deny",
            "deny_message": "too risky",
        }]);
        let gateway = Gateway::new(vec![say("Left alone.")], stream);
        let (status, denied) = gateway
            .post("/v1/messages", None, follow_up(&body, &reply, deny)?)
            .await?;
        ensure!(status == 200, "{denied}");
        ensure!(types(&denied["content"]) == ["text"], "{denied}");
        ensure!(server.requests("tools/call")?.len() == 2);

        let gateway = Gateway::new(Vec::new(), stream);
        let unanswered = follow_up(&body, &reply, json!("go on"))?;
        let (status, error) = gateway.post("/v1/messages", None, unanswered).await?;
        ensure!(
            status == 400
                && error["error"]["message"]
                    == "bad request: These mcp_tool_use blocks need an mcp_tool_confirmation: toolu_2",
            "{error}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_turn_with_client_calls_goes_back_to_the_client() -> Result<()> {
    for stream in [false, true] {
        let server = Server::start().await?;
        let turn = || {
            calls(vec![
                call("call_1", "mcp__docs__search", json!({"query": "a"})),
                call("call_2", "local", json!({"x": 1})),
            ])
        };
        let gateway = Gateway::new(vec![turn()], stream);
        let local = json!({"type": "function", "name": "local", "parameters": {"type": "object"}});
        let tools = json!([docs(&server, json!("never")), local]);
        let (_, reply) = gateway.responses(tools, json!("find it")).await?;
        ensure!(
            types(&reply["output"]) == ["mcp_list_tools", "mcp_call", "function_call"],
            "{reply}"
        );
        ensure!(reply["output"][2]["arguments"] == "{\"x\":1}", "{reply}");

        let mut body = connector(&server, json!({}));
        let local = json!({"name": "local", "input_schema": {"type": "object"}});
        body["tools"].as_array_mut().context("tools")?.push(local);
        let gateway = Gateway::new(vec![turn()], stream);
        let (_, reply) = gateway.post("/v1/messages", None, body.clone()).await?;
        ensure!(
            types(&reply["content"]) == ["mcp_tool_use", "tool_use"]
                && reply["stop_reason"] == "tool_use",
            "{reply}"
        );
        ensure!(server.requests("tools/call")?.len() == 1);
        let gateway = Gateway::new(vec![say("Done.")], stream);
        let result =
            json!([{"type": "tool_result", "tool_use_id": "call_2", "content": "local result"}]);
        let next = follow_up(&body, &reply, result)?;
        let (_, reply) = gateway.post("/v1/messages", None, next).await?;
        ensure!(
            types(&reply["content"]) == ["mcp_tool_result", "text"],
            "{reply}"
        );
        let prompts = gateway.prompts()?;
        ensure!(
            outline(&prompts[0])
                == [
                    "user find it",
                    "assistant call_1=mcp__docs__search + call_2=local",
                    "tool call_1: found \"a\"\n[image not shown: image/png] + call_2: local result",
                ],
            "{:?}",
            outline(&prompts[0])
        );
        ensure!(server.requests("tools/call")?.len() == 2);
    }
    Ok(())
}

#[tokio::test]
async fn limits_end_the_loop_as_each_api_does() -> Result<()> {
    for stream in [false, true] {
        let server = Server::start().await?;
        let again = |id: &str| calls(vec![call(id, "mcp__docs__search", json!({"query": "a"}))]);
        let script = vec![again("1"), again("2"), again("3"), say("Enough.")];

        // Responses has no paused state: the model must answer.
        let gateway = Gateway::new(script.clone(), stream);
        let tools = json!([docs(&server, json!("never"))]);
        let (_, reply) = gateway.responses(tools.clone(), json!("go")).await?;
        ensure!(reply["status"] == "completed", "{reply}");
        ensure!(
            types(&reply["output"]).last() == Some(&"message"),
            "{reply}"
        );
        let prompts = gateway.prompts()?;
        ensure!(prompts.len() == 4);
        ensure!(prompts[2].tool_choice.is_none());
        ensure!(prompts[3].tool_choice == Some(ToolChoice::None));
        ensure!(prompts[3].tools == prompts[2].tools);

        let gateway = Gateway::new(script.clone(), stream);
        let body = connector(&server, json!({}));
        let (_, reply) = gateway.post("/v1/messages", None, body.clone()).await?;
        ensure!(reply["stop_reason"] == "pause_turn", "{reply}");
        ensure!(
            types(&reply["content"]).last() == Some(&"mcp_tool_result"),
            "{reply}"
        );
        let gateway = Gateway::new(vec![say("Resumed.")], stream);
        let resumed = follow_up(&body, &reply, Value::Null)?;
        let (status, reply) = gateway.post("/v1/messages", None, resumed).await?;
        ensure!(status == 200, "{reply}");
        ensure!(outline(&gateway.prompts()?[0]).len() == 7);

        server
            .seen
            .lock()
            .map_err(|_| anyhow::anyhow!("poisoned"))?
            .clear();
        let two = calls(vec![
            call("1", "mcp__docs__search", json!({"query": "a"})),
            call("2", "mcp__docs__search", json!({"query": "b"})),
        ]);
        let gateway = Gateway::new(vec![two, say("Enough.")], stream);
        let body = json!({"tools": tools, "input": "go", "max_tool_calls": 1});
        let (_, reply) = gateway.post("/v1/responses", None, body).await?;
        ensure!(
            types(&reply["output"]) == ["mcp_list_tools", "mcp_call", "message"],
            "{reply}"
        );
        ensure!(server.requests("tools/call")? == [json!(["search", {"query": "a"}])]);

        // A cut-off turn may hold half a call.
        let cut = Turn(
            vec![call("1", "mcp__docs__delete", json!({}))],
            FinishReason::Length,
        );
        let gateway = Gateway::new(vec![cut], stream);
        let (_, reply) = gateway
            .post("/v1/messages", None, connector(&server, json!({})))
            .await?;
        ensure!(
            reply["stop_reason"] == "max_tokens" && reply["content"] == json!([]),
            "{reply}"
        );
        ensure!(server.requests("tools/call")?.len() == 1);
    }
    Ok(())
}

#[tokio::test]
async fn only_allowed_servers_and_tools_are_used() -> Result<()> {
    let server = Server::start().await?;
    let text = |reply: &Value| {
        reply["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    };

    // An address inside the operator's network needs the operator's consent.
    let gateway = Gateway::with(Vec::new(), false, &[], Vec::new());
    let tools = json!([docs(&server, json!("never"))]);
    let (status, reply) = gateway.responses(tools.clone(), json!("go")).await?;
    ensure!(status == 424, "{reply}");
    ensure!(
        reply["error"]["type"] == "external_connector_error"
            && text(&reply).contains("must start with https://"),
        "{reply}"
    );
    let mut private = tools.clone();
    private[0]["server_url"] = server.url.replacen("http://", "https://", 1).into();
    let (status, reply) = gateway.responses(private, json!("go")).await?;
    ensure!(
        status == 424 && text(&reply).contains("not a public address"),
        "{reply}"
    );
    let (status, reply) = gateway
        .post("/v1/messages", None, connector(&server, json!({})))
        .await?;
    ensure!(
        status == 400 && reply["error"]["type"] == "invalid_request_error",
        "{reply}"
    );
    ensure!(server.credentials()?.is_empty());

    // The operator's own servers are used by name.
    let configured = vec![(
        "files".to_owned(),
        McpTransport::Http {
            url: server.url.clone(),
            headers: [("x-operator".to_owned(), "1".to_owned())].into(),
        },
    )];
    let gateway = Gateway::with(
        vec![
            calls(vec![call("1", "mcp__mine__delete", json!({}))]),
            say("No."),
        ],
        false,
        &[],
        configured,
    );
    let mine = |name: &str| {
        json!([{
            "type": "mcp", "server_label": "mine", "server_url": format!("bitrouter:{name}"),
            "require_approval": "never", "allowed_tools": ["search"],
        }])
    };
    let (_, reply) = gateway.responses(mine("files"), json!("go")).await?;
    // The model called a tool that it was not offered.
    ensure!(
        types(&reply["output"]) == ["mcp_list_tools", "mcp_call", "message"]
            && reply["output"][1]["error"]["message"] == "The tool is not enabled",
        "{reply}"
    );
    ensure!(tool_names(&gateway.prompts()?[0]) == ["mcp__mine__search"]);
    ensure!(server.requests("tools/call")?.is_empty());
    let (status, reply) = gateway.responses(mine("other"), json!("go")).await?;
    ensure!(
        status == 424 && text(&reply).contains("no MCP server named 'other'"),
        "{reply}"
    );

    let seen = server.credentials()?.len();
    for (field, value) in [
        ("connector_id", json!("connector_gmail")),
        ("defer_loading", json!(true)),
        ("require_approval", json!("sometimes")),
        ("headers", json!({"Authorization": "Bearer other"})),
        ("surprise", json!(1)),
    ] {
        let mut tools = tools.clone();
        tools[0][field] = value;
        let gateway = Gateway::new(Vec::new(), false);
        let (status, reply) = gateway.responses(tools, json!("go")).await?;
        ensure!(status == 400, "{field}: {reply}");
    }
    for (pointer, value) in [
        ("/mcp_servers", json!([])),
        (
            "/mcp_servers/0/tool_configuration",
            json!({"enabled": true}),
        ),
        ("/tools/0/default_config", json!({"defer_loading": true})),
        ("/tools", json!([])),
    ] {
        let mut body = connector(&server, json!({"default_config": {"enabled": true}}));
        body["mcp_servers"][0]["tool_configuration"] = Value::Null;
        *body.pointer_mut(pointer).context("pointer")? = value;
        let gateway = Gateway::new(Vec::new(), false);
        let (status, reply) = gateway.post("/v1/messages", None, body).await?;
        ensure!(status == 400, "{pointer}: {reply}");
    }
    let gateway = Gateway::new(Vec::new(), false);
    for betas in [
        "mcp-client-2025-04-04",
        "mcp-client-2026-11-21,mcp-client-2026-09-15",
    ] {
        let body = connector(&server, json!({}));
        let (status, reply) = gateway.post("/v1/messages", Some(betas), body).await?;
        ensure!(status == 400, "{betas}: {reply}");
    }
    ensure!(server.credentials()?.len() == seen);
    Ok(())
}

async fn services() -> Result<Services> {
    let db = crate::db::connect("sqlite::memory:").await?;
    crate::db::run_migrations(&db).await?;
    let keys = ContinuationKeySource::fixed(ContinuationKey::from_bytes(rand::random())?);
    Ok(Services::new(db, keys, true, chrono::TimeDelta::days(30)))
}

#[tokio::test]
async fn a_response_is_continued_by_its_id() -> Result<()> {
    for stream in [false, true] {
        let server = Server::start().await?;
        let services = services().await?;
        let gateway = |script| Gateway::new(script, stream).stored(&services);
        let delete = || {
            calls(vec![
                text_block("I will."),
                call("call_1", "mcp__docs__delete", json!({"id": 1})),
            ])
        };
        let tools = json!([docs(&server, json!("always"))]);
        let first = json!({"tools": tools, "input": "clean up"});
        let (_, asked) = gateway(vec![delete()])
            .post("/v1/responses", None, first.clone())
            .await?;
        ensure!(
            types(&asked["output"]) == ["mcp_list_tools", "message", "mcp_approval_request"],
            "{asked}"
        );
        let approval = json!({
            "tools": tools, "previous_response_id": asked["id"],
            "input": [{
                "type": "mcp_approval_response", "approval_request_id": "mcpr_call_1", "approve": true,
            }],
        });
        // The same response can be continued more than once.
        for _ in 0..2 {
            let gateway = gateway(vec![say("Could not delete.")]);
            let (status, reply) = gateway
                .post("/v1/responses", None, approval.clone())
                .await?;
            ensure!(status == 200, "{reply}");
            ensure!(
                types(&reply["output"]) == ["mcp_call", "message"],
                "{reply}"
            );
        }
        let model = gateway(vec![say("Could not delete.")]);
        let (_, done) = model.post("/v1/responses", None, approval).await?;
        ensure!(server.requests("tools/list")?.len() == 1);
        ensure!(server.requests("tools/call")?.len() == 3);

        // A question without any tools still has the whole conversation.
        let model = gateway(vec![say("Bye.")]);
        let last = json!({"previous_response_id": done["id"], "input": "ok"});
        let (status, reply) = model.post("/v1/responses", None, last).await?;
        ensure!(status == 200, "{reply}");
        let prompts = model.prompts()?;
        ensure!(
            outline(&prompts[0])
                == [
                    "user clean up",
                    "assistant I will. + call_1=mcp__docs__delete",
                    "tool call_1: disk is read-only",
                    "assistant Could not delete.",
                    "user ok",
                ],
            "{:?}",
            outline(&prompts[0])
        );
        ensure!(!prompts[0].params.extra.contains_key("previous_response_id"));

        let store = &services.responses.0;
        let owner = store.owner(&HeaderMap::new()).await?.context("owner")?;
        let id = reply["id"].as_str().context("id")?;
        let (turns, _) = store.open::<Value>(&owner, id).await.context("stored")?;
        ensure!(turns.len() == 3);
        let kept = Value::from(turns).to_string();
        ensure!(
            !kept.contains(TOKEN) && !kept.contains(&server.url),
            "{kept}"
        );

        let mut unstored = first;
        unstored["store"] = false.into();
        let (_, reply) = gateway(vec![delete()])
            .post("/v1/responses", None, unstored)
            .await?;
        let id = reply["id"].as_str().context("id")?;
        ensure!(store.open::<Value>(&owner, id).await.is_none());
    }
    Ok(())
}

#[tokio::test]
async fn a_thread_waits_for_confirmations() -> Result<()> {
    for stream in [false, true] {
        let server = Server::start().await?;
        let services = services().await?;
        let gateway = |script| Gateway::new(script, stream).stored(&services);
        let mut body = connector(
            &server,
            json!({"default_config": {"permission_policy": {"type": "always_ask"}}}),
        );
        body["thread"] = json!({"type": "create"});
        let script = vec![calls(vec![call(
            "toolu_1",
            "mcp__docs__delete",
            json!({"id": 1}),
        )])];
        let (_, asked) = gateway(script)
            .post("/v1/messages", None, body.clone())
            .await?;
        ensure!(asked["stop_reason"] == "tool_use", "{asked}");
        body["thread"] = json!({"type": "continue", "previous_message_id": asked["id"]});
        body["messages"] = json!([{"role": "user", "content": [
            {"type": "mcp_tool_confirmation", "tool_use_id": "toolu_1", "result": "allow"},
        ]}]);
        body.as_object_mut().context("body")?.remove("tools");
        let model = gateway(vec![say("Could not delete.")]);
        let (status, reply) = model.post("/v1/messages", None, body).await?;
        ensure!(status == 200, "{reply}");
        ensure!(
            types(&reply["content"]) == ["mcp_tool_result", "text"],
            "{reply}"
        );
        let prompts = model.prompts()?;
        ensure!(
            outline(&prompts[0])
                == [
                    "user find it",
                    "assistant toolu_1=mcp__docs__delete",
                    "tool toolu_1: disk is read-only",
                ],
            "{:?}",
            outline(&prompts[0])
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_client_does_not_repeat_a_failed_request_that_called_a_tool() -> Result<()> {
    let server = Server::start().await?;
    let tools = json!([docs(&server, json!("always"))]);
    let request = json!({
        "type": "mcp_approval_request", "id": "mcpr_1", "server_label": "docs",
        "name": "search", "arguments": "{\"query\":\"a\"}",
    });
    let approval = json!({
        "type": "mcp_approval_response", "approval_request_id": "mcpr_1", "approve": true,
    });
    for stream in [false, true] {
        for (input, expected) in [
            (json!([request, approval]), Some("false")),
            (json!("find it"), None),
        ] {
            // The upstream fails, because its script is empty.
            let gateway = Gateway::new(Vec::new(), stream);
            let body = json!({"tools": tools, "input": input});
            let response = gateway.send("/v1/responses", None, body).await?;
            ensure!(response.status() == 500, "{}", response.status());
            let retry = response.headers().get("x-should-retry");
            ensure!(
                retry.map(|value| value.as_bytes()) == expected.map(str::as_bytes),
                "{retry:?}"
            );
        }
    }
    ensure!(server.requests("tools/call")?.len() == 2);
    Ok(())
}
