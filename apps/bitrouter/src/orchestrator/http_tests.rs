//! Real HTTP/SSE lifecycle behavior against a deterministic model transport.
use super::*;
use axum::routing::post;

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
    router(runtime, Router::new().route("/v1/responses", post(model)))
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
    let response = router(runtime, backend)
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
async fn disconnected_upstream_closes_partial_text_before_failed_terminal() -> Result<()> {
    let root = tempfile::tempdir()?;
    let backend = Router::new().route("/v1/responses", post(|| async {
        let events = [
            json!({"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"partial","role":"assistant","status":"in_progress","content":[]}}),
            json!({"type":"response.content_part.added","output_index":0,"item_id":"partial","content_index":0,"part":{"type":"output_text","text":"","annotations":[],"logprobs":[]}}),
            json!({"type":"response.output_text.delta","output_index":0,"item_id":"partial","content_index":0,"delta":"retained text"}),
        ];
        Sse::new(stream::iter(events.into_iter().map(|event| Ok::<_, Infallible>(Event::default().data(event.to_string())))))
    }));
    let service = Arc::new(Runtime::new(
        crate::config::orchestrator::OrchestratorConfig {
            state_dir: root.path().join("state"),
            ..Default::default()
        },
        sea_orm::DatabaseConnection::Disconnected,
        None,
        true,
    ));
    let response = post_native_history(&router(service, backend), &request(), true).await?;
    ensure!(response.status() == StatusCode::OK);
    let bytes = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        axum::body::to_bytes(response.into_body(), 1024 * 1024),
    )
    .await??;
    let events = std::str::from_utf8(&bytes)?
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(serde_json::from_str::<Value>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let terminal = events.last().context("missing failure terminal")?;
    ensure!(terminal["type"] == "response.failed" && terminal["response"]["usage"].is_null());
    let item = &terminal["response"]["output"][0];
    ensure!(item["content"][0]["text"] == "retained text" && item["status"] == "incomplete");
    for (kind, field, expected) in [
        ("response.output_text.done", "text", json!("retained text")),
        (
            "response.content_part.done",
            "part",
            item["content"][0].clone(),
        ),
        ("response.output_item.done", "item", item.clone()),
    ] {
        let done = events
            .iter()
            .filter(|event| event["type"] == kind)
            .collect::<Vec<_>>();
        ensure!(
            done.len() == 1 && done[0][field] == expected,
            "partial lifecycle did not close consistently: {kind}"
        );
    }
    ensure!(
        events
            .iter()
            .filter(|event| event["type"] == "response.output_text.delta")
            .count()
            == 1,
        "partial text delta was repeated during failure"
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
        let response = router(runtime.clone(), backend)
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
    let response = router(runtime, backend)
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
async fn stored_and_public_continuations_require_multi_agent_beta() -> Result<()> {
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
            let mut replay = vec![json!({"role":"user","content":"hello"})];
            replay.extend(
                first["output"]
                    .as_array()
                    .context("missing public output")?
                    .clone(),
            );
            replay.push(output);
            continuation["input"] = json!(replay);
            continuation["tools"] = input["tools"].clone();
            continuation["multi_agent"] = input["multi_agent"].clone();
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

async fn post_native_history(app: &Router, body: &Value, beta: bool) -> Result<Response> {
    let mut request = Request::builder()
        .method(Method::POST)
        .uri("/v1/responses")
        .header("content-type", "application/json");
    if beta {
        request = request.header("openai-beta", "responses_multi_agent=v1");
    }
    Ok(app
        .clone()
        .oneshot(request.body(Body::from(body.to_string()))?)
        .await?)
}

#[tokio::test]
async fn native_history_admission_returns_structured_errors_before_dispatch() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let root = tempfile::tempdir()?;
    let calls = Arc::new(AtomicUsize::new(0));
    let dispatched = calls.clone();
    let backend = Router::new().route(
        "/v1/responses",
        post(move || {
            let dispatched = dispatched.clone();
            async move {
                dispatched.fetch_add(1, Ordering::SeqCst);
                Json(fixture_response(Vec::new()))
            }
        }),
    );
    let service = Arc::new(Runtime::new(
        crate::config::orchestrator::OrchestratorConfig {
            state_dir: root.path().join("state"),
            ..Default::default()
        },
        sea_orm::DatabaseConnection::Disconnected,
        None,
        true,
    ));
    let app = router(service, backend);
    let legacy = json!({"model":"fixture/model","input":[{"type":"agent_message","id":"legacy","author":"/root","recipient":"/root","content":[{"type":"encrypted_content","encrypted_content":"enc_br_legacy"}]}]});
    let history = json!({"model":"fixture/model","input":[
        {"role":"user","content":"read once"},
        {"type":"function_call","id":"fc_read","call_id":"read","name":"read","arguments":"{}","status":"completed","agent":{"agent_name":"/root"}},
        {"type":"function_call_output","call_id":"read","output":"done"}
    ]});
    for (mut body, beta, enabled, code) in [
        (legacy, false, false, "legacy_checkpoint_unsupported"),
        (history.clone(), false, false, "invalid_history"),
        (history.clone(), true, false, "invalid_history"),
        (history, false, true, "invalid_history"),
        (
            json!({"model":"fixture/model","input":[{"type":"function_call_output","call_id":"orphan","output":"done"}]}),
            true,
            true,
            "invalid_history",
        ),
        (
            json!({"model":"fixture/model","input":[
            {"role":"user","content":"read"},
            {"type":"function_call","id":"fc_orphan","call_id":"orphan","name":"read","arguments":"{}"},
            {"type":"function_call_output","call_id":"orphan","output":"done"}]}),
            true,
            true,
            "invalid_history",
        ),
    ] {
        if enabled {
            body["multi_agent"] = json!({"enabled":true});
        }
        let response = post_native_history(&app, &body, beta).await?;
        ensure!(response.status() == StatusCode::BAD_REQUEST);
        let error: Value = serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 1024 * 1024).await?,
        )?;
        ensure!(
            error["error"]["type"] == "invalid_request_error" && error["error"]["code"] == code,
            "history admission returned the wrong structured error: {error}"
        );
        ensure!(error["error"]["param"].is_null());
    }
    ensure!(
        calls.load(Ordering::SeqCst) == 0,
        "rejected history reached the model"
    );
    ensure!(
        !root.path().join("state").exists(),
        "rejected history created state"
    );
    let ordinary = json!({"model":"fixture/model","input":"enc_br_ is an old prefix"});
    ensure!(post_native_history(&app, &ordinary, false).await?.status() == StatusCode::OK);
    ensure!(
        calls.load(Ordering::SeqCst) == 1,
        "ordinary text was mistaken for a checkpoint"
    );
    let ordinary_result = json!({"model":"fixture/model","input":[{"type":"function_call_output","call_id":"ordinary","output":"done"}]});
    ensure!(
        post_native_history(&app, &ordinary_result, false)
            .await?
            .status()
            == StatusCode::OK
    );
    ensure!(
        calls.load(Ordering::SeqCst) == 2,
        "ordinary inference was restricted by Multi-agent history admission"
    );
    Ok(())
}

#[tokio::test]
async fn named_native_history_requires_team_and_resumes_the_member_model() -> Result<()> {
    use crate::config::orchestrator::{AgentConfig, OrchestratorConfig, TeamConfig};
    use std::collections::BTreeMap;

    for streaming in [false, true] {
        let root = tempfile::tempdir()?;
        let calls = Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let captured = calls.clone();
        let backend = Router::new().route("/v1/responses", post(move |Json(body): Json<Value>| {
            let captured = captured.clone();
            async move {
                if let Ok(mut calls) = captured.lock() { calls.push(body.clone()); }
                let history = body["input"].as_array().cloned().unwrap_or_default();
                let settled = |name: &str| history.iter().any(|call| call["name"] == name
                    && history.iter().any(|item| item["type"] == "function_call_output" && item["call_id"] == call["call_id"]));
                let function = |name: &str, id: &str, args: Value| json!({"type":"function_call","id":format!("fc_{id}"),
                    "call_id":id,"name":name,"arguments":args.to_string(),"status":"completed"});
                let message = |text: &str| json!({"type":"message","id":format!("msg_{text}"),"role":"assistant","status":"completed",
                    "content":[{"type":"output_text","text":text,"annotations":[],"logprobs":[]}]});
                let child = body["instructions"].as_str().is_some_and(|value| value.ends_with("/root/reviewer."));
                let output = if child {
                    if settled("read") { vec![message("reviewed")] } else { vec![function("read", "A", json!({}))] }
                } else if settled("bitrouter__wait_agent") { vec![message("done")] }
                else if settled("bitrouter__spawn_agent") { vec![function("bitrouter__wait_agent", "wait", json!({}))] }
                else { vec![function("bitrouter__spawn_agent", "spawn", json!({"agent":"reviewer","task_name":"reviewer","message":"review","fork_turns":"none"}))] };
                Json(fixture_response(output))
            }
        }));
        let service = Arc::new(Runtime::new(
            OrchestratorConfig {
                state_dir: root.path().join("state"),
                max_concurrent_models: 1,
                agents: BTreeMap::from([
                    (
                        "lead".into(),
                        AgentConfig {
                            harness: "native".into(),
                            model: None,
                        },
                    ),
                    (
                        "reviewer".into(),
                        AgentConfig {
                            harness: "native".into(),
                            model: Some("provider/review".into()),
                        },
                    ),
                ]),
                teams: BTreeMap::from([(
                    "engineering".into(),
                    TeamConfig {
                        root: "lead".into(),
                        members: vec!["reviewer".into()],
                        local: true,
                        api_key_ids: Vec::new(),
                    },
                )]),
                ..Default::default()
            },
            sea_orm::DatabaseConnection::Disconnected,
            None,
            true,
        ));
        let app = router(service, backend);
        let mut body = json!({"model":"provider/root","input":"review","store":false,"stream":streaming,
            "multi_agent":{"enabled":true},"bitrouter":{"team":"engineering"},
            "tools":[{"type":"function","name":"read","parameters":{"type":"object"}}]});
        let first =
            native_terminal(post_native_history(&app, &body, true).await?, streaming).await?;
        ensure!(
            first["status"] == "completed",
            "initial team request failed: {first}"
        );
        let mut history = vec![json!({"role":"user","content":"review"})];
        let output = first["output"].as_array().context("missing team output")?;
        let call = output
            .iter()
            .find(|item| item["type"] == "function_call" && item["name"] == "read")
            .context("missing reviewer call")?;
        history.extend(output.clone());
        history.push(json!({"type":"function_call_output","call_id":call["call_id"],"output":"review result"}));
        body["input"] = json!(history);
        body.as_object_mut()
            .context("invalid request")?
            .remove("bitrouter");
        let rejected = post_native_history(&app, &body, true).await?;
        ensure!(rejected.status() == StatusCode::BAD_REQUEST);
        let error: Value = serde_json::from_slice(
            &axum::body::to_bytes(rejected.into_body(), 1024 * 1024).await?,
        )?;
        ensure!(
            error["error"]["code"] == "invalid_history",
            "missing team returned the wrong error: {error}"
        );
        ensure!(
            calls
                .lock()
                .map_err(|_| anyhow::anyhow!("model log unavailable"))?
                .len()
                == 3,
            "missing team reached a model"
        );
        body["bitrouter"] = json!({"team":"engineering"});
        let resumed =
            native_terminal(post_native_history(&app, &body, true).await?, streaming).await?;
        ensure!(
            resumed["status"] == "completed",
            "named-team continuation failed: {resumed}"
        );
        let calls = calls
            .lock()
            .map_err(|_| anyhow::anyhow!("model log unavailable"))?;
        ensure!(
            calls.len() == 5
                && calls[3]["model"] == "provider/review"
                && calls[4]["model"] == "provider/root",
            "named-team replay changed the member model or repeated work"
        );
    }
    Ok(())
}

#[tokio::test]
async fn stored_parent_cannot_switch_to_unstored_history_mode() -> Result<()> {
    let root = tempfile::tempdir()?;
    let app = application(root.path(), true);
    let mut body = request();
    body["store"] = json!(true);
    body["stream"] = json!(false);
    let response = post_native_history(&app, &body, true).await?;
    ensure!(response.status() == StatusCode::OK);
    let first: Value =
        serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 1024 * 1024).await?)?;
    let next = json!({"model":"fixture/model","store":false,"previous_response_id":first["id"],
        "multi_agent":{"enabled":true},"input":[{"type":"function_call_output","call_id":first["output"][0]["call_id"],"output":"echo result"}]});
    let response = post_native_history(&app, &next, true).await?;
    ensure!(response.status() == StatusCode::BAD_REQUEST);
    let error: Value =
        serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 1024 * 1024).await?)?;
    ensure!(
        error["error"]["code"] == "unsupported_value" && error["error"]["param"] == "store",
        "mode switch returned the wrong structured error: {error}"
    );
    let id = first["id"].as_str().context("missing response id")?;
    let response = app
        .oneshot(
            Request::builder()
                .uri(format!("/v1/responses/{id}"))
                .body(Body::empty())?,
        )
        .await?;
    ensure!(response.status() == StatusCode::OK);
    let preserved: Value =
        serde_json::from_slice(&axum::body::to_bytes(response.into_body(), 1024 * 1024).await?)?;
    ensure!(
        preserved == first,
        "rejected mode switch modified its stored parent"
    );
    Ok(())
}

