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
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::collaboration::{self, PREFIX};
use super::state::{Pending, ROOT, Run, Status};
use super::store::Store;
use crate::config::orchestrator::OrchestratorConfig;

#[async_trait]
pub(super) trait Model: Send + Sync {
    async fn generate(&self, request: Value) -> Result<Value>;
    async fn authorize_tool(&self, _owner: &str) -> Result<()> {
        Ok(())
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
    pub inject: mpsc::Sender<Injection>,
}

pub(super) struct Injection {
    pub items: Vec<Value>,
    pub reply: oneshot::Sender<std::result::Result<(), String>>,
}

#[derive(Default)]
struct PreparedTools {
    owned: std::collections::BTreeSet<String>,
    #[cfg(feature = "server-tools")]
    context: Option<super::server_tools::toolset::ToolContext>,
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
        name: &str,
        arguments: &str,
        call_id: &str,
        run: &mut Run,
        model: &dyn Model,
    ) -> Result<Value> {
        #[cfg(feature = "server-tools")]
        if let (Some(tools), Some(context)) = (&self.server_tools, &prepared.context) {
            let call = super::server_tools::classify::RouterCall {
                id: call_id.into(),
                name: name.into(),
                arguments: arguments.into(),
            };
            let runner = super::nested::Budgeted {
                runtime: self,
                model,
                run: Mutex::new(run),
                slots: tokio::sync::Semaphore::new(self.config.max_concurrent_models),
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
                    .run
                    .lock()
                    .map_err(|_| anyhow::anyhow!("nested journal unavailable"))?
                    .nested_intents
                    .is_empty(),
                "nested model completion requires recovery"
            );
            return Ok(serde_json::to_value(output)?);
        }
        let _ = (prepared, name, arguments, call_id, run, model);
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
                run.format == "bitrouter-orchestrator/1",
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
                root.status = Status::Ready;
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
            run.begin_response(previous.as_deref());
            self.persist(&run)?;
            return Ok(run);
        }
        let run = Run::new(owner, request)?;
        self.persist(&run)?;
        Ok(run)
    }

    pub(super) async fn execute(
        &self,
        mut run: Run,
        model: &dyn Model,
        events: Option<mpsc::Sender<Value>>,
        cancel: CancellationToken,
    ) -> Result<Value> {
        let id = run.id()?.to_owned();
        let (injection, mut inbox) = mpsc::channel(8);
        self.active
            .lock()
            .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?
            .insert(
                id.clone(),
                Active {
                    cancel: cancel.clone(),
                    inject: injection,
                },
            );
        let outcome = self
            .drive(&mut run, model, events.as_ref(), &cancel, &mut inbox)
            .await;
        if let Err(error) = outcome {
            if run.uncertain() {
                run.usage_known = false;
            }
            run.recovery_required = !run.nested_intents.is_empty()
                || run.tool_intent.is_some()
                || run.agents.values().any(|a| a.status == Status::ModelIntent);
            run.finish("failed");
            run.response["error"] = json!({"code":if run.recovery_required {"recovery_required"} else if cancel.is_cancelled() {"response_cancelled"} else {"orchestration_failed"}, "message":error.to_string()});
        } else {
            run.finish("completed");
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
        run: &mut Run,
        model: &dyn Model,
        events: Option<&mpsc::Sender<Value>>,
        cancel: &CancellationToken,
        inbox: &mut mpsc::Receiver<Injection>,
    ) -> Result<()> {
        if let Some(events) = events {
            let _ = events
                .send(json!({"type":"response.created","response":run.response}))
                .await;
            let _ = events
                .send(json!({"type":"response.in_progress","response":run.response}))
                .await;
        }
        let requested = run.request["multi_agent"]["max_concurrent_subagents"]
            .as_u64()
            .unwrap_or(3) as usize;
        let concurrency = (requested + 1).min(self.config.max_concurrent_models);
        let mut running = FuturesUnordered::new();
        let mut agent_cancels = BTreeMap::<String, CancellationToken>::new();
        loop {
            ensure!(!cancel.is_cancelled(), "response cancelled");
            if running.is_empty() && !run.hosted_pending.is_empty() {
                let before = run.output().len();
                let (call_id, pending) = run
                    .hosted_pending
                    .first_key_value()
                    .map(|(id, pending)| (id.clone(), pending.clone()))
                    .context("missing hosted tool")?;
                if run
                    .agents
                    .get(&pending.agent)
                    .is_some_and(|agent| agent.status == Status::Interrupted)
                {
                    let output = json!({"error":"agent interrupted before tool dispatch"});
                    run.tool_result(&pending.agent, &pending.upstream_call_id, output.clone())?;
                    run.hosted_pending.remove(&call_id);
                    run.push(json!({"type":"mcp_call","name":pending.name,"server_label":"bitrouter",
                        "arguments":pending.arguments,"output":null,"status":"failed","error":output["error"]}), &pending.agent)?;
                    self.persist(run)?;
                    if let Some(events) = events {
                        for (index, item) in run.output().iter().enumerate().skip(before) {
                            emit_item(events, index, item).await;
                        }
                    }
                    continue;
                }
                let (_, prepared) = self
                    .prepare_tools(model_request(run, &pending.agent)?, &run.owner)
                    .await?;
                ensure!(
                    prepared.owned.contains(&pending.name),
                    "hosted tool is no longer available"
                );
                model.authorize_tool(&run.owner).await?;
                run.tool_intent = Some(
                    json!({"agent":pending.agent,"call_id":call_id,"tool":pending.name,"arguments":pending.arguments}),
                );
                self.persist(run)?;
                let output = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => anyhow::bail!("cancelled during hosted tool; completion requires reconciliation"),
                    result = self.server_tool(&prepared, &pending.name, &pending.arguments, &pending.upstream_call_id, run, model) => result?,
                };
                run.tool_result(&pending.agent, &pending.upstream_call_id, output.clone())?;
                run.hosted_pending.remove(&call_id);
                run.tool_intent = None;
                run.push(json!({"type":"mcp_call","id":format!("mcp_{}",uuid::Uuid::new_v4().simple()),"name":pending.name,
                    "server_label":"bitrouter","arguments":pending.arguments,"output":output.to_string(),"status":"completed","error":null}), &pending.agent)?;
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
                    agent.status = if agent.wait_call.is_some() {
                        Status::Waiting
                    } else {
                        Status::Ready
                    };
                }
                self.persist(run)?;
                if let Some(events) = events {
                    for (index, item) in run.output().iter().enumerate().skip(before) {
                        emit_item(events, index, item).await;
                    }
                }
                continue;
            }

            for (name, token) in &agent_cancels {
                if run
                    .agents
                    .get(name)
                    .is_some_and(|a| a.status == Status::Interrupted)
                {
                    token.cancel();
                }
            }
            let before = run.output().len();
            collaboration::wake_mailboxes(run)?;
            if run.output().len() > before {
                self.persist(run)?;
                if let Some(events) = events {
                    for (index, item) in run.output().iter().enumerate().skip(before) {
                        emit_item(events, index, item).await;
                    }
                }
            }
            let before = run.output().len();
            let available = concurrency.saturating_sub(running.len());
            let mut child_slots = requested.saturating_sub(
                run.agents
                    .iter()
                    .filter(|(name, a)| name.as_str() != ROOT && a.status == Status::ModelIntent)
                    .count(),
            );
            let ready: Vec<_> = run
                .agents
                .iter()
                .filter(|(name, a)| {
                    a.status == Status::Ready && !agent_cancels.contains_key(name.as_str())
                })
                .filter(|(name, _)| {
                    !run.pending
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
                .take(available)
                .map(|(name, _)| name.clone())
                .collect();
            for name in ready {
                ensure!(
                    run.model_calls < self.config.max_model_calls,
                    "task model-call budget exhausted"
                );
                run.model_calls += 1;
                if let Some(agent) = run.agents.get_mut(&name) {
                    agent.followup = false;
                    for message in std::mem::take(&mut agent.mailbox) {
                        agent.history.push(
                            json!({"role":"user","content":format!("Agent message: {message}")}),
                        );
                    }
                }
                let mut request = model_request(run, &name)?;
                if let Some(local) = &self.local_tools {
                    let tools = local.declarations(&run.owner).await?;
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
                let (request, prepared_tools) = self.prepare_tools(request, &run.owner).await?;
                let mut request = request;
                let request_id = uuid::Uuid::new_v4().to_string();
                request["__orchestrator_request_id"] = json!(request_id);
                let agent = run.agents.get_mut(&name).context("unknown agent")?;
                agent.request_id = Some(request_id);
                let fork = agent.history.clone();
                agent.status = Status::ModelIntent;
                self.persist(run)?; // The dispatch intent always precedes I/O.
                let interrupted = CancellationToken::new();
                agent_cancels.insert(name.clone(), interrupted.clone());
                running.push(async move {
                    let response = tokio::select! {
                        biased;
                        _ = interrupted.cancelled() => Err(anyhow::anyhow!("agent interrupted")),
                        response = model.generate(request) => response,
                    };
                    (name, fork, prepared_tools, response)
                });
            }
            if running.is_empty() {
                if !run.pending.is_empty()
                    || run
                        .agents
                        .values()
                        .all(|a| matches!(a.status, Status::Idle | Status::Interrupted))
                {
                    return Ok(());
                }
                // No runnable producer remains. Resolve hosted waits without blocking HTTP tool handoff.
                let waiting: Vec<_> = run
                    .agents
                    .iter()
                    .filter(|(_, a)| a.status == Status::Waiting)
                    .map(|(name, _)| name.clone())
                    .collect();
                for name in waiting {
                    run.agents
                        .get_mut(&name)
                        .context("unknown agent")?
                        .mailbox
                        .push(json!({"timeout":true}));
                }
                ensure!(
                    run.agents.values().any(|a| a.status == Status::Waiting),
                    "no runnable agent"
                );
                continue;
            }
            let (name, fork, prepared_tools, response) = tokio::select! {
                biased;
                _ = cancel.cancelled() => anyhow::bail!("cancelled during model dispatch; completion is unknown"),
                Some(injection) = inbox.recv() => {
                    match run.inject(injection.items) {
                        Ok(()) => match self.persist(run) {
                            Ok(()) => { let _ = injection.reply.send(Ok(())); }
                            Err(error) => {
                                let _ = injection.reply.send(Err("response state could not be committed".into()));
                                return Err(error);
                            }
                        },
                        Err(error) => { let _ = injection.reply.send(Err(error.to_string())); }
                    }
                    continue;
                }
                result = running.next() => result.context("missing model result")?,
            };
            let interrupted = agent_cancels
                .remove(&name)
                .is_some_and(|token| token.is_cancelled());
            if response.is_err()
                && (interrupted
                    || run
                        .agents
                        .get(&name)
                        .is_some_and(|a| a.status == Status::Interrupted))
            {
                run.usage_known = false;
                run.executions.push(json!({"agent":name,
                    "request_id":run.agents.get(&name).and_then(|agent| agent.request_id.as_deref()),
                    "status":"interrupted","evidence":null}));
                self.persist(run)?;
                continue;
            }
            if response.is_err() {
                run.usage_known = false;
            }
            let response = response?;
            run.executions.push(json!({"agent":name,"request_id":run.agents.get(&name).and_then(|a|a.request_id.as_deref()),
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
            if let Some(agent) = run.agents.get_mut(&name)
                && agent.status != Status::Interrupted
            {
                agent.status = Status::Idle;
            }
            ensure!(
                response["status"] == "completed",
                "upstream response did not complete"
            );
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
                .get(&name)
                .is_some_and(|a| a.status == Status::Interrupted)
            {
                // Preserve the paid result, but do not dispatch its proposed effects.
                run.agents
                    .get_mut(&name)
                    .context("unknown agent")?
                    .history
                    .extend(
                        items
                            .iter()
                            .filter(|i| i["type"] != "function_call")
                            .cloned(),
                    );
                self.persist(run)?;
                continue;
            }
            let agent = run.agents.get_mut(&name).context("unknown agent")?;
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
                agent.server_tool_rounds += 1;
            }
            let mut final_text = String::new();
            for item in items {
                if item["type"] == "function_call" {
                    ensure!(
                        run.request["tool_choice"] != "none",
                        "model proposed a tool despite tool_choice none"
                    );
                    let tool = item["name"].as_str().context("tool name missing")?;
                    let call_id = item["call_id"]
                        .as_str()
                        .context("tool call identity missing")?;
                    let arguments = item["arguments"]
                        .as_str()
                        .context("tool arguments missing")?;
                    let public_call_id = format!("call_br_{}", uuid::Uuid::new_v4().simple());
                    let namespaced = item.get("namespace").is_some_and(|v| !v.is_null());
                    if let Some(action) = tool.strip_prefix(PREFIX)
                        && run.request["multi_agent"]["enabled"] == true
                        && !namespaced
                    {
                        run.push(json!({"type":"multi_agent_call","id":format!("mac_{}",uuid::Uuid::new_v4().simple()),
                            "call_id":public_call_id,"action":action,"arguments":arguments}), &name)?;
                        let output = match collaboration::execute(
                            run,
                            &name,
                            action,
                            arguments,
                            call_id,
                            &fork,
                            self.config.max_agents,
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
                            run.tool_result(&name, call_id, output.clone())?;
                            run.push(
                                collaboration::hosted_result(action, &public_call_id, &output),
                                &name,
                            )?;
                            let agent = run.agents.get_mut(&name).context("unknown agent")?;
                            if agent.status == Status::Idle {
                                agent.status = Status::Ready;
                            }
                        } else {
                            run.agents
                                .get_mut(&name)
                                .context("missing waiting agent")?
                                .wait_public_call = Some(public_call_id);
                        }
                    } else if prepared_tools.owned.contains(tool) && !namespaced {
                        ensure!(
                            !run.hosted_pending.contains_key(&public_call_id),
                            "duplicate hosted call ID"
                        );
                        run.hosted_pending.insert(
                            public_call_id.clone(),
                            Pending {
                                agent: name.clone(),
                                name: tool.into(),
                                arguments: arguments.into(),
                                upstream_call_id: call_id.into(),
                            },
                        );
                        run.agents.get_mut(&name).context("missing agent")?.status =
                            Status::WaitingTool;
                    } else if super::local::LocalTools::owns(tool) && !namespaced {
                        let local = self
                            .local_tools
                            .as_ref()
                            .context("local tools are disabled")?;
                        model.authorize_tool(&run.owner).await?;
                        run.tool_intent = Some(
                            json!({"agent":name,"call_id":call_id,"tool":tool,"arguments":arguments}),
                        );
                        self.persist(run)?;
                        let output = local.execute(&run.owner, tool, arguments, cancel).await?;
                        run.tool_result(&name, call_id, output.clone())?;
                        run.tool_intent = None;
                        run.push(json!({"type":"mcp_call","id":item["id"],"name":tool,
                            "server_label":"local","arguments":arguments,"output":output.to_string(),"status":"completed","error":null}), &name)?;
                        if let Some(agent) = run.agents.get_mut(&name)
                            && agent.status == Status::Idle
                        {
                            agent.status = Status::Ready;
                        }
                    } else {
                        ensure!(
                            !run.pending.contains_key(&public_call_id),
                            "duplicate tool call identity"
                        );
                        run.pending.insert(
                            public_call_id.clone(),
                            Pending {
                                agent: name.clone(),
                                name: tool.into(),
                                arguments: arguments.into(),
                                upstream_call_id: call_id.into(),
                            },
                        );
                        run.agents.get_mut(&name).context("unknown agent")?.status =
                            Status::WaitingTool;
                        let mut public = item.clone();
                        public["id"] = json!(format!("fc_{public_call_id}"));
                        public["call_id"] = json!(public_call_id);
                        run.push(public, &name)?;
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
                    let mut public = item.clone();
                    if public["type"] == "message" {
                        let descendant_prefix = format!("{name}/");
                        let children_running = run.agents.iter().any(|(path, agent)| {
                            path.starts_with(&descendant_prefix)
                                && !matches!(agent.status, Status::Idle | Status::Interrupted)
                        });
                        let update_pending =
                            run.agents.get(&name).is_some_and(|agent| agent.followup);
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
                    run.push(public, &name)?;
                }
            }
            if let Some(agent) = run.agents.get_mut(&name)
                && agent.status == Status::Idle
                && agent.followup
            {
                agent.status = Status::Ready;
            }
            if run
                .agents
                .get(&name)
                .is_some_and(|a| a.status == Status::Idle)
                && let Some(parent) = run.agents[&name].parent.clone()
            {
                let parent = run.agents.get_mut(&parent).context("missing parent")?;
                parent
                    .mailbox
                    .push(json!({"author":name,"answer":final_text}));
                parent.followup = true;
                if parent.status == Status::Idle {
                    parent.status = Status::Ready;
                }
            }
            self.persist(run)?;
            if let Some(events) = events {
                for (index, item) in run.output().iter().enumerate().skip(before) {
                    emit_item(events, index, item).await;
                }
            }
        }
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

async fn emit_item(events: &mpsc::Sender<Value>, index: usize, item: &Value) {
    let agent = &item["agent"];
    let mut opening = item.clone();
    if opening.get("status").is_some() {
        opening["status"] = json!("in_progress");
    }
    if opening["type"] == "message" {
        opening["content"] = json!([]);
    }
    if opening["type"] == "function_call" {
        opening["arguments"] = json!("");
    }
    let _ = events.send(json!({"type":"response.output_item.added","output_index":index,"item":opening,"agent":agent})).await;
    if item["type"] == "message" {
        if let Some(parts) = item["content"].as_array() {
            for (content_index, part) in parts.iter().enumerate() {
                if part["type"] == "output_text" {
                    let _ = events.send(json!({"type":"response.content_part.added","item_id":item["id"],
                        "output_index":index,"content_index":content_index,"part":{"type":"output_text","text":"","annotations":[],"logprobs":[]},"agent":agent})).await;
                    let _ = events.send(json!({"type":"response.output_text.delta","item_id":item["id"],
                        "output_index":index,"content_index":content_index,"delta":part["text"],"agent":agent})).await;
                    let _ = events.send(json!({"type":"response.output_text.done","item_id":item["id"],
                        "output_index":index,"content_index":content_index,"text":part["text"],"agent":agent})).await;
                    let _ = events.send(json!({"type":"response.content_part.done","item_id":item["id"],
                        "output_index":index,"content_index":content_index,"part":part,"agent":agent})).await;
                }
            }
        }
    } else if item["type"] == "function_call" {
        let _=events.send(json!({"type":"response.function_call_arguments.delta","item_id":item["id"],"output_index":index,"delta":item["arguments"],"agent":agent})).await;
        let _=events.send(json!({"type":"response.function_call_arguments.done","item_id":item["id"],"output_index":index,"arguments":item["arguments"],"agent":agent})).await;
    }
    let _ = events.send(json!({"type":"response.output_item.done","output_index":index,"item":item,"agent":agent})).await;
}
