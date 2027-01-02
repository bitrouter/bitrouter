//! Responses WebSocket mode: `response.create` events on `/v1/responses`.
//!
//! Every event is an independent pipeline request with its own identity,
//! authorization and settlement. The connection adds ordered lanes and keeps
//! each lane's latest response in memory, so continuation works without storage
//! and with any upstream protocol. A tenant's turn runs exactly like its HTTP
//! request, with its own authentication, admission and receipt.
//! <https://developers.openai.com/api/docs/guides/websocket-mode>

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::extract::State;
use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bitrouter_ai::conversion::protocol::messages::MessagesDialect;
use bitrouter_ai::conversion::stream::SseFrame;
use bitrouter_ai::conversion::wire;
use bitrouter_ai::tenancy::operation::ErrorCode;
use bitrouter_ai::types::ApiProtocol;
use eventsource_stream::Eventsource;
use futures::stream::BoxStream;
use futures::{SinkExt, Stream, StreamExt};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use super::{
    AppState, BITROUTER_REQUEST_ID_HEADER, MAX_BODY_BYTES, MAX_INFERENCE_BODY_BYTES,
    stored_responses,
};
use crate::gateway::error::{BitrouterError, status_error_type};
use crate::gateway::pipeline::execution::PreparedStreamPart;
use crate::gateway::pipeline::executor::responses_ws::{
    Turn, Upstream, portable_reasoning, prepared_only, previous_response_not_found,
};
use crate::tenancy::admission::sessions::Memory;
use crate::tenancy::error::Failure;
use crate::tenancy::sessions::Session as Tenant;

const MAX_ACTIVE: usize = 16;
const MAX_NAMED_LANES: usize = 32;
const MAX_STREAM_ID_BYTES: usize = 256;
/// Beyond this backlog the connection stops reading until a turn starts.
const MAX_QUEUED: usize = 64;
const MAX_HISTORY_BYTES: usize = 128 * 1024 * 1024;
const LIFETIME: Duration = Duration::from_secs(60 * 60);
const PING_INTERVAL: Duration = Duration::from_secs(30);
/// A client that stops reading for this long releases its turns.
const SEND_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const OUTPUT_BUFFER: usize = 64;

/// The WebSocket sessions of one server, drained before its settlements.
#[derive(Clone, Default)]
pub struct Sessions {
    open: TaskTracker,
    closing: CancellationToken,
}

impl Sessions {
    /// Refuse further turns. Active turns finish, as in an HTTP drain.
    pub(super) fn close(&self) {
        self.closing.cancel();
        self.open.close();
    }

    pub(super) async fn finished(&self) {
        self.open.wait().await;
    }
}

pub(super) async fn upgrade(
    State(state): State<AppState>,
    Extension(sessions): Extension<Sessions>,
    stored: Option<Extension<Arc<stored_responses::Service>>>,
    tenant: Option<Extension<Tenant>>,
    mut headers: HeaderMap,
    upgrade: std::result::Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    let upgrade = match upgrade {
        Ok(upgrade) => upgrade,
        Err(rejection) => return rejection.into_response(),
    };
    if headers.contains_key("bitrouter-beta") {
        return BitrouterError::bad_request("unsupported Responses header").into_response();
    }
    if crate::tenancy::http::retired_execution_headers(&headers) {
        return BitrouterError::bad_request("retired execution directives are no longer accepted")
            .into_response();
    }
    // Tenant ingress has already compared the origin with its own host.
    if tenant.is_none() && !trusted_origin(&headers) {
        return (StatusCode::FORBIDDEN, "origin is not allowed\n").into_response();
    }
    // A request ID names one execution, not every turn of a connection.
    headers.remove(BITROUTER_REQUEST_ID_HEADER);
    for name in [
        header::CONNECTION,
        header::UPGRADE,
        header::SEC_WEBSOCKET_KEY,
        header::SEC_WEBSOCKET_VERSION,
        header::SEC_WEBSOCKET_EXTENSIONS,
        header::SEC_WEBSOCKET_PROTOCOL,
    ] {
        headers.remove(name);
    }
    let (backend, max_message) = match tenant {
        Some(Extension(tenant)) => {
            let upstream = tenant.upstream().map(Upstream::for_tenant).map(Arc::new);
            let tenant = Box::new(tenant);
            (Backend::Tenant { tenant, upstream }, MAX_BODY_BYTES)
        }
        None => (
            Backend::Local {
                state,
                stored: stored.map(|Extension(stored)| stored),
                upstream: Arc::default(),
            },
            MAX_INFERENCE_BODY_BYTES,
        ),
    };
    let open = sessions.open.token();
    upgrade
        .max_message_size(max_message)
        .max_frame_size(max_message)
        .on_upgrade(move |socket| async move {
            let (output, events) = mpsc::channel(OUTPUT_BUFFER);
            Session {
                backend,
                headers,
                lanes: HashMap::new(),
                ready: VecDeque::new(),
                turns: JoinSet::new(),
                output,
                active: 0,
                queued: 0,
                queued_bytes: 0,
                draining: false,
            }
            .run(socket, events, sessions.closing)
            .await;
            drop(open);
        })
}

