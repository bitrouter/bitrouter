//! Native HTTP facade for a fixed Core Executions endpoint.
//! Wire contract: specs/protocol/executions/README.md, "Relaying to a client".

use std::{io, net::SocketAddr};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, State, rejection::JsonRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use bitrouter_ai::executions::{
    Input, NativeObject, Output, OutputData, Protocol, Routing, Submission,
};
use bitrouter_sdk::gateway::{
    GatewayClient,
    executions::{Error, Event, MessagesHeaders, Opened, Submitted},
};
use futures::{SinkExt, StreamExt, channel::mpsc};
use serde::Deserialize;
use uuid::Uuid;

#[derive(Clone)]
struct Relay {
    client: GatewayClient,
    routing: Option<Routing>,
}

pub(crate) async fn serve(
    upstream: &str,
    listen: SocketAddr,
    deployment: Option<String>,
) -> anyhow::Result<()> {
    let client = GatewayClient::new(upstream, None)?;
    let routes = router(Relay {
        client,
        routing: deployment.map(|target| Routing::Targets {
            targets: vec![target],
        }),
    });
    let listener = tokio::net::TcpListener::bind(listen).await?;
    axum::serve(listener, routes).await?;
    Ok(())
}

fn router(relay: Relay) -> Router {
    Router::new()
        .route("/health", get(|| async { StatusCode::OK }))
        .route("/v1/responses", post(responses))
        .route("/v1/messages", post(messages))
        .route("/v1/chat/completions", post(chat))
        .layer(DefaultBodyLimit::max(super::http::MAX_BODY_BYTES))
        .with_state(relay)
}

async fn responses(
    State(relay_state): State<Relay>,
    headers: HeaderMap,
    body: Result<Json<NativeObject>, JsonRejection>,
) -> Response {
    relay(relay_state, headers, Protocol::Responses, body).await
}
async fn messages(
    State(relay_state): State<Relay>,
    headers: HeaderMap,
    body: Result<Json<NativeObject>, JsonRejection>,
) -> Response {
    relay(relay_state, headers, Protocol::Messages, body).await
}
async fn chat(
    State(relay_state): State<Relay>,
    headers: HeaderMap,
    body: Result<Json<NativeObject>, JsonRejection>,
) -> Response {
    relay(relay_state, headers, Protocol::ChatCompletions, body).await
}

fn one<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, StatusCode> {
    let mut values = headers.get_all(name).iter();
    let first = values
        .next()
        .map(HeaderValue::to_str)
        .transpose()
        .map_err(|_| StatusCode::BAD_REQUEST)?;
    if values.next().is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    Ok(first)
}

fn credential(headers: &HeaderMap) -> Result<&str, StatusCode> {
    let key = one(headers, "x-api-key")?;
    let bearer = one(headers, "authorization")?
        .map(|auth| {
            auth.split_once(' ')
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
                .map(|(_, token)| token)
                .ok_or(StatusCode::UNAUTHORIZED)
        })
        .transpose()?;
    match (key, bearer) {
        (Some(key), Some(token)) if key != token => Err(StatusCode::BAD_REQUEST),
        (Some(token), _) | (_, Some(token)) if !token.is_empty() => Ok(token),
        _ => Err(StatusCode::UNAUTHORIZED),
    }
}

fn failure(protocol: Protocol, status: StatusCode) -> Response {
    let message = status
        .canonical_reason()
        .unwrap_or("Upstream request failed");
    let error = if protocol == Protocol::Messages {
        serde_json::json!({"type":"error","error":{"type":"api_error","message":message}})
    } else {
        serde_json::json!({"error":{"type":"api_error","message":message}})
    };
    (status, Json(error)).into_response()
}

