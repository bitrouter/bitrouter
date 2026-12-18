//! Persistent Responses connections with acknowledged live function-result injection.
use std::collections::BTreeSet;
use std::sync::Arc;

use axum::{
    Router,
    extract::ws::{Message, WebSocket},
    http::HeaderMap,
};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::runtime::{Injection, Runtime};

pub(super) async fn serve(
    socket: WebSocket,
    runtime: Arc<Runtime>,
    backend: Router,
    headers: HeaderMap,
    identity: String,
) {
    let (outgoing, mut events) = mpsc::channel::<Value>(128);
    let (mut writer, mut reader) = socket.split();
    let (ended, mut finished) = mpsc::channel(8);
    let writer_task = tokio::spawn(async move {
        let mut sequence = 0_u64;
        while let Some(mut event) = events.recv().await {
            if matches!(
                event["type"].as_str(),
                Some("response.completed" | "response.failed" | "response.incomplete")
            ) || event["type"] == "error" && event["code"] == "storage_unavailable"
            {
                let _ = ended.try_send(());
            }
            event["sequence_number"] = json!(sequence);
            sequence += 1;
            if writer
                .send(Message::Text(event.to_string().into()))
                .await
                .is_err()
            {
                break;
            }
        }
    });
    let mut owned = BTreeSet::new();
    let mut active = None::<String>;
    loop {
        tokio::select! {
            biased;
            terminal = finished.recv() => {
                if terminal.is_none() { break; }
                active = None;
            }
            input = reader.next() => {
                let Some(Ok(input)) = input else { break; };
                let Message::Text(input) = input else {
                    if matches!(input,Message::Close(_)) { break; }
                    continue;
                };
                let Ok(mut document) = serde_json::from_str::<Value>(&input) else {
                    let _ = outgoing.send(error("invalid_request", "invalid JSON")).await;
                    continue;
                };
                if super::http::owner(&runtime,&headers).await.ok().as_ref() != Some(&identity) {
                    let _ = outgoing.send(error("authentication_error", "current credential is not valid")).await;
                    break;
                }
                match document["type"].as_str() {
                    Some("response.create") => {
                        if active.is_some() {
                            let _ = outgoing.send(error("response_in_progress", "a response is already running")).await;
                            continue;
                        }
                        if let Some(object) = document.as_object_mut() { object.remove("type"); }
                        document["stream"] = json!(true);
                        let run = match runtime.prepare_with_beta(identity.clone(),document,super::http::multi_agent_beta(&headers)) {
                            Ok(run) => run,
                            Err(failure) => {
                                let _ = outgoing.send(error("invalid_request", &failure.to_string())).await;
                                continue;
                            }
                        };
                        let Ok(id) = run.id().map(str::to_owned) else { break; };
                        active = Some(id.clone());
                        owned.insert(id);
                        let runtime = runtime.clone();
                        let driver = super::http::RouterModel { runtime:runtime.clone(),backend:backend.clone(),headers:headers.clone() };
                        let outgoing = outgoing.clone();
                        tokio::spawn(async move {
                            if runtime.execute(run,&driver,Some(outgoing.clone()),CancellationToken::new()).await.is_err() {
                                let _ = outgoing.send(error("storage_unavailable", "response state could not be committed")).await;
                            }
                        });
                    }
                    Some("response.inject") => {
                        let id = document["response_id"].as_str().unwrap_or("").to_owned();
                        let input = document["input"].as_array().cloned().unwrap_or_default();
                        let current = runtime.active.lock().ok().and_then(|active| active.get(&id).cloned());
                        let failure = if !owned.contains(&id) { Some("response_not_found") }
                            else if current.is_none() { Some("response_already_completed") } else { None };
                        if let Some(code) = failure {
                            let _ = outgoing.send(json!({"type":"response.inject.failed","response_id":id,
                                "error":{"code":code,"message":code},"input":input})).await;
                            continue;
                        }
                        if let Some(current) = current {
                            let (reply, ack) = oneshot::channel();
                            if current.inject.send(Injection {items:input.clone(),reply}).await.is_err() {
                                let _ = outgoing.send(json!({"type":"response.inject.failed","response_id":id,
                                    "error":{"code":"response_already_completed"},"input":input})).await;
                                continue;
                            }
                            let event = match ack.await {
                                Ok(Ok(())) => json!({"type":"response.inject.created","response_id":id}),
                                Ok(Err(message)) => json!({"type":"response.inject.failed","response_id":id,"error":{"code":"invalid_request","message":message},"input":input}),
                                Err(_) => json!({"type":"response.inject.failed","response_id":id,"error":{"code":"response_already_completed"},"input":input}),
                            };
                            let _ = outgoing.send(event).await;
                        }
                    }
                    _ => { let _ = outgoing.send(error("invalid_request", "unsupported WebSocket event")).await; }
                }
            }
        }
    }
    writer_task.abort();
}

fn error(code: &str, message: &str) -> Value {
    json!({"type":"error","code":code,"message":message,"param":null})
}
