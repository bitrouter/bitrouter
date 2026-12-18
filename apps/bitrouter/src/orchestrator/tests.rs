//! Protocol-level task continuation and crash custody, without paid providers.
mod review;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::runtime::{Model, Runtime};
use crate::config::orchestrator::OrchestratorConfig;

fn runtime(root: &std::path::Path) -> Runtime {
    Runtime::new(
        OrchestratorConfig {
            state_dir: root.into(),
            ..Default::default()
        },
        sea_orm::DatabaseConnection::Disconnected,
        None,
        true,
    )
}

fn client_call(response: &Value, name: &str) -> Result<String> {
    response["output"]
        .as_array()
        .and_then(|items| {
            items
                .iter()
                .find(|item| item["type"] == "function_call" && item["name"] == name)
        })
        .and_then(|item| item["call_id"].as_str())
        .map(str::to_owned)
        .context("missing public function identity")
}

fn response(output: Vec<Value>) -> Value {
    json!({"status":"completed","output":output,"usage":{"input_tokens":3,"output_tokens":2}})
}
fn call(name: &str, id: &str, arguments: Value) -> Value {
    json!({"type":"function_call","id":format!("fc_{id}"),"call_id":id,"name":name,"arguments":arguments.to_string(),"status":"completed"})
}
fn message(text: &str) -> Value {
    json!({"type":"message","id":format!("msg_{}",uuid::Uuid::new_v4().simple()),"role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":text,"annotations":[],"logprobs":[]}]})
}

struct Delegation(AtomicUsize);
#[async_trait]
impl Model for Delegation {
    async fn generate(&self, request: Value) -> Result<Value> {
        self.0.fetch_add(1, Ordering::SeqCst);
        let instructions = request["instructions"]
            .as_str()
            .context("missing orchestration instructions")?;
        let history = request["input"]
            .as_array()
            .context("missing model history")?;
        if instructions.ends_with("/root/reader.") {
            if history
                .iter()
                .any(|i| i["type"] == "function_call_output" && i["call_id"] == "client_read")
            {
                return Ok(response(vec![message("verified child result")]));
            }
            return Ok(response(vec![call(
                "read_marker",
                "client_read",
                json!({"path":"marker"}),
            )]));
        }
        if history
            .iter()
            .any(|i| i["type"] == "function_call_output" && i["call_id"] == "wait_child")
        {
            return Ok(response(vec![message("root final")]));
        }
        if history
            .iter()
            .any(|i| i["type"] == "function_call_output" && i["call_id"] == "spawn_child")
        {
            return Ok(response(vec![call(
                "bitrouter__wait_agent",
                "wait_child",
                json!({}),
            )]));
        }
        Ok(response(vec![call(
            "bitrouter__spawn_agent",
            "spawn_child",
            json!({"task_name":"reader","message":"read the marker","fork_turns":"none"}),
        )]))
    }
}

fn request(store: bool) -> Value {
    json!({"model":"fixture/model","input":"inspect marker","store":store,
        "multi_agent":{"enabled":true,"max_concurrent_subagents":1},
        "tools":[{"type":"function","name":"read_marker","parameters":{"type":"object"}}]})
}

