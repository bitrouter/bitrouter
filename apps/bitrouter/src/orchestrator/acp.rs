//! Experimental Codex ACP v2 sessions, owned and closed by one HTTP Response.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use futures::{StreamExt, stream::FuturesUnordered};
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{ChildStdin, ChildStdout, Command};

use super::acp_bridge::{Bridge, Context as BridgeContext, Request, frame};
use super::acp_process::Process;
use crate::config::orchestrator::AcpHarnessConfig;

pub(super) type Sessions = BTreeMap<String, Arc<tokio::sync::Mutex<Session>>>;

pub(super) struct Session {
    process: Process,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    output_bytes: Vec<u8>,
    session_id: String,
    next_id: u64,
    bridge: Bridge,
    tools: Vec<Value>,
    history_len: usize,
}

impl Session {
    pub async fn open(config: &AcpHarnessConfig, model: &str, tools: Vec<Value>) -> Result<Self> {
        ensure!(
            config.allow_unmetered_inference,
            "unsupported_harness_capability: ACP inference usage cannot be enforced"
        );
        let mut command = Command::new(&config.command);
        command.env_clear();
        // Trusted local execution uses the operator's existing Codex installation
        // and authentication. Unrelated gateway secrets are never inherited.
        for name in [
            "PATH",
            "HOME",
            "USERPROFILE",
            "SYSTEMROOT",
            "WINDIR",
            "TMPDIR",
            "TEMP",
            "TMP",
        ] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command
            .args(&config.args)
            .current_dir(&config.workspace)
            .envs(&config.env);
        // This reviewed adapter is the only supported extension implementation. Disable
        // its own delegation so every logical member stays owned by our scheduler.
        let mut override_config: Value = config
            .env
            .get("CODEX_CONFIG")
            .map(|text| serde_json::from_str(text))
            .transpose()?
            .unwrap_or_else(|| json!({}));
        ensure!(
            override_config.is_object(),
            "CODEX_CONFIG must be an object"
        );
        if override_config.get("features").is_none() {
            override_config["features"] = json!({});
        }
        ensure!(
            override_config["features"].is_object(),
            "invalid Codex features"
        );
        override_config["features"]["multi_agent"] = json!(false);
        override_config
            .as_object_mut()
            .context("invalid Codex config")?
            .remove("features.multi_agent");
        command.env("CODEX_CONFIG", override_config.to_string());
        let bridge = Bridge::new().await?;
        let (process, input, output) = Process::spawn(command)?;
        let mut session = Self {
            process,
            input,
            output: BufReader::new(output),
            output_bytes: Vec::new(),
            session_id: String::new(),
            next_id: 0,
            bridge,
            tools,
            history_len: 0,
        };
        let initialized =
            tokio::time::timeout(Duration::from_secs(15), session.setup(config, model)).await;
        match initialized {
            Ok(Ok(())) => Ok(session),
            result => {
                let cleanup = session.close().await;
                cleanup.context("recovery_required: ACP admission cleanup failed")?;
                match result {
                    Ok(Err(error)) => Err(error),
                    Err(_) => {
                        anyhow::bail!("unsupported_harness_capability: ACP negotiation timed out")
                    }
                    Ok(Ok(())) => anyhow::bail!("ACP negotiation unavailable"),
                }
            }
        }
    }

