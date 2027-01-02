//! Upstream half of Responses WebSocket mode.
//!
//! A downstream WebSocket session lends each of its lanes one upstream
//! connection. Every turn is still rendered as a complete request. When its
//! input verifiably extends what that connection last processed, only the new
//! items are sent with the provider's own `previous_response_id`. Received
//! events are presented as the equivalent SSE response, so decoding, usage and
//! error classification stay with the HTTP path.
//! <https://developers.openai.com/api/docs/guides/websocket-mode>

use std::collections::{HashMap, HashSet};
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use reqwest::header::{self, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, StatusCode};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::{client::generate_key, derive_accept_key};
use tokio_tungstenite::tungstenite::protocol::{Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Bytes, Message};

use super::{StreamPartStream, parse_retry_after};
use crate::gateway::error::{BitrouterError, Result};
use crate::gateway::model::client::HttpTimeouts;
use crate::gateway::pipeline::types::RoutingTarget;
use crate::tenancy::admission::sessions::{Memory, Slot};
use crate::tenancy::admission::upstream::Place;
use crate::tenancy::executions::provenance;
use bitrouter_ai::conversion::admission::{ReasoningReplay, encrypted_content};
use bitrouter_ai::types::{ApiProtocol, FinishReason, Prompt, StreamPart, Usage};

/// Providers close a connection after 60 minutes. Stop reusing it earlier.
const MAX_AGE: Duration = Duration::from_secs(55 * 60);
const PING_INTERVAL: Duration = Duration::from_secs(30);
const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
/// A tenant's response is limited to this size over HTTP as well.
const MAX_TENANT_MESSAGE_BYTES: usize = 16 * 1024 * 1024;
const EVENT_BUFFER: usize = 32;
/// Sent by the official Codex client on both OpenAI and ChatGPT endpoints.
/// <https://github.com/openai/codex/blob/main/codex-rs/core/src/client.rs>
const BETA: HeaderValue = HeaderValue::from_static("responses_websockets=2026-02-06");
const LITE_HEADER: &str = "x-openai-internal-codex-responses-lite";
const LITE_METADATA: &str = "ws_request_header_x_openai_internal_codex_responses_lite";
/// Headers that identify one request rather than the connection carrying it.
const REQUEST_SCOPED: [&str; 3] = ["x-bitrouter-request-id", "traceparent", "tracestate"];

/// The public OpenAI error for a continuation this gateway cannot honor.
pub(crate) fn previous_response_not_found(id: Option<&str>) -> BitrouterError {
    let message = match id {
        Some(id) => format!("Previous response with id '{id}' not found."),
        None => "Previous response not found.".to_owned(),
    };
    BitrouterError::UpstreamBadRequest {
        error: json!({
            "type": "invalid_request_error",
            "code": "previous_response_not_found",
            "message": message,
            "param": "previous_response_id",
        }),
    }
}

/// Upstream connections owned by one downstream session, at most one per lane.
/// They are never shared with another caller.
#[derive(Default)]
pub(crate) struct Upstream {
    /// A tenant session's share of the connection and memory limits.
    tenant: Option<Arc<Slot>>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    idle: HashMap<Option<String>, Connection>,
    /// Endpoints that declined WebSocket mode during this session.
    declined: HashSet<String>,
    /// Which target produced each encrypted reasoning item of this session.
    reasoning: HashMap<provenance::Digest, Origin>,
}

/// The provider account and model that can decrypt a response's reasoning.
#[derive(Clone, PartialEq)]
pub(crate) struct Origin([u8; 32]);

impl Origin {
    pub(crate) fn of(target: &RoutingTarget) -> Option<Self> {
        (target.api_protocol == ApiProtocol::Responses).then(|| Self(Self::identity(target)))
    }

