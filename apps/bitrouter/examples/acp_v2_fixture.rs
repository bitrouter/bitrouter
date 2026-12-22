//! Offline ACP v2 adapter, including a real child MCP client and lifecycle journal.
use std::io::Write;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

fn record(event: &str, value: Value) -> Result<()> {
    let directory = PathBuf::from(
        std::env::var_os("ACP_FIXTURE_DIRECTORY").context("fixture directory missing")?,
    );
    let mut log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(directory.join("events.jsonl"))?;
    let mut bytes =
        serde_json::to_vec(&json!({"event":event,"pid":std::process::id(),"value":value}))?;
    bytes.push(b'\n');
    log.lock()?;
    log.write_all(&bytes)?;
    Ok(())
}

async fn emit(value: Value) -> Result<()> {
    let mut output = tokio::io::stdout();
    output.write_all(format!("{value}\n").as_bytes()).await?;
    output.flush().await?;
    Ok(())
}

async fn reply(id: &Value, result: Value) -> Result<()> {
    emit(json!({"jsonrpc":"2.0","id":id,"result":result})).await
}

async fn update(session: &str, value: Value) -> Result<()> {
    emit(json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":session,"update":value}})).await
}

async fn fragmented_emit(value: Value, server: &Value, client: &mut Option<Mcp>) -> Result<()> {
    let mut value = value;
    // Exceed the stdio pipe capacity so the host must consume part of this
    // unfinished frame before the interleaved MCP handshake can begin.
    value["_fragment_padding"] = json!("x".repeat(768 * 1024));
    let mut bytes = serde_json::to_vec(&value)?;
    bytes.push(b'\n');
    let split = bytes.len() / 2;
    let mut output = tokio::io::stdout();
    output.write_all(&bytes[..split]).await?;
    output.flush().await?;
    record("fragment_prefix", json!({"bytes":split}))?;
    if let Some(client) = client {
        let response = client.call("ping", json!({})).await?;
        ensure!(response.get("error").is_none(), "MCP ping failed");
    } else {
        *client = Some(Mcp::start(server).await?);
    }
    record("fragment_interleaved", json!({}))?;
    output.write_all(&bytes[split..]).await?;
    output.flush().await?;
    Ok(())
}

struct Mcp {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    next_id: u64,
}

impl Mcp {
    async fn start(server: &Value) -> Result<Self> {
        let mut command = Command::new(server["command"].as_str().context("MCP command missing")?);
        for arg in server["args"].as_array().context("MCP args missing")? {
            command.arg(arg.as_str().context("MCP argument is not text")?);
        }
        for variable in server["env"].as_array().context("MCP env missing")? {
            command.env(
                variable["name"].as_str().context("MCP env name missing")?,
                variable["value"]
                    .as_str()
                    .context("MCP env value missing")?,
            );
        }
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        record("mcp_start", json!({"pid":child.id()}))?;
        let input = child.stdin.take().context("MCP stdin missing")?;
        let output = BufReader::new(child.stdout.take().context("MCP stdout missing")?);
        let mut client = Self {
            child,
            input,
            output,
            next_id: 0,
        };
        let discovery = client.call("server/discover", json!({})).await?;
        ensure!(
            discovery["error"]["code"] == -32601,
            "unsupported MCP discovery did not fall back to initialize: {discovery}"
        );
        let initialized = client.call("initialize",json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"acp-fixture","version":"1"}})).await?;
        ensure!(
            initialized["result"]["capabilities"]["tools"].is_object(),
            "MCP initialization failed: {initialized}"
        );
        client
            .input
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
            .await?;
        client.input.flush().await?;
        if std::env::var("ACP_FIXTURE_MODE").is_ok_and(|mode| mode == "missing_tools") {
            record("mcp_initialize_only", json!({}))?;
            return Ok(client);
        }
        let tools = client.call("tools/list", json!({})).await?;
        ensure!(
            tools["result"]["tools"]
                .as_array()
                .is_some_and(|tools| tools.len() == 6),
            "expected six collaboration tools: {tools}"
        );
        record("mcp_ready", json!({}))?;
        Ok(client)
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let bytes = format!(
            "{}\n",
            json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
        );
        self.input.write_all(bytes.as_bytes()).await?;
        self.input.flush().await?;
        loop {
            let mut line = String::new();
            ensure!(
                self.output.read_line(&mut line).await? > 0,
                "MCP bridge disconnected"
            );
            let response: Value = serde_json::from_str(&line)?;
            if response["id"] == id {
                return Ok(response);
            }
        }
    }

    async fn collaborate(&mut self) -> Result<()> {
        for (label, params) in [
            (
                "forged_owner",
                json!({"name":"bitrouter__list_agents","arguments":{},"owner":"forged"}),
            ),
            (
                "forged_identity",
                json!({"name":"bitrouter__list_agents","arguments":{"agent_name":"/root/forged"}}),
            ),
            (
                "model_override",
                json!({"name":"bitrouter__spawn_agent","arguments":{"agent":"worker","task_name":"forged","message":"forged","model":"forged/model"}}),
            ),
            (
                "harness_override",
                json!({"name":"bitrouter__spawn_agent","arguments":{"agent":"worker","task_name":"forged","message":"forged","harness":"codex","command":"/bin/false","env":{}}}),
            ),
        ] {
            let response = self.call("tools/call", params).await?;
            ensure!(
                response.get("error").is_some() || response["result"]["isError"] == true,
                "forged MCP call accepted: {label}: {response}"
            );
            record(label, response)?;
        }
        let spawned = self.call("tools/call",json!({"name":"bitrouter__spawn_agent","arguments":{"agent":"worker","task_name":"worker","message":"native child assignment","fork_turns":"none"}})).await?;
        ensure!(
            spawned.get("error").is_none() && spawned["result"]["isError"] == false,
            "spawn failed: {spawned}"
        );
        record("spawn_result", spawned)?;
        let waited = self
            .call(
                "tools/call",
                json!({"name":"bitrouter__wait_agent","arguments":{}}),
            )
            .await?;
        record("wait_response", waited.clone())?;
        let result: Value = serde_json::from_str(
            waited["result"]["content"][0]["text"]
                .as_str()
                .context("wait output missing")?,
        )?;
        ensure!(
            result["messages"]
                .as_array()
                .is_some_and(|messages| messages.len() == 1),
            "child result was not delivered exactly once: {waited}"
        );
        ensure!(
            result.to_string().contains("native-child-result"),
            "native child result missing: {waited}"
        );
        record("wait_result", result)?;
        Ok(())
    }

    async fn close(mut self) -> Result<()> {
        self.child.kill().await?;
        self.child.wait().await?;
        record("mcp_closed", json!({}))
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let result = run().await;
    if let Err(error) = &result {
        let _ = record("fixture_error", json!({"message":format!("{error:#}")}));
    }
    result
}