    async fn setup(&mut self, config: &AcpHarnessConfig, model: &str) -> Result<()> {
        let initialized = self.rpc("initialize", json!({"protocolVersion":2,"capabilities":{},"info":{"name":"bitrouter","version":env!("CARGO_PKG_VERSION")}})).await?;
        ensure!(
            initialized["protocolVersion"] == 2
                && initialized["info"]["name"] == "@agentclientprotocol/codex-acp"
                && initialized["info"]["version"] == "2.17.0",
            "unsupported_harness_capability: requires reviewed codex-acp 2.17.0 with ACP v2"
        );
        let capabilities = &initialized["capabilities"]["session"];
        ensure!(
            capabilities["_meta"]["ephemeral"].is_object()
                && capabilities["options"].is_object()
                && capabilities["mcp"]["stdio"].is_object(),
            "unsupported_harness_capability: ephemeral sessions, model options and MCP stdio are required"
        );
        let options = self
            .rpc("session/options", json!({"cwd":config.workspace}))
            .await?;
        ensure!(
            selectable_model(&options, model),
            "unsupported_harness_capability: model is unavailable"
        );
        let created = self.rpc("session/new", json!({"cwd":config.workspace,"mcpServers":[self.bridge.server.clone()],"configOptions":[{"configId":"model","type":"id","value":model}],"_meta":{"codex":{"ephemeral":true}}})).await?;
        self.session_id = created["sessionId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .context("ACP session identity missing")?
            .to_owned();
        ensure!(
            actual_model(&created) == Some(model),
            "unsupported_harness_capability: adapter did not select the requested model"
        );
        while !*self.bridge.ready.borrow() {
            tokio::select! {
                value = frame(&mut self.output, &mut self.output_bytes) => {
                    setup_update(&value?)?;
                }
                request = self.bridge.inbox.recv() => self.setup_request(request.context("unsupported_harness_capability: ACP MCP bridge disconnected before discovery")?),
                changed = self.bridge.ready.changed() => {
                    changed.context("unsupported_harness_capability: ACP MCP bridge disconnected before discovery")?;
                }
            }
        }
        ensure!(
            self.bridge.ready.has_changed().is_ok() && !self.bridge.inbox.is_closed(),
            "unsupported_harness_capability: ACP MCP bridge disconnected before admission"
        );
        Ok(())
    }

    fn setup_request(&self, request: Request) {
        let id = request.value.get("id").cloned();
        let result = match request.value["method"].as_str() {
            Some("initialize") => Some(
                json!({"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"bitrouter-orchestration","version":env!("CARGO_PKG_VERSION")}}),
            ),
            Some("tools/list") => Some(
                json!({"tools": self.tools.iter().map(|tool|json!({"name":tool["name"],"description":tool["description"],"inputSchema":tool["parameters"]})).collect::<Vec<_>>()}),
            ),
            Some("ping") => Some(json!({})),
            _ => None,
        };
        let response = match (id, result) {
            (Some(id), Some(result)) => json!({"jsonrpc":"2.0","id":id,"result":result}),
            (Some(id), None) => {
                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"execution is not authorized during ACP setup"}})
            }
            (None, _) => Value::Null,
        };
        let _ = request.response.send(response);
    }

