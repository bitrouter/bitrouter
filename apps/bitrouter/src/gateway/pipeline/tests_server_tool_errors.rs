//! A failed router tool call must not exclude the next loop turn's
//! candidates: only Messages can send the error status of a tool result.

use super::*;
use crate::gateway::pipeline::server_tools::approval::AllowAll;
use crate::gateway::pipeline::server_tools::config::ServerToolLoopConfig;
use crate::gateway::pipeline::server_tools::loop_controller::ServerToolLoop;
use crate::gateway::pipeline::server_tools::toolset::{
    RouterToolset, ToolContext, ToolsetRegistry,
};

/// How the model's `search` call fails.
#[derive(Debug, Clone, Copy)]
enum Failure {
    ErrorText,
    ErrorJson,
    /// The call itself fails, with no result.
    Transport,
}

impl Failure {
    const ALL: [Self; 3] = [Self::ErrorText, Self::ErrorJson, Self::Transport];

    fn call_result(self) -> Result<ToolResultOutput> {
        match self {
            Self::Transport => Err(transport_error()),
            _ => Ok(self.with_status()),
        }
    }

    /// The result the turn after the failure sends to Messages.
    fn with_status(self) -> ToolResultOutput {
        match self {
            Self::ErrorText => ToolResultOutput::ErrorText {
                value: "search backend down".into(),
            },
            Self::ErrorJson => ToolResultOutput::ErrorJson {
                value: json_error(),
            },
            Self::Transport => ToolResultOutput::ErrorText {
                value: transport_error().to_string(),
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

fn json_error() -> serde_json::Value {
    serde_json::json!({"reason": "search backend down"})
}

fn transport_error() -> BitrouterError {
    BitrouterError::internal("connection reset")
}

/// A `search` tool whose calls fail.
struct FailingTool(Failure);

#[async_trait]
impl RouterToolset for FailingTool {
    async fn list_tools(&self, _: &ToolContext) -> Result<Vec<Tool>> {
        Ok(vec![Tool::Function {
            name: "search".into(),
            description: None,
            parameters: serde_json::json!({"type": "object"}),
            strict: None,
            provider_metadata: Default::default(),
        }])
    }

    async fn call_tool(&self, _: &str, _: &str, _: &ToolContext) -> Result<ToolResultOutput> {
        self.0.call_result()
    }

    fn owns(&self, name: &str) -> bool {
        name == "search"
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

/// Run a request whose `search` call fails, with every turn routed to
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
    let server_loop = Arc::new(ServerToolLoop::new(
        ToolsetRegistry::new(vec![Arc::new(FailingTool(failure))]),
        ServerToolLoopConfig::default(),
        Arc::new(AllowAll),
    ));
    let pipeline = pipeline_with(routes, executor.clone(), |builder| {
        builder.server_tool_loop(server_loop);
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

#[tokio::test]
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

#[tokio::test]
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
