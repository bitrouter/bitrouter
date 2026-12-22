//! Mode-specific projection, replay and atomic context replacement.
use std::sync::{Arc, Mutex};

use crate::gateway::pipeline::compaction::anthropic::{Action, Kind, Reply};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::orchestrator::{
    runtime::{Model, Runtime},
    state::{ROOT, Run, Status},
};

mod native;

struct CompactJob<'a> {
    state: &'a Arc<Mutex<Run>>,
    name: &'a str,
    task: &'a Value,
    before: &'a Admission,
    threshold: u64,
    mode: Mode,
    events: Option<&'a mpsc::Sender<Value>>,
    cancel: &'a CancellationToken,
}

struct Install<'a> {
    state: &'a Arc<Mutex<Run>>,
    name: &'a str,
    child: String,
    source_id: String,
    plan: Plan,
    history: Vec<Value>,
    memory: Value,
    mode: Mode,
    before: &'a Admission,
    after: &'a Admission,
    events: Option<&'a mpsc::Sender<Value>>,
    cancel: &'a CancellationToken,
}

impl Runtime {
    pub(in crate::orchestrator) async fn compact_window(
        &self,
        owner: String,
        mut request: Value,
        model: &dyn Model,
    ) -> Result<Value> {
        let _: bitrouter_ai::protocol::responses::ResponsesCompactRequest =
            serde_json::from_value(request.clone())?;
        ensure!(
            request
                .as_object()
                .is_some_and(|object| object.keys().all(|key| matches!(
                    key.as_str(),
                    "model"
                        | "input"
                        | "previous_response_id"
                        | "instructions"
                        | "reasoning"
                        | "tools"
                ))),
            "unsupported standalone compaction field"
        );
        ensure!(
            request["model"]
                .as_str()
                .is_some_and(|model| !model.trim().is_empty()),
            "model is required"
        );
        ensure!(
            crate::orchestrator::runtime::replay_checkpoint(&request).is_none(),
            "standalone compaction excludes multi_agent"
        );
        let extra = match request.get("input") {
            Some(Value::String(text)) => vec![json!({"role":"user","content":text})],
            Some(Value::Array(items)) => items.clone(),
            None | Some(Value::Null) if request["previous_response_id"].is_string() => Vec::new(),
            _ => anyhow::bail!("input must be a string or array"),
        };
        ensure!(
            !extra.iter().any(|item| item["type"]
                == crate::gateway::pipeline::compaction::anthropic::ITEM
                || item["type"] == "compaction_trigger"
                || item["type"] == "agent_message"
                || matches!(
                    item["type"].as_str(),
                    Some("multi_agent_call" | "multi_agent_call_output")
                )
                || item
                    .get("agent")
                    .is_some_and(|agent| agent["agent_name"] != ROOT)
                || item["name"].as_str().is_some_and(
                    |name| name.starts_with(crate::orchestrator::collaboration::PREFIX)
                )),
            "unsupported standalone compaction input"
        );
        let mut history = Vec::new();
        let mut source_tools = Vec::new();
        let mut source_affinity = None;
        let trusted_source = request["previous_response_id"].is_string();
        if let Some(previous) = request["previous_response_id"].as_str() {
            ensure!(
                !extra.iter().any(|item| item["type"] == "compaction"),
                "cannot combine a source response with a context capsule"
            );
            // Deliberately bypass load_response: source reads must never recover
            // or rewrite an orphaned/in-progress Run.
            let source = self.store()?.load(&owner, previous)?;
            ensure!(
                source.request["multi_agent"]["enabled"] != true && source.agents.len() == 1,
                "standalone compaction excludes multi_agent"
            );
            ensure!(
                source.response["status"] == "completed"
                    && !source.recovery_required
                    && !source.uncertain()
                    && source.pending.is_empty()
                    && source.hosted_pending.is_empty()
                    && source
                        .agents
                        .values()
                        .all(|agent| agent.wait_call.is_none() && agent.mailbox.is_empty()),
                "compaction_source_unresolved"
            );
            ensure!(
                source.request["model"] == request["model"],
                "compaction source model must match"
            );
            let controls = &source
                .agents
                .get(ROOT)
                .context("missing root")?
                .memory
                .controls;
            ensure!(
                controls.effort.is_none() && controls.format.is_none(),
                "configuration_update is not supported by standalone compaction"
            );
            source_tools = controls.tools.clone();
            source_affinity = source
                .agents
                .get(ROOT)
                .and_then(|agent| agent.memory.affinity.clone());
            history = self.canonical_context(&source)?;
            if request.get("instructions").is_none()
                && let Some(instructions) = source.request.get("instructions")
            {
                request["instructions"] = instructions.clone();
            }
        }
        history.extend(extra);
        // The source is already expanded into an immutable visible window.
        // Its BitRouter Run ID is not a provider continuation or count input.
        request
            .as_object_mut()
            .context("invalid compact request")?
            .remove("previous_response_id");
        request["input"] = json!(history);
        let mut memory = self.restore_context_inner(&owner, &mut request, trusted_source)?;
        if memory.controls.tools.is_empty() {
            memory.controls.tools = source_tools;
        }
        let mut history = request["input"]
            .as_array()
            .context("invalid compact input")?
            .clone();
        normalize(&mut history, &mut memory.controls, true)?;
        closed_boundaries(&history)?;
        request["input"] = json!(history);
        request["store"] = json!(false);
        let mut run = Run::new(owner, request)?;
        run.format = if run.format == "bitrouter-orchestrator/3"
            || run.agents.values().any(|agent| {
                agent.history.iter().any(|item| {
                    item["type"] == crate::gateway::pipeline::compaction::anthropic::ITEM
                })
            }) {
            "bitrouter-orchestrator/3"
        } else {
            "bitrouter-orchestrator/2"
        }
        .into();
        run.context = ContextState {
            enabled: true,
            mode: Mode::Standalone,
            ..Default::default()
        };
        let agent = run.agents.get_mut(ROOT).context("missing root")?;
        memory.affinity = memory.affinity.or(source_affinity);
        agent.memory = memory;
        let mut task = run.request.clone();
        task["input"] = json!(agent.history);
        agent.memory.controls.apply(&mut task)?;
        let before = model.prepare(task.clone()).await?;
        require_affinity(&agent.history, &agent.memory, &before)?;
        let state = Arc::new(Mutex::new(run));
        let cancellation = CancellationToken::new();
        let outcome = self
            .compact_agent(
                model,
                CompactJob {
                    state: &state,
                    name: ROOT,
                    task: &task,
                    before: &before,
                    threshold: before.safe_input,
                    mode: Mode::Standalone,
                    events: None,
                    cancel: &cancellation,
                },
            )
            .await;
        if let Err(error) = outcome {
            let run = state
                .lock()
                .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
            let operation = run.context.children.iter().next().map(|(id,child)| json!({"id":id,"certainty":child.certainty,"evidence":child.evidence})).unwrap_or(Value::Null);
            return Err(WindowFailure {
                message: error.to_string(),
                operation,
                uncertain: run.uncertain(),
            }
            .into());
        }
        let run = state
            .lock()
            .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
        ensure!(
            run.response["status"] == "completed" && run.usage_known,
            "compaction_usage_unavailable"
        );
        Ok(
            json!({"id":format!("cmpresp_br_{}",uuid::Uuid::new_v4().simple()),"object":"response.compaction","created_at":chrono::Utc::now().timestamp(),"output":run.response["output"],"usage":run.response["usage"]}),
        )
    }
    pub(in crate::orchestrator) async fn context_model_step(
        &self,
        state: &Arc<Mutex<Run>>,
        name: &str,
        model: &dyn Model,
        mut request: Value,
        events: (Option<&mpsc::Sender<Value>>, Option<mpsc::Sender<Value>>),
        cancel: &CancellationToken,
    ) -> Result<(Option<Value>, Vec<Value>)> {
        let (mode, automatic, configured_threshold) = {
            let run = state
                .lock()
                .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
            (
                run.context.mode,
                run.context.automatic,
                run.context.threshold,
            )
        };
        let admission = model.prepare(request.clone()).await?;
        {
            let run = state
                .lock()
                .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
            let agent = run.agents.get(name).context("missing agent")?;
            require_affinity(&agent.history, &agent.memory, &admission)?;
            ensure!(
                mode != Mode::Automatic || !unresolved_calls(&agent.history)?,
                "compaction_source_unresolved"
            );
        }
        let threshold =
            configured_threshold.unwrap_or(admission.safe_input.saturating_mul(70) / 100);
        ensure!(
            threshold > 0 && threshold <= admission.safe_input,
            "compact_threshold exceeds safe input budget"
        );
        let forced = mode != Mode::Automatic;
        let native_memory = {
            let run = state
                .lock()
                .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
            crate::gateway::pipeline::compaction::anthropic::Memory::from_history(
                &run.agents.get(name).context("missing agent")?.history,
            )?
        };
        if automatic
            && !forced
            && threshold >= 50_000
            && admission.backend
                == Some(crate::config::model::CompactionBackend::AnthropicThreshold)
            && !native_memory.is_some_and(|memory| memory.kind == Kind::OnDemand)
        {
            return self
                .native_threshold_step(
                    model,
                    CompactJob {
                        state,
                        name,
                        task: &request,
                        before: &admission,
                        threshold,
                        mode,
                        events: events.0,
                        cancel,
                    },
                    events.1,
                )
                .await;
        }
        let mut admission = admission;
        if forced || automatic && admission.input_tokens >= threshold {
            let compacted = self
                .compact_agent(
                    model,
                    CompactJob {
                        state,
                        name,
                        task: &request,
                        before: &admission,
                        threshold,
                        mode,
                        events: events.0,
                        cancel,
                    },
                )
                .await;
            let accepted = compacted.is_ok();
            match compacted {
                Ok(()) => {}
                Err(error) => {
                    let mut run = state
                        .lock()
                        .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
                    let uncertain =
                        run.context.children.values().any(|child| {
                            child.agent == name && child.phase == Phase::DispatchIntent
                        });
                    for child in run.context.children.values_mut().filter(|child| {
                        child.agent == name && child.summary && child.phase == Phase::Observed
                    }) {
                        child.phase = Phase::Discarded;
                    }
                    self.persist(&run)?;
                    if forced
                        || uncertain
                        || admission.input_tokens > admission.safe_input
                        || cancel.is_cancelled()
                    {
                        return Err(error);
                    }
                    // This permission applies only to this exact source and
                    // target. send_prepared revalidates the complete binding.
                }
            }
            if forced {
                return Ok((None, Vec::new()));
            }
            {
                let run = state
                    .lock()
                    .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
                request["input"] = json!(run.agents.get(name).context("missing agent")?.history);
            }
            let next = model.prepare(request.clone()).await?;
            ensure!(
                next.target == admission.target,
                "compaction target changed; fresh admission required"
            );
            ensure!(
                !accepted || next.input_tokens < threshold,
                "compaction_no_progress: count changed after commit"
            );
            admission = next;
        }
        ensure!(
            admission.input_tokens <= admission.safe_input,
            "compaction_context_limit_exceeded"
        );
        let fork = request["input"]
            .as_array()
            .context("invalid model input")?
            .clone();
        let child = self.reserve_context_child(state, name, &admission, Mode::Automatic, false)?;
        request["__orchestrator_request_id"] = json!(child);
        let outcome = model.send_prepared(request, admission, events.1).await;
        self.observe_context_child(state, name, &child, &outcome)?;
        let response = outcome.response?;
        ensure!(
            outcome.certainty == Certainty::Observed,
            "recovery_required: model dispatch unconfirmed"
        );
        if let Some(value) = response.get("__orchestrator_native_compaction") {
            let native: Reply = serde_json::from_value(value.clone())?;
            ensure!(
                native.blocks.is_empty() && !native.unsupported_content,
                "compaction_unexpected_native_output"
            );
        }
        Ok((Some(response), fork))
    }

