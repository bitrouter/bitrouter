//! The shipped server owns local tools and stored client handoffs across restarts.
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use bitrouter_ai::protocol::responses::{ResponsesCompactRequest, ResponsesRequest};
use bitrouter_sdk::gateway::GatewayClient;
use futures::StreamExt;
use serde_json::{Value, json};
use tokio::process::{Child, Command};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[path = "orchestrator_process/anthropic.rs"]
mod anthropic;

async fn counted_upstream() -> MockServer {
    let upstream = MockServer::builder()
        .body_print_limit(wiremock::BodyPrintLimit::Limited(256))
        .start()
        .await;
    Mock::given(method("POST"))
        .and(path("/responses/input_tokens"))
        .respond_with(|request: &wiremock::Request| {
            // The scripted provider defines one input token per serialized
            // byte. This is an exact test-provider contract, not a production
            // heuristic used by BitRouter.
            let count = request.body.len() as u64;
            ResponseTemplate::new(200)
                .set_body_json(json!({"object":"response.input_tokens","input_tokens":count}))
        })
        .mount(&upstream)
        .await;
    upstream
}

fn completion(content: Value, finish: &str) -> ResponseTemplate {
    let mut output = Vec::new();
    if let Some(text) = content["content"].as_str() {
        output.push(json!({"type":"message","id":"fixture-message","role":"assistant","status":"completed","content":[{"type":"output_text","text":text,"annotations":[],"logprobs":[]}]}));
    }
    for call in content["tool_calls"].as_array().into_iter().flatten() {
        output.push(json!({"type":"function_call","id":format!("fc_{}",call["id"].as_str().unwrap_or("fixture")),"call_id":call["id"],"name":call["function"]["name"],"arguments":call["function"]["arguments"],"status":"completed"}));
    }
    ResponseTemplate::new(200).set_body_json(json!({
        "id":"resp-orchestrator-fixture","object":"response","created_at":1,"model":"test-model","status":if finish == "length" {"incomplete"} else {"completed"},"output":output,
        "usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0},"output_tokens_details":{"reasoning_tokens":0}}
    }))
}