async fn run() -> Result<()> {
    if std::env::args().any(|arg| arg == "--descendant-child") {
        record("descendant_start", json!({}))?;
        tokio::time::sleep(Duration::from_secs(120)).await;
        return Ok(());
    }
    let mode = std::env::var("ACP_FIXTURE_MODE").unwrap_or_else(|_| "complete".into());
    let codex_config: Value = serde_json::from_str(&std::env::var("CODEX_CONFIG")?)?;
    ensure!(
        codex_config["features"]["multi_agent"] == false,
        "native Codex delegation was not disabled"
    );
    ensure!(
        codex_config["preserved"] == true,
        "operator Codex settings lost"
    );
    record(
        "start",
        json!({"mode":mode,"cwd":std::env::current_dir()?,"codex_config":codex_config}),
    )?;
    let _descendant = if mode == "descendant" || mode == "disconnect" {
        let child = Command::new(std::env::current_exe()?)
            .arg("--descendant-child")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        record("descendant_spawn", json!({"pid":child.id()}))?;
        Some(child)
    } else {
        None
    };
    let session = format!("fixture-session-{}", std::process::id());
    let mut mcp_server = Value::Null;
    let mut mcp = None;
    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    while let Some(line) = lines.next_line().await? {
        let request: Value = serde_json::from_str(&line)?;
        let id = &request["id"];
        let params = &request["params"];
        let method = request["method"].as_str().context("ACP method missing")?;
        record(
            method,
            match method {
                "session/new" => {
                    json!({"sessionId":session,"cwd":params["cwd"],"configOptions":params["configOptions"],"ephemeral":params["_meta"]["codex"]["ephemeral"]})
                }
                _ => params.clone(),
            },
        )?;
        match method {
            "initialize" => {
                ensure!(
                    params["protocolVersion"] == 2 && params["info"]["name"] == "bitrouter",
                    "wrong ACP initialization"
                );
                let mut result = json!({"protocolVersion":2,"info":{"name":"@agentclientprotocol/codex-acp","version":"2.17.0"},"capabilities":{"session":{"options":{},"mcp":{"stdio":{}},"_meta":{"ephemeral":{}}}}});
                match mode.as_str() {
                    "missing_ephemeral" => {
                        result["capabilities"]["session"]["_meta"] = json!({});
                    }
                    "missing_mcp" => {
                        result["capabilities"]["session"]["mcp"] = json!({});
                    }
                    "wrong_adapter" => {
                        result["info"]["name"] = json!("unreviewed");
                    }
                    "wrong_version" => {
                        result["info"]["version"] = json!("2.16.0");
                    }
                    _ => {}
                }
                reply(id, result).await?;
            }
            "session/options" => {
                let model = if mode == "missing_model" {
                    "unavailable/model"
                } else {
                    "fixture/model"
                };
                reply(id,json!({"configOptions":[{"configId":"model","type":"select","currentValue":model,"options":[{"value":model,"name":"Offline fixture"}]}]})).await?;
            }
            "session/new" => {
                ensure!(
                    params["_meta"]["codex"]["ephemeral"] == true,
                    "ephemeral session was not requested"
                );
                ensure!(
                    params["configOptions"][0]["value"] == "fixture/model",
                    "incorrect model binding"
                );
                ensure!(
                    params["configOptions"][0]["type"] == "id",
                    "model selection must use an explicit ID"
                );
                ensure!(
                    PathBuf::from(params["cwd"].as_str().context("session cwd missing")?)
                        .canonicalize()?
                        == std::env::current_dir()?.canonicalize()?,
                    "session workspace differs from the process workspace"
                );
                mcp_server = params["mcpServers"][0].clone();
                ensure!(mcp_server["type"] == "stdio", "missing stdio MCP bridge");
                if !matches!(
                    mode.as_str(),
                    "fragmented_setup" | "missing_bridge" | "mcp_startup_failed"
                ) {
                    let mut client = Mcp::start(&mcp_server).await?;
                    if mode == "early_mcp" {
                        let response = client.call("tools/call",json!({"name":"bitrouter__spawn_agent","arguments":{"agent":"worker","task_name":"premature","message":"must not execute"}})).await?;
                        ensure!(
                            response.get("error").is_some(),
                            "MCP execution was authorized before session creation: {response}"
                        );
                        record("mcp_setup_rejected", response)?;
                    }
                    mcp = Some(client);
                }
                if mode == "closed_bridge_setup" {
                    mcp.take().context("MCP client missing")?.close().await?;
                    // Hold session/new pending while the host observes the
                    // already closed relay, independently of ACP stdout.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                let model = if mode == "wrong_model" {
                    "wrong/model"
                } else {
                    "fixture/model"
                };
                let created = json!({"sessionId":session,"configOptions":[{"configId":"model","type":"select","currentValue":model}]});
                if mode == "fragmented_setup" {
                    fragmented_emit(
                        json!({"jsonrpc":"2.0","id":id,"result":created}),
                        &mcp_server,
                        &mut mcp,
                    )
                    .await?;
                } else {
                    reply(id, created).await?;
                }
                if mode == "mcp_startup_failed" {
                    update(&session,json!({"sessionUpdate":"tool_call_update","toolCallId":"mcp_startup.bitrouter.fixture","kind":"other","title":"mcp__bitrouter__startup","status":"failed"})).await?;
                }
                if mode == "blocked_input" {
                    record("blocked_input_ready", json!({}))?;
                    // Leave the read end open while the host fills the pipe with
                    // a large prompt. Cancellation must still bound its writes.
                    tokio::time::sleep(Duration::from_secs(120)).await;
                    return Ok(());
                }
            }
            "session/prompt" => {
                ensure!(params["sessionId"] == session, "prompt session changed");
                reply(id, json!({"messageId":"fixture-prompt"})).await?;
                update(
                    &session,
                    json!({"sessionUpdate":"state_update","state":"running","background":[]}),
                )
                .await?;
                if mode == "disconnect" {
                    return Ok(());
                }
                if mode == "cancel" {
                    continue;
                }
                if mode == "closed_bridge_prompt" {
                    mcp.take().context("MCP client missing")?.close().await?;
                    // Keep ACP alive without an idle update: the lost bridge
                    // itself must end the execution, without a prompt timeout.
                    continue;
                }
                if mode == "bridge" {
                    let client = mcp.as_mut().context("MCP client missing")?;
                    client.collaborate().await?;
                    update(&session,json!({"sessionUpdate":"tool_call_update","toolCallId":"bridge-spawn","name":"bitrouter__spawn_agent","status":"completed"})).await?;
                }
                if mode == "native_tool" {
                    for status in ["pending", "in_progress", "completed"] {
                        update(&session,json!({"sessionUpdate":"tool_call_update","toolCallId":"native-read","name":"workspace/read","status":status,"rawInput":{"path":"private-input-sentinel"},"rawOutput":"private-output-sentinel"})).await?;
                    }
                }
                if mode == "unsettled_tool" {
                    update(&session,json!({"sessionUpdate":"tool_call_update","toolCallId":"write-unknown","status":"in_progress"})).await?;
                }
                if mode == "unsettled_terminal" {
                    update(&session,json!({"sessionUpdate":"terminal_update","terminalId":"background-process"})).await?;
                }
                if mode == "permission" {
                    emit(json!({"jsonrpc":"2.0","id":"fixture-permission","method":"session/request_permission","params":{"sessionId":session}})).await?;
                    continue;
                }
                for (index, text) in ["ACP fixture ", "completed"].into_iter().enumerate() {
                    let chunk = json!({"sessionUpdate":"agent_message_chunk","messageId":"fixture-answer","content":{"type":"text","text":text}});
                    if mode == "fragmented_prompt" && index == 0 {
                        fragmented_emit(json!({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":session,"update":chunk}}), &mcp_server, &mut mcp).await?;
                    } else {
                        update(&session, chunk).await?;
                    }
                    if mode == "stream" && index == 0 {
                        record("await_release", json!({}))?;
                        let release = PathBuf::from(
                            std::env::var_os("ACP_FIXTURE_DIRECTORY")
                                .context("fixture directory missing")?,
                        )
                        .join("release");
                        tokio::time::timeout(Duration::from_secs(15), async {
                            while !release.exists() {
                                tokio::time::sleep(Duration::from_millis(10)).await;
                            }
                        })
                        .await
                        .context("stream fixture was not released")?;
                    }
                }
                let background = if mode == "background" {
                    json!([{"id":"still-running"}])
                } else {
                    json!([])
                };
                record("idle", json!({}))?;
                update(&session,json!({"sessionUpdate":"state_update","state":"idle","stopReason":"end_turn","background":background})).await?;
            }
            "session/cancel" => {}
            "session/close" => {
                if mode == "close_error" {
                    emit(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"fixture-close-denied"}})).await?;
                    continue;
                }
                let late = match mode.as_str() {
                    "late_tool" => Some(
                        json!({"sessionUpdate":"tool_call_update","toolCallId":"late-tool","status":"in_progress"}),
                    ),
                    "late_terminal" => Some(
                        json!({"sessionUpdate":"terminal_update","terminalId":"late-terminal"}),
                    ),
                    "late_running" => Some(
                        json!({"sessionUpdate":"state_update","state":"running","background":[]}),
                    ),
                    _ => None,
                };
                if let Some(late) = late {
                    record("late_work", late.clone())?;
                    update(&session, late).await?;
                }
                reply(id, json!({})).await?;
                if let Some(client) = mcp.take() {
                    client.close().await?;
                }
            }
            _ => anyhow::bail!("unexpected ACP method: {method}"),
        }
    }
    Ok(())
}
