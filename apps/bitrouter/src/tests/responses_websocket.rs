//! Responses WebSocket mode through a served application and a local provider.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures::{SinkExt, StreamExt};
use sea_orm::EntityTrait;
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, oneshot};
use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const PATIENCE: Duration = Duration::from_secs(20);

/// How the provider answers a WebSocket handshake.
#[derive(Clone, Copy, PartialEq)]
enum Handshake {
    Accept,
    Refuse,
    Unauthorized,
}

#[derive(Default)]
struct Log {
    /// Every generation request, with the connection that carried it.
    requests: Vec<(Option<usize>, Value)>,
    handshakes: Vec<HeaderMap>,
    responses: usize,
}

struct Provider {
    handshake: Handshake,
    log: Mutex<Log>,
    release: Notify,
}

impl Provider {
    fn log(&self) -> std::sync::MutexGuard<'_, Log> {
        self.log
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn requests(&self) -> Vec<(Option<usize>, Value)> {
        self.log().requests.clone()
    }

    fn record(&self, connection: Option<usize>, request: &Value) -> String {
        let mut log = self.log();
        log.requests.push((connection, request.clone()));
        log.responses += 1;
        format!("resp_{}", log.responses)
    }
}

/// The latest text the client sent decides the provider's behavior.
fn instruction(request: &Value) -> String {
    let item = request["input"]
        .as_array()
        .and_then(|items| items.last())
        .cloned()
        .unwrap_or_default();
    item["content"][0]["text"]
        .as_str()
        .or_else(|| item["content"].as_str())
        .or_else(|| item["output"].as_str())
        .unwrap_or_default()
        .to_owned()
}

fn output(id: &str, text: &str) -> Vec<Value> {
    let message = json!({"id": format!("msg_{id}"), "type": "message", "status": "completed",
        "role": "assistant", "content": [{"type": "output_text", "text": format!("answer to {text}"), "annotations": []}]});
    match text {
        "call a tool" => vec![json!({"id": format!("fc_{id}"), "type": "function_call",
            "status": "completed", "call_id": format!("call_{id}"), "name": "lookup", "arguments": "{\"q\": 1}"})],
        "think" => vec![
            json!({"id": format!("rs_{id}"), "type": "reasoning", "summary": [], "encrypted_content": format!("sealed {id}")}),
            message,
        ],
        "search the docs" => vec![
            json!({"id": format!("rs_{id}"), "type": "reasoning", "summary": [], "encrypted_content": format!("sealed {id}")}),
            json!({"id": format!("fc_{id}"), "type": "function_call", "status": "completed",
                "call_id": format!("call_{id}"), "name": "mcp__docs__search", "arguments": "{\"q\": 1}"}),
        ],
        "think privately" => vec![
            json!({"id": format!("rs_{id}"), "type": "reasoning", "summary": []}),
            message,
        ],
        _ => vec![message],
    }
}

fn response_events(id: &str, request: &Value) -> Vec<Value> {
    let output = if request["generate"] == false {
        Vec::new()
    } else {
        output(id, &instruction(request))
    };
    let mut events = vec![json!({"type": "response.created", "response": {
        "id": id, "object": "response", "status": "in_progress", "model": request["model"], "output": []}})];
    for (index, item) in output.iter().enumerate() {
        let mut opened = item.clone();
        opened["status"] = "in_progress".into();
        if item["type"] == "message" {
            opened["content"] = json!([]);
        }
        if item["type"] == "function_call" {
            opened["arguments"] = "".into();
        }
        events.push(
            json!({"type": "response.output_item.added", "output_index": index, "item": opened}),
        );
        if item["type"] == "message" {
            let text = &item["content"][0]["text"];
            events.push(
                json!({"type": "response.output_text.delta", "item_id": item["id"],
                "output_index": index, "content_index": 0, "delta": text}),
            );
        }
        if item["type"] == "function_call" {
            events.push(
                json!({"type": "response.function_call_arguments.delta", "item_id": item["id"],
                "output_index": index, "delta": item["arguments"]}),
            );
        }
        events.push(
            json!({"type": "response.output_item.done", "output_index": index, "item": item}),
        );
    }
    if instruction(request) == "rate limit later" {
        events.push(
            json!({"type": "error", "error": {"type": "tokens", "param": null,
            "code": "rate_limit_exceeded", "message": "Rate limit reached for org-private",
            "headers": {"retry-after": "1", "retry-after-ms": "67"}}}),
        );
        return events;
    }
    events.push(json!({"type": "response.completed", "response": {
        "id": id, "object": "response", "status": "completed", "model": request["model"], "output": output,
        "usage": {"input_tokens": 11, "output_tokens": 7, "total_tokens": 18}}}));
    events
}