/// Browsers do not apply CORS to WebSocket handshakes, so any web page could
/// otherwise spend the credentials of a local gateway that skips authentication.
/// An opaque `null` origin can be such a page too.
fn trusted_origin(headers: &HeaderMap) -> bool {
    headers.get_all(header::ORIGIN).iter().all(|origin| {
        origin
            .to_str()
            .ok()
            .and_then(|origin| url::Url::parse(origin).ok())
            .is_some_and(|origin| match origin.host() {
                Some(url::Host::Domain(host)) => host == "localhost",
                Some(url::Host::Ipv4(host)) => host.is_loopback(),
                Some(url::Host::Ipv6(host)) => host.is_loopback(),
                None => false,
            })
    })
}

/// What runs the turns of a session.
#[derive(Clone)]
enum Backend {
    Local {
        state: AppState,
        stored: Option<Arc<stored_responses::Service>>,
        upstream: Arc<Upstream>,
    },
    Tenant {
        tenant: Box<Tenant>,
        /// Present if WebSocket mode upstream is enabled.
        upstream: Option<Arc<Upstream>>,
    },
}

impl Backend {
    /// Local sessions are bounded by the connection's own constants.
    fn reserve(&self, bytes: usize) -> Result<Option<Memory>> {
        match self {
            Self::Local { .. } => Ok(None),
            Self::Tenant { tenant, .. } => Ok(Some(tenant.reserve(bytes)?)),
        }
    }
}

type Result<T> = std::result::Result<T, Refusal>;

/// Why an event has no response, as its HTTP request would report it.
struct Refusal {
    status: u16,
    headers: Box<HeaderMap>,
    error: Value,
}

impl From<BitrouterError> for Refusal {
    fn from(error: BitrouterError) -> Self {
        let mut response = Response::default();
        super::apply_error_headers(&mut response, &error);
        Self {
            status: error.status(),
            headers: Box::new(std::mem::take(response.headers_mut())),
            error: super::error_object(&error),
        }
    }
}

impl From<Failure> for Refusal {
    fn from(failure: Failure) -> Self {
        Self::from_body(
            failure.status().as_u16(),
            HeaderMap::new(),
            serde_json::to_value(failure.0).unwrap_or_default(),
        )
    }
}

impl Refusal {
    /// Tenant service errors are flat objects. Clients expect them typed.
    fn from_body(status: u16, headers: HeaderMap, mut body: Value) -> Self {
        let mut error = match body.get_mut("error") {
            Some(error) => error.take(),
            None => body,
        };
        if !error.is_object() {
            error = json!({"code": "internal_error", "message": "request failed"});
        }
        if error.get("type").is_none() {
            error["type"] = status_error_type(status).into();
        }
        Self {
            status,
            headers: Box::new(headers),
            error,
        }
    }

    async fn from_response(response: Response) -> Self {
        let (mut head, body) = response.into_parts();
        for name in [header::CONTENT_TYPE, header::CONTENT_LENGTH] {
            head.headers.remove(name);
        }
        let body = match axum::body::to_bytes(body, MAX_BODY_BYTES).await {
            Ok(body) => serde_json::from_slice(&body).unwrap_or_default(),
            Err(_) => Value::Null,
        };
        Self::from_body(head.status.as_u16(), head.headers, body)
    }
}

/// `None` is the default lane, whose events carry no `stream_id`.
type LaneId = Option<String>;

#[derive(Default)]
struct Lane {
    queue: VecDeque<Create>,
    busy: bool,
    latest: Option<Arc<History>>,
}

/// One accepted `response.create`, without its event envelope.
struct Create {
    body: Map<String, Value>,
    bytes: usize,
    memory: Option<Memory>,
}

