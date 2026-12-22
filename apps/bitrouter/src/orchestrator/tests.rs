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
            if history.iter().any(|i| {
                i["type"] == "function_call_output"
                    && history.iter().any(|call| {
                        call["name"] == "read_marker" && call["call_id"] == i["call_id"]
                    })
            }) {
                return Ok(response(vec![message("verified child result")]));
            }
            return Ok(response(vec![call(
                "read_marker",
                "client_read",
                json!({"path":"marker"}),
            )]));
        }
        if history.iter().any(|i| {
            i["type"] == "function_call_output"
                && history.iter().any(|call| {
                    call["name"] == "bitrouter__wait_agent" && call["call_id"] == i["call_id"]
                })
        }) {
            return Ok(response(vec![message("root final")]));
        }
        if history.iter().any(|i| {
            i["type"] == "function_call_output"
                && history.iter().any(|call| {
                    call["name"] == "bitrouter__spawn_agent" && call["call_id"] == i["call_id"]
                })
        }) {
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
async fn stored_result_and_new_task_preserve_root_wait_until_child_finishes() -> Result<()> {
    use super::state::{ROOT, Status};

    struct OrderedDelegation {
        inner: Delegation,
        agents: std::sync::Mutex<Vec<String>>,
    }
    #[async_trait]
    impl Model for OrderedDelegation {
        async fn generate(&self, request: Value) -> Result<Value> {
            let history = request["input"].as_array().context("missing history")?;
            for wait in history
                .iter()
                .filter(|item| item["name"] == "bitrouter__wait_agent")
            {
                ensure!(
                    history
                        .iter()
                        .any(|item| item["type"] == "function_call_output"
                            && item["call_id"] == wait["call_id"]),
                    "model received an unresolved hosted wait"
                );
            }
            let child = request["instructions"]
                .as_str()
                .is_some_and(|value| value.ends_with("/root/reader."));
            self.agents
                .lock()
                .map_err(|_| anyhow::anyhow!("model log unavailable"))?
                .push(if child { "reader" } else { "root" }.into());
            self.inner.generate(request).await
        }
    }

    let dir = tempfile::tempdir()?;
    let service = runtime(dir.path());
    let model = OrderedDelegation {
        inner: Delegation(AtomicUsize::new(0)),
        agents: std::sync::Mutex::new(Vec::new()),
    };
    let first = service
        .execute(
            service.prepare("owner".into(), request(true))?,
            &model,
            None,
            CancellationToken::new(),
        )
        .await?;
    ensure!(
        first["status"] == "completed",
        "initial response failed: {first}"
    );
    let id = first["id"].as_str().context("missing response id")?;
    ensure!(
        service.load_response("owner", id)?.agents[ROOT]
            .wait_call
            .is_some()
    );
    drop(service);

    let service = runtime(dir.path());
    let next = service.prepare("owner".into(), json!({"model":"fixture/model","previous_response_id":id,
        "input":[{"type":"function_call_output","call_id":client_call(&first,"read_marker")?,"output":"value"},
            {"role":"user","content":"also explain your conclusion"}]}))?;
    ensure!(
        next.agents[ROOT].status == Status::Waiting,
        "new task bypassed Root's hosted wait"
    );
    model
        .agents
        .lock()
        .map_err(|_| anyhow::anyhow!("model log unavailable"))?
        .clear();
    let final_response = service
        .execute(next, &model, None, CancellationToken::new())
        .await?;
    ensure!(
        final_response["status"] == "completed",
        "continuation failed: {final_response}"
    );
    ensure!(
        *model
            .agents
            .lock()
            .map_err(|_| anyhow::anyhow!("model log unavailable"))?
            == ["reader", "root"],
        "Root dispatched before the child delivered its answer"
    );
    ensure!(
        model.inner.0.load(Ordering::SeqCst) == 5,
        "continuation repeated a model step"
    );
    ensure!(
        final_response["output"]
            .as_array()
            .is_some_and(|items| items
                .iter()
                .any(|item| item["type"] == "multi_agent_call_output"
                    && item["action"] == "wait_agent")),
        "hosted wait did not settle"
    );
    Ok(())
}

#[tokio::test]
async fn incomplete_response_usage_settles_after_delayed_siblings() -> Result<()> {
    use super::{
        collaboration,
        state::{ROOT, Status},
    };
    use std::{sync::Arc, time::Duration};
    use tower::ServiceExt;

    struct DelayedUsage {
        started: tokio::sync::Notify,
        release: tokio::sync::Notify,
        known: bool,
    }
    #[async_trait]
    impl Model for DelayedUsage {
        async fn generate(&self, request: Value) -> Result<Value> {
            if request["instructions"]
                .as_str()
                .is_some_and(|value| value.ends_with("/root/fast."))
            {
                self.started.notified().await;
                Ok(
                    json!({"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},
                    "output":[message("partial")],"usage":{"input_tokens":3,"output_tokens":2}}),
                )
            } else {
                self.started.notify_one();
                self.release.notified().await;
                Ok(json!({"status":"completed","output":[message("delayed")],
                    "usage":if self.known { json!({"input_tokens":7,"output_tokens":4}) } else { Value::Null }}))
            }
        }
    }

    for known in [false, true] {
        for streaming in [false, true] {
            let dir = tempfile::tempdir()?;
            let service = Arc::new(runtime(dir.path()));
            let owner = json!(["local", "local"]).to_string();
            let mut input = request(true);
            input["multi_agent"]["max_concurrent_subagents"] = json!(2);
            let mut run = service.prepare(owner.clone(), input)?;
            run.agents.get_mut(ROOT).context("missing root")?.status = Status::Idle;
            for task in ["fast", "slow"] {
                collaboration::execute(
                    &mut run,
                    ROOT,
                    "spawn_agent",
                    &json!({"task_name":task,"message":"report","fork_turns":"none"}).to_string(),
                    task,
                    collaboration::ExecutionContext {
                        fork_history: &[],
                        max_agents: 8,
                        key: &service.store()?.key,
                    },
                )?;
            }
            let id = run.id()?.to_owned();
            let model = Arc::new(DelayedUsage {
                started: tokio::sync::Notify::new(),
                release: tokio::sync::Notify::new(),
                known,
            });
            let (tx, mut events) = tokio::sync::mpsc::channel(128);
            let engine = service.clone();
            let driver = model.clone();
            let execution = tokio::spawn(async move {
                engine
                    .execute(
                        run,
                        driver.as_ref(),
                        streaming.then_some(tx),
                        CancellationToken::new(),
                    )
                    .await
            });
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let active = service
                        .active
                        .lock()
                        .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?
                        .contains_key(&id);
                    if active
                        && service.load_response(&owner, &id)?.response["status"] == "incomplete"
                    {
                        break Ok::<(), anyhow::Error>(());
                    }
                    tokio::task::yield_now().await;
                }
            })
            .await??;
            model.release.notify_one();
            let final_response =
                tokio::time::timeout(Duration::from_secs(2), execution).await???;
            ensure!(
                final_response["status"] == "incomplete"
                    && final_response["incomplete_details"]["reason"] == "max_output_tokens"
            );
            if known {
                ensure!(
                    final_response["usage"]["input_tokens"] == 10
                        && final_response["usage"]["output_tokens"] == 6,
                    "late sibling usage was lost: {final_response}"
                );
            } else {
                ensure!(
                    final_response["usage"].is_null(),
                    "late unknown usage became a known total"
                );
            }
            let mut terminal = None;
            while let Some(event) = events.recv().await {
                if event["type"] == "response.incomplete" {
                    terminal = Some(event["response"].clone());
                }
            }
            ensure!(
                !streaming || terminal.as_ref() == Some(&final_response),
                "SSE terminal usage differed from JSON"
            );
            let response = super::http::router(service, axum::Router::new())
                .oneshot(
                    axum::http::Request::builder()
                        .uri(format!("/v1/responses/{id}"))
                        .body(axum::body::Body::empty())?,
                )
                .await?;
            ensure!(response.status() == axum::http::StatusCode::OK);
            let stored: Value = serde_json::from_slice(
                &axum::body::to_bytes(response.into_body(), 1024 * 1024).await?,
            )?;
            ensure!(
                stored == final_response,
                "GET returned stale terminal usage"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn stateless_public_history_preserves_encrypted_messages_and_agent_context() -> Result<()> {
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
        "SSE consumers did not receive the directed encrypted message"
    );
    ensure!(
        service.store()?.load("a", id).is_err(),
        "store=false retained a response"
    );
    ensure!(
        !first.to_string().contains("enc_br_"),
        "whole-run checkpoint was emitted"
    );
    let mut input = vec![json!({"role":"user","content":"inspect marker"})];
    input.extend(
        first["output"]
            .as_array()
            .context("missing output")?
            .clone(),
    );
    input.push(json!({"type":"function_call_output","call_id":client_call(&first,"read_marker")?,"output":"value"}));
    let mut next = request(false);
    next["input"] = json!(input);
    ensure!(
        service.prepare("b".into(), next.clone()).is_err(),
        "encrypted message crossed owners"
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