#[tokio::test]
async fn child_function_result_survives_restart_and_resumes_the_correct_agent() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let service = runtime(dir.path());
    let model = Delegation(AtomicUsize::new(0));
    let run = service.prepare("owner-a".into(), request(true))?;
    let first = service
        .execute(run, &model, None, CancellationToken::new())
        .await?;
    ensure!(
        first["status"] == "completed",
        "first response failed: {first}"
    );
    let id = first["id"]
        .as_str()
        .context("missing response id")?
        .to_owned();
    let output = first["output"].as_array().context("missing output")?;
    ensure!(
        output
            .iter()
            .any(|i| i["type"] == "function_call" && i["agent"]["agent_name"] == "/root/reader"),
        "child tool was not attributed"
    );
    ensure!(
        output
            .iter()
            .any(|i| i["type"] == "multi_agent_call_output"),
        "hosted output missing"
    );
    ensure!(
        service.store()?.load("owner-b", &id).is_err(),
        "another owner read the task"
    );
    drop(service);
    let restarted = runtime(dir.path());
    let next = restarted.prepare(
        "owner-a".into(),
        json!({"model":"fixture/model","previous_response_id":id,
        "input":[{"type":"function_call_output","call_id":client_call(&first,"read_marker")?,"output":"marker-value"}]}),
    )?;
    let final_response = restarted
        .execute(next, &model, None, CancellationToken::new())
        .await?;
    ensure!(
        final_response["status"] == "completed",
        "continuation failed: {final_response}"
    );
    ensure!(
        final_response["output"]
            .as_array()
            .is_some_and(|items| items
                .iter()
                .any(|i| i["content"][0]["text"] == "root final")),
        "root did not receive the child's conclusion"
    );
    ensure!(
        model.0.load(Ordering::SeqCst) == 5,
        "model step was replayed"
    );
    Ok(())
}

#[tokio::test]
async fn stateless_agent_checkpoint_is_encrypted_and_bound_to_its_owner() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let service = runtime(dir.path());
    let model = Delegation(AtomicUsize::new(0));
    let (tx, mut events) = tokio::sync::mpsc::channel(128);
    let first = service
        .execute(
            service.prepare("a".into(), request(false))?,
            &model,
            Some(tx),
            CancellationToken::new(),
        )
        .await?;
    let id = first["id"].as_str().context("missing id")?;
    let mut replay_event = None;
    while let Some(event) = events.recv().await {
        if event["type"] == "response.output_item.done" && event["item"]["type"] == "agent_message"
        {
            replay_event = Some(event["item"].clone());
        }
    }
    ensure!(
        first["output"].as_array().is_some_and(|items| replay_event
            .as_ref()
            .is_some_and(|item| items.contains(item))),
        "SSE consumers did not receive the opaque replay checkpoint"
    );
    ensure!(
        service.store()?.load("a", id).is_err(),
        "store=false retained a response"
    );
    let mut input = first["output"]
        .as_array()
        .context("missing output")?
        .clone();
    input.push(json!({"type":"function_call_output","call_id":client_call(&first,"read_marker")?,"output":"value"}));
    let mut next = request(false);
    next["input"] = json!(input);
    ensure!(
        service.prepare("b".into(), next.clone()).is_err(),
        "checkpoint crossed owners"
    );
    let run = service.prepare("a".into(), next)?;
    let final_response = service
        .execute(run, &model, None, CancellationToken::new())
        .await?;
    ensure!(
        final_response["status"] == "completed",
        "stateless replay failed: {final_response}"
    );
    Ok(())
}

struct Lost;
#[async_trait]
impl Model for Lost {
    async fn generate(&self, _: Value) -> Result<Value> {
        anyhow::bail!("connection lost after dispatch")
    }
}

#[tokio::test]
async fn unresolved_model_intent_is_durable_and_cannot_be_replayed() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let service = runtime(dir.path());
    let failed = service
        .execute(
            service.prepare("a".into(), request(true))?,
            &Lost,
            None,
            CancellationToken::new(),
        )
        .await?;
    ensure!(
        failed["status"] == "failed" && failed["error"]["code"] == "recovery_required",
        "ambiguous dispatch was not fenced"
    );
    let stored = service
        .store()?
        .load("a", failed["id"].as_str().context("missing id")?)?;
    ensure!(stored.recovery_required, "intent was lost");
    ensure!(
        service
            .prepare(
                "a".into(),
                json!({"model":"fixture/model","previous_response_id":failed["id"],"input":[]})
            )
            .is_err(),
        "ambiguous model request was replayed"
    );
    Ok(())
}