impl Create {
    fn parent(&self) -> Option<&str> {
        self.body.get("previous_response_id")?.as_str()
    }
}

/// The complete context of a response, retained by the lane that produced it.
struct History {
    id: String,
    items: Vec<Value>,
    bytes: usize,
    /// Whether some reasoning can be read only by the provider connection that
    /// produced it. `items` omits it.
    opaque: bool,
    /// Held while a lane or a running turn refers to this response.
    memory: Option<Memory>,
}

enum Output {
    Event(String),
    Finished {
        lane: LaneId,
        parent: Option<String>,
        /// The last event. It is sent after the lane is updated, so the client
        /// can immediately refer to the response from any lane.
        event: String,
        history: Option<History>,
    },
}

struct Session {
    backend: Backend,
    headers: HeaderMap,
    lanes: HashMap<LaneId, Lane>,
    /// Idle lanes with queued work, in arrival order.
    ready: VecDeque<LaneId>,
    /// Dropping the session aborts these, like any HTTP disconnect.
    turns: JoinSet<()>,
    output: mpsc::Sender<Output>,
    active: usize,
    queued: usize,
    queued_bytes: usize,
    draining: bool,
}

impl Session {
    async fn run(
        mut self,
        socket: WebSocket,
        mut events: mpsc::Receiver<Output>,
        closing: CancellationToken,
    ) {
        let (mut sink, mut source) = socket.split();
        let expires = Instant::now() + LIFETIME;
        let mut ping = tokio::time::interval_at(Instant::now() + PING_INTERVAL, PING_INTERVAL);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        while !self.draining || self.active > 0 {
            let accepting =
                self.queued < MAX_QUEUED && self.queued_bytes < MAX_INFERENCE_BODY_BYTES;
            let replies = tokio::select! {
                () = closing.cancelled(), if !self.draining => self.drain(),
                () = tokio::time::sleep_until(expires), if !self.draining => self.drain(),
                message = source.next(), if accepting => match message {
                    Some(Ok(Message::Text(text))) => self.receive(&text),
                    Some(Ok(Message::Binary(_))) => vec![error_event(
                        None,
                        &invalid("invalid_request", "events must be text messages", None),
                    )],
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                },
                Some(output) = events.recv() => vec![self.settle(output)],
                Some(turn) = self.turns.join_next() => {
                    if turn.is_err() {
                        // A failed task cannot release its lane.
                        break;
                    }
                    continue;
                }
                _ = ping.tick() => {
                    if !send(&mut sink, Message::Ping(Default::default())).await {
                        return;
                    }
                    continue;
                }
            };
            self.start();
            for reply in replies {
                if !send(&mut sink, Message::Text(reply.into())).await {
                    return;
                }
            }
        }
        let _ = send(
            &mut sink,
            Message::Close(Some(CloseFrame {
                code: close_code::AWAY,
                reason: "open a new connection".into(),
            })),
        )
        .await;
    }

    /// Accept one client event, or return the error that refuses it.
    fn receive(&mut self, text: &str) -> Vec<String> {
        let mut lane = None;
        match self.enqueue(text, &mut lane) {
            Ok(()) => Vec::new(),
            Err(error) => vec![error_event(lane.as_deref(), &error)],
        }
    }

    fn enqueue(&mut self, text: &str, lane: &mut LaneId) -> Result<()> {
        let Ok(Value::Object(mut body)) = serde_json::from_str(text) else {
            return Err(invalid(
                "invalid_request",
                "events must be JSON objects",
                None,
            ));
        };
        *lane = match body.remove("stream_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(id)) if valid_stream_id(&id) => Some(id),
            Some(_) => {
                return Err(invalid(
                    "invalid_stream_id",
                    "stream_id must contain 1 to 256 letters, digits, '.', '_' or '-'",
                    Some("stream_id"),
                ));
            }
        };
        let kind = body.remove("type");
        if kind.as_ref().and_then(Value::as_str) != Some("response.create") {
            return Err(invalid(
                "unsupported_event",
                "only response.create events are supported",
                Some("type"),
            ));
        }
        if self.draining {
            return Err(connection_limit());
        }
        let named = self.lanes.keys().filter(|lane| lane.is_some()).count();
        if lane.is_some() && !self.lanes.contains_key(lane) && named >= MAX_NAMED_LANES {
            return Err(invalid(
                "websocket_stream_limit_reached",
                "a connection accepts at most 32 distinct stream_id values",
                Some("stream_id"),
            ));
        }
        let memory = self.backend.reserve(text.len())?;
        let entry = self.lanes.entry(lane.clone()).or_default();
        if !entry.busy && entry.queue.is_empty() {
            self.ready.push_back(lane.clone());
        }
        entry.queue.push_back(Create {
            body,
            bytes: text.len(),
            memory,
        });
        self.queued += 1;
        self.queued_bytes += text.len();
        Ok(())
    }