    fn reserve_context_child(
        &self,
        state: &Arc<Mutex<Run>>,
        name: &str,
        admission: &Admission,
        mode: Mode,
        summary: bool,
    ) -> Result<String> {
        let mut run = state
            .lock()
            .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
        ensure!(
            run.response["status"] == "in_progress",
            "response is terminal"
        );
        ensure!(
            run.model_calls < self.config.max_model_calls,
            "task model-call budget exhausted"
        );
        let agent = run.agents.get(name).context("missing agent")?;
        ensure!(agent.status != Status::Interrupted, "agent interrupted");
        let source = source(&agent.history, &agent.memory)?;
        let child = format!("op_br_{}", uuid::Uuid::new_v4().simple());
        let parent = run.id()?.to_owned();
        if admission.backend.is_some() {
            run.format = "bitrouter-orchestrator/3".into();
        }
        run.context.children.insert(
            child.clone(),
            Child {
                parent,
                agent: name.into(),
                source,
                mode,
                summary,
                phase: Phase::DispatchIntent,
                admission: admission.clone(),
                reserved: true,
                certainty: None,
                evidence: None,
                accepted_generation: None,
            },
        );
        run.model_calls += 1;
        let agent = run.agents.get_mut(name).context("missing agent")?;
        agent.status = Status::ModelIntent;
        agent.request_id = Some(child.clone());
        self.persist(&run)?;
        Ok(child)
    }