    async fn send(&mut self, value: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&value)?;
        ensure!(
            bytes.len() < super::acp_bridge::MAX_FRAME,
            "ACP request exceeds byte limit"
        );
        bytes.push(b'\n');
        self.input.write_all(&bytes).await?;
        self.input.flush().await?;
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<u64> {
        let id = self.next_id;
        self.next_id = self
            .next_id
            .checked_add(1)
            .context("ACP request limit exceeded")?;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        Ok(id)
    }

    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.request(method, params).await?;
        loop {
            let value = tokio::select! {
                value = frame(&mut self.output, &mut self.output_bytes) => value?,
                Some(request) = self.bridge.inbox.recv() => {
                    self.setup_request(request);
                    continue;
                }
            };
            ensure!(value["jsonrpc"] == "2.0", "invalid ACP envelope");
            if value["id"] == id {
                ensure!(
                    value.get("error").is_none(),
                    "unsupported_harness_capability: ACP setup rejected {method}"
                );
                return value.get("result").cloned().context("ACP result missing");
            }
            if method == "session/close" {
                if value["method"] == "session/update" {
                    let update = &value["params"]["update"];
                    ensure!(
                        value["params"]["sessionId"] == self.session_id,
                        "recovery_required: unmanaged ACP session appeared while closing"
                    );
                    closing_update(update)?;
                }
                // Closing cancels ongoing foreground/background requests. Their
                // final updates and responses can precede the close acknowledgement.
                continue;
            }
            setup_update(&value)?;
        }
    }

    pub async fn prompt(
        &mut self,
        request: Value,
        context: BridgeContext<'_>,
        scheduler: Arc<super::scheduler::Scheduler>,
    ) -> Result<Value> {
        ensure!(
            request.get("access_programs").is_none_or(Value::is_null),
            "unsupported_harness_capability: ACP cannot enforce access programs"
        );
        let history = request["input"].as_array().context("ACP history missing")?;
        ensure!(
            self.history_len <= history.len(),
            "recovery_required: ACP handoff history changed"
        );
        let text = serde_json::to_string(
            &json!({"instructions":request["instructions"],"authorized_handoff":&history[self.history_len..]}),
        )?;
        self.history_len = history.len();
        let mut permit = Some(scheduler.model_slot().await?);
        let owner = context
            .run
            .lock()
            .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?
            .owner
            .clone();
        context.model.authorize_acp(&owner).await?;
        ensure!(
            self.bridge.ready.has_changed().is_ok() && !self.bridge.inbox.is_closed(),
            "recovery_required: ACP MCP bridge disconnected before prompting"
        );
        let prompt_id = self
            .request(
                "session/prompt",
                json!({"sessionId":self.session_id,"prompt":[{"type":"text","text":text}]}),
            )
            .await?;
        let mut accepted = false;
        let mut active = false;
        let mut idle = false;
        let mut messages = BTreeMap::<String, Value>::new();
        let mut order = Vec::<String>::new();
        let mut unsettled = BTreeSet::<String>::new();
        let mut tool_names = BTreeMap::<String, String>::new();
        let mut tool_status = BTreeMap::<String, String>::new();
        let mut public_tools = BTreeMap::<String, String>::new();
        let mut public_tool_status = BTreeMap::<String, String>::new();
        let mut bridge_tools = BTreeSet::<String>::new();
        let mut text_bytes = 0usize;
        let mut finished_terminals = BTreeSet::<String>::new();
        let mut calls = FuturesUnordered::new();
        let deadline = tokio::time::sleep(Duration::from_secs(600));
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                biased;
                _ = context.cancel.cancelled() => anyhow::bail!("recovery_required: ACP cancelled before settled handoff"),
                _ = &mut deadline => anyhow::bail!("recovery_required: ACP execution timed out"),
                bridge_request = self.bridge.inbox.recv() => {
                    let bridge_request = bridge_request.context("recovery_required: ACP MCP bridge disconnected during execution")?;
                    let waiting = bridge_request.value["method"] == "tools/call" && bridge_request.value["params"]["name"] == "bitrouter__wait_agent";
                    if waiting { permit.take(); }
                    let context = &context;
                    calls.push(async move { let value = context.call(bridge_request.value).await; (bridge_request.response, value, waiting) });
                }
                Some((response, value, waiting)) = calls.next(), if !calls.is_empty() => {
                    if waiting && permit.is_none() {
                        permit = Some(scheduler.model_slot().await?);
                        context.model.authorize_acp(&owner).await?;
                    }
                    let _ = response.send(value);
                }
                value = frame(&mut self.output, &mut self.output_bytes) => {
                    let value = value?;
                    ensure!(value["jsonrpc"] == "2.0", "recovery_required: invalid ACP envelope");
                    if value["id"] == prompt_id {
                        ensure!(value.get("error").is_none() && value["result"]["messageId"].is_string(), "ACP prompt was rejected");
                        accepted = true;
                    } else if value.get("id").is_some() {
                        // The initial implementation never transfers pending permission or
                        // elicitation authority between ephemeral sessions.
                        self.send(json!({"jsonrpc":"2.0","id":value["id"],"error":{"code":-32601,"message":"interactive ACP requests are unavailable"}})).await?;
                        anyhow::bail!("recovery_required: ACP requires an interactive permission or elicitation");
                    } else if value["method"] == "session/update" {
                        ensure!(value["params"]["sessionId"] == self.session_id, "recovery_required: unmanaged ACP session");
                        let update = &value["params"]["update"];
                        ensure!(!failed_mcp_startup(update), "recovery_required: ACP orchestration MCP startup failed");
                        match update["sessionUpdate"].as_str() {
                            Some("state_update") => {
                                ensure!(empty_background(update), "recovery_required: ACP background work remains");
                                match update["state"].as_str() {
                                    Some("running") => { active = true; idle = false; }
                                    Some("idle") if active => {
                                        ensure!(matches!(update["stopReason"].as_str(), Some("end_turn")), "recovery_required: ACP stopped without a completed turn");
                                        idle = true;
                                    }
                                    Some("idle") => {},
                                    _ => anyhow::bail!("recovery_required: ACP foreground work is blocked or unknown"),
                                }
                            }
                            Some("agent_message" | "agent_message_chunk") => {
                                let id = update["messageId"].as_str().context("ACP message identity missing")?.to_owned();
                                let first = !messages.contains_key(&id);
                                if first {
                                    order.push(id.clone());
                                    messages.insert(id.clone(),json!({"type":"message","id":format!("acp_{id}"),"role":"assistant","status":"in_progress","content":[{"type":"output_text","text":"","annotations":[],"logprobs":[]}]}));
                                }
                                let index = order.iter().position(|known| known == &id).context("ACP message position missing")?;
                                let message = messages.get_mut(&id).context("ACP message missing")?;
                                let previous = message["content"][0]["text"].as_str().unwrap_or("").to_owned();
                                let content = if update["sessionUpdate"] == "agent_message" { match update.get("content") { Some(value) => text_blocks(value)?, None => previous.clone() } } else { text_blocks(&json!([update["content"].clone()]))? };
                                let delta = if update["sessionUpdate"] == "agent_message" {
                                    ensure!(content.starts_with(&previous), "recovery_required: ACP replaced already streamed text");
                                    let delta = content[previous.len()..].to_owned();
                                    message["content"][0]["text"] = json!(content);
                                    delta
                                } else {
                                    message["content"][0]["text"] = json!(format!("{previous}{content}"));
                                    content
                                };
                                if first {
                                    let _ = context.events.send((context.agent.clone(),json!({"type":"response.output_item.added","output_index":index,"item":message}))).await;
                                    let _ = context.events.send((context.agent.clone(),json!({"type":"response.content_part.added","output_index":index,"item_id":message["id"],"content_index":0,"part":{"type":"output_text","text":"","annotations":[],"logprobs":[]}}))).await;
                                }
                                if !delta.is_empty() { let _ = context.events.send((context.agent.clone(),json!({"type":"response.output_text.delta","output_index":index,"item_id":message["id"],"content_index":0,"delta":delta,"logprobs":[]}))).await; }
                                text_bytes = text_bytes.saturating_add(delta.len());
                                ensure!(text_bytes <= context.runtime.config.max_state_bytes, "recovery_required: ACP output exceeds byte limit");
                            }
                            Some("tool_call_update") => {
                                let id = update["toolCallId"].as_str().context("ACP tool identity missing")?.to_owned();
                                ensure!(id.len() <= 256 && (tool_status.contains_key(&id) || tool_status.len() < context.runtime.config.max_tool_calls), "recovery_required: ACP tool entity limit exceeded");
                                tool_status.entry(id.clone()).or_insert_with(||"pending".into());
                                if bridge_tool(update) { bridge_tools.insert(id.clone()); }
                                if let Some(name) = tool_name(update) { tool_names.insert(id.clone(),name); }
                                if let Some(status) = update["status"].as_str() { tool_status.insert(id.clone(),status.into()); }
                                let status = tool_status.get(&id).map(String::as_str).unwrap_or("pending");
                                if matches!(status,"completed"|"failed"|"cancelled") { unsettled.remove(&id); } else { unsettled.insert(id.clone()); }
                                // The MCP bridge publishes its own authoritative action/result;
                                // adapter progress for those calls must not duplicate them.
                                if !bridge_tools.contains(&id) && tool_names.contains_key(&id) {
                                    let first = !public_tools.contains_key(&id);
                                    let public_id = public_tools.entry(id.clone()).or_insert_with(||format!("item_br_{}",uuid::Uuid::new_v4().simple())).clone();
                                    let status = match status { "completed"=>"completed","failed"|"cancelled"=>"failed",_=>"in_progress" };
                                    let repeated = public_tool_status.insert(id.clone(),status.into()).as_deref() == Some(status);
                                    let item = json!({"type":"mcp_call","id":public_id,"name":tool_names.get(&id),"server_label":"codex-acp","arguments":"{}","output":null,"status":status,"error":null});
                                    let (index,item) = {
                                        let mut run = context.run.lock().map_err(|_|anyhow::anyhow!("scheduler unavailable"))?;
                                        if first {
                                            ensure!(run.tool_calls < context.runtime.config.max_tool_calls, "recovery_required: task tool-call budget exhausted");
                                            run.tool_calls += 1;
                                        }
                                        run.push(item.clone(),&context.agent)?;
                                        context.runtime.persist(&run)?;
                                        let index = run.output().iter().position(|item|item["id"] == public_id).context("ACP tool projection missing")?;
                                        (index,run.output()[index].clone())
                                    };
                                    let kind = if first {"response.output_item.added"} else if status == "in_progress" {"response.mcp_call.in_progress"} else {"response.output_item.done"};
                                    if !repeated || status == "in_progress" { let _ = context.events.send((context.agent.clone(),json!({"type":"acp.public_event","event":{"type":kind,"output_index":index,"item":item,"agent":{"agent_name":context.agent}}}))).await; }
                                    if first && status != "in_progress" { let _ = context.events.send((context.agent.clone(),json!({"type":"acp.public_event","event":{"type":"response.output_item.done","output_index":index,"item":item,"agent":{"agent_name":context.agent}}}))).await; }
                                }
                            }
                            Some("subagent_update" | "subagent_spawned" | "subagent_state_update" | "async_task_spawned" | "async_task_progress" | "async_task_state_update") => anyhow::bail!("recovery_required: unmanaged ACP delegation or background activity is prohibited"),
                            Some("tool_call") => anyhow::bail!("recovery_required: ACP v1 tool notifications on a v2 connection"),
                            Some("terminal_update") => {
                                let id = update["terminalId"].as_str().context("ACP terminal identity missing")?.to_owned();
                                ensure!(id.len() <= 256 && unsettled.len().saturating_add(finished_terminals.len()) < context.runtime.config.max_tool_calls.saturating_mul(2), "recovery_required: ACP terminal entity limit exceeded");
                                let key = format!("terminal:{id}");
                                if update.get("exitStatus").is_some_and(|status|!status.is_null()) { finished_terminals.insert(id.clone()); unsettled.remove(&key); }
                                else if !finished_terminals.contains(&id) { unsettled.insert(key); }
                            }
                            Some("config_option_update") => ensure!(actual_model(update) == request["__acp_model"].as_str(), "recovery_required: ACP changed selected model"),
                            _ => {},
                        }
                    }
                }
            }
            if accepted && idle {
                ensure!(
                    calls.is_empty() && unsettled.is_empty(),
                    "recovery_required: ACP left unresolved operations"
                );
                let output = order
                    .iter()
                    .filter_map(|id| messages.get(id))
                    .cloned()
                    .map(|mut item| {
                        item["status"] = json!("completed");
                        item
                    })
                    .collect::<Vec<_>>();
                self.history_len = context
                    .run
                    .lock()
                    .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?
                    .agents
                    .get(&context.agent)
                    .context("ACP handoff agent missing")?
                    .history
                    .len()
                    .saturating_add(output.len());
                return Ok(
                    json!({"status":"completed","output":output,"usage":null,"__orchestrator_execution":{"harness":"codex-acp","protocol":2,"usage_known":false}}),
                );
            }
        }
    }

    pub async fn close(&mut self) -> Result<()> {
        let closed = if self.session_id.is_empty() {
            Ok(())
        } else {
            let id = self.session_id.clone();
            tokio::time::timeout(Duration::from_secs(3), async {
                self.send(
                    json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":id}}),
                )
                .await?;
                self.rpc("session/close", json!({"sessionId":id})).await?;
                Ok::<_, anyhow::Error>(())
            })
            .await
            .context("ACP close timed out")
            .flatten()
        };
        self.bridge.close().await;
        self.process
            .stop()
            .await
            .context("recovery_required: ACP process cleanup failed")?;
        closed.context("recovery_required: ACP session closure was not confirmed")
    }
}