    /// Start queued turns while the connection has capacity.
    fn start(&mut self) {
        while self.active < MAX_ACTIVE
            && let Some(id) = self.ready.pop_front()
        {
            let Some(lane) = self.lanes.get_mut(&id) else {
                continue;
            };
            let Some(create) = lane.queue.pop_front() else {
                continue;
            };
            lane.busy = true;
            if create.parent().is_none() {
                // Reusing a lane without a parent starts a new conversation.
                lane.latest = None;
            }
            self.active += 1;
            self.queued -= 1;
            self.queued_bytes -= create.bytes;
            let parent = create.parent().and_then(|parent| {
                self.lanes
                    .values()
                    .filter_map(|lane| lane.latest.as_ref())
                    .find(|history| history.id == parent)
                    .cloned()
            });
            self.turns.spawn(turn(
                self.backend.clone(),
                self.headers.clone(),
                id,
                create,
                parent,
                self.output.clone(),
            ));
        }
    }

    /// Record a finished turn and return the event to send.
    fn settle(&mut self, output: Output) -> String {
        let (id, parent, event, history) = match output {
            Output::Event(event) => return event,
            Output::Finished {
                lane,
                parent,
                event,
                history,
            } => (lane, parent, event, history),
        };
        self.active -= 1;
        let others: usize = self
            .lanes
            .iter()
            .filter(|(lane, _)| **lane != id)
            .filter_map(|(_, lane)| lane.latest.as_ref())
            .map(|history| history.bytes)
            .sum();
        if let Some(lane) = self.lanes.get_mut(&id) {
            lane.busy = false;
            match history {
                Some(mut history) => {
                    // Release the replaced response before charging this one.
                    lane.latest = None;
                    if history.bytes <= MAX_INFERENCE_BODY_BYTES
                        && others + history.bytes <= MAX_HISTORY_BYTES
                        && let Ok(memory) = self.backend.reserve(history.bytes)
                    {
                        history.memory = memory;
                        lane.latest = Some(Arc::new(history));
                    }
                }
                // A failed continuation drops the parent it referenced, but a
                // failed fork leaves the lane that owns the parent untouched.
                None => {
                    if lane.latest.as_ref().map(|history| &history.id) == parent.as_ref() {
                        lane.latest = None;
                    }
                }
            }
            if !lane.queue.is_empty() {
                self.ready.push_back(id);
            }
        }
        event
    }

    /// Stop starting turns. Clients recover from this error by reconnecting.
    fn drain(&mut self) -> Vec<String> {
        self.draining = true;
        self.ready.clear();
        self.queued = 0;
        self.queued_bytes = 0;
        let error = connection_limit();
        let mut refused = Vec::new();
        for (id, lane) in &mut self.lanes {
            for _ in lane.queue.drain(..) {
                refused.push(error_event(id.as_deref(), &error));
            }
        }
        refused
    }
}

async fn send(sink: &mut futures::stream::SplitSink<WebSocket, Message>, message: Message) -> bool {
    matches!(
        tokio::time::timeout(SEND_TIMEOUT, sink.send(message)).await,
        Ok(Ok(()))
    )
}

fn valid_stream_id(id: &str) -> bool {
    (1..=MAX_STREAM_ID_BYTES).contains(&id.len())
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
}

fn invalid(code: &str, message: &str, param: Option<&str>) -> Refusal {
    Refusal {
        status: 400,
        headers: Box::default(),
        error: json!({
            "type": "invalid_request_error",
            "code": code,
            "message": message,
            "param": param,
        }),
    }
}

fn connection_limit() -> Refusal {
    invalid(
        "websocket_connection_limit_reached",
        "this connection accepts no more responses; open a new connection",
        None,
    )
}