    fn observe_context_child(
        &self,
        state: &Arc<Mutex<Run>>,
        name: &str,
        child: &str,
        outcome: &crate::orchestrator::runtime::ModelOutcome,
    ) -> Result<()> {
        let mut run = state
            .lock()
            .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
        let operation = run
            .context
            .children
            .get_mut(child)
            .context("missing child operation")?;
        operation.certainty = Some(outcome.certainty.clone());
        operation.evidence = Some(outcome.evidence.clone());
        if outcome.certainty != Certainty::Unconfirmed {
            operation.phase = if outcome.certainty == Certainty::Observed {
                Phase::Observed
            } else {
                Phase::Discarded
            };
            if outcome.certainty == Certainty::NotDispatched {
                operation.reserved = false;
                run.model_calls = run.model_calls.saturating_sub(1);
            }
            let agent = run.agents.get_mut(name).context("missing agent")?;
            if agent.status != Status::Interrupted {
                agent.status = Status::Ready;
            }
        } else {
            run.usage_known = false;
        }
        self.persist(&run)?;
        Ok(())
    }

    async fn compact_agent(&self, model: &dyn Model, job: CompactJob<'_>) -> Result<()> {
        let CompactJob {
            state,
            name,
            task,
            before,
            threshold,
            mode,
            events,
            cancel,
        } = job;
        let (plan, source_id, plan_id) = {
            let run = state
                .lock()
                .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
            let agent = run.agents.get(name).context("missing agent")?;
            let source_id = source(&agent.history, &agent.memory)?;
            let plan_id = format!("{source_id}:{}", before.body);
            ensure!(
                !agent.memory.failed_plans.contains(&plan_id),
                "compaction_no_progress: source/target already attempted"
            );
            (plan(&agent.history, &agent.memory)?, source_id, plan_id)
        };
        if mode == Mode::Standalone {
            ensure!(
                before.input_tokens <= before.safe_input,
                "compaction_context_limit_exceeded"
            );
        }
        let desired = if mode == Mode::Automatic {
            threshold / 2
        } else {
            before.safe_input.saturating_mul(35) / 100
        };
        let output = before.output_tokens.min(desired).clamp(1, 4096);
        let native = before.backend.is_some();
        let action = if native {
            Action::OnDemand
        } else {
            Action::Task
        };
        let mut summary_request = if native {
            // Validate forced output controls with the existing contract, then
            // let Anthropic summarize the native old prefix without tool use.
            let _ = summary_request(task, &plan, output, mode != Mode::Automatic)?;
            let mut request = task.clone();
            request["input"] = json!(plan.prefix);
            request["stream"] = json!(false);
            request["max_output_tokens"] = json!(before.output_tokens.min(4096));
            request
        } else {
            summary_request(task, &plan, output, mode != Mode::Automatic)?
        };
        let prepared = model
            .prepare_native(summary_request.clone(), action)
            .await?;
        ensure!(
            prepared.target == before.target && prepared.input_tokens <= prepared.safe_input,
            "compaction_summary_admission_failed"
        );
        ensure!(!cancel.is_cancelled(), "response cancelled");
        let child = self.reserve_context_child(state, name, &prepared, mode, true)?;
        summary_request["__orchestrator_request_id"] = json!(child);
        let outcome = model
            .send_native_prepared(summary_request, prepared, action, None)
            .await;
        self.observe_context_child(state, name, &child, &outcome)?;
        if outcome.certainty == Certainty::Unconfirmed {
            anyhow::bail!("recovery_required: compaction dispatch unconfirmed");
        }
        {
            let mut run = state
                .lock()
                .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
            run.agents
                .get_mut(name)
                .context("missing agent")?
                .memory
                .failed_plans
                .insert(plan_id);
            if outcome.certainty == Certainty::Observed {
                if let Ok(response) = &outcome.response {
                    aggregate_usage(&mut run, response);
                } else {
                    run.usage_known = false;
                }
            }
            self.persist(&run)?;
        }
        let response = outcome.response?;
        ensure!(
            outcome.certainty == Certainty::Observed,
            "compaction_not_dispatched"
        );
        if mode == Mode::Standalone {
            usage(&response)?;
        }
        let mut memory = if native {
            let reply: Reply =
                serde_json::from_value(response["__orchestrator_native_compaction"].clone())?;
            reply.memory(Kind::OnDemand, None)?.item()
        } else {
            memory_item(&summary(&response, self.config.max_state_bytes / 4)?)
        };
        if native {
            ensure!(
                serde_json::to_vec(&memory)?.len() <= self.config.max_state_bytes / 4,
                "compaction_summary_empty_or_oversize"
            );
        }
        let mut history = plan.protected.clone();
        history.push(memory.clone());
        history.extend(plan.suffix.clone());
        if mode == Mode::Standalone {
            for item in &mut history {
                canonical_message(item)?;
            }
            memory = history
                .get(plan.protected.len())
                .context("missing canonical memory")?
                .clone();
        }
        let mut candidate_request = task.clone();
        candidate_request["input"] = json!(history);
        let after = model.prepare(candidate_request).await?;
        ensure!(
            after.target == before.target
                && after.output_tokens == before.output_tokens
                && after.safe_input == before.safe_input
                && after.input_tokens < before.input_tokens
                && after.input_tokens <= after.safe_input
                && (mode != Mode::Automatic || after.input_tokens < threshold),
            "compaction_no_progress"
        );
        self.install_compaction(Install {
            state,
            name,
            child,
            source_id,
            plan,
            history,
            memory,
            mode,
            before,
            after: &after,
            events,
            cancel,
        })
        .await
    }