#[tokio::test]
async fn duplicate_and_foreign_tool_results_are_rejected_before_model_dispatch() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let service = runtime(dir.path());
    let model = Delegation(AtomicUsize::new(0));
    let first = service
        .execute(
            service.prepare("a".into(), request(true))?,
            &model,
            None,
            CancellationToken::new(),
        )
        .await?;
    for input in [
        json!([{"type":"function_call_output","call_id":"foreign","output":"x"}]),
        json!([{"type":"function_call_output","call_id":client_call(&first,"read_marker")?,"output":"x"},{"type":"function_call_output","call_id":client_call(&first,"read_marker")?,"output":"x"}]),
    ] {
        ensure!(service.prepare("a".into(),json!({"model":"fixture/model","previous_response_id":first["id"],"input":input})).is_err(), "invalid tool result was admitted");
    }
    ensure!(
        model.0.load(Ordering::SeqCst) == 3,
        "rejection dispatched a model"
    );
    Ok(())
}

#[cfg(feature = "server-tools")]
#[tokio::test]
async fn nested_advisor_uses_the_task_driver_budget_and_usage() -> Result<()> {
    use super::server_tools::{
        advisor::AdvisorToolset,
        approval::AllowAll,
        config::ServerToolLoopConfig,
        loop_controller::ServerToolLoop,
        nested::{NestedOutcome, NestedRequest, NestedRunner},
        toolset::{ToolContext, ToolsetRegistry},
    };
    use std::sync::Arc;
    struct Forbidden;
    #[async_trait]
    impl NestedRunner for Forbidden {
        async fn run(
            &self,
            _: NestedRequest,
            _: &ToolContext,
        ) -> std::result::Result<NestedOutcome, String> {
            Err("the old unbudgeted runner must not be called".into())
        }
    }
    struct Advisor(AtomicUsize);
    #[async_trait]
    impl Model for Advisor {
        async fn generate(&self, request: Value) -> Result<Value> {
            self.0.fetch_add(1, Ordering::SeqCst);
            if request["model"] == "fixture/advisor" {
                return Ok(
                    json!({"id":"resp_advisor","object":"response","model":"fixture/advisor","status":"completed",
                "output":[message("budgeted advice")],"usage":{"input_tokens":7,"output_tokens":4}}),
                );
            }
            if request["input"]
                .as_array()
                .is_some_and(|items| items.iter().any(|i| i["type"] == "function_call_output"))
            {
                return Ok(response(vec![message("advice used")]));
            }
            Ok(response(vec![call(
                "advisor",
                "consult",
                json!({"prompt":"help"}),
            )]))
        }
    }
    for limit in [2, 3] {
        let root = tempfile::tempdir()?;
        let tools = ServerToolLoop::new(
            ToolsetRegistry::new(vec![Arc::new(AdvisorToolset::new(Arc::new(Forbidden)))]),
            ServerToolLoopConfig::default(),
            Arc::new(AllowAll),
        );
        let mut service = runtime(root.path()).with_server_tools(Some(Arc::new(tools)));
        service.config.max_model_calls = limit;
        let model = Advisor(AtomicUsize::new(0));
        let mut input = request(true);
        input["tools"] = json!([{"type":"bitrouter:advisor","model":"fixture/advisor"}]);
        let result = service
            .execute(
                service.prepare("a".into(), input)?,
                &model,
                None,
                CancellationToken::new(),
            )
            .await?;
        ensure!(
            model.0.load(Ordering::SeqCst) == limit,
            "nested call bypassed the task budget: {result}"
        );
        if limit == 3 {
            ensure!(
                result["status"] == "completed",
                "advisor did not use the task driver: {result}"
            );
            ensure!(
                result["usage"]["input_tokens"] == 13 && result["usage"]["output_tokens"] == 8,
                "nested usage omitted or counted twice: {result}"
            );
        } else {
            ensure!(
                result["status"] == "failed",
                "task replenished its dispatch allowance"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn live_injection_resumes_a_child_while_a_sibling_is_still_running() -> Result<()> {
    use std::sync::Arc;
    use tokio::sync::{Notify, mpsc, oneshot};
    struct Parallel {
        release: Arc<Notify>,
        base: Delegation,
    }
    #[async_trait]
    impl Model for Parallel {
        async fn generate(&self, request: Value) -> Result<Value> {
            let instructions = request["instructions"]
                .as_str()
                .context("missing agent identity")?;
            if instructions.ends_with("/root/slow.") {
                self.release.notified().await;
                return Ok(response(vec![message("slow finished")]));
            }
            let history = request["input"].as_array().context("missing history")?;
            if instructions.ends_with("/root.")
                && !history.iter().any(|i| i["type"] == "function_call_output")
            {
                return Ok(response(vec![
                    call(
                        "bitrouter__spawn_agent",
                        "spawn_child",
                        json!({"task_name":"reader","message":"read","fork_turns":"none"}),
                    ),
                    call(
                        "bitrouter__spawn_agent",
                        "spawn_slow",
                        json!({"task_name":"slow","message":"wait","fork_turns":"none"}),
                    ),
                ]));
            }
            self.base.generate(request).await
        }
    }
    let root = tempfile::tempdir()?;
    let runtime = Arc::new(runtime(root.path()));
    let release = Arc::new(Notify::new());
    let model = Arc::new(Parallel {
        release: release.clone(),
        base: Delegation(AtomicUsize::new(0)),
    });
    let mut input = request(true);
    input["multi_agent"]["max_concurrent_subagents"] = json!(2);
    let run = runtime.prepare("a".into(), input)?;
    let id = run.id()?.to_owned();
    let (tx, mut rx) = mpsc::channel(128);
    let engine = runtime.clone();
    let task = tokio::spawn(async move {
        engine
            .execute(run, model.as_ref(), Some(tx), CancellationToken::new())
            .await
    });
    let mut injected = false;
    let progress=tokio::time::timeout(std::time::Duration::from_secs(5),async {
        while let Some(event)=rx.recv().await {
            if event["type"]=="response.output_item.done" && event["item"]["name"]=="read_marker" {
                let active=runtime.active.lock().map_err(|_|anyhow::anyhow!("scheduler unavailable"))?
                    .get(&id).cloned().context("response ended before injection")?;
                let (reply,ack)=oneshot::channel();
                active.inject.send(super::runtime::Injection{items:vec![json!({"type":"function_call_output","call_id":event["item"]["call_id"],"output":"injected"})],reply}).await?;
                ack.await?.map_err(anyhow::Error::msg)?;
                injected=true;
            }
            if event["type"]=="response.output_text.delta" && event["delta"]=="verified child result" {
                ensure!(injected,"child resumed without a result");
                return Ok::<_,anyhow::Error>(());
            }
        }
        anyhow::bail!("response ended before child progress")
    }).await;
    release.notify_waiters();
    progress??;
    let result = task.await??;
    ensure!(
        result["status"] == "completed",
        "injected task failed: {result}"
    );
    Ok(())
}

#[tokio::test]
async fn identical_provider_call_ids_in_different_agents_have_distinct_public_identities()
-> Result<()> {
    struct Repeated;
    #[async_trait]
    impl Model for Repeated {
        async fn generate(&self, request: Value) -> Result<Value> {
            let instructions = request["instructions"]
                .as_str()
                .context("missing identity")?;
            let history = request["input"].as_array().context("missing history")?;
            if instructions.ends_with("/root.") {
                if history
                    .iter()
                    .any(|i| i["type"] == "function_call_output" && i["call_id"] == "wait")
                {
                    return Ok(response(vec![message("done")]));
                }
                if history.iter().any(|i| i["type"] == "function_call_output") {
                    return Ok(response(vec![call(
                        "bitrouter__wait_agent",
                        "wait",
                        json!({}),
                    )]));
                }
                return Ok(response(vec![
                    call(
                        "bitrouter__spawn_agent",
                        "a",
                        json!({"task_name":"a","message":"lookup","fork_turns":"none"}),
                    ),
                    call(
                        "bitrouter__spawn_agent",
                        "b",
                        json!({"task_name":"b","message":"lookup","fork_turns":"none"}),
                    ),
                ]));
            }
            if let Some(output) = history.iter().find(|i| i["type"] == "function_call_output") {
                ensure!(
                    output["call_id"] == "shared",
                    "public identity leaked into provider history"
                );
                let expected = if instructions.ends_with("/root/a.") {
                    "value-a"
                } else {
                    "value-b"
                };
                ensure!(
                    output["output"] == expected,
                    "another agent's result crossed contexts"
                );
                return Ok(response(vec![message(expected)]));
            }
            Ok(response(vec![call("lookup", "shared", json!({}))]))
        }
    }
    let root = tempfile::tempdir()?;
    let service = runtime(root.path());
    let first = service
        .execute(
            service.prepare("a".into(), request(true))?,
            &Repeated,
            None,
            CancellationToken::new(),
        )
        .await?;
    let calls: Vec<_> = first["output"]
        .as_array()
        .context("missing output")?
        .iter()
        .filter(|i| i["type"] == "function_call")
        .collect();
    ensure!(
        calls.len() == 2 && calls[0]["call_id"] != calls[1]["call_id"],
        "provider call IDs collided: {first}"
    );
    let input: Vec<_> = calls
        .iter()
        .map(|item| {
            json!({"type":"function_call_output","call_id":item["call_id"],
        "output":if item["agent"]["agent_name"]=="/root/a" {"value-a"} else {"value-b"}})
        })
        .collect();
    let run = service.prepare(
        "a".into(),
        json!({"model":"fixture/model","previous_response_id":first["id"],"input":input}),
    )?;
    let result = service
        .execute(run, &Repeated, None, CancellationToken::new())
        .await?;
    ensure!(
        result["status"] == "completed",
        "agent-local replay failed: {result}"
    );
    Ok(())
}

#[tokio::test]
async fn cancellation_has_a_matching_terminal_and_retains_unknown_dispatch_custody() -> Result<()> {
    use std::sync::Arc;

    struct Blocked(tokio::sync::Notify);
    #[async_trait]
    impl Model for Blocked {
        async fn generate(&self, _: Value) -> Result<Value> {
            self.0.notify_one();
            std::future::pending().await
        }
    }
    let directory = tempfile::tempdir()?;
    let service = Arc::new(runtime(directory.path()));
    let model = Arc::new(Blocked(tokio::sync::Notify::new()));
    let run = service.prepare("a".into(), request(true))?;
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let engine = service.clone();
    let driver = model.clone();
    let (tx, mut events) = tokio::sync::mpsc::channel(16);
    let execution =
        tokio::spawn(async move { engine.execute(run, driver.as_ref(), Some(tx), token).await });
    model.0.notified().await;
    cancel.cancel();
    let response = execution.await??;
    ensure!(
        response["status"] == "failed" && response["error"]["code"] == "recovery_required",
        "unknown dispatch was lost: {response}"
    );
    let mut terminal = None;
    while let Some(event) = events.recv().await {
        terminal = Some(event);
    }
    let terminal = terminal.context("missing terminal")?;
    ensure!(
        terminal["type"] == "response.failed" && terminal["response"]["status"] == "failed",
        "terminal does not match its response"
    );
    ensure!(
        response["usage"].is_null(),
        "cancelled work was reported as zero usage"
    );
    Ok(())
}

#[tokio::test]
async fn interrupt_then_followup_waits_for_the_old_turn_to_release_the_agent() -> Result<()> {
    struct Running<'a>(&'a AtomicUsize);
    impl Drop for Running<'_> {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    struct Restarted {
        started: tokio::sync::Notify,
        calls: AtomicUsize,
        active: AtomicUsize,
    }
    #[async_trait]
    impl Model for Restarted {
        async fn generate(&self, request: Value) -> Result<Value> {
            let history = request["input"].as_array().context("missing history")?;
            if request["instructions"]
                .as_str()
                .is_some_and(|s| s.ends_with("/root."))
            {
                if history.iter().any(|item| {
                    item["type"] == "function_call_output" && item["call_id"] == "followup"
                }) {
                    return Ok(response(vec![message("parent ready")]));
                }
                if history.iter().any(|item| {
                    item["type"] == "function_call_output" && item["call_id"] == "spawn"
                }) {
                    self.started.notified().await;
                    return Ok(response(vec![
                        call(
                            "bitrouter__interrupt_agent",
                            "interrupt",
                            json!({"target":"/root/worker"}),
                        ),
                        call(
                            "bitrouter__followup_task",
                            "followup",
                            json!({"target":"/root/worker","message":"replacement"}),
                        ),
                    ]));
                }
                return Ok(response(vec![call(
                    "bitrouter__spawn_agent",
                    "spawn",
                    json!({"task_name":"worker","message":"initial task","fork_turns":"none"}),
                )]));
            }
            let previous = self.active.fetch_add(1, Ordering::SeqCst);
            let _running = Running(&self.active);
            ensure!(previous == 0, "two model turns overlapped on one agent");
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                self.started.notify_one();
                return std::future::pending().await;
            }
            ensure!(
                history.iter().any(|item| item["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("replacement"))),
                "followup was not delivered"
            );
            Ok(response(vec![message("replacement finished")]))
        }
    }
    let directory = tempfile::tempdir()?;
    let service = runtime(directory.path());
    let model = Restarted {
        started: tokio::sync::Notify::new(),
        calls: AtomicUsize::new(0),
        active: AtomicUsize::new(0),
    };
    let run = service.prepare("a".into(), request(true))?;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        service.execute(run, &model, None, CancellationToken::new()),
    )
    .await??;
    ensure!(
        result["status"] == "completed",
        "interrupt/followup failed: {result}"
    );
    ensure!(
        model.calls.load(Ordering::SeqCst) == 2 && model.active.load(Ordering::SeqCst) == 0,
        "agent did not release its previous turn"
    );
    ensure!(
        result["usage"].is_null(),
        "unconfirmed cancelled usage was presented as complete"
    );
    let stored = service.store()?.load(
        "a",
        result["id"].as_str().context("missing response identity")?,
    )?;
    ensure!(
        stored.executions.len() == stored.model_calls,
        "an interrupted dispatch lost its execution identity"
    );
    Ok(())
}

#[tokio::test]
async fn child_completion_resumes_an_idle_parent_after_http_tool_handoff() -> Result<()> {
    struct IdleParent;
    #[async_trait]
    impl Model for IdleParent {
        async fn generate(&self, request: Value) -> Result<Value> {
            let history = request["input"].as_array().context("missing history")?;
            if request["instructions"]
                .as_str()
                .is_some_and(|s| s.ends_with("/root."))
            {
                if history.iter().any(|item| {
                    item["content"]
                        .as_str()
                        .is_some_and(|text| text.contains("child result"))
                }) {
                    return Ok(response(vec![message("synthesized child result")]));
                }
                if history
                    .iter()
                    .any(|item| item["type"] == "function_call_output")
                {
                    return Ok(response(vec![message("delegated")]));
                }
                return Ok(response(vec![call(
                    "bitrouter__spawn_agent",
                    "spawn",
                    json!({"task_name":"worker","message":"read marker","fork_turns":"none"}),
                )]));
            }
            if history
                .iter()
                .any(|item| item["type"] == "function_call_output")
            {
                return Ok(response(vec![message("child result")]));
            }
            Ok(response(vec![call(
                "read_marker",
                "client_read",
                json!({}),
            )]))
        }
    }
    let directory = tempfile::tempdir()?;
    let service = runtime(directory.path());
    let first = service
        .execute(
            service.prepare("a".into(), request(true))?,
            &IdleParent,
            None,
            CancellationToken::new(),
        )
        .await?;
    ensure!(
        first["output"]
            .as_array()
            .is_some_and(|items| items
                .iter()
                .any(|item| item["agent"]["agent_name"] == "/root"
                    && item["type"] == "message"
                    && item["phase"] == "commentary")),
        "delegation was prematurely marked as a final answer"
    );
    let run = service.prepare("a".into(), json!({"model":"fixture/model", "previous_response_id":first["id"],
        "input":[{"type":"function_call_output","call_id":client_call(&first,"read_marker")?,"output":"confirmed"}]}))?;
    let final_response = service
        .execute(run, &IdleParent, None, CancellationToken::new())
        .await?;
    ensure!(
        final_response["status"] == "completed",
        "parent did not resume: {final_response}"
    );
    ensure!(
        final_response["output"]
            .as_array()
            .is_some_and(|items| items
                .iter()
                .any(|item| item["agent"]["agent_name"] == "/root"
                    && item["phase"] == "final_answer"
                    && item["content"][0]["text"] == "synthesized child result")),
        "child tool result never reached root synthesis"
    );
    Ok(())
}

#[tokio::test]
async fn message_received_during_generation_is_applied_before_the_child_finishes() -> Result<()> {
    struct Messaging {
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
        child_calls: AtomicUsize,
    }
    #[async_trait]
    impl Model for Messaging {
        async fn generate(&self, request: Value) -> Result<Value> {
            let history = request["input"].as_array().context("missing history")?;
            if request["instructions"]
                .as_str()
                .is_some_and(|s| s.ends_with("/root."))
            {
                if history.iter().any(|item| {
                    item["content"]
                        .as_str()
                        .is_some_and(|text| text.contains("updated result"))
                }) {
                    return Ok(response(vec![message("parent got update")]));
                }
                if history
                    .iter()
                    .any(|item| item["type"] == "function_call_output" && item["call_id"] == "send")
                {
                    self.release.notify_one();
                    return Ok(response(vec![message("parent waiting")]));
                }
                if history
                    .iter()
                    .any(|item| item["type"] == "function_call_output")
                {
                    self.started.notified().await;
                    return Ok(response(vec![call(
                        "bitrouter__send_message",
                        "send",
                        json!({"target":"/root/worker","message":"updated assignment"}),
                    )]));
                }
                return Ok(response(vec![call(
                    "bitrouter__spawn_agent",
                    "spawn",
                    json!({"task_name":"worker","message":"initial assignment","fork_turns":"none"}),
                )]));
            }
            if self.child_calls.fetch_add(1, Ordering::SeqCst) == 0 {
                self.started.notify_one();
                self.release.notified().await;
                return Ok(response(vec![message("outdated result")]));
            }
            ensure!(
                history.iter().any(|item| item["content"]
                    .as_str()
                    .is_some_and(|text| text.contains("updated assignment"))),
                "active message was not delivered"
            );
            Ok(response(vec![message("updated result")]))
        }
    }
    let directory = tempfile::tempdir()?;
    let service = runtime(directory.path());
    let model = Messaging {
        started: tokio::sync::Notify::new(),
        release: tokio::sync::Notify::new(),
        child_calls: AtomicUsize::new(0),
    };
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        service.execute(
            service.prepare("a".into(), request(true))?,
            &model,
            None,
            CancellationToken::new(),
        ),
    )
    .await??;
    ensure!(
        result["status"] == "completed" && model.child_calls.load(Ordering::SeqCst) == 2,
        "message did not resume the active turn: {result}"
    );
    ensure!(
        result["output"].as_array().is_some_and(|items| items
            .iter()
            .any(|item| item["content"][0]["text"] == "outdated result"
                && item["phase"] == "commentary")),
        "stale child output was finalized"
    );
    ensure!(
        result["output"].as_array().is_some_and(|items| items
            .iter()
            .any(|item| item["content"][0]["text"] == "parent got update"
                && item["phase"] == "final_answer")),
        "root did not synthesize the updated result"
    );
    Ok(())
}
