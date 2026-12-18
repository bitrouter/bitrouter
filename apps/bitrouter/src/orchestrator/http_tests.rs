//! Real HTTP/SSE and WebSocket lifecycle behavior against a deterministic model transport.
use super::*;
use axum::routing::post;
use futures::{SinkExt, StreamExt};
use tokio_tungstenite::tungstenite::{Message as WsMessage, client::IntoClientRequest};

fn fixture_response(items: Vec<Value>) -> Value {
    json!({"id":format!("resp_{}",uuid::Uuid::new_v4().simple()),"object":"response","model":"fixture/model","status":"completed",
        "output":items,"usage":{"input_tokens":2,"output_tokens":1}})
}

async fn model(Json(body): Json<Value>) -> Json<Value> {
    if body["input"].as_array().is_some_and(|items| {
        items
            .iter()
            .any(|item| item["type"] == "function_call_output")
    }) {
        Json(fixture_response(vec![
            json!({"type":"message","id":"msg_final","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"echo confirmed","annotations":[],"logprobs":[]}]}),
        ]))
    } else {
        Json(fixture_response(vec![
            json!({"type":"function_call","id":"fc_echo","call_id":"echo_call","name":"echo","arguments":"{}","status":"completed"}),
        ]))
    }
}

fn request() -> Value {
    json!({"model":"fixture/model","input":"call echo","multi_agent":{"enabled":true},"stream":true,
        "tools":[{"type":"function","name":"echo","parameters":{"type":"object"}}]})
}

fn application(root: &std::path::Path, skip_auth: bool) -> Router {
    let config = crate::config::orchestrator::OrchestratorConfig {
        state_dir: root.join("state"),
        ..Default::default()
    };
    let runtime = Arc::new(Runtime::new(
        config,
        sea_orm::DatabaseConnection::Disconnected,
        None,
        skip_auth,
    ));
    router(runtime, Router::new().route("/v1/responses", post(model)))
}

#[tokio::test]
async fn native_requests_keep_the_inference_limit_before_orchestration_classification() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let config = crate::config::orchestrator::OrchestratorConfig {
        state_dir: root.path().join("state"),
        max_state_bytes: 4096,
        ..Default::default()
    };
    let runtime = Arc::new(Runtime::new(
        config,
        sea_orm::DatabaseConnection::Disconnected,
        None,
        true,
    ));
    let app = router(runtime, Router::new().route("/v1/responses", post(model)));
    let mut body = json!({"model":"fixture/model","input":"x".repeat(8192)});
    for stored in [false, true] {
        body["store"] = json!(stored);
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/responses")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))?,
            )
            .await?;
        ensure!(
            response.status()
                == if stored {
                    StatusCode::PAYLOAD_TOO_LARGE
                } else {
                    StatusCode::OK
                },
            "native and orchestration body allowances were conflated"
        );
    }
    ensure!(
        !root.path().join("state").exists(),
        "native or rejected input created orchestration state"
    );
    Ok(())
}