    async fn install_compaction(&self, install: Install<'_>) -> Result<()> {
        let Install {
            state,
            name,
            child,
            source_id,
            plan,
            history,
            memory,
            mode,
            before,
            after,
            events,
            cancel,
        } = install;
        let updates = {
            let mut live = state
                .lock()
                .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
            let agent = live.agents.get(name).context("missing agent")?;
            ensure!(
                !cancel.is_cancelled()
                    && live.response["status"] == "in_progress"
                    && agent.status != Status::Interrupted
                    && source(&agent.history, &agent.memory)? == source_id
                    && agent.history == plan.before,
                "compaction_stale_candidate"
            );
            // Clone the latest locked Run, including every sibling's evidence.
            let mut committed = live.clone();
            let agent = committed.agents.get_mut(name).context("missing agent")?;
            agent.history = history.clone();
            agent.memory.imported_ids.retain(|id| {
                history.iter().any(|item| {
                    item["type"] == "function_call" && item["call_id"].as_str() == Some(id.as_str())
                })
            });
            if before.backend.is_some() {
                agent.memory.affinity = Some(before.target.clone());
            } else if !bound_context(&json!(history)) {
                agent.memory.affinity = None;
            }
            agent.memory.generation = agent
                .memory
                .generation
                .checked_add(1)
                .context("context generation exhausted")?;
            agent.memory.groups.retain_mut(|group| {
                if let Some(position) = plan.retained_positions.get(&group.start) {
                    group.start = *position;
                    true
                } else {
                    false
                }
            });
            agent.memory.groups.push(Group {
                id: child.clone(),
                start: plan.protected.len(),
                calls: BTreeMap::new(),
            });
            agent.memory.groups.sort_by_key(|group| group.start);
            if mode != Mode::Automatic {
                agent.memory.controls = Controls::default();
            }
            let tools = agent.memory.controls.tools.clone();
            let affinity = agent.memory.affinity.clone();
            let update = if mode == Mode::Automatic {
                agent.memory.controls.update()
            } else {
                None
            };
            let generation = agent.memory.generation;
            agent.status = if mode == Mode::Automatic {
                Status::Ready
            } else {
                Status::Idle
            };
            let item = self.seal_context(
                &committed,
                if mode == Mode::Standalone {
                    vec![memory]
                } else {
                    history
                },
                tools,
                mode,
                affinity,
                name,
            )?;
            let start = committed.output().len();
            if mode == Mode::Standalone {
                let mut window = committed
                    .agents
                    .get(name)
                    .context("missing context owner")?
                    .history
                    .clone();
                window[plan.protected.len()] = item;
                committed.response["output"] = json!(window);
            } else {
                committed.push(item, name)?;
                if let Some(update) = update {
                    committed.push(update, name)?;
                }
            }
            let child = committed
                .context
                .children
                .get_mut(&child)
                .context("missing child")?;
            child.phase = Phase::Accepted;
            child.accepted_generation = Some(generation);
            if let Some(evidence) = child.evidence.as_mut().and_then(Value::as_object_mut) {
                evidence.insert(
                    "progress".into(),
                    json!({"estimated":before.estimated,
                    "input_before":before.input_tokens,"input_after":after.input_tokens}),
                );
            }
            if mode != Mode::Automatic {
                committed.finish("completed");
            }
            ensure!(
                serde_json::to_vec(&committed)?.len() <= self.config.max_state_bytes,
                "compaction candidate exceeds state limit"
            );
            self.persist(&committed)?;
            let updates = committed
                .output()
                .iter()
                .cloned()
                .enumerate()
                .skip(start)
                .collect::<Vec<_>>();
            *live = committed;
            updates
        };
        if let Some(events) = events {
            for (index, item) in updates {
                crate::orchestrator::runtime::emit_item(events, index, &item).await;
            }
        }
        Ok(())
    }
    pub(in crate::orchestrator) fn configure_context(
        &self,
        run: &mut Run,
        request: &Value,
        forced: bool,
        local_tools: bool,
    ) -> Result<()> {
        let multi = run.request["multi_agent"]["enabled"] == true;
        let policy = policy(request)?;
        let enabled = run.context.enabled || selected(request) || forced || multi;
        if !enabled {
            return Ok(());
        }
        run.format = if run.format == "bitrouter-orchestrator/3"
            || run.agents.values().any(|agent| {
                agent.history.iter().any(|item| {
                    item["type"] == crate::gateway::pipeline::compaction::anthropic::ITEM
                })
            }) {
            "bitrouter-orchestrator/3"
        } else {
            "bitrouter-orchestrator/2"
        }
        .into();
        run.context.enabled = true;
        run.context.local_tools = local_tools;
        if let Some(threshold) = policy {
            run.context.automatic = multi
                || request["context_management"]
                    .as_array()
                    .is_some_and(|items| !items.is_empty());
            run.context.threshold = threshold;
        } else if multi {
            run.context.automatic = true;
        }
        run.context.mode = if forced {
            Mode::Trigger
        } else {
            Mode::Automatic
        };
        ensure!(
            !forced || !multi,
            "multi_agent compaction_trigger is not qualified"
        );
        ensure!(
            !forced
                || run.pending.is_empty()
                    && run.hosted_pending.is_empty()
                    && run.agents.values().all(|agent| agent.wait_call.is_none()),
            "compaction_source_unresolved"
        );
        if forced {
            let root = run.agents.get_mut(ROOT).context("missing root")?;
            ensure!(
                root.status != Status::Interrupted,
                "compaction_source_unresolved"
            );
            root.status = Status::Ready;
        }
        for agent in run.agents.values_mut() {
            normalize(&mut agent.history, &mut agent.memory.controls, false)?;
        }
        Ok(())
    }