    /// The model, endpoint and credential behind a target of any protocol.
    pub(crate) fn identity(target: &RoutingTarget) -> [u8; 32] {
        let (base, key) = (
            target
                .api_base_override
                .as_ref()
                .unwrap_or(&target.api_base),
            target.api_key_override.as_ref().unwrap_or(&target.api_key),
        );
        fingerprint([
            target.api_protocol.as_str().as_bytes(),
            target.provider_name.as_bytes(),
            target.service_id.as_bytes(),
            target.account_label.as_deref().unwrap_or("").as_bytes(),
            base.as_bytes(),
            key.as_bytes(),
        ])
    }
}

impl Upstream {
    pub(crate) fn for_tenant(slot: Arc<Slot>) -> Self {
        Self {
            tenant: Some(slot),
            state: Mutex::default(),
        }
    }

    /// Close every connection that carries no turn.
    pub(crate) fn close_idle(&self) {
        self.state().idle.clear();
    }

    /// Return a lane's connection until its next turn.
    fn park(&self, lane: Option<String>, connection: Connection) {
        if let Some(place) = &connection.place {
            place.idle();
        }
        self.state().idle.insert(lane, connection);
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Remember the origin of a completed response's encrypted reasoning.
    pub(crate) fn record_reasoning(&self, output: &[Value], origin: &Origin) {
        let encrypted = output
            .iter()
            .filter(|item| item["type"] == "reasoning")
            .filter_map(encrypted_content);
        self.state()
            .reasoning
            .extend(encrypted.map(|content| (provenance::digest(content), origin.clone())));
    }
}

/// One turn of a WebSocket session, attached to its pipeline request.
pub(crate) struct Turn {
    pub(crate) upstream: Arc<Upstream>,
    pub(crate) lane: Option<String>,
    /// `false` prepares request state without producing output.
    pub(crate) generate: bool,
    /// Whether the complete input can be replayed on another connection.
    pub(crate) portable: bool,
}

impl Turn {
    pub(super) fn enabled(&self, target: &RoutingTarget, url: &reqwest::Url) -> bool {
        supports(target, url, self.upstream.tenant.is_some())
            && !self.upstream.state().declined.contains(url.as_str())
    }

    /// Replay encrypted reasoning only to the target that produced it in this
    /// session, and drop what no other target could read.
    pub(super) fn reasoning_replay(
        &self,
        target: &RoutingTarget,
        prompt: &mut Prompt,
    ) -> ReasoningReplay {
        let origin = Origin::of(target);
        let state = self.upstream.state();
        let proven =
            |content: &str| state.reasoning.get(&provenance::digest(content)) == origin.as_ref();
        provenance::project_proven(prompt, origin.is_some().then_some(&proven)).0
    }

    /// Resolve a turn that has to use HTTP. `generate: false` and continuation
    /// of provider-private reasoning exist only on a WebSocket connection.
    pub(super) fn over_http(&self) -> Result<Option<StreamPartStream>> {
        if !self.generate {
            return Ok(Some(prepared_only()));
        }
        if !self.portable {
            return Err(previous_response_not_found(None));
        }
        Ok(None)
    }

