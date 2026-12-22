//! Native compaction is exercised through the shipped server and Rust SDK.
use super::*;

#[path = "anthropic/failures.rs"]
mod failures;

fn history() -> Vec<Value> {
    let mut history = long_context();
    history[0]["content"] = json!(
        "Source fact A-117 is confirmed. Completed preparation has no remaining action. "
            .repeat(1100)
    );
    history
}

fn usage(compaction: bool) -> Value {
    let iteration = if compaction {
        json!({"type":"compaction","input_tokens":100,"output_tokens":11,"cache_read_input_tokens":3,"cache_creation_input_tokens":2})
    } else {
        json!({"type":"message","input_tokens":20,"output_tokens":4,"cache_read_input_tokens":2,"cache_creation_input_tokens":1})
    };
    let mut usage = iteration.clone();
    usage.as_object_mut().map(|object| object.remove("type"));
    if compaction {
        usage = json!({"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0});
    }
    if compaction {
        usage["iterations"] = json!([iteration]);
    }
    usage
}

fn streamed(body: Value) -> ResponseTemplate {
    let mut text = String::new();
    let mut start = body.clone();
    start["content"] = json!([]);
    start["stop_reason"] = Value::Null;
    start["usage"] = json!({"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0});
    let mut events = vec![json!({"type":"message_start","message":start})];
    for (index, block) in body["content"].as_array().into_iter().flatten().enumerate() {
        let is_compaction = block["type"] == "compaction";
        let mut opened = block.clone();
        opened[if is_compaction { "content" } else { "text" }] = json!("");
        if is_compaction {
            opened["encrypted_content"] = Value::Null;
        }
        events.push(json!({"type":"content_block_start","index":index,"content_block":opened}));
        let delta = if is_compaction {
            json!({"type":"compaction_delta","content":block["content"],"encrypted_content":block["encrypted_content"]})
        } else {
            json!({"type":"text_delta","text":block["text"]})
        };
        events.push(json!({"type":"content_block_delta","index":index,"delta":delta}));
        events.push(json!({"type":"content_block_stop","index":index}));
    }
    events.push(json!({"type":"message_delta","delta":{"stop_reason":body["stop_reason"]},"usage":body["usage"]}));
    events.push(json!({"type":"message_stop"}));
    for event in events {
        text.push_str(&format!(
            "event: {}\ndata: {event}\n\n",
            event["type"].as_str().unwrap_or("message")
        ));
    }
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(text)
}

fn reply(request: &wiremock::Request) -> ResponseTemplate {
    let Ok(body) = request.body_json::<Value>() else {
        return ResponseTemplate::new(400);
    };
    let headers_ok = request
        .headers
        .get("anthropic-version")
        .is_some_and(|value| value == "2026-10-21")
        && request.headers.get("anthropic-beta").is_some_and(|value| {
            value
                .to_str()
                .is_ok_and(|value| value.contains("compact-2026-09-04"))
        });
    if !headers_ok
        || body["thinking"]["type"] != "disabled"
        || body.get("output_config").is_some_and(Value::is_null)
    {
        return ResponseTemplate::new(400)
            .set_body_json(json!({"error":{"message":"native profile was not bound"}}));
    }
    let native = body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
        .filter(|block| block["type"] == "compaction")
        .collect::<Vec<_>>();
    if native
        .iter()
        .any(|block| block["encrypted_content"] != "fixture-opaque-context")
    {
        return ResponseTemplate::new(400)
            .set_body_json(json!({"error":{"message":"native opaque metadata changed"}}));
    }
    let signed = native
        .into_iter()
        .find(|block| block.get("signature").is_some());
    if signed.is_some_and(|block| {
        block["signature"] != "fixture-native-signature"
            || block["encrypted_content"] != "fixture-opaque-context"
            || block["content"] != "Confirmed A-117. Continue the remaining task."
    }) || signed.is_some() && body.get("context_management").is_some()
    {
        return ResponseTemplate::new(400).set_body_json(
            json!({"error":{"message":"signed memory changed or threshold enabled on it"}}),
        );
    }
    let on_demand = body["compaction"]["type"] == "summarize";
    let edit = &body["context_management"]["edits"][0];
    let threshold = edit["type"] == "compact_20260112"
        && edit["trigger"]["value"].as_u64().is_some_and(|trigger| {
            serde_json::to_vec(&body["messages"]).is_ok_and(|bytes| bytes.len() as u64 >= trigger)
        });
    if threshold && edit["pause_after_compaction"] != true {
        return ResponseTemplate::new(400)
            .set_body_json(json!({"error":{"message":"threshold did not pause"}}));
    }
    let mut block = if on_demand || threshold {
        json!({"type":"compaction","content":"Confirmed A-117. Continue the remaining task.","encrypted_content":"fixture-opaque-context"})
    } else {
        json!({"type":"text","text":"continued A-117"})
    };
    if on_demand {
        block["signature"] = json!("fixture-native-signature");
    }
    let body_out = json!({"id":"msg-native-fixture","type":"message","role":"assistant","model":"native-model",
        "content":[block],"stop_reason":if on_demand || threshold { "compaction" } else { "end_turn" },
        "usage":usage(on_demand || threshold)});
    if body["stream"] == true {
        streamed(body_out)
    } else {
        ResponseTemplate::new(200).set_body_json(body_out)
    }
}

async fn upstream() -> MockServer {
    let server = MockServer::builder()
        .body_print_limit(wiremock::BodyPrintLimit::Limited(256))
        .start()
        .await;
    Mock::given(method("POST"))
        .and(path("/messages/count_tokens"))
        .respond_with(|request: &wiremock::Request| {
            if request
                .body_json::<Value>()
                .is_ok_and(|body| body.get("output_config").is_some_and(Value::is_null))
            {
                return ResponseTemplate::new(400).set_body_json(
                    json!({"error":{"message":"output_config must be omitted or an object"}}),
                );
            }
            // Synthetic provider estimate. The production profile labels this
            // evidence estimated, even though this fixture is deterministic.
            let count = request
                .body_json::<Value>()
                .ok()
                .and_then(|body| serde_json::to_vec(&body["messages"]).ok())
                .map_or(0, |bytes| bytes.len() as u64);
            ResponseTemplate::new(200).set_body_json(json!({"input_tokens":count}))
        })
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/messages"))
        .respond_with(reply)
        .mount(&server)
        .await;
    server
}

fn config(root: &Path, upstream: &MockServer, backend: &str) -> Result<PathBuf> {
    let path = root.join("template.yaml");
    std::fs::write(
        &path,
        format!(
            "inherit_defaults: false\nregistry: {{enabled: false}}\nserver: {{listen: 'LISTEN_ADDRESS', skip_auth: true}}\ndatabase: {{url: 'sqlite://service.db?mode=rwc'}}\norchestrator:\n  state_dir: state\nproviders:\n  native:\n    api_base: '{}'\n    api_key: fixture-key\n    api_protocol:\n      - '*': messages\n    models:\n      - id: native-model\n        token_limits: {{context_window: 1000000, max_output_tokens: 2048}}\n        input_token_counting: messages\n        compaction_backend: {backend}\n",
            upstream.uri()
        ),
    )?;
    Ok(path)
}

#[tokio::test]
async fn both_native_backends_cover_responses_modes_replay_streaming_and_restart() -> Result<()> {
    for backend in ["anthropic_on_demand", "anthropic_threshold"] {
        let upstream = upstream().await;
        let root = tempfile::tempdir()?;
        let configuration = config(root.path(), &upstream, backend)?;
        let mut service = Server::start(root.path(), &configuration).await?;
        for streaming in [false, true] {
            let request = json!({"model":"native-model","input":history(),"stream":streaming,
                "reasoning":{"effort":"none"},"context_management":[{"type":"compaction","compact_threshold":50000}]});
            let response = if streaming {
                create_stream(&service, request).await?
            } else {
                create_json(&service, request).await?
            };
            ensure!(
                response["status"] == "completed",
                "native automatic failed: {response}"
            );
            ensure!(
                response["output"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| item["type"] == "compaction"))
            );
            ensure!(
                response["usage"]["input_tokens"] == 128
                    && response["usage"]["output_tokens"] == 15,
                "native iterations were lost or double counted: {response}"
            );
            let replay = response["output"]
                .as_array()
                .context("missing native replay")?
                .clone();
            let mut input = replay;
            input.push(json!({"role":"user","content":"continue A-117"}));
            let replayed = create_json(
                &service,
                json!({"model":"native-model","input":input,"reasoning":{"effort":"none"}}),
            )
            .await?;
            ensure!(
                replayed["status"] == "completed",
                "native replay failed: {replayed}"
            );
        }
        let forced = create_json(&service, json!({"model":"native-model","store":true,
            "input":([history(),vec![json!({"type":"compaction_trigger"})]].concat()),"reasoning":{"effort":"none"}})).await?;
        ensure!(
            forced["status"] == "completed"
                && forced["output"]
                    .as_array()
                    .is_some_and(|items| items.len() == 1 && items[0]["type"] == "compaction"),
            "native trigger failed: {forced}"
        );
        ensure!(forced["usage"]["total_tokens"] == 116);
        let source = root.path().join("state").join(format!(
            "{}.json",
            forced["id"].as_str().context("missing source id")?
        ));
        let source_bytes = std::fs::read(&source)?;
        let state: Value = serde_json::from_slice(&source_bytes)?;
        ensure!(state["format"] == "bitrouter-orchestrator/3");
        service.stop().await?;
        service = Server::start(root.path(), &configuration).await?;
        let continued = create_json(&service,json!({"model":"native-model","previous_response_id":forced["id"],"input":"continue A-117"})).await?;
        ensure!(
            continued["status"] == "completed",
            "native restart failed: {continued}"
        );
        let client = GatewayClient::new(&service.endpoint, None)?;
        let compact: ResponsesCompactRequest = serde_json::from_value(
            json!({"model":"native-model","previous_response_id":forced["id"],"input":history(),"reasoning":{"effort":"none"}}),
        )?;
        let window = client.compact_responses(&compact).await?;
        ensure!(window.usage.total_tokens == 116 && window.output.len() > 1);
        let mut input = window.output;
        input.push(json!({"role":"user","content":"continue A-117"}));
        let continued =
            create_json(&service, json!({"model":"native-model","input":input})).await?;
        ensure!(
            continued["status"] == "completed",
            "native standalone replay failed: {continued}"
        );
        ensure!(
            std::fs::read(source)? == source_bytes,
            "source snapshot changed"
        );
        service.stop().await?;
    }
    Ok(())
}

#[tokio::test]
async fn low_threshold_uses_on_demand_and_signed_memory_does_not_enable_native_threshold()
-> Result<()> {
    let upstream = upstream().await;
    let root = tempfile::tempdir()?;
    let config = config(root.path(), &upstream, "anthropic_threshold")?;
    let service = Server::start(root.path(), &config).await?;
    let response = create_json(
        &service,
        json!({"model":"native-model","input":history(),
        "context_management":[{"type":"compaction","compact_threshold":5000}]}),
    )
    .await?;
    ensure!(
        response["status"] == "completed",
        "low threshold failed: {response}"
    );
    let requests = upstream
        .received_requests()
        .await
        .context("missing native requests")?;
    ensure!(
        requests
            .iter()
            .filter(|request| request.url.path() == "/messages")
            .filter_map(|request| request.body_json::<Value>().ok())
            .any(|body| body["compaction"]["type"] == "summarize")
    );
    let mut input = response["output"]
        .as_array()
        .context("missing replay")?
        .clone();
    input.extend(history());
    let continued = create_json(
        &service,
        json!({"model":"native-model","input":input,
        "context_management":[{"type":"compaction","compact_threshold":50000}]}),
    )
    .await?;
    ensure!(
        continued["status"] == "completed",
        "signed memory switched to threshold: {continued}"
    );
    service.stop().await?;
    Ok(())
}
