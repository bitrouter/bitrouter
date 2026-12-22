//! One durable scheduler drives every agent and distinguishes hosted and client effects.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use futures::{StreamExt, stream::FuturesUnordered};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::collaboration::{self, PREFIX};
use super::state::{Pending, ROOT, Run, Status};
use super::store::Store;
use crate::config::orchestrator::OrchestratorConfig;
use crate::gateway::pipeline::compaction::{Admission, Certainty};

pub(super) struct ModelOutcome {
    pub certainty: Certainty,
    pub response: Result<Value>,
    pub evidence: Value,
}

#[async_trait]
pub(super) trait Model: Send + Sync {
    async fn generate(&self, request: Value) -> Result<Value>;
    async fn generate_stream(&self, request: Value, _events: mpsc::Sender<Value>) -> Result<Value> {
        self.generate(request).await
    }
    async fn authorize_tool(&self, _owner: &str) -> Result<()> {
        Ok(())
    }
    async fn prepare(&self, request: Value) -> Result<Admission> {
        #[cfg(test)]
        {
            super::compaction::tests::fixture_admission(&request)
        }
        #[cfg(not(test))]
        {
            let _ = request;
            anyhow::bail!("compaction_accounting_unavailable")
        }
    }
    async fn prepare_native(
        &self,
        request: Value,
        action: crate::gateway::pipeline::compaction::anthropic::Action,
    ) -> Result<Admission> {
        ensure!(
            action == crate::gateway::pipeline::compaction::anthropic::Action::Task,
            "native compaction backend unavailable"
        );
        self.prepare(request).await
    }
    async fn send_native_prepared(
        &self,
        request: Value,
        admission: Admission,
        action: crate::gateway::pipeline::compaction::anthropic::Action,
        events: Option<mpsc::Sender<Value>>,
    ) -> ModelOutcome {
        if action != crate::gateway::pipeline::compaction::anthropic::Action::Task {
            return ModelOutcome {
                certainty: Certainty::NotDispatched,
                response: Err(anyhow::anyhow!("native compaction backend unavailable")),
                evidence: Value::Null,
            };
        }
        self.send_prepared(request, admission, events).await
    }
    async fn send_prepared(
        &self,
        request: Value,
        _admission: Admission,
        events: Option<mpsc::Sender<Value>>,
    ) -> ModelOutcome {
        let response = match events {
            Some(events) => self.generate_stream(request, events).await,
            None => self.generate(request).await,
        };
        ModelOutcome {
            certainty: if response.is_ok() {
                Certainty::Observed
            } else {
                Certainty::Unconfirmed
            },
            evidence: response.as_ref().ok().cloned().unwrap_or(Value::Null),
            response,
        }
    }
}

pub(crate) struct Runtime {
    pub(super) config: OrchestratorConfig,
    pub(super) db: sea_orm::DatabaseConnection,
    pub(super) tenancy: Option<crate::tenancy::Service>,
    pub(super) skip_auth: bool,
    store: Mutex<Option<Arc<Store>>>,
    local_tools: Option<super::local::LocalTools>,
    #[cfg(feature = "server-tools")]
    server_tools: Option<Arc<super::server_tools::loop_controller::ServerToolLoop>>,
    pub(super) active: Mutex<BTreeMap<String, Active>>,
}

#[derive(Clone)]
pub(super) struct Active {
    pub cancel: CancellationToken,
}

#[derive(Default)]
struct PreparedTools {
    owned: std::collections::BTreeSet<String>,
    #[cfg(feature = "server-tools")]
    context: Option<super::server_tools::toolset::ToolContext>,
}

struct ModelCompletion {
    name: String,
    fork: Vec<Value>,
    prepared_tools: PreparedTools,
    response: Result<Value>,
    interrupted: bool,
    context_only: bool,
}

enum Completion {
    Model(ModelCompletion),
    Tool {
        call_id: String,
        pending: Pending,
        result: Result<Value>,
    },
}

pub(super) fn replay_checkpoint(request: &Value) -> Option<(usize, &Value)> {
    request["input"]
        .as_array()?
        .iter()
        .enumerate()
        .rev()
        .find(|(_, item)| {
            item["type"] == "agent_message"
                && item["content"][0]["encrypted_content"]
                    .as_str()
                    .is_some_and(|value| value.starts_with("enc_br_"))
        })
}

impl Runtime {
    #[cfg(feature = "server-tools")]
    pub(crate) fn with_server_tools(
        mut self,
        tools: Option<Arc<super::server_tools::loop_controller::ServerToolLoop>>,
    ) -> Self {
        self.server_tools = tools;
        self
    }

    async fn prepare_tools(&self, request: Value, owner: &str) -> Result<(Value, PreparedTools)> {
        #[cfg(feature = "server-tools")]
        if let Some(tools) = &self.server_tools {
            use crate::gateway::model::protocol::{InboundAdapter, OutboundAdapter};
            let adapter = crate::gateway::model::protocol::responses::ResponsesAdapter;
            let prompt = adapter.parse_request(request.clone())?;
            let caller = super::caller(owner);
            let context = super::server_tools::toolset::ToolContext::for_prompt(caller, &prompt)?;
            let (working, owned) = tools.inject(&prompt, &context).await?;
            let rendered = adapter.render_request(&working)?;
            let mut request = request;
            request["tools"] = rendered.get("tools").cloned().unwrap_or_else(|| json!([]));
            return Ok((
                request,
                PreparedTools {
                    owned,
                    context: Some(context),
                },
            ));
        }
        let _ = owner;
        Ok((request, PreparedTools::default()))
    }

    async fn server_tool(
        &self,
        prepared: &PreparedTools,
        pending: &Pending,
        run: Arc<Mutex<Run>>,
        scheduler: Arc<super::scheduler::Scheduler>,
        model: &dyn Model,
    ) -> Result<Value> {
        #[cfg(feature = "server-tools")]
        if let (Some(tools), Some(context)) = (&self.server_tools, &prepared.context) {
            let call = super::server_tools::classify::RouterCall {
                id: pending.upstream_call_id.clone(),
                name: pending.name.clone(),
                arguments: pending.arguments.clone(),
            };
            let runner = super::nested::Budgeted {
                runtime: self,
                model,
                run,
                scheduler,
                intents: Mutex::new(std::collections::BTreeSet::new()),
            };
            let output = match tools.call_one_observed(&call, context, Some(&runner)).await {
                super::server_tools::loop_controller::ToolCallOutcome::Observed {
                    output, ..
                } => output,
                super::server_tools::loop_controller::ToolCallOutcome::Unconfirmed(message) => {
                    anyhow::bail!("hosted tool completion requires recovery: {message}")
                }
            };
            ensure!(
                runner
                    .intents
                    .lock()
                    .map_err(|_| anyhow::anyhow!("nested journal unavailable"))?
                    .is_empty(),
                "nested model completion requires recovery"
            );
            return Ok(serde_json::to_value(output)?);
        }
        let _ = (prepared, pending, run, scheduler, model);
        anyhow::bail!("server tools are disabled")
    }

