//! Executions transport for one already-selected generation provider hop.
//! The ordinary executor owns rendering, authorization, attempt admission and native delivery.
use std::{
    io,
    sync::{Arc, Mutex},
};

use super::{BitrouterError, PipelineContext, Result, RoutingTarget};
use axum::body::Bytes;
use bitrouter_ai::{
    executions::{
        Input, Output, OutputData, Protocol, Routing, Submission,
        conversion::{Diagnostic, Stage},
    },
    types::ApiProtocol,
};
use bitrouter_sdk::gateway::{
    GatewayClient, TransportOptions,
    executions::{self, Event, Opened, Submitted},
};
use futures::{SinkExt, StreamExt, channel::mpsc};
use http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use reqwest::{Request, Response};

/// Correlate a native HTTP response with the actual remote PUT after admission.
#[derive(Default)]
pub(crate) struct RemoteExecutionId(Mutex<Option<HeaderValue>>);
impl RemoteExecutionId {
    pub(crate) fn get(&self) -> Option<HeaderValue> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
    fn clear(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    fn record(&self, id: &str) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = HeaderValue::from_str(id).ok();
    }
}

fn protocol(target: &RoutingTarget) -> Result<Protocol> {
    match target.api_protocol {
        ApiProtocol::ChatCompletions => Ok(Protocol::ChatCompletions),
        ApiProtocol::Responses => Ok(Protocol::Responses),
        ApiProtocol::Messages => Ok(Protocol::Messages),
        _ => Err(BitrouterError::bad_request(
            "Executions supports only native generation protocols",
        )),
    }
}

pub(super) fn authorize(mut request: Request, key: &str) -> Result<Request> {
    if key.trim().is_empty() {
        return Err(BitrouterError::bad_request(
            "missing Executions upstream credential",
        ));
    }
    let mut bearer = HeaderValue::from_str(&format!("Bearer {key}"))
        .map_err(|_| BitrouterError::bad_request("invalid Executions upstream credential"))?;
    bearer.set_sensitive(true);
    request.headers_mut().insert(header::AUTHORIZATION, bearer);
    Ok(request)
}

/// Transform the rendered native request before the owned credential and wire digest are bound.
pub(super) fn prepare(
    request: &mut Request,
    target: &RoutingTarget,
    headers: &HeaderMap,
) -> Result<()> {
    let Some(config) = &target.executions else {
        return Ok(());
    };
    let protocol = protocol(target)?;
    let native = request
        .body()
        .and_then(reqwest::Body::as_bytes)
        .ok_or_else(|| BitrouterError::internal("missing native request body"))?;
    let submission = Submission {
        spec_version: Default::default(),
        routing: config.deployment.as_ref().map(|d| Routing::Targets {
            targets: vec![d.clone()],
        }),
        limits: None,
        protocol_policy: Default::default(),
        source_evidence: false,
        input: Input {
            protocol,
            body: serde_json::from_slice(native)
                .map_err(|_| BitrouterError::bad_request("invalid native execution body"))?,
        },
    };
    let id = uuid::Uuid::new_v4().to_string();
    let url = executions::submission_url(target.effective_api_base(), &id)
        .map_err(|_| BitrouterError::bad_request("invalid Executions upstream endpoint"))?;
    *request.url_mut() = reqwest::Url::parse(&url)
        .map_err(|_| BitrouterError::bad_request("invalid Executions URL"))?;
    *request.method_mut() = Method::PUT;
    let encoded = serde_json::to_vec(&submission)
        .map_err(|_| BitrouterError::internal("invalid execution envelope"))?;
    if encoded.len() > 16 * 1024 * 1024 {
        return Err(BitrouterError::FileInput {
            status: 413,
            code: "execution_input_too_large",
        });
    }
    *request.body_mut() = Some(encoded.into());
    if protocol == Protocol::Messages {
        let mut versions = headers.get_all("anthropic-version").iter();
        let version = versions
            .next()
            .cloned()
            .unwrap_or_else(|| HeaderValue::from_static("2023-06-01"));
        if versions.next().is_some() {
            return Err(BitrouterError::bad_request("ambiguous Messages version"));
        }
        request.headers_mut().insert("anthropic-version", version);
    }
    Ok(())
}

