//! Real HTTP/SSE lifecycle behavior against a deterministic model transport.
use super::*;
use axum::routing::post;

fn scripted_backend(backend: Router) -> Router {
    backend.layer(axum::middleware::from_fn(
        |request: Request, next: Next| async move {
            let control = request
                .extensions()
                .get::<super::super::ModelStep>()
                .and_then(|step| step.0.clone());
            if let Some(control) = control {
                if control.expected.is_none() {
                    let bytes =
                        match axum::body::to_bytes(request.into_body(), 16 * 1024 * 1024).await {
                            Ok(bytes) => bytes,
                            Err(_) => return StatusCode::BAD_REQUEST.into_response(),
                        };
                    let admission = serde_json::from_slice::<Value>(&bytes)
                        .map_err(anyhow::Error::from)
                        .and_then(|request| {
                            super::super::compaction::tests::fixture_admission(&request)
                        });
                    if let Ok(admission) = admission {
                        let _ = control.record(|evidence| evidence.admission = Some(admission));
                    }
                    return StatusCode::NO_CONTENT.into_response();
                }
                let _ = control.record(|evidence| {
                    evidence.sent = true;
                    evidence.terminal = true;
                });
            }
            next.run(request).await
        },
    ))
}

fn fixture_response(items: Vec<Value>) -> Value {
    json!({"id":format!("resp_{}",uuid::Uuid::new_v4().simple()),"object":"response","model":"fixture/model","status":"completed",
        "output":items,"usage":{"input_tokens":2,"output_tokens":1}})
}

fn sdk_response_fields(response: &Value) -> Result<()> {
    // OpenAI 7.75.0 beta Responses requires these fields even when they are null.
    for name in [
        "id",
        "access_programs",
        "created_at",
        "error",
        "incomplete_details",
        "instructions",
        "metadata",
        "model",
        "object",
        "output",
        "parallel_tool_calls",
        "temperature",
        "tool_choice",
        "tools",
        "top_p",
    ] {
        ensure!(
            response.get(name).is_some(),
            "SDK-required response.{name} missing"
        );
    }
    for name in ["error", "incomplete_details", "access_programs"] {
        ensure!(
            response[name].is_null() || response[name].is_object(),
            "response.{name} has the wrong nullable type"
        );
    }
    ensure!(
        response["instructions"].is_null()
            || response["instructions"].is_string()
            || response["instructions"].is_array()
    );
    for name in ["temperature", "top_p"] {
        ensure!(response[name].is_null() || response[name].is_number());
    }
    for item in response["output"]
        .as_array()
        .context("response output missing")?
    {
        ensure!(item["agent"]["agent_name"].is_string());
        if item["type"] == "message" {
            ensure!(
                item["status"].is_string(),
                "SDK-required message status missing"
            );
            for part in item["content"]
                .as_array()
                .context("message content missing")?
            {
                if part["type"] == "output_text" {
                    ensure!(
                        part["annotations"].is_array(),
                        "SDK-required annotations missing"
                    );
                }
            }
        }
    }
    Ok(())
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
    router(
        runtime,
        scripted_backend(Router::new().route("/v1/responses", post(model))),
    )
}

