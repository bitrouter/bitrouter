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
        };
        if hosted {
            run.hosted_pending.insert("public_read".into(), pending);
        } else {
            run.pending.insert("public_read".into(), pending);
        }
        run.agents.get_mut(ROOT).context("missing root")?.status = Status::WaitingTool;
        ensure!(
            collaboration::execute(&mut run, ROOT, "wait_agent", "{}", "wait", &[], 32)?.is_none(),
            "wait did not suspend"
        );
        let agent = run.agents.get_mut(ROOT).context("missing root")?;
        agent.wait_public_call = Some("public_wait".into());
        agent.mailbox.push(json!({"answer":"child result"}));
        collaboration::wake_mailboxes(&mut run)?;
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
                    service
                        .store()?
                        .load("a", result["id"].as_str().context("missing id")?)?
                        .tool_intent
                        .is_some(),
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