    pub(crate) fn new(
        config: OrchestratorConfig,
        db: sea_orm::DatabaseConnection,
        tenancy: Option<crate::tenancy::Service>,
        skip_auth: bool,
    ) -> Self {
        Self {
            local_tools: config
                .local_tools
                .clone()
                .map(super::local::LocalTools::new),
            config,
            db,
            tenancy,
            skip_auth,
            store: Mutex::new(None),
            active: Mutex::new(BTreeMap::new()),
            #[cfg(feature = "server-tools")]
            server_tools: None,
        }
    }

    pub(super) fn store(&self) -> Result<Arc<Store>> {
        let mut current = self
            .store
            .lock()
            .map_err(|_| anyhow::anyhow!("orchestrator store unavailable"))?;
        if let Some(store) = current.as_ref() {
            return Ok(store.clone());
        }
        let store = Arc::new(Store::open(
            &self.config.state_dir,
            self.config.max_state_bytes,
        )?);
        if let Some(local) = &self.config.local_tools {
            ensure!(
                !store.root.starts_with(local.workspace.canonicalize()?),
                "orchestrator state must be outside the tool workspace"
            );
        }
        *current = Some(store.clone());
        Ok(store)
    }

    pub(super) fn load_response(&self, owner: &str, id: &str) -> Result<Run> {
        let store = self.store()?;
        let active = self
            .active
            .lock()
            .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
        // Completion publishes its snapshot before removing the active entry.
        // Hold that same lock across recovery so an old read cannot overwrite it.
        let mut run = store.load(owner, id)?;
        if run.response["status"] == "in_progress" && !active.contains_key(id) {
            if run.uncertain() {
                run.recovery_required = true;
                run.finish("failed");
                run.response["error"] = json!({"code":"recovery_required","message":"the previous worker stopped with an unresolved dispatch or effect"});
            } else if run.context.enabled {
                run.finish("failed");
                run.response["error"] = json!({"code":"operation_interrupted","message":"the previous response has no committed terminal"});
            } else {
                // Close only the old HTTP projection. A new authorized request may drive its known next step.
                run.finish("completed");
            }
            store.save(&run)?;
        }
        Ok(run)
    }

