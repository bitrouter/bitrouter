//! Per-candidate tool dialects in server tool loop turns: each fallback
//! candidate gets its own adapted copy of the turn's prompt, for admission and
//! execution, and a target the adaptation excludes is skipped like an
//! admission refusal.

use std::sync::Mutex;

use super::*;
use crate::config::server_tools::sandbox::SandboxSettings;
use crate::continuation::{ContinuationKey, ContinuationKeySource};
use crate::gateway::pipeline::server_tools::approval::AllowAll;
use crate::gateway::pipeline::server_tools::config::ServerToolLoopConfig;
use crate::gateway::pipeline::server_tools::loop_controller::ServerToolLoop;
use crate::gateway::pipeline::server_tools::sandbox::audit::Audit;
use crate::gateway::pipeline::server_tools::sandbox::registry::ContainerRegistry;
use crate::gateway::pipeline::server_tools::sandbox::selection::SandboxSelectionHook;
use crate::gateway::pipeline::server_tools::sandbox::toolset::SandboxToolset;
use crate::gateway::pipeline::server_tools::toolset::ToolsetRegistry;

type TestResult = anyhow::Result<()>;

/// What one dispatched candidate received.
#[derive(Debug, Clone)]
struct Dispatch {
    target: String,
    prompt: Prompt,
    /// The request context's prompt at dispatch.
    context: Prompt,
}

/// Records every dispatch, then answers from the script.
struct Recording {
    script: MockExecutor,
    seen: Mutex<Vec<Dispatch>>,
}

impl Recording {
    fn new(script: Vec<MockResponse>) -> Arc<Self> {
        Arc::new(Self {
            script: MockExecutor::new(script),
            seen: Mutex::new(Vec::new()),
        })
    }

    fn record(&self, target: &RoutingTarget, prompt: &Prompt, ctx: &PipelineContext) -> Result<()> {
        let context = ctx.require_generation_prompt()?.clone();
        self.seen
            .lock()
            .map_err(|_| BitrouterError::internal("recording lock poisoned"))?
            .push(Dispatch {
                target: target.provider_name.clone(),
                prompt: prompt.clone(),
                context,
            });
        Ok(())
    }

    fn seen(&self) -> anyhow::Result<Vec<Dispatch>> {
        Ok(self
            .seen
            .lock()
            .map_err(|_| anyhow::anyhow!("recording lock poisoned"))?
            .clone())
    }
}

#[async_trait]
impl Executor for Recording {
    async fn execute(
        &self,
        target: &RoutingTarget,
        prompt: &Prompt,
        ctx: &PipelineContext,
    ) -> Result<ExecutionResult> {
        self.record(target, prompt, ctx)?;
        self.script.execute(target, prompt, ctx).await
    }

    async fn execute_stream(
        &self,
        target: &RoutingTarget,
        prompt: &Prompt,
        ctx: &PipelineContext,
    ) -> Result<StreamPartStream> {
        self.record(target, prompt, ctx)?;
        self.script.execute_stream(target, prompt, ctx).await
    }
}

/// Records the targets excluded before a provider attempt.
struct Exclusions(Arc<Mutex<Vec<String>>>);

#[async_trait]
impl ObserveHook for Exclusions {
    async fn after_phase(&self, _phase: Phase, _ctx: &PipelineContext) {}

    async fn on_stream_part(&self, _ctx: &StreamContext, _part: &StreamPart) {}

    async fn on_request_end(&self, _ctx: &PipelineContext, _outcome: &RequestOutcome) {}

    async fn on_conversion_excluded(
        &self,
        _ctx: &PipelineContext,
        target: &RoutingTarget,
        _report: &bitrouter_ai::conversion::conversion_report::ConversionReport,
    ) {
        if let Ok(mut excluded) = self.0.lock() {
            excluded.push(target.provider_name.clone());
        }
    }
}

fn dialect_target(name: &str, protocol: ApiProtocol, client_shell: bool) -> RoutingTarget {
    let mut target = target(name);
    target.api_protocol = protocol;
    target.compatibility.responses.client_shell = client_shell;
    target
}

fn container_shell() -> Tool {
    Tool::ProviderDefined {
        id: "openai.shell".to_owned(),
        name: "shell".to_owned(),
        args: serde_json::json!({"environment": {"type": "container_auto"}}),
        provider_metadata: Default::default(),
    }
}

/// A request with a container `shell` after `history`.
fn sandbox_request(history: Vec<Message>, streamed: bool) -> PipelineRequest {
    let mut prompt = prompt();
    prompt.tools = vec![container_shell()];
    prompt.messages.extend(history);
    prompt.stream = streamed;
    PipelineRequest::new("test-model", CallerContext::new("k1", "u1"), prompt)
}