/// An error before a response exists. WebSocket messages have no HTTP status or
/// headers, so both are part of the event.
fn error_event(lane: Option<&str>, refusal: &Refusal) -> String {
    let mut object = refusal.error.clone();
    let headers: Map<String, Value> = refusal
        .headers
        .iter()
        .filter_map(|(name, value)| Some((name.as_str().to_owned(), value.to_str().ok()?.into())))
        .collect();
    if !headers.is_empty() {
        object["headers"] = Value::Object(headers);
    }
    let mut event = json!({"type": "error", "status": refusal.status, "error": object});
    if let Some(lane) = lane {
        event["stream_id"] = lane.into();
    }
    event.to_string()
}

/// Address a serialized event to its lane.
fn address(lane: Option<&str>, event: String) -> String {
    match (lane, event.strip_prefix('{')) {
        // Lane names need no JSON escaping.
        (Some(lane), Some(fields)) => format!("{{\"stream_id\":\"{lane}\",{fields}"),
        _ => event,
    }
}

async fn turn(
    backend: Backend,
    headers: HeaderMap,
    lane: LaneId,
    create: Create,
    parent: Option<Arc<History>>,
    output: mpsc::Sender<Output>,
) {
    let parent_id = create.parent().map(str::to_owned);
    let outlet = Outlet {
        lane: lane.as_deref(),
        output: &output,
    };
    let result = match backend {
        Backend::Local {
            state,
            stored,
            upstream,
        } => {
            respond(
                state,
                headers,
                stored,
                upstream,
                create.body,
                parent.as_deref(),
                &outlet,
            )
            .await
        }
        Backend::Tenant { tenant, upstream } => {
            let result = respond_tenant(
                tenant,
                headers,
                upstream.clone(),
                create,
                parent.as_deref(),
                &outlet,
            )
            .await;
            // Connections opened with authority the caller lost must not stay.
            if let (Err(refusal), Some(upstream)) = (&result, upstream)
                && matches!(refusal.status, 401 | 403)
            {
                upstream.close_idle();
            }
            result
        }
    };
    let (event, history) = match result {
        Ok((event, history)) => (address(lane.as_deref(), event), history),
        Err(error) => (error_event(lane.as_deref(), &error), None),
    };
    // Release a parent that only this turn still needs before its successor
    // is charged.
    drop(parent);
    // A closed channel means the client is gone.
    let _ = output
        .send(Output::Finished {
            lane,
            parent: parent_id,
            event,
            history,
        })
        .await;
}

/// Where a turn sends the events before its last one.
struct Outlet<'a> {
    lane: Option<&'a str>,
    output: &'a mpsc::Sender<Output>,
}

impl Outlet<'_> {
    /// Forward a response's events. Return the last one, not yet sent, and the
    /// response if it can be continued.
    async fn forward(
        &self,
        events: impl Stream<Item = Result<(Option<String>, String)>>,
    ) -> Result<(String, Option<Completed>)> {
        futures::pin_mut!(events);
        while let Some(event) = events.next().await {
            let (kind, data) = event?;
            match kind.as_deref() {
                Some("response.completed" | "response.incomplete") => {
                    let response = Completed::parse(&data);
                    return Ok((data, response));
                }
                Some("response.failed") => return Ok((data, None)),
                _ => {
                    let event = address(self.lane, data);
                    if self.output.send(Output::Event(event)).await.is_err() {
                        return Err(BitrouterError::Cancelled.into());
                    }
                }
            }
        }
        Err(BitrouterError::internal("Responses stream ended without a terminal event").into())
    }
}

fn undecodable() -> Refusal {
    BitrouterError::UpstreamInvalidResponse {
        message: "event encoding failed".into(),
        usage: None,
    }
    .into()
}

