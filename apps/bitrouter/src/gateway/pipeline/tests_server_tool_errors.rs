//! A failed router tool call must not exclude the next loop turn's
//! candidates: only Messages can send the error status of a tool result.

use super::*;
use crate::config::mcp::McpTransport;
use crate::gateway::mcp::{
    Executor as McpExecutor, McpRequest, McpResponse, McpStreamPart, McpTarget,
    RoutingTable as McpRoutingTable, ServerSelector,
};
use crate::gateway::pipeline::server_tools::approval::AllowAll;
use crate::gateway::pipeline::server_tools::config::ServerToolLoopConfig;
use crate::gateway::pipeline::server_tools::loop_controller::ServerToolLoop;
use crate::gateway::pipeline::server_tools::mcp_toolset::McpRouterToolset;
use crate::gateway::pipeline::server_tools::toolset::ToolsetRegistry;
use futures::stream::BoxStream;

/// How the MCP server fails the model's `search` call.
#[derive(Debug, Clone, Copy)]
enum Failure {
    /// A `tools/call` result with `isError` and text content.
    ErrorText,
    /// A `tools/call` result with `isError` and other content.
    ErrorJson,
    /// The call itself fails, with no result.
    Transport,
    /// The server never answers, so the call goes on until it is cancelled.
    Silence,
}

impl Failure {
    const ALL: [Self; 4] = [
        Self::ErrorText,
        Self::ErrorJson,
        Self::Transport,
        Self::Silence,
    ];

    fn call_result(self) -> Result<serde_json::Value> {
        match self {
            Self::ErrorText => Ok(serde_json::json!({
                "isError": true,
                "content": [{"type": "text", "text": "search backend down"}],
            })),
            Self::ErrorJson => Ok(image_error()),
            Self::Transport => Err(transport_error()),
            Self::Silence => Err(BitrouterError::Cancelled),
        }
    }

    /// The result the turn after the failure sends to Messages.
    fn with_status(self) -> ToolResultOutput {
        match self {
            Self::ErrorText => ToolResultOutput::ErrorText {
                value: "search backend down".into(),
            },
            Self::ErrorJson => ToolResultOutput::ErrorJson {
                value: image_error(),
            },
            Self::Transport => ToolResultOutput::ErrorText {
                value: transport_error().to_string(),
            },
            Self::Silence => ToolResultOutput::ErrorText {
                value: "tool 'search' timed out".into(),
            },
        }
    }

    /// The result the turn after the failure sends to any other target.
    fn without_status(self) -> ToolResultOutput {
        match self.with_status() {
            ToolResultOutput::ErrorText { value } => ToolResultOutput::Text { value },
            ToolResultOutput::ErrorJson { value } => ToolResultOutput::Json { value },
            other => other,
        }
    }
}

fn image_error() -> serde_json::Value {
    serde_json::json!({
        "isError": true,
        "content": [{"type": "image", "data": "AAAA", "mimeType": "image/png"}],
    })
}

fn transport_error() -> BitrouterError {
    BitrouterError::internal("connection reset")
}

/// An MCP server with one `search` tool, whose calls fail.
struct FailingServer(Failure);

#[async_trait]
impl McpExecutor for FailingServer {
    async fn execute(&self, _: &McpTarget, request: &McpRequest) -> Result<McpResponse> {
        if request.method == "tools/list" {
            return Ok(McpResponse {
                result: serde_json::json!({"tools": [{"name": "search"}]}),
            });
        }
        if matches!(self.0, Failure::Silence) {
            request.cancel.cancelled().await;
        }
        self.0.call_result().map(|result| McpResponse { result })
    }

    async fn execute_streaming(
        &self,
        _: &McpTarget,
        _: &McpRequest,
    ) -> Result<BoxStream<'static, Result<McpStreamPart>>> {
        Err(BitrouterError::internal("streaming MCP is not used"))
    }
}

struct OneServer;

#[async_trait]
impl McpRoutingTable for OneServer {
    async fn resolve(&self, _: &ServerSelector, _: &CallerContext) -> Result<McpTarget> {
        Ok(McpTarget::Direct {
            server_name: "docs".into(),
            transport: McpTransport::Http {
                url: "http://localhost".into(),
                headers: Default::default(),
            },
        })
    }
}

/// Serves scripted turns and records the prompt each one was sent.
struct Recorded {
    inner: MockExecutor,
    prompts: std::sync::Mutex<Vec<Prompt>>,
}

impl Recorded {
    fn record(&self, prompt: &Prompt) {
        match self.prompts.lock() {
            Ok(mut prompts) => prompts.push(prompt.clone()),
            Err(poisoned) => poisoned.into_inner().push(prompt.clone()),
        }
    }

    fn prompts(&self) -> Vec<Prompt> {
        match self.prompts.lock() {
            Ok(prompts) => prompts.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }
}

#[async_trait]
impl Executor for Recorded {
    async fn execute(
        &self,
        target: &RoutingTarget,
        prompt: &Prompt,
        ctx: &PipelineContext,
    ) -> Result<ExecutionResult> {
        self.record(prompt);
        self.inner.execute(target, prompt, ctx).await
    }

