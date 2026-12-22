//! A response-local MCP transport. The socket grant fixes owner and agent server-side.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::runtime::{Model, Runtime};
use super::state::{Run, Status};

pub(super) const MAX_FRAME: usize = 1024 * 1024;

pub(super) async fn frame<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    bytes: &mut Vec<u8>,
) -> Result<Value> {
    ensure!(bytes.len() <= MAX_FRAME, "ACP frame exceeds limit");
    // read_until appends consumed bytes even when select! cancels this future.
    // Keep that accumulator with the reader and include it in the byte limit.
    reader
        .take((MAX_FRAME + 1 - bytes.len()) as u64)
        .read_until(b'\n', bytes)
        .await?;
    ensure!(!bytes.is_empty(), "ACP transport disconnected");
    ensure!(
        bytes.len() <= MAX_FRAME && bytes.last() == Some(&b'\n'),
        "ACP frame exceeds limit"
    );
    let value = serde_json::from_slice(bytes)?;
    bytes.clear();
    Ok(value)
}

pub(super) struct Request {
    pub value: Value,
    pub response: oneshot::Sender<Value>,
}

pub(super) struct Bridge {
    pub server: Value,
    pub inbox: mpsc::Receiver<Request>,
    pub ready: watch::Receiver<bool>,
    cancel: CancellationToken,
    worker: tokio::task::JoinHandle<()>,
}

impl Bridge {
    pub async fn new() -> Result<Self> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let address = listener.local_addr()?.to_string();
        let secret = uuid::Uuid::new_v4().to_string();
        let server = json!({"type":"stdio","name":"bitrouter","command":std::env::current_exe()?,"args":["--internal-acp-mcp"],"env":[{"name":"BITROUTER_ACP_BRIDGE_ADDRESS","value":address},{"name":"BITROUTER_ACP_BRIDGE_TOKEN","value":secret}]});
        let (sender, inbox) = mpsc::channel(16);
        let (ready_sender, ready) = watch::channel(false);
        let cancel = CancellationToken::new();
        let stop = cancel.clone();
        let worker = tokio::spawn(async move {
            // Exactly one bridge connection is authorized. No reusable bearer endpoint remains.
            let accepted = tokio::select! { _ = stop.cancelled() => return, result = listener.accept() => result };
            let Ok((socket, _)) = accepted else { return };
            drop(listener);
            let (read, mut write) = socket.into_split();
            let mut read = BufReader::new(read);
            let mut bytes = Vec::new();
            let grant = tokio::select! { _ = stop.cancelled() => return, result = tokio::time::timeout(Duration::from_secs(5), frame(&mut read, &mut bytes)) => result };
            if !matches!(grant, Ok(Ok(ref value)) if value["token"].as_str() == Some(secret.as_str()))
            {
                return;
            }
            let mut initialized = false;
            loop {
                let value = tokio::select! { _ = stop.cancelled() => return, result = frame(&mut read, &mut bytes) => match result { Ok(value) => value, Err(_) => return } };
                let method = value["method"].as_str().unwrap_or("").to_owned();
                let (response, receiver) = oneshot::channel();
                let sent = tokio::select! { _ = stop.cancelled() => return, sent = sender.send(Request { value, response }) => sent };
                if sent.is_err() {
                    return;
                }
                let reply = tokio::select! { _ = stop.cancelled() => return, result = receiver => match result { Ok(value) => value, Err(_) => return } };
                if reply.is_null() {
                    continue;
                }
                let initialized_reply = method == "initialize"
                    && reply.get("error").is_none()
                    && reply["result"]["capabilities"]["tools"].is_object();
                let tools_reply = method == "tools/list"
                    && initialized
                    && reply.get("error").is_none()
                    && reply["result"]["tools"].is_array();
                let Ok(mut reply_bytes) = serde_json::to_vec(&reply) else {
                    return;
                };
                reply_bytes.push(b'\n');
                let written = tokio::select! { _ = stop.cancelled() => return, written = write.write_all(&reply_bytes) => written };
                if written.is_err() {
                    return;
                }
                initialized |= initialized_reply;
                if tools_reply {
                    ready_sender.send_replace(true);
                }
            }
        });
        Ok(Self {
            server,
            inbox,
            ready,
            cancel,
            worker,
        })
    }

    pub async fn close(&mut self) {
        self.cancel.cancel();
        self.worker.abort();
        let _ = (&mut self.worker).await;
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.cancel.cancel();
        self.worker.abort();
    }
}

