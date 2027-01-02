//! A nested completion that nobody waits for any more still runs to its end
//! and settles, because the provider bills it. So none may start once the
//! call that wants it is over.

use super::*;
use crate::gateway::pipeline::server_tools::approval::AllowAll;
use crate::gateway::pipeline::server_tools::classify::RouterCall;
use crate::gateway::pipeline::server_tools::config::ServerToolLoopConfig;
use crate::gateway::pipeline::server_tools::declarations::{
    ServerToolDeclarations, declarations_plugin_id,
};
use crate::gateway::pipeline::server_tools::fusion::FusionToolset;
use crate::gateway::pipeline::server_tools::fusion::config::{
    FusionConfig, JudgeSpec, PanelMemberSpec,
};
use crate::gateway::pipeline::server_tools::loop_controller::ServerToolLoop;
use crate::gateway::pipeline::server_tools::nested::{
    NestedRequest, NestedRunner, PipelineNestedRunner,
};
use crate::gateway::pipeline::server_tools::toolset::{
    HostTasks, RouterToolset, ToolContext, ToolsetRegistry,
};
use tokio_util::task::TaskTracker;

/// A nested pipeline whose model answers when `gate` opens.
struct Nested {
    runner: PipelineNestedRunner,
    gate: Arc<tokio::sync::Notify>,
    settled: Arc<std::sync::Mutex<Vec<(u64, u64)>>>,
}

fn nested() -> Nested {
    let gate = Arc::new(tokio::sync::Notify::new());
    let settled = Arc::new(std::sync::Mutex::new(Vec::new()));
    let pipeline = pipeline_with(
        routing_table(&["openai"]),
        Arc::new(GatedExecutor {
            gate: gate.clone(),
            usage: (7, 11),
        }),
        |b| {
            b.settlement_recorder(UsageCapturingRecorder(settled.clone()));
        },
    );
    Nested {
        runner: PipelineNestedRunner::new(pipeline),
        gate,
        settled,
    }
}

fn question() -> NestedRequest {
    NestedRequest {
        model: "test-model".into(),
        system: None,
        user: "hi".into(),
        tools: Vec::new(),
        response_format: None,
    }
}

/// A tool that asks the nested model.
struct Ask {
    runner: PipelineNestedRunner,
    called: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl RouterToolset for Ask {
    async fn list_tools(&self, _: &ToolContext) -> Result<Vec<Tool>> {
        Ok(vec![Tool::Function {
            name: "ask".into(),
            description: None,
            parameters: serde_json::json!({ "type": "object" }),
            strict: None,
            provider_metadata: Default::default(),
        }])
    }

    async fn call_tool(&self, _: &str, _: &str, ctx: &ToolContext) -> Result<ToolResultOutput> {
        self.called.notify_one();
        let value = match self.runner.run(question(), ctx).await {
            Ok(outcome) => outcome.text,
            Err(error) => error,
        };
        Ok(ToolResultOutput::Text { value })
    }

    fn owns(&self, name: &str) -> bool {
        name == "ask"
    }
}

#[tokio::test]
async fn a_cancelled_nested_completion_still_settles() {
    let nested = nested();
    let called = Arc::new(tokio::sync::Notify::new());
    let server_loop = Arc::new(ServerToolLoop::new(
        ToolsetRegistry::new(vec![Arc::new(Ask {
            runner: nested.runner,
            called: called.clone(),
        })]),
        ServerToolLoopConfig::default(),
        Arc::new(AllowAll),
    ));
    let asks = MockResponse::Generate(GenerateResult {
        content: vec![Content::ToolCall {
            id: "c1".into(),
            name: "ask".into(),
            arguments: "{}".into(),
            provider_executed: false,
            dynamic: false,
            provider_metadata: Default::default(),
        }],
        usage: None,
        finish_reason: Some(FinishReason::ToolCalls),
        response_id: None,
        stop_details: None,
        provider_metadata: Default::default(),
    });
    let pipeline = pipeline_with(
        routing_table(&["openai"]),
        Arc::new(MockExecutor::new(vec![asks])),
        |b| {
            b.server_tool_loop(server_loop);
        },
    );

    tokio::select! {
        result = pipeline.execute(request()) => panic!("the turn ended early: {result:?}"),
        () = called.notified() => {}
    }
    assert!(nested.settled.lock().unwrap().is_empty());

    nested.gate.notify_one();
    pipeline.drain_pending_settlements().await;
    assert_eq!(*nested.settled.lock().unwrap(), vec![(7, 11)]);
}

/// Answers at once, except for the model `slow`, and records what it is asked.
struct Panel(Arc<std::sync::Mutex<Vec<String>>>);

#[async_trait]
impl Executor for Panel {
    async fn execute(
        &self,
        target: &RoutingTarget,
        prompt: &Prompt,
        ctx: &PipelineContext,
    ) -> Result<ExecutionResult> {
        self.0.lock().unwrap().push(target.service_id.clone());
        if target.service_id == "slow" {
            std::future::pending::<()>().await;
        }
        MockExecutor::always_text("an answer")
            .execute(target, prompt, ctx)
            .await
    }

