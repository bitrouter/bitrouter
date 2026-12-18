//! The shipped server owns local tools and stored client handoffs across restarts.
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use bitrouter_ai::protocol::responses::ResponsesRequest;
use bitrouter_sdk::gateway::GatewayClient;
use serde_json::{Value, json};
use tokio::process::{Child, Command};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn completion(content: Value, finish: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "id":"chatcmpl-orchestrator-fixture","object":"chat.completion","created":1,"model":"test-model",
        "choices":[{"index":0,"message":content,"finish_reason":finish}],
        "usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}
    }))
}

fn has_result(request: &wiremock::Request, id: &str) -> bool {
    request.body_json::<Value>().is_ok_and(|body| {
        body["messages"].as_array().is_some_and(|messages| {
            messages
                .iter()
                .any(|m| m["role"] == "tool" && m["tool_call_id"] == id)
        })
    })
}

struct Server {
    child: Child,
    endpoint: String,
}

impl Server {
    async fn start(root: &Path, config: &Path) -> Result<Self> {
        let port = TcpListener::bind("127.0.0.1:0")?;
        let address = port.local_addr()?;
        let template = std::fs::read_to_string(config)?;
        let active = root.join("active.yaml");
        std::fs::write(
            &active,
            template.replace("LISTEN_ADDRESS", &address.to_string()),
        )?;
        drop(port);
        let executable = std::env::var_os("BITROUTER_TEST_GATEWAY_BINARY")
            .unwrap_or_else(|| env!("CARGO_BIN_EXE_bitrouter").into());
        let log = std::fs::File::create(root.join("server.log"))?;
        let mut child = Command::new(executable)
            .current_dir(root)
            .env("BITROUTER_HOME", root.join("home"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("BITROUTER_NO_UPDATE_CHECK", "1")
            .args(["serve", "--config"])
            .arg(&active)
            .stdout(log.try_clone()?)
            .stderr(log)
            .kill_on_drop(true)
            .spawn()?;
        let endpoint = format!("http://{address}");
        let http = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()?;
        for _ in 0..200 {
            if http
                .get(format!("{endpoint}/health"))
                .send()
                .await
                .is_ok_and(|r| r.status().is_success())
            {
                return Ok(Self { child, endpoint });
            }
            if let Some(status) = child.try_wait()? {
                anyhow::bail!(
                    "server exited with {status}: {}",
                    std::fs::read_to_string(root.join("server.log"))?
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        anyhow::bail!(
            "server startup timed out: {}",
            std::fs::read_to_string(root.join("server.log"))?
        )
    }
    async fn stop(mut self) -> Result<()> {
        self.child.kill().await?;
        self.child.wait().await?;
        Ok(())
    }
}

fn configuration(root: &Path, provider: &MockServer, workspace: Option<&Path>) -> Result<PathBuf> {
    let local = match workspace {
        Some(workspace) => format!(
            "  local_tools:\n    workspace: {}\n",
            serde_json::to_string(workspace)?
        ),
        None => String::new(),
    };
    let config = root.join("template.yaml");
    std::fs::write(
        &config,
        format!(
            "inherit_defaults: false\nregistry: {{enabled: false}}\nserver: {{listen: 'LISTEN_ADDRESS', skip_auth: true}}\ndatabase: {{url: 'sqlite://service.db?mode=rwc'}}\norchestrator:\n  state_dir: state\n{local}providers:\n  fixture:\n    api_base: '{}'\n    api_key: fixture-key\n    api_protocol:\n      - '*': chat_completions\n    models:\n      - id: test-model\n",
            provider.uri()
        ),
    )?;
    Ok(config)
}

#[tokio::test]
async fn server_executes_a_granted_local_tool_and_reloads_stored_output() -> Result<()> {
    let upstream = MockServer::start().await;
    let work = tempfile::tempdir()?;
    std::fs::write(work.path().join("marker"), "local-marker-value")?;
    Mock::given(method("POST")).and(path("/chat/completions"))
        .and(|request: &wiremock::Request| !has_result(request,"local_read"))
        .respond_with(completion(json!({"role":"assistant","content":null,"tool_calls":[{
            "id":"local_read","type":"function","function":{"name":"local__read","arguments":"{\"path\":\"marker\"}"}
        }]}),"tool_calls")).expect(1).mount(&upstream).await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(|request: &wiremock::Request| {
            has_result(request, "local_read")
                && String::from_utf8_lossy(&request.body).contains("local-marker-value")
        })
        .respond_with(completion(
            json!({"role":"assistant","content":"read confirmed"}),
            "stop",
        ))
        .expect(1)
        .mount(&upstream)
        .await;
    let root = tempfile::tempdir()?;
    let config = configuration(root.path(), &upstream, Some(work.path()))?;
    let service = Server::start(root.path(), &config).await?;
    let request: ResponsesRequest = serde_json::from_value(
        json!({"model":"test-model","input":"Read marker", "store":true,"multi_agent":{"enabled":true}}),
    )?;
    let response = GatewayClient::new(&service.endpoint, None)?
        .responses(&request)
        .await?;
    let response = serde_json::to_value(response)?;
    ensure!(
        response["status"] == "completed",
        "orchestration failed: {response}"
    );
    ensure!(
        response["output"].as_array().is_some_and(|items| items
            .iter()
            .any(|i| i["type"] == "mcp_call" && i["name"] == "local__read")),
        "local tool was not executed by the server"
    );
    let id = response["id"]
        .as_str()
        .context("missing response ID")?
        .to_owned();
    service.stop().await?;
    let service = Server::start(root.path(), &config).await?;
    let restored: Value = reqwest::Client::builder()
        .no_proxy()
        .build()?
        .get(format!("{}/v1/responses/{id}", service.endpoint))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        restored["output"] == response["output"],
        "stored output changed across restart"
    );
    ensure!(
        restored["usage"] == response["usage"],
        "stored usage changed across restart"
    );
    service.stop().await?;
    upstream.verify().await;
    Ok(())
}

#[tokio::test]
async fn client_function_handoff_continues_after_server_restart() -> Result<()> {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(|request: &wiremock::Request| !has_result(request, "client_echo"))
        .respond_with(completion(
            json!({"role":"assistant","content":null,"tool_calls":[{
                "id":"client_echo","type":"function","function":{"name":"echo","arguments":"{}"}
            }]}),
            "tool_calls",
        ))
        .expect(1)
        .mount(&upstream)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(|request: &wiremock::Request| has_result(request, "client_echo"))
        .respond_with(completion(
            json!({"role":"assistant","content":"continued"}),
            "stop",
        ))
        .expect(1)
        .mount(&upstream)
        .await;
    let root = tempfile::tempdir()?;
    let config = configuration(root.path(), &upstream, None)?;
    let service = Server::start(root.path(), &config).await?;
    let http = reqwest::Client::builder().no_proxy().build()?;
    let first:Value=http.post(format!("{}/v1/responses",service.endpoint)).header("openai-beta","responses_multi_agent=v1")
        .json(&json!({"model":"test-model","input":"ask the echo tool","multi_agent":{"enabled":true},"tools":[{"type":"function","name":"echo","parameters":{"type":"object"}}]}))
        .send().await?.error_for_status()?.json().await?;
    ensure!(
        first["status"] == "completed",
        "first response failed: {first}"
    );
    ensure!(
        first["output"][0]["agent"]["agent_name"] == "/root",
        "missing root attribution"
    );
    service.stop().await?;
    let service = Server::start(root.path(), &config).await?;
    let response:Value=http.post(format!("{}/v1/responses",service.endpoint)).header("openai-beta","responses_multi_agent=v1")
        .json(&json!({"model":"test-model","previous_response_id":first["id"],
            "input":[{"type":"function_call_output","call_id":first["output"][0]["call_id"],"output":"client value"}]}))
        .send().await?.error_for_status()?.json().await?;
    ensure!(
        response["status"] == "completed",
        "continuation failed: {response}"
    );
    ensure!(
        response["output"]
            .as_array()
            .is_some_and(|items| items.iter().any(|i| i["content"][0]["text"] == "continued")),
        "result did not reach its agent"
    );
    service.stop().await?;
    upstream.verify().await;
    Ok(())
}