    fn open_capsule(&self, owner: &str, model: &Value, item: &Value) -> Result<Capsule> {
        let encoded = item["encrypted_content"]
            .as_str()
            .and_then(|value| value.strip_prefix("brcmp1_"))
            .context("unsupported compaction capsule")?;
        ensure!(
            encoded.len() <= self.config.max_state_bytes.saturating_mul(2),
            "compaction capsule exceeds byte limit"
        );
        let sealed = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(encoded)?)?;
        let bytes = self
            .store()?
            .key
            .open_bound("orchestrator.context.v1", &owner, &sealed)?;
        let bytes = zstd::bulk::decompress(&bytes, self.config.max_state_bytes)?;
        let capsule: Capsule = serde_json::from_slice(&bytes)?;
        ensure!(
            matches!(
                capsule.version.as_str(),
                "bitrouter-context/1" | "bitrouter-context/2"
            ) && model.as_str() == Some(capsule.model.as_str()),
            "compaction capsule model/version mismatch"
        );
        ensure!(
            !capsule.multi_agent,
            "multi_agent compaction needs its finalized Run checkpoint"
        );
        ensure!(
            capsule.mode == Mode::Automatic || capsule.tools.is_empty(),
            "invalid compaction tool snapshot"
        );
        Ok(capsule)
    }

    pub(in crate::orchestrator) fn restore_context(
        &self,
        owner: &str,
        request: &mut Value,
    ) -> Result<Memory> {
        self.restore_context_inner(owner, request, false)
    }

    fn restore_context_inner(
        &self,
        owner: &str,
        request: &mut Value,
        trusted_source: bool,
    ) -> Result<Memory> {
        let mut memory = Memory::default();
        let Some(items) = request["input"].as_array() else {
            return Ok(memory);
        };
        let mut history = Vec::new();
        for item in items {
            if item["type"] == "compaction" {
                let capsule = self.open_capsule(owner, &request["model"], item)?;
                if capsule.mode != Mode::Standalone {
                    history.clear();
                    memory = Memory::default();
                }
                if let Some(binding) = capsule.affinity {
                    ensure!(
                        memory.affinity.as_ref().is_none_or(|old| *old == binding),
                        "compaction affinity mismatch"
                    );
                    memory.affinity = Some(binding);
                }
                ensure!(
                    capsule
                        .groups
                        .iter()
                        .all(|group| group.start < capsule.history.len()),
                    "invalid context group metadata"
                );
                let offset = history.len();
                memory
                    .groups
                    .extend(capsule.groups.into_iter().map(|mut group| {
                        group.start += offset;
                        group
                    }));
                memory.generation = capsule.generation;
                memory.imported_ids.extend(capsule.imported_ids);
                history.extend(capsule.history);
                memory.controls.tools = capsule.tools;
            } else {
                ensure!(
                    trusted_source
                        || item["type"] != crate::gateway::pipeline::compaction::anthropic::ITEM,
                    "native context must arrive in an authenticated capsule"
                );
                if item["type"] == "function_call" {
                    let id = item["call_id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .context("compaction_identity_unavailable")?;
                    ensure!(
                        memory.imported_ids.insert(id.into()),
                        "compaction_identity_unavailable"
                    );
                }
                history.push(item.clone());
            }
        }
        request["input"] = json!(history);
        Ok(memory)
    }

    fn seal_context(
        &self,
        run: &Run,
        history: Vec<Value>,
        tools: Vec<Value>,
        mode: Mode,
        affinity: Option<String>,
        agent_name: &str,
    ) -> Result<Value> {
        let memory = &run
            .agents
            .get(agent_name)
            .context("missing context owner")?
            .memory;
        let capsule = Capsule {
            version: if history
                .iter()
                .any(|item| item["type"] == crate::gateway::pipeline::compaction::anthropic::ITEM)
            {
                "bitrouter-context/2"
            } else {
                "bitrouter-context/1"
            }
            .into(),
            model: run.request["model"]
                .as_str()
                .context("missing model")?
                .into(),
            multi_agent: run.request["multi_agent"]["enabled"] == true,
            mode,
            history,
            tools,
            affinity,
            groups: if mode == Mode::Standalone {
                Vec::new()
            } else {
                memory.groups.clone()
            },
            generation: memory.generation,
            imported_ids: if mode == Mode::Standalone {
                BTreeSet::new()
            } else {
                memory.imported_ids.clone()
            },
        };
        let bytes = serde_json::to_vec(&capsule)?;
        ensure!(
            bytes.len() <= self.config.max_state_bytes,
            "compaction replay exceeds byte limit"
        );
        let compressed = zstd::bulk::compress(&bytes, 3)?;
        let sealed =
            self.store()?
                .key
                .seal_bound("orchestrator.context.v1", &run.owner, &compressed)?;
        Ok(
            json!({"type":"compaction","id":format!("cmp_br_{}",uuid::Uuid::new_v4().simple()),"encrypted_content":format!("brcmp1_{}", URL_SAFE_NO_PAD.encode(serde_json::to_vec(&sealed)?))}),
        )
    }

    pub(in crate::orchestrator) fn canonical_context(&self, run: &Run) -> Result<Vec<Value>> {
        let agent = run.agents.get(ROOT).context("missing root")?;
        ensure!(
            !bound_context(&json!(agent.history))
                || !agent
                    .memory
                    .groups
                    .iter()
                    .any(|group| group.calls.iter().any(|(native, public)| native != public)),
            "compaction_identity_unavailable: opaque context with call-ID translation is not qualified"
        );
        let mut result = Vec::new();
        for (index, item) in agent.history.iter().enumerate() {
            let mut item = item.clone();
            if matches!(
                item["type"].as_str(),
                Some("function_call" | "function_call_output")
            ) {
                let native = item["call_id"]
                    .as_str()
                    .context("compaction_identity_unavailable")?;
                let mapping = agent
                    .memory
                    .groups
                    .iter()
                    .rev()
                    .find(|group| group.start <= index)
                    .and_then(|group| group.calls.get(native));
                if let Some(public) = mapping {
                    item["call_id"] = json!(public);
                    if item["type"] == "function_call" {
                        item["id"] = json!(format!("fc_{public}"));
                    }
                } else if !agent.memory.imported_ids.contains(native) {
                    anyhow::bail!("compaction_identity_unavailable");
                }
            }
            canonical_message(&mut item)?;
            result.push(item);
        }
        Ok(result)
    }
}