    async fn execute_stream(
        &self,
        _: &RoutingTarget,
        _: &Prompt,
        _: &PipelineContext,
    ) -> Result<StreamPartStream> {
        Err(BitrouterError::internal("streaming is not used"))
    }
}

/// The slow member reaches its own limit together with the limit of the loop.
/// The judge could then start, and nobody would read what it answers.
#[tokio::test(start_paused = true)]
async fn a_tool_over_the_loops_limit_starts_no_completion() {
    let routes = StaticRoutingTable::new();
    for model in ["fast", "slow", "judge"] {
        let mut target = target("openai");
        target.service_id = model.into();
        routes.insert(model, vec![target]);
    }
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let pipeline = pipeline_with(Arc::new(routes), Arc::new(Panel(asked.clone())), |_| {});
    let fusion = FusionToolset::new(Arc::new(PipelineNestedRunner::new(pipeline)));
    let server_loop = ServerToolLoop::new(
        ToolsetRegistry::new(vec![Arc::new(fusion)]),
        ServerToolLoopConfig::default(),
        Arc::new(AllowAll),
    );

    let member = |model: &str| PanelMemberSpec {
        model: model.into(),
        tools: Vec::new(),
    };
    let declarations = ServerToolDeclarations {
        fusion: Some(FusionConfig {
            panel: vec![member("fast"), member("slow")],
            judge: JudgeSpec {
                model: "judge".into(),
            },
            synthesizer: None,
        }),
        ..Default::default()
    };
    let ctx = ToolContext::new(
        CallerContext::local(),
        [(
            declarations_plugin_id().clone(),
            serde_json::to_value(&declarations).unwrap(),
        )]
        .into(),
    );
    let call = RouterCall {
        id: "c1".into(),
        name: "fusion".into(),
        arguments: r#"{"prompt":"hi"}"#.into(),
    };

    let (output, failed) = server_loop.call_one(&call, &ctx).await;
    assert_eq!(
        output,
        ToolResultOutput::ErrorText {
            value: "tool 'fusion' timed out".into()
        }
    );
    assert!(failed);

    // A completion that had started would ask its model now.
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(*asked.lock().unwrap(), ["fast", "slow"]);
}

#[tokio::test(start_paused = true)]
async fn a_nested_completion_over_its_limit_still_settles() {
    let nested = nested();
    let tasks = TaskTracker::new();
    let ctx = ToolContext::from_pipeline(
        &PipelineContext::new(request()),
        HostTasks::new(None, tasks.clone()),
    );

    assert_eq!(
        nested.runner.run(question(), &ctx).await,
        Err("the model did not answer within 30 seconds".to_string())
    );
    assert!(nested.settled.lock().unwrap().is_empty());

    nested.gate.notify_one();
    tasks.close();
    tasks.wait().await;
    assert_eq!(*nested.settled.lock().unwrap(), vec![(7, 11)]);
}