fn has_result(request: &wiremock::Request, id: &str) -> bool {
    request.body_json::<Value>().is_ok_and(|body| {
        body["input"].as_array().is_some_and(|messages| {
            messages
                .iter()
                .any(|m| m["type"] == "function_call_output" && m["call_id"] == id)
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
            "inherit_defaults: false\nregistry: {{enabled: false}}\nserver: {{listen: 'LISTEN_ADDRESS', skip_auth: true}}\ndatabase: {{url: 'sqlite://service.db?mode=rwc'}}\norchestrator:\n  state_dir: state\n{local}providers:\n  fixture:\n    api_base: '{}'\n    api_key: fixture-key\n    api_protocol:\n      - '*': responses\n    models:\n      - id: test-model\n        token_limits: {{context_window: 100000, max_output_tokens: 4096}}\n        input_token_counting: responses\n",
            provider.uri()
        ),
    )?;
    Ok(config)
}

fn long_context() -> Vec<Value> {
    vec![
        json!({"role":"user","content":"source facts with exact constraint A-117 ".repeat(300)}),
        json!({"role":"assistant","content":"confirmed old work ".repeat(200)}),
        json!({"role":"user","content":"recent second task"}),
        json!({"role":"assistant","content":"recent second result"}),
        json!({"role":"user","content":"recent third task"}),
        json!({"role":"assistant","content":"recent third result"}),
        json!({"role":"user","content":"continue with A-117"}),
    ]
}

fn native_sse(template: Value) -> ResponseTemplate {
    let item = &template["output"][0];
    let mut body = String::new();
    for event in [
        json!({"type":"response.output_item.added","output_index":0,"item":{"id":item["id"],"type":"message","role":"assistant","status":"in_progress","content":[]}}),
        json!({"type":"response.content_part.added","output_index":0,"item_id":item["id"],"content_index":0,"part":{"type":"output_text","text":"","annotations":[],"logprobs":[]}}),
        json!({"type":"response.output_text.delta","output_index":0,"item_id":item["id"],"content_index":0,"delta":item["content"][0]["text"],"logprobs":[]}),
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        json!({"type":"response.completed","response":template}),
    ] {
        body.push_str(&format!(
            "event: {}\ndata: {event}\n\n",
            event["type"].as_str().unwrap_or("message")
        ));
    }
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

fn model_reply(request: &wiremock::Request, fail_task: bool) -> ResponseTemplate {
    let Ok(body) = request.body_json::<Value>() else {
        return ResponseTemplate::new(400);
    };
    let summary = body["instructions"]
        .as_str()
        .is_some_and(|text| text.starts_with("Summarize the supplied"));
    if summary
        && (body
            .get("tools")
            .is_some_and(|tools| !tools.as_array().is_some_and(Vec::is_empty))
            || body["tool_choice"] != "none"
            || body.get("context_management").is_some())
    {
        return ResponseTemplate::new(400)
            .set_body_json(json!({"error":{"message":"summary isolation failed"}}));
    }
    if !summary && fail_task {
        return ResponseTemplate::new(503)
            .set_body_json(json!({"error":{"message":"task outcome unavailable"}}));
    }
    let text = if summary {
        "Confirmed A-117 and old work. Continue the remaining task."
    } else {
        "continued A-117"
    };
    let response = json!({"id":"resp-scripted","object":"response","model":"test-model","status":"completed","created_at":1,
        "output":[{"type":"message","id":"msg-scripted","role":"assistant","status":"completed","content":[{"type":"output_text","text":text,"annotations":[],"logprobs":[]}]}],
        "usage":{"input_tokens":100,"output_tokens":20,"total_tokens":120,"input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0},"output_tokens_details":{"reasoning_tokens":0}}});
    if body["stream"] == true {
        native_sse(response)
    } else {
        ResponseTemplate::new(200).set_body_json(response)
    }
}

async fn create_json(service: &Server, request: Value) -> Result<Value> {
    let request: ResponsesRequest = serde_json::from_value(request)?;
    Ok(serde_json::to_value(
        GatewayClient::new(&service.endpoint, None)?
            .responses(&request)
            .await?,
    )?)
}

async fn create_stream(service: &Server, request: Value) -> Result<Value> {
    let request: ResponsesRequest = serde_json::from_value(request)?;
    let mut stream = GatewayClient::new(&service.endpoint, None)?
        .stream_responses(&request)
        .await?;
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(serde_json::to_value(event?.data)?);
    }
    let terminal = events
        .iter()
        .rev()
        .find(|event| {
            matches!(
                event["type"].as_str(),
                Some("response.completed" | "response.failed" | "response.incomplete")
            )
        })
        .context("missing terminal event")?;
    for (index, item) in terminal["response"]["output"]
        .as_array()
        .context("missing output")?
        .iter()
        .enumerate()
    {
        if item["type"] == "compaction" {
            ensure!(
                events
                    .iter()
                    .any(|event| event["type"] == "response.output_item.done"
                        && event["output_index"] == index
                        && event["item"] == *item),
                "compaction SSE projection differs from terminal"
            );
        }
    }
    Ok(terminal["response"].clone())
}

#[tokio::test]
async fn compaction_all_entry_points_and_full_window_replay_over_the_shipped_server() -> Result<()>
{
    let upstream = counted_upstream().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(|request: &wiremock::Request| model_reply(request, false))
        .mount(&upstream)
        .await;
    let root = tempfile::tempdir()?;
    let workspace = tempfile::tempdir()?;
    let config = configuration(root.path(), &upstream, Some(workspace.path()))?;
    let service = Server::start(root.path(), &config).await?;
    let client = GatewayClient::new(&service.endpoint, None)?;
    let compact: ResponsesCompactRequest =
        serde_json::from_value(json!({"model":"test-model","input":long_context()}))?;
    let compact = client.compact_responses(&compact).await.map_err(|error| {
        if let bitrouter_sdk::error::Error::Service(failure) = &error {
            anyhow::anyhow!(
                "standalone failed: {}",
                serde_json::to_string(&failure.body).unwrap_or_default()
            )
        } else {
            anyhow::Error::from(error)
        }
    })?;
    ensure!(compact.object == "response.compaction" && compact.usage.total_tokens == 120);
    ensure!(
        compact
            .output
            .iter()
            .any(|item| item["type"] == "compaction")
    );
    for item in compact
        .output
        .iter()
        .filter(|item| item["type"] == "message")
    {
        ensure!(
            item["id"].is_string() && item["status"] == "completed" && item["content"].is_array()
        );
    }
    let mut replay = compact.output;
    replay.push(json!({"role":"user","content":"resume full standalone window"}));
    let replay: ResponsesRequest =
        serde_json::from_value(json!({"model":"test-model","input":replay}))?;
    let response = serde_json::to_value(client.responses(&replay).await?)?;
    ensure!(
        response["status"] == "completed",
        "window replay failed: {response}"
    );
    for streaming in [false, true] {
        let mut trigger = long_context();
        trigger.push(json!({"type":"compaction_trigger"}));
        let request = json!({"model":"test-model","input":trigger,"store":true,"stream":streaming});
        let forced = if streaming {
            create_stream(&service, request).await?
        } else {
            create_json(&service, request).await?
        };
        ensure!(
            forced["status"] == "completed"
                && forced["output"]
                    .as_array()
                    .is_some_and(|items| items.len() == 1 && items[0]["type"] == "compaction"),
            "forced mode generated task output or failed: {forced}"
        );
        let source_path = root.path().join("state").join(format!(
            "{}.json",
            forced["id"].as_str().context("missing source id")?
        ));
        let source_before = std::fs::read(&source_path)?;
        let source_request: ResponsesCompactRequest = serde_json::from_value(
            json!({"model":"test-model","previous_response_id":forced["id"],"input":long_context()}),
        )?;
        let source_window = client.compact_responses(&source_request).await?;
        ensure!(
            source_window.object == "response.compaction"
                && source_window.usage.total_tokens == 120
        );
        ensure!(
            std::fs::read(source_path)? == source_before,
            "standalone wrote to its source snapshot"
        );
        let resumed = create_json(&service,json!({"model":"test-model","previous_response_id":forced["id"],"input":"continue stored compacted context"})).await?;
        ensure!(
            resumed["status"] == "completed",
            "stored trigger continuation failed: {resumed}"
        );
        let request = json!({"model":"test-model","input":long_context(),"stream":streaming,"context_management":[{"type":"compaction","compact_threshold":5000}]});
        let automatic = if streaming {
            create_stream(&service, request).await?
        } else {
            create_json(&service, request).await?
        };
        ensure!(
            automatic["status"] == "completed" && automatic["usage"]["total_tokens"] == 240,
            "automatic mode did not continue/account: {automatic}"
        );
        let requests = upstream
            .received_requests()
            .await
            .context("missing upstream log")?;
        let task = requests
            .iter()
            .rev()
            .find(|request| request.url.path() == "/responses")
            .context("missing automatic task")?
            .body_json::<Value>()?;
        ensure!(
            task["tools"]
                .as_array()
                .is_none_or(|tools| tools.iter().all(|tool| !tool["name"]
                    .as_str()
                    .is_some_and(|name| name.starts_with("local__")))),
            "compaction-only selection added local tool grants"
        );
        let item = automatic["output"]
            .as_array()
            .and_then(|items| items.iter().find(|item| item["type"] == "compaction"))
            .context("missing automatic compaction")?
            .clone();
        let resumed = create_json(&service,json!({"model":"test-model","input":[item,{"role":"user","content":"resume latest automatic boundary"}]})).await?;
        ensure!(
            resumed["status"] == "completed",
            "boundary replay failed: {resumed}"
        );
        let status = reqwest::Client::new()
            .get(format!(
                "{}/v1/responses/{}",
                service.endpoint,
                automatic["id"].as_str().context("missing id")?
            ))
            .send()
            .await?
            .status();
        ensure!(
            status == reqwest::StatusCode::NOT_FOUND,
            "compaction-only selection created a readable snapshot"
        );
    }
    service.stop().await?;
    Ok(())
}

#[tokio::test]
async fn compaction_and_task_failures_never_send_to_an_unchecked_fallback() -> Result<()> {
    for fail_task in [false, true] {
        let upstream = counted_upstream().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(move |request: &wiremock::Request| {
                if fail_task {
                    model_reply(request, true)
                } else {
                    ResponseTemplate::new(503)
                        .set_body_json(json!({"error":{"message":"summary outcome unavailable"}}))
                }
            })
            .mount(&upstream)
            .await;
        let fallback = counted_upstream().await;
        Mock::given(method("POST"))
            .and(path("/responses"))
            .respond_with(|request: &wiremock::Request| model_reply(request, false))
            .expect(0)
            .mount(&fallback)
            .await;
        let root = tempfile::tempdir()?;
        let config = configuration(root.path(), &upstream, None)?;
        let mut source = std::fs::read_to_string(&config)?;
        source.push_str(&format!("  z-fallback:\n    api_base: '{}'\n    api_key: fallback-key\n    api_protocol:\n      - '*': responses\n    models:\n      - id: test-model\n        token_limits: {{context_window: 1000, max_output_tokens: 128}}\n        input_token_counting: responses\n",fallback.uri()));
        std::fs::write(&config, source)?;
        let service = Server::start(root.path(), &config).await?;
        for streaming in [false, true] {
            let request = json!({"model":"test-model","input":long_context(),"store":true,"stream":streaming,"context_management":[{"type":"compaction","compact_threshold":5000}]});
            let response = if streaming {
                create_stream(&service, request).await?
            } else {
                create_json(&service, request).await?
            };
            ensure!(
                response["status"] == "failed" && response["error"]["code"] == "recovery_required",
                "unknown work was not fenced: {response}"
            );
            let stored: Value = reqwest::Client::new()
                .get(format!(
                    "{}/v1/responses/{}",
                    service.endpoint,
                    response["id"].as_str().context("missing id")?
                ))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            ensure!(stored["status"] == "failed");
        }
        let mut input = long_context();
        input.push(json!({"type":"compaction_trigger"}));
        let response = create_json(
            &service,
            json!({"model":"test-model","input":input,"store":true}),
        )
        .await?;
        if fail_task {
            ensure!(response["status"] == "completed");
        } else {
            ensure!(response["status"] == "failed");
        }
        service.stop().await?;
        let requests = upstream
            .received_requests()
            .await
            .context("missing upstream request log")?;
        assert_eq!(
            requests
                .iter()
                .filter(|request| request.url.path() == "/responses")
                .count(),
            if fail_task { 5 } else { 3 }
        );
        upstream.verify().await;
        fallback.verify().await;
    }
    Ok(())
}

#[tokio::test]
async fn missing_native_usage_details_are_not_restored_from_canonical_zero_defaults() -> Result<()>
{
    let upstream = counted_upstream().await;
    Mock::given(method("POST")).and(path("/responses")).respond_with(ResponseTemplate::new(200).set_body_json(json!({
        "id":"resp-unknown-details","object":"response","model":"test-model","status":"completed","created_at":1,
        "output":[{"type":"message","id":"msg-unknown-details","role":"assistant","status":"completed","content":[{"type":"output_text","text":"Keep constraint A-117 and continue.","annotations":[],"logprobs":[]}]}],
        "usage":{"input_tokens":100,"output_tokens":20,"total_tokens":120}
    }))).expect(3).mount(&upstream).await;
    let root = tempfile::tempdir()?;
    let config = configuration(root.path(), &upstream, None)?;
    let service = Server::start(root.path(), &config).await?;
    let response = reqwest::Client::new()
        .post(format!("{}/v1/responses/compact", service.endpoint))
        .json(&json!({"model":"test-model","input":long_context()}))
        .send()
        .await?;
    ensure!(response.status() == reqwest::StatusCode::BAD_REQUEST);
    let failed: Value = response.json().await?;
    ensure!(
        failed["error"]["code"] == "compaction_usage_unavailable"
            && failed["error"]["operation"]["certainty"] == "Observed",
        "unknown usage became a successful window: {failed}"
    );
    let automatic=create_json(&service,json!({"model":"test-model","input":long_context(),"context_management":[{"type":"compaction","compact_threshold":5000}]})).await?;
    ensure!(
        automatic["status"] == "completed" && automatic["usage"].is_null(),
        "create invented missing usage details: {automatic}"
    );
    service.stop().await?;
    upstream.verify().await;
    Ok(())
}

#[tokio::test]
async fn server_executes_a_granted_local_tool_and_reloads_stored_output() -> Result<()> {
    let upstream = counted_upstream().await;
    let work = tempfile::tempdir()?;
    std::fs::write(work.path().join("marker"), "local-marker-value")?;
    Mock::given(method("POST")).and(path("/responses"))
        .and(|request: &wiremock::Request| !has_result(request,"local_read"))
        .respond_with(completion(json!({"role":"assistant","content":null,"tool_calls":[{
            "id":"local_read","type":"function","function":{"name":"local__read","arguments":"{\"path\":\"marker\"}"}
        }]}),"tool_calls")).expect(1).mount(&upstream).await;
    Mock::given(method("POST"))
        .and(path("/responses"))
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
    let upstream = counted_upstream().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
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
        .and(path("/responses"))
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