fn aggregate_usage(run: &mut Run, response: &Value) {
    let Ok(usage) = usage(response) else {
        run.usage_known = false;
        return;
    };
    run.input_tokens = run
        .input_tokens
        .saturating_add(usage["input_tokens"].as_u64().unwrap_or(0));
    run.output_tokens = run
        .output_tokens
        .saturating_add(usage["output_tokens"].as_u64().unwrap_or(0));
    run.cached_tokens = run.cached_tokens.saturating_add(
        usage["input_tokens_details"]["cached_tokens"]
            .as_u64()
            .unwrap_or(0),
    );
    run.cache_write_tokens = run.cache_write_tokens.saturating_add(
        usage["input_tokens_details"]["cache_write_tokens"]
            .as_u64()
            .unwrap_or(0),
    );
    run.reasoning_tokens = run.reasoning_tokens.saturating_add(
        usage["output_tokens_details"]["reasoning_tokens"]
            .as_u64()
            .unwrap_or(0),
    );
}

fn require_affinity(history: &[Value], memory: &Memory, admission: &Admission) -> Result<()> {
    if bound_context(&json!(history)) {
        ensure!(
            memory.affinity.as_deref() == Some(admission.target.as_str()),
            "compaction_opaque_affinity_unavailable"
        );
    }
    Ok(())
}

fn canonical_message(item: &mut Value) -> Result<()> {
    if item["type"] == crate::gateway::pipeline::compaction::anthropic::ITEM {
        return Ok(());
    }
    if item.get("role").is_some() {
        item["type"] = json!("message");
        if !item["id"].is_string() {
            item["id"] = json!(format!("msg_br_{}", uuid::Uuid::new_v4().simple()));
        }
        if item.get("status").is_none() {
            item["status"] = json!("completed");
        }
        ensure!(
            matches!(
                item["status"].as_str(),
                Some("completed" | "incomplete" | "in_progress")
            ),
            "invalid retained message status"
        );
        if let Some(text) = item["content"].as_str() {
            item["content"] = if item["role"] == "assistant" {
                json!([{"type":"output_text","text":text,"annotations":[],"logprobs":[]}])
            } else {
                json!([{"type":"input_text","text":text}])
            };
        }
        ensure!(item["content"].is_array(), "invalid retained message");
    }
    Ok(())
}