async fn provider_http(
    State(provider): State<Arc<Provider>>,
    Json(request): Json<Value>,
) -> Response {
    let id = provider.record(None, &request);
    match instruction(&request).as_str() {
        "rate limit" => return (
            StatusCode::TOO_MANY_REQUESTS,
            [("retry-after", "7")],
            Json(json!({"error": {"type": "rate_limit_error", "code": "slow", "message": "slow"}})),
        )
            .into_response(),
        "wait" => provider.release.notified().await,
        _ => {}
    }
    let body: String = response_events(&id, &request)
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect();
    ([("content-type", "text/event-stream")], body).into_response()
}

async fn provider_chat(
    State(provider): State<Arc<Provider>>,
    Json(request): Json<Value>,
) -> Response {
    provider.record(None, &request);
    let body = [
        json!({"id": "c", "object": "chat.completion.chunk", "model": "m", "choices": [{"index": 0,
            "delta": {"role": "assistant", "reasoning_content": "pondering"}}]}),
        json!({"id": "c", "object": "chat.completion.chunk", "model": "m", "choices": [{"index": 0,
            "delta": {"content": "chat answer"}}]}),
        json!({"id": "c", "object": "chat.completion.chunk", "model": "m", "choices": [{"index": 0,
            "delta": {}, "finish_reason": "stop"}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}}),
    ]
    .iter()
    .map(|event| format!("data: {event}\n\n"))
    .collect::<String>()
        + "data: [DONE]\n\n";
    ([("content-type", "text/event-stream")], body).into_response()
}

/// An MCP server with one tool.
async fn mcp_server(Json(request): Json<Value>) -> Response {
    let result = match request["method"].as_str() {
        Some("initialize") => {
            json!({"protocolVersion": "2025-11-25", "capabilities": {"tools": {}},
            "serverInfo": {"name": "docs", "version": "1"}})
        }
        Some("tools/list") => {
            json!({"tools": [{"name": "search", "inputSchema": {"type": "object"}}]})
        }
        Some("tools/call") => json!({"content": [{"type": "text", "text": "found"}]}),
        _ if request.get("id").is_none() => return StatusCode::ACCEPTED.into_response(),
        _ => {
            return Json(json!({"jsonrpc": "2.0", "id": request["id"],
                "error": {"code": -32601, "message": "Method not found"}}))
            .into_response();
        }
    };
    Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result})).into_response()
}

async fn provider_upgrade(
    State(provider): State<Arc<Provider>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let connection = {
        let mut log = provider.log();
        log.handshakes.push(headers);
        log.handshakes.len()
    };
    match provider.handshake {
        Handshake::Refuse => return StatusCode::UPGRADE_REQUIRED.into_response(),
        Handshake::Unauthorized => return StatusCode::UNAUTHORIZED.into_response(),
        Handshake::Accept => {}
    }
    upgrade
        .max_message_size(64 * 1024 * 1024)
        .on_upgrade(move |socket| async move {
            let _ = provider_session(provider, connection, socket).await;
        })
}

