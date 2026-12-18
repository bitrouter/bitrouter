//! Rounds of the tool loop: ownership of native calls, native results and
//! renderings, concurrency and per-toolset limits.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::Duration;

use futures::StreamExt;

use super::*;
use crate::gateway::caller::CallerContext;
use crate::gateway::pipeline::executor::StreamPartStream;
use crate::gateway::pipeline::server_tools::approval::AllowAll;
use crate::gateway::pipeline::server_tools::stream::UpstreamStream;
use crate::gateway::pipeline::server_tools::toolset::{RouterToolset, ToolLimits};
use bitrouter_ai::types::{ApiProtocol, GenerateResult, StreamPart};

type TestResult = anyhow::Result<()>;

fn metadata(provider: &str, fields: serde_json::Value) -> ProviderMetadata {
    ProviderMetadata::from([(provider.to_owned(), fields)])
}

fn shell_call_metadata() -> ProviderMetadata {
    metadata(
        "openai",
        serde_json::json!({"type": "shell_call", "item": {}}),
    )
}

fn function(name: &str) -> Tool {
    Tool::Function {
        name: name.to_owned(),
        description: None,
        parameters: serde_json::json!({"type": "object"}),
        strict: None,
        provider_metadata: ProviderMetadata::new(),
    }
}

/// Executes native `shell_call`s and renders them as hosted items.
struct NativeShell;

#[async_trait]
impl RouterToolset for NativeShell {
    async fn list_tools(&self, _ctx: &ToolContext) -> Result<Vec<Tool>> {
        Ok(vec![function("shell")])
    }
    async fn call_tool(&self, _: &str, _: &str, _: &ToolContext) -> Result<ToolResultOutput> {
        Err(BitrouterError::internal(
            "NativeShell runs only native calls",
        ))
    }
    fn owns(&self, name: &str) -> bool {
        name == "shell"
    }
    fn owns_call(&self, name: &str, provider_metadata: &ProviderMetadata) -> bool {
        name == "shell" && *provider_metadata == shell_call_metadata()
    }
    async fn execute(&self, call: &RouterCall, _ctx: &ToolContext) -> Result<ToolExecution> {
        Ok(ToolExecution {
            output: ToolResultOutput::Json {
                value: serde_json::json!([{"stdout": format!("ran {}", call.arguments)}]),
            },
            provider_metadata: metadata("openai", serde_json::json!({"type": "shell_call_output"})),
            detail: None,
        })
    }
    fn render_call(&self, call: &RouterCall, ctx: &ToolContext) -> Option<Vec<RenderedItem>> {
        let protocol = ctx
            .client_protocol()
            .map(|protocol| format!("{protocol:?}"));
        Some(vec![RenderedItem::Call {
            id: format!("hosted-{}", call.id),
            name: "shell".into(),
            arguments: call.arguments.clone(),
            provider_metadata: metadata(
                "openai",
                serde_json::json!({"type": "shell_call", "client": protocol}),
            ),
        }])
    }
    fn render_result(
        &self,
        call: &RouterCall,
        execution: &ToolExecution,
        _ctx: &ToolContext,
    ) -> Vec<RenderedItem> {
        vec![RenderedItem::Result {
            call_id: format!("hosted-{}", call.id),
            tool_name: Some("shell".into()),
            output: execution.output.clone(),
            provider_metadata: metadata("openai", serde_json::json!({"type": "shell_call_output"})),
        }]
    }
}

/// A default toolset whose calls sleep and record when they start and end.
struct Timed {
    names: Vec<&'static str>,
    sleep: Duration,
    exclusive: &'static str,
    limits: ToolLimits,
    events: Arc<Mutex<Vec<String>>>,
}

