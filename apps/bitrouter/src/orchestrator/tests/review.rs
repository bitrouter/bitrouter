//! Regression cases from independent review of the stateful server.
use super::*;
use crate::orchestrator::{
    collaboration,
    state::{Pending, ROOT, Status},
};
use std::sync::Arc;
use std::time::Duration;

#[test]
fn snapshot_reads_wait_for_the_completion_registry_lock() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let service = Arc::new(runtime(directory.path()));
    let mut run = service.prepare("a".into(), request(true))?;
    let id = run.id()?.to_owned();
    let store = service.store()?;
    let registry = service
        .active
        .lock()
        .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
    // The completion owner has not yet published a readable final snapshot.
    std::fs::write(
        store.root.join(format!("{id}.json")),
        b"incomplete publication",
    )?;
    let (started, start) = std::sync::mpsc::channel();
    let (finished, finish) = std::sync::mpsc::channel();
    let reader = service.clone();
    let identity = id.clone();
    let poller = std::thread::spawn(move || -> Result<()> {
        started.send(())?;
        finished.send(reader.load_response("a", &identity).map(|run| run.response))?;
        Ok(())
    });
    start.recv_timeout(Duration::from_secs(2))?;
    let blocked = matches!(
        finish.recv_timeout(Duration::from_millis(100)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
    );
    run.agents.get_mut(ROOT).context("missing root")?.status = Status::Idle;
    run.push(message("durable final answer"), ROOT)?;
    run.finish("completed");
    store.save(&run)?;
    drop(registry);
    poller
        .join()
        .map_err(|_| anyhow::anyhow!("poller thread failed"))??;
    ensure!(
        blocked,
        "polling read state before the completion lock was released"
    );
    let observed = finish.recv_timeout(Duration::from_secs(2))??;
    ensure!(observed == run.response, "polling replaced terminal state");
    ensure!(
        store.load("a", &id)?.response == run.response,
        "terminal state was overwritten"
    );
    Ok(())
}