#[tokio::test]
async fn sse_text_delta_arrives_before_the_inner_gateway_finishes() -> Result<()> {
    let root = tempfile::tempdir()?;
    let release = Arc::new(tokio::sync::Notify::new());
    let upstream_release = release.clone();
    let backend = Router::new().route("/v1/responses", post(move |Json(request): Json<Value>| {
        let release = upstream_release.clone();
        async move {
            if request["stream"] != true { return StatusCode::BAD_REQUEST.into_response(); }
            let item = json!({"type":"message","id":"native","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":"early late","annotations":[],"logprobs":[]}]});
            let stream = async_stream::stream! {
                for event in [
                    json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"native","role":"assistant","status":"in_progress","content":[]}}),
                    json!({"type":"response.content_part.added","output_index":0,"item_id":"native","content_index":0,"part":{"type":"output_text","text":"","annotations":[],"logprobs":[]}}),
                    json!({"type":"response.output_text.delta","output_index":0,"item_id":"native","content_index":0,"delta":"early "}),
                ] {
                    yield Ok::<_, Infallible>(Event::default().data(event.to_string()));
                }
                release.notified().await;
                for event in [
                    json!({"type":"response.output_text.delta","output_index":0,"item_id":"native","content_index":0,"delta":"late"}),
                    json!({"type":"response.output_item.done","output_index":0,"item":item}),
                    json!({"type":"response.completed","response":fixture_response(vec![item])}),
                ] {
                    yield Ok::<_, Infallible>(Event::default().data(event.to_string()));
                }
            };
            Sse::new(stream).into_response()
        }
    }));
    let runtime = Arc::new(Runtime::new(
        crate::config::orchestrator::OrchestratorConfig {
            state_dir: root.path().join("state"),
            ..Default::default()
        },
        sea_orm::DatabaseConnection::Disconnected,
        None,
        true,
    ));
    let response = router(runtime, scripted_backend(backend))
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .header("openai-beta", "responses_multi_agent=v1")
                .body(Body::from(request().to_string()))?,
        )
        .await?;
    let mut stream = response.into_body().into_data_stream().eventsource();
    let early = tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while let Some(event) = stream.next().await {
            let event: Value = serde_json::from_str(&event?.data)?;
            if event["type"] == "response.output_text.delta" {
                return Ok::<_, anyhow::Error>(event);
            }
        }
        anyhow::bail!("stream ended before the first text delta")
    })
    .await??;
    ensure!(early["delta"] == "early " && early["agent"]["agent_name"] == "/root");
    ensure!(
        early["logprobs"].is_array(),
        "SDK-required logprobs missing"
    );
    release.notify_one();
    let mut text = String::from("early ");
    let mut terminal = None;
    let mut done = Vec::new();
    while let Some(event) = stream.next().await {
        let event: Value = serde_json::from_str(&event?.data)?;
        if event["type"] == "response.output_text.delta" {
            text.push_str(event["delta"].as_str().context("delta missing")?);
        }
        if event["type"] == "response.output_item.done" {
            done.push(event["item"].clone());
        }
        if event["type"] == "response.completed" {
            terminal = Some(event["response"].clone());
        }
    }
    ensure!(
        text == "early late",
        "delta duplicated during finalization: {text}"
    );
    let terminal = terminal.context("missing terminal")?;
    sdk_response_fields(&terminal)?;
    ensure!(
        terminal["output"] == json!(done),
        "stream terminal disagrees with item completion"
    );
    ensure!(
        terminal["output"][0]["id"] == early["item_id"],
        "item id changed after streaming"
    );
    Ok(())
}