async fn provider_session(
    provider: Arc<Provider>,
    connection: usize,
    mut socket: WebSocket,
) -> Result<()> {
    let mut latest: Option<String> = None;
    while let Some(message) = socket.recv().await {
        let Message::Text(text) = message? else {
            continue;
        };
        let request: Value = serde_json::from_str(&text)?;
        let id = provider.record(Some(connection), &request);
        let parent = request["previous_response_id"].as_str();
        let events = match instruction(&request).as_str() {
            _ if parent.is_some() && parent != latest.as_deref() => {
                latest = None;
                vec![
                    json!({"type": "error", "status": 400, "error": {"type": "invalid_request_error",
                    "code": "previous_response_not_found", "message": "gone", "param": "previous_response_id"}}),
                ]
            }
            "rate limit" => {
                latest = None;
                vec![
                    json!({"type": "error", "error": {"type": "tokens", "code": "rate_limit_exceeded",
                    "message": "slow", "headers": {"retry-after": "7"}}}),
                ]
            }
            "hang up" => return Ok(()),
            "forget" => {
                // Answer normally, but lose the connection-local cache.
                latest = Some("lost".into());
                response_events(&id, &request)
            }
            kind => {
                if kind == "wait" {
                    let closed = async {
                        while let Some(Ok(message)) = socket.recv().await {
                            if matches!(message, Message::Close(_)) {
                                break;
                            }
                        }
                    };
                    tokio::select! {
                        () = provider.release.notified() => {}
                        // A gateway that cancels closes the connection.
                        () = closed => {
                            provider.log().requests.push((Some(connection), json!("cancelled")));
                            return Ok(());
                        }
                    }
                }
                latest = Some(id.clone());
                response_events(&id, &request)
            }
        };
        for event in events {
            socket.send(Message::Text(event.to_string().into())).await?;
        }
    }
    Ok(())
}

struct Gateway {
    address: std::net::SocketAddr,
    #[cfg(feature = "server-tools")]
    upstream: std::net::SocketAddr,
    provider: Arc<Provider>,
    database: sea_orm::DatabaseConnection,
    _home: tempfile::TempDir,
    stop: Option<oneshot::Sender<()>>,
    served: tokio::task::JoinHandle<crate::gateway::error::Result<()>>,
}

impl Gateway {
    async fn start(handshake: Handshake, websocket: bool) -> Result<Self> {
        let provider = Arc::new(Provider {
            handshake,
            log: Mutex::default(),
            release: Notify::new(),
        });
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let upstream = listener.local_addr()?;
        let router = Router::new()
            .route("/responses", get(provider_upgrade).post(provider_http))
            .route("/chat/completions", axum::routing::post(provider_chat))
            .route("/mcp", axum::routing::post(mcp_server))
            .with_state(provider.clone());
        tokio::spawn(async move { axum::serve(listener, router).await });
        let mut config = crate::config::parse(&format!(
            r#"inherit_defaults: false
server:
  skip_auth: true
database:
  url: 'sqlite::memory:'
providers:
  native:
    api_base: http://{upstream}
    api_key: test-key
    api_protocol:
      - "*": responses
    models:
      - id: test-model
        compatibility: {{responses: {{websocket: {websocket}}}}}
  chat:
    api_base: http://{upstream}
    api_key: test-key
    models:
      - id: chat-model
"#
        ))?;
        if cfg!(feature = "server-tools") {
            config.server_tools.mcp_private_hosts = vec!["127.0.0.1".into()];
        }
        let home = tempfile::tempdir()?;
        let path = home.path().join("bitrouter.yaml");
        let assembled = crate::assemble::build_app_with_path(&config, Some(&path)).await?;
        let database = assembled.db.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let (stop, stopped) = oneshot::channel::<()>();
        let served = tokio::spawn(async move {
            assembled
                .app
                .serve_listener_with_router_wrapper_and_shutdown(listener, |router| router, async {
                    let _ = stopped.await;
                })
                .await
        });
        Ok(Self {
            address,
            #[cfg(feature = "server-tools")]
            upstream,
            provider,
            database,
            _home: home,
            stop: Some(stop),
            served,
        })
    }

    async fn connect(&self) -> Result<Client> {
        let request = format!("ws://{}/v1/responses", self.address).into_client_request()?;
        let (socket, _) = tokio_tungstenite::connect_async(request).await?;
        Ok(Client(socket))
    }

    async fn provider_requests(&self, count: usize) -> Result<()> {
        let received = async {
            while self.provider.requests().len() < count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        Ok(tokio::time::timeout(PATIENCE, received).await?)
    }

    fn shut_down(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }

    /// Drain the server and return how many executions were settled.
    async fn settled(mut self) -> Result<usize> {
        self.shut_down();
        tokio::time::timeout(PATIENCE, self.served).await???;
        Ok(crate::metering::entities::requests::Entity::find()
            .all(&self.database)
            .await?
            .len())
    }
}

struct Client(WebSocketStream<MaybeTlsStream<TcpStream>>);

impl Client {
    async fn send(&mut self, event: Value) -> Result<()> {
        let text = event.to_string();
        Ok(self.0.send(tungstenite::Message::Text(text.into())).await?)
    }