/// Run one turn of an ordinary session.
async fn respond(
    state: AppState,
    mut headers: HeaderMap,
    stored: Option<Arc<stored_responses::Service>>,
    upstream: Arc<Upstream>,
    mut create: Map<String, Value>,
    parent: Option<&History>,
    outlet: &Outlet<'_>,
) -> Result<(String, Option<History>)> {
    let origins = &upstream.reasoning;
    let mut recorder = None;
    // The memory of this connection is enough for what is not stored.
    if let Some(stored) = &stored
        && (parent.is_none() || stored_responses::is_stored(&create))
    {
        recorder = stored.resume(&headers, &mut create, origins).await?;
    }
    let Prepared {
        body,
        context,
        generate,
        portable,
    } = prepare(create, parent.filter(|_| recorder.is_none()), true)?;
    if let (None, Some(stored), Some(body)) = (&recorder, &stored, body.as_object()) {
        recorder = stored.start(&headers, body, origins).await?;
    }
    let inbound = ApiProtocol::Responses;
    super::add_inbound_protocol_hint(&mut headers, &inbound);
    let request_id = super::add_request_id_hint(&mut headers)?;
    let input = super::parse_input(&inbound, body)?;
    let (mut request, _) =
        super::pipeline_request(&state, headers, &inbound, input, &request_id, false);
    request.extensions.insert(Arc::clone(&upstream.reasoning));
    request.extensions.insert(Arc::new(Turn {
        upstream,
        lane: outlet.lane.map(str::to_owned),
        generate,
        portable,
    }));
    let prepared = state
        .language_model
        .execute_stream_prepared(request)
        .await?;
    let origin = prepared.reasoning_origin;
    let events = encode(
        &request_id,
        &prepared.model_id,
        prepared.responses_stateless,
        prepared.parts,
    )?;
    let (event, response) = outlet.forward(events).await?;
    if let (Some(recorder), Some(response)) = (&recorder, &response) {
        recorder.save_turn(&response.id, &response.output).await;
    }
    let history = context
        .zip(response)
        .map(|(context, response)| context.complete(response, origin.is_some()));
    Ok((event, history))
}

/// Run one turn as the tenant's `POST /v1/responses` with complete input.
async fn respond_tenant(
    tenant: Box<Tenant>,
    headers: HeaderMap,
    upstream: Option<Arc<Upstream>>,
    create: Create,
    parent: Option<&History>,
    outlet: &Outlet<'_>,
) -> Result<(String, Option<History>)> {
    let bytes = create.bytes + parent.map_or(0, |parent| parent.bytes);
    // The turn holds its complete input until its response joins the history.
    drop(create.memory);
    let _memory = tenant.reserve(bytes)?;
    // The time spent in the lane must not shorten the submission deadline.
    let submission = tenant.submission(&headers).await?;
    let Prepared {
        body,
        context,
        generate,
        ..
    } = prepare(create.body, parent, tenant.resumes_stored(&submission))?;
    let inbound = ApiProtocol::Responses;
    let ingress = tenant.ingress(bytes)?;
    let input =
        super::parse_input(&inbound, body).map_err(|_| Failure::from(ErrorCode::InvalidRequest))?;
    if !generate {
        // Nothing is sent, so there is no execution to admit or account for.
        let model = input
            .generation_prompt()
            .map_or("", |prompt| prompt.model.as_str());
        let id = uuid::Uuid::new_v4().to_string();
        let parts = prepared_only().map(|part| {
            part.map(|part| PreparedStreamPart {
                part,
                delivery: None,
            })
        });
        let events = encode(&id, model, false, Box::pin(parts))?;
        let (event, response) = outlet.forward(events).await?;
        let history = context
            .zip(response)
            .map(|(context, response)| context.complete(response, false));
        return Ok((event, history));
    }
    let turn = upstream.map(|upstream| {
        Arc::new(Turn {
            upstream,
            lane: outlet.lane.map(str::to_owned),
            generate: true,
            // Reasoning this input omits is also omitted over HTTP.
            portable: true,
        })
    });
    let response = super::handle_tenant(
        tenant.service(),
        submission,
        headers,
        inbound,
        input,
        ingress,
        super::Replay::Session(turn),
    )
    .await;
    if !response.status().is_success() {
        return Err(Refusal::from_response(response).await);
    }
    let native = response
        .extensions()
        .get::<super::tenant_receipts::ProviderReasoning>()
        .is_some();
    // The last bytes arrive only after the receipt is durable.
    let events = response
        .into_body()
        .into_data_stream()
        .eventsource()
        .map(|event| {
            let event = event.map_err(|_| undecodable())?;
            Ok((Some(event.event), event.data))
        });
    let (event, response) = outlet.forward(events).await?;
    let history = context
        .zip(response)
        .map(|(context, response)| context.complete(response, native));
    Ok((event, history))
}