/// Read the native parameters actually authenticated on the wire for continuation proofs.
pub(super) fn native_body(request: &Request, target: &RoutingTarget) -> Option<serde_json::Value> {
    let bytes = request.body()?.as_bytes()?;
    let mut value: serde_json::Value = serde_json::from_slice(bytes).ok()?;
    if target.executions.is_some() {
        return Some(value.get_mut("input")?.get_mut("body")?.take());
    }
    Some(value)
}

struct ReceiptLookup {
    endpoint: String,
    id: String,
    credential: String,
}

pub(super) struct Attachment {
    lookup: Arc<ReceiptLookup>,
    recover_on_drop: bool,
    remote_id: Option<Arc<RemoteExecutionId>>,
    protocol: Protocol,
    stream: bool,
}

/// The sender may be cancelled after the remote PUT is committed, even before headers arrive.
impl Drop for Attachment {
    fn drop(&mut self) {
        if self.recover_on_drop {
            tokio::spawn(Arc::clone(&self.lookup).recover());
        }
    }
}

fn refused_before_admission(status: u16, error: &Diagnostic) -> bool {
    error.valid()
        && error.attempt_id.is_none()
        && matches!(error.stage, Stage::Admission | Stage::RequestConversion)
        && matches!(
            (status, error.code.as_str()),
            (400, "invalid_request")
                | (401, "unauthorized")
                | (403, "forbidden")
                | (404, "execution_not_found")
                | (406, "sse_required")
                | (413, "payload_too_large")
                | (415, "unsupported_media_type")
                | (
                    422,
                    "unsupported_input"
                        | "protocol_not_allowed"
                        | "request_unrepresentable"
                        | "invalid_native_input"
                )
                | (429, "capacity_exceeded")
        )
}

impl Attachment {
    pub(super) fn for_request(
        request: &Request,
        target: &RoutingTarget,
        stream: bool,
        ctx: &PipelineContext,
    ) -> Result<Option<Self>> {
        if target.executions.is_none() {
            return Ok(None);
        }
        let id = request
            .url()
            .path_segments()
            .and_then(|mut s| s.next_back())
            .filter(|id| bitrouter_ai::executions::valid_id(id))
            .ok_or_else(|| BitrouterError::internal("missing admitted execution ID"))?
            .to_owned();
        let bearer = request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or_else(|| BitrouterError::internal("missing admitted execution authority"))?;
        let remote_id = ctx.extension::<RemoteExecutionId>();
        if let Some(remote) = &remote_id {
            remote.record(&id);
        }
        Ok(Some(Self {
            lookup: Arc::new(ReceiptLookup {
                endpoint: target.effective_api_base().to_owned(),
                credential: bearer.to_owned(),
                id,
            }),
            recover_on_drop: true,
            remote_id,
            protocol: protocol(target)?,
            stream,
        }))
    }

