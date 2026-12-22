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
use eventsource_stream::Eventsource;
use futures::{StreamExt, stream};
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
            "/v1/responses/compact",
            axum::routing::any(|| async { StatusCode::METHOD_NOT_ALLOWED }),
        )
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
    let code = super::compaction::error_code(message).unwrap_or("orchestrator_error");
    (status, Json(json!({"error":{"type":"invalid_request_error","code":code,"message":message,"param":null}}))).into_response()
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
    let compact = path == "/v1/responses/compact" && request.method() == Method::POST;
    let id = path
        .strip_prefix("/v1/responses/")
        .filter(|id| id.starts_with("resp_br_"))
        .map(str::to_owned);
    if !create && !compact && id.is_none() {
        return next.run(request).await;
    }
    let runtime = &transport.runtime;
    let identity = match owner(runtime, request.headers()).await {
        Ok(owner) => owner,
        Err(response) => return response,
    };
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
    let mut document: Value = match serde_json::from_slice(&bytes) {
        Ok(document) => document,
        Err(_) => return failure(StatusCode::BAD_REQUEST, "invalid JSON"),
    };
    if compact {
        let driver = RouterModel {
            runtime: runtime.clone(),
            backend: transport.backend.clone(),
            headers: parts.headers,
        };
        let runtime = runtime.clone();
        return match tokio::spawn(async move {
            runtime.compact_window(identity, document, &driver).await
        })
        .await
        {
            Ok(Ok(response)) => Json(response).into_response(),
            Ok(Err(error)) => {
                if let Some(failure) = error.downcast_ref::<super::compaction::WindowFailure>() {
                    let status = if failure.uncertain {
                        StatusCode::SERVICE_UNAVAILABLE
                    } else {
                        StatusCode::BAD_REQUEST
                    };
                    let code = if failure.uncertain {
                        "recovery_required"
                    } else {
                        super::compaction::error_code(&failure.message)
                            .unwrap_or("compaction_failed")
                    };
                    (status,Json(json!({"error":{"type":"compaction_error","code":code,"message":failure.message,"operation":failure.operation,"param":null}}))).into_response()
                } else {
                    failure(StatusCode::BAD_REQUEST, &error.to_string())
                }
            }
            Err(_) => failure(
                StatusCode::SERVICE_UNAVAILABLE,
                "compaction worker unavailable",
            ),
        };
    }
    if let Err(error) = super::compaction::policy(&document) {
        return failure(StatusCode::BAD_REQUEST, &error.to_string());
    }
    if document["store"] != true
        && document["multi_agent"]["enabled"] != true
        && !document["previous_response_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("resp_br_"))
        && super::runtime::replay_checkpoint(&document).is_none()
        && !super::compaction::selected(&document)
    {
        if document.get("context_management").is_some() {
            if let Some(object) = document.as_object_mut() {
                object.remove("context_management");
            }
            return next
                .run(Request::from_parts(parts, Body::from(document.to_string())))
                .await;
        }
        return next
            .run(Request::from_parts(parts, Body::from(bytes)))
            .await;
    }
    if !super::compaction::selected(&document) && bytes.len() > runtime.config.max_state_bytes {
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
    async fn prepare(
        &self,
        request: Value,
    ) -> Result<crate::gateway::pipeline::compaction::Admission> {
        self.prepare_native(
            request,
            crate::gateway::pipeline::compaction::anthropic::Action::Task,
        )
        .await
    }

    async fn prepare_native(
        &self,
        mut request: Value,
        action: crate::gateway::pipeline::compaction::anthropic::Action,
    ) -> Result<crate::gateway::pipeline::compaction::Admission> {
        let call =
            crate::gateway::pipeline::compaction::anthropic::Call::take(action, &mut request)?;
        let control = Arc::new(crate::gateway::pipeline::compaction::Dispatch::with_native(
            None, call,
        ));
        let outcome = self
            .dispatch_inner(request, None, Some(control.clone()))
            .await;
        let evidence = control
            .evidence
            .lock()
            .map_err(|_| anyhow::anyhow!("dispatch evidence unavailable"))?;
        if let Some(admission) = &evidence.admission {
            return Ok(admission.clone());
        }
        match outcome {
            Err(error) => anyhow::bail!("compaction_accounting_unavailable: {error}"),
            Ok(_) => anyhow::bail!("compaction_accounting_unavailable"),
        }
    }

    async fn send_prepared(
        &self,
        request: Value,
        admission: crate::gateway::pipeline::compaction::Admission,
        events: Option<mpsc::Sender<Value>>,
    ) -> super::runtime::ModelOutcome {
        self.send_native_prepared(
            request,
            admission,
            crate::gateway::pipeline::compaction::anthropic::Action::Task,
            events,
        )
        .await
    }

    async fn send_native_prepared(
        &self,
        mut request: Value,
        admission: crate::gateway::pipeline::compaction::Admission,
        action: crate::gateway::pipeline::compaction::anthropic::Action,
        events: Option<mpsc::Sender<Value>>,
    ) -> super::runtime::ModelOutcome {
        let call =
            match crate::gateway::pipeline::compaction::anthropic::Call::take(action, &mut request)
            {
                Ok(call) => call,
                Err(error) => {
                    return super::runtime::ModelOutcome {
                        certainty: crate::gateway::pipeline::compaction::Certainty::NotDispatched,
                        response: Err(error.into()),
                        evidence: Value::Null,
                    };
                }
            };
        let control = Arc::new(crate::gateway::pipeline::compaction::Dispatch::with_native(
            Some(admission),
            call,
        ));
        let mut response = self
            .dispatch_inner(request, events, Some(control.clone()))
            .await;
        if let Ok(body) = &mut response {
            let evidence = control
                .evidence
                .lock()
                .map_err(|_| anyhow::anyhow!("dispatch evidence unavailable"));
            match evidence {
                Ok(evidence) => {
                    body["usage"] = evidence.usage.clone().unwrap_or(Value::Null);
                    if let Some(native) = &evidence.native {
                        body["__orchestrator_native_compaction"] = json!(native);
                        if native.stop_reason == "compaction" {
                            body["status"] = json!("completed");
                        }
                        if native.stop_reason == "max_tokens" {
                            body["status"] = json!("incomplete");
                        }
                    }
                }
                Err(error) => {
                    return super::runtime::ModelOutcome {
                        certainty: control.certainty(),
                        response: Err(error),
                        evidence: Value::Null,
                    };
                }
            }
        }
        let evidence = control.evidence.lock().map(|evidence| json!({"status":evidence.status,"usage":evidence.usage,"native_usage":evidence.native_usage,"native_stop_reason":evidence.native.as_ref().map(|reply|&reply.stop_reason),"admission":evidence.admission,"gateway":evidence.gateway})).unwrap_or(Value::Null);
        super::runtime::ModelOutcome {
            certainty: control.certainty(),
            response,
            evidence,
        }
    }
    async fn authorize_tool(&self, expected: &str) -> Result<()> {
        let identity = owner(&self.runtime, &self.headers)
            .await
            .map_err(|_| anyhow::anyhow!("tool authorization is no longer valid"))?;
        ensure!(identity == expected, "tool owner changed");
        Ok(())
    }
    async fn generate(&self, request: Value) -> Result<Value> {
        self.generate_inner(request, None).await
    }

    async fn generate_stream(&self, request: Value, events: mpsc::Sender<Value>) -> Result<Value> {
        self.generate_inner(request, Some(events)).await
    }
}

impl RouterModel {
    async fn generate_inner(
        &self,
        request: Value,
        events: Option<mpsc::Sender<Value>>,
    ) -> Result<Value> {
        self.dispatch_inner(request, events, None).await
    }

    async fn dispatch_inner(
        &self,
        mut request: Value,
        events: Option<mpsc::Sender<Value>>,
        control: Option<Arc<crate::gateway::pipeline::compaction::Dispatch>>,
    ) -> Result<Value> {
        let hidden = request
            .as_object_mut()
            .context("invalid model request")?
            .remove("__orchestrator_hidden_tools")
            .unwrap_or_else(|| json!([]));
        if events.is_some() {
            request["stream"] = json!(true);
        }
        let request_id = request
            .as_object_mut()
            .context("invalid model request")?
            .remove("__orchestrator_request_id")
            .and_then(|value| value.as_str().map(str::to_owned));
        let mut message = Request::builder()
            .method(Method::POST)
            .uri("/v1/responses")
            .body(Body::from(serde_json::to_vec(&request)?))?;
        message
            .extensions_mut()
            .insert(super::ModelStep(control.clone()));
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
        if let Some(control) = &control {
            control.record(|record| record.gateway = Some(evidence.clone()))?;
        }
        let streaming = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/event-stream"));
        let mut body: Value = if streaming && status.is_success() {
            read_model_stream(response.into_body(), events.as_ref(), &hidden).await?
        } else {
            let bytes = axum::body::to_bytes(response.into_body(), 16 * 1024 * 1024).await?;
            serde_json::from_slice(&bytes).context("invalid model response")?
        };
        if !status.is_success() && control.is_some() {
            anyhow::bail!(
                "model execution rejected with HTTP {status}: {}",
                body["error"]["message"]
                    .as_str()
                    .unwrap_or("gateway rejected the request")
            );
        }
        if !status.is_success() {
            body = json!({"status":"failed","error":{"code":"model_rejected","message":format!("model execution rejected with HTTP {status}")},"usage":null});
        }
        ensure!(body.is_object(), "model response must be an object");
        body["__orchestrator_execution"] = evidence;
        Ok(body)
    }
}

async fn read_model_stream(
    body: Body,
    events: Option<&mpsc::Sender<Value>>,
    hidden: &Value,
) -> Result<Value> {
    let mut stream = body.into_data_stream().eventsource();
    let mut terminal = None;
    let mut visible = std::collections::BTreeSet::new();
    let mut unresolved = std::collections::BTreeMap::<u64, Vec<Value>>::new();
    let mut completed = std::collections::BTreeMap::new();
    let mut bytes = 0_usize;
    while let Some(event) = stream.next().await {
        let event = event.context("invalid model event stream")?;
        bytes = bytes.saturating_add(event.data.len());
        ensure!(bytes <= 16 * 1024 * 1024, "model stream exceeds byte limit");
        if event.data == "[DONE]" {
            break;
        }
        let event: Value = serde_json::from_str(&event.data).context("invalid model event")?;
        let kind = event["type"].as_str().unwrap_or("").to_owned();
        if matches!(
            kind.as_str(),
            "response.completed" | "response.incomplete" | "response.failed"
        ) {
            terminal = Some(event["response"].clone());
            break;
        }
        ensure!(kind != "error", "model stream reported an error");
        if matches!(
            kind.as_str(),
            "response.output_item.added" | "response.output_item.done"
        ) {
            let item = &event["item"];
            let index = event["output_index"]
                .as_u64()
                .context("model item needs output_index")?;
            let name = item["name"].as_str().unwrap_or("");
            if item["type"] == "function_call" && name.is_empty() {
                unresolved.entry(index).or_default().push(event.clone());
                continue;
            }
            if !hosted_item(item, hidden) {
                visible.insert(index);
            }
            if kind == "response.output_item.done" {
                completed.insert(index, item.clone());
                if let Some(pending) = unresolved.remove(&index)
                    && visible.contains(&index)
                {
                    for mut pending in pending {
                        if pending["type"] == "response.output_item.added" {
                            pending["item"]["name"] = item["name"].clone();
                            pending["item"]["call_id"] = item["call_id"].clone();
                            if let Some(namespace) = item.get("namespace") {
                                pending["item"]["namespace"] = namespace.clone();
                            }
                        }
                        forward_model_event(events, pending).await;
                    }
                }
            }
        }
        if let Some(index) = event["output_index"].as_u64() {
            if let Some(pending) = unresolved.get_mut(&index) {
                pending.push(event);
            } else if visible.contains(&index) {
                forward_model_event(events, event).await;
            }
        }
    }
    let mut response = terminal.context("model stream ended before a terminal response")?;
    ensure!(response.is_object(), "invalid model stream terminal");
    if !response["output"].is_array() {
        response["output"] = json!(completed.into_values().collect::<Vec<_>>());
    }
    Ok(response)
}

fn hosted_item(item: &Value, hidden: &Value) -> bool {
    let name = item["name"].as_str().unwrap_or("");
    item["type"] == "function_call"
        && item.get("namespace").is_none_or(Value::is_null)
        && (name.is_empty()
            || name.starts_with(super::collaboration::PREFIX)
            || super::local::LocalTools::owns(name)
            || hidden
                .as_array()
                .is_some_and(|tools| tools.iter().any(|tool| tool == name)))
}

async fn forward_model_event(events: Option<&mpsc::Sender<Value>>, mut event: Value) {
    if matches!(
        event["type"].as_str(),
        Some("response.output_text.delta" | "response.output_text.done")
    ) && event.get("logprobs").is_none()
    {
        event["logprobs"] = json!([]);
    }
    if event["part"]["type"] == "output_text" && event["part"].get("annotations").is_none() {
        event["part"]["annotations"] = json!([]);
    }
    if let Some(events) = events {
        let _ = events.send(event).await;
    }
}

#[cfg(test)]
#[path = "http_tests.rs"]
mod tests;