fn tool_call(name: &str, provider_metadata: ProviderMetadata) -> Message {
    Message {
        prefix: None,
        role: Role::Assistant,
        content: vec![Content::ToolCall {
            id: format!("call-{name}"),
            name: name.to_owned(),
            arguments: "{}".to_owned(),
            provider_executed: false,
            dynamic: false,
            provider_metadata,
        }],
    }
}

fn answer(streamed: bool) -> MockResponse {
    if streamed {
        MockResponse::Stream(vec![
            StreamPart::TextDelta {
                text: "done".to_owned(),
            },
            StreamPart::Finish {
                reason: FinishReason::Stop,
            },
        ])
    } else {
        MockResponse::Generate(GenerateResult {
            content: vec![Content::Text {
                text: "done".to_owned(),
                provider_metadata: Default::default(),
            }],
            usage: Some(Usage {
                prompt_tokens: 3,
                completion_tokens: 2,
                ..Default::default()
            }),
            finish_reason: Some(FinishReason::Stop),
            response_id: Some("resp_1".to_owned()),
            stop_details: None,
            provider_metadata: Default::default(),
        })
    }
}

fn sandbox_settings() -> anyhow::Result<SandboxSettings> {
    Ok(serde_saphyr::from_str(
        "driver: {kind: docker, image: unused}\nnetwork: none\n",
    )?)
}

fn keys() -> anyhow::Result<ContinuationKeySource> {
    Ok(ContinuationKeySource::fixed(ContinuationKey::from_bytes(
        [7; 32],
    )?))
}

/// A pipeline with an emulating sandbox over `chain`.
fn sandbox_pipeline(
    chain: Vec<RoutingTarget>,
    executor: Arc<Recording>,
    excluded: Arc<Mutex<Vec<String>>>,
) -> anyhow::Result<Arc<Pipeline>> {
    let settings = sandbox_settings()?;
    // No call runs, so the registry needs no database and no Docker.
    let registry = Arc::new(ContainerRegistry::from_settings(
        sea_orm::DatabaseConnection::default(),
        keys()?,
        &settings,
    ));
    Ok(pipeline_over(
        chain, executor, excluded, registry, &settings,
    ))
}

/// A pipeline over `chain` whose sandbox containers come from `registry`.
fn pipeline_over(
    chain: Vec<RoutingTarget>,
    executor: Arc<Recording>,
    excluded: Arc<Mutex<Vec<String>>>,
    registry: Arc<ContainerRegistry>,
    settings: &SandboxSettings,
) -> Arc<Pipeline> {
    let toolset = SandboxToolset::new(registry.clone(), settings, Audit::default());
    let rt = Arc::new(StaticRoutingTable::new());
    rt.insert("test-model", chain);
    pipeline_with(rt, executor, |b| {
        b.pre_resolution_hook(SandboxSelectionHook::new(settings, registry))
            .server_tool_loop(Arc::new(ServerToolLoop::new(
                ToolsetRegistry::new(vec![Arc::new(toolset)]),
                ServerToolLoopConfig::default(),
                Arc::new(AllowAll),
            )))
            .observe_hook(Exclusions(excluded));
    })
}