    async fn event(&mut self) -> Result<Option<Value>> {
        loop {
            return match tokio::time::timeout(PATIENCE, self.0.next()).await? {
                Some(Ok(tungstenite::Message::Text(text))) => {
                    Ok(Some(serde_json::from_str(&text)?))
                }
                Some(Ok(tungstenite::Message::Close(_))) | None => Ok(None),
                Some(Ok(_)) => continue,
                Some(Err(error)) => Err(error.into()),
            };
        }
    }

    /// The final event of the next turn to finish.
    async fn terminal(&mut self) -> Result<Value> {
        while let Some(event) = self.event().await? {
            if matches!(
                event["type"].as_str(),
                Some("error" | "response.completed" | "response.failed")
            ) {
                return Ok(event);
            }
        }
        bail!("connection closed before the turn finished")
    }

    async fn ask(&mut self, create: Value) -> Result<String> {
        self.send(create).await?;
        let event = self.terminal().await?;
        ensure!(event["type"] == "response.completed", "{event}");
        Ok(event["response"]["id"]
            .as_str()
            .context("response has no ID")?
            .to_owned())
    }
}

fn create(model: &str, parent: Option<&str>, text: &str) -> Value {
    let mut event = json!({"type": "response.create", "model": model, "store": false,
        "input": [{"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]}]});
    if let Some(parent) = parent {
        event["previous_response_id"] = parent.into();
    }
    event
}

const NATIVE: &str = "native:test-model";

fn texts(request: &Value) -> Vec<String> {
    let text = |item: &Value| {
        item["content"][0]["text"]
            .as_str()
            .or_else(|| item["content"].as_str())
            .map_or_else(|| item["type"].to_string(), str::to_owned)
    };
    request["input"]
        .as_array()
        .or_else(|| request["messages"].as_array())
        .map(|items| items.iter().map(text).collect())
        .unwrap_or_default()
}

#[tokio::test]
async fn continuation_expands_the_connection_history_over_http() -> Result<()> {
    let gateway = Gateway::start(Handshake::Accept, false).await?;
    let mut client = gateway.connect().await?;
    client.send(create(NATIVE, None, "one")).await?;
    let mut kinds = Vec::new();
    let first = loop {
        let event = client.event().await?.context("closed early")?;
        assert!(event.get("stream_id").is_none());
        kinds.push(event["type"].as_str().unwrap_or_default().to_owned());
        if event["type"] == "response.completed" {
            break event["response"]["id"].as_str().context("ID")?.to_owned();
        }
    };
    assert_eq!(kinds[..2], ["response.created", "response.in_progress"]);
    assert!(
        kinds
            .iter()
            .any(|kind| kind == "response.output_text.delta")
    );
    let second = client.ask(create(NATIVE, Some(&first), "two")).await?;
    assert_ne!(first, second);

    // The same context also continues on a provider with another protocol, and
    // its readable reasoning does not prevent the next continuation.
    let third = client
        .ask(create("chat:chat-model", Some(&second), "three"))
        .await?;
    client
        .ask(create("chat:chat-model", Some(&third), "four"))
        .await?;

    let requests = gateway.provider.requests();
    assert!(requests.iter().all(|(connection, _)| connection.is_none()));
    assert!(gateway.provider.log().handshakes.is_empty());
    let history = ["one", "answer to one", "two", "answer to two", "three"];
    assert_eq!(texts(&requests[1].1), history[..3]);
    assert_eq!(requests[1].1["stream"], true);
    assert_eq!(requests[1].1["store"], false);
    assert!(requests[1].1.get("previous_response_id").is_none());
    assert_eq!(texts(&requests[2].1), history);
    let last = texts(&requests[3].1);
    assert_eq!(last[..5], history);
    assert_eq!(last[5..], ["chat answer", "four"]);

    // Every turn is accounted for as its own execution.
    assert_eq!(gateway.settled().await?, 4);
    Ok(())
}

#[tokio::test]
async fn upstream_connection_receives_only_new_items() -> Result<()> {
    let gateway = Gateway::start(Handshake::Accept, true).await?;
    let mut client = gateway.connect().await?;
    let mut warm = create(NATIVE, None, "one");
    warm["generate"] = false.into();
    let warmed = client.ask(warm).await?;
    let mut empty = create(NATIVE, Some(&warmed), "");
    empty["input"] = json!([]);
    let first = client.ask(empty).await?;
    let second = client
        .ask(create(NATIVE, Some(&first), "call a tool"))
        .await?;
    let mut result = create(NATIVE, Some(&second), "");
    let call = {
        let requests = gateway.provider.requests();
        format!("call_resp_{}", requests.len())
    };
    result["input"] =
        json!([{"type": "function_call_output", "call_id": call, "output": "found it"}]);
    client.ask(result).await?;

    let requests = gateway.provider.requests();
    assert_eq!(requests.len(), 4);
    assert!(
        requests
            .iter()
            .all(|(connection, _)| *connection == Some(1))
    );
    let sent: Vec<_> = requests.iter().map(|(_, request)| request).collect();
    assert_eq!(sent[0]["type"], "response.create");
    assert_eq!(sent[0]["generate"], false);
    assert!(sent.iter().all(|request| request.get("stream").is_none()));
    assert!(sent[1].get("generate").is_none());
    for (index, request) in sent.iter().enumerate().skip(1) {
        assert_eq!(request["previous_response_id"], format!("resp_{index}"));
    }
    assert_eq!(sent[1]["input"], json!([]));
    assert_eq!(texts(sent[2]), ["call a tool"]);
    assert_eq!(texts(sent[3]), ["\"function_call_output\""]);

    let handshake = gateway.provider.log().handshakes[0].clone();
    assert_eq!(handshake["authorization"], "Bearer test-key");
    assert_eq!(handshake["openai-beta"], "responses_websockets=2026-02-06");
    assert!(!handshake.contains_key("x-bitrouter-request-id"));
    assert_eq!(gateway.settled().await?, 4);
    Ok(())
}

#[tokio::test]
async fn full_client_replay_also_uses_the_upstream_cache() -> Result<()> {
    let gateway = Gateway::start(Handshake::Accept, true).await?;
    let mut client = gateway.connect().await?;
    client.ask(create(NATIVE, None, "one")).await?;
    let replay = |question: &str, answer: &str, next: &str| {
        let mut event = create(NATIVE, None, next);
        let user = |text: &str| json!({"type": "message", "role": "user", "content": [{"type": "input_text", "text": text}]});
        event["input"] = json!([user(question), {"type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": answer}]}, user(next)]);
        event
    };
    client.ask(replay("one", "answer to one", "two")).await?;
    // Edited history must never continue from the provider's version of it.
    client.ask(replay("one", "edited", "three")).await?;
    let requests = gateway.provider.requests();
    assert_eq!(requests[1].1["previous_response_id"], "resp_1");
    assert_eq!(texts(&requests[1].1), ["two"]);
    assert!(requests[2].1.get("previous_response_id").is_none());
    assert_eq!(texts(&requests[2].1), ["one", "edited", "three"]);
    Ok(())
}

#[tokio::test]
async fn lost_upstream_cache_falls_back_to_the_full_input() -> Result<()> {
    let gateway = Gateway::start(Handshake::Accept, true).await?;
    let mut client = gateway.connect().await?;
    let first = client.ask(create(NATIVE, None, "forget")).await?;
    client.ask(create(NATIVE, Some(&first), "two")).await?;
    let requests = gateway.provider.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[1].1["previous_response_id"], "resp_1");
    assert_eq!(requests[2].0, Some(2));
    assert!(requests[2].1.get("previous_response_id").is_none());
    assert_eq!(texts(&requests[2].1), ["forget", "answer to forget", "two"]);
    assert_eq!(gateway.settled().await?, 2);
    Ok(())
}

#[tokio::test]
async fn encrypted_reasoning_returns_only_to_its_producer() -> Result<()> {
    for websocket in [false, true] {
        let gateway = Gateway::start(Handshake::Accept, websocket).await?;
        let mut client = gateway.connect().await?;
        let first = client.ask(create(NATIVE, None, "think")).await?;
        // Another lane has no upstream connection to continue on.
        let mut fork = create(NATIVE, Some(&first), "two");
        fork["stream_id"] = "fork".into();
        client.ask(fork).await?;
        client
            .ask(create("chat:chat-model", Some(&first), "three"))
            .await?;
        let mut replay = create(NATIVE, None, "four");
        replay["input"] = json!([
            {"type": "reasoning", "id": "rs", "summary": [], "encrypted_content": "sealed resp_1"},
            {"type": "reasoning", "id": "rs", "summary": [], "encrypted_content": "from elsewhere"},
            {"type": "message", "role": "user", "content": "four"}
        ]);
        client.ask(replay).await?;
        let requests = gateway.provider.requests();
        assert_eq!(
            requests[1].1["input"][1]["encrypted_content"],
            "sealed resp_1"
        );
        assert_eq!(texts(&requests[1].1)[2..], ["answer to think", "two"]);
        assert_eq!(texts(&requests[2].1), ["think", "answer to think", "three"]);
        assert_eq!(texts(&requests[3].1), ["\"reasoning\"", "four"]);
        assert_eq!(
            requests[3].1["input"][0]["encrypted_content"],
            "sealed resp_1"
        );
    }
    Ok(())
}

#[tokio::test]
async fn private_reasoning_continues_only_where_it_is_held() -> Result<()> {
    let gateway = Gateway::start(Handshake::Accept, true).await?;
    let mut client = gateway.connect().await?;
    let first = client.ask(create(NATIVE, None, "think privately")).await?;
    let second = client.ask(create(NATIVE, Some(&first), "two")).await?;
    let requests = gateway.provider.requests();
    assert_eq!(requests[1].1["previous_response_id"], "resp_1");
    assert_eq!(texts(&requests[1].1), ["two"]);

    // Another lane has another upstream connection, which lacks that reasoning.
    let mut fork = create(NATIVE, Some(&second), "three");
    fork["stream_id"] = "fork".into();
    client.send(fork).await?;
    let event = client.terminal().await?;
    assert_eq!(event["error"]["code"], "previous_response_not_found");
    assert_eq!(event["stream_id"], "fork");
    // The failed fork leaves the source lane usable.
    client.ask(create(NATIVE, Some(&second), "four")).await?;
    assert_eq!(gateway.provider.requests().len(), 3);
    Ok(())
}

#[tokio::test]
async fn refused_upstream_handshake_uses_http_for_the_session() -> Result<()> {
    let gateway = Gateway::start(Handshake::Refuse, true).await?;
    let mut client = gateway.connect().await?;
    let mut warm = create(NATIVE, None, "one");
    warm["generate"] = false.into();
    let warmed = client.ask(warm).await?;
    assert!(gateway.provider.requests().is_empty());
    let mut empty = create(NATIVE, Some(&warmed), "");
    empty["input"] = json!([]);
    let first = client.ask(empty).await?;
    client.ask(create(NATIVE, Some(&first), "two")).await?;
    let requests = gateway.provider.requests();
    assert_eq!(gateway.provider.log().handshakes.len(), 1);
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|(connection, _)| connection.is_none()));
    assert_eq!(texts(&requests[1].1), ["one", "answer to one", "two"]);
    Ok(())
}