fn mcp_startup(update: &Value) -> bool {
    update["sessionUpdate"] == "tool_call_update"
        && (update["toolCallId"]
            .as_str()
            .is_some_and(|id| id.starts_with("mcp_startup.bitrouter."))
            || update["title"] == "mcp__bitrouter__startup")
}

fn failed_mcp_startup(update: &Value) -> bool {
    mcp_startup(update) && matches!(update["status"].as_str(), Some("failed" | "cancelled"))
}

fn setup_update(value: &Value) -> Result<()> {
    ensure!(
        value["jsonrpc"] == "2.0" && value.get("id").is_none(),
        "unsupported_harness_capability: unexpected ACP setup request"
    );
    if matches!(
        value["method"].as_str(),
        Some("_auth/status_update" | "auth/status_update")
    ) {
        return Ok(());
    }
    let update = &value["params"]["update"];
    ensure!(
        value["method"] == "session/update" && empty_background(update),
        "unsupported_harness_capability: unexpected work during ACP setup"
    );
    ensure!(
        !failed_mcp_startup(update),
        "unsupported_harness_capability: ACP orchestration MCP startup failed"
    );
    let safe = match update["sessionUpdate"].as_str() {
        Some(
            "available_commands_update"
            | "config_option_update"
            | "session_info_update"
            | "usage_update"
            | "notice",
        ) => true,
        Some("state_update") => update["state"] == "idle",
        Some("tool_call_update") => mcp_startup(update),
        _ => false,
    };
    ensure!(
        safe,
        "unsupported_harness_capability: unexpected work during ACP setup"
    );
    Ok(())
}