    /// Open the lane's connection for one rendered request without sending any
    /// of it. Until [`Self::send`], the turn is not an upstream attempt. A turn
    /// that is sent again keeps the time limits it started with. `authority`
    /// names the retained credential and target of a tenant, so replacing
    /// either never reuses a connection.
    pub(super) async fn open(
        &self,
        client: &reqwest::Client,
        timeouts: &HttpTimeouts,
        request: &reqwest::Request,
        body: &Value,
        authority: &[u8],
        started: Option<Wait>,
    ) -> Result<Opened> {
        let wait = started.unwrap_or_else(|| Wait {
            idle: timeouts.read,
            deadline: request
                .timeout()
                .and_then(|total| Instant::now().checked_add(*total)),
        });
        let create = Create::new(request, body, self.generate)?;
        let key = connection_key(request, authority);
        let idle = self.upstream.state().idle.remove(&self.lane);
        let reused = idle.filter(|connection| connection.key == key && connection.resume());
        let was_reused = reused.is_some();
        let mut connection = match reused {
            Some(connection) => connection,
            None => {
                let place = match &self.upstream.tenant {
                    Some(slot) => match slot.connect() {
                        Some(place) => Some(place),
                        None => return Ok(Opened::Http),
                    },
                    None => None,
                };
                let tenant = place.is_some();
                match connect(client, timeouts, request, key, place).await? {
                    Handshake::Open(connection) => connection,
                    // Only an admitted send may decide a tenant's turn.
                    Handshake::Rejected(_) if tenant => return Ok(Opened::Http),
                    Handshake::Rejected(response) => return Ok(Opened::Rejected(response)),
                    Handshake::Declined => {
                        self.upstream
                            .state()
                            .declined
                            .insert(request.url().as_str().to_owned());
                        return Ok(Opened::Http);
                    }
                }
            }
        };
        let continuation = connection
            .last
            .take()
            .filter(|_| !create.explicit_parent)
            .and_then(|last| last.extend(&create.model, &create.items));
        if continuation.is_none() && !self.portable && !create.explicit_parent {
            return Err(previous_response_not_found(None));
        }
        Ok(Opened::Ready(Box::new(Ready {
            incremental: continuation.is_some(),
            payload: create.payload(continuation),
            input: (!create.explicit_parent).then(|| create.items.iter().map(digest).collect()),
            model: create.model,
            connection,
            reused: was_reused,
            wait,
        })))
    }