#[tokio::test]
async fn rejected_upstream_credentials_are_reported() -> Result<()> {
    let gateway = Gateway::start(Handshake::Unauthorized, true).await?;
    let mut client = gateway.connect().await?;
    client.send(create(NATIVE, None, "one")).await?;
    let event = client.terminal().await?;
    assert_eq!(event["type"], "error");
    // Like over HTTP, a provider's 401 is not the caller's.
    assert_eq!(event["status"], 502, "{event}");
    assert!(gateway.provider.requests().is_empty());
    Ok(())
}

#[tokio::test]
async fn errors_keep_status_and_retry_time_and_evict_the_parent() -> Result<()> {
    for websocket in [false, true] {
        let gateway = Gateway::start(Handshake::Accept, websocket).await?;
        let mut client = gateway.connect().await?;
        let first = client.ask(create(NATIVE, None, "one")).await?;
        client
            .send(create(NATIVE, Some(&first), "rate limit"))
            .await?;
        let event = client.terminal().await?;
        assert_eq!(event["type"], "error");
        assert_eq!(event["status"], 429);
        assert_eq!(event["error"]["code"], "upstream_rate_limited");
        assert_eq!(event["error"]["headers"]["retry-after"], "7");
        client.send(create(NATIVE, Some(&first), "two")).await?;
        let event = client.terminal().await?;
        assert_eq!(event["status"], 400);
        assert_eq!(event["error"]["code"], "previous_response_not_found");
        assert_eq!(event["error"]["param"], "previous_response_id");
        // The connection itself stays usable.
        client.ask(create(NATIVE, None, "three")).await?;
    }
    Ok(())
}