impl Timed {
    fn new(names: Vec<&'static str>, sleep: Duration) -> Self {
        Self {
            names,
            sleep,
            exclusive: "",
            limits: ToolLimits::default(),
            events: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn events(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn record(&self, event: String) {
        self.events
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(event);
    }
}

#[async_trait]
impl RouterToolset for Arc<Timed> {
    async fn list_tools(&self, _ctx: &ToolContext) -> Result<Vec<Tool>> {
        Ok(self.names.iter().map(|name| function(name)).collect())
    }
    async fn call_tool(&self, name: &str, _: &str, _: &ToolContext) -> Result<ToolResultOutput> {
        self.record(format!("start {name}"));
        tokio::time::sleep(self.sleep).await;
        self.record(format!("end {name}"));
        Ok(ToolResultOutput::Text {
            value: format!("ran {name}"),
        })
    }
    fn owns(&self, name: &str) -> bool {
        self.names.contains(&name)
    }
    fn exclusive(&self, call: &RouterCall) -> bool {
        call.name == self.exclusive
    }
    fn limits(&self) -> ToolLimits {
        self.limits
    }
}

fn tool_loop(sets: Vec<Arc<dyn RouterToolset>>, config: ServerToolLoopConfig) -> ServerToolLoop {
    ServerToolLoop::new(ToolsetRegistry::new(sets), config, Arc::new(AllowAll))
}

fn context() -> ToolContext {
    ToolContext::new(CallerContext::local(), Default::default()).for_client(ApiProtocol::Responses)
}

fn prompt() -> Prompt {
    Prompt {
        model: "m".into(),
        system: None,
        system_provider_metadata: ProviderMetadata::new(),
        messages: vec![Message::text(Role::User, "hi")],
        tools: Vec::new(),
        params: Default::default(),
        response_format: None,
        tool_choice: None,
        stream: false,
    }
}

fn call(id: &str, name: &str, provider_metadata: ProviderMetadata) -> Content {
    Content::ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: "\"ls\"".into(),
        provider_executed: false,
        dynamic: false,
        provider_metadata,
    }
}

fn router_call(name: &str) -> RouterCall {
    RouterCall {
        id: format!("{name}-id"),
        name: name.into(),
        arguments: "{}".into(),
        provider_metadata: ProviderMetadata::new(),
    }
}

fn text(value: &str) -> Content {
    Content::Text {
        text: value.into(),
        provider_metadata: ProviderMetadata::new(),
    }
}

fn turn(content: Vec<Content>, finish: FinishReason) -> ExecutionResult {
    ExecutionResult {
        provider_id: "p".into(),
        model_id: "m".into(),
        account_label: None,
        result: (GenerateResult {
            content,
            usage: None,
            finish_reason: Some(finish),
            response_id: None,
            stop_details: None,
            provider_metadata: ProviderMetadata::new(),
        })
        .into(),
        request_duration_ms: 0,
        upstream_duration_ms: None,
        server_tool_calls: Vec::new(),
    }
}

/// Replays canned turns and records the prompts it received.
struct Scripted {
    turns: Mutex<VecDeque<ExecutionResult>>,
    prompts: Mutex<Vec<Prompt>>,
}

impl Scripted {
    fn new(turns: Vec<ExecutionResult>) -> Self {
        Self {
            turns: Mutex::new(turns.into()),
            prompts: Mutex::new(Vec::new()),
        }
    }

    fn prompts(&self) -> Vec<Prompt> {
        self.prompts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

#[async_trait]
impl UpstreamTurn for Scripted {
    async fn run(
        &self,
        prompt: &Prompt,
        _: &std::collections::BTreeSet<String>,
    ) -> Result<ExecutionResult> {
        self.prompts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(prompt.clone());
        self.turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()
            .ok_or_else(|| BitrouterError::internal("no scripted turn left"))
    }
}

fn content(result: &ExecutionResult) -> Vec<Content> {
    result
        .result
        .generation()
        .map(|generation| generation.content.clone())
        .unwrap_or_default()
}

/// The tool-result message the second upstream turn received.
fn fed_back(upstream: &Scripted) -> Vec<Content> {
    upstream
        .prompts()
        .get(1)
        .and_then(|prompt| prompt.messages.last().cloned())
        .map(|message| message.content)
        .unwrap_or_default()
}

#[tokio::test]
async fn a_native_call_runs_with_a_native_result_and_its_rendered_round_is_kept() -> TestResult {
    let tool_loop = tool_loop(vec![Arc::new(NativeShell)], ServerToolLoopConfig::default());
    let upstream = Scripted::new(vec![
        turn(
            vec![text("running"), call("c1", "shell", shell_call_metadata())],
            FinishReason::ToolCalls,
        ),
        turn(vec![text("done")], FinishReason::Stop),
    ]);
    let outcome = tool_loop
        .run_with_provenance(&prompt(), &context(), &upstream)
        .await?;

    let fed_back = fed_back(&upstream);
    assert!(
        matches!(&fed_back[..], [Content::ToolResult { call_id, provider_metadata, .. }]
            if call_id == "c1" && provider_metadata["openai"]["type"] == "shell_call_output"),
        "{fed_back:?}"
    );
    let content = content(&outcome.result);
    assert_eq!(content.len(), 4, "{content:?}");
    assert_eq!(content[0], text("running"));
    assert!(
        matches!(&content[1], Content::ToolCall { id, provider_executed: true, provider_metadata, .. }
        if id == "hosted-c1" && provider_metadata["openai"]["client"] == "Responses")
    );
    assert!(matches!(&content[2], Content::ToolResult { call_id, .. } if call_id == "hosted-c1"));
    assert_eq!(content[3], text("done"));
    Ok(())
}

#[tokio::test]
async fn a_native_call_no_toolset_owns_is_handed_back() -> TestResult {
    let timed = Arc::new(Timed::new(vec!["search"], Duration::ZERO));
    let tool_loop = tool_loop(
        vec![Arc::new(timed.clone())],
        ServerToolLoopConfig::default(),
    );
    let custom = metadata("openai", serde_json::json!({"type": "custom_tool_call"}));
    let upstream = Scripted::new(vec![turn(
        vec![call("c1", "search", custom.clone())],
        FinishReason::ToolCalls,
    )]);
    let outcome = tool_loop
        .run_with_provenance(&prompt(), &context(), &upstream)
        .await?;
    assert_eq!(upstream.prompts().len(), 1);
    assert!(timed.events().is_empty());
    assert_eq!(content(&outcome.result), [call("c1", "search", custom)]);
    Ok(())
}

#[tokio::test]
async fn a_gemini_signed_router_call_runs() -> TestResult {
    let timed = Arc::new(Timed::new(vec!["search"], Duration::ZERO));
    let tool_loop = tool_loop(
        vec![Arc::new(timed.clone())],
        ServerToolLoopConfig::default(),
    );
    let signed = metadata("google", serde_json::json!({"thoughtSignature": "sig"}));
    let upstream = Scripted::new(vec![
        turn(vec![call("c1", "search", signed)], FinishReason::ToolCalls),
        turn(vec![text("done")], FinishReason::Stop),
    ]);
    let outcome = tool_loop
        .run_with_provenance(&prompt(), &context(), &upstream)
        .await?;
    assert_eq!(timed.events(), ["start search", "end search"]);
    // A default toolset does not render, so its round stays out.
    assert_eq!(content(&outcome.result), [text("done")]);
    Ok(())
}

#[tokio::test]
async fn calls_run_concurrently_and_an_exclusive_call_runs_alone() {
    let mut timed = Timed::new(vec!["a", "b", "x", "c"], Duration::from_millis(50));
    timed.exclusive = "x";
    let timed = Arc::new(timed);
    let tool_loop = tool_loop(
        vec![Arc::new(timed.clone())],
        ServerToolLoopConfig::default(),
    );
    let calls: Vec<RouterCall> = ["a", "b", "x", "c"].into_iter().map(router_call).collect();
    let results = tool_loop.execute_round(&calls, &context()).await;

    let outputs: Vec<&ToolResultOutput> = results
        .iter()
        .map(|(execution, _)| &execution.output)
        .collect();
    assert_eq!(
        outputs,
        ["a", "b", "x", "c"]
            .map(|name| ToolResultOutput::Text {
                value: format!("ran {name}")
            })
            .iter()
            .collect::<Vec<_>>()
    );
    let events = timed.events();
    let at = |event: &str| events.iter().position(|recorded| recorded == event);
    // `a` and `b` overlap; `x` waits for both and finishes before `c` starts.
    assert!(at("start b") < at("end a"), "{events:?}");
    assert!(
        at("end a") < at("start x") && at("end b") < at("start x"),
        "{events:?}"
    );
    assert!(at("end x") < at("start c"), "{events:?}");
}

#[tokio::test]
async fn a_toolsets_limits_replace_the_loop_bounds() {
    let config = ServerToolLoopConfig {
        tool_timeout: Duration::from_millis(50),
        total_budget: Duration::ZERO,
        ..ServerToolLoopConfig::default()
    };
    let short = Arc::new(Timed::new(vec!["short"], Duration::from_millis(150)));
    let mut long = Timed::new(vec!["long"], Duration::from_millis(150));
    long.limits = ToolLimits {
        tool_timeout: Some(Duration::from_secs(5)),
        total_budget: Some(Duration::from_secs(60)),
    };
    let long = Arc::new(long);
    let tool_loop = tool_loop(vec![Arc::new(short), Arc::new(long)], config);

    let (timed_out, error) = tool_loop.call_one(&router_call("short"), &context()).await;
    assert!(error);
    assert_eq!(
        timed_out.output,
        ToolResultOutput::ErrorText {
            value: "tool 'short' timed out".into()
        }
    );
    let (finished, error) = tool_loop.call_one(&router_call("long"), &context()).await;
    assert!(!error);
    assert_eq!(
        finished.output,
        ToolResultOutput::Text {
            value: "ran long".into()
        }
    );
    let minute = Duration::from_secs(60);
    assert_eq!(
        tool_loop.round_budget(&[router_call("short")], Duration::ZERO),
        Duration::ZERO
    );
    assert_eq!(
        tool_loop.round_budget(&[router_call("long")], Duration::ZERO),
        minute
    );
    // A later round of `short` keeps the budget `long` used.
    assert_eq!(
        tool_loop.round_budget(&[router_call("short")], minute),
        minute
    );
}

/// Replays canned streamed turns and records the prompts it received.
struct ScriptedStream {
    turns: Mutex<VecDeque<Vec<StreamPart>>>,
    prompts: Mutex<Vec<Prompt>>,
}

#[async_trait]
impl UpstreamStream for ScriptedStream {
    async fn run(
        &self,
        prompt: &Prompt,
        _: &std::collections::BTreeSet<String>,
    ) -> Result<StreamPartStream> {
        self.prompts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(prompt.clone());
        let parts = self
            .turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()
            .ok_or_else(|| BitrouterError::internal("no scripted turn left"))?;
        Ok(Box::pin(futures::stream::iter(parts.into_iter().map(Ok))))
    }
}

async fn stream_turns(
    tool_loop: ServerToolLoop,
    turns: Vec<Vec<StreamPart>>,
) -> anyhow::Result<(Vec<StreamPart>, Vec<Prompt>)> {
    stream_turns_for(tool_loop, &prompt(), turns).await
}

/// [`stream_turns`] for the request `base`.
async fn stream_turns_for(
    tool_loop: ServerToolLoop,
    base: &Prompt,
    turns: Vec<Vec<StreamPart>>,
) -> anyhow::Result<(Vec<StreamPart>, Vec<Prompt>)> {
    let upstream = Arc::new(ScriptedStream {
        turns: Mutex::new(turns.into()),
        prompts: Mutex::new(Vec::new()),
    });
    let stream = Arc::new(tool_loop)
        .run_stream(base, &context(), upstream.clone())
        .await?;
    let parts = stream
        .collect::<Vec<_>>()
        .await
        .into_iter()
        .collect::<Result<Vec<_>>>()?;
    let prompts = upstream
        .prompts
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    Ok((parts, prompts))
}

fn streamed_call(name: &str, provider_metadata: ProviderMetadata) -> Vec<StreamPart> {
    vec![
        StreamPart::ToolCallDelta {
            id: "c1".into(),
            name: Some(name.into()),
            arguments: "\"ls\"".into(),
            provider_metadata,
        },
        StreamPart::Finish {
            reason: FinishReason::ToolCalls,
        },
    ]
}

fn streamed_answer() -> Vec<StreamPart> {
    vec![
        StreamPart::TextDelta {
            text: "done".into(),
        },
        StreamPart::Finish {
            reason: FinishReason::Stop,
        },
    ]
}

#[tokio::test]
async fn a_streamed_native_call_shows_its_rendering_and_feeds_back_a_native_result() -> TestResult {
    let tool_loop = tool_loop(vec![Arc::new(NativeShell)], ServerToolLoopConfig::default());
    let (parts, prompts) = stream_turns(
        tool_loop,
        vec![
            streamed_call("shell", shell_call_metadata()),
            streamed_answer(),
        ],
    )
    .await?;

    let hosted: Vec<&StreamPart> = parts
        .iter()
        .filter(|part| {
            matches!(
                part,
                StreamPart::ServerToolCall { .. } | StreamPart::ServerToolResult { .. }
            )
        })
        .collect();
    assert_eq!(hosted.len(), 2, "{parts:?}");
    assert!(
        matches!(hosted[0], StreamPart::ServerToolCall { id, dynamic: false, .. } if id == "hosted-c1")
    );
    assert!(
        matches!(hosted[1], StreamPart::ServerToolResult { call_id, dynamic: false, .. } if call_id == "hosted-c1")
    );
    let fed_back = prompts
        .get(1)
        .and_then(|prompt| prompt.messages.last().cloned())
        .map(|message| message.content)
        .unwrap_or_default();
    assert!(
        matches!(&fed_back[..], [Content::ToolResult { provider_metadata, .. }]
            if provider_metadata["openai"]["type"] == "shell_call_output"),
        "{fed_back:?}"
    );
    Ok(())
}

#[tokio::test]
async fn a_streamed_gemini_signed_router_call_runs() -> TestResult {
    let timed = Arc::new(Timed::new(vec!["search"], Duration::ZERO));
    let tool_loop = tool_loop(
        vec![Arc::new(timed.clone())],
        ServerToolLoopConfig::default(),
    );
    let signed = metadata("google", serde_json::json!({"thoughtSignature": "sig"}));
    let (parts, prompts) = stream_turns(
        tool_loop,
        vec![streamed_call("search", signed), streamed_answer()],
    )
    .await?;
    assert_eq!(timed.events(), ["start search", "end search"]);
    assert_eq!(prompts.len(), 2);
    assert!(
        parts
            .iter()
            .any(|part| matches!(part, StreamPart::ServerToolCall { dynamic: true, .. }))
    );
    Ok(())
}

/// Reports a container as response metadata, and owns no tools.
struct Container;

#[async_trait]
impl RouterToolset for Container {
    async fn list_tools(&self, _ctx: &ToolContext) -> Result<Vec<Tool>> {
        Ok(Vec::new())
    }
    async fn call_tool(&self, _: &str, _: &str, _: &ToolContext) -> Result<ToolResultOutput> {
        Err(BitrouterError::internal("Container owns no tools"))
    }
    fn owns(&self, _name: &str) -> bool {
        false
    }
    async fn response_metadata(&self, _ctx: &ToolContext) -> ProviderMetadata {
        metadata(
            "anthropic",
            serde_json::json!({"container": {"id": "container_br1", "expires_at": "2026-12-16T06:21:40Z"}}),
        )
    }
}

#[tokio::test]
async fn a_rendered_round_shows_its_calls_then_their_results() -> TestResult {
    let tool_loop = tool_loop(vec![Arc::new(NativeShell)], ServerToolLoopConfig::default());
    let upstream = Scripted::new(vec![
        turn(
            vec![
                text("running"),
                call("c1", "shell", shell_call_metadata()),
                call("c2", "shell", shell_call_metadata()),
            ],
            FinishReason::ToolCalls,
        ),
        turn(vec![text("done")], FinishReason::Stop),
    ]);
    let outcome = tool_loop
        .run_with_provenance(&prompt(), &context(), &upstream)
        .await?;
    let shape: Vec<String> = content(&outcome.result)
        .iter()
        .map(|block| match block {
            Content::Text { text, .. } => text.clone(),
            Content::ToolCall { id, .. } => format!("call {id}"),
            Content::ToolResult { call_id, .. } => format!("result {call_id}"),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(
        shape,
        [
            "running",
            "call hosted-c1",
            "call hosted-c2",
            "result hosted-c1",
            "result hosted-c2",
            "done"
        ]
    );
    Ok(())
}

#[tokio::test]
async fn response_metadata_reaches_the_result_and_precedes_the_stream_terminal() -> TestResult {
    let sets =
        || -> Vec<Arc<dyn RouterToolset>> { vec![Arc::new(NativeShell), Arc::new(Container)] };
    let tool_loop_ = tool_loop(sets(), ServerToolLoopConfig::default());
    let mut answer = turn(vec![text("done")], FinishReason::Stop);
    if let Some(generation) = answer.result.generation_mut() {
        generation.provider_metadata = metadata("anthropic", serde_json::json!({"other": 1}));
    }
    let upstream = Scripted::new(vec![answer]);
    let outcome = tool_loop_
        .run_with_provenance(&prompt(), &context(), &upstream)
        .await?;
    let provider_metadata = outcome
        .result
        .result
        .generation()
        .map(|generation| generation.provider_metadata.clone())
        .unwrap_or_default();
    // Merged field by field: the upstream's own fields stay.
    assert_eq!(
        provider_metadata["anthropic"],
        serde_json::json!({
            "other": 1,
            "container": {"id": "container_br1", "expires_at": "2026-12-16T06:21:40Z"}
        })
    );

    let (parts, _) = stream_turns(
        tool_loop(sets(), ServerToolLoopConfig::default()),
        vec![
            streamed_call("shell", shell_call_metadata()),
            streamed_answer(),
        ],
    )
    .await?;
    let metadata_at: Vec<usize> = parts
        .iter()
        .enumerate()
        .filter_map(|(index, part)| {
            matches!(part, StreamPart::ResponseMetadata { .. }).then_some(index)
        })
        .collect();
    assert_eq!(metadata_at, [parts.len() - 2], "{parts:?}");
    assert!(matches!(
        parts.last(),
        Some(StreamPart::Finish {
            reason: FinishReason::Stop
        })
    ));
    Ok(())
}

#[path = "turn_tests.rs"]
mod turns;
