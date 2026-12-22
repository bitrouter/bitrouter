use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::orchestrator::{
    runtime::{Model, Runtime},
    state::ROOT,
};

fn history() -> Vec<Value> {
    vec![
        json!({"role":"user","content":"old source ".repeat(700)}),
        json!({"role":"assistant","content":"old observed result ".repeat(500)}),
        json!({"role":"user","content":"second task"}),
        json!({"role":"assistant","content":"second result"}),
        json!({"role":"user","content":"third task"}),
        json!({"role":"assistant","content":"third result"}),
        json!({"role":"user","content":"continue"}),
    ]
}

fn runtime(root: &std::path::Path) -> Runtime {
    Runtime::new(
        crate::config::orchestrator::OrchestratorConfig {
            state_dir: root.into(),
            ..Default::default()
        },
        sea_orm::DatabaseConnection::Disconnected,
        None,
        true,
    )
}

pub(crate) fn fixture_admission(request: &Value) -> Result<Admission> {
    let mut body = request.clone();
    if let Some(object) = body.as_object_mut() {
        object.remove("__orchestrator_request_id");
    }
    Ok(Admission {
        target: "fixture/exact-text-count/v1".into(),
        body: digest(&serde_json::to_vec(&body)?),
        input_tokens: serde_json::to_vec(&body)?.len() as u64,
        safe_input: 100_000,
        output_tokens: request["max_output_tokens"].as_u64().unwrap_or(4096),
        backend: None,
        estimated: false,
    })
}

struct Fixture {
    summaries: AtomicUsize,
    tasks: AtomicUsize,
    reject: bool,
    seen: std::sync::Mutex<Vec<Value>>,
}

fn fixture() -> Fixture {
    Fixture {
        summaries: AtomicUsize::new(0),
        tasks: AtomicUsize::new(0),
        reject: false,
        seen: std::sync::Mutex::new(Vec::new()),
    }
}

#[async_trait]
impl Model for Fixture {
    async fn prepare(&self, request: Value) -> Result<Admission> {
        fixture_admission(&request)
    }
    async fn generate(&self, request: Value) -> Result<Value> {
        self.seen
            .lock()
            .map_err(|_| anyhow::anyhow!("fixture unavailable"))?
            .push(request.clone());
        let summarizing = request["instructions"]
            .as_str()
            .is_some_and(|text| text.starts_with("Summarize the supplied"));
        let text = if summarizing {
            self.summaries.fetch_add(1, Ordering::SeqCst);
            ensure!(
                request["tools"] == json!([])
                    && request["tool_choice"] == "none"
                    && request.get("context_management").is_none(),
                "summary tools/recursion leaked"
            );
            if self.reject {
                anyhow::bail!("uncertain fixture dispatch");
            }
            "The old source was processed; continue the current task."
        } else {
            self.tasks.fetch_add(1, Ordering::SeqCst);
            "continued"
        };
        Ok(
            json!({"id":"resp-fixture","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}],
            "usage":{"input_tokens":100,"output_tokens":20,"total_tokens":120,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0},"output_tokens_details":{"reasoning_tokens":0}}}),
        )
    }
}

#[test]
fn planner_preserves_two_complete_imported_units() -> Result<()> {
    let history = history();
    let planned = plan(&history, &Memory::default())?;
    assert_eq!(planned.prefix, history[..2]);
    assert_eq!(planned.suffix, history[2..]);
    assert!(plan(&history[..4], &Memory::default()).is_err());
    Ok(())
}

#[test]
fn parallel_calls_and_ambiguous_identity_are_indivisible() -> Result<()> {
    let history = vec![
        json!({"type":"function_call","call_id":"a"}),
        json!({"type":"function_call","call_id":"b"}),
        json!({"type":"function_call_output","call_id":"b"}),
        json!({"type":"function_call_output","call_id":"a"}),
        json!({"role":"user","content":"next"}),
    ];
    assert_eq!(closed_boundaries(&history)?, vec![4]);
    let mut ambiguous = history;
    ambiguous.push(json!({"type":"function_call","call_id":"a"}));
    assert!(closed_boundaries(&ambiguous).is_err());
    Ok(())
}

