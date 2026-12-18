//! Responses transport over the existing authenticated inference router.
use std::convert::Infallible;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use axum::{
    Json, Router,
    body::Body,
    extract::{Request, State},
    http::{HeaderMap, Method, StatusCode},
    middleware::Next,
    response::{
        IntoResponse, Response,
        sse::{Event, Sse},
    },
};
use futures::stream;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

use super::runtime::{Model, Runtime};

#[derive(Clone)]
struct Transport {
    runtime: Arc<Runtime>,
    backend: Router,
}

pub(crate) fn router(runtime: Arc<Runtime>, backend: Router) -> Router {
    // Router layers run on registered routes. Register the stored-response paths
    // explicitly so reads/cancellation/deletion cannot fall through to a bare 404.
    backend
        .clone()
        .route(
            "/v1/responses/{response_id}",
            axum::routing::any(|| async { StatusCode::NOT_FOUND }),
        )
        .route(
            "/v1/responses/{response_id}/cancel",
            axum::routing::any(|| async { StatusCode::NOT_FOUND }),
        )
        .layer(axum::middleware::from_fn_with_state(
            Transport { runtime, backend },
            dispatch,
        ))
}

fn failure(status: StatusCode, message: &str) -> Response {
    (status, Json(json!({"error":{"type":"invalid_request_error","code":"orchestrator_error","message":message,"param":null}}))).into_response()
}

pub(super) fn multi_agent_beta(headers: &HeaderMap) -> bool {
    headers
        .get_all("openai-beta")
        .iter()
        .filter_map(|header| header.to_str().ok())
        .flat_map(|header| header.split(','))
        .any(|value| value.trim() == "responses_multi_agent=v1")
}

pub(super) async fn owner(runtime: &Runtime, headers: &HeaderMap) -> Result<String, Response> {
    if !crate::remote_control::origin_matches_host(headers) {
        return Err(failure(
            StatusCode::FORBIDDEN,
            "request origin is not permitted",
        ));
    }
    if let Some(service) = &runtime.tenancy {
        return service
            .orchestrator_owner(headers)
            .await
            .map_err(IntoResponse::into_response);
    }
    let caller = crate::auth::hook::AuthHook::new(runtime.db.clone())
        .response_caller(headers, runtime.skip_auth)
        .await
        .map_err(IntoResponse::into_response)?;
    Ok(json!([caller.user_id(), caller.api_key_id()]).to_string())
}