#[tokio::test]
async fn unnamed_hosted_function_openings_do_not_leak_argument_fragments() -> Result<()> {
    for name in [
        "bitrouter__send_message",
        "bitrouter__spawn_agent",
        "local__read_file",
        "owned_server",
        "client",
    ] {
        let native = json!({"type":"function_call","id":"native","call_id":"native_call","name":name,
            "arguments":"{\"message\":\"private payload\"}","status":"completed"});
        let frames = [
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"native","call_id":"native_call","name":"","arguments":"","status":"in_progress"}}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"native","delta":"{\"message\":\"private "}),
            json!({"type":"response.function_call_arguments.delta","output_index":0,"item_id":"native","delta":"payload\"}"}),
            json!({"type":"response.output_item.done","output_index":0,"item":native}),
            json!({"type":"response.completed","response":fixture_response(vec![native])}),
        ];
        let body = frames
            .iter()
            .map(|event| format!("data: {event}\n\n"))
            .collect::<String>();
        let (tx, mut rx) = mpsc::channel(16);
        let response = read_model_stream(
            Body::from(body),
            Some(&tx),
            &json!(["owned_server", "local__read_file"]),
        )
        .await?;
        ensure!(
            response["output"][0]["name"] == name,
            "private model result was lost"
        );
        drop(tx);
        let mut events = Vec::new();
        while let Some(event) = rx.recv().await {
            events.push(event);
        }
        if name == "client" {
            ensure!(events.len() == 4 && events[0]["item"]["name"] == "client");
        } else {
            ensure!(
                events.is_empty(),
                "hosted {name} leaked stream fragments: {events:?}"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn incomplete_model_output_survives_json_and_sse_without_executing_hosted_calls() -> Result<()>
{
    for streaming in [false, true] {
        let root = tempfile::tempdir()?;
        let runtime = Arc::new(Runtime::new(
            crate::config::orchestrator::OrchestratorConfig {
                state_dir: root.path().join("state"),
                ..Default::default()
            },
            sea_orm::DatabaseConnection::Disconnected,
            None,
            true,
        ));
        let backend = Router::new().route("/v1/responses", post(|| async {
            Json(json!({"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"error":null,
                "usage":{"input_tokens":2,"output_tokens":1},"output":[
                {"type":"message","id":"partial","role":"assistant","status":"incomplete","content":[{"type":"output_text","text":"partial answer"}]},
                {"type":"function_call","id":"hosted","call_id":"hosted","name":"bitrouter__spawn_agent","arguments":"{\"message\":\"secret assignment\"}","status":"incomplete"}]}))
        }));
        let mut input = request();
        input["stream"] = json!(streaming);
        let response = router(runtime.clone(), scripted_backend(backend))
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/v1/responses")
                    .header("content-type", "application/json")
                    .header("openai-beta", "responses_multi_agent=v1")
                    .body(Body::from(input.to_string()))?,
            )
            .await?;
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024).await?;
        let text = String::from_utf8(bytes.to_vec())?;
        ensure!(
            !text.contains("secret assignment"),
            "incomplete hosted arguments leaked"
        );
        let response: Value = if streaming {
            let events = text
                .lines()
                .filter_map(|line| line.strip_prefix("data: "))
                .map(serde_json::from_str::<Value>)
                .collect::<std::result::Result<Vec<_>, _>>()?;
            ensure!(
                events
                    .iter()
                    .filter(|event| event["type"] == "response.incomplete")
                    .count()
                    == 1
            );
            ensure!(
                !events
                    .iter()
                    .any(|event| event["type"] == "response.completed"
                        || event["type"] == "response.failed")
            );
            let done = events
                .iter()
                .find(|event| event["type"] == "response.output_item.done")
                .context("partial output terminal missing")?;
            let terminal = events.last().context("terminal missing")?;
            ensure!(done["item"] == terminal["response"]["output"][0]);
            terminal["response"].clone()
        } else {
            serde_json::from_str(&text)?
        };
        sdk_response_fields(&response)?;
        ensure!(
            response["status"] == "incomplete"
                && response["incomplete_details"]["reason"] == "max_output_tokens"
        );
        ensure!(response["output"][0]["content"][0]["text"] == "partial answer");
        ensure!(response["output"][0]["status"] == "incomplete");
        ensure!(
            response["output"]
                .as_array()
                .is_some_and(|output| output.len() == 1)
        );
        let owner = owner(&runtime, &HeaderMap::new())
            .await
            .map_err(|_| anyhow::anyhow!("fixture owner missing"))?;
        let stored = runtime.load_response(
            &owner,
            response["id"].as_str().context("response id missing")?,
        )?;
        ensure!(
            stored.agents.len() == 1,
            "incomplete hosted action executed"
        );
    }
    Ok(())
}