pub(super) struct Context<'a> {
    pub runtime: &'a Runtime,
    pub model: &'a dyn Model,
    pub run: Arc<Mutex<Run>>,
    pub agent: String,
    pub events: mpsc::Sender<(String, Value)>,
    pub cancel: CancellationToken,
}

impl Context<'_> {
    pub async fn call(&self, value: Value) -> Value {
        let id = value.get("id").cloned();
        let Some(id) = id else { return Value::Null };
        let result = self.handle(&value).await;
        match result {
            Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
            Err(error) => {
                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":error.to_string()}})
            }
        }
    }

    async fn handle(&self, value: &Value) -> Result<Value> {
        ensure!(value["jsonrpc"] == "2.0", "invalid MCP envelope");
        match value["method"].as_str() {
            Some("initialize") => Ok(
                json!({"protocolVersion":"2024-11-05","capabilities":{"tools":{}},"serverInfo":{"name":"bitrouter-orchestration","version":env!("CARGO_PKG_VERSION")}}),
            ),
            Some("ping") => Ok(json!({})),
            Some("tools/list") => {
                let run = self
                    .run
                    .lock()
                    .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
                let tools = super::collaboration::tools_for(&run).into_iter().map(|tool| json!({"name":tool["name"],"description":tool["description"],"inputSchema":tool["parameters"]})).collect::<Vec<_>>();
                Ok(json!({"tools":tools}))
            }
            Some("tools/call") => {
                let params = value["params"].as_object().context("invalid MCP call")?;
                ensure!(
                    params
                        .keys()
                        .all(|key| matches!(key.as_str(), "name" | "arguments" | "_meta")),
                    "unsupported MCP call override"
                );
                let action = value["params"]["name"]
                    .as_str()
                    .and_then(|name| name.strip_prefix(super::collaboration::PREFIX))
                    .context("unknown orchestration tool")?;
                let arguments = value["params"]["arguments"].clone();
                let output = self.collaborate(action, arguments).await?;
                Ok(
                    json!({"content":[{"type":"text","text":output.to_string()}],"isError":output.get("error").is_some()}),
                )
            }
            _ => anyhow::bail!("unsupported MCP method"),
        }
    }

    async fn collaborate(&self, action: &str, arguments: Value) -> Result<Value> {
        let owner = self
            .run
            .lock()
            .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?
            .owner
            .clone();
        self.model.authorize_acp(&owner).await?;
        let call_id = format!("call_br_{}", uuid::Uuid::new_v4().simple());
        let (output, updates) = {
            let mut run = self
                .run
                .lock()
                .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
            ensure!(
                !self.cancel.is_cancelled() && run.response["status"] == "in_progress",
                "ACP execution ended"
            );
            ensure!(
                run.owner == owner
                    && run
                        .agents
                        .get(&self.agent)
                        .is_some_and(|agent| agent.status != Status::Interrupted),
                "ACP authorization revoked"
            );
            validate_arguments(&run, action, &arguments)?;
            ensure!(
                run.tool_calls < self.runtime.config.max_tool_calls,
                "task tool-call budget exhausted"
            );
            run.tool_calls += 1;
            let text = arguments.to_string();
            let before = run.output().len();
            let fork = run
                .agents
                .get(&self.agent)
                .context("missing ACP agent")?
                .history
                .clone();
            run.agents.get_mut(&self.agent).context("missing ACP agent")?.history.push(json!({"type":"function_call","name":format!("{}{action}",super::collaboration::PREFIX),"call_id":call_id,"arguments":text}));
            let key = &self.runtime.store()?.key;
            run.push(json!({"type":"multi_agent_call","id":format!("mac_{}",uuid::Uuid::new_v4().simple()),"call_id":call_id,"action":action,"arguments":super::messages::redact(key,&owner,&arguments)?.to_string()}), &self.agent)?;
            let output = match super::collaboration::execute(
                &mut run,
                &self.agent,
                action,
                &text,
                &call_id,
                super::collaboration::ExecutionContext {
                    fork_history: &fork,
                    max_agents: self.runtime.config.max_agents,
                    key,
                },
            ) {
                Ok(output) => output,
                Err(error) => Some(json!({"error":error.to_string()})),
            };
            if let Some(output) = &output {
                run.tool_result(&self.agent, &call_id, output.clone())?;
                run.push(
                    super::collaboration::hosted_result(action, &call_id, output, key, &owner)?,
                    &self.agent,
                )?;
                if action == "wait_agent" && output.get("error").is_none() {
                    resume_waiter(&mut run, &self.agent)?;
                }
            } else {
                run.agents
                    .get_mut(&self.agent)
                    .context("missing waiting ACP agent")?
                    .wait_public_call = Some(call_id.clone());
            }
            self.runtime.persist(&run)?;
            let updates = run.output()[before..]
                .iter()
                .enumerate()
                .map(|(index, item)| (before + index, item.clone()))
                .collect::<Vec<_>>();
            (output, updates)
        };
        for (index, item) in updates {
            for kind in ["response.output_item.added", "response.output_item.done"] {
                let _ = self.events.send((self.agent.clone(),json!({"type":"acp.public_event","event":{"type":kind,"output_index":index,"item":item,"agent":item["agent"]}}))).await;
            }
        }
        // Wake the scheduler to launch spawned members or observe interruptions.
        let _ = self
            .events
            .send((self.agent.clone(), json!({"type":"acp.scheduler_wakeup"})))
            .await;
        if let Some(output) = output {
            return Ok(output);
        }
        loop {
            tokio::select! { _ = self.cancel.cancelled() => anyhow::bail!("ACP wait cancelled"), _ = tokio::time::sleep(Duration::from_millis(10)) => {} }
            let mut run = self
                .run
                .lock()
                .map_err(|_| anyhow::anyhow!("scheduler unavailable"))?;
            let agent = run
                .agents
                .get(&self.agent)
                .context("missing waiting ACP agent")?;
            if let Some(output) =
                agent.history.iter().rev().find(|item| {
                    item["type"] == "function_call_output" && item["call_id"] == call_id
                })
            {
                let output = output["output"]
                    .as_str()
                    .and_then(|text| serde_json::from_str(text).ok())
                    .unwrap_or_else(|| output["output"].clone());
                resume_waiter(&mut run, &self.agent)?;
                self.runtime.persist(&run)?;
                return Ok(output);
            }
            ensure!(agent.status != Status::Interrupted, "ACP agent interrupted");
        }
    }
}