    /// Send an opened turn once.
    pub(super) async fn send(&self, ready: Ready) -> Result<Delivery> {
        let Ready {
            connection,
            reused,
            incremental,
            payload,
            model,
            input,
            wait,
        } = ready;
        // A tenant's events are not buffered beyond the one being delivered.
        let buffer = if connection.place.is_some() {
            1
        } else {
            EVENT_BUFFER
        };
        let (sender, mut events) = mpsc::channel(buffer);
        let (writing, started) = oneshot::channel();
        let command = Command {
            payload,
            writing,
            events: sender,
        };
        if connection.commands.send(command).await.is_err() || started.await.is_err() {
            // The connection ended before any of the request was written.
            return if reused {
                Ok(Delivery::Unaccepted {
                    wait,
                    rejection: None,
                })
            } else {
                Err(disconnected())
            };
        }
        // Provider-specific notices can precede the response lifecycle.
        let mut opening = Vec::new();
        let mut received = 0;
        let failure = loop {
            let text = wait.next(&mut events).await?.ok_or_else(disconnected)?;
            received += text.len();
            if received > message_limit(&connection.place) {
                return Err(BitrouterError::UpstreamInvalidResponse {
                    message: "upstream sent too many events before the response started".into(),
                    usage: None,
                });
            }
            match Event::parse(&text).kind.as_str() {
                "error" => break text,
                kind => {
                    let started = kind.starts_with("response.");
                    opening.push(text);
                    if started {
                        let lease = Lease {
                            upstream: self.upstream.clone(),
                            lane: self.lane.clone(),
                            connection,
                            model,
                            input,
                        };
                        let response = event_stream(lease, opening, events, wait);
                        return Ok(Delivery::Response(response));
                    }
                }
            }
        };
        let failure = serde_json::from_str::<Value>(&failure).unwrap_or_default();
        let code = failure["error"]["code"].as_str().unwrap_or_default();
        let rejection = Rejection {
            status: reported_status(&failure).map(|status| status.as_u16()),
            response: error_response(&failure),
        };
        // These rejections prove that no generation was accepted.
        if reused
            && (code == "websocket_connection_limit_reached"
                || (incremental && code == "previous_response_not_found"))
        {
            return Ok(Delivery::Unaccepted {
                wait,
                rejection: Some(rejection),
            });
        }
        if code != "websocket_connection_limit_reached" {
            self.upstream.park(self.lane.clone(), connection);
        }
        Ok(Delivery::Rejected(rejection))
    }
}

/// Result of preparing a turn before any of it is sent.
pub(super) enum Opened {
    Ready(Box<Ready>),
    /// The provider's answer to the handshake.
    Rejected(reqwest::Response),
    /// No connection is available, so the request may use HTTP.
    Http,
}

/// Result of sending a turn once.
pub(super) enum Delivery {
    /// The response started.
    Response(reqwest::Response),
    Rejected(Rejection),
    /// The provider provably accepted none of the turn, so it may be opened and
    /// sent again within the same time limits. Without a rejection, none of it
    /// was written.
    Unaccepted {
        wait: Wait,
        rejection: Option<Rejection>,
    },
}

/// An `error` event that arrived instead of a response.
pub(super) struct Rejection {
    /// The equivalent HTTP response. Its status may be inferred.
    pub(super) response: reqwest::Response,
    /// The status the event itself reported.
    pub(super) status: Option<u16>,
}

/// A turn bound to an open connection.
pub(super) struct Ready {
    connection: Connection,
    reused: bool,
    /// Whether the payload relies on state held by the connection.
    incremental: bool,
    payload: String,
    model: String,
    /// Absent when an explicit parent adds context this side never saw.
    input: Option<Vec<[u8; 32]>>,
    wait: Wait,
}

/// Explicit configuration wins. Otherwise only the endpoints whose operators
/// document WebSocket mode use it; compatible third parties must opt in.
fn supports(target: &RoutingTarget, url: &reqwest::Url, tenant: bool) -> bool {
    let compatibility = &target.compatibility.responses;
    target.api_protocol == ApiProtocol::Responses
        && target.executions.is_none()
        && !compatibility.stateless
        && compatibility.websocket.unwrap_or_else(|| {
            match (target.provider_name.as_str(), url.host_str()) {
                ("openai", Some("api.openai.com")) => true,
                ("openai-codex", Some("chatgpt.com")) => !tenant,
                _ => false,
            }
        })
}

pub(super) fn disconnected() -> BitrouterError {
    // Acceptance is unknown, so this turn must not be sent again.
    BitrouterError::Upstream {
        status: 502,
        message: "upstream WebSocket closed before the response started".into(),
    }
}

#[derive(Clone, Copy)]
pub(super) struct Wait {
    idle: Duration,
    deadline: Option<Instant>,
}

impl Wait {
    async fn next(&self, events: &mut mpsc::Receiver<String>) -> Result<Option<String>> {
        let idle = Instant::now() + self.idle;
        let until = self.deadline.map_or(idle, |deadline| deadline.min(idle));
        tokio::time::timeout_at(until, events.recv())
            .await
            .map_err(|_| BitrouterError::UpstreamTimeout)
    }
}

/// A complete `response.create` whose input can still be narrowed.
struct Create {
    fields: Map<String, Value>,
    items: Vec<Value>,
    model: String,
    explicit_parent: bool,
}

impl Create {
    fn new(request: &reqwest::Request, body: &Value, generate: bool) -> Result<Self> {
        let mut fields = body
            .as_object()
            .cloned()
            .ok_or_else(|| BitrouterError::internal("Responses request body must be an object"))?;
        // The transport replaces both fields.
        fields.remove("stream");
        fields.remove("background");
        fields.insert("type".into(), "response.create".into());
        if !generate {
            fields.insert("generate".into(), false.into());
        }
        if request.headers().contains_key(LITE_HEADER) {
            // Per-request Codex headers travel as metadata on a shared connection.
            let metadata = fields
                .entry("client_metadata")
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(metadata) = metadata.as_object_mut() {
                metadata.insert(LITE_METADATA.into(), "true".into());
            }
        }
        let items = match fields.remove("input") {
            Some(Value::Array(items)) => items,
            _ => {
                return Err(BitrouterError::internal(
                    "rendered Responses input is not an array",
                ));
            }
        };
        Ok(Self {
            model: fields
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            explicit_parent: ["previous_response_id", "conversation"]
                .iter()
                .any(|field| fields.get(*field).is_some_and(|value| !value.is_null())),
            fields,
            items,
        })
    }