async fn relay(
    state: Relay,
    headers: HeaderMap,
    protocol: Protocol,
    body: Result<Json<NativeObject>, JsonRejection>,
) -> Response {
    let body = match body {
        Ok(Json(body)) => body,
        Err(error) => return failure(protocol, error.status()),
    };
    #[derive(Deserialize)]
    struct Mode {
        #[serde(default)]
        stream: bool,
    }
    let Ok(Mode { stream }) = serde_json::from_str(body.as_json()) else {
        return failure(protocol, StatusCode::BAD_REQUEST);
    };
    if crate::tenancy::http::retired_execution_headers(&headers)
        || (protocol == Protocol::Responses && headers.contains_key("bitrouter-beta"))
    {
        return failure(protocol, StatusCode::BAD_REQUEST);
    }
    let token = match credential(&headers) {
        Ok(token) => token,
        Err(status) => return failure(protocol, status),
    };
    let messages = if protocol == Protocol::Messages {
        let Ok(version) = one(&headers, "anthropic-version") else {
            return failure(protocol, StatusCode::BAD_REQUEST);
        };
        let beta = headers
            .get_all("anthropic-beta")
            .iter()
            .map(|v| v.to_str().map(str::to_owned))
            .collect::<Result<_, _>>();
        let Ok(beta) = beta else {
            return failure(protocol, StatusCode::BAD_REQUEST);
        };
        Some(MessagesHeaders {
            version: version.map(str::to_owned),
            beta,
        })
    } else {
        None
    };
    let id = Uuid::new_v4().to_string();
    let submission = Submission {
        spec_version: Default::default(),
        routing: state.routing,
        limits: None,
        input: Input { protocol, body },
    };
    let mut response = match state
        .client
        .put_execution_as(&id, &submission, messages.as_ref(), token)
        .await
    {
        Ok(Submitted::Opened(opened)) => {
            native_response(
                opened,
                stream,
                protocol,
                Attachment {
                    client: state.client,
                    id: id.clone(),
                    credential: token.to_owned(),
                },
            )
            .await
        }
        Ok(Submitted::Existing) => failure(protocol, StatusCode::CONFLICT),
        Err(Error::Service(error)) => failure(
            protocol,
            StatusCode::from_u16(error.status)
                .ok()
                .filter(|s| s.is_client_error() || s.is_server_error())
                .unwrap_or(StatusCode::BAD_GATEWAY),
        ),
        Err(Error::Client(_)) => failure(protocol, StatusCode::BAD_GATEWAY),
    };
    if let Ok(header) = HeaderValue::from_str(&id) {
        response
            .headers_mut()
            .insert("bitrouter-execution-id", header);
    }
    response
}

// The SDK validates event names, native terminals, receipt identity and EOF. Finish
// the native response at terminal output, then keep reading on the original stream.
async fn native_response(
    mut opened: Opened,
    stream: bool,
    protocol: Protocol,
    attachment: Attachment,
) -> Response {
    if !stream {
        let Some(Ok(Event::Output(Output {
            data: OutputData::Json(body),
            ..
        }))) = opened.next().await
        else {
            tokio::spawn(attachment.recover());
            return failure(protocol, StatusCode::BAD_GATEWAY);
        };
        tracing::debug!(execution_id = %attachment.id, "returning native JSON terminal");
        tokio::spawn(attachment.drain(opened));
        return (
            [(header::CONTENT_TYPE, "application/json")],
            body.as_json().to_owned(),
        )
            .into_response();
    }
    let (mut sender, receiver) = mpsc::channel(1);
    tokio::spawn(async move {
        while let Some(event) = opened.next().await {
            let Ok(Event::Output(frame)) = event else {
                // The downstream may already have disconnected.
                let _ = sender
                    .send(Err(io::Error::other("incomplete execution stream")))
                    .await;
                drop(sender);
                attachment.recover().await;
                return;
            };
            let terminal = frame.terminal.is_some();
            let sent = sender.send(Ok(native_frame(frame))).await;
            if sent.is_err() {
                tracing::info!(execution_id = %attachment.id, "native response receiver disconnected");
                break;
            }
            if terminal {
                tracing::debug!(execution_id = %attachment.id, "forwarded native terminal to response body");
                break;
            }
        }
        drop(sender);
        attachment.drain(opened).await;
    });
    (
        [
            (header::CONTENT_TYPE, "text/event-stream"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        Body::from_stream(receiver),
    )
        .into_response()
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

// Keep the receipt reader and its authority alive after finishing the native body.
struct Attachment {
    client: GatewayClient,
    id: String,
    credential: String,
}

impl Attachment {
    async fn drain(self, mut opened: Opened) {
        while let Some(event) = opened.next().await {
            match event {
                Ok(Event::Receipt(receipt)) => {
                    tracing::info!(execution_id = %self.id, revision = receipt.revision, "received execution receipt")
                }
                Ok(Event::Output(_)) => {} // The downstream receiver disconnected early.
                Err(_) => {
                    self.recover().await;
                    return;
                }
            }
        }
    }

    async fn recover(self) {
        // Recovery is read-only. A pending receipt can still be read later by ID or feed.
        let read = self.client.get_execution_as(&self.id, &self.credential);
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