#[test]
fn controls_merge_independently_and_standalone_rejects_updates() -> Result<()> {
    let input = vec![
        json!({"type":"configuration_update","reasoning":{"effort":"high"}}),
        json!({"type":"configuration_update","text":{"format":{"type":"text"}}}),
        json!({"role":"developer","content":"Keep this instruction exact."}),
    ];
    let mut controls = Controls::default();
    let mut history = input.clone();
    normalize(&mut history, &mut controls, false)?;
    assert_eq!(history.len(), 1);
    assert_eq!(
        controls.update(),
        Some(
            json!({"type":"configuration_update","reasoning":{"effort":"high"},"text":{"format":{"type":"text"}}})
        )
    );
    assert!(normalize(&mut input.clone(), &mut Controls::default(), true).is_err());
    Ok(())
}

#[tokio::test]
async fn three_modes_compact_and_replay_without_snapshot_or_task_inference() -> Result<()> {
    let root = tempfile::tempdir()?;
    let runtime = runtime(root.path());
    let model = fixture();
    let compact = runtime
        .compact_window(
            "owner".into(),
            json!({"model":"fixture/model","input":history()}),
            &model,
        )
        .await?;
    assert_eq!(compact["object"], "response.compaction");
    assert_eq!(model.tasks.load(Ordering::SeqCst), 0);
    assert_eq!(compact["usage"]["total_tokens"], 120);
    let mut replay = compact["output"]
        .as_array()
        .context("missing window")?
        .clone();
    replay.push(json!({"role":"user","content":"resume"}));
    let run = runtime.prepare(
        "owner".into(),
        json!({"model":"fixture/model","input":replay}),
    )?;
    assert_eq!(run.request["store"], false);
    let response = runtime
        .execute(run, &model, None, CancellationToken::new())
        .await?;
    assert_eq!(response["status"], "completed");
    assert_eq!(model.tasks.load(Ordering::SeqCst), 1);
    let mut trigger = history();
    trigger.push(json!({"type":"compaction_trigger"}));
    let run = runtime.prepare(
        "owner".into(),
        json!({"model":"fixture/model","input":trigger,"store":true}),
    )?;
    let response = runtime
        .execute(run, &model, None, CancellationToken::new())
        .await?;
    assert_eq!(response["status"], "completed");
    assert_eq!(response["output"][0]["type"], "compaction");
    assert_eq!(model.tasks.load(Ordering::SeqCst), 1);
    let run = runtime.prepare("owner".into(),json!({"model":"fixture/model","input":history(),"context_management":[{"type":"compaction","compact_threshold":5000}]}))?;
    let response = runtime
        .execute(run, &model, None, CancellationToken::new())
        .await?;
    assert_eq!(response["status"], "completed");
    assert_eq!(response["output"][0]["type"], "compaction");
    assert_eq!(model.summaries.load(Ordering::SeqCst), 3);
    assert_eq!(model.tasks.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test]
async fn unconfirmed_summary_retains_history_and_fences_continuation() -> Result<()> {
    let root = tempfile::tempdir()?;
    let runtime = runtime(root.path());
    let mut model = fixture();
    model.reject = true;
    let original = history();
    let run = runtime.prepare("owner".into(),json!({"model":"fixture/model","input":original,"store":true,"context_management":[{"type":"compaction","compact_threshold":5000}]}))?;
    let response = runtime
        .execute(run, &model, None, CancellationToken::new())
        .await?;
    assert_eq!(response["status"], "failed");
    assert_eq!(response["error"]["code"], "recovery_required");
    let stored = runtime.store()?.load(
        "owner",
        response["id"].as_str().context("missing response id")?,
    )?;
    assert_eq!(stored.agents[ROOT].history, original);
    assert_eq!(stored.context.children.len(), 1);
    assert_eq!(stored.model_calls, 1);
    assert_eq!(model.tasks.load(Ordering::SeqCst), 0);
    Ok(())
}

#[test]
fn interrupted_forced_admission_never_recovers_as_empty_success() -> Result<()> {
    let root = tempfile::tempdir()?;
    let runtime = runtime(root.path());
    let mut input = history();
    input.push(json!({"type":"compaction_trigger"}));
    let run = runtime.prepare(
        "owner".into(),
        json!({"model":"fixture/model","input":input,"store":true}),
    )?;
    let loaded = runtime.load_response("owner", run.id()?)?;
    assert_eq!(loaded.response["status"], "failed");
    assert_eq!(loaded.response["error"]["code"], "operation_interrupted");
    Ok(())
}

#[test]
fn usage_details_are_required_including_known_zero() {
    assert!(
        usage(&json!({"usage":{"input_tokens":1,"output_tokens":2,"total_tokens":3}})).is_err()
    );
}

#[tokio::test]
async fn automatic_controls_have_one_replay_authority_and_forced_modes_clear_them() -> Result<()> {
    let root = tempfile::tempdir()?;
    let runtime = runtime(root.path());
    let model = fixture();
    let mut input = history();
    input.insert(
        0,
        json!({"type":"configuration_update","reasoning":{"effort":"high"}}),
    );
    input.insert(
        1,
        json!({"type":"configuration_update","text":{"format":{"type":"text"}}}),
    );
    input.insert(2,json!({"type":"additional_tools","role":"developer","tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}]}));
    let run = runtime.prepare("owner".into(),json!({"model":"fixture/model","input":input,"store":true,"reasoning":{"effort":"low"},"context_management":[{"type":"compaction","compact_threshold":5000}]}))?;
    let automatic = runtime
        .execute(run, &model, None, CancellationToken::new())
        .await?;
    assert_eq!(automatic["status"], "completed");
    assert_eq!(automatic["output"][0]["type"], "compaction");
    assert_eq!(automatic["output"][1]["type"], "configuration_update");
    assert_eq!(automatic["output"][1]["reasoning"]["effort"], "high");
    assert!(
        runtime
            .compact_window(
                "owner".into(),
                json!({"model":"fixture/model","previous_response_id":automatic["id"]}),
                &model
            )
            .await
            .is_err()
    );
    let mut stripped = automatic["output"]
        .as_array()
        .context("missing output")?
        .iter()
        .filter(|item| item["type"] != "configuration_update")
        .cloned()
        .collect::<Vec<_>>();
    stripped.extend(history());
    let compact = runtime
        .compact_window(
            "owner".into(),
            json!({"model":"fixture/model","input":stripped}),
            &model,
        )
        .await?;
    let mut replay = compact["output"]
        .as_array()
        .context("missing window")?
        .clone();
    replay.push(json!({"role":"user","content":"resume stripped standalone"}));
    let resumed = runtime.prepare(
        "owner".into(),
        json!({"model":"fixture/model","input":replay}),
    )?;
    assert!(resumed.agents[ROOT].memory.controls.update().is_none());
    assert!(resumed.agents[ROOT].memory.controls.tools.is_empty());
    let trigger = runtime.prepare("owner".into(),json!({"model":"fixture/model","previous_response_id":automatic["id"],"input":[{"type":"compaction_trigger"}]}))?;
    let forced = runtime
        .execute(trigger, &model, None, CancellationToken::new())
        .await?;
    assert_eq!(forced["status"], "completed");
    assert_eq!(
        forced["output"].as_array().context("missing output")?.len(),
        1
    );
    let resumed = runtime.prepare(
        "owner".into(),
        json!({"model":"fixture/model","previous_response_id":forced["id"],"input":"continue"}),
    )?;
    assert!(resumed.agents[ROOT].memory.controls.update().is_none());
    assert!(resumed.agents[ROOT].memory.controls.tools.is_empty());
    let resumed = runtime
        .execute(resumed, &model, None, CancellationToken::new())
        .await?;
    assert_eq!(resumed["status"], "completed");
    let seen = model
        .seen
        .lock()
        .map_err(|_| anyhow::anyhow!("fixture unavailable"))?;
    let last = seen.last().context("missing task")?;
    assert_eq!(last["reasoning"]["effort"], "low");
    assert!(
        last["tools"]
            .as_array()
            .is_none_or(|tools| tools.is_empty())
    );
    Ok(())
}

#[tokio::test]
async fn stored_forks_inherit_prefix_counters_without_an_aggregate_lineage_cap() -> Result<()> {
    let root = tempfile::tempdir()?;
    let mut runtime = runtime(root.path());
    runtime.config.max_model_calls = 2;
    let model = fixture();
    let run = runtime.prepare("owner".into(),json!({"model":"fixture/model","input":"start","store":true,"context_management":[{"type":"compaction"}]}))?;
    let first = runtime
        .execute(run, &model, None, CancellationToken::new())
        .await?;
    let left = runtime.prepare(
        "owner".into(),
        json!({"model":"fixture/model","previous_response_id":first["id"],"input":"left branch"}),
    )?;
    let right = runtime.prepare(
        "owner".into(),
        json!({"model":"fixture/model","previous_response_id":first["id"],"input":"right branch"}),
    )?;
    let (left, right) = tokio::join!(
        runtime.execute(left, &model, None, CancellationToken::new()),
        runtime.execute(right, &model, None, CancellationToken::new())
    );
    let (left, right) = (left?, right?);
    assert_eq!(left["status"], "completed");
    assert_eq!(right["status"], "completed");
    for response in [&left, &right] {
        let stored = runtime
            .store()?
            .load("owner", response["id"].as_str().context("missing id")?)?;
        assert_eq!(stored.model_calls, 2);
    }
    let third = runtime.prepare("owner".into(),json!({"model":"fixture/model","previous_response_id":left["id"],"input":"budget is exhausted"}))?;
    let third = runtime
        .execute(third, &model, None, CancellationToken::new())
        .await?;
    assert_eq!(third["status"], "failed");
    assert_eq!(model.tasks.load(Ordering::SeqCst), 3);
    Ok(())
}

#[tokio::test]
async fn standalone_rejects_an_unresolved_or_orphaned_source_without_recovery_writes() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let runtime = runtime(root.path());
    let source = runtime.prepare(
        "owner".into(),
        json!({"model":"fixture/model","input":history(),"store":true}),
    )?;
    let id = source.id()?.to_owned();
    let path = root.path().join(format!("{id}.json"));
    let before = std::fs::read(&path)?;
    let model = fixture();
    assert!(
        runtime
            .compact_window(
                "owner".into(),
                json!({"model":"fixture/model","previous_response_id":id}),
                &model
            )
            .await
            .is_err()
    );
    assert_eq!(std::fs::read(&path)?, before);
    assert_eq!(model.summaries.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn accepted_sibling_survives_another_childs_unconfirmed_dispatch() -> Result<()> {
    struct Concurrent {
        fixture: Fixture,
        release: Arc<tokio::sync::Notify>,
    }
    #[async_trait]
    impl Model for Concurrent {
        async fn generate(&self, request: Value) -> Result<Value> {
            if request["instructions"]
                .as_str()
                .is_some_and(|text| text.starts_with("Summarize the supplied"))
                && request["input"].to_string().contains("unconfirmed-worker")
            {
                self.release.notified().await;
                anyhow::bail!("unknown sibling outcome");
            }
            self.fixture.generate(request).await
        }
    }
    let root = tempfile::tempdir()?;
    let runtime = runtime(root.path());
    let mut run = runtime.prepare("owner".into(),json!({"model":"fixture/model","input":history(),"multi_agent":{"enabled":true},"store":true,"context_management":[{"type":"compaction","compact_threshold":5000}]}))?;
    let id = run.id()?.to_owned();
    let mut worker = run.agents[ROOT].clone();
    worker.parent = Some(ROOT.into());
    worker.history[0]["content"] = json!(format!(
        "unconfirmed-worker {}",
        worker.history[0]["content"]
            .as_str()
            .context("missing fixture text")?
    ));
    run.agents.insert("/root/worker".into(), worker);
    let root_request = json!({"model":"fixture/model","input":run.agents[ROOT].history});
    let worker_request =
        json!({"model":"fixture/model","input":run.agents["/root/worker"].history});
    let state = Arc::new(std::sync::Mutex::new(run));
    let release = Arc::new(tokio::sync::Notify::new());
    let model = Concurrent {
        fixture: fixture(),
        release: release.clone(),
    };
    let cancel = CancellationToken::new();
    let root_job = async {
        let result = runtime
            .context_model_step(&state, ROOT, &model, root_request, (None, None), &cancel)
            .await;
        release.notify_one();
        result
    };
    let (accepted, unknown) = tokio::join!(
        root_job,
        runtime.context_model_step(
            &state,
            "/root/worker",
            &model,
            worker_request,
            (None, None),
            &cancel
        )
    );
    accepted?;
    assert!(unknown.is_err());
    let loaded = runtime.load_response("owner", &id)?;
    assert_eq!(loaded.response["error"]["code"], "recovery_required");
    assert_eq!(loaded.agents[ROOT].memory.generation, 1);
    assert_eq!(loaded.agents["/root/worker"].memory.generation, 0);
    assert_eq!(loaded.context.children.len(), 3);
    assert_eq!(
        loaded
            .context
            .children
            .values()
            .filter(|child| child.phase == Phase::Accepted)
            .count(),
        1
    );
    assert_eq!(
        loaded
            .context
            .children
            .values()
            .filter(|child| child.phase == Phase::DispatchIntent)
            .count(),
        1
    );
    Ok(())
}

#[tokio::test]
async fn resolved_public_call_mappings_survive_native_id_reuse_and_capsule_replay() -> Result<()> {
    struct Calls {
        fixture: Fixture,
        step: AtomicUsize,
    }
    #[async_trait]
    impl Model for Calls {
        async fn generate(&self, request: Value) -> Result<Value> {
            let summary = request["instructions"]
                .as_str()
                .is_some_and(|text| text.starts_with("Summarize the supplied"));
            let mut result = self.fixture.generate(request).await?;
            if !summary {
                let step = self.step.fetch_add(1, Ordering::SeqCst);
                let ids = if step == 0 {
                    vec!["a", "b"]
                } else if step == 2 {
                    vec!["a"]
                } else {
                    Vec::new()
                };
                if !ids.is_empty() {
                    result["output"]=json!(ids.into_iter().map(|id| json!({"type":"function_call","id":format!("native-{id}"),"call_id":id,"name":"lookup","arguments":"{}"})).collect::<Vec<_>>());
                }
            }
            Ok(result)
        }
    }
    let root = tempfile::tempdir()?;
    let runtime = runtime(root.path());
    let model = Calls {
        fixture: fixture(),
        step: AtomicUsize::new(0),
    };
    let run=runtime.prepare("owner".into(),json!({"model":"fixture/model","input":history(),"store":true,"context_management":[{"type":"compaction","compact_threshold":50000}],"tools":[{"type":"function","name":"lookup","parameters":{"type":"object"}}]}))?;
    let first = runtime
        .execute(run, &model, None, CancellationToken::new())
        .await?;
    let first_ids = first["output"]
        .as_array()
        .context("missing calls")?
        .iter()
        .filter(|item| item["type"] == "function_call")
        .map(|item| {
            item["call_id"]
                .as_str()
                .map(str::to_owned)
                .context("missing public id")
        })
        .collect::<Result<Vec<_>>>()?;
    assert_eq!(first_ids.len(), 2);
    let results = first_ids
        .iter()
        .rev()
        .map(|id| json!({"type":"function_call_output","call_id":id,"output":"observed"}))
        .collect::<Vec<_>>();
    let run = runtime.prepare(
        "owner".into(),
        json!({"model":"fixture/model","previous_response_id":first["id"],"input":results}),
    )?;
    let second = runtime
        .execute(run, &model, None, CancellationToken::new())
        .await?;
    let run=runtime.prepare("owner".into(),json!({"model":"fixture/model","previous_response_id":second["id"],"input":"reuse native ID in a new step"}))?;
    let third = runtime
        .execute(run, &model, None, CancellationToken::new())
        .await?;
    let public = third["output"][0]["call_id"]
        .as_str()
        .context("missing reused public call")?
        .to_owned();
    assert!(!first_ids.contains(&public));
    let run=runtime.prepare("owner".into(),json!({"model":"fixture/model","previous_response_id":third["id"],"input":[{"type":"function_call_output","call_id":public,"output":"resolved again"}]}))?;
    let fourth = runtime
        .execute(run, &model, None, CancellationToken::new())
        .await?;
    let stored = runtime
        .store()?
        .load("owner", fourth["id"].as_str().context("missing id")?)?;
    let canonical = runtime.canonical_context(&stored)?;
    let calls = canonical
        .iter()
        .filter(|item| item["type"] == "function_call")
        .map(|item| item["call_id"].clone())
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 3);
    assert!(calls.iter().all(|id| id != "a" && id != "b"));
    for id in &calls {
        assert!(
            canonical
                .iter()
                .any(|item| item["type"] == "function_call_output" && item["call_id"] == *id)
        );
    }
    let run=runtime.prepare("owner".into(),json!({"model":"fixture/model","previous_response_id":fourth["id"],"input":[{"type":"compaction_trigger"}]}))?;
    let forced = runtime
        .execute(run, &model, None, CancellationToken::new())
        .await?;
    assert_eq!(forced["status"], "completed");
    let run=runtime.prepare("owner".into(),json!({"model":"fixture/model","input":[forced["output"][0],{"role":"user","content":"resume retained tool context"}],"store":true}))?;
    let canonical = runtime.canonical_context(&run)?;
    assert!(
        canonical
            .iter()
            .any(|item| item["type"] == "function_call" && item["call_id"] == public)
    );
    assert!(
        canonical
            .iter()
            .any(|item| item["type"] == "function_call_output" && item["call_id"] == public)
    );
    Ok(())
}

#[tokio::test]
async fn repeated_compactions_in_one_parent_keep_distinct_children_and_generations() -> Result<()> {
    let root = tempfile::tempdir()?;
    let runtime = runtime(root.path());
    let model = fixture();
    let run=runtime.prepare("owner".into(),json!({"model":"fixture/model","input":history(),"store":true,"context_management":[{"type":"compaction","compact_threshold":5000}]}))?;
    let state = Arc::new(std::sync::Mutex::new(run));
    let cancel = CancellationToken::new();
    for iteration in 0..2 {
        let input = {
            let mut run = state
                .lock()
                .map_err(|_| anyhow::anyhow!("fixture unavailable"))?;
            let agent = run.agents.get_mut(ROOT).context("missing root")?;
            if iteration > 0 {
                agent.history.extend(history());
            }
            agent.history.clone()
        };
        runtime
            .context_model_step(
                &state,
                ROOT,
                &model,
                json!({"model":"fixture/model","input":input}),
                (None, None),
                &cancel,
            )
            .await?;
    }
    let run = state
        .lock()
        .map_err(|_| anyhow::anyhow!("fixture unavailable"))?;
    let generations = run
        .context
        .children
        .values()
        .filter_map(|child| child.accepted_generation)
        .collect::<BTreeSet<_>>();
    assert_eq!(generations, BTreeSet::from([1, 2]));
    assert_eq!(run.context.children.len(), 4);
    assert_eq!(run.model_calls, 4);
    Ok(())
}

#[tokio::test]
async fn cancellation_after_forced_commit_preserves_success_and_finishes_sse_projection()
-> Result<()> {
    let root = tempfile::tempdir()?;
    let runtime = Arc::new(runtime(root.path()));
    let model = Arc::new(fixture());
    let mut input = history();
    input.push(json!({"type":"compaction_trigger"}));
    let run = runtime.prepare(
        "owner".into(),
        json!({"model":"fixture/model","input":input,"store":true,"stream":true}),
    )?;
    let id = run.id()?.to_owned();
    let cancel = CancellationToken::new();
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    let task = {
        let runtime = runtime.clone();
        let model = model.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move { runtime.execute(run, model.as_ref(), Some(tx), cancel).await })
    };
    rx.recv().await.context("missing created")?;
    rx.recv().await.context("missing in-progress")?;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if runtime
                .store()?
                .load("owner", &id)?
                .forced_compaction_committed()
            {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    })
    .await??;
    cancel.cancel();
    let mut done = false;
    while let Some(event) = rx.recv().await {
        if event["type"] == "response.output_item.done" && event["item"]["type"] == "compaction" {
            done = true;
        }
    }
    let response = task.await??;
    assert_eq!(response["status"], "completed");
    assert!(done);
    Ok(())
}