    fn payload(&self, continuation: Option<Continuation>) -> String {
        let mut fields = self.fields.clone();
        let items = match continuation {
            Some(continuation) => {
                fields.insert("previous_response_id".into(), continuation.parent.into());
                &self.items[continuation.sent..]
            }
            None => &self.items[..],
        };
        fields.insert("input".into(), Value::Array(items.to_vec()));
        Value::Object(fields).to_string()
    }
}

/// What a connection's latest response already contains.
struct Processed {
    response_id: String,
    model: String,
    input: Vec<[u8; 32]>,
    output: Vec<Value>,
    /// Charges `output` to the tenant that keeps it.
    _memory: Option<Memory>,
}

struct Continuation {
    parent: String,
    /// Number of leading input items the provider already holds.
    sent: usize,
}

impl Processed {
    /// Prove that `items` starts with the processed input followed by the
    /// output the provider returned. Any difference requires a full request.
    fn extend(self, model: &str, items: &[Value]) -> Option<Continuation> {
        if self.model != model
            || items.len() < self.input.len()
            || !self
                .input
                .iter()
                .zip(items)
                .all(|(processed, item)| *processed == digest(item))
        {
            return None;
        }
        let mut sent = self.input.len();
        for output in &self.output {
            if items.get(sent).is_some_and(|item| same_item(output, item)) {
                sent += 1;
            } else if output["type"] != "reasoning" || portable_reasoning(output) {
                return None;
            }
            // Reasoning only the provider can read may be absent from replay.
        }
        Some(Continuation {
            parent: self.response_id,
            sent,
        })
    }
}

/// The parts of a response that only prepares request state.
pub(crate) fn prepared_only() -> StreamPartStream {
    Box::pin(futures::stream::iter([
        Ok(StreamPart::Usage {
            usage: Usage::default(),
        }),
        Ok(StreamPart::Finish {
            reason: FinishReason::Stop,
        }),
    ]))
}

/// Whether a reasoning item carries its own content, rather than naming state
/// held by the provider.
pub(crate) fn portable_reasoning(item: &Value) -> bool {
    encrypted_content(item).is_some()
        || item["content"].as_array().is_some_and(|parts| {
            parts
                .iter()
                .any(|part| part["text"].as_str().is_some_and(|text| !text.is_empty()))
        })
}

fn digest(item: &Value) -> [u8; 32] {
    Sha256::digest(item.to_string().as_bytes()).into()
}

fn item_type(item: &Value) -> &str {
    item["type"].as_str().unwrap_or("message")
}

/// Compare a provider output item with its rendered replay. Rendering may omit
/// identifiers, status and annotations, but never the meaning of an item.
fn same_item(output: &Value, replay: &Value) -> bool {
    if item_type(output) != item_type(replay) {
        return false;
    }
    match item_type(output) {
        "message" => {
            replay["role"] == "assistant"
                && message_text(output).is_some_and(|text| Some(text) == message_text(replay))
        }
        "reasoning" => {
            if output["encrypted_content"].is_string() {
                output["encrypted_content"] == replay["encrypted_content"]
            } else {
                output["id"].is_string() && output["id"] == replay["id"]
            }
        }
        _ => {
            let (Some(output), Some(replay)) = (output.as_object(), replay.as_object()) else {
                return false;
            };
            let ignored = |field: &str| matches!(field, "id" | "status");
            output
                .iter()
                .filter(|(field, value)| !ignored(field) && !value.is_null())
                .all(|(field, value)| {
                    replay
                        .get(field)
                        .is_some_and(|replay| same_value(field, value, replay))
                })
                && replay.iter().all(|(field, value)| {
                    ignored(field) || value.is_null() || output.contains_key(field)
                })
        }
    }
}

fn same_value(field: &str, output: &Value, replay: &Value) -> bool {
    if output == replay {
        return true;
    }
    // Function arguments are JSON inside a string; whitespace carries no meaning.
    let parse = |value: &Value| {
        value
            .as_str()
            .and_then(|text| serde_json::from_str::<Value>(text).ok())
    };
    field == "arguments" && parse(output).is_some_and(|value| Some(value) == parse(replay))
}

fn message_text(item: &Value) -> Option<String> {
    match &item["content"] {
        Value::String(text) => Some(text.clone()),
        Value::Array(parts) => parts
            .iter()
            .map(|part| part["text"].as_str().or_else(|| part["refusal"].as_str()))
            .collect(),
        _ => None,
    }
}

struct Event {
    kind: String,
}

impl Event {
    /// Read only the type; an unreadable event is left to the decoder.
    fn parse(text: &str) -> Self {
        #[derive(serde::Deserialize)]
        struct Kind {
            #[serde(rename = "type")]
            kind: String,
        }
        Self {
            kind: serde_json::from_str::<Kind>(text).map_or_else(|_| String::new(), |k| k.kind),
        }
    }

