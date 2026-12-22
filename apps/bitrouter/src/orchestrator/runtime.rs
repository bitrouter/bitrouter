//! One durable scheduler drives every agent and distinguishes hosted and client effects.
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use futures::{StreamExt, stream::FuturesUnordered};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::collaboration::{self, PREFIX};
use super::state::{Pending, ROOT, Run, Status};
use super::store::Store;
use crate::config::orchestrator::OrchestratorConfig;

#[async_trait]
pub(super) trait Model: Send + Sync {
    async fn generate(&self, request: Value) -> Result<Value>;
    async fn generate_stream(&self, request: Value, _events: mpsc::Sender<Value>) -> Result<Value> {
        self.generate(request).await
    }
    async fn authorize_tool(&self, _owner: &str) -> Result<()> {
        Ok(())
    }
    async fn authorize_acp(&self, owner: &str) -> Result<()> {
        self.authorize_tool(owner).await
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
}

struct ToolOutput {
    output: Value,
    failed: bool,
}

impl ToolOutput {
    fn local(output: Value) -> Self {
        let failed = output.get("error").is_some()
            || matches!(
                output["type"].as_str(),
                Some("error_text" | "error_json" | "execution_denied")
            )
            || output["value"]["status"] == "error";
        Self { output, failed }
    }
}

enum Completion {
    Model(ModelCompletion),
    Tool {
        call_id: String,
        pending: Pending,
        result: Result<ToolOutput>,
    },
}

struct ModelStreams {
    state: super::streaming::StreamState,
    sender: mpsc::Sender<(String, Value)>,
    inbox: mpsc::Receiver<(String, Value)>,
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
    ) -> Result<ToolOutput> {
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
            let (output, failed) =
                match tools.call_one_observed(&call, context, Some(&runner)).await {
                    super::server_tools::loop_controller::ToolCallOutcome::Observed {
                        output,
                        failed,
                    } => (output, failed),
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
            return Ok(ToolOutput {
                output: serde_json::to_value(output)?,
                failed,
            });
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

    fn validate_team_workspaces(&self, team: Option<&super::team::TeamBinding>) -> Result<()> {
        let Some(team) = team else {
            return Ok(());
        };
        for definition in std::iter::once(&team.root).chain(&team.members) {
            let agent = self
                .config
                .agents
                .get(definition)
                .context("team agent unavailable")?;
            if let Some(crate::config::orchestrator::HarnessConfig::Acp(harness)) =
                self.config.harnesses.get(&agent.harness)
            {
                ensure!(
                    !self
                        .store()?
                        .root
                        .starts_with(harness.workspace.canonicalize()?),
                    "unsupported_harness_capability: orchestrator state must be outside the ACP workspace"
                );
            }
        }
        Ok(())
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
        super::replay::reject_legacy(&request)?;
        let history = super::replay::has_history(&request);
        if history {
            ensure!(
                multi_agent_beta && request["multi_agent"]["enabled"] == true,
                "invalid_history: public history requires multi_agent.enabled and OpenAI-Beta: responses_multi_agent=v1"
            );
        }
        ensure!(
            !crate::tenancy::http::retired_execution_body(&request),
            "unsupported Responses members"
        );
        super::team::requested(&request)?;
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
        ensure!(
            request.get("context_management").is_none_or(Value::is_null),
            "context_management is not supported"
        );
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
                            .is_some_and(|name| name.starts_with(PREFIX))))
                ),
            "reserved collaboration tool name"
        );
        let previous = request["previous_response_id"].as_str().map(str::to_owned);
        if previous.is_none() && request["multi_agent"]["enabled"] == true && !history {
            ensure!(
                !request["input"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| matches!(
                        item["type"].as_str(),
                        Some("function_call" | "function_call_output")
                    ))),
                "invalid_history: client functions require attributed public history or a stored parent"
            );
        }
        if history {
            ensure!(
                previous.is_none(),
                "invalid_history: public history cannot accompany previous_response_id"
            );
        }
        ensure!(
            previous.is_none() || request["store"] != false,
            "unsupported_value: store=false cannot continue a stored parent; submit complete public history"
        );
        let restored = previous
            .as_ref()
            .map(|id| self.load_response(&owner, id))
            .transpose()?;
        let selected_team =
            super::team::admission(&self.config, &owner, &request, restored.as_ref())?;
        self.validate_team_workspaces(selected_team.as_ref())?;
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
                        item["role"] == "user"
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
                root.status = if root.wait_call.is_some() {
                    Status::Waiting
                } else {
                    Status::Ready
                };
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
            ] {
                if let Some(value) = request.get(name) {
                    run.request[name] = value.clone();
                }
            }
            super::team::apply(&mut run, selected_team)?;
            run.begin_response(previous.as_deref());
            self.persist(&run)?;
            return Ok(run);
        }
        let mut run = if history {
            super::replay::rehydrate(owner, request, &self.store()?.key, &self.config)
                .context("invalid_history")?
        } else {
            Run::new(owner, request)?
        };
        super::team::apply(&mut run, selected_team)?;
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
        let mut sessions = super::acp::Sessions::new();
        let outcome = async {
            self.prepare_acp(&state, model, &cancel, &mut sessions)
                .await?;
            self.drive(
                state.clone(),
                model,
                events.as_ref(),
                &cancel,
                &mut sessions,
            )
            .await
        }
        .await;
        let cleanup = super::acp::close_all(sessions).await;
        let outcome = match cleanup {
            Ok(()) => outcome,
            Err(error) => Err(error),
        };
        let outcome = outcome.and_then(|()| {
            let run = state
                .lock()
                .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
            ensure!(
                !run.nested_intents.keys().any(|key| key.starts_with("acp:")),
                "recovery_required: ACP prompt did not produce a settled handoff"
            );
            Ok(())
        });
        let mut run = state
            .lock()
            .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?
            .clone();
        if let Err(error) = outcome {
            if run.uncertain() {
                run.usage_known = false;
            }
            run.recovery_required = error.to_string().contains("recovery_required")
                || !run.nested_intents.is_empty()
                || run.tool_intent.is_some()
                || !run.tool_intents.is_empty()
                || run.agents.values().any(|a| a.status == Status::ModelIntent);
            run.finish("failed");
            run.response["error"] = json!({"code":if run.recovery_required {"recovery_required"} else if error.to_string().contains("unsupported_harness_capability") {"unsupported_harness_capability"} else if cancel.is_cancelled() {"response_cancelled"} else {"orchestration_failed"}, "message":error.to_string()});
        } else {
            let status = match run.response["status"].as_str() {
                Some("in_progress") => "completed",
                Some(status) => status,
                None => "failed",
            }
            .to_owned();
            // A sibling can settle after the first terminal model response.
            run.finish(&status);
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

    async fn prepare_acp(
        &self,
        state: &Arc<Mutex<Run>>,
        model: &dyn Model,
        cancel: &CancellationToken,
        sessions: &mut super::acp::Sessions,
    ) -> Result<()> {
        let (owner, definitions, tools) = {
            let run = state
                .lock()
                .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
            let definitions = if let Some(team) = &run.team {
                std::iter::once(team.root.clone())
                    .chain(team.members.clone())
                    .map(|definition| {
                        let agent = self
                            .config
                            .agents
                            .get(&definition)
                            .context("team member unavailable")?;
                        let model = if definition == team.root {
                            run.request["model"]
                                .as_str()
                                .context("root model missing")?
                        } else {
                            agent.model.as_deref().context("member model missing")?
                        };
                        let harness = self.config.harnesses.get(&agent.harness);
                        let selected =
                            if let Some(crate::config::orchestrator::HarnessConfig::Acp(config)) =
                                harness
                            {
                                Some((
                                    config.clone(),
                                    config
                                        .models
                                        .get(model)
                                        .context("ACP model unavailable")?
                                        .clone(),
                                ))
                            } else {
                                None
                            };
                        Ok((definition, selected))
                    })
                    .collect::<Result<Vec<_>>>()?
            } else {
                Vec::new()
            };
            (
                run.owner.clone(),
                definitions,
                super::collaboration::tools_for(&run),
            )
        };
        // Validate every selected ACP member before any native or adapter prompt.
        ensure!(
            definitions.len() <= self.config.max_agents,
            "team exceeds agent limit"
        );
        for (definition, selected) in definitions {
            if let Some((config, model_name)) = selected {
                model.authorize_acp(&owner).await?;
                let session = tokio::select! { _ = cancel.cancelled() => anyhow::bail!("response cancelled"), result = super::acp::Session::open(&config,&model_name,tools.clone()) => result? };
                sessions.insert(
                    format!("definition:{definition}"),
                    Arc::new(tokio::sync::Mutex::new(session)),
                );
            }
        }
        Ok(())
    }

    async fn drive(
        &self,
        state: Arc<Mutex<Run>>,
        model: &dyn Model,
        events: Option<&mpsc::Sender<Value>>,
        cancel: &CancellationToken,
        sessions: &mut super::acp::Sessions,
    ) -> Result<()> {
        let (sender, inbox) = mpsc::channel(128);
        let mut streams = ModelStreams {
            state: super::streaming::StreamState::default(),
            sender,
            inbox,
        };
        let outcome = self
            .drive_pending(state.clone(), model, events, cancel, sessions, &mut streams)
            .await;
        if outcome.is_err() {
            // Dispatch futures have been dropped. Drain their already-forwarded
            // deltas before closing every open item, including sibling agents.
            let projected = {
                let mut run = state
                    .lock()
                    .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
                let mut projected = Vec::new();
                while let Ok((agent, event)) = streams.inbox.try_recv() {
                    projected.extend(if event["type"] == "acp.public_event" {
                        vec![event["event"].clone()]
                    } else {
                        streams.state.event(&agent, event, &mut run)?
                    });
                }
                projected.extend(streams.state.abort_all(&mut run)?);
                projected
            };
            if let Some(events) = events {
                for event in projected {
                    let _ = events.send(event).await;
                }
            }
        }
        outcome
    }

    async fn drive_pending(
        &self,
        state: Arc<Mutex<Run>>,
        model: &dyn Model,
        events: Option<&mpsc::Sender<Value>>,
        cancel: &CancellationToken,
        sessions: &mut super::acp::Sessions,
        streams: &mut ModelStreams,
    ) -> Result<()> {
        use futures::future::BoxFuture;
        let scheduler = Arc::new(super::scheduler::Scheduler::new(&self.config));
        let ModelStreams {
            state: stream_state,
            sender: upstream_events,
            inbox: upstream_inbox,
        } = streams;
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
        // Model permits enforce inference concurrency. An ACP member waiting on
        // a hosted MCP action remains an active future but releases its permit.
        let concurrency = (requested + 1).min(self.config.max_concurrent_models);
        let mut running: FuturesUnordered<BoxFuture<'_, Completion>> = FuturesUnordered::new();
        let mut agent_cancels = BTreeMap::<String, CancellationToken>::new();
        let mut tool_cancels = BTreeMap::<String, (String, CancellationToken)>::new();
        let mut tool_tails = BTreeMap::<String, tokio::sync::oneshot::Receiver<()>>::new();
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
                        .filter(|name| {
                            name.as_str() != ROOT
                                && run
                                    .agents
                                    .get(*name)
                                    .is_none_or(|agent| agent.status != Status::Waiting)
                        })
                        .count(),
                );
                let active_count = agent_cancels
                    .keys()
                    .filter(|name| {
                        run.agents
                            .get(*name)
                            .is_none_or(|agent| agent.status != Status::Waiting)
                    })
                    .count();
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
                    .take(concurrency.saturating_sub(active_count))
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
                let (request, fork, owner) = {
                    let mut run = state
                        .lock()
                        .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
                    ensure!(
                        run.model_calls < self.config.max_model_calls,
                        "task model-call budget exhausted"
                    );
                    run.model_calls += 1;
                    let agent = run.agents.get_mut(&name).context("missing agent")?;
                    agent.followup = false;
                    for message in std::mem::take(&mut agent.mailbox) {
                        agent.history.push(
                            json!({"role":"user","content":format!("Agent message: {message}")}),
                        );
                    }
                    let fork = agent.history.clone();
                    (
                        model_request(&self.config, &run, &name)?,
                        fork,
                        run.owner.clone(),
                    )
                };
                let mut request = request;
                let binding = {
                    let run = state
                        .lock()
                        .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
                    super::team::binding(&self.config, &run, &name)?
                };
                let acp = if let super::team::AgentBinding::Acp {
                    config,
                    adapter_model,
                    ..
                } = binding
                {
                    model.authorize_acp(&owner).await?;
                    let session = if let Some(session) = sessions.get(&name) {
                        session.clone()
                    } else {
                        let definition = state
                            .lock()
                            .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?
                            .agents
                            .get(&name)
                            .and_then(|agent| agent.definition.clone())
                            .context("ACP definition missing")?;
                        let session = if let Some(session) =
                            sessions.remove(&format!("definition:{definition}"))
                        {
                            session
                        } else {
                            let tools = {
                                let run = state
                                    .lock()
                                    .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
                                super::collaboration::tools_for(&run)
                            };
                            Arc::new(tokio::sync::Mutex::new(
                                tokio::select! { _ = cancel.cancelled() => anyhow::bail!("response cancelled"), result = super::acp::Session::open(&config,&adapter_model,tools) => result? },
                            ))
                        };
                        sessions.insert(name.clone(), session.clone());
                        session
                    };
                    request["__acp_model"] = json!(adapter_model);
                    Some(session)
                } else {
                    None
                };
                if let Some(local) = &self.local_tools {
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
                    agent.status = Status::ModelIntent;
                    if acp.is_some() {
                        run.nested_intents.insert(
                            format!("acp:{name}"),
                            json!({"agent":name,"harness":"codex-acp","status":"prompt_intent"}),
                        );
                    }
                    self.persist(&run)?;
                }
                let interrupted = cancel.child_token();
                agent_cancels.insert(name.clone(), interrupted.clone());
                let scheduler = scheduler.clone();
                let live = state.clone();
                let sender = upstream_events.clone();
                let streaming = events.is_some();
                running.push(Box::pin(async move {
                    let response = async {
                        if let Some(session) = acp {
                            let context = super::acp_bridge::Context { runtime:self, model, run:live.clone(),agent:name.clone(),events:sender.clone(),cancel:interrupted.clone() };
                            return session.lock().await.prompt(request,context,scheduler).await;
                        }
                        let _slot = scheduler.model_slot().await?;
                        {
                            let run = live.lock().map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
                            if run.response["status"] != "in_progress" { return Ok(json!({"status":run.response["status"],"output":[],"usage":{"input_tokens":0,"output_tokens":0},"incomplete_details":run.response["incomplete_details"],"error":run.response["error"]})); }
                        }
                        if !streaming { return model.generate(request).await; }
                        let (tx, mut rx) = mpsc::channel(64);
                        let generation = model.generate_stream(request, tx);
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
                    let response = tokio::select! { biased; _ = interrupted.cancelled() => Err(anyhow::anyhow!("agent interrupted")), result = response => result };
                    Completion::Model(ModelCompletion { name, fork, prepared_tools: prepared, response, interrupted: false })
                }));
            }
            for (call_id, pending) in tools {
                let effect = self.tool_effect(&pending);
                let admission = scheduler.plan_tool(effect)?;
                // Keep per-agent proposal order without turning independent reads
                // into global write fences. Effect plans still cover every call.
                let (predecessor, finished) = if state
                    .lock()
                    .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?
                    .request["parallel_tool_calls"]
                    == false
                {
                    let (finished, next) = tokio::sync::oneshot::channel();
                    (
                        tool_tails.insert(pending.agent.clone(), next),
                        Some(finished),
                    )
                } else {
                    (None, None)
                };
                let interrupted = cancel.child_token();
                tool_cancels.insert(
                    call_id.clone(),
                    (pending.agent.clone(), interrupted.clone()),
                );
                let state = state.clone();
                let scheduler = scheduler.clone();
                running.push(Box::pin(async move {
                    if let Some(predecessor) = predecessor {
                        tokio::select! {
                            biased;
                            _ = interrupted.cancelled() => {},
                            _ = predecessor => {},
                        }
                    }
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
                    // Dropping also releases the next call on interruption/error.
                    drop(finished);
                    Completion::Tool {
                        call_id,
                        pending,
                        result,
                    }
                }));
            }
            {
                let mut run = state
                    .lock()
                    .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
                let parked = !agent_cancels.is_empty()
                    && tool_cancels.is_empty()
                    && agent_cancels.keys().all(|name| {
                        run.agents
                            .get(name)
                            .is_some_and(|agent| agent.status == Status::Waiting)
                    });
                let runnable = run
                    .agents
                    .values()
                    .any(|agent| matches!(agent.status, Status::Ready | Status::ModelIntent));
                if parked && !runnable {
                    ensure!(
                        run.pending.is_empty(),
                        "recovery_required: an ACP wait cannot cross a client tool handoff"
                    );
                    for agent in run.agents.values_mut().filter(|agent| {
                        agent.status == Status::Waiting && agent.wait_call.is_some()
                    }) {
                        agent.mailbox.push(json!({"timeout":true}));
                    }
                    continue;
                }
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
                    anyhow::bail!("cancelled with active dispatches; completion requires reconciliation");
                },
                Some((agent, event)) = upstream_inbox.recv() => {
                    let projected = {
                        let mut run = state.lock().map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
                        if event["type"] == "acp.public_event" { vec![event["event"].clone()] } else { stream_state.event(&agent, event, &mut run)? }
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
                projection.extend(if event["type"] == "acp.public_event" {
                    vec![event["event"].clone()]
                } else {
                    stream_state.event(&agent, event, &mut run)?
                });
            }
            // These events have updated StreamState's delivery ledger. Publish
            // them before processing a completion that may return an error.
            if let Some(events) = events {
                for event in projection.drain(..) {
                    let _ = events.send(event).await;
                }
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
                            stream_state,
                        )?);
                    }
                    Completion::Tool {
                        call_id,
                        pending,
                        result,
                    } => {
                        tool_cancels.remove(&call_id);
                        let ToolOutput { output, failed } = match result {
                            Ok(output) => output,
                            Err(error) => {
                                run.push(json!({"type":"mcp_call","name":pending.name,"server_label":if super::local::LocalTools::owns(&pending.name) {"local"} else {"bitrouter"},"arguments":pending.arguments,"output":null,"status":"failed","error":error.to_string()}), &pending.agent)?;
                                dispatch_error = Some(error);
                                ToolOutput {
                                    output: Value::Null,
                                    failed: true,
                                }
                            }
                        };
                        if dispatch_error.is_none() {
                            run.hosted_results.insert(call_id.clone(), output.clone());
                            run.tool_intents.remove(&call_id);
                            if !super::local::LocalTools::owns(&pending.name) {
                                run.agents
                                    .get_mut(&pending.agent)
                                    .context("missing agent")?
                                    .server_tool_round_failed |= failed;
                            }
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
                                #[cfg(feature = "server-tools")]
                                if batch
                                    .iter()
                                    .any(|(_, call)| !super::local::LocalTools::owns(&call.name))
                                {
                                    let agent = run
                                        .agents
                                        .get_mut(&pending.agent)
                                        .context("missing agent")?;
                                    agent.server_tool_consecutive_errors =
                                        if std::mem::take(&mut agent.server_tool_round_failed) {
                                            agent.server_tool_consecutive_errors.saturating_add(1)
                                        } else {
                                            0
                                        };
                                    let limit = self
                                        .server_tools
                                        .as_ref()
                                        .context("server tools unavailable")?
                                        .config()
                                        .max_consecutive_errors;
                                    if agent.server_tool_consecutive_errors >= limit {
                                        run.finish("incomplete");
                                        run.response["incomplete_details"] =
                                            json!({"reason":"tool_errors"});
                                    }
                                }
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

    fn tool_effect(&self, pending: &Pending) -> super::scheduler::Effect {
        let local = super::local::LocalTools::owns(&pending.name);
        if local {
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
        }
    }

    async fn dispatch_tool(
        &self,
        state: &Arc<Mutex<Run>>,
        scheduler: &Arc<super::scheduler::Scheduler>,
        call: (&str, &Pending),
        admission: super::scheduler::PlannedTool,
        model: &dyn Model,
        cancel: &CancellationToken,
    ) -> Result<ToolOutput> {
        let (call_id, pending) = call;
        let local = super::local::LocalTools::owns(&pending.name);
        let _permit = tokio::select! { biased; _ = cancel.cancelled() => return Ok(ToolOutput::local(json!({"error":"agent interrupted before tool dispatch"}))), permit = admission.acquire() => permit? };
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
                return Ok(ToolOutput::local(
                    json!({"error":"agent interrupted before tool dispatch"}),
                ));
            }
            (
                run.owner.clone(),
                model_request(&self.config, &run, &pending.agent)?,
            )
        };
        model.authorize_tool(&owner).await?;
        if cancel.is_cancelled() {
            return Ok(ToolOutput::local(
                json!({"error":"agent interrupted before tool dispatch"}),
            ));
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
                return Ok(ToolOutput::local(
                    json!({"error":"agent interrupted before tool dispatch"}),
                ));
            }
            run.tool_intents.insert(call_id.into(), json!({"agent":pending.agent,"call_id":call_id,"tool":pending.name,"arguments":pending.arguments}));
            self.persist(&run)?;
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => anyhow::bail!("cancelled during hosted tool; completion requires reconciliation"),
            result = async {
                if local { self.local_tools.as_ref().context("local tools are disabled")?.execute(&owner, &pending.name, &pending.arguments, cancel).await.map(ToolOutput::local) }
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
        } = completion;
        let name = name.as_str();
        let fork = fork.as_slice();
        let mut projection = Vec::new();
        if response.is_err()
            && (interrupted
                || run
                    .agents
                    .get(name)
                    .is_some_and(|a| a.status == Status::Interrupted))
        {
            projection.extend(stream_state.abort(name, run)?);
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
        if response["status"] == "completed" {
            run.nested_intents.remove(&format!("acp:{name}"));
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
            ensure!(
                agent.server_tool_consecutive_errors < tools.config().max_consecutive_errors,
                "server tool consecutive-error limit exhausted"
            );
            agent.server_tool_rounds += 1;
            agent.server_tool_round_failed = false;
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
                if public["type"] == "message" {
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

fn model_request(config: &OrchestratorConfig, run: &Run, name: &str) -> Result<Value> {
    let mut request = run.request.clone();
    let object = request.as_object_mut().context("invalid stored request")?;
    for key in [
        "multi_agent",
        "previous_response_id",
        "background",
        "conversation",
        "context_management",
        "bitrouter",
    ] {
        object.remove(key);
    }
    object.insert("store".into(), json!(false));
    object.insert("stream".into(), json!(false));
    let model = match super::team::binding(config, run, name)? {
        super::team::AgentBinding::Native { model }
        | super::team::AgentBinding::Acp { model, .. } => model,
    };
    object.insert("model".into(), json!(model));
    object.insert(
        "input".into(),
        json!(run.agents.get(name).context("unknown agent")?.history),
    );
    if run.request["multi_agent"]["enabled"] == true {
        let instructions = request["instructions"].as_str().unwrap_or("");
        request["instructions"] = json!(format!(
            "{instructions}\n{}\nYour agent name is {name}.",
            collaboration::instructions(run)
        ));
        if request.get("tools").is_none() {
            request["tools"] = json!([]);
        }
        request["tools"]
            .as_array_mut()
            .context("tools must be an array")?
            .extend(collaboration::tools_for(run));
    }
    Ok(request)
}

pub(super) async fn emit_item(events: &mpsc::Sender<Value>, index: usize, item: &Value) {
    for event in super::streaming::item_events(index, item) {
        let _ = events.send(event).await;
    }
}