/// Render response parts as Responses events.
fn encode(
    request_id: &str,
    model_id: &str,
    stateless: bool,
    parts: BoxStream<'static, crate::gateway::error::Result<PreparedStreamPart>>,
) -> Result<impl Stream<Item = Result<(Option<String>, String)>> + use<>> {
    let adapter = super::response_adapter(
        &ApiProtocol::Responses,
        MessagesDialect::Anthropic,
        stateless,
    )
    .ok_or(BitrouterError::UpstreamUnavailable)?;
    let encoder = adapter.stream_encoder(request_id, model_id);
    Ok(super::wire_frames(encoder, parts, event).map(|frame| frame.map_err(|_| undecodable())))
}

/// Keep the event name for lifecycle handling. The size bound matches SSE.
fn event(frame: SseFrame) -> std::result::Result<(Option<String>, String), wire::Error> {
    match frame {
        SseFrame::Event { event, data } if data.len() <= wire::DEFAULT_JSON_LIMIT => {
            Ok((event, data))
        }
        SseFrame::Event { .. } => Err(wire::Error::Limit),
        // Comments are an SSE keepalive and are never encoded from parts.
        SseFrame::Comment(_) => Err(wire::Error::InvalidField),
    }
}

struct Prepared {
    body: Value,
    /// Absent when the request refers to context this connection never saw.
    context: Option<Context>,
    generate: bool,
    portable: bool,
}

/// The input side of a future [`History`].
struct Context {
    items: Vec<Value>,
    opaque: bool,
}

struct Completed {
    id: String,
    output: Vec<Value>,
}

impl Completed {
    fn parse(terminal: &str) -> Option<Self> {
        let mut terminal: Value = serde_json::from_str(terminal).ok()?;
        let response = &mut terminal["response"];
        let id = response["id"].as_str()?.to_owned();
        let Value::Array(output) = response["output"].take() else {
            return None;
        };
        Some(Self { id, output })
    }
}

impl Context {
    fn complete(mut self, response: Completed, native: bool) -> History {
        for item in response.output {
            if item["type"] != "reasoning" || (native && portable_reasoning(&item)) {
                self.items.push(item);
            } else if native {
                self.opaque = true;
            }
            // No Responses input can carry another protocol's reasoning.
        }
        let bytes = self.items.iter().map(|item| item.to_string().len()).sum();
        History {
            id: response.id,
            items: self.items,
            bytes,
            opaque: self.opaque,
            memory: None,
        }
    }
}

/// Turn a `response.create` into the equivalent streaming HTTP body.
/// `resumable` tells whether a provider could continue its stored response.
fn prepare(
    mut body: Map<String, Value>,
    parent: Option<&History>,
    resumable: bool,
) -> Result<Prepared> {
    let generate = match body.remove("generate") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(generate)) => generate,
        Some(_) => {
            return Err(invalid(
                "invalid_request",
                "generate must be a boolean",
                Some("generate"),
            ));
        }
    };
    if body.remove("background").is_some_and(|value| value == true) {
        return Err(invalid(
            "invalid_request",
            "background responses are not available in WebSocket mode",
            Some("background"),
        ));
    }
    body.insert("stream".into(), true.into());
    let stored = resumable && body.get("store") != Some(&Value::Bool(false));
    let parent_id = body.get("previous_response_id").and_then(Value::as_str);
    if parent.is_none() && !stored && parent_id.is_some() {
        return Err(previous_response_not_found(parent_id).into());
    }
    let known = (parent.is_some() || parent_id.is_none())
        && body.get("conversation").is_none_or(Value::is_null);
    let input = match body.get("input") {
        Some(Value::Array(items)) => Some(items.clone()),
        Some(Value::String(text)) => Some(vec![
            json!({"type": "message", "role": "user", "content": text}),
        ]),
        None | Some(Value::Null) if parent.is_some() => Some(Vec::new()),
        // The protocol parser reports a missing or malformed input.
        _ => None,
    };
    let context = input.filter(|_| known).map(|input| {
        let mut items = parent.map_or_else(Vec::new, |parent| parent.items.clone());
        items.extend(input);
        Context {
            items,
            opaque: parent.is_some_and(|parent| parent.opaque),
        }
    });
    let mut portable = true;
    if let (Some(context), Some(_)) = (&context, parent) {
        // A stored response keeps private reasoning at the provider, reachable
        // through its public ID. Everything else is replayed from memory.
        if !(context.opaque && stored) {
            body.insert("input".into(), Value::Array(context.items.clone()));
            body.remove("previous_response_id");
            portable = !context.opaque;
        }
    }
    Ok(Prepared {
        body: Value::Object(body),
        context,
        generate,
        portable,
    })
}