/// OpenAI can report its token limit after the response has started.
#[tokio::test]
async fn rate_limit_after_the_response_started_stays_a_rate_limit() -> Result<()> {
    for websocket in [false, true] {
        let gateway = Gateway::start(Handshake::Accept, websocket).await?;
        let mut client = gateway.connect().await?;
        client
            .send(create(NATIVE, None, "rate limit later"))
            .await?;
        let event = client.terminal().await?;
        assert_eq!(event["type"], "response.failed");
        assert_eq!(
            event["response"]["error"],
            json!({"code": "upstream_rate_limited", "message": "upstream rate limited"})
        );
        client.ask(create(NATIVE, None, "again")).await?;
    }
    Ok(())
}

#[tokio::test]
async fn lost_upstream_connection_is_not_resent() -> Result<()> {
    let gateway = Gateway::start(Handshake::Accept, true).await?;
    let mut client = gateway.connect().await?;
    client.send(create(NATIVE, None, "hang up")).await?;
    let event = client.terminal().await?;
    assert_eq!(event["status"], 503, "{event}");
    assert_eq!(gateway.provider.requests().len(), 1);
    client.ask(create(NATIVE, None, "again")).await?;
    Ok(())
}

#[tokio::test]
async fn lanes_run_concurrently_and_stay_ordered() -> Result<()> {
    let gateway = Gateway::start(Handshake::Accept, true).await?;
    let mut client = gateway.connect().await?;
    let on = |lane: &str, text: &str| {
        let mut event = create(NATIVE, None, text);
        event["stream_id"] = lane.into();
        event
    };
    client.send(on("a", "wait")).await?;
    client.send(on("a", "second")).await?;
    client.send(on("b", "one")).await?;
    let event = client.terminal().await?;
    assert_eq!(event["stream_id"], "b");
    assert_eq!(gateway.provider.requests().len(), 2);
    gateway.provider.release.notify_one();
    for expected in ["answer to wait", "answer to second"] {
        let event = client.terminal().await?;
        assert_eq!(event["stream_id"], "a");
        assert_eq!(
            event["response"]["output"][0]["content"][0]["text"],
            expected
        );
    }
    Ok(())
}