fn closing_update(update: &Value) -> Result<()> {
    ensure!(
        empty_background(update) && !failed_mcp_startup(update),
        "recovery_required: ACP reported late background work or failed MCP startup while closing"
    );
    let settled = match update["sessionUpdate"].as_str() {
        Some("state_update") => update["state"] == "idle",
        Some("tool_call_update") => matches!(
            update["status"].as_str(),
            Some("completed" | "failed" | "cancelled")
        ),
        Some("terminal_update") => update
            .get("exitStatus")
            .is_some_and(|value| !value.is_null()),
        Some(
            "agent_message"
            | "agent_message_chunk"
            | "available_commands_update"
            | "config_option_update"
            | "session_info_update"
            | "usage_update"
            | "notice",
        ) => true,
        _ => false,
    };
    ensure!(
        settled,
        "recovery_required: ACP announced unsettled work while closing"
    );
    Ok(())
}

fn bridge_tool(update: &Value) -> bool {
    update["name"]
        .as_str()
        .is_some_and(|name| name.starts_with("bitrouter__") || name.starts_with("mcp__bitrouter__"))
        || update["rawInput"]["server"] == "bitrouter"
            && update["rawInput"]["tool"]
                .as_str()
                .is_some_and(|name| name.starts_with("bitrouter__"))
        || update["title"].as_str().is_some_and(|title| {
            title
                .strip_prefix("bitrouter: ")
                .is_some_and(|name| name.starts_with("bitrouter__"))
        })
}