    pub(super) fn persist(&self, run: &Run) -> Result<()> {
        if run.request["store"] != false {
            self.store()?.save(run)?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn prepare(&self, owner: String, request: Value) -> Result<Run> {
        self.prepare_with_beta(owner, request, true)
    }

    pub(super) fn prepare_with_beta(
        &self,
        owner: String,
        mut request: Value,
        multi_agent_beta: bool,
    ) -> Result<Run> {
        ensure!(request.is_object(), "request must be an object");
        ensure!(
            !crate::tenancy::http::retired_execution_body(&request)
                && request.get("bitrouter").is_none(),
            "unsupported Responses members"
        );
        let _: bitrouter_ai::protocol::responses::ResponsesRequest =
            serde_json::from_value(request.clone())?;
        ensure!(
            request["model"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty()),
            "model is required"
        );
        ensure!(
            request["background"] != true
                && request
                    .get("background")
                    .is_none_or(|value| value.is_null() || value.is_boolean()),
            "background execution is not supported"
        );
        ensure!(
            request.get("conversation").is_none_or(Value::is_null),
            "conversation is not supported; use previous_response_id"
        );
        super::compaction::policy(&request)?;
        let context_selection = super::compaction::selected(&request);
        let forced = super::compaction::take_trigger(&mut request)?;
        let original = request.clone();
        if request["multi_agent"]["enabled"] == true {
            ensure!(
                multi_agent_beta,
                "multi_agent requires OpenAI-Beta: responses_multi_agent=v1"
            );
            ensure!(
                request.get("max_tool_calls").is_none_or(Value::is_null),
                "max_tool_calls is not supported with multi_agent"
            );
            ensure!(
                request["reasoning"]
                    .get("summary")
                    .is_none_or(Value::is_null),
                "reasoning.summary is not supported with multi_agent"
            );
        }
        if let Some(value) = request["multi_agent"]
            .get("max_concurrent_subagents")
            .filter(|value| !value.is_null())
        {
            ensure!(
                value.as_u64().is_some_and(|n| n > 0 && n < 128),
                "invalid max_concurrent_subagents"
            );
        }
        ensure!(
            request
                .get("tools")
                .is_none_or(
                    |tools| tools
                        .as_array()
                        .is_some_and(|tools| tools.iter().all(|tool| !tool["name"]
                            .as_str()
                            .is_some_and(|name| name.starts_with(PREFIX)
                                || super::local::LocalTools::owns(name))))
                ),
            "reserved collaboration tool name"
        );
        let previous = request["previous_response_id"].as_str().map(str::to_owned);
        let replay = replay_checkpoint(&request).map(|(index, item)| (index, item.clone()));
        ensure!(
            replay.is_none() || multi_agent_beta,
            "agent replay requires OpenAI-Beta: responses_multi_agent=v1"
        );
        let restored = if let Some(id) = &previous {
            Some(self.load_response(&owner, id)?)
        } else if let Some((index, checkpoint)) = replay {
            let encoded = checkpoint["content"][0]["encrypted_content"]
                .as_str()
                .context("invalid replay checkpoint")?;
            let sealed: crate::runtime_crypto::SealedSecret = serde_json::from_slice(
                &URL_SAFE_NO_PAD
                    .decode(encoded.strip_prefix("enc_br_").context("invalid replay")?)?,
            )?;
            let bytes = self
                .store()?
                .key
                .open_bound("orchestrator.replay", &owner, &sealed)?;
            let decoded = zstd::bulk::decompress(&bytes, self.config.max_state_bytes)?;
            let run: Run = serde_json::from_slice(&decoded)?;
            ensure!(
                matches!(
                    run.format.as_str(),
                    "bitrouter-orchestrator/1"
                        | "bitrouter-orchestrator/2"
                        | "bitrouter-orchestrator/3"
                ),
                "unsupported replay format"
            );
            let rest = request["input"]
                .as_array()
                .context("invalid replay input")?[index + 1..]
                .to_vec();
            request["input"] = json!(rest);
            Some(run)
        } else {
            None
        };
        if let Some(mut run) = restored {
            if run.request["multi_agent"]["enabled"] == true {
                ensure!(
                    multi_agent_beta,
                    "multi_agent continuation requires OpenAI-Beta: responses_multi_agent=v1"
                );
                ensure!(
                    request.get("max_tool_calls").is_none_or(Value::is_null)
                        && request["reasoning"]
                            .get("summary")
                            .is_none_or(Value::is_null),
                    "unsupported multi_agent continuation controls"
                );
            }
            ensure!(run.owner == owner, "response not found");
            ensure!(
                run.response["status"] == "completed" && !run.recovery_required,
                "previous response requires recovery"
            );
            ensure!(
                run.request["model"] == request["model"],
                "continuation model must match"
            );
            ensure!(
                request
                    .get("multi_agent")
                    .is_none_or(|value| run.request.get("multi_agent") == Some(value)),
                "multi_agent configuration changed"
            );
            let input = request
                .get_mut("input")
                .context("input is required")?
                .take();
            let items = match input {
                Value::Array(items) => items,
                Value::String(text) => vec![json!({"role":"user","content":text})],
                _ => anyhow::bail!("input must be a string or array"),
            };
            let mut outputs = BTreeMap::new();
            let mut prompts = Vec::new();
            for item in items {
                if item["type"] == "function_call_output" {
                    let call_id = item["call_id"]
                        .as_str()
                        .context("tool result needs call_id")?
                        .to_owned();
                    ensure!(
                        run.pending.contains_key(&call_id) && !outputs.contains_key(&call_id),
                        "unknown or duplicate tool result"
                    );
                    ensure!(item.get("output").is_some(), "tool result needs output");
                    outputs.insert(call_id, item);
                } else {
                    ensure!(
                        item["type"] == "configuration_update"
                            || item["type"] == "additional_tools"
                            || item["role"] == "user"
                            || item["role"] == "developer"
                            || item["role"] == "system",
                        "continuation accepts new messages and pending tool results only"
                    );
                    prompts.push(item);
                }
            }
            ensure!(
                run.pending.keys().all(|key| outputs.contains_key(key)) || prompts.is_empty(),
                "pending tools must resolve before a new task"
            );
            run.inject(outputs.into_values().collect())?;
            if !prompts.is_empty() {
                let root = run.agents.get_mut(ROOT).context("missing root")?;
                root.history.extend(prompts);
                root.status = Status::Ready;
            }
            // Developer request tools are request-scoped on the v2 profile.
            if run.context.enabled && request.get("tools").is_none() {
                run.request["tools"] = json!([]);
            }
            // Inherit immutable execution configuration. Explicit per-response parameters may change.
            for name in [
                "stream",
                "store",
                "metadata",
                "tools",
                "tool_choice",
                "instructions",
                "temperature",
                "top_p",
                "max_output_tokens",
                "reasoning",
                "text",
                "parallel_tool_calls",
                "context_management",
            ] {
                if let Some(value) = request.get(name) {
                    if name == "store" && value.is_null() {
                        continue;
                    }
                    run.request[name] = value.clone();
                }
            }
            run.begin_response(previous.as_deref());
            let local_tools = !run.context.enabled || run.context.local_tools;
            self.configure_context(&mut run, &original, forced, local_tools)?;
            self.persist(&run)?;
            return Ok(run);
        }
        let local_tools = request["store"] == true || request["multi_agent"]["enabled"] == true;
        if context_selection
            && request.get("store").is_none_or(Value::is_null)
            && request["multi_agent"]["enabled"] != true
        {
            request["store"] = json!(false);
        }
        let memory = self.restore_context(&owner, &mut request)?;
        let mut run = Run::new(owner, request)?;
        run.agents.get_mut(ROOT).context("missing root")?.memory = memory;
        self.configure_context(&mut run, &original, forced, local_tools)?;
        self.persist(&run)?;
        Ok(run)
    }

    pub(super) async fn execute(
        &self,
        run: Run,
        model: &dyn Model,
        events: Option<mpsc::Sender<Value>>,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let id = run.id()?.to_owned();
        let state = Arc::new(Mutex::new(run));
        self.active
            .lock()
            .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?
            .insert(
                id.clone(),
                Active {
                    cancel: cancel.clone(),
                },
            );
        let outcome = self
            .drive(state.clone(), model, events.as_ref(), &cancel)
            .await;
        let mut run = state
            .lock()
            .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?
            .clone();
        if let Err(error) = outcome
            && !run.forced_compaction_committed()
        {
            if run.uncertain() {
                run.usage_known = false;
            }
            run.recovery_required = !run.nested_intents.is_empty()
                || run.tool_intent.is_some()
                || !run.tool_intents.is_empty()
                || run.agents.values().any(|a| a.status == Status::ModelIntent)
                || run.context.uncertain();
            run.finish("failed");
            run.response["error"] = json!({"code":if run.recovery_required {"recovery_required"} else if cancel.is_cancelled() {"response_cancelled"} else {super::compaction::error_code(&error.to_string()).unwrap_or("orchestration_failed")}, "message":error.to_string()});
        } else if run.response["status"] == "in_progress" {
            if run.context.enabled && run.context.mode != super::compaction::Mode::Automatic {
                run.finish("failed");
                run.response["error"] = json!({"code":"operation_interrupted","message":"forced compaction has no accepted current child"});
            } else {
                run.finish("completed");
            }
        }
        if run.request["multi_agent"]["enabled"] == true && run.request["store"] == false {
            let checkpoint = (|| -> Result<Value> {
                let bytes = serde_json::to_vec(&run)?;
                ensure!(
                    bytes.len() <= self.config.max_state_bytes,
                    "replay state exceeds byte limit"
                );
                let compressed = zstd::bulk::compress(&bytes, 3)?;
                let sealed =
                    self.store()?
                        .key
                        .seal_bound("orchestrator.replay", &run.owner, &compressed)?;
                Ok(
                    json!({"type":"agent_message","id":format!("amsg_{}",uuid::Uuid::new_v4().simple()),
                    "author":ROOT,"recipient":ROOT,
                    "content":[{"type":"encrypted_content","encrypted_content":format!("enc_br_{}", URL_SAFE_NO_PAD.encode(serde_json::to_vec(&sealed)?))}]}),
                )
            })();
            match checkpoint {
                Ok(item) => {
                    let index = run.output().len();
                    run.push(item, ROOT)?;
                    if let Some(events) = &events {
                        emit_item(events, index, &run.output()[index]).await;
                    }
                }
                Err(_) => {
                    run.finish("failed");
                    run.response["error"] = json!({"code":"replay_limit_exceeded","message":"opaque replay state exceeds its limit; use stored orchestration"});
                }
            }
        }
        let committed = self.persist(&run);
        if let Ok(mut active) = self.active.lock() {
            active.remove(&id);
        }
        committed?;
        if let Some(events) = &events {
            let kind = match run.response["status"].as_str() {
                Some("completed") => "response.completed",
                Some("incomplete") => "response.incomplete",
                _ => "response.failed",
            };
            let _ = events
                .send(json!({"type":kind,"response":run.response}))
                .await;
        }
        Ok(run.response)
    }

    async fn drive(
        &self,
        state: Arc<Mutex<Run>>,
        model: &dyn Model,
        events: Option<&mpsc::Sender<Value>>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        use futures::future::BoxFuture;
        let scheduler = Arc::new(super::scheduler::Scheduler::new(&self.config));
        let (upstream_events, mut upstream_inbox) = mpsc::channel::<(String, Value)>(128);
        let mut stream_state = super::streaming::StreamState::default();
        let initial = state
            .lock()
            .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?
            .response
            .clone();
        if let Some(events) = events {
            let _ = events
                .send(json!({"type":"response.created","response":initial}))
                .await;
            let _ = events
                .send(json!({"type":"response.in_progress","response":initial}))
                .await;
        }
        let requested = state
            .lock()
            .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?
            .request["multi_agent"]["max_concurrent_subagents"]
            .as_u64()
            .unwrap_or(3) as usize;
        let concurrency = (requested + 1).min(self.config.max_concurrent_models);
        let mut running: FuturesUnordered<BoxFuture<'_, Completion>> = FuturesUnordered::new();
        let mut agent_cancels = BTreeMap::<String, CancellationToken>::new();
        let mut tool_cancels = BTreeMap::<String, (String, CancellationToken)>::new();
        loop {
            ensure!(!cancel.is_cancelled(), "response cancelled");
            let (ready, tools, updates) = {
                let mut run = state
                    .lock()
                    .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
                for (name, token) in &agent_cancels {
                    if run
                        .agents
                        .get(name)
                        .is_some_and(|agent| agent.status == Status::Interrupted)
                    {
                        token.cancel();
                    }
                }
                for (name, token) in tool_cancels.values() {
                    if run
                        .agents
                        .get(name)
                        .is_some_and(|agent| agent.status == Status::Interrupted)
                    {
                        token.cancel();
                    }
                }
                let before = run.output().len();
                collaboration::wake_mailboxes(&mut run, &self.store()?.key)?;
                let updates = run.output()[before..].to_vec();
                let mut child_slots = requested.saturating_sub(
                    agent_cancels
                        .keys()
                        .filter(|name| name.as_str() != ROOT)
                        .count(),
                );
                let terminal = run.response["status"] != "in_progress";
                let ready = run
                    .agents
                    .iter()
                    .filter(|(name, agent)| {
                        !terminal
                            && agent.status == Status::Ready
                            && !agent_cancels.contains_key(name.as_str())
                            && !run
                                .pending
                                .values()
                                .chain(run.hosted_pending.values())
                                .any(|pending| pending.agent == **name)
                    })
                    .filter(|(name, _)| {
                        if name.as_str() == ROOT {
                            true
                        } else if child_slots > 0 {
                            child_slots -= 1;
                            true
                        } else {
                            false
                        }
                    })
                    .take(concurrency.saturating_sub(agent_cancels.len()))
                    .map(|(name, _)| name.clone())
                    .collect::<Vec<_>>();
                let mut tools = run
                    .hosted_pending
                    .iter()
                    .filter(|(id, _)| {
                        !terminal
                            && !tool_cancels.contains_key(id.as_str())
                            && !run.hosted_results.contains_key(id.as_str())
                    })
                    .map(|(id, pending)| (id.clone(), pending.clone()))
                    .collect::<Vec<_>>();
                tools.sort_by_key(|(_, pending)| pending.sequence);
                if !updates.is_empty() {
                    self.persist(&run)?;
                }
                (ready, tools, updates)
            };
            if let Some(events) = events {
                for item in updates {
                    let index = state
                        .lock()
                        .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?
                        .output()
                        .iter()
                        .position(|v| v["id"] == item["id"])
                        .unwrap_or(0);
                    emit_item(events, index, &item).await;
                }
            }
            for name in ready {
                stream_state.begin(&name);
                let (request, fork, owner, context, context_only, local_tools) = {
                    let mut run = state
                        .lock()
                        .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
                    if !run.context.enabled {
                        ensure!(
                            run.model_calls < self.config.max_model_calls,
                            "task model-call budget exhausted"
                        );
                        run.model_calls += 1;
                    }
                    let agent = run.agents.get_mut(&name).context("missing agent")?;
                    agent.followup = false;
                    for message in std::mem::take(&mut agent.mailbox) {
                        agent.history.push(
                            json!({"role":"user","content":format!("Agent message: {message}")}),
                        );
                    }
                    let fork = agent.history.clone();
                    (
                        model_request(&run, &name)?,
                        fork,
                        run.owner.clone(),
                        run.context.enabled,
                        run.context.enabled
                            && run.context.mode != super::compaction::Mode::Automatic,
                        !run.context.enabled || run.context.local_tools,
                    )
                };
                let mut request = request;
                if let Some(local) = &self.local_tools
                    && local_tools
                {
                    let tools = local.declarations(&owner).await?;
                    if request.get("tools").is_none() {
                        request["tools"] = json!([]);
                    }
                    let declarations = request["tools"].as_array_mut().context("invalid tools")?;
                    ensure!(
                        !declarations.iter().any(|tool| tool["name"]
                            .as_str()
                            .is_some_and(super::local::LocalTools::owns)),
                        "reserved local tool name"
                    );
                    declarations.extend(tools);
                }
                let (mut request, prepared) = self.prepare_tools(request, &owner).await?;
                let hidden = request["tools"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|tool| tool["name"].as_str())
                    .filter(|name| {
                        name.starts_with(PREFIX)
                            || super::local::LocalTools::owns(name)
                            || prepared.owned.contains(*name)
                    })
                    .collect::<Vec<_>>();
                request["__orchestrator_hidden_tools"] = json!(hidden);
                let id = uuid::Uuid::new_v4().to_string();
                request["__orchestrator_request_id"] = json!(id);
                {
                    let mut run = state
                        .lock()
                        .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
                    let agent = run.agents.get_mut(&name).context("missing agent")?;
                    agent.request_id = Some(id);
                    if !context {
                        agent.status = Status::ModelIntent;
                    }
                    self.persist(&run)?;
                }
                let interrupted = cancel.child_token();
                agent_cancels.insert(name.clone(), interrupted.clone());
                let scheduler = scheduler.clone();
                let live = state.clone();
                let sender = upstream_events.clone();
                let streaming = events.is_some();
                let output_events = events.cloned();
                running.push(Box::pin(async move {
                    let result = {
                    let response = async {
                        let _slot = scheduler.model_slot().await?;
                        {
                            let run = live.lock().map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
                            if run.response["status"] != "in_progress" { return Ok((json!({"status":run.response["status"],"output":[],"usage":{"input_tokens":0,"output_tokens":0},"incomplete_details":run.response["incomplete_details"],"error":run.response["error"]}), fork.clone())); }
                        }
                        if !streaming {
                            if context {
                                let (response, fork) = self.context_model_step(&live, &name, model, request, (output_events.as_ref(), None), &interrupted).await?;
                                return Ok((response.unwrap_or_else(|| json!({"status":"completed","output":[]})), fork));
                            }
                            return model.generate(request).await.map(|response| (response, fork.clone()));
                        }
                        let (tx, mut rx) = mpsc::channel(64);
                        request["stream"] = json!(true);
                        let generation = async {
                            if context {
                                let (response, fork) = self.context_model_step(&live, &name, model, request, (output_events.as_ref(), Some(tx)), &interrupted).await?;
                                Ok((response.unwrap_or_else(|| json!({"status":"completed","output":[]})), fork))
                            } else { model.generate_stream(request, tx).await.map(|response| (response, fork.clone())) }
                        };
                        tokio::pin!(generation);
                        loop {
                            tokio::select! {
                                biased;
                                Some(event) = rx.recv() => { let _ = sender.send((name.clone(), event)).await; }
                                result = &mut generation => {
                                    while let Ok(event) = rx.try_recv() { let _ = sender.send((name.clone(), event)).await; }
                                    return result;
                                }
                            }
                        }
                    };
                    tokio::pin!(response);
                    tokio::select! {
                        biased;
                        _ = interrupted.cancelled() => {
                            let committed = context_only && live.lock().map(|run| run.forced_compaction_committed()).unwrap_or(false);
                            if committed { response.await } else { Err(anyhow::anyhow!("agent interrupted")) }
                        },
                        result = &mut response => result,
                    }
                    };
                    let (response, fork) = match result { Ok((response, fork)) => (Ok(response), fork), Err(error) => (Err(error), fork) };
                    Completion::Model(ModelCompletion { name, fork, prepared_tools: prepared, response, interrupted: false, context_only })
                }));
            }
            for (call_id, pending) in tools {
                let effect = self.tool_effect(&state, &pending)?;
                let admission = scheduler.plan_tool(effect)?;
                let interrupted = cancel.child_token();
                tool_cancels.insert(
                    call_id.clone(),
                    (pending.agent.clone(), interrupted.clone()),
                );
                let state = state.clone();
                let scheduler = scheduler.clone();
                running.push(Box::pin(async move {
                    let result = self
                        .dispatch_tool(
                            &state,
                            &scheduler,
                            (&call_id, &pending),
                            admission,
                            model,
                            &interrupted,
                        )
                        .await;
                    Completion::Tool {
                        call_id,
                        pending,
                        result,
                    }
                }));
            }
            if running.is_empty() {
                let mut run = state
                    .lock()
                    .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
                if run.response["status"] != "in_progress"
                    || !run.pending.is_empty()
                    || run
                        .agents
                        .values()
                        .all(|a| matches!(a.status, Status::Idle | Status::Interrupted))
                {
                    return Ok(());
                }
                let waiting = run
                    .agents
                    .iter()
                    .filter(|(_, a)| a.status == Status::Waiting)
                    .map(|(name, _)| name.clone())
                    .collect::<Vec<_>>();
                ensure!(!waiting.is_empty(), "no runnable agent");
                for name in waiting {
                    run.agents
                        .get_mut(&name)
                        .context("unknown agent")?
                        .mailbox
                        .push(json!({"timeout":true}));
                }
                continue;
            }
            let completion = tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let committed = state.lock().map_err(|_| anyhow::anyhow!("scheduler unavailable"))?.forced_compaction_committed();
                    if committed {
                        running.next().await.context("missing committed compaction")?
                    } else {
                    let aborted = {
                        let mut run = state.lock().map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
                        let mut aborted = Vec::new();
                        for agent in agent_cancels.keys() { aborted.extend(stream_state.abort(agent, &mut run)?); }
                        aborted
                    };
                    if let Some(events) = events { for event in aborted { let _ = events.send(event).await; } }
                    anyhow::bail!("cancelled with active dispatches; completion requires reconciliation");
                    }
                },
                Some((agent, event)) = upstream_inbox.recv() => {
                    let projected = {
                        let mut run = state.lock().map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
                        stream_state.event(&agent, event, &mut run)?
                    };
                    if let Some(events) = events { for event in projected { let _ = events.send(event).await; } }
                    continue;
                }
                result = running.next() => result.context("missing dispatch result")?,
            };
            let mut projection = Vec::new();
            while let Ok((agent, event)) = upstream_inbox.try_recv() {
                let mut run = state
                    .lock()
                    .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
                projection.extend(stream_state.event(&agent, event, &mut run)?);
            }
            let mut dispatch_error = None;
            let updates = {
                let mut run = state
                    .lock()
                    .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
                let before = run.output().len();
                match completion {
                    Completion::Model(mut completion) => {
                        completion.interrupted = agent_cancels
                            .remove(&completion.name)
                            .is_some_and(|token| token.is_cancelled());
                        projection.extend(self.finish_model(
                            &mut run,
                            completion,
                            &agent_cancels,
                            &mut stream_state,
                        )?);
                    }
                    Completion::Tool {
                        call_id,
                        pending,
                        result,
                    } => {
                        tool_cancels.remove(&call_id);
                        let output = match result {
                            Ok(output) => output,
                            Err(error) => {
                                run.push(json!({"type":"mcp_call","name":pending.name,"server_label":if super::local::LocalTools::owns(&pending.name) {"local"} else {"bitrouter"},"arguments":pending.arguments,"output":null,"status":"failed","error":error.to_string()}), &pending.agent)?;
                                dispatch_error = Some(error);
                                Value::Null
                            }
                        };
                        if dispatch_error.is_none() {
                            run.hosted_results.insert(call_id.clone(), output.clone());
                            run.tool_intents.remove(&call_id);
                            let failed = output.get("error").is_some()
                                || matches!(
                                    output["type"].as_str(),
                                    Some("error_text" | "error_json" | "execution_denied")
                                )
                                || output["value"]["status"] == "error";
                            let error = if failed {
                                Value::String(
                                    output
                                        .get("error")
                                        .or_else(|| output.get("value"))
                                        .map(|value| {
                                            value
                                                .as_str()
                                                .map(str::to_owned)
                                                .unwrap_or_else(|| value.to_string())
                                        })
                                        .unwrap_or_else(|| output.to_string()),
                                )
                            } else {
                                Value::Null
                            };
                            run.push(json!({"type":"mcp_call","id":format!("mcp_{}",uuid::Uuid::new_v4().simple()),"name":pending.name,"server_label":if super::local::LocalTools::owns(&pending.name) {"local"} else {"bitrouter"},"arguments":pending.arguments,"output":output.to_string(),"status":if failed {"failed"} else {"completed"},"error":error}), &pending.agent)?;
                            let mut batch = run
                                .hosted_pending
                                .iter()
                                .filter(|(_, call)| call.agent == pending.agent)
                                .map(|(id, call)| (id.clone(), call.clone()))
                                .collect::<Vec<_>>();
                            if batch
                                .iter()
                                .all(|(id, _)| run.hosted_results.contains_key(id))
                            {
                                batch.sort_by_key(|(_, call)| call.sequence);
                                for (id, call) in batch {
                                    let output = run
                                        .hosted_results
                                        .remove(&id)
                                        .context("missing hosted result")?;
                                    run.tool_result(&call.agent, &call.upstream_call_id, output)?;
                                    run.hosted_pending.remove(&id);
                                }
                            }
                            if !run
                                .pending
                                .values()
                                .chain(run.hosted_pending.values())
                                .any(|p| p.agent == pending.agent)
                            {
                                let agent = run
                                    .agents
                                    .get_mut(&pending.agent)
                                    .context("missing agent")?;
                                if agent.status != Status::Interrupted {
                                    agent.status = if agent.wait_call.is_some() {
                                        Status::Waiting
                                    } else {
                                        Status::Ready
                                    };
                                }
                            }
                        }
                    }
                }
                self.persist(&run)?;
                run.output()[before..]
                    .iter()
                    .enumerate()
                    .map(|(i, item)| (before + i, item.clone()))
                    .collect::<Vec<_>>()
            };
            let completed_ids = projection
                .iter()
                .filter(|event| event["type"] == "response.output_item.done")
                .filter_map(|event| event["item"]["id"].as_str().map(str::to_owned))
                .collect::<std::collections::BTreeSet<_>>();
            if let Some(events) = events {
                for event in projection {
                    let _ = events.send(event).await;
                }
                for (index, item) in updates {
                    if !item["id"]
                        .as_str()
                        .is_some_and(|id| completed_ids.contains(id))
                    {
                        emit_item(events, index, &item).await;
                    }
                }
            }
            if let Some(error) = dispatch_error {
                return Err(error);
            }
        }
    }