#[tokio::test]
async fn invalid_events_leave_the_connection_open() -> Result<()> {
    let gateway = Gateway::start(Handshake::Accept, false).await?;
    let mut client = gateway.connect().await?;
    let with = |field: &str, value: Value| {
        let mut event = create(NATIVE, None, "one");
        event[field] = value;
        event
    };
    for (event, code) in [
        (json!([]), "invalid_request"),
        (json!({"type": "response.steer"}), "unsupported_event"),
        (with("stream_id", json!("not valid")), "invalid_stream_id"),
        (with("stream_id", json!("")), "invalid_stream_id"),
        (with("generate", json!("no")), "invalid_request"),
        (with("background", json!(true)), "invalid_request"),
        (
            with("previous_response_id", json!("resp_unknown")),
            "previous_response_not_found",
        ),
    ] {
        client.send(event).await?;
        let event = client.terminal().await?;
        assert_eq!(event["status"], 400);
        assert_eq!(event["error"]["code"], code, "{event}");
    }
    for lane in 0..33 {
        client
            .send(with("stream_id", json!(format!("lane-{lane}"))))
            .await?;
    }
    let mut refused = 0;
    for _ in 0..33 {
        let event = client.terminal().await?;
        if event["type"] == "error" {
            refused += 1;
            assert_eq!(event["error"]["code"], "websocket_stream_limit_reached");
            assert_eq!(event["stream_id"], "lane-32");
        }
    }
    assert_eq!(refused, 1);
    Ok(())
}

#[tokio::test]
async fn client_disconnect_cancels_the_upstream_turn() -> Result<()> {
    let gateway = Gateway::start(Handshake::Accept, true).await?;
    let mut client = gateway.connect().await?;
    client.send(create(NATIVE, None, "wait")).await?;
    gateway.provider_requests(1).await?;
    drop(client);
    gateway.provider_requests(2).await?;
    assert_eq!(gateway.settled().await?, 1);
    Ok(())
}