    async fn execute_stream(
        &self,
        target: &RoutingTarget,
        prompt: &Prompt,
        ctx: &PipelineContext,
    ) -> Result<StreamPartStream> {
        self.record(prompt);
        self.inner.execute_stream(target, prompt, ctx).await
    }
}

fn scripted_turns(streamed: bool) -> Vec<MockResponse> {
    if streamed {
        return vec![
            MockResponse::Stream(vec![
                StreamPart::ToolCallDelta {
                    id: "c1".into(),
                    name: Some("search".into()),
                    arguments: "{}".into(),
                    provider_metadata: Default::default(),
                },
                StreamPart::Finish {
                    reason: FinishReason::ToolCalls,
                },
            ]),
            MockResponse::Stream(vec![
                StreamPart::TextDelta {
                    text: "final answer".into(),
                },
                StreamPart::Finish {
                    reason: FinishReason::Stop,
                },
            ]),
        ];
    }
    // A Responses target's final result must carry its response id.
    let mut answer = gen_result(vec![Content::Text {
        text: "final answer".into(),
        provider_metadata: Default::default(),
    }]);
    answer.response_id = Some("resp_answer".into());
    vec![
        MockResponse::Generate(gen_result(vec![router_tool_call()])),
        MockResponse::Generate(answer),
    ]
}

/// A loop with the one tool `search`, whose calls fail.
fn failing_loop(failure: Failure) -> Arc<ServerToolLoop> {
    let toolset = McpRouterToolset::new(
        Arc::new(FailingServer(failure)),
        Arc::new(OneServer),
        "docs",
        None,
    );
    Arc::new(ServerToolLoop::new(
        ToolsetRegistry::new(vec![Arc::new(toolset)]),
        ServerToolLoopConfig::default(),
        Arc::new(AllowAll),
    ))
}

/// Run a request whose MCP `search` call fails, with every turn routed to
/// one `protocol` target. Returns the tool result the next turn was sent.
async fn result_after_failure(
    protocol: ApiProtocol,
    failure: Failure,
    streamed: bool,
) -> Result<ToolResultOutput> {
    let mut upstream = target("upstream");
    upstream.api_protocol = protocol;
    let routes = Arc::new(StaticRoutingTable::new());
    routes.insert("test-model", vec![upstream]);
    let executor = Arc::new(Recorded {
        inner: MockExecutor::new(scripted_turns(streamed)),
        prompts: Default::default(),
    });
    let pipeline = pipeline_with(routes, executor.clone(), |builder| {
        builder.server_tool_loop(failing_loop(failure));
    });

    let answer = if streamed {
        let mut stream = pipeline.clone().execute_stream(stream_request()).await?;
        let mut text = String::new();
        while let Some(part) = stream.next().await {
            if let StreamPart::TextDelta { text: delta } = part? {
                text.push_str(&delta);
            }
        }
        text
    } else {
        let response = pipeline.execute(request()).await?;
        match response
            .result
            .generation()
            .map(|result| &result.content[..])
        {
            Some([Content::Text { text, .. }]) => text.clone(),
            other => {
                return Err(BitrouterError::internal(format!(
                    "unexpected final content: {other:?}"
                )));
            }
        }
    };
    pipeline.drain_pending_settlements().await;
    assert_eq!(answer, "final answer");

    let prompts = executor.prompts();
    assert_eq!(prompts.len(), 2, "one turn before the failure, one after");
    match prompts[1]
        .messages
        .last()
        .map(|message| &message.content[..])
    {
        Some(
            [
                Content::ToolResult {
                    call_id, output, ..
                },
            ],
        ) if call_id == "c1" => Ok(output.clone()),
        other => Err(BitrouterError::internal(format!(
            "unexpected last message: {other:?}"
        ))),
    }
}

/// Three rounds of calls that fail end the response, also when each call
/// fails because its time is over.
#[tokio::test(start_paused = true)]
async fn repeated_failures_stop_the_loop() -> Result<()> {
    for failure in [Failure::Transport, Failure::Silence] {
        for streamed in [false, true] {
            let mut turns: Vec<_> = (0..3)
                .flat_map(|_| scripted_turns(streamed).into_iter().take(1))
                .collect();
            turns.extend(scripted_turns(streamed).into_iter().skip(1));
            let pipeline = pipeline_with(
                routing_table(&["openai"]),
                Arc::new(MockExecutor::new(turns)),
                |builder| {
                    builder.server_tool_loop(failing_loop(failure));
                },
            );

            let mut reason = None;
            if streamed {
                let mut stream = pipeline.clone().execute_stream(stream_request()).await?;
                while let Some(part) = stream.next().await {
                    if let StreamPart::Finish { reason: last } = part? {
                        reason = Some(last);
                    }
                }
            } else {
                let response = pipeline.execute(request()).await?;
                reason = response
                    .result
                    .generation()
                    .and_then(|result| result.finish_reason.clone());
            }
            pipeline.drain_pending_settlements().await;
            assert_eq!(
                reason,
                Some(FinishReason::Other("tool_errors".into())),
                "{failure:?} streamed={streamed}"
            );
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn failed_router_call_reaches_targets_without_error_status() -> Result<()> {
    let protocols = [
        ApiProtocol::ChatCompletions,
        ApiProtocol::Responses,
        ApiProtocol::Custom("generate_content".into()),
    ];
    for protocol in protocols {
        for failure in Failure::ALL {
            for streamed in [false, true] {
                let output = result_after_failure(protocol.clone(), failure, streamed).await?;
                assert_eq!(
                    output,
                    failure.without_status(),
                    "{protocol:?} {failure:?} streamed={streamed}"
                );
            }
        }
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn failed_router_call_keeps_error_status_on_messages() -> Result<()> {
    for failure in Failure::ALL {
        for streamed in [false, true] {
            let output = result_after_failure(ApiProtocol::Messages, failure, streamed).await?;
            assert_eq!(
                output,
                failure.with_status(),
                "{failure:?} streamed={streamed}"
            );
        }
    }
    Ok(())
}