async fn dispatch(State(transport): State<Transport>, request: Request, next: Next) -> Response {
    let path = request.uri().path();
    let create = path == "/v1/responses" && request.method() == Method::POST;
    let websocket = path == "/v1/responses" && request.method() == Method::GET;
    let id = path
        .strip_prefix("/v1/responses/")
        .filter(|id| id.starts_with("resp_br_"))
        .map(str::to_owned);
    if !create && !websocket && id.is_none() {
        return next.run(request).await;
    }
    let runtime = &transport.runtime;
    let identity = match owner(runtime, request.headers()).await {
        Ok(owner) => owner,
        Err(response) => return response,
    };
    if websocket {
        use axum::extract::FromRequestParts;
        let (mut parts, _) = request.into_parts();
        return match axum::extract::ws::WebSocketUpgrade::from_request_parts(&mut parts, &()).await
        {
            Ok(upgrade) => {
                let runtime = runtime.clone();
                upgrade
                    .max_message_size(runtime.config.max_state_bytes)
                    .on_upgrade(move |socket| {
                        super::websocket::serve(
                            socket,
                            runtime,
                            transport.backend,
                            parts.headers,
                            identity,
                        )
                    })
                    .into_response()
            }
            Err(error) => error.into_response(),
        };
    }
    if let Some(id) = id {
        let (id, cancel) = id
            .strip_suffix("/cancel")
            .map(|id| (id.to_owned(), true))
            .unwrap_or((id, false));
        let store = match runtime.store() {
            Ok(store) => store,
            Err(_) => {
                return failure(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "response storage unavailable",
                );
            }
        };
        let run = match runtime.load_response(&identity, &id) {
            Ok(run) => run,
            Err(_) => return failure(StatusCode::NOT_FOUND, "response not found"),
        };
        if cancel && request.method() == Method::POST {
            let active = match runtime.active.lock() {
                Ok(active) => active,
                Err(_) => return failure(StatusCode::SERVICE_UNAVAILABLE, "scheduler unavailable"),
            };
            if let Some(token) = active.get(&id) {
                token.cancel.cancel();
            }
            return Json(run.response).into_response();
        }
        return match *request.method() {
            Method::GET if !cancel => Json(run.response).into_response(),
            Method::DELETE if !cancel => {
                if runtime
                    .active
                    .lock()
                    .map(|active| active.contains_key(&id))
                    .unwrap_or(true)
                {
                    return failure(StatusCode::CONFLICT, "response is running");
                }
                match store.delete(&identity, &id) {
                    Ok(()) => Json(json!({"id":id,"object":"response.deleted","deleted":true}))
                        .into_response(),
                    Err(_) => failure(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "response deletion unavailable",
                    ),
                }
            }
            _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
        };
    }
    let (parts, body) = request.into_parts();
    if parts.headers.contains_key("content-encoding")
        || crate::tenancy::http::retired_execution_headers(&parts.headers)
    {
        return failure(StatusCode::BAD_REQUEST, "unsupported request headers");
    }
    let bytes =
        match axum::body::to_bytes(body, crate::gateway::http::MAX_INFERENCE_BODY_BYTES).await {
            Ok(bytes) => bytes,
            Err(_) => return failure(StatusCode::PAYLOAD_TOO_LARGE, "request exceeds byte limit"),
        };
    let document: Value = match serde_json::from_slice(&bytes) {
        Ok(document) => document,
        Err(_) => return failure(StatusCode::BAD_REQUEST, "invalid JSON"),
    };
    if document["store"] != true
        && document["multi_agent"]["enabled"] != true
        && !document["previous_response_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("resp_br_"))
        && super::runtime::replay_checkpoint(&document).is_none()
    {
        return next
            .run(Request::from_parts(parts, Body::from(bytes)))
            .await;
    }
    if bytes.len() > runtime.config.max_state_bytes {
        return failure(
            StatusCode::PAYLOAD_TOO_LARGE,
            "orchestration request exceeds byte limit",
        );
    }
    let streaming = document["stream"] == true;
    let run = match runtime.prepare_with_beta(identity, document, multi_agent_beta(&parts.headers))
    {
        Ok(run) => run,
        Err(error) => return failure(StatusCode::BAD_REQUEST, &error.to_string()),
    };
    let driver = RouterModel {
        runtime: runtime.clone(),
        backend: transport.backend.clone(),
        headers: parts.headers,
    };
    let cancellation = CancellationToken::new();
    if !streaming {
        let runtime = runtime.clone();
        let task =
            tokio::spawn(async move { runtime.execute(run, &driver, None, cancellation).await });
        return match task.await {
            Ok(Ok(response)) => Json(response).into_response(),
            Ok(Err(_)) | Err(_) => failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "response state could not be committed",
            ),
        };
    }
    let (tx, rx) = mpsc::channel(128);
    let runtime = runtime.clone();
    tokio::spawn(async move {
        if runtime
            .execute(run, &driver, Some(tx.clone()), cancellation)
            .await
            .is_err()
        {
            let _ = tx.send(json!({"type":"error","code":"storage_unavailable","message":"response state could not be committed"})).await;
        }
    });
    let events = stream::unfold((rx, 0_u64), |(mut rx, sequence)| async move {
        let mut event = rx.recv().await?;
        event["sequence_number"] = json!(sequence);
        let kind = event["type"].as_str().unwrap_or("error").to_owned();
        Some((
            Ok::<_, Infallible>(Event::default().event(kind).data(event.to_string())),
            (rx, sequence + 1),
        ))
    });
    Sse::new(events)
        .keep_alive(axum::response::sse::KeepAlive::default())
        .into_response()
}

pub(super) struct RouterModel {
    pub runtime: Arc<Runtime>,
    pub backend: Router,
    pub headers: HeaderMap,
}

#[async_trait]
impl Model for RouterModel {
    async fn authorize_tool(&self, expected: &str) -> Result<()> {
        let identity = owner(&self.runtime, &self.headers)
            .await
            .map_err(|_| anyhow::anyhow!("tool authorization is no longer valid"))?;
        ensure!(identity == expected, "tool owner changed");
        Ok(())
    }
    async fn generate(&self, mut request: Value) -> Result<Value> {
        let request_id = request
            .as_object_mut()
            .context("invalid model request")?
            .remove("__orchestrator_request_id")
            .and_then(|value| value.as_str().map(str::to_owned));
        let mut message = Request::builder()
            .method(Method::POST)
            .uri("/v1/responses")
            .body(Body::from(serde_json::to_vec(&request)?))?;
        message.extensions_mut().insert(super::ModelStep);
        *message.headers_mut() = self.headers.clone();
        message
            .headers_mut()
            .insert("content-type", "application/json".parse()?);
        for name in [
            "content-length",
            "openai-beta",
            "x-bitrouter-request-id",
            "idempotency-key",
        ] {
            message.headers_mut().remove(name);
        }
        if let Some(id) = request_id {
            message
                .headers_mut()
                .insert("x-bitrouter-request-id", id.parse()?);
        }
        let response = self.backend.clone().oneshot(message).await?;
        let status = response.status();
        let evidence = json!({"status":status.as_u16(),
            "request_id":response.headers().get("x-bitrouter-request-id").and_then(|v|v.to_str().ok()),
            "execution_id":response.headers().get("x-bitrouter-execution-id").or_else(||response.headers().get("bitrouter-execution-id")).and_then(|v|v.to_str().ok())});
        let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024).await?;
        let mut body: Value = serde_json::from_slice(&bytes).context("invalid model response")?;
        if !status.is_success() {
            body = json!({"status":"failed","error":{"code":"model_rejected","message":format!("model execution rejected with HTTP {status}")},"usage":null});
        }
        ensure!(body.is_object(), "model response must be an object");
        body["__orchestrator_execution"] = evidence;
        Ok(body)
    }
}

#[cfg(test)]
#[path = "http_tests.rs"]
mod tests;