    fn tool_effect(
        &self,
        state: &Arc<Mutex<Run>>,
        pending: &Pending,
    ) -> Result<super::scheduler::Effect> {
        let local = super::local::LocalTools::owns(&pending.name);
        let parallel = state
            .lock()
            .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?
            .request["parallel_tool_calls"]
            != false;
        let effect = if !parallel {
            super::scheduler::Effect::Exclusive
        } else if local {
            super::local::LocalTools::effect(&pending.name)
        } else {
            #[cfg(feature = "server-tools")]
            {
                self.server_tools
                    .as_ref()
                    .map(|tools| tools.effect(&pending.name))
                    .unwrap_or(super::scheduler::Effect::Exclusive)
            }
            #[cfg(not(feature = "server-tools"))]
            {
                super::scheduler::Effect::Exclusive
            }
        };
        Ok(effect)
    }

    async fn dispatch_tool(
        &self,
        state: &Arc<Mutex<Run>>,
        scheduler: &Arc<super::scheduler::Scheduler>,
        call: (&str, &Pending),
        admission: super::scheduler::PlannedTool,
        model: &dyn Model,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let (call_id, pending) = call;
        let local = super::local::LocalTools::owns(&pending.name);
        let _permit = tokio::select! { biased; _ = cancel.cancelled() => return Ok(json!({"error":"agent interrupted before tool dispatch"})), permit = admission.acquire() => permit? };
        let (owner, request) = {
            let run = state
                .lock()
                .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
            if run.response["status"] != "in_progress"
                || run
                    .agents
                    .get(&pending.agent)
                    .is_some_and(|agent| agent.status == Status::Interrupted)
            {
                return Ok(json!({"error":"agent interrupted before tool dispatch"}));
            }
            (run.owner.clone(), model_request(&run, &pending.agent)?)
        };
        model.authorize_tool(&owner).await?;
        if cancel.is_cancelled() {
            return Ok(json!({"error":"agent interrupted before tool dispatch"}));
        }
        let (_, prepared) = self.prepare_tools(request, &owner).await?;
        ensure!(
            local || prepared.owned.contains(&pending.name),
            "hosted tool is no longer available"
        );
        {
            let mut run = state
                .lock()
                .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
            if cancel.is_cancelled()
                || run.response["status"] != "in_progress"
                || run
                    .agents
                    .get(&pending.agent)
                    .is_some_and(|agent| agent.status == Status::Interrupted)
            {
                return Ok(json!({"error":"agent interrupted before tool dispatch"}));
            }
            run.tool_intents.insert(call_id.into(), json!({"agent":pending.agent,"call_id":call_id,"tool":pending.name,"arguments":pending.arguments}));
            self.persist(&run)?;
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => anyhow::bail!("cancelled during hosted tool; completion requires reconciliation"),
            result = async {
                if local { self.local_tools.as_ref().context("local tools are disabled")?.execute(&owner, &pending.name, &pending.arguments, cancel).await }
                else { self.server_tool(&prepared, pending, state.clone(), scheduler.clone(), model).await }
            } => result,
        }
    }