    pub(super) async fn extract(
        self,
        response: Response,
        cancellation: &tokio_util::sync::CancellationToken,
    ) -> Result<Response> {
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(BitrouterError::UpstreamUnavailable),
            result = self.open(response) => result,
        }
    }

    async fn open(mut self, response: Response) -> Result<Response> {
        let status = response.status();
        let json = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(';').next())
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"));
        let opened = match Submitted::from_response(
            response,
            &self.lookup.id,
            self.protocol,
            self.stream,
            &TransportOptions::default(),
        )
        .await
        {
            Ok(Submitted::Opened(opened)) => opened,
            Err(executions::Error::Service(error))
                if status.is_client_error() || status.is_server_error() =>
            {
                // Proxies can return errors after forwarding a PUT. Only a known protocol
                // refusal proves a new physical generation can be attempted elsewhere.
                if json
                    && error
                        .body
                        .as_ref()
                        .is_some_and(|e| refused_before_admission(error.status, &e.error))
                {
                    self.recover_on_drop = false;
                    if let Some(remote) = &self.remote_id {
                        remote.clear();
                    }
                }
                let mut result = http::Response::builder().status(status);
                if let Some(retry) = error.headers.get(header::RETRY_AFTER) {
                    result = result.header(header::RETRY_AFTER, retry);
                }
                let body = error
                    .body
                    .and_then(|body| serde_json::to_vec(&body).ok())
                    .unwrap_or_default();
                return result
                    .body(reqwest::Body::from(body))
                    .map(Response::from)
                    .map_err(|_| BitrouterError::internal("invalid Executions rejection"));
            }
            _ => {
                return Err(BitrouterError::UpstreamUnavailable);
            }
        };
        self.native_response(opened).await
    }

    async fn native_response(self, mut opened: Opened) -> Result<Response> {
        let (status, content_type, body) = if self.stream {
            let (mut sender, receiver) = mpsc::channel(1);
            tokio::spawn(async move {
                let mut next_sequence = 0u64;
                while let Some(event) = opened.next().await {
                    match event {
                        Ok(Event::Output(frame)) => {
                            if self.protocol == Protocol::Responses
                                && let OutputData::Json(body) = &frame.data
                            {
                                #[derive(serde::Deserialize)]
                                struct Sequence {
                                    sequence_number: u64,
                                }
                                if let Ok(sequence) =
                                    serde_json::from_str::<Sequence>(body.as_json())
                                {
                                    next_sequence = sequence.sequence_number.saturating_add(1);
                                }
                            }
                            let terminal = frame.terminal.is_some();
                            if sender.send(Ok(native_frame(frame))).await.is_err() || terminal {
                                break;
                            }
                        }
                        Ok(Event::ExecutionError(error)) => {
                            let (_, failure) =
                                relay_failure(self.protocol, &error.error, Some(next_sequence));
                            let name = if self.protocol == Protocol::ChatCompletions {
                                ""
                            } else {
                                "event: error\n"
                            };
                            let frame = Bytes::from(format!("{name}data: {failure}\n\n"));
                            let _ = sender.send(Ok(frame)).await;
                            break;
                        }
                        _ => {
                            let _ = sender
                                .send(Err(io::Error::other("incomplete execution stream")))
                                .await;
                            return;
                        }
                    }
                }
                drop(sender);
                self.drain(opened).await;
            });
            (
                StatusCode::OK,
                "text/event-stream",
                reqwest::Body::wrap_stream(receiver),
            )
        } else {
            let (status, body) = match opened.next().await {
                Some(Ok(Event::Output(Output {
                    data: OutputData::Json(body),
                    ..
                }))) => (StatusCode::OK, body.as_json().to_owned()),
                Some(Ok(Event::ExecutionError(error))) => {
                    let (status, body) = relay_failure(self.protocol, &error.error, None);
                    (status, body.to_string())
                }
                _ => return Err(BitrouterError::UpstreamUnavailable),
            };
            tokio::spawn(self.drain(opened));
            (status, "application/json", reqwest::Body::from(body))
        };
        http::Response::builder()
            .status(status)
            .header(header::CONTENT_TYPE, content_type)
            .body(body)
            .map(Response::from)
            .map_err(|_| BitrouterError::internal("could not build native execution response"))
    }
}