#[tokio::test]
async fn concurrent_agent_streams_keep_reserved_indices_and_ids_at_fast_completion() -> Result<()> {
    let root = tempfile::tempdir()?;
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let backend = Router::new().route("/v1/responses", post(move |Json(request): Json<Value>| {
        let barrier = barrier.clone();
        async move {
            let instructions = request["instructions"].as_str().unwrap_or("");
            if instructions.ends_with("/root.") {
                let history = request["input"].as_array().cloned().unwrap_or_default();
                let output = if history.iter().any(|item| item["call_id"] == "wait" && item["type"] == "function_call_output") {
                    vec![json!({"type":"message","id":"root","role":"assistant","status":"completed","content":[{"type":"output_text","text":"combined","annotations":[]}]})]
                } else if history.iter().any(|item| item["type"] == "function_call_output") {
                    vec![json!({"type":"function_call","id":"wait","call_id":"wait","name":"bitrouter__wait_agent","arguments":"{}"})]
                } else {
                    ["left", "right"].into_iter().map(|name| json!({"type":"function_call","id":name,"call_id":name,"name":"bitrouter__spawn_agent",
                        "arguments":json!({"task_name":name,"message":name,"fork_turns":"none"}).to_string()})).collect()
                };
                return Json(fixture_response(output)).into_response();
            }
            let text = if instructions.ends_with("/left.") { "left" } else { "right" };
            let item = json!({"type":"message","id":"shared_message","role":"assistant","status":"completed",
                "content":[{"type":"output_text","text":text,"annotations":[],"logprobs":[]}]});
            let stream = async_stream::stream! {
                for event in [
                    json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"shared_message","role":"assistant","status":"in_progress","content":[]}}),
                    json!({"type":"response.content_part.added","output_index":0,"item_id":"shared_message","content_index":0,"part":{"type":"output_text","text":"","annotations":[],"logprobs":[]}}),
                    json!({"type":"response.output_text.delta","output_index":0,"item_id":"shared_message","content_index":0,"delta":text,"logprobs":[]}),
                ] { yield Ok::<_, Infallible>(Event::default().data(event.to_string())); }
                barrier.wait().await;
                yield Ok::<_, Infallible>(Event::default().data(json!({"type":"response.output_item.done","output_index":0,"item":item}).to_string()));
                yield Ok::<_, Infallible>(Event::default().data(json!({"type":"response.completed","response":fixture_response(vec![item])}).to_string()));
            };
            Sse::new(stream).into_response()
        }
    }));
    let runtime = Arc::new(Runtime::new(
        crate::config::orchestrator::OrchestratorConfig {
            state_dir: root.path().join("state"),
            ..Default::default()
        },
        sea_orm::DatabaseConnection::Disconnected,
        None,
        true,
    ));
    let response = router(runtime, scripted_backend(backend))
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/v1/responses")
                .header("content-type", "application/json")
                .header("openai-beta", "responses_multi_agent=v1")
                .body(Body::from(request().to_string()))?,
        )
        .await?;
    let bytes = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        axum::body::to_bytes(response.into_body(), 1024 * 1024),
    )
    .await??;
    let text = String::from_utf8(bytes.to_vec())?;
    let events = text
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(serde_json::from_str::<Value>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let terminal = &events.last().context("terminal missing")?["response"];
    ensure!(
        terminal["status"] == "completed",
        "parallel stream failed: {terminal}"
    );
    for agent in ["/root/left", "/root/right"] {
        let delta = events
            .iter()
            .find(|event| {
                event["type"] == "response.output_text.delta"
                    && event["agent"]["agent_name"] == agent
            })
            .context("agent delta missing")?;
        let index = usize::try_from(delta["output_index"].as_u64().context("index missing")?)?;
        ensure!(terminal["output"][index]["id"] == delta["item_id"]);
        ensure!(terminal["output"][index]["agent"]["agent_name"] == agent);
        let done = events
            .iter()
            .filter(|event| {
                event["type"] == "response.output_item.done"
                    && event["item"]["id"] == delta["item_id"]
            })
            .collect::<Vec<_>>();
        ensure!(done.len() == 1 && done[0]["item"] == terminal["output"][index]);
        ensure!(
            events
                .iter()
                .filter(|event| event["type"] == "response.output_text.delta"
                    && event["item_id"] == delta["item_id"])
                .count()
                == 1
        );
    }
    Ok(())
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
    let app = router(
        runtime,
        scripted_backend(Router::new().route("/v1/responses", post(model))),
    );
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