    fn is_terminal(&self) -> bool {
        matches!(
            self.kind.as_str(),
            "response.completed" | "response.incomplete" | "response.failed" | "error"
        )
    }
}

/// A connection in use, with the evidence needed to continue it later.
struct Lease {
    upstream: Arc<Upstream>,
    lane: Option<String>,
    connection: Connection,
    model: String,
    /// Absent when an explicit parent adds context this side never saw.
    input: Option<Vec<[u8; 32]>>,
}

impl Lease {
    /// Return the idle connection to its lane. Only a successful response
    /// remains in the provider's connection-local cache.
    fn finish(mut self, terminal: &str, mut done: Vec<Value>) {
        let terminal = serde_json::from_str::<Value>(terminal).unwrap_or_default();
        self.connection.last = matches!(
            terminal["type"].as_str(),
            Some("response.completed" | "response.incomplete")
        )
        .then(|| {
            let response = &terminal["response"];
            // Codex Lite sends complete items only in `output_item.done`.
            if let Some(output) = response["output"]
                .as_array()
                .filter(|items| !items.is_empty())
            {
                done.clone_from(output);
            }
            // Without memory for the output, the next turn sends its full input.
            let memory = match &self.upstream.tenant {
                Some(slot) => {
                    let bytes = done.iter().map(|item| item.to_string().len()).sum();
                    Some(slot.reserve(bytes).ok()?)
                }
                None => None,
            };
            Some(Processed {
                response_id: response["id"].as_str()?.to_owned(),
                model: self.model,
                input: self.input?,
                output: done,
                _memory: memory,
            })
        })
        .flatten();
        self.upstream.park(self.lane, self.connection);
    }
}

fn sse(text: &str) -> io::Result<Vec<u8>> {
    bitrouter_ai::conversion::wire::Frame::Event {
        event: None,
        id: None,
        data: text,
    }
    .encode(MAX_MESSAGE_BYTES + EVENT_BUFFER)
    .map(String::into_bytes)
    .map_err(io::Error::other)
}

/// Present the connection's events as the SSE response the decoder expects.
/// Dropping the body before its terminal event closes the connection, which is
/// the only cancellation WebSocket mode offers.
fn event_stream(
    lease: Lease,
    opening: Vec<String>,
    mut events: mpsc::Receiver<String>,
    wait: Wait,
) -> reqwest::Response {
    let body = async_stream::try_stream! {
        let mut done = Vec::new();
        let mut opening = opening.into_iter();
        loop {
            let text = match opening.next() {
                Some(text) => text,
                None => match wait.next(&mut events).await {
                    Ok(Some(text)) => text,
                    Ok(None) => Err(io::Error::from(io::ErrorKind::UnexpectedEof))?,
                    Err(_) => Err(io::Error::from(io::ErrorKind::TimedOut))?,
                },
            };
            let event = Event::parse(&text);
            let frame = sse(&text)?;
            if event.is_terminal() {
                lease.finish(&text, done);
                yield frame;
                return;
            }
            if event.kind == "response.output_item.done"
                && let Ok(mut event) = serde_json::from_str::<Value>(&text)
            {
                done.push(event["item"].take());
            }
            yield frame;
        }
    };
    let body: std::pin::Pin<Box<dyn futures_core::Stream<Item = io::Result<Vec<u8>>> + Send>> =
        Box::pin(body);
    let mut response = http::Response::new(reqwest::Body::wrap_stream(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    response.into()
}

/// The HTTP status an `error` event names.
fn reported_status(event: &Value) -> Option<StatusCode> {
    ["status", "status_code"]
        .iter()
        .find_map(|field| event[*field].as_u64())
        .and_then(|status| u16::try_from(status).ok())
        .and_then(|status| StatusCode::from_u16(status).ok())
        .filter(|status| status.is_client_error() || status.is_server_error())
}

/// Recover the HTTP response equivalent to a rejected `response.create`.
fn error_response(event: &Value) -> reqwest::Response {
    let error = &event["error"];
    let status = reported_status(event).unwrap_or(if error["code"] == "rate_limit_exceeded" {
        StatusCode::TOO_MANY_REQUESTS
    } else if error["type"] == "invalid_request_error" {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::BAD_GATEWAY
    });
    let retry_after = [&error["headers"], &event["headers"]]
        .into_iter()
        .filter_map(Value::as_object)
        .flatten()
        .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
        .and_then(|(_, value)| match value {
            Value::String(value) => HeaderValue::from_str(value).ok(),
            Value::Number(value) => HeaderValue::from_str(&value.to_string()).ok(),
            _ => None,
        })
        .filter(|value| parse_retry_after(Some(value)).is_some());
    let mut response = http::Response::new(json!({"error": error}).to_string());
    *response.status_mut() = status;
    if let Some(value) = retry_after {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response.into()
}

/// Identify the account and settings a connection was opened with. A refreshed
/// credential or another target therefore never reuses it.
fn connection_key(request: &reqwest::Request, authority: &[u8]) -> [u8; 32] {
    fingerprint(
        [authority, request.url().as_str().as_bytes()]
            .into_iter()
            .chain(
                connection_headers(request)
                    .flat_map(|(name, value)| [name.as_str().as_bytes(), value.as_bytes()]),
            ),
    )
}

fn fingerprint<'a>(parts: impl IntoIterator<Item = &'a [u8]>) -> [u8; 32] {
    let mut hash = Sha256::new();
    for part in parts {
        hash.update((part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    hash.finalize().into()
}

fn connection_headers(
    request: &reqwest::Request,
) -> impl Iterator<Item = (&HeaderName, &HeaderValue)> {
    request.headers().iter().filter(|(name, _)| {
        ![header::ACCEPT, header::CONTENT_LENGTH, header::CONTENT_TYPE].contains(name)
            && name.as_str() != LITE_HEADER
            && !REQUEST_SCOPED.contains(&name.as_str())
    })
}

struct Command {
    payload: String,
    /// Signalled when the payload is about to reach the provider.
    writing: oneshot::Sender<()>,
    events: mpsc::Sender<String>,
}

struct Connection {
    key: [u8; 32],
    opened: Instant,
    commands: mpsc::Sender<Command>,
    last: Option<Processed>,
    /// Counts a tenant's connection until it closes.
    place: Option<Place>,
}

impl Connection {
    /// Take an idle connection for its next turn, unless it ended.
    fn resume(&self) -> bool {
        !self.commands.is_closed()
            && self.opened.elapsed() < MAX_AGE
            && self.place.as_ref().is_none_or(Place::resume)
    }
}

fn message_limit(tenant: &Option<Place>) -> usize {
    match tenant {
        Some(_) => MAX_TENANT_MESSAGE_BYTES,
        None => MAX_MESSAGE_BYTES,
    }
}

enum Handshake {
    Open(Connection),
    /// Authentication and rate limits have the same meaning as over HTTP.
    Rejected(reqwest::Response),
    Declined,
}

async fn connect(
    client: &reqwest::Client,
    timeouts: &HttpTimeouts,
    request: &reqwest::Request,
    key: [u8; 32],
    place: Option<Place>,
) -> Result<Handshake> {
    let nonce = generate_key();
    let mut upgrade = reqwest::Request::new(Method::GET, request.url().clone());
    let mut headers = HeaderMap::new();
    for (name, value) in connection_headers(request) {
        headers.append(name.clone(), value.clone());
    }
    headers.append(HeaderName::from_static("openai-beta"), BETA);
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(
        header::SEC_WEBSOCKET_VERSION,
        HeaderValue::from_static("13"),
    );
    headers.insert(
        header::SEC_WEBSOCKET_KEY,
        HeaderValue::from_str(&nonce)
            .map_err(|error| BitrouterError::internal(format!("WebSocket key: {error}")))?,
    );
    *upgrade.headers_mut() = headers;
    let opened = tokio::time::timeout(timeouts.connect, async {
        let response = client.execute(upgrade).await?;
        let status = response.status();
        let accepted = response
            .headers()
            .get(header::SEC_WEBSOCKET_ACCEPT)
            .is_some_and(|value| {
                value.as_bytes() == derive_accept_key(nonce.as_bytes()).as_bytes()
            });
        if status == StatusCode::SWITCHING_PROTOCOLS && accepted {
            return response.upgrade().await.map(Ok);
        }
        Ok(Err(response))
    })
    .await;
    let reason = match opened {
        Ok(Ok(Ok(upgraded))) => {
            let limit = message_limit(&place);
            let config = WebSocketConfig::default()
                .max_message_size(Some(limit))
                .max_frame_size(Some(limit));
            let socket =
                WebSocketStream::from_raw_socket(upgraded, Role::Client, Some(config)).await;
            let (commands, receiver) = mpsc::channel(1);
            let held = place.clone();
            tokio::spawn(async move {
                let evicted = async {
                    match &held {
                        Some(place) => place.evicted().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    () = drive(socket, receiver) => {}
                    () = evicted => {}
                }
            });
            return Ok(Handshake::Open(Connection {
                key,
                opened: Instant::now(),
                commands,
                last: None,
                place,
            }));
        }
        Ok(Ok(Err(response)))
            if matches!(
                response.status(),
                StatusCode::UNAUTHORIZED | StatusCode::TOO_MANY_REQUESTS
            ) =>
        {
            return Ok(Handshake::Rejected(response));
        }
        Ok(Ok(Err(response))) => format!("HTTP {}", response.status().as_u16()),
        Ok(Err(error)) => error.without_url().to_string(),
        Err(_) => "timed out".to_owned(),
    };
    tracing::warn!(
        host = request.url().host_str(),
        reason,
        "upstream declined Responses WebSocket mode; using HTTP for this session"
    );
    Ok(Handshake::Declined)
}

/// Own one socket. Reading continues while idle, so keepalives are answered and
/// a close is noticed before the next turn is sent.
async fn drive(
    mut socket: WebSocketStream<reqwest::Upgraded>,
    mut commands: mpsc::Receiver<Command>,
) {
    let mut ping = tokio::time::interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut active: Option<mpsc::Sender<String>> = None;
    loop {
        let abandoned = async {
            match &active {
                Some(events) => events.closed().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            command = commands.recv(), if active.is_none() => {
                let Some(command) = command else { break };
                if command.writing.send(()).is_err() {
                    break;
                }
                // A provider that stops reading must not outlive its turn.
                tokio::select! {
                    sent = socket.send(Message::Text(command.payload.into())) => {
                        if sent.is_err() {
                            return;
                        }
                    }
                    () = command.events.closed() => return,
                }
                active = Some(command.events);
            }
            message = socket.next() => match message {
                Some(Ok(Message::Text(text))) => {
                    let Some(events) = &active else { continue };
                    let terminal = Event::parse(&text).is_terminal();
                    if events.send(text.to_string()).await.is_err() {
                        break;
                    }
                    if terminal {
                        active = None;
                    }
                }
                Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                Some(Ok(_)) => {}
            },
            () = abandoned => break,
            _ = ping.tick() => {
                if socket.send(Message::Ping(Bytes::new())).await.is_err() {
                    return;
                }
            }
        }
    }
    let _ = socket.close(None).await;
}

#[cfg(test)]
mod tests;