async fn native_terminal(response: Response, streaming: bool) -> Result<Value> {
    ensure!(
        response.status() == StatusCode::OK,
        "native response rejected: {}",
        response.status()
    );
    if !streaming {
        return Ok(serde_json::from_slice(
            &axum::body::to_bytes(response.into_body(), 1024 * 1024).await?,
        )?);
    }
    let mut stream = response.into_body().into_data_stream().eventsource();
    let mut terminal = None;
    let mut items = Vec::new();
    while let Some(event) = stream.next().await {
        let event: Value = serde_json::from_str(&event?.data)?;
        if event["type"] == "response.output_item.done" {
            items.push(event["item"].clone());
        }
        if matches!(
            event["type"].as_str(),
            Some("response.completed" | "response.failed" | "response.incomplete")
        ) {
            ensure!(terminal.is_none(), "duplicate SSE terminal");
            terminal = Some(event["response"].clone());
        }
    }
    let terminal = terminal.context("SSE terminal missing")?;
    ensure!(
        terminal["output"] == json!(items),
        "SSE final items differ from authoritative output"
    );
    Ok(terminal)
}

#[tokio::test]
async fn native_three_turn_json_and_sse_share_public_history_waits_and_fresh_usage() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    for stored in [false, true] {
        for streaming in [false, true] {
            let root = tempfile::tempdir()?;
            let calls = Arc::new(AtomicUsize::new(0));
            let model_calls = calls.clone();
            let backend = Router::new().route("/v1/responses", post(move |Json(body): Json<Value>| {
                let calls = model_calls.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let history = body["input"].as_array().cloned().unwrap_or_default();
                    let settled = |name: &str| history.iter().any(|call| call["type"] == "function_call" && call["name"] == name
                        && history.iter().any(|result| result["type"] == "function_call_output" && result["call_id"] == call["call_id"]));
                    let function = |name: &str, id: &str, args: Value| json!({"type":"function_call","id":format!("fc_{id}"),"call_id":id,
                        "name":name,"arguments":args.to_string(),"status":"completed"});
                    let message = |text: &str| json!({"type":"message","id":format!("msg_{text}"),"role":"assistant","status":"completed",
                        "content":[{"type":"output_text","text":text,"annotations":[],"logprobs":[]}]});
                    let child = body["instructions"].as_str().is_some_and(|instructions| instructions.ends_with("/root/reviewer."));
                    let items = if child {
                        if settled("read_a") && settled("read_b") { vec![message("reviewed")] }
                        else { vec![function("read_a", "A", json!({})), function("read_b", "B", json!({}))] }
                    } else if settled("bitrouter__wait_agent") { vec![message("verified")] }
                    else if settled("bitrouter__spawn_agent") { vec![function("bitrouter__wait_agent", "wait", json!({}))] }
                    else { vec![function("bitrouter__spawn_agent", "spawn", json!({"task_name":"reviewer","message":"read both","fork_turns":"none"}))] };
                    Json(fixture_response(items))
                }
            }));
            let service = Arc::new(Runtime::new(
                crate::config::orchestrator::OrchestratorConfig {
                    state_dir: root.path().join("state"),
                    max_concurrent_models: 1,
                    ..Default::default()
                },
                sea_orm::DatabaseConnection::Disconnected,
                None,
                true,
            ));
            let app = router(service, backend);
            let mut history = vec![json!({"role":"user","content":"review both"})];
            let mut previous = None::<Value>;
            let mut public_calls = std::collections::BTreeMap::<String, Value>::new();
            for turn in 0..3 {
                let mut increment = Vec::new();
                if turn > 0 {
                    let tool = if turn == 1 { "read_b" } else { "read_a" };
                    let call_id = public_calls.get(tool).context("child function missing")?;
                    increment.push(json!({"type":"function_call_output","call_id":call_id,"output":format!("result-{tool}")}));
                    history.extend(increment.clone());
                }
                let mut body = json!({"model":"fixture/model","store":stored,"stream":streaming,
                    "multi_agent":{"enabled":true,"max_concurrent_subagents":1},
                    "tools":[{"type":"function","name":"read_a","parameters":{"type":"object"}},
                        {"type":"function","name":"read_b","parameters":{"type":"object"}}],
                    "input":if stored && turn > 0 { increment } else { history.clone() }});
                if stored && let Some(parent) = &previous {
                    body["previous_response_id"] = parent["id"].clone();
                }
                let terminal =
                    native_terminal(post_native_history(&app, &body, true).await?, streaming)
                        .await?;
                ensure!(
                    terminal["status"] == "completed",
                    "native continuation failed: {terminal}"
                );
                sdk_response_fields(&terminal)?;
                ensure!(
                    terminal["store"] == stored && !terminal.to_string().contains("enc_br_"),
                    "whole-run checkpoint leaked"
                );
                ensure!(
                    terminal["usage"]["input_tokens"] == [6, 0, 4][turn]
                        && terminal["usage"]["output_tokens"] == [3, 0, 2][turn],
                    "historical usage was counted in turn {turn}: {terminal}"
                );
                let output = terminal["output"]
                    .as_array()
                    .context("missing terminal output")?;
                if turn == 0 {
                    for item in output.iter().filter(|item| item["type"] == "function_call") {
                        ensure!(
                            item["agent"]["agent_name"] == "/root/reviewer",
                            "client function ownership changed"
                        );
                        public_calls.insert(
                            item["name"]
                                .as_str()
                                .context("missing tool name")?
                                .to_owned(),
                            item["call_id"].clone(),
                        );
                    }
                    ensure!(public_calls.len() == 2);
                    ensure!(
                        output.iter().any(|item| item["type"] == "multi_agent_call"
                            && item["action"] == "wait_agent")
                    );
                } else if turn == 1 {
                    ensure!(
                        output.is_empty(),
                        "partial tool result woke an agent or emitted a checkpoint"
                    );
                } else {
                    for (name, text) in [("/root/reviewer", "reviewed"), ("/root", "verified")] {
                        ensure!(
                            output
                                .iter()
                                .filter(|item| item["type"] == "message"
                                    && item["agent"]["agent_name"] == name
                                    && item["content"][0]["text"] == text)
                                .count()
                                == 1,
                            "agent output was lost or duplicated"
                        );
                    }
                    ensure!(
                        output
                            .iter()
                            .filter(|item| item["type"] == "multi_agent_call_output"
                                && item["action"] == "wait_agent")
                            .count()
                            == 1
                    );
                }
                let id = terminal["id"].as_str().context("missing response id")?;
                let fetched = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .uri(format!("/v1/responses/{id}"))
                            .body(Body::empty())?,
                    )
                    .await?;
                ensure!(
                    fetched.status()
                        == if stored {
                            StatusCode::OK
                        } else {
                            StatusCode::NOT_FOUND
                        },
                    "storage mode changed response visibility"
                );
                history.extend(output.clone());
                previous = Some(terminal);
            }
            ensure!(
                calls.load(Ordering::SeqCst) == 5,
                "public history repeated an old model turn"
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn completed_public_assistant_history_reaches_chat_on_third_json_and_sse_turn() -> Result<()>
{
    use bitrouter_ai::conversion::protocol::{InboundAdapter, OutboundAdapter};
    use std::sync::atomic::{AtomicUsize, Ordering};

    for stored in [false, true] {
        for streaming in [false, true] {
            let root = tempfile::tempdir()?;
            let calls = Arc::new(AtomicUsize::new(0));
            let dispatched = calls.clone();
            let backend = Router::new().route("/v1/responses", post(move |Json(body): Json<Value>| {
                let dispatched = dispatched.clone();
                async move {
                    // Exercise real cross-protocol admission before our deterministic model.
                    // Public scheduler phases used to make this fail on the third turn.
                    let converted = (|| -> Result<Value> {
                        let prompt = bitrouter_ai::conversion::protocol::responses::ResponsesAdapter.parse_request(body.clone())?;
                        Ok(bitrouter_ai::conversion::protocol::chat_completions::ChatCompletionsAdapter.render_request(&prompt)?)
                    })();
                    if let Err(error) = converted {
                        return failure(StatusCode::BAD_REQUEST, &error.to_string());
                    }
                    dispatched.fetch_add(1, Ordering::SeqCst);
                    model(Json(body)).await.into_response()
                }
            }));
            let app = router(
                Arc::new(Runtime::new(
                    crate::config::orchestrator::OrchestratorConfig {
                        state_dir: root.path().join("state"),
                        ..Default::default()
                    },
                    sea_orm::DatabaseConnection::Disconnected,
                    None,
                    true,
                )),
                backend,
            );
            let mut body = request();
            body["stream"] = json!(streaming);
            body["store"] = json!(stored);
            let first =
                native_terminal(post_native_history(&app, &body, true).await?, streaming).await?;
            ensure!(first["status"] == "completed");
            let result = json!({"type":"function_call_output","call_id":first["output"][0]["call_id"],"output":"echo result"});
            let mut history = vec![json!({"role":"user","content":"call echo"})];
            history.extend(
                first["output"]
                    .as_array()
                    .context("first output missing")?
                    .clone(),
            );
            history.push(result.clone());
            body["input"] = if stored {
                json!([result])
            } else {
                json!(history)
            };
            if stored {
                body["previous_response_id"] = first["id"].clone();
            }
            let second =
                native_terminal(post_native_history(&app, &body, true).await?, streaming).await?;
            ensure!(
                second["status"] == "completed" && second["output"][0]["phase"] == "final_answer",
                "missing public scheduler phase: {second}"
            );
            history.extend(
                second["output"]
                    .as_array()
                    .context("second output missing")?
                    .clone(),
            );
            history.push(json!({"role":"user","content":"repeat your summary"}));
            body["input"] = if stored {
                json!("repeat your summary")
            } else {
                json!(history)
            };
            if stored {
                body["previous_response_id"] = second["id"].clone();
            }
            let third =
                native_terminal(post_native_history(&app, &body, true).await?, streaming).await?;
            ensure!(
                third["status"] == "completed",
                "completed public history could not reach Chat: {third}"
            );
            ensure!(
                third["output"]
                    .as_array()
                    .is_some_and(|output| output.len() == 1)
                    && third["output"][0]["content"][0]["text"] == "echo confirmed"
                    && third["output"][0]["phase"] == "final_answer"
                    && third["output"][0]["agent"]["agent_name"] == "/root"
            );
            ensure!(third["usage"]["input_tokens"] == 2 && third["usage"]["output_tokens"] == 1);
            ensure!(
                calls.load(Ordering::SeqCst) == 3,
                "third prompt replayed an old model turn"
            );
        }
    }
    Ok(())
}