#[tokio::test]
async fn shutdown_finishes_active_turns_and_refuses_queued_ones() -> Result<()> {
    let mut gateway = Gateway::start(Handshake::Accept, false).await?;
    let mut client = gateway.connect().await?;
    client.send(create(NATIVE, None, "wait")).await?;
    client.send(create(NATIVE, None, "queued")).await?;
    // An error for a later event proves that both turns were accepted.
    client.send(json!({"type": "unknown"})).await?;
    assert_eq!(
        client.terminal().await?["error"]["code"],
        "unsupported_event"
    );
    gateway.shut_down();
    let event = client.terminal().await?;
    assert_eq!(event["error"]["code"], "websocket_connection_limit_reached");
    gateway.provider.release.notify_one();
    let event = client.terminal().await?;
    assert_eq!(event["type"], "response.completed");
    assert!(client.event().await?.is_none());
    assert_eq!(gateway.settled().await?, 1);
    Ok(())
}

#[tokio::test]
async fn cross_site_pages_cannot_open_a_session() -> Result<()> {
    let gateway = Gateway::start(Handshake::Accept, false).await?;
    for (origin, allowed) in [
        ("https://example.com", false),
        ("http://localhost.example.com", false),
        ("null", false),
        ("http://localhost:3000", true),
        ("http://127.0.0.1:3000", true),
        ("http://[::1]:3000", true),
    ] {
        let mut request = format!("ws://{}/v1/responses", gateway.address).into_client_request()?;
        request.headers_mut().insert("origin", origin.parse()?);
        match tokio_tungstenite::connect_async(request).await {
            Ok(_) => assert!(allowed, "{origin}"),
            Err(tungstenite::Error::Http(response)) => {
                assert_eq!(response.status(), StatusCode::FORBIDDEN);
                assert!(!allowed, "{origin}");
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

#[cfg(feature = "server-tools")]
#[tokio::test]
async fn mcp_tools_run_within_a_turn_and_the_conversation_outlives_its_connection() -> Result<()> {
    for websocket in [false, true] {
        let gateway = Gateway::start(Handshake::Accept, websocket).await?;
        let mut client = gateway.connect().await?;
        client
            .send(json!({
                "type": "response.create", "model": NATIVE, "input": "search the docs",
                "tools": [{
                    "type": "mcp", "server_label": "docs", "require_approval": "never",
                    "server_url": format!("http://{}/mcp", gateway.upstream),
                }],
            }))
            .await?;
        let event = client.terminal().await?;
        ensure!(event["type"] == "response.completed", "{event}");
        let output = event["response"]["output"].as_array().context("output")?;
        let kinds: Vec<&str> = output
            .iter()
            .filter_map(|item| item["type"].as_str())
            .collect();
        ensure!(
            kinds == ["mcp_list_tools", "reasoning", "mcp_call", "message"],
            "{event}"
        );
        drop(client);
        let mut client = gateway.connect().await?;
        client
            .ask(json!({
                "type": "response.create", "model": NATIVE, "input": "and then?",
                "previous_response_id": event["response"]["id"],
            }))
            .await?;

        let requests = gateway.provider.requests();
        let inputs: Vec<(Option<usize>, &Value, Vec<&str>)> = requests
            .iter()
            .map(|(connection, request)| {
                let kinds = request["input"].as_array().into_iter().flatten();
                (
                    *connection,
                    &request["previous_response_id"],
                    kinds.filter_map(|item| item["type"].as_str()).collect(),
                )
            })
            .collect();
        let connection = |number| websocket.then_some(number);
        let whole = vec![
            "message",
            "reasoning",
            "function_call",
            "function_call_output",
        ];
        // The provider's connection still has what it generated.
        let second = if websocket {
            (connection(1), json!("resp_1"), whole[3..].to_vec())
        } else {
            (None, Value::Null, whole.clone())
        };
        let mut third = whole.clone();
        third.extend(["message", "message"]);
        ensure!(
            inputs
                == [
                    (connection(1), &Value::Null, whole[..1].to_vec()),
                    (second.0, &second.1, second.2),
                    (connection(2), &Value::Null, third),
                ],
            "{inputs:?}"
        );
        ensure!(requests[2].1["input"][1]["encrypted_content"] == "sealed resp_1");
        ensure!(gateway.settled().await? == 2);
    }
    Ok(())
}