/// Run `request` and collect the answer text.
async fn run(pipeline: Arc<Pipeline>, request: PipelineRequest) -> Result<String> {
    if !request
        .input
        .generation_prompt()
        .is_some_and(|prompt| prompt.stream)
    {
        let response = pipeline.execute(request).await?;
        return Ok(response
            .result
            .generation()
            .into_iter()
            .flat_map(|result| &result.content)
            .filter_map(|content| match content {
                Content::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect());
    }
    let mut stream = pipeline.execute_stream(request).await?;
    let mut text = String::new();
    while let Some(part) = stream.next().await {
        if let StreamPart::TextDelta { text: delta } = part? {
            text.push_str(&delta);
        }
    }
    Ok(text)
}

fn names(prompt: &Prompt) -> Vec<String> {
    prompt
        .tools
        .iter()
        .map(|tool| match tool {
            Tool::Function { name, .. } => format!("function {name}"),
            Tool::ProviderDefined { id, .. } => id.clone(),
        })
        .collect()
}

#[tokio::test]
async fn an_excluded_candidate_falls_through_to_the_next_dialect() -> TestResult {
    for streamed in [false, true] {
        // An earlier `bash` call pins a bash dialect: the native OpenAI
        // target is excluded and the Chat target serves the turn.
        let executor = Recording::new(vec![answer(streamed)]);
        let excluded = Arc::new(Mutex::new(Vec::new()));
        let pipeline = sandbox_pipeline(
            vec![
                dialect_target("a-responses", ApiProtocol::Responses, true),
                dialect_target("b-chat", ApiProtocol::ChatCompletions, false),
            ],
            executor.clone(),
            excluded.clone(),
        )?;
        let request = sandbox_request(vec![tool_call("bash", ProviderMetadata::new())], streamed);
        assert_eq!(run(pipeline, request).await?, "done", "streamed={streamed}");

        let seen = executor.seen()?;
        let [dispatch] = seen.as_slice() else {
            anyhow::bail!("streamed={streamed}: expected one dispatch, got {seen:?}");
        };
        assert_eq!(dispatch.target, "b-chat");
        assert_eq!(
            names(&dispatch.prompt),
            ["function bash", "function str_replace_based_edit_tool"],
            "streamed={streamed}"
        );
        // The context keeps the prompt the loop turn started from: the
        // client's hosted `shell` (non-streaming) or the loop's portable
        // tools (streaming), never this candidate's dialect.
        let expected_context = if streamed {
            vec![
                "function shell",
                "function apply_patch",
                "function bash",
                "function str_replace_based_edit_tool",
            ]
        } else {
            vec!["openai.shell"]
        };
        assert_eq!(
            names(&dispatch.context),
            expected_context,
            "streamed={streamed}"
        );
        assert_eq!(
            *excluded
                .lock()
                .map_err(|_| anyhow::anyhow!("exclusions lock poisoned"))?,
            ["a-responses"],
            "streamed={streamed}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn each_fallback_candidate_gets_its_own_dialect() -> TestResult {
    for streamed in [false, true] {
        let executor = Recording::new(vec![
            MockResponse::Error(BitrouterError::UpstreamUnavailable),
            answer(streamed),
        ]);
        let pipeline = sandbox_pipeline(
            vec![
                dialect_target("a-responses", ApiProtocol::Responses, true),
                dialect_target("b-messages", ApiProtocol::Messages, false),
            ],
            executor.clone(),
            Arc::new(Mutex::new(Vec::new())),
        )?;
        assert_eq!(
            run(pipeline, sandbox_request(Vec::new(), streamed)).await?,
            "done",
            "streamed={streamed}"
        );
        let dispatched: Vec<(String, Vec<String>)> = executor
            .seen()?
            .iter()
            .map(|dispatch| (dispatch.target.clone(), names(&dispatch.prompt)))
            .collect();
        assert_eq!(
            dispatched,
            [
                (
                    "a-responses".to_owned(),
                    vec!["openai.shell".to_owned(), "openai.apply_patch".to_owned()]
                ),
                (
                    "b-messages".to_owned(),
                    vec![
                        "function bash".to_owned(),
                        "function str_replace_based_edit_tool".to_owned()
                    ]
                ),
            ],
            "streamed={streamed}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_chain_the_adaptation_excludes_entirely_is_a_400() -> TestResult {
    for streamed in [false, true] {
        // A native `shell_call` pins the native OpenAI dialect, which neither
        // target speaks.
        let executor = Recording::new(Vec::new());
        let pipeline = sandbox_pipeline(
            vec![
                dialect_target("b-chat", ApiProtocol::ChatCompletions, false),
                dialect_target("c-messages", ApiProtocol::Messages, false),
            ],
            executor.clone(),
            Arc::new(Mutex::new(Vec::new())),
        )?;
        let shell_call = ProviderMetadata::from([(
            "openai".to_owned(),
            serde_json::json!({"type": "shell_call", "item": {"environment": null}}),
        )]);
        let request = sandbox_request(vec![tool_call("shell", shell_call)], streamed);
        match run(pipeline, request).await {
            Err(error @ BitrouterError::Incompatible { .. }) => {
                assert_eq!(error.status(), 400, "streamed={streamed}");
            }
            other => anyhow::bail!("streamed={streamed}: expected a 400, got {other:?}"),
        }
        assert!(executor.seen()?.is_empty(), "streamed={streamed}");
    }
    Ok(())
}

#[tokio::test]
async fn without_a_sandbox_a_hosted_shell_passes_through() -> TestResult {
    // No sandbox: no selection hook and no sandbox toolset, so the request
    // delegates to the vendor's container unchanged.
    let executor = Recording::new(vec![answer(false)]);
    let rt = Arc::new(StaticRoutingTable::new());
    rt.insert(
        "test-model",
        vec![dialect_target("a-responses", ApiProtocol::Responses, true)],
    );
    let pipeline = pipeline_with(rt, executor.clone(), |b| {
        b.server_tool_loop(search_server_tool_loop());
    });
    let request = sandbox_request(Vec::new(), false);
    assert_eq!(run(pipeline, request).await?, "done");
    let seen = executor.seen()?;
    let [dispatch] = seen.as_slice() else {
        anyhow::bail!("expected one dispatch, got {seen:?}");
    };
    assert_eq!(names(&dispatch.prompt), ["openai.shell", "function search"]);
    assert_eq!(dispatch.prompt.tools.first(), Some(&container_shell()));
    Ok(())
}

/// The upstream's `shell` function call `call_sh`, running `command`.
fn shell_call(command: &str, streamed: bool) -> MockResponse {
    let arguments = serde_json::json!({
        "commands": [command],
        "timeout_ms": null,
        "max_output_length": null
    })
    .to_string();
    if streamed {
        return MockResponse::Stream(vec![
            StreamPart::ToolCallDelta {
                id: "call_sh".to_owned(),
                name: Some("shell".to_owned()),
                arguments,
                provider_metadata: ProviderMetadata::new(),
            },
            StreamPart::Finish {
                reason: FinishReason::ToolCalls,
            },
        ]);
    }
    MockResponse::Generate(GenerateResult {
        content: vec![Content::ToolCall {
            id: "call_sh".to_owned(),
            name: "shell".to_owned(),
            arguments,
            provider_executed: false,
            dynamic: false,
            provider_metadata: ProviderMetadata::new(),
        }],
        usage: Some(Usage {
            prompt_tokens: 3,
            completion_tokens: 2,
            ..Default::default()
        }),
        finish_reason: Some(FinishReason::ToolCalls),
        response_id: Some("resp_0".to_owned()),
        stop_details: None,
        provider_metadata: Default::default(),
    })
}

/// The spec's "No re-execution" rule: a command that ran is never run
/// again. When a later turn's first candidate fails, the fallback continues
/// from the recorded result.
#[tokio::test]
async fn a_fallback_reuses_a_sandbox_result_without_running_it_again() -> TestResult {
    use crate::gateway::pipeline::server_tools::sandbox::fake::{Commands, FakeDriver};

    for streamed in [false, true] {
        let db = crate::db::connect("sqlite::memory:").await?;
        crate::db::run_migrations(&db).await?;
        let settings = sandbox_settings()?;
        let driver = Arc::new(FakeDriver::with_commands(Commands::Quick));
        let registry = Arc::new(ContainerRegistry::new(
            db,
            driver.clone(),
            "fake",
            keys()?,
            &settings,
        ));
        // Turn 1: `a` calls the sandbox. Turn 2: `a` fails, and `b`, of the
        // same dialect, answers.
        let executor = Recording::new(vec![
            shell_call("echo once", streamed),
            MockResponse::Error(BitrouterError::UpstreamUnavailable),
            answer(streamed),
        ]);
        let pipeline = pipeline_over(
            vec![
                dialect_target("a-responses", ApiProtocol::Responses, false),
                dialect_target("b-responses", ApiProtocol::Responses, false),
            ],
            executor.clone(),
            Arc::new(Mutex::new(Vec::new())),
            registry,
            &settings,
        );
        assert_eq!(
            run(pipeline, sandbox_request(Vec::new(), streamed)).await?,
            "done",
            "streamed={streamed}"
        );

        let ran = driver.ran();
        assert_eq!(
            ran.iter().filter(|command| *command == "echo once").count(),
            1,
            "streamed={streamed}: {ran:?}"
        );
        let seen = executor.seen()?;
        let targets: Vec<&str> = seen
            .iter()
            .map(|dispatch| dispatch.target.as_str())
            .collect();
        assert_eq!(
            targets,
            ["a-responses", "a-responses", "b-responses"],
            "streamed={streamed}"
        );
        // The fallback receives the call with the result recorded in turn 1.
        let fallback = seen
            .last()
            .ok_or_else(|| anyhow::anyhow!("streamed={streamed}: no dispatch"))?;
        let exchanged: Vec<String> = fallback
            .prompt
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(|content| match content {
                Content::ToolCall { id, name, .. } => Some(format!("call {id} {name}")),
                Content::ToolResult {
                    call_id, output, ..
                } => Some(format!("result {call_id} {output:?}")),
                _ => None,
            })
            .collect();
        assert_eq!(
            exchanged,
            [
                "call call_sh shell",
                "result call_sh Text { value: \"[no output]\" }"
            ],
            "streamed={streamed}"
        );
    }
    Ok(())
}