    fn finish_model(
        &self,
        run: &mut Run,
        completion: ModelCompletion,
        agent_cancels: &BTreeMap<String, CancellationToken>,
        stream_state: &mut super::streaming::StreamState,
    ) -> Result<Vec<Value>> {
        let ModelCompletion {
            name,
            fork,
            prepared_tools,
            response,
            interrupted,
            context_only,
        } = completion;
        let name = name.as_str();
        let fork = fork.as_slice();
        let mut projection = Vec::new();
        if context_only && response.is_ok() {
            return Ok(projection);
        }
        if response.is_err() {
            projection.extend(stream_state.abort(name, run)?);
        }
        if response.is_err()
            && (interrupted
                || run
                    .agents
                    .get(name)
                    .is_some_and(|a| a.status == Status::Interrupted))
        {
            run.usage_known = false;
            run.executions.push(json!({"agent":name,
                    "request_id":run.agents.get(name).and_then(|agent| agent.request_id.as_deref()),
                    "status":"interrupted","evidence":null}));
            self.persist(run)?;
            return Ok(projection);
        }
        if response.is_err() {
            run.usage_known = false;
        }
        let response = response?;
        if run.context.enabled
            && let Some(child) = run
                .agents
                .get(name)
                .and_then(|agent| agent.request_id.as_ref())
                .and_then(|id| run.context.children.get_mut(id))
        {
            child.phase = super::compaction::Phase::Completed;
        }
        run.executions.push(json!({"agent":name,"request_id":run.agents.get(name).and_then(|a|a.request_id.as_deref()),
                "evidence":response.get("__orchestrator_execution")}));
        let usage = &response["usage"];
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
        run.reasoning_tokens = run.reasoning_tokens.saturating_add(
            usage["output_tokens_details"]["reasoning_tokens"]
                .as_u64()
                .unwrap_or(0),
        );
        run.usage_known &= usage["input_tokens"].is_u64() && usage["output_tokens"].is_u64();
        if run.context.enabled {
            run.usage_known &= super::compaction::usage(&response).is_ok();
            run.cache_write_tokens = run.cache_write_tokens.saturating_add(
                usage["input_tokens_details"]["cache_write_tokens"]
                    .as_u64()
                    .unwrap_or(0),
            );
        }
        // A native terminal is observed even when its status is failed or incomplete.
        if let Some(agent) = run.agents.get_mut(name)
            && agent.status != Status::Interrupted
        {
            agent.status = Status::Idle;
        }
        if response["status"] != "completed" {
            let status = if response["status"] == "incomplete" {
                "incomplete"
            } else {
                "failed"
            };
            run.finish(status);
            run.response["incomplete_details"] = response["incomplete_details"].clone();
            run.response["error"] = response["error"].clone();
            if let Some(items) = response["output"].as_array() {
                for item in items {
                    if item["type"] == "function_call" {
                        let tool = item["name"].as_str().unwrap_or("");
                        if item.get("namespace").is_none_or(Value::is_null)
                            && (tool.starts_with(PREFIX)
                                || super::local::LocalTools::owns(tool)
                                || prepared_tools.owned.contains(tool))
                        {
                            continue;
                        }
                    }
                    let mut public = stream_state
                        .public_item(name, item)
                        .unwrap_or_else(|| item.clone());
                    if public["type"] == "function_call" {
                        if stream_state.public_item(name, item).is_none() {
                            let call_id = format!("call_br_{}", uuid::Uuid::new_v4().simple());
                            public["id"] = json!(format!("fc_{call_id}"));
                            public["call_id"] = json!(call_id);
                        }
                        public["status"] = json!("incomplete");
                    }
                    let public_id = public["id"].clone();
                    run.push(public, name)?;
                    let public = if let Some(public) =
                        run.output().iter().find(|public| public["id"] == public_id)
                    {
                        public.clone()
                    } else {
                        run.output()
                            .last()
                            .context("missing partial output")?
                            .clone()
                    };
                    projection.extend(stream_state.finish_item(name, item, &public, run)?);
                }
            }
            return Ok(projection);
        }
        let items = response["output"]
            .as_array()
            .context("upstream response has no output")?;
        let mut call_ids = std::collections::BTreeSet::new();
        for item in items.iter().filter(|item| item["type"] == "function_call") {
            let id = item["call_id"]
                .as_str()
                .filter(|id| !id.is_empty())
                .context("tool call identity missing")?;
            ensure!(call_ids.insert(id), "duplicate native tool call identity");
        }
        run.tool_calls = run.tool_calls.saturating_add(
            items
                .iter()
                .filter(|i| i["type"] == "function_call")
                .count(),
        );
        ensure!(
            run.tool_calls <= self.config.max_tool_calls,
            "task tool-call budget exhausted"
        );
        if run
            .agents
            .get(name)
            .is_some_and(|a| a.status == Status::Interrupted)
        {
            // Preserve the paid result, but do not dispatch its proposed effects.
            run.agents
                .get_mut(name)
                .context("unknown agent")?
                .history
                .extend(
                    items
                        .iter()
                        .filter(|i| i["type"] != "function_call")
                        .cloned(),
                );
            self.persist(run)?;
            return Ok(projection);
        }
        let agent = run.agents.get_mut(name).context("unknown agent")?;
        agent.status = Status::Idle;
        if run.context.enabled {
            if super::compaction::bound_context(&json!(items)) {
                agent.memory.affinity = agent
                    .request_id
                    .as_ref()
                    .and_then(|id| run.context.children.get(id))
                    .map(|child| child.admission.target.clone());
            }
            agent.memory.groups.push(super::compaction::Group {
                id: agent
                    .request_id
                    .clone()
                    .context("model group identity missing")?,
                start: agent.history.len(),
                calls: BTreeMap::new(),
            });
        }
        agent.history.extend(items.clone());
        #[cfg(feature = "server-tools")]
        if items.iter().any(|item| {
            item["type"] == "function_call"
                && item.get("namespace").is_none_or(Value::is_null)
                && item["name"]
                    .as_str()
                    .is_some_and(|name| prepared_tools.owned.contains(name))
        }) {
            let tools = self
                .server_tools
                .as_ref()
                .context("server tools unavailable")?;
            ensure!(
                agent.server_tool_rounds < tools.config().max_iterations,
                "server tool iteration limit exhausted"
            );
            agent.server_tool_rounds += 1;
        }
        let mut final_text = String::new();
        for item in items {
            if item["type"] == "function_call" {
                ensure!(
                    run.request["tool_choice"] != "none",
                    "model proposed a tool despite tool_choice none"
                );
                let sequence = run.tool_sequence;
                run.tool_sequence += 1;
                let tool = item["name"].as_str().context("tool name missing")?;
                ensure!(
                    !super::local::LocalTools::owns(tool)
                        || !run.context.enabled
                        || run.context.local_tools,
                    "local tool is not eligible for this execution profile"
                );
                let call_id = item["call_id"]
                    .as_str()
                    .context("tool call identity missing")?;
                let arguments = item["arguments"]
                    .as_str()
                    .context("tool arguments missing")?;
                let public_call_id = stream_state
                    .public_item(name, item)
                    .and_then(|item| item["call_id"].as_str().map(str::to_owned))
                    .unwrap_or_else(|| format!("call_br_{}", uuid::Uuid::new_v4().simple()));
                if run.context.enabled {
                    run.agents
                        .get_mut(name)
                        .and_then(|agent| agent.memory.groups.last_mut())
                        .context("missing model group")?
                        .calls
                        .insert(call_id.into(), public_call_id.clone());
                }
                let namespaced = item.get("namespace").is_some_and(|v| !v.is_null());
                if let Some(action) = tool.strip_prefix(PREFIX)
                    && run.request["multi_agent"]["enabled"] == true
                    && !namespaced
                {
                    run.push(json!({"type":"multi_agent_call","id":format!("mac_{}",uuid::Uuid::new_v4().simple()),
                            "call_id":public_call_id,"action":action,"arguments":serde_json::to_string(&super::messages::redact(&self.store()?.key, &run.owner, &serde_json::from_str::<Value>(arguments)?)?)?}), name)?;
                    let output = match collaboration::execute(
                        run,
                        name,
                        action,
                        arguments,
                        call_id,
                        collaboration::ExecutionContext {
                            fork_history: fork,
                            max_agents: self.config.max_agents,
                            key: &self.store()?.key,
                        },
                    ) {
                        Ok(output) => output,
                        Err(error) => Some(json!({"error":error.to_string()})),
                    };
                    if let Some(output) = output {
                        if action == "interrupt_agent"
                            && let Some(target) = output["interrupted"].as_str()
                            && let Some(token) = agent_cancels.get(target)
                        {
                            token.cancel();
                            run.usage_known = false;
                        }
                        run.tool_result(name, call_id, output.clone())?;
                        run.push(
                            collaboration::hosted_result(
                                action,
                                &public_call_id,
                                &output,
                                &self.store()?.key,
                                &run.owner,
                            )?,
                            name,
                        )?;
                        let agent = run.agents.get_mut(name).context("unknown agent")?;
                        if agent.status == Status::Idle {
                            agent.status = Status::Ready;
                        }
                    } else {
                        run.agents
                            .get_mut(name)
                            .context("missing waiting agent")?
                            .wait_public_call = Some(public_call_id);
                    }
                } else if (prepared_tools.owned.contains(tool)
                    || super::local::LocalTools::owns(tool))
                    && !namespaced
                {
                    ensure!(
                        !run.hosted_pending.contains_key(&public_call_id),
                        "duplicate hosted call ID"
                    );
                    run.hosted_pending.insert(
                        public_call_id.clone(),
                        Pending {
                            agent: name.to_owned(),
                            name: tool.into(),
                            arguments: arguments.into(),
                            upstream_call_id: call_id.into(),
                            sequence,
                        },
                    );
                    run.agents.get_mut(name).context("missing agent")?.status = Status::WaitingTool;
                } else {
                    ensure!(
                        !run.pending.contains_key(&public_call_id),
                        "duplicate tool call identity"
                    );
                    run.pending.insert(
                        public_call_id.clone(),
                        Pending {
                            agent: name.to_owned(),
                            name: tool.into(),
                            arguments: arguments.into(),
                            upstream_call_id: call_id.into(),
                            sequence,
                        },
                    );
                    run.agents.get_mut(name).context("unknown agent")?.status = Status::WaitingTool;
                    let mut public = item.clone();
                    public["id"] = json!(format!("fc_{public_call_id}"));
                    public["call_id"] = json!(public_call_id);
                    let public_id = public["id"].clone();
                    run.push(public, name)?;
                    let public = run
                        .output()
                        .iter()
                        .find(|public| public["id"] == public_id)
                        .context("missing client function")?
                        .clone();
                    projection.extend(stream_state.finish_item(name, item, &public, run)?);
                }
            } else {
                if item["type"] == "message"
                    && let Some(content) = item["content"].as_array()
                {
                    for part in content {
                        if let Some(text) = part["text"].as_str() {
                            final_text.push_str(text);
                        }
                    }
                }
                let mut public = stream_state
                    .public_item(name, item)
                    .unwrap_or_else(|| item.clone());
                // Synthetic Responses phases have no Messages replay form.
                // Native single-conversation output must round-trip directly;
                // Multi-agent keeps its separate scheduler phase contract.
                if public["type"] == "message"
                    && !(run.request["multi_agent"]["enabled"] != true
                        && response.get("__orchestrator_native_compaction").is_some())
                {
                    let descendant_prefix = format!("{name}/");
                    let children_running = run.agents.iter().any(|(path, agent)| {
                        path.starts_with(&descendant_prefix)
                            && !matches!(agent.status, Status::Idle | Status::Interrupted)
                    });
                    let update_pending = run.agents.get(name).is_some_and(|agent| agent.followup);
                    let unfinished = children_running
                        || update_pending
                        || items.iter().any(|i| i["type"] == "function_call");
                    if unfinished || public.get("phase").is_none() {
                        public["phase"] = json!(if unfinished {
                            "commentary"
                        } else {
                            "final_answer"
                        });
                    }
                }
                run.push(public, name)?;
                let public = stream_state
                    .public_item(name, item)
                    .and_then(|public| {
                        run.output()
                            .iter()
                            .find(|item| item["id"] == public["id"])
                            .cloned()
                    })
                    .or_else(|| run.output().last().cloned())
                    .context("missing model output")?;
                projection.extend(stream_state.finish_item(name, item, &public, run)?);
            }
        }
        if let Some(agent) = run.agents.get_mut(name)
            && agent.status == Status::Idle
            && agent.followup
        {
            agent.status = Status::Ready;
        }
        if run
            .agents
            .get(name)
            .is_some_and(|a| a.status == Status::Idle)
            && let Some(parent) = run.agents[name].parent.clone()
        {
            let message = super::messages::item(
                &self.store()?.key,
                &run.owner,
                name,
                &parent,
                &json!({"answer":final_text}),
            )?;
            run.push(message, &parent)?;
            let parent = run.agents.get_mut(&parent).context("missing parent")?;
            parent
                .mailbox
                .push(json!({"author":name,"answer":final_text}));
            parent.followup = true;
            if parent.status == Status::Idle {
                parent.status = Status::Ready;
            }
        }
        Ok(projection)
    }
}