#[tokio::test]
async fn stored_and_opaque_continuations_inherit_multi_agent_and_require_its_beta() -> Result<()> {
    for stored in [true, false] {
        let root = tempfile::tempdir()?;
        let app = application(root.path(), true);
        let mut input = request();
        input["stream"] = json!(false);
        input["store"] = json!(stored);
        let created = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/responses")
                    .header("content-type", "application/json")
                    .header("openai-beta", "responses_multi_agent=v1")
                    .body(Body::from(input.to_string()))?,
            )
            .await?;
        ensure!(created.status() == StatusCode::OK, "creation failed");
        let first: Value =
            serde_json::from_slice(&axum::body::to_bytes(created.into_body(), 1024 * 1024).await?)?;
        let output = json!({"type":"function_call_output","call_id":first["output"][0]["call_id"],"output":"echo value"});
        let mut continuation =
            json!({"model":"fixture/model","store":stored,"input":[output.clone()]});
        if stored {
            continuation["previous_response_id"] = first["id"].clone();
        } else {
            let mut replay = first["output"]
                .as_array()
                .context("missing opaque output")?
                .clone();
            replay.push(output);
            continuation["input"] = json!(replay);
        }
        let rejected = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/responses")
                    .header("content-type", "application/json")
                    .body(Body::from(continuation.to_string()))?,
            )
            .await?;
        ensure!(
            rejected.status() == StatusCode::BAD_REQUEST,
            "inherited multi_agent skipped the beta requirement"
        );
        let resumed = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/responses")
                    .header("content-type", "application/json")
                    .header("openai-beta", "responses_multi_agent=v1")
                    .body(Body::from(continuation.to_string()))?,
            )
            .await?;
        ensure!(resumed.status() == StatusCode::OK, "continuation failed");
        let result: Value =
            serde_json::from_slice(&axum::body::to_bytes(resumed.into_body(), 1024 * 1024).await?)?;
        ensure!(
            result["status"] == "completed" && result["multi_agent"]["enabled"] == true,
            "continuation bypassed the orchestrator: {result}"
        );
        ensure!(
            result["output"].as_array().is_some_and(|items| items
                .iter()
                .any(|item| item["agent"]["agent_name"] == "/root"
                    && item["content"][0]["text"] == "echo confirmed")),
            "continuation did not restore the issuing agent"
        );
    }
    Ok(())
}

#[tokio::test]
async fn sse_preserves_function_lifecycle_agent_attribution_and_one_terminal() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = application(root.path(), true);
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .header("openai-beta", "responses_multi_agent=v1")
                .body(Body::from(request().to_string()))?,
        )
        .await?;
    ensure!(response.status() == StatusCode::OK, "SSE rejected");
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
    let text = String::from_utf8(bytes.to_vec())?;
    let events: Vec<Value> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(serde_json::from_str)
        .collect::<std::result::Result<_, _>>()?;
    for (index, event) in events.iter().enumerate() {
        ensure!(
            event["sequence_number"] == index as u64,
            "event sequence changed"
        );
    }
    ensure!(
        events
            .iter()
            .filter(|e| e["type"] == "response.completed")
            .count()
            == 1,
        "missing or repeated terminal"
    );
    ensure!(
        events
            .iter()
            .any(|e| e["type"] == "response.output_item.added"
                && e["item"]["status"] == "in_progress"),
        "item did not open"
    );
    ensure!(
        events
            .iter()
            .any(|e| e["type"] == "response.function_call_arguments.done"
                && e["agent"]["agent_name"] == "/root"),
        "arguments lost agent attribution"
    );
    let terminal = events.last().context("missing terminal")?;
    ensure!(
        terminal["response"]["output"][0]["call_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("call_br_")),
        "terminal lost the client function"
    );
    Ok(())
}

#[tokio::test]
async fn authentication_precedes_state_creation_and_beta_rejection_precedes_dispatch() -> Result<()>
{
    let root = tempfile::tempdir()?;
    let response = application(root.path(), false)
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(request().to_string()))?,
        )
        .await?;
    ensure!(
        response.status() == StatusCode::UNAUTHORIZED,
        "unauthenticated response was admitted"
    );
    ensure!(
        !root.path().join("state").exists(),
        "unauthorized request created state"
    );
    let response = application(root.path(), true)
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .body(Body::from(request().to_string()))?,
        )
        .await?;
    ensure!(
        response.status() == StatusCode::BAD_REQUEST,
        "missing beta header was accepted"
    );
    ensure!(
        !root.path().join("state").exists(),
        "rejected beta request created state"
    );
    for field in ["store", "stream", "background"] {
        let mut invalid = request();
        invalid[field] = json!("false");
        let response = application(root.path(), true)
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/responses")
                    .header("content-type", "application/json")
                    .header("openai-beta", "responses_multi_agent=v1")
                    .body(Body::from(invalid.to_string()))?,
            )
            .await?;
        ensure!(
            response.status() == StatusCode::BAD_REQUEST,
            "invalid {field} was accepted"
        );
        ensure!(
            !root.path().join("state").exists(),
            "invalid {field} created retained state"
        );
    }
    Ok(())
}