/// Render a sanitized remote terminal in the selected native hop protocol. A remote
/// acceptance retains its ID even if its provider rejected the request.
/// <https://platform.openai.com/docs/api-reference/responses-streaming/error>
/// <https://platform.claude.com/docs/en/api/errors>
fn relay_failure(
    protocol: Protocol,
    error: &Diagnostic,
    sequence: Option<u64>,
) -> (StatusCode, serde_json::Value) {
    let (status, code) = match (error.stage, error.code.as_str()) {
        (Stage::Upstream, "upstream_rate_limited") => {
            (StatusCode::TOO_MANY_REQUESTS, "rate_limit_error")
        }
        (Stage::Upstream, "upstream_rejected") => {
            (StatusCode::UNPROCESSABLE_ENTITY, "invalid_request_error")
        }
        (Stage::Upstream, "upstream_timeout" | "upstream_stall") => {
            (StatusCode::GATEWAY_TIMEOUT, "timeout")
        }
        (_, "conversion_internal_error") => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "conversion_internal_error",
        ),
        (Stage::ResponseConversion, "output_unrepresentable") => {
            (StatusCode::BAD_GATEWAY, "output_unrepresentable")
        }
        _ => (StatusCode::BAD_GATEWAY, "upstream_error"),
    };
    // Provider messages can contain account-bound state.
    let message = format!("The remote execution could not produce a model result ({code}).");
    let error_type = match status {
        StatusCode::TOO_MANY_REQUESTS => "rate_limit_error",
        StatusCode::UNPROCESSABLE_ENTITY => "invalid_request_error",
        _ => "api_error",
    };
    let body = match (protocol, sequence) {
        (Protocol::Messages, _) => {
            serde_json::json!({"type":"error","error":{"type":error_type,"message":message}})
        }
        (Protocol::Responses, Some(seq)) => {
            serde_json::json!({"type":"error","code":code,"message":message,"param":null,"sequence_number":seq})
        }
        _ => serde_json::json!({"error":{"type":"server_error","code":code,"message":message}}),
    };
    (status, body)
}

fn native_frame(output: Output) -> Bytes {
    let mut wire = String::new();
    if let Some(name) = output.event {
        wire.push_str(&format!("event: {name}\n"));
    }
    if let Some(id) = output.id {
        wire.push_str(&format!("id: {id}\n"));
    }
    let data = match &output.data {
        OutputData::Json(value) => value.as_json(),
        OutputData::Sentinel(_) => "[DONE]",
    };
    // https://html.spec.whatwg.org/multipage/server-sent-events.html#event-stream-interpretation
    // Bare CR, CRLF and LF are all SSE line endings. Prefix every physical line.
    let mut lines = data.split_inclusive(['\r', '\n']).peekable();
    while let Some(segment) = lines.next() {
        let line = segment.trim_end_matches(['\r', '\n']);
        if segment.ends_with('\r') && lines.peek() == Some(&"\n") {
            lines.next();
        }
        wire.push_str("data: ");
        wire.push_str(line);
        wire.push('\n');
    }
    wire.push('\n');
    Bytes::from(wire)
}

impl Attachment {
    async fn drain(mut self, mut opened: Opened) {
        while let Some(event) = opened.next().await {
            match event {
                Ok(Event::Receipt(receipt)) => {
                    tracing::info!(execution_id = %self.lookup.id, revision = receipt.revision, "received execution receipt")
                }
                Ok(Event::Output(_) | Event::ExecutionError(_)) => {} // The downstream receiver disconnected early.
                Ok(Event::SourceEvidence(_)) => return, // This relay never requests private source data.
                Err(_) => return,
            }
        }
        self.recover_on_drop = false; // The SDK verified receipt identity and EOF.
    }
}

impl ReceiptLookup {
    async fn recover(self: Arc<Self>) {
        // Recovery is read-only. A pending receipt can still be read later by ID or feed.
        let Ok(client) = GatewayClient::new(&self.endpoint, Some(&self.credential)) else {
            return;
        };
        let read = client.get_execution(&self.id);
        match tokio::time::timeout(std::time::Duration::from_secs(10), read).await {
            Ok(Ok(view)) => {
                tracing::info!(execution_id = %self.id, state = ?view.state, revision = view.receipt.map(|r| r.revision), "reconciled interrupted execution attachment")
            }
            _ => {
                tracing::warn!(execution_id = %self.id, "execution attachment incomplete; receipt lookup unavailable")
            }
        }
    }
}

#[cfg(test)]
mod tests;
