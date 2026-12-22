//! Offline acceptance of real ACP processes through the shipped gateway binary.
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use eventsource_stream::Eventsource;
use futures::StreamExt;
use serde_json::{Value, json};
use tokio::process::{Child, Command};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[path = "support/example_binary.rs"]
mod example_binary;
#[path = "support/prebuilt_example.rs"]
mod prebuilt_example;

fn fixture_binary() -> Result<&'static Path> {
    static BINARY: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    BINARY
        .get_or_init(|| example_binary::build("bitrouter", "acp_v2_fixture"))
        .as_deref()
        .map_err(|message| anyhow::anyhow!(message.clone()))
}

fn http() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(30))
        .build()?)
}

struct Server {
    child: Child,
    endpoint: String,
}

impl Server {
    async fn start(root: &Path, configuration: &Value) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let mut configuration = configuration.clone();
        configuration["server"]["listen"] = json!(address.to_string());
        let config = root.join("active.yaml");
        std::fs::write(&config, serde_json::to_vec_pretty(&configuration)?)?;
        drop(listener);
        let binary = std::env::var_os("BITROUTER_TEST_GATEWAY_BINARY")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_bitrouter").into());
        let log = std::fs::File::create(root.join("server.log"))?;
        let mut child = Command::new(binary)
            .current_dir(root)
            .env("BITROUTER_HOME", root.join("home"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("BITROUTER_NO_UPDATE_CHECK", "1")
            .args(["serve", "--config"])
            .arg(config)
            .stdout(log.try_clone()?)
            .stderr(log)
            .kill_on_drop(true)
            .spawn()?;
        let endpoint = format!("http://{address}");
        let client = http()?;
        for _ in 0..200 {
            if client
                .get(format!("{endpoint}/health"))
                .send()
                .await
                .is_ok_and(|response| response.status().is_success())
            {
                return Ok(Self { child, endpoint });
            }
            if let Some(status) = child.try_wait()? {
                anyhow::bail!(
                    "gateway exited {status}: {}",
                    std::fs::read_to_string(root.join("server.log"))?
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        anyhow::bail!(
            "gateway startup timed out: {}",
            std::fs::read_to_string(root.join("server.log"))?
        )
    }

    async fn post(&self, request: Value) -> Result<(reqwest::StatusCode, Value)> {
        let response = http()?
            .post(format!("{}/v1/responses", self.endpoint))
            .header("openai-beta", "responses_multi_agent=v1")
            .json(&request)
            .send()
            .await?;
        let status = response.status();
        Ok((status, response.json().await?))
    }

    async fn stop(mut self) -> Result<()> {
        self.child.kill().await?;
        self.child.wait().await?;
        Ok(())
    }
}

fn configuration(root: &Path, upstream: &MockServer, mode: &str, acp_root: bool) -> Result<Value> {
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace)?;
    let (lead, worker) = if acp_root {
        ("codex", "native")
    } else {
        ("native", "codex")
    };
    Ok(json!({
        "inherit_defaults":false,"registry":{"enabled":false},
        "server":{"skip_auth":true},"database":{"url":"sqlite://service.db?mode=rwc"},
        "orchestrator":{
            "state_dir":root.join("state"),"max_concurrent_models":1,
            "experimental":{"acp":true},
            "harnesses":{"codex":{
                "type":"acp","command":fixture_binary()?,"workspace":workspace,
                "models":{"fixture/test-model":"fixture/model"},"allow_unmetered_inference":true,
                "env":{"ACP_FIXTURE_DIRECTORY":root,"ACP_FIXTURE_MODE":mode,
                    "CODEX_CONFIG":"{\"features\":{\"multi_agent\":true},\"preserved\":true}"}
            }},
            "agents":{"lead":{"harness":lead},"worker":{"harness":worker,"model":"fixture/test-model"}},
            "teams":{"engineering":{"root":"lead","members":["worker"],"local":true}}
        },
        "providers":{"fixture":{"api_base":upstream.uri(),"api_key":"offline-fixture",
            "api_protocol":[{"*":"chat_completions"}],"models":[{"id":"fixture/test-model"}]}}
    }))
}

fn request() -> Value {
    json!({"model":"fixture/test-model","input":"Perform offline fixture task","multi_agent":{"enabled":true},"bitrouter":{"team":"engineering"}})
}

fn journal(root: &Path) -> Result<Vec<Value>> {
    let path = root.join("events.jsonl");
    if !path.exists() {
        return Ok(Vec::new());
    }
    std::fs::read(path)?
        .split_inclusive(|byte| *byte == b'\n')
        .filter(|line| line.last() == Some(&b'\n'))
        .map(|line| serde_json::from_slice(line).map_err(Into::into))
        .collect()
}

#[test]
fn journal_reads_complete_records_while_another_process_is_appending() -> Result<()> {
    let root = tempfile::tempdir()?;
    let path = root.path().join("events.jsonl");
    std::fs::write(&path, b"{\"event\":\"start\"}\n{\"eve")?;
    let log = journal(root.path())?;
    ensure!(
        log.len() == 1 && log[0]["event"] == "start",
        "partial record was not excluded: {log:?}"
    );
    std::fs::write(&path, b"{\"event\":\"start\"}\n{\"event\":\"idle\"}\n")?;
    ensure!(
        journal(root.path())?.len() == 2,
        "completed record was not visible"
    );
    Ok(())
}

fn events<'a>(journal: &'a [Value], event: &'a str) -> impl Iterator<Item = &'a Value> {
    journal.iter().filter(move |item| item["event"] == event)
}

async fn processes_stopped(root: &Path) -> Result<()> {
    #[cfg(unix)]
    for entry in journal(root)? {
        let raw = match entry["event"].as_str() {
            Some("start") => entry["pid"].as_u64(),
            Some("descendant_spawn" | "mcp_start") => entry["value"]["pid"].as_u64(),
            _ => None,
        };
        let Some(raw) = raw else {
            continue;
        };
        let pid =
            rustix::process::Pid::from_raw(i32::try_from(raw)?).context("invalid fixture PID")?;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if rustix::process::test_kill_process(pid) == Err(rustix::io::Errno::SRCH) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .with_context(|| format!("fixture process {raw} survived response cleanup"))?;
    }
    #[cfg(not(unix))]
    let _ = root;
    Ok(())
}

fn completion(message: Value, finish: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({"id":"chatcmpl-acp-fixture","object":"chat.completion","created":1,"model":"test-model",
        "choices":[{"index":0,"message":message,"finish_reason":finish}],
        "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}))
}

fn has_result(request: &wiremock::Request, id: &str) -> bool {
    request.body_json::<Value>().is_ok_and(|body| {
        body["messages"].as_array().is_some_and(|messages| {
            messages
                .iter()
                .any(|message| message["role"] == "tool" && message["tool_call_id"] == id)
        })
    })
}

fn stored(root: &Path, response: &Value) -> Result<Value> {
    let id = response["id"].as_str().context("response ID missing")?;
    Ok(serde_json::from_slice(&std::fs::read(
        root.join("state").join(format!("{id}.json")),
    )?)?)
}

#[tokio::test]
async fn acp_defaults_to_stored_ephemeral_response_and_reaps_descendants() -> Result<()> {
    let upstream = MockServer::start().await;
    let root = tempfile::tempdir()?;
    let service = Server::start(
        root.path(),
        &configuration(root.path(), &upstream, "descendant", true)?,
    )
    .await?;
    let (status, response) = service.post(request()).await?;
    ensure!(
        status.is_success() && response["status"] == "completed",
        "ACP failed: {status}: {response}"
    );
    ensure!(
        response["output"].as_array().is_some_and(|items| items
            .iter()
            .any(|item| item["agent"]["agent_name"] == "/root"
                && item["content"][0]["text"] == "ACP fixture completed")),
        "text chunks or root identity changed: {response}"
    );
    let saved = stored(root.path(), &response)?;
    ensure!(
        saved["model_calls"] == 1,
        "ACP model turn was not budgeted: {saved}"
    );
    ensure!(
        response["usage"].is_null(),
        "unmetered ACP usage was represented as known: {response}"
    );
    let fetched: Value = http()?
        .get(format!(
            "{}/v1/responses/{}",
            service.endpoint,
            response["id"].as_str().context("missing ID")?
        ))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        fetched == response,
        "default-stored response changed on retrieval"
    );
    let log = journal(root.path())?;
    ensure!(
        events(&log, "session/new").count() == 1 && events(&log, "session/close").count() == 1,
        "session lifecycle not paired: {log:?}"
    );
    ensure!(
        events(&log, "descendant_spawn").count() == 1,
        "process-tree cleanup was not exercised"
    );
    processes_stopped(root.path()).await?;
    ensure!(
        upstream
            .received_requests()
            .await
            .context("upstream journal missing")?
            .is_empty(),
        "ACP silently fell back to native inference"
    );
    service.stop().await
}

#[tokio::test]
async fn acp_store_false_is_rejected_before_process_creation() -> Result<()> {
    let upstream = MockServer::start().await;
    let root = tempfile::tempdir()?;
    let service = Server::start(
        root.path(),
        &configuration(root.path(), &upstream, "complete", true)?,
    )
    .await?;
    let mut body = request();
    body["store"] = json!(false);
    let (status, response) = service.post(body).await?;
    ensure!(
        status == reqwest::StatusCode::BAD_REQUEST
            && response["error"]["code"] == "unsupported_value"
            && response["error"]["param"] == "store",
        "wrong storage-policy rejection: {status}: {response}"
    );
    ensure!(
        journal(root.path())?.is_empty(),
        "ACP child started before store admission"
    );
    ensure!(
        upstream
            .received_requests()
            .await
            .context("upstream journal missing")?
            .is_empty(),
        "provider called before store admission"
    );
    service.stop().await
}

#[tokio::test]
async fn acp_capability_probe_fails_without_sending_any_prompt() -> Result<()> {
    for mode in [
        "missing_ephemeral",
        "missing_mcp",
        "wrong_adapter",
        "wrong_version",
        "missing_model",
        "wrong_model",
    ] {
        let upstream = MockServer::start().await;
        let root = tempfile::tempdir()?;
        // A native root must also remain untouched until all ACP members pass admission.
        let service = Server::start(
            root.path(),
            &configuration(root.path(), &upstream, mode, false)?,
        )
        .await?;
        let (status, response) = service.post(request()).await?;
        ensure!(
            status == reqwest::StatusCode::BAD_REQUEST
                && response["status"] == "failed"
                && response["error"]["code"] == "unsupported_harness_capability"
                && response["error"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("unsupported_harness_capability")),
            "probe {mode} did not fail closed: {response}"
        );
        let log = journal(root.path())?;
        ensure!(
            events(&log, "start").count() == 1 && events(&log, "session/prompt").count() == 0,
            "probe {mode} started work: {log:?}"
        );
        ensure!(
            upstream
                .received_requests()
                .await
                .context("upstream journal missing")?
                .is_empty(),
            "native root ran before ACP probe {mode}"
        );
        processes_stopped(root.path()).await?;
        service.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn acp_requires_its_granted_bridge_before_prompting() -> Result<()> {
    for mode in [
        "missing_bridge",
        "missing_tools",
        "mcp_startup_failed",
        "closed_bridge_setup",
    ] {
        let upstream = MockServer::start().await;
        let root = tempfile::tempdir()?;
        let service = Server::start(
            root.path(),
            &configuration(root.path(), &upstream, mode, true)?,
        )
        .await?;
        let (status, response) = service.post(request()).await?;
        ensure!(
            status == reqwest::StatusCode::BAD_REQUEST
                && response["status"] == "failed"
                && response["error"]["code"] == "unsupported_harness_capability",
            "{mode} was admitted: {response}"
        );
        let log = journal(root.path())?;
        ensure!(
            events(&log, "session/new").count() == 1 && events(&log, "session/prompt").count() == 0,
            "{mode} sent a prompt before discovering its own bridge: {log:?}"
        );
        if mode == "closed_bridge_setup" {
            ensure!(
                events(&log, "mcp_ready").count() == 1 && events(&log, "mcp_closed").count() == 1,
                "closed bridge regression did not finish discovery before disconnecting: {log:?}"
            );
        }
        processes_stopped(root.path()).await?;
        service.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn acp_bridge_disconnect_during_prompt_requires_recovery() -> Result<()> {
    let upstream = MockServer::start().await;
    let root = tempfile::tempdir()?;
    let service = Server::start(
        root.path(),
        &configuration(root.path(), &upstream, "closed_bridge_prompt", true)?,
    )
    .await?;
    let (_, response) = tokio::time::timeout(Duration::from_secs(10), service.post(request()))
        .await
        .context("ACP kept running after its MCP bridge disconnected")??;
    ensure!(
        response["status"] == "failed"
            && response["error"]["code"] == "recovery_required"
            && stored(root.path(), &response)?["recovery_required"] == true,
        "bridge loss did not require recovery: {response}"
    );
    let log = journal(root.path())?;
    ensure!(
        events(&log, "session/prompt").count() == 1
            && events(&log, "mcp_ready").count() == 1
            && events(&log, "mcp_closed").count() == 1,
        "bridge loss during a live prompt was not exercised: {log:?}"
    );
    processes_stopped(root.path()).await?;
    service.stop().await
}

#[tokio::test]
async fn acp_root_delegates_once_to_native_child_at_model_cap_one() -> Result<()> {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(completion(
            json!({"role":"assistant","content":"native-child-result"}),
            "stop",
        ))
        .mount(&upstream)
        .await;
    let root = tempfile::tempdir()?;
    let service = Server::start(
        root.path(),
        &configuration(root.path(), &upstream, "bridge", true)?,
    )
    .await?;
    let (status, response) = service.post(request()).await?;
    ensure!(
        status.is_success() && response["status"] == "completed",
        "ACP/native scheduling failed: {response}; fixture journal: {:?}",
        journal(root.path())?
    );
    ensure!(
        upstream
            .received_requests()
            .await
            .context("upstream journal missing")?
            .len()
            == 1,
        "native child did not execute exactly once"
    );
    let saved = stored(root.path(), &response)?;
    ensure!(
        saved["agents"]
            .as_object()
            .is_some_and(|agents| agents.len() == 2 && agents.contains_key("/root/worker")),
        "forged identity created an agent: {saved}"
    );
    ensure!(
        saved["model_calls"] == 2,
        "native child executed more than once: {saved}"
    );
    let log = journal(root.path())?;
    for event in [
        "forged_owner",
        "forged_identity",
        "model_override",
        "harness_override",
        "spawn_result",
        "wait_result",
    ] {
        ensure!(
            events(&log, event).count() == 1,
            "missing bridge check {event}: {log:?}"
        );
    }
    let output = response["output"].as_array().context("output missing")?;
    ensure!(
        output
            .iter()
            .filter(
                |item| item["type"] == "message" && item["agent"]["agent_name"] == "/root/worker"
            )
            .count()
            == 1,
        "child output was duplicated: {response}"
    );
    ensure!(
        output
            .iter()
            .filter(
                |item| item["type"] == "multi_agent_call_output" && item["action"] == "wait_agent"
            )
            .count()
            == 1,
        "wait result duplicated in public output: {response}"
    );
    ensure!(
        output.iter().all(|item| item["type"] != "mcp_call"),
        "adapter progress duplicated authoritative collaboration output: {response}"
    );
    processes_stopped(root.path()).await?;
    service.stop().await?;
    Ok(())
}

#[tokio::test]
async fn acp_bridge_sse_preserves_each_output_items_agent() -> Result<()> {
    let upstream = MockServer::start().await;
    let chunk = json!({"id":"native-child","object":"chat.completion.chunk","created":1,"model":"test-model","choices":[{"index":0,"delta":{"role":"assistant","content":"native-child-result"},"finish_reason":"stop"}]});
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!("data: {chunk}\n\ndata: [DONE]\n\n"),
            "text/event-stream",
        ))
        .mount(&upstream)
        .await;
    let root = tempfile::tempdir()?;
    let service = Server::start(
        root.path(),
        &configuration(root.path(), &upstream, "bridge", true)?,
    )
    .await?;
    let mut body = request();
    body["stream"] = json!(true);
    let response = http()?
        .post(format!("{}/v1/responses", service.endpoint))
        .header("openai-beta", "responses_multi_agent=v1")
        .json(&body)
        .send()
        .await?
        .error_for_status()?;
    let mut stream = response.bytes_stream().eventsource();
    let mut items = Vec::new();
    let mut terminal = None;
    while let Some(event) = stream.next().await {
        let event = event?;
        if event.data == "[DONE]" {
            continue;
        }
        let value: Value = serde_json::from_str(&event.data)?;
        if matches!(
            value["type"].as_str(),
            Some("response.output_item.added" | "response.output_item.done")
        ) {
            items.push(value.clone());
        }
        ensure!(
            value["type"] != "response.failed",
            "ACP bridge failed: {value}"
        );
        if value["type"] == "response.completed" {
            terminal = Some(value["response"].clone());
        }
    }
    let terminal = terminal.context("ACP bridge terminal missing")?;
    for event in &items {
        let index = usize::try_from(event["output_index"].as_u64().context("index missing")?)?;
        ensure!(
            event["agent"] == terminal["output"][index]["agent"],
            "event ownership differs from terminal item: {event}; terminal: {terminal}"
        );
    }
    ensure!(
        items
            .iter()
            .any(|event| event["item"]["type"] == "agent_message"
                && event["agent"]["agent_name"] == "/root/worker"),
        "directed bridge output was not exercised: {items:?}"
    );
    processes_stopped(root.path()).await?;
    service.stop().await
}

#[tokio::test]
async fn native_root_delegates_to_acp_member_and_receives_one_result() -> Result<()> {
    let upstream = MockServer::start().await;
    Mock::given(method("POST")).and(path("/chat/completions")).and(|request: &wiremock::Request| !has_result(request,"wait"))
        .respond_with(completion(json!({"role":"assistant","content":null,"tool_calls":[
            {"id":"spawn","type":"function","function":{"name":"bitrouter__spawn_agent","arguments":"{\"agent\":\"worker\",\"task_name\":\"review\",\"message\":\"review offline task\",\"fork_turns\":\"none\"}"}},
            {"id":"wait","type":"function","function":{"name":"bitrouter__wait_agent","arguments":"{}"}}
        ]}),"tool_calls")).mount(&upstream).await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(|request: &wiremock::Request| has_result(request, "wait"))
        .respond_with(completion(
            json!({"role":"assistant","content":"native root received ACP result"}),
            "stop",
        ))
        .mount(&upstream)
        .await;
    let root = tempfile::tempdir()?;
    let service = Server::start(
        root.path(),
        &configuration(root.path(), &upstream, "complete", false)?,
    )
    .await?;
    let (_, response) = service.post(request()).await?;
    ensure!(
        response["status"] == "completed",
        "native/ACP scheduling failed: {response}"
    );
    let calls = upstream
        .received_requests()
        .await
        .context("upstream journal missing")?;
    ensure!(
        calls.len() == 2
            && calls
                .iter()
                .filter(|request| has_result(request, "wait"))
                .count()
                == 1,
        "native root did not execute exactly once before and after child completion: {calls:?}"
    );
    ensure!(
        response["output"].as_array().is_some_and(|items| items
            .iter()
            .filter(|item| item["agent"]["agent_name"] == "/root/review"
                && item["content"][0]["text"] == "ACP fixture completed")
            .count()
            == 1),
        "ACP member output missing or duplicated: {response}"
    );
    ensure!(
        events(&journal(root.path())?, "session/prompt").count() == 1,
        "ACP member was prompted more than once"
    );
    processes_stopped(root.path()).await?;
    service.stop().await?;
    Ok(())
}

#[tokio::test]
async fn acp_continuation_replaces_session_and_preserves_identity_and_budget() -> Result<()> {
    let upstream = MockServer::start().await;
    let root = tempfile::tempdir()?;
    let mut config = configuration(root.path(), &upstream, "complete", true)?;
    config["orchestrator"]["max_model_calls"] = json!(2);
    let service = Server::start(root.path(), &config).await?;
    let (_, first) = service.post(request()).await?;
    ensure!(
        first["status"] == "completed",
        "first response failed: {first}"
    );
    processes_stopped(root.path()).await?;
    service.stop().await?;
    let service = Server::start(root.path(), &config).await?;
    let (_,second) = service.post(json!({"model":"fixture/test-model","previous_response_id":first["id"],"input":"Continue the same task"})).await?;
    ensure!(
        second["status"] == "completed",
        "stored ACP continuation failed: {second}"
    );
    let saved = stored(root.path(), &second)?;
    ensure!(
        saved["model_calls"] == 2 && saved["agents"]["/root"]["definition"] == "lead",
        "identity/budget reset across restart: {saved}"
    );
    let log = journal(root.path())?;
    let sessions: Vec<_> = events(&log, "session/new")
        .map(|item| &item["value"]["sessionId"])
        .collect();
    ensure!(
        sessions.len() == 2 && sessions[0] != sessions[1],
        "ephemeral session reused across responses: {sessions:?}"
    );
    let prompts: Vec<_> = events(&log, "session/prompt").collect();
    ensure!(
        prompts.len() == 2
            && prompts[1]["value"]["prompt"][0]["text"]
                .as_str()
                .is_some_and(|text| text.contains("ACP fixture completed")
                    && text.contains("Continue the same task")),
        "authorized handoff missing: {prompts:?}"
    );
    let (_,third) = service.post(json!({"model":"fixture/test-model","previous_response_id":second["id"],"input":"Exceed budget"})).await?;
    ensure!(
        third["status"] == "failed"
            && third["error"]["message"]
                .as_str()
                .is_some_and(|text| text.contains("budget")),
        "continuation exceeded inherited budget: {third}"
    );
    ensure!(
        events(&journal(root.path())?, "session/prompt").count() == 2,
        "over-budget continuation sent a prompt"
    );
    processes_stopped(root.path()).await?;
    service.stop().await
}

#[tokio::test]
async fn acp_configuration_drift_is_rejected_before_a_new_process() -> Result<()> {
    let upstream = MockServer::start().await;
    let root = tempfile::tempdir()?;
    let mut config = configuration(root.path(), &upstream, "complete", true)?;
    let service = Server::start(root.path(), &config).await?;
    let (_, first) = service.post(request()).await?;
    ensure!(
        first["status"] == "completed",
        "first response failed: {first}"
    );
    service.stop().await?;
    config["orchestrator"]["harnesses"]["codex"]["env"]["NEW_GRANT"] = json!("changed");
    let service = Server::start(root.path(), &config).await?;
    let (status,response) = service.post(json!({"model":"fixture/test-model","previous_response_id":first["id"],"input":"Continue"})).await?;
    ensure!(
        status == reqwest::StatusCode::BAD_REQUEST,
        "configuration drift accepted: {response}"
    );
    ensure!(
        events(&journal(root.path())?, "start").count() == 1,
        "drift started a new adapter"
    );
    processes_stopped(root.path()).await?;
    service.stop().await
}

#[tokio::test]
async fn acp_background_disconnect_and_unsettled_operations_require_recovery() -> Result<()> {
    for mode in [
        "background",
        "disconnect",
        "unsettled_tool",
        "unsettled_terminal",
        "permission",
    ] {
        let upstream = MockServer::start().await;
        let root = tempfile::tempdir()?;
        let service = Server::start(
            root.path(),
            &configuration(root.path(), &upstream, mode, true)?,
        )
        .await?;
        let (_, response) = service.post(request()).await?;
        ensure!(
            response["status"] == "failed" && response["error"]["code"] == "recovery_required",
            "{mode} silently completed: {response}"
        );
        let saved = stored(root.path(), &response)?;
        ensure!(
            saved["recovery_required"] == true,
            "{mode} lost recovery state"
        );
        processes_stopped(root.path()).await?;
        let before = events(&journal(root.path())?, "start").count();
        let (status,retry) = service.post(json!({"model":"fixture/test-model","previous_response_id":response["id"],"input":"retry unresolved work"})).await?;
        ensure!(
            status == reqwest::StatusCode::BAD_REQUEST,
            "{mode} allowed uncertain replay: {retry}"
        );
        ensure!(
            events(&journal(root.path())?, "start").count() == before,
            "{mode} replay started a process"
        );
        service.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn acp_mcp_client_can_initialize_before_session_new_returns() -> Result<()> {
    let upstream = MockServer::start().await;
    let root = tempfile::tempdir()?;
    let service = Server::start(
        root.path(),
        &configuration(root.path(), &upstream, "early_mcp", true)?,
    )
    .await?;
    let (_, response) = service.post(request()).await?;
    ensure!(
        response["status"] == "completed",
        "early MCP initialization deadlocked or failed: {response}"
    );
    ensure!(
        events(&journal(root.path())?, "mcp_ready").count() == 1,
        "early MCP handshake not exercised"
    );
    ensure!(
        events(&journal(root.path())?, "mcp_setup_rejected").count() == 1,
        "premature MCP execution was not rejected"
    );
    ensure!(
        stored(root.path(), &response)?["agents"]
            .as_object()
            .is_some_and(|agents| agents.len() == 1),
        "early MCP call created an unauthorized child"
    );
    processes_stopped(root.path()).await?;
    service.stop().await
}

#[tokio::test]
async fn acp_fragmented_frames_survive_interleaved_mcp_during_setup_and_prompt() -> Result<()> {
    for mode in ["fragmented_setup", "fragmented_prompt"] {
        let upstream = MockServer::start().await;
        let root = tempfile::tempdir()?;
        let service = Server::start(
            root.path(),
            &configuration(root.path(), &upstream, mode, true)?,
        )
        .await?;
        let (_, response) = service.post(request()).await?;
        ensure!(
            response["status"] == "completed"
                && response["output"].as_array().is_some_and(|items| items
                    .iter()
                    .any(|item| item["content"][0]["text"] == "ACP fixture completed")),
            "{mode} lost a partial frame: {response}; journal: {:?}",
            journal(root.path())?
        );
        let log = journal(root.path())?;
        ensure!(
            events(&log, "fragment_prefix").count() == 1
                && events(&log, "fragment_interleaved").count() == 1,
            "{mode} did not exercise interleaving: {log:?}"
        );
        processes_stopped(root.path()).await?;
        service.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn acp_cancel_bounds_shutdown_when_adapter_stops_reading_stdin() -> Result<()> {
    let upstream = MockServer::start().await;
    let root = tempfile::tempdir()?;
    let service = Server::start(
        root.path(),
        &configuration(root.path(), &upstream, "blocked_input", true)?,
    )
    .await?;
    let mut body = request();
    body["stream"] = json!(true);
    body["input"] = json!("x".repeat(768 * 1024));
    let response = http()?
        .post(format!("{}/v1/responses", service.endpoint))
        .header("openai-beta", "responses_multi_agent=v1")
        .json(&body)
        .send()
        .await?
        .error_for_status()?;
    let mut stream = response.bytes_stream().eventsource();
    let created = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = stream.next().await {
            let event = event?;
            let value: Value = serde_json::from_str(&event.data)?;
            if value["type"] == "response.created" {
                return Ok::<_, anyhow::Error>(value["response"].clone());
            }
        }
        anyhow::bail!("created event missing")
    })
    .await??;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if events(&journal(root.path())?, "blocked_input_ready").count() == 1
                && stored(root.path(), &created)?["nested_intents"]
                    .as_object()
                    .is_some_and(|intents| intents.contains_key("acp:/root"))
            {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    let id = created["id"]
        .as_str()
        .context("created response ID missing")?;
    http()?
        .post(format!("{}/v1/responses/{id}/cancel", service.endpoint))
        .send()
        .await?
        .error_for_status()?;
    let terminal = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(event) = stream.next().await {
            let event = event?;
            if event.data == "[DONE]" {
                continue;
            }
            let value: Value = serde_json::from_str(&event.data)?;
            if value["type"] == "response.failed" {
                return Ok::<_, anyhow::Error>(value["response"].clone());
            }
        }
        anyhow::bail!("failed terminal missing")
    })
    .await
    .context("ACP cancellation hung while closing a blocked stdin")??;
    ensure!(
        terminal["error"]["code"] == "recovery_required"
            && stored(root.path(), &terminal)?["recovery_required"] == true,
        "blocked shutdown lost recovery state: {terminal}"
    );
    processes_stopped(root.path()).await?;
    service.stop().await
}

#[tokio::test]
async fn acp_cancel_reaps_the_process_and_sends_a_failed_sse_terminal() -> Result<()> {
    let upstream = MockServer::start().await;
    let root = tempfile::tempdir()?;
    let service = Server::start(
        root.path(),
        &configuration(root.path(), &upstream, "cancel", true)?,
    )
    .await?;
    let mut body = request();
    body["stream"] = json!(true);
    let response = http()?
        .post(format!("{}/v1/responses", service.endpoint))
        .header("openai-beta", "responses_multi_agent=v1")
        .json(&body)
        .send()
        .await?
        .error_for_status()?;
    let mut stream = response.bytes_stream();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if events(&journal(root.path())?, "session/prompt").count() == 1 {
                return Ok::<_, anyhow::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await??;
    let mut id = None;
    for entry in std::fs::read_dir(root.path().join("state"))? {
        let file = entry?.path();
        if file
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            let snapshot: Value = serde_json::from_slice(&std::fs::read(file)?)?;
            id = snapshot["response"]["id"].as_str().map(str::to_owned);
        }
    }
    let id = id.context("running response ID missing")?;
    http()?
        .post(format!("{}/v1/responses/{id}/cancel", service.endpoint))
        .send()
        .await?
        .error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        bytes.extend_from_slice(&chunk?);
    }
    let text = String::from_utf8(bytes)?;
    ensure!(
        text.contains("response.failed") && text.contains("recovery_required"),
        "cancellation did not publish failed terminal: {text}"
    );
    let terminal: Value = http()?
        .get(format!("{}/v1/responses/{id}", service.endpoint))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        terminal["status"] == "failed" && terminal["error"]["code"] == "recovery_required",
        "cancelled process was reported settled: {terminal}"
    );
    processes_stopped(root.path()).await?;
    service.stop().await
}

#[tokio::test]
async fn acp_sse_delivers_text_before_the_adapter_becomes_idle() -> Result<()> {
    let upstream = MockServer::start().await;
    let root = tempfile::tempdir()?;
    let service = Server::start(
        root.path(),
        &configuration(root.path(), &upstream, "stream", true)?,
    )
    .await?;
    let mut body = request();
    body["stream"] = json!(true);
    let response = http()?
        .post(format!("{}/v1/responses", service.endpoint))
        .header("openai-beta", "responses_multi_agent=v1")
        .json(&body)
        .send()
        .await?
        .error_for_status()?;
    let mut stream = response.bytes_stream().eventsource();
    let mut deltas = String::new();
    let mut terminal = None;
    let mut released = false;
    while let Some(event) = tokio::time::timeout(Duration::from_secs(10), stream.next()).await? {
        let event = event?;
        if event.data == "[DONE]" {
            continue;
        }
        let value: Value = serde_json::from_str(&event.data)?;
        if value["type"] == "response.output_text.delta" {
            deltas.push_str(value["delta"].as_str().context("SSE text delta missing")?);
            ensure!(
                value["agent"]["agent_name"] == "/root",
                "SSE delta lost agent ownership: {value}"
            );
            if !released {
                ensure!(
                    deltas == "ACP fixture ",
                    "first chunk was buffered or changed: {deltas}"
                );
                ensure!(
                    events(&journal(root.path())?, "idle").count() == 0,
                    "adapter was already idle when text arrived"
                );
                std::fs::write(root.path().join("release"), b"continue")?;
                released = true;
            }
        }
        if value["type"] == "response.completed" {
            terminal = Some(value["response"].clone());
        }
        ensure!(
            value["type"] != "response.failed",
            "streaming ACP failed: {value}"
        );
    }
    ensure!(
        released && deltas == "ACP fixture completed",
        "live text chunks were not delivered exactly once: {deltas}"
    );
    let terminal = terminal.context("SSE completed terminal missing")?;
    ensure!(
        terminal["output"].as_array().is_some_and(|items| items
            .iter()
            .any(|item| item["content"][0]["text"] == deltas)),
        "terminal text differs from streamed deltas: {terminal}"
    );
    processes_stopped(root.path()).await?;
    service.stop().await
}

#[tokio::test]
async fn acp_native_tool_progress_has_one_sanitized_public_item() -> Result<()> {
    let upstream = MockServer::start().await;
    let root = tempfile::tempdir()?;
    let service = Server::start(
        root.path(),
        &configuration(root.path(), &upstream, "native_tool", true)?,
    )
    .await?;
    let mut body = request();
    body["stream"] = json!(true);
    let response = http()?
        .post(format!("{}/v1/responses", service.endpoint))
        .header("openai-beta", "responses_multi_agent=v1")
        .json(&body)
        .send()
        .await?
        .error_for_status()?;
    let mut stream = response.bytes_stream().eventsource();
    let mut tool_events = Vec::new();
    let mut terminal = None;
    while let Some(event) = stream.next().await {
        let event = event?;
        if event.data == "[DONE]" {
            continue;
        }
        ensure!(
            !event.data.contains("private-input-sentinel")
                && !event.data.contains("private-output-sentinel"),
            "raw adapter tool payload leaked into SSE"
        );
        let value: Value = serde_json::from_str(&event.data)?;
        if value["item"]["type"] == "mcp_call" {
            tool_events.push(value.clone());
        }
        if value["type"] == "response.completed" {
            terminal = Some(value["response"].clone());
        }
        ensure!(
            value["type"] != "response.failed",
            "native tool progress failed: {value}"
        );
    }
    let response = terminal.context("native tool completed terminal missing")?;
    let output = response["output"]
        .as_array()
        .context("native tool response output missing")?;
    let tools: Vec<_> = output
        .iter()
        .filter(|item| item["type"] == "mcp_call")
        .collect();
    ensure!(
        tools.len() == 1
            && tools[0]["name"] == "workspace/read"
            && tools[0]["status"] == "completed",
        "native tool progress was duplicated or left unresolved: {response}"
    );
    ensure!(
        tools[0]["arguments"] == "{}" && tools[0]["output"].is_null(),
        "tool projection exposed private adapter payload: {response}"
    );
    for kind in [
        "response.output_item.added",
        "response.mcp_call.in_progress",
        "response.output_item.done",
    ] {
        ensure!(
            tool_events
                .iter()
                .filter(|event| event["type"] == kind)
                .count()
                == 1,
            "missing or duplicate native tool event {kind}: {tool_events:?}"
        );
    }
    ensure!(
        tool_events
            .iter()
            .all(|event| event["item"]["id"] == tools[0]["id"]
                && event["agent"]["agent_name"] == "/root"),
        "native tool progress lost identity or owner: {tool_events:?}"
    );
    ensure!(
        stored(root.path(), &response)?["tool_calls"] == 1,
        "native tool notifications were budgeted more than once"
    );
    processes_stopped(root.path()).await?;
    service.stop().await
}

#[tokio::test]
async fn acp_session_close_failure_requires_recovery_and_still_reaps_processes() -> Result<()> {
    let upstream = MockServer::start().await;
    let root = tempfile::tempdir()?;
    let service = Server::start(
        root.path(),
        &configuration(root.path(), &upstream, "close_error", true)?,
    )
    .await?;
    let (_, response) = service.post(request()).await?;
    ensure!(
        response["status"] == "failed" && response["error"]["code"] == "recovery_required",
        "unconfirmed closure was reported completed: {response}"
    );
    ensure!(
        response["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("closure")),
        "cleanup failure was not identified: {response}"
    );
    let log = journal(root.path())?;
    ensure!(
        events(&log, "session/prompt").count() == 1 && events(&log, "session/close").count() == 1,
        "closure failure not exercised: {log:?}"
    );
    processes_stopped(root.path()).await?;
    service.stop().await
}

#[tokio::test]
async fn acp_late_operations_while_closing_require_recovery() -> Result<()> {
    for mode in ["late_tool", "late_terminal", "late_running"] {
        let upstream = MockServer::start().await;
        let root = tempfile::tempdir()?;
        let service = Server::start(
            root.path(),
            &configuration(root.path(), &upstream, mode, true)?,
        )
        .await?;
        let (_, response) = service.post(request()).await?;
        ensure!(
            response["status"] == "failed"
                && response["error"]["code"] == "recovery_required"
                && stored(root.path(), &response)?["recovery_required"] == true,
            "{mode} was reported settled: {response}"
        );
        ensure!(
            events(&journal(root.path())?, "late_work").count() == 1,
            "{mode} did not announce work while closing"
        );
        processes_stopped(root.path()).await?;
        service.stop().await?;
    }
    Ok(())
}