#[tokio::test]
async fn websocket_completion_race_returns_input_for_the_next_response() -> Result<()> {
    let root = tempfile::tempdir()?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let app = application(root.path(), true);
    let server = tokio::spawn(async move { axum::serve(listener, app).await });
    let mut upgrade = format!("ws://{address}/v1/responses").into_client_request()?;
    upgrade
        .headers_mut()
        .insert("openai-beta", "responses_multi_agent=v1".parse()?);
    let (mut socket, _) = tokio_tungstenite::connect_async(upgrade).await?;
    let mut create = request();
    create["type"] = json!("response.create");
    socket
        .send(WsMessage::Text(create.to_string().into()))
        .await?;
    let first = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(frame) = socket.next().await {
            if let WsMessage::Text(text) = frame? {
                let event: Value = serde_json::from_str(&text)?;
                if event["type"] == "response.completed" {
                    return Ok::<_, anyhow::Error>(event["response"].clone());
                }
            }
        }
        anyhow::bail!("socket ended before a response terminal")
    })
    .await??;
    let outputs = json!([{"type":"function_call_output","call_id":first["output"][0]["call_id"],"output":"echo value"}]);
    socket
        .send(WsMessage::Text(
            json!({"type":"response.inject","response_id":first["id"],"input":outputs})
                .to_string()
                .into(),
        ))
        .await?;
    let failure = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(frame) = socket.next().await {
            if let WsMessage::Text(text) = frame? {
                let event: Value = serde_json::from_str(&text)?;
                if event["type"] == "response.inject.failed" {
                    return Ok::<_, anyhow::Error>(event);
                }
            }
        }
        anyhow::bail!("socket ended before injection acknowledgment")
    })
    .await??;
    ensure!(
        failure["error"]["code"] == "response_already_completed" && failure["input"] == outputs,
        "completion race lost input"
    );
    socket.send(WsMessage::Text(json!({"type":"response.create","model":"fixture/model","previous_response_id":first["id"],"input":failure["input"]}).to_string().into())).await?;
    let last = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while let Some(frame) = socket.next().await {
            if let WsMessage::Text(text) = frame? {
                let event: Value = serde_json::from_str(&text)?;
                if event["type"] == "response.completed" {
                    return Ok::<_, anyhow::Error>(event["response"].clone());
                }
                ensure!(
                    event["type"] != "response.failed",
                    "continuation failed: {event}"
                );
            }
        }
        anyhow::bail!("socket ended before continuation")
    })
    .await??;
    ensure!(
        last["output"][0]["content"][0]["text"] == "echo confirmed",
        "client result did not resume the stored agent"
    );
    socket.close(None).await?;
    server.abort();
    let _ = server.await;
    Ok(())
}

#[tokio::test]
async fn stored_response_routes_read_cancel_and_delete_the_owned_snapshot() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = application(root.path(), true);
    let mut input = request();
    input["stream"] = json!(false);
    input["parallel_tool_calls"] = json!(false);
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .header("openai-beta", "responses_multi_agent=v1")
                .body(Body::from(input.to_string()))?,
        )
        .await?;
    ensure!(response.status() == StatusCode::OK, "creation failed");
    let first: Value =
        serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 1024 * 1024).await?)?;
    ensure!(
        first["parallel_tool_calls"] == false,
        "parallel tool policy was not retained"
    );
    let id = first["id"].as_str().context("missing response identity")?;
    for (method, path) in [
        (Method::GET, format!("/v1/responses/{id}")),
        (Method::POST, format!("/v1/responses/{id}/cancel")),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::empty())?,
            )
            .await?;
        ensure!(
            response.status() == StatusCode::OK,
            "stored route was not mounted"
        );
        let restored: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 1024 * 1024).await?,
        )?;
        ensure!(restored == first, "stored projection changed");
    }
    let path = format!("/v1/responses/{id}");
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(path.as_str())
                .body(Body::empty())?,
        )
        .await?;
    ensure!(response.status() == StatusCode::OK, "deletion failed");
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(path)
                .body(Body::empty())?,
        )
        .await?;
    ensure!(
        response.status() == StatusCode::NOT_FOUND,
        "deleted response remained readable"
    );
    Ok(())
}