fn model_request(run: &Run, name: &str) -> Result<Value> {
    let mut request = run.request.clone();
    let object = request.as_object_mut().context("invalid stored request")?;
    for key in [
        "multi_agent",
        "previous_response_id",
        "background",
        "conversation",
        "context_management",
    ] {
        object.remove(key);
    }
    object.insert("store".into(), json!(false));
    object.insert("stream".into(), json!(false));
    object.insert(
        "input".into(),
        json!(run.agents.get(name).context("unknown agent")?.history),
    );
    run.agents
        .get(name)
        .context("unknown agent")?
        .memory
        .controls
        .apply(&mut request)?;
    if run.request["multi_agent"]["enabled"] == true {
        let instructions = request["instructions"].as_str().unwrap_or("");
        request["instructions"] = json!(format!(
            "{instructions}\n{}\nYour agent name is {name}.",
            collaboration::instructions()
        ));
        if request.get("tools").is_none() {
            request["tools"] = json!([]);
        }
        request["tools"]
            .as_array_mut()
            .context("tools must be an array")?
            .extend(collaboration::tools());
    }
    Ok(request)
}

pub(super) async fn emit_item(events: &mpsc::Sender<Value>, index: usize, item: &Value) {
    for event in super::streaming::item_events(index, item) {
        let _ = events.send(event).await;
    }
}