#[test]
fn mailbox_updates_resolve_waits_without_releasing_pending_functions() -> Result<()> {
    for hosted in [false, true] {
        let directory = tempfile::tempdir()?;
        let service = runtime(directory.path());
        let mut run = service.prepare("a".into(), request(true))?;
        let pending = Pending {
            agent: ROOT.into(),
            name: "read_marker".into(),
            arguments: "{}".into(),
            upstream_call_id: "read".into(),
            sequence: 0,
        };
        if hosted {
            run.hosted_pending.insert("public_read".into(), pending);
        } else {
            run.pending.insert("public_read".into(), pending);
        }
        run.agents.get_mut(ROOT).context("missing root")?.status = Status::WaitingTool;
        ensure!(
            collaboration::execute(
                &mut run,
                ROOT,
                "wait_agent",
                "{}",
                "wait",
                collaboration::ExecutionContext {
                    fork_history: &[],
                    max_agents: 32,
                    key: &service.store()?.key,
                }
            )?
            .is_none(),
            "wait did not suspend"
        );
        let agent = run.agents.get_mut(ROOT).context("missing root")?;
        agent.wait_public_call = Some("public_wait".into());
        agent.mailbox.push(json!({"answer":"child result"}));
        collaboration::wake_mailboxes(&mut run, &service.store()?.key)?;
        let agent = run.agents.get(ROOT).context("missing root")?;
        ensure!(
            agent.status == Status::WaitingTool && agent.wait_call.is_none(),
            "mailbox resumed an agent with an unanswered function"
        );
        ensure!(
            agent.history.iter().any(|item| item["call_id"] == "wait"),
            "hosted wait was not resolved independently"
        );
        if !hosted {
            run.inject(vec![
                json!({"type":"function_call_output","call_id":"public_read","output":"confirmed"}),
            ])?;
            ensure!(
                run.agents[ROOT].status == Status::Ready,
                "confirmed function did not resume its agent"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn child_updates_cannot_resume_a_parent_before_its_client_function_returns() -> Result<()> {
    struct Mixed {
        release: tokio::sync::Notify,
    }
    #[async_trait]
    impl Model for Mixed {
        async fn generate(&self, request: Value) -> Result<Value> {
            if request["instructions"]
                .as_str()
                .is_some_and(|value| value.ends_with("/root/worker."))
            {
                self.release.notified().await;
                return Ok(response(vec![message("child result")]));
            }
            let history = request["input"].as_array().context("missing history")?;
            if history
                .iter()
                .any(|item| item["call_id"] == "read" && item["type"] == "function_call_output")
            {
                return Ok(response(vec![message("parent received all results")]));
            }
            ensure!(
                !history.iter().any(|item| item["call_id"] == "wait"),
                "parent resumed before its client function returned"
            );
            if history
                .iter()
                .any(|item| item["call_id"] == "spawn" && item["type"] == "function_call_output")
            {
                self.release.notify_one();
                return Ok(response(vec![
                    call("read_marker", "read", json!({})),
                    call("bitrouter__wait_agent", "wait", json!({})),
                ]));
            }
            Ok(response(vec![call(
                "bitrouter__spawn_agent",
                "spawn",
                json!({"task_name":"worker","message":"inspect","fork_turns":"none"}),
            )]))
        }
    }
    let directory = tempfile::tempdir()?;
    let service = runtime(directory.path());
    let model = Mixed {
        release: tokio::sync::Notify::new(),
    };
    let (events, mut stream) = tokio::sync::mpsc::channel(128);
    let first = tokio::time::timeout(
        Duration::from_secs(5),
        service.execute(
            service.prepare("a".into(), request(true))?,
            &model,
            Some(events),
            CancellationToken::new(),
        ),
    )
    .await??;
    ensure!(
        first["status"] == "completed",
        "parallel wait lost pending function custody: {first}"
    );
    let mut wait_events = Vec::new();
    while let Some(event) = stream.recv().await {
        if event["type"] == "response.output_item.done"
            && event["item"]["type"] == "multi_agent_call_output"
            && event["item"]["action"] == "wait_agent"
        {
            wait_events.push(event["item"].clone());
        }
    }
    ensure!(
        wait_events.len() == 1
            && first["output"]
                .as_array()
                .is_some_and(|items| items.contains(&wait_events[0])),
        "the wait-result lifecycle was missing or duplicated before handoff"
    );
    let next=service.prepare("a".into(),json!({"model":"fixture/model","previous_response_id":first["id"],"input":[{"type":"function_call_output","call_id":client_call(&first,"read_marker")?,"output":"confirmed"}]}))?;
    let result = service
        .execute(next, &model, None, CancellationToken::new())
        .await?;
    ensure!(
        result["status"] == "completed"
            && result["output"].as_array().is_some_and(|items| items
                .iter()
                .any(|item| item["content"][0]["text"] == "parent received all results")),
        "parent did not resume after client confirmation"
    );
    Ok(())
}

#[cfg(feature = "server-tools")]
mod hosted {
    use super::*;
    use crate::gateway::error::BitrouterError;
    use crate::orchestrator::server_tools::{
        approval::AllowAll,
        config::ServerToolLoopConfig,
        loop_controller::ServerToolLoop,
        toolset::{RouterToolset, ToolContext, ToolsetRegistry},
    };
    use bitrouter_ai::types::{ProviderMetadata, Tool, ToolResultOutput};

    #[derive(Clone, Copy)]
    enum Effect {
        Reply,
        Rejected,
        RejectedParams,
        Lost,
        Timeout,
    }
    struct Toolset {
        effect: Effect,
        calls: Arc<AtomicUsize>,
        advertised: bool,
    }
    #[async_trait]
    impl RouterToolset for Toolset {
        async fn list_tools(&self, _: &ToolContext) -> crate::gateway::error::Result<Vec<Tool>> {
            Ok(if self.advertised {
                vec![Tool::Function {
                    name: "effect".into(),
                    description: None,
                    parameters: json!({"type":"object","properties":{}}),
                    strict: None,
                    provider_metadata: ProviderMetadata::new(),
                }]
            } else {
                vec![]
            })
        }
        async fn call_tool(
            &self,
            _: &str,
            _: &str,
            _: &ToolContext,
        ) -> crate::gateway::error::Result<ToolResultOutput> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            match self.effect {
                Effect::Reply => Ok(ToolResultOutput::Json {
                    value: json!({"confirmed":true}),
                }),
                Effect::Rejected => Ok(ToolResultOutput::ErrorText {
                    value: "observed remote rejection".into(),
                }),
                Effect::RejectedParams => {
                    Err(BitrouterError::bad_request("confirmed invalid params"))
                }
                Effect::Lost => Err(BitrouterError::internal("reply lost after dispatch")),
                Effect::Timeout => std::future::pending().await,
            }
        }
        fn owns(&self, name: &str) -> bool {
            name == "effect"
        }
    }
    fn configured(
        root: &std::path::Path,
        effect: Effect,
        advertised: bool,
        limit: u32,
    ) -> (Runtime, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let tools = ServerToolLoop::new(
            ToolsetRegistry::new(vec![Arc::new(Toolset {
                effect,
                calls: calls.clone(),
                advertised,
            })]),
            ServerToolLoopConfig {
                max_iterations: limit,
                tool_timeout: Duration::from_millis(20),
                ..Default::default()
            },
            Arc::new(AllowAll),
        );
        (
            runtime(root).with_server_tools(Some(Arc::new(tools))),
            calls,
        )
    }
    struct Calling {
        repeating: bool,
        calls: AtomicUsize,
    }
    #[async_trait]
    impl Model for Calling {
        async fn generate(&self, request: Value) -> Result<Value> {
            let _: bitrouter_ai::protocol::responses::ResponsesRequest =
                serde_json::from_value(request.clone())?;
            let count = self.calls.fetch_add(1, Ordering::SeqCst);
            if !self.repeating
                && request["input"].as_array().is_some_and(|items| {
                    items
                        .last()
                        .is_some_and(|item| item["type"] == "function_call_output")
                })
            {
                return Ok(response(vec![message("effect reply observed")]));
            }
            Ok(response(vec![call(
                "effect",
                &format!("effect_{count}"),
                json!({}),
            )]))
        }
    }
    #[tokio::test]
    async fn unconfirmed_hosted_effects_fence_continuation_but_observed_errors_do_not() -> Result<()>
    {
        for effect in [
            Effect::Lost,
            Effect::Timeout,
            Effect::Rejected,
            Effect::RejectedParams,
        ] {
            let directory = tempfile::tempdir()?;
            let (service, calls) = configured(directory.path(), effect, true, 10);
            let model = Calling {
                repeating: false,
                calls: AtomicUsize::new(0),
            };
            let result = service
                .execute(
                    service.prepare("a".into(), request(true))?,
                    &model,
                    None,
                    CancellationToken::new(),
                )
                .await?;
            ensure!(
                calls.load(Ordering::SeqCst) == 1,
                "hosted effect was repeated"
            );
            if matches!(effect, Effect::Rejected | Effect::RejectedParams) {
                ensure!(
                    result["status"] == "completed",
                    "an observed tool error falsely required recovery: {result}"
                );
            } else {
                ensure!(
                    result["status"] == "failed" && result["error"]["code"] == "recovery_required",
                    "unknown effect was presented as confirmed: {result}"
                );
                ensure!(
                    model.calls.load(Ordering::SeqCst) == 1,
                    "a model retried an unknown effect"
                );
                ensure!(
                    !service
                        .store()?
                        .load("a", result["id"].as_str().context("missing id")?)?
                        .tool_intents
                        .is_empty(),
                    "unconfirmed intent was cleared"
                );
                ensure!(service.prepare("a".into(), json!({"model":"fixture/model","previous_response_id":result["id"],"input":[]})).is_err(), "unknown effect continuation was admitted");
            }
        }
        Ok(())
    }
    #[tokio::test]
    async fn opt_in_toolsets_leave_tool_free_stored_requests_valid() -> Result<()> {
        struct Plain;
        #[async_trait]
        impl Model for Plain {
            async fn generate(&self, request: Value) -> Result<Value> {
                let parsed: bitrouter_ai::protocol::responses::ResponsesRequest =
                    serde_json::from_value(request)?;
                ensure!(
                    parsed.tools.is_empty(),
                    "opt-in tools were advertised without a declaration"
                );
                Ok(response(vec![message("plain response")]))
            }
        }
        let directory = tempfile::tempdir()?;
        let (service, calls) = configured(directory.path(), Effect::Reply, false, 10);
        let result = service
            .execute(
                service.prepare(
                    "a".into(),
                    json!({"model":"fixture/model","store":true,"input":"hello"}),
                )?,
                &Plain,
                None,
                CancellationToken::new(),
            )
            .await?;
        ensure!(
            result["status"] == "completed" && calls.load(Ordering::SeqCst) == 0,
            "tool-free stored request failed: {result}"
        );
        Ok(())
    }
    #[tokio::test]
    async fn deployment_iteration_limits_stop_hosted_dispatch() -> Result<()> {
        for limit in [0, 1, 2] {
            let directory = tempfile::tempdir()?;
            let (mut service, calls) = configured(directory.path(), Effect::Reply, true, limit);
            service.config.max_model_calls = 4;
            let model = Calling {
                repeating: true,
                calls: AtomicUsize::new(0),
            };
            let result = service
                .execute(
                    service.prepare("a".into(), request(true))?,
                    &model,
                    None,
                    CancellationToken::new(),
                )
                .await?;
            ensure!(
                result["status"] == "failed" && result["error"]["code"] != "recovery_required",
                "iteration cap was misclassified: {result}"
            );
            ensure!(
                calls.load(Ordering::SeqCst) == limit as usize,
                "deployment tool cap was bypassed"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn parallel_hosted_calls_share_one_deployment_round() -> Result<()> {
        struct Parallel;
        #[async_trait]
        impl Model for Parallel {
            async fn generate(&self, request: Value) -> Result<Value> {
                if request["input"].as_array().is_some_and(|items| {
                    items
                        .iter()
                        .any(|item| item["type"] == "function_call_output")
                }) {
                    return Ok(response(vec![message("both effects observed")]));
                }
                Ok(response(vec![
                    call("effect", "one", json!({})),
                    call("effect", "two", json!({})),
                ]))
            }
        }
        let directory = tempfile::tempdir()?;
        let (service, calls) = configured(directory.path(), Effect::Reply, true, 1);
        let result = service
            .execute(
                service.prepare("a".into(), request(true))?,
                &Parallel,
                None,
                CancellationToken::new(),
            )
            .await?;
        ensure!(
            result["status"] == "completed" && calls.load(Ordering::SeqCst) == 2,
            "parallel calls consumed multiple rounds: {result}"
        );
        Ok(())
    }
    #[tokio::test]
    async fn stored_continuations_retain_the_hosted_round_allowance() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let (service, calls) = configured(directory.path(), Effect::Reply, true, 1);
        let model = Calling {
            repeating: false,
            calls: AtomicUsize::new(0),
        };
        let first = service
            .execute(
                service.prepare("a".into(), request(true))?,
                &model,
                None,
                CancellationToken::new(),
            )
            .await?;
        ensure!(
            first["status"] == "completed",
            "first round failed: {first}"
        );
        let next = service.prepare("a".into(), json!({"model":"fixture/model","previous_response_id":first["id"],"input":"repeat the effect"}))?;
        let result = service
            .execute(next, &model, None, CancellationToken::new())
            .await?;
        ensure!(
            result["status"] == "failed" && calls.load(Ordering::SeqCst) == 1,
            "continuation replenished the deployment allowance: {result}"
        );
        Ok(())
    }
}

#[tokio::test]
async fn shared_scheduler_bounds_reads_and_serializes_unknown_effects() -> Result<()> {
    use crate::orchestrator::scheduler::{Effect, Scheduler};
    use futures::poll;
    let scheduler = Scheduler::new(&OrchestratorConfig {
        max_concurrent_models: 1,
        max_concurrent_tools: 2,
        ..Default::default()
    });
    let model = scheduler.model_slot().await?;
    let mut nested_model = Box::pin(scheduler.model_slot());
    ensure!(
        poll!(&mut nested_model).is_pending(),
        "nested models escaped the shared model limit"
    );
    let first = scheduler.tool_slot(Effect::ReadOnly).await?;
    let second = scheduler.tool_slot(Effect::ReadOnly).await?;
    let mut third = Box::pin(scheduler.tool_slot(Effect::ReadOnly));
    ensure!(poll!(&mut third).is_pending(), "tool limit was exceeded");
    drop(first);
    let third = third.await?;
    let mut write = Box::pin(scheduler.tool_slot(Effect::Exclusive));
    ensure!(
        poll!(&mut write).is_pending(),
        "unknown effects overlapped reads"
    );
    drop(second);
    ensure!(
        poll!(&mut write).is_pending(),
        "write began before every read completed"
    );
    drop(third);
    let write = write.await?;
    let mut read = Box::pin(scheduler.tool_slot(Effect::ReadOnly));
    ensure!(poll!(&mut read).is_pending(), "read overlapped a write");
    drop(write);
    let _read = read.await?;
    drop(model);
    let _nested = nested_model.await?;
    Ok(())
}

#[cfg(feature = "server-tools")]
#[tokio::test]
async fn safe_tools_overlap_each_other_and_a_model_without_early_resume() -> Result<()> {
    use crate::orchestrator::scheduler::Effect;
    use crate::orchestrator::server_tools::{
        approval::AllowAll,
        config::ServerToolLoopConfig,
        loop_controller::ServerToolLoop,
        toolset::{RouterToolset, ToolContext, ToolsetRegistry},
    };
    use bitrouter_ai::types::{ProviderMetadata, Tool, ToolResultOutput};
    struct Reads {
        both: tokio::sync::Barrier,
        started: Arc<tokio::sync::Semaphore>,
        completed: AtomicUsize,
    }
    #[async_trait]
    impl RouterToolset for Reads {
        fn effect(&self, _: &str) -> Effect {
            Effect::ReadOnly
        }
        fn owns(&self, name: &str) -> bool {
            name == "inspect"
        }
        async fn list_tools(&self, _: &ToolContext) -> crate::gateway::error::Result<Vec<Tool>> {
            Ok(vec![Tool::Function {
                name: "inspect".into(),
                description: None,
                parameters: json!({"type":"object"}),
                strict: None,
                provider_metadata: ProviderMetadata::new(),
            }])
        }
        async fn call_tool(
            &self,
            _: &str,
            _: &str,
            _: &ToolContext,
        ) -> crate::gateway::error::Result<ToolResultOutput> {
            self.both.wait().await;
            self.started.add_permits(1);
            self.completed.fetch_add(1, Ordering::SeqCst);
            Ok(ToolResultOutput::Text {
                value: "observed".into(),
            })
        }
    }
    struct Concurrent {
        started: Arc<tokio::sync::Semaphore>,
        reads: Arc<Reads>,
    }
    #[async_trait]
    impl Model for Concurrent {
        async fn generate(&self, request: Value) -> Result<Value> {
            if request["instructions"]
                .as_str()
                .is_some_and(|value| value.ends_with("/root/worker."))
            {
                let _started = self.started.acquire().await?;
                return Ok(response(vec![message("child completed while reads ran")]));
            }
            let history = request["input"].as_array().context("missing history")?;
            if history
                .iter()
                .any(|item| item["call_id"] == "spawn" && item["type"] == "function_call_output")
            {
                ensure!(
                    self.reads.completed.load(Ordering::SeqCst) == 2,
                    "parent resumed before every result was observed"
                );
                for id in ["read_one", "read_two"] {
                    ensure!(
                        history
                            .iter()
                            .any(|item| item["call_id"] == id
                                && item["type"] == "function_call_output"),
                        "parent resumed with a pending sibling call"
                    );
                }
                return Ok(response(vec![message("all results observed")]));
            }
            Ok(response(vec![
                call(
                    "bitrouter__spawn_agent",
                    "spawn",
                    json!({"task_name":"worker","message":"inspect","fork_turns":"none"}),
                ),
                call("inspect", "read_one", json!({})),
                call("inspect", "read_two", json!({})),
            ]))
        }
    }
    let directory = tempfile::tempdir()?;
    let started = Arc::new(tokio::sync::Semaphore::new(0));
    let reads = Arc::new(Reads {
        both: tokio::sync::Barrier::new(2),
        started: started.clone(),
        completed: AtomicUsize::new(0),
    });
    let tools = ServerToolLoop::new(
        ToolsetRegistry::new(vec![reads.clone()]),
        ServerToolLoopConfig::default(),
        Arc::new(AllowAll),
    );
    let mut service = runtime(directory.path()).with_server_tools(Some(Arc::new(tools)));
    service.config.max_concurrent_models = 1;
    service.config.max_concurrent_tools = 2;
    let model = Concurrent { started, reads };
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        service.execute(
            service.prepare("a".into(), request(true))?,
            &model,
            None,
            CancellationToken::new(),
        ),
    )
    .await??;
    ensure!(
        result["status"] == "completed",
        "overlapping model/tool work failed: {result}"
    );
    Ok(())
}

#[cfg(feature = "server-tools")]
#[tokio::test]
async fn cancellation_keeps_each_dispatched_tool_intent_for_recovery() -> Result<()> {
    use crate::orchestrator::scheduler::Effect;
    use crate::orchestrator::server_tools::{
        approval::AllowAll,
        config::ServerToolLoopConfig,
        loop_controller::ServerToolLoop,
        toolset::{RouterToolset, ToolContext, ToolsetRegistry},
    };
    use bitrouter_ai::types::{ProviderMetadata, Tool, ToolResultOutput};
    struct Blocked {
        started: Arc<tokio::sync::Semaphore>,
    }
    #[async_trait]
    impl RouterToolset for Blocked {
        fn effect(&self, _: &str) -> Effect {
            Effect::ReadOnly
        }
        fn owns(&self, name: &str) -> bool {
            name == "blocked_read"
        }
        async fn list_tools(&self, _: &ToolContext) -> crate::gateway::error::Result<Vec<Tool>> {
            Ok(vec![Tool::Function {
                name: "blocked_read".into(),
                description: None,
                parameters: json!({"type":"object"}),
                strict: None,
                provider_metadata: ProviderMetadata::new(),
            }])
        }
        async fn call_tool(
            &self,
            _: &str,
            _: &str,
            _: &ToolContext,
        ) -> crate::gateway::error::Result<ToolResultOutput> {
            self.started.add_permits(1);
            std::future::pending().await
        }
    }
    struct Calls;
    #[async_trait]
    impl Model for Calls {
        async fn generate(&self, _: Value) -> Result<Value> {
            Ok(response(vec![
                call("blocked_read", "one", json!({})),
                call("blocked_read", "two", json!({})),
            ]))
        }
    }
    let directory = tempfile::tempdir()?;
    let started = Arc::new(tokio::sync::Semaphore::new(0));
    let tools = ServerToolLoop::new(
        ToolsetRegistry::new(vec![Arc::new(Blocked {
            started: started.clone(),
        })]),
        ServerToolLoopConfig::default(),
        Arc::new(AllowAll),
    );
    let service = runtime(directory.path()).with_server_tools(Some(Arc::new(tools)));
    let cancel = CancellationToken::new();
    let execution = service.execute(
        service.prepare("a".into(), request(true))?,
        &Calls,
        None,
        cancel.clone(),
    );
    let cancellation = async {
        let _started = started.acquire_many(2).await?;
        cancel.cancel();
        Ok::<_, anyhow::Error>(())
    };
    let (result, cancelled) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(execution, cancellation)
    })
    .await?;
    cancelled?;
    let result = result?;
    ensure!(
        result["error"]["code"] == "recovery_required",
        "cancelled dispatch lost its uncertainty: {result}"
    );
    let saved = service
        .store()?
        .load("a", result["id"].as_str().context("missing id")?)?;
    ensure!(
        saved.tool_intents.len() == 2,
        "concurrent tool intents were overwritten or cleared"
    );
    Ok(())
}

#[cfg(feature = "server-tools")]
#[tokio::test]
async fn hosted_effect_order_and_model_result_order_follow_the_proposed_calls() -> Result<()> {
    use crate::orchestrator::scheduler::Effect;
    use crate::orchestrator::server_tools::{
        approval::AllowAll,
        config::ServerToolLoopConfig,
        loop_controller::ServerToolLoop,
        toolset::{RouterToolset, ToolContext, ToolsetRegistry},
    };
    use bitrouter_ai::types::{ProviderMetadata, Tool, ToolResultOutput};
    struct Ordered {
        effect: Effect,
        second_finished: tokio::sync::Notify,
        dispatches: std::sync::Mutex<Vec<u64>>,
    }
    #[async_trait]
    impl RouterToolset for Ordered {
        fn effect(&self, _: &str) -> Effect {
            self.effect
        }
        fn owns(&self, name: &str) -> bool {
            name == "ordered"
        }
        async fn list_tools(&self, _: &ToolContext) -> crate::gateway::error::Result<Vec<Tool>> {
            Ok(vec![Tool::Function {
                name: "ordered".into(),
                description: None,
                parameters: json!({"type":"object"}),
                strict: None,
                provider_metadata: ProviderMetadata::new(),
            }])
        }
        async fn call_tool(
            &self,
            _: &str,
            arguments: &str,
            _: &ToolContext,
        ) -> crate::gateway::error::Result<ToolResultOutput> {
            let argument: Value = serde_json::from_str(arguments).map_err(|error| {
                crate::gateway::error::BitrouterError::internal(error.to_string())
            })?;
            let index = argument["index"]
                .as_u64()
                .ok_or_else(|| crate::gateway::error::BitrouterError::internal("missing index"))?;
            self.dispatches
                .lock()
                .map_err(|_| {
                    crate::gateway::error::BitrouterError::internal("dispatch fixture unavailable")
                })?
                .push(index);
            if self.effect == Effect::ReadOnly {
                if index == 1 {
                    self.second_finished.notified().await;
                } else {
                    self.second_finished.notify_one();
                }
            }
            Ok(ToolResultOutput::Json {
                value: json!({"index":index}),
            })
        }
    }
    struct Propose;
    #[async_trait]
    impl Model for Propose {
        async fn generate(&self, request: Value) -> Result<Value> {
            let results = request["input"]
                .as_array()
                .context("missing history")?
                .iter()
                .filter(|item| item["type"] == "function_call_output")
                .collect::<Vec<_>>();
            if !results.is_empty() {
                ensure!(
                    results.len() == 2
                        && results[0]["call_id"] == "one"
                        && results[1]["call_id"] == "two",
                    "tool completion order changed model history: {results:?}"
                );
                return Ok(response(vec![message("ordered results observed")]));
            }
            Ok(response(vec![
                call("ordered", "one", json!({"index":1})),
                call("ordered", "two", json!({"index":2})),
            ]))
        }
    }
    for effect in [Effect::ReadOnly, Effect::Exclusive] {
        let directory = tempfile::tempdir()?;
        let ordered = Arc::new(Ordered {
            effect,
            second_finished: tokio::sync::Notify::new(),
            dispatches: std::sync::Mutex::new(Vec::new()),
        });
        let tools = ServerToolLoop::new(
            ToolsetRegistry::new(vec![ordered.clone()]),
            ServerToolLoopConfig::default(),
            Arc::new(AllowAll),
        );
        let service = runtime(directory.path()).with_server_tools(Some(Arc::new(tools)));
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            service.execute(
                service.prepare("a".into(), request(true))?,
                &Propose,
                None,
                CancellationToken::new(),
            ),
        )
        .await??;
        ensure!(
            result["status"] == "completed",
            "ordered batch failed: {result}"
        );
        if effect == Effect::Exclusive {
            ensure!(
                *ordered
                    .dispatches
                    .lock()
                    .map_err(|_| anyhow::anyhow!("dispatch fixture unavailable"))?
                    == [1, 2],
                "exclusive effects executed in a different order"
            );
        }
    }
    Ok(())
}