fn tool_name(update: &Value) -> Option<String> {
    update["name"]
        .as_str()
        .or_else(|| update["rawInput"]["tool"].as_str())
        .filter(|name| !name.is_empty() && name.len() <= 256)
        .map(str::to_owned)
        .or_else(|| {
            (update.get("title").is_some() || update.get("kind").is_some())
                .then(|| "acp_tool".into())
        })
}

fn actual_model(value: &Value) -> Option<&str> {
    value["configOptions"]
        .as_array()?
        .iter()
        .find(|option| option["configId"] == "model")?["currentValue"]
        .as_str()
}

fn selectable_model(value: &Value, model: &str) -> bool {
    fn option_matches(options: &Value, model: &str) -> bool {
        options.as_array().is_some_and(|options| {
            options
                .iter()
                .any(|option| option["value"] == model || option_matches(&option["options"], model))
        })
    }
    value["configOptions"].as_array().is_some_and(|options| {
        options.iter().any(|option| {
            option["configId"] == "model" && option_matches(&option["options"], model)
        })
    })
}

fn empty_background(update: &Value) -> bool {
    update
        .get("background")
        .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty))
}

fn text_blocks(value: &Value) -> Result<String> {
    let mut text = String::new();
    for part in value.as_array().context("ACP content missing")? {
        ensure!(part["type"] == "text", "unsupported ACP output content");
        text.push_str(part["text"].as_str().context("ACP text missing")?);
    }
    Ok(text)
}

pub(super) async fn close_all(sessions: Sessions) -> Result<()> {
    let results = futures::future::join_all(
        sessions
            .into_values()
            .map(|session| async move { session.lock().await.close().await }),
    )
    .await;
    let mut failure = None;
    for result in results {
        if let Err(error) = result {
            failure = Some(error);
        }
    }
    match failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}