fn resume_waiter(run: &mut Run, name: &str) -> Result<()> {
    let agent = run.agents.get_mut(name).context("missing ACP waiter")?;
    ensure!(
        agent.status != Status::Interrupted,
        "ACP waiter interrupted"
    );
    // A delivered wait result is already input to this live prompt. Preserve
    // followups that arrived afterwards and remain in the mailbox.
    if agent.mailbox.is_empty() {
        agent.followup = false;
    }
    agent.status = Status::ModelIntent;
    Ok(())
}

fn validate_arguments(run: &Run, action: &str, arguments: &Value) -> Result<()> {
    let declarations = super::collaboration::tools_for(run);
    let declaration = declarations
        .iter()
        .find(|tool| tool["name"] == format!("{}{action}", super::collaboration::PREFIX))
        .context("unknown orchestration tool")?;
    let fields = arguments
        .as_object()
        .context("collaboration arguments must be an object")?;
    let properties = declaration["parameters"]["properties"]
        .as_object()
        .context("collaboration schema missing")?;
    ensure!(
        fields.keys().all(|field| properties.contains_key(field)),
        "unsupported collaboration argument"
    );
    for field in declaration["parameters"]["required"]
        .as_array()
        .context("collaboration schema missing")?
    {
        ensure!(
            field
                .as_str()
                .is_some_and(|field| fields.contains_key(field)),
            "missing collaboration argument"
        );
    }
    for (field, value) in fields {
        let schema = &properties[field];
        if schema["type"] == "string" {
            ensure!(
                value
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty() && text.len() <= 64 * 1024),
                "invalid collaboration argument"
            );
        }
        if let Some(values) = schema["enum"].as_array() {
            ensure!(values.contains(value), "unsupported collaboration argument");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelled_frame_keeps_consumed_bytes_and_the_combined_limit() -> Result<()> {
        let (mut writer, reader) = tokio::io::duplex(64);
        let mut reader = BufReader::new(reader);
        let mut bytes = Vec::new();
        writer.write_all(b"{\"result\":").await?;
        tokio::select! {
            biased;
            result = frame(&mut reader, &mut bytes) => anyhow::bail!("partial frame completed: {result:?}"),
            _ = tokio::task::yield_now() => {}
        }
        ensure!(bytes == b"{\"result\":");
        writer.write_all(b"true}\n").await?;
        ensure!(frame(&mut reader, &mut bytes).await? == json!({"result":true}));
        ensure!(bytes.is_empty());

        bytes.resize(MAX_FRAME, b' ');
        writer.write_all(b"\n").await?;
        ensure!(frame(&mut reader, &mut bytes).await.is_err());
        ensure!(bytes.len() == MAX_FRAME + 1);
        Ok(())
    }

    #[tokio::test]
    async fn close_aborts_a_bridge_reply_blocked_on_an_unread_socket() -> Result<()> {
        let mut bridge = Bridge::new().await?;
        let environment = bridge.server["env"]
            .as_array()
            .context("bridge env missing")?;
        let value = |name: &str| {
            environment
                .iter()
                .find(|entry| entry["name"] == name)
                .and_then(|entry| entry["value"].as_str())
                .context("bridge grant missing")
        };
        let address = value("BITROUTER_ACP_BRIDGE_ADDRESS")?.parse()?;
        let socket = tokio::net::TcpSocket::new_v4()?;
        socket.set_recv_buffer_size(1024)?;
        let mut socket = socket.connect(address).await?;
        let grant = json!({"token":value("BITROUTER_ACP_BRIDGE_TOKEN")?});
        socket.write_all(format!("{grant}\n").as_bytes()).await?;
        socket
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":0,\"method\":\"ping\"}\n")
            .await?;
        let request = bridge
            .inbox
            .recv()
            .await
            .context("bridge request missing")?;
        ensure!(
            request
                .response
                .send(json!({"id":0,"result":"x".repeat(8 * 1024 * 1024)}))
                .is_ok()
        );
        // Observe the start of the write, then leave the rest unread with a
        // receive window smaller than the reply.
        tokio::time::timeout(Duration::from_secs(3), socket.read_u8()).await??;
        tokio::time::timeout(Duration::from_secs(1), bridge.close())
            .await
            .context("bridge close waited forever on a blocked reply")?;
        ensure!(bridge.worker.is_finished());
        Ok(())
    }

    #[test]
    fn delivered_wait_consumes_followup_but_preserves_new_mail() -> Result<()> {
        let mut run = Run::new(
            "owner".into(),
            json!({"model":"fixture/model","input":"task"}),
        )?;
        let root = super::super::state::ROOT;
        let agent = run.agents.get_mut(root).context("root missing")?;
        agent.status = Status::Ready;
        agent.followup = true;
        resume_waiter(&mut run, root)?;
        let agent = run.agents.get(root).context("root missing")?;
        ensure!(!agent.followup && agent.status == Status::ModelIntent);

        let agent = run.agents.get_mut(root).context("root missing")?;
        agent.followup = true;
        agent
            .mailbox
            .push(json!({"message":"new work after wait delivery"}));
        resume_waiter(&mut run, root)?;
        ensure!(
            run.agents
                .get(root)
                .is_some_and(|agent| agent.followup && agent.mailbox.len() == 1)
        );
        Ok(())
    }

    #[test]
    fn identity_and_execution_overrides_fail_before_mutation() -> Result<()> {
        let run = Run::new(
            "owner".into(),
            json!({"model":"fixture/model","input":"task"}),
        )?;
        for (action, arguments) in [
            ("list_agents", json!({"agent_name":"/root/forged"})),
            (
                "spawn_agent",
                json!({"task_name":"worker","message":"task","model":"forged/model"}),
            ),
            (
                "spawn_agent",
                json!({"task_name":"worker","message":"task","harness":"codex"}),
            ),
        ] {
            ensure!(validate_arguments(&run, action, &arguments).is_err());
        }
        ensure!(run.output().is_empty() && run.tool_calls == 0 && run.agents.len() == 1);
        Ok(())
    }
}
