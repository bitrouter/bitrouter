//! Tenant sessions that use WebSocket mode upstream.
use super::*;
use crate::tenancy::{
    Command,
    store::StoredResponse,
    tests::websocket::{Client, Gateway, create},
};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use bitrouter_ai::tenancy::{
    authority::{BindingPut, ResourceKind, TenantRole},
    configuration::{Activation, ResourceRef},
    operation::{Mutation, OperationResult},
    resources::{CredentialBinding, Definition, ResourcePut},
};
use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Via {
    Http,
    /// The number of the connection, from 1.
    Socket(usize),
}

/// How the provider treats one WebSocket turn. Without a step it answers.
enum Step {
    Answer,
    Reject(Value),
    Disconnect,
    Hold(Arc<tokio::sync::Notify>),
}

#[derive(Default)]
struct Provider {
    turns: Mutex<Vec<(Via, Value)>>,
    steps: Mutex<VecDeque<Step>>,
    /// An output item before the message.
    reasoning: Mutex<Option<Value>>,
    /// The status that refuses WebSocket handshakes.
    refusal: Mutex<Option<StatusCode>>,
    /// Announces a handshake, then holds it until released.
    gate: Mutex<Option<[Arc<tokio::sync::Notify>; 2]>>,
    opened: AtomicUsize,
    closed: AtomicUsize,
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Provider {
    fn events(&self, via: Via, request: Value) -> [Value; 3] {
        let store = request["store"].clone();
        let mut turns = locked(&self.turns);
        turns.push((via, request));
        let id = format!("resp_{}", turns.len());
        let item = json!({"id":"msg_1","type":"message","role":"assistant","status":"completed",
            "content":[{"type":"output_text","text":"answer","annotations":[]}]});
        let mut output: Vec<_> = locked(&self.reasoning).iter().cloned().collect();
        output.push(item);
        [
            json!({"type":"response.created","response":{"id":id,"status":"in_progress"}}),
            json!({"type":"response.output_text.delta","output_index":0,"item_id":"msg_1","delta":"answer"}),
            json!({"type":"response.completed","response":{"id":id,"object":"response",
                "status":"completed","store":store,"model":"model-a","output":output,
                "usage":{"input_tokens":4,"input_tokens_details":{"cached_tokens":1},
                    "output_tokens":2,"output_tokens_details":{"reasoning_tokens":1},
                    "total_tokens":6}}}),
        ]
    }

    async fn http(State(provider): State<Arc<Self>>, Json(request): Json<Value>) -> Response {
        let events = provider.events(Via::Http, request);
        let body: String = events.map(|event| format!("data: {event}\n\n")).concat();
        ([("content-type", "text/event-stream")], body).into_response()
    }

    async fn upgrade(
        State(provider): State<Arc<Self>>,
        headers: HeaderMap,
        upgrade: WebSocketUpgrade,
    ) -> Response {
        if headers
            .get("authorization")
            .is_none_or(|value| value != "Bearer owned-upstream-secret")
        {
            return StatusCode::UNAUTHORIZED.into_response();
        }
        let gate = locked(&provider.gate).take();
        if let Some([arrived, release]) = gate {
            arrived.notify_one();
            release.notified().await;
        }
        if let Some(status) = *locked(&provider.refusal) {
            return status.into_response();
        }
        upgrade.on_upgrade(async move |socket| {
            let number = provider.opened.fetch_add(1, Ordering::SeqCst) + 1;
            provider.converse(socket, number).await;
            provider.closed.fetch_add(1, Ordering::SeqCst);
        })
    }

    async fn converse(&self, mut socket: WebSocket, number: usize) {
        while let Some(Ok(message)) = socket.recv().await {
            let Message::Text(text) = message else {
                continue;
            };
            let request = serde_json::from_str(&text).unwrap_or_default();
            let events = self.events(Via::Socket(number), request);
            let step = locked(&self.steps).pop_front();
            let events = match step {
                None | Some(Step::Answer) => events.to_vec(),
                Some(Step::Reject(event)) => vec![event],
                Some(Step::Disconnect) => return,
                Some(Step::Hold(release)) => {
                    tokio::select! {
                        () = release.notified() => events.to_vec(),
                        _ = socket.recv() => return,
                    }
                }
            };
            for event in events {
                let message = Message::Text(event.to_string().into());
                if socket.send(message).await.is_err() {
                    return;
                }
            }
        }
    }
}

struct Session {
    provider: Arc<Provider>,
    url: String,
    ready: Ready,
    gateway: Gateway,
    _serving: AbortOnDropHandle<std::io::Result<()>>,
}

impl Session {
    async fn start(enabled: bool) -> Result<Self> {
        Self::with_upstream_limit(enabled, None).await
    }
    async fn with_upstream_limit(enabled: bool, limit: Option<usize>) -> Result<Self> {
        let provider = Arc::new(Provider::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/v1", listener.local_addr()?);
        let router = Router::new()
            .route("/v1/responses", post(Provider::http).get(Provider::upgrade))
            .with_state(provider.clone());
        let serving =
            AbortOnDropHandle::new(tokio::spawn(
                async move { axum::serve(listener, router).await },
            ));
        let (mut fixture, route, _) = super::super::provision_protocol_model_observed(
            Fixture::new().await?,
            &url,
            "responses",
            &mut |_| {},
            None,
            (Default::default(), None),
            model(),
        )
        .await?;
        if let Some(limit) = limit {
            let mut config = crate::config::tenancy::capacity::CapacityConfig::default();
            config.sessions.tenant_upstream_connections = Some(limit);
            fixture.restart_with_capacity(config).await?;
        }
        fixture.service.execution_settings.upstream_websocket = enabled;
        let revision = draft(&fixture, &route, "upstream-websocket-draft", 32).await?;
        let issued = fixture.issue("upstream-websocket-user").await?;
        fixture
            .service
            .dispatch_test_ready
            .store(true, Ordering::Release);
        let secret = issued.secret.as_deref().context("credential")?;
        let headers = headers(&fixture, secret, &revision.revision_id)?;
        let gateway = Gateway::start(&fixture.service).await?;
        Ok(Self {
            provider,
            url,
            ready: Ready {
                fixture,
                headers,
                route,
                revision,
            },
            gateway,
            _serving: serving,
        })
    }

    async fn connect(&self) -> Result<Client> {
        self.gateway.connect(&self.ready.headers).await
    }

    fn script(&self, steps: impl IntoIterator<Item = Step>) {
        locked(&self.provider.steps).extend(steps);
    }

    fn turns(&self) -> Vec<(Via, Value)> {
        locked(&self.provider.turns).clone()
    }

    fn vias(&self) -> Vec<Via> {
        self.turns().into_iter().map(|(via, _)| via).collect()
    }

    async fn closed(&self, connections: usize) -> Result<()> {
        let closed = async {
            while self.provider.closed.load(Ordering::SeqCst) < connections {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(WAIT, closed)
            .await
            .context("upstream connection stayed open")
    }

    async fn sent(&self, turns: usize) -> Result<()> {
        let sent = async {
            while locked(&self.provider.turns).len() < turns {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        };
        tokio::time::timeout(WAIT, sent)
            .await
            .context("turn was not sent")
    }

    /// Every stored receipt, oldest first.
    async fn receipts(&self) -> Result<Vec<Value>> {
        let db = &self.ready.fixture.db;
        let query = "SELECT receipt_json FROM tenancy_execution_receipts ORDER BY rowid";
        db.query_all(Statement::from_string(db.get_database_backend(), query))
            .await?
            .iter()
            .map(|row| {
                Ok(serde_json::from_str(
                    &row.try_get::<String>("", "receipt_json")?,
                )?)
            })
            .collect()
    }

    async fn execute(&self, command: Command) -> Result<StoredResponse> {
        let fixture = &self.ready.fixture;
        let caller = fixture.operator.clone();
        match fixture.service.execute(caller, command).await {
            Ok(StoredResponse::Failure(error)) => anyhow::bail!("{error:?}"),
            response => response.map_err(failure),
        }
    }

    async fn close(self) -> Result<()> {
        self.gateway.finish().await?;
        // Nothing upstream outlives the gateway's sessions.
        let opened = self.provider.opened.load(Ordering::SeqCst);
        tokio::time::timeout(WAIT, async {
            while self.provider.closed.load(Ordering::SeqCst) < opened {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        self.ready.fixture.service.shutdown().await?;
        Ok(())
    }
}

fn model() -> Value {
    json!({"id":"model-a","compatibility":{"responses":{"websocket":true}}})
}

fn statuses(receipt: &Value) -> Vec<(&Value, &Value)> {
    receipt["attempts"]
        .as_array()
        .map(|attempts| {
            attempts
                .iter()
                .map(|attempt| (&attempt["outcome"], &attempt["observed_http_status"]))
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn a_turn_has_the_same_receipt_over_either_transport() -> Result<()> {
    let mut receipts = Vec::new();
    for enabled in [false, true] {
        let session = Session::start(enabled).await?;
        ensure!(
            !crate::config::tenancy::TenancyConfig::default().upstream_websocket,
            "WebSocket mode upstream must be off by default"
        );
        let mut client = session.connect().await?;
        let first = client.ask(&create(MODEL, None, "one")).await?;
        client.ask(&create(MODEL, Some(&first), "two")).await?;
        let turns = session.turns();
        let (via, second) = &turns[1];
        let input = second["input"].as_array().map(Vec::len);
        if enabled {
            ensure!(session.vias() == [Via::Socket(1); 2], "{turns:?}");
            ensure!(
                second["previous_response_id"] == "resp_1" && input == Some(1),
                "{second}"
            );
        } else {
            ensure!(session.vias() == [Via::Http; 2], "{turns:?}");
            ensure!(
                second.get("previous_response_id").is_none() && input == Some(3),
                "{second}"
            );
            ensure!(session.provider.opened.load(Ordering::SeqCst) == 0);
        }
        let stored = session.receipts().await?;
        ensure!(stored.len() == 2, "{via:?} {stored:?}");
        for receipt in &stored {
            let status = if enabled { Value::Null } else { 200.into() };
            ensure!(
                statuses(receipt) == [(&json!("completed"), &status)],
                "{receipt}"
            );
        }
        receipts.push(
            stored
                .iter()
                .map(|receipt| {
                    let attempt = &receipt["attempts"][0];
                    json!([
                        receipt["state"],
                        receipt["outcome"],
                        receipt["usage"],
                        attempt["usage"],
                        attempt["native_usage"]
                    ])
                })
                .collect::<Vec<_>>(),
        );
        session.close().await?;
    }
    ensure!(receipts[0] == receipts[1], "{receipts:?}");
    ensure!(receipts[1][0][2]["cache_read_tokens"] == 1, "{receipts:?}");
    Ok(())
}

#[tokio::test]
async fn private_reasoning_continues_on_its_connection() -> Result<()> {
    for store in [false, true] {
        let session = Session::start(true).await?;
        *locked(&session.provider.reasoning) =
            Some(json!({"id":"rs_1","type":"reasoning","summary":[]}));
        let mut client = session.connect().await?;
        let mut turn = create(MODEL, None, "one");
        turn["store"] = store.into();
        let first = client.ask(&turn).await?;
        turn["previous_response_id"] = first.into();
        client.ask(&turn).await?;
        let turns = session.turns();
        let (via, second) = &turns[1];
        ensure!(
            *via == Via::Socket(1)
                && second["previous_response_id"] == "resp_1"
                && second["input"].as_array().map(Vec::len) == Some(1),
            "{turns:?}"
        );
        session.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn lost_authority_stops_the_next_send_and_closes_the_connection() -> Result<()> {
    for grant in [false, true] {
        let session = Session::start(true).await?;
        let fixture = &session.ready.fixture;
        let credential = fixture.issue("upstream-websocket-revoked").await?;
        let secret = credential.secret.as_deref().context("secret")?;
        let mut headers = session.ready.headers.clone();
        headers.insert("authorization", format!("Bearer {secret}").parse()?);
        let mut client = session.gateway.connect(&headers).await?;
        let first = client.ask(&create(MODEL, None, "one")).await?;
        ensure!(session.vias() == [Via::Socket(1)]);

        session
            .execute(if grant {
                let state = fixture.service.current().map_err(failure)?;
                let owner = state
                    .principal(&fixture.operator, chrono::Utc::now())
                    .map_err(|code| anyhow::anyhow!("{code:?}"))?
                    .clone();
                Command::Binding(
                    fixture.tenant.clone(),
                    fixture.binding.clone(),
                    BindingPut {
                        operation_id: "reduce-grant".try_into()?,
                        expected_revision: fixture.binding_result.resource_revision.clone(),
                        principal_id: fixture.principal.clone(),
                        role: TenantRole::Viewer,
                        scope: crate::tenancy::mutation::tenant_scope(),
                        expires_at: credential.expires_at,
                        expected_management_owner: Some(owner),
                        installation_id: fixture.installation.clone(),
                    },
                )
            } else {
                Command::Revoke(
                    fixture.tenant.clone(),
                    credential.credential_id,
                    Mutation {
                        operation_id: "revoke-credential".try_into()?,
                        expected_revision: credential.credential_revision,
                        installation_id: fixture.installation.clone(),
                    },
                )
            })
            .await?;
        let error = client.refused(&create(MODEL, Some(&first), "two")).await?;
        ensure!(
            matches!(error["status"].as_u64(), Some(401 | 403)),
            "{error}"
        );
        session.closed(1).await?;
        ensure!(session.turns().len() == 1 && session.receipts().await?.len() == 1);
        session.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn authority_lost_during_the_handshake_prevents_the_send() -> Result<()> {
    let session = Session::start(true).await?;
    let [arrived, release] = [(); 2].map(|()| Arc::new(tokio::sync::Notify::new()));
    *locked(&session.provider.gate) = Some([arrived.clone(), release.clone()]);
    let fixture = &session.ready.fixture;
    let credential = fixture.issue("revoked-during-handshake").await?;
    let secret = credential.secret.as_deref().context("secret")?;
    let mut headers = session.ready.headers.clone();
    headers.insert("authorization", format!("Bearer {secret}").parse()?);
    let mut client = session.gateway.connect(&headers).await?;
    client.send(&create(MODEL, None, "one")).await?;
    tokio::time::timeout(WAIT, arrived.notified()).await?;
    session
        .execute(Command::Revoke(
            fixture.tenant.clone(),
            credential.credential_id,
            Mutation {
                operation_id: "revoke-during-handshake".try_into()?,
                expected_revision: credential.credential_revision,
                installation_id: fixture.installation.clone(),
            },
        ))
        .await?;
    release.notify_one();
    let refused = client.terminal().await?;
    ensure!(refused["type"] == "error", "{refused}");
    ensure!(session.turns().is_empty(), "{:?}", session.turns());
    session.closed(1).await?;
    let receipts = session.receipts().await?;
    ensure!(
        receipts.len() == 1 && statuses(&receipts[0]).is_empty(),
        "{receipts:?}"
    );
    session.close().await
}

#[tokio::test]
async fn a_rotated_credential_opens_its_own_connection() -> Result<()> {
    let mut session = Session::start(true).await?;
    // Turns follow the tenant's active configuration.
    session.ready.headers.remove("x-test-execution-revision");
    let activate = async |operation: &str, previous, revision| -> Result<()> {
        let fixture = &session.ready.fixture;
        let activation = Activation {
            operation_id: operation.try_into()?,
            expected_active_revision: previous,
            revision_id: revision,
            expected_authority_revision: fixture.service.current().map_err(failure)?.revision,
            installation_id: fixture.installation.clone(),
        };
        session
            .execute(Command::Activate(fixture.tenant.clone(), activation))
            .await
            .map(drop)
    };
    let initial = session.ready.revision.revision_id.clone();
    activate("activate-initial", None, initial.clone()).await?;
    let mut client = session.connect().await?;
    let first = client.ask(&create(MODEL, None, "one")).await?;

    // The new revision even holds the same secret.
    let fixture = &session.ready.fixture;
    let replace = async |operation: &str, reference: ResourceRef, definition| -> Result<_> {
        let input = ResourcePut {
            format: 1,
            operation_id: operation.try_into()?,
            installation_id: fixture.installation.clone(),
            key: reference.key(),
            expected_revision: Some(reference.revision_id.clone()),
            definition,
        };
        match session
            .execute(Command::Resource(fixture.tenant.clone(), input))
            .await?
        {
            StoredResponse::Operation(OperationResult {
                resource_revision: Some(revision_id),
                ..
            }) => Ok(ResourceRef {
                revision_id,
                ..reference
            }),
            _ => anyhow::bail!("{operation} was not applied"),
        }
    };
    let route = session.ready.route.clone();
    let slot = ResourceRef {
        resource_kind: ResourceKind::Credential,
        resource_id: "upstream-slot".try_into()?,
        ..route.clone()
    };
    let slot = replace(
        "rotate-slot",
        slot,
        Definition::Credential {
            secret: "owned-upstream-secret".into(),
        },
    )
    .await?;
    let route = replace(
        "rotate-route",
        route,
        Definition::Route {
            routing: json!({"providers":{"mock":{"api_base":session.url,
                "api_protocol":[{"*":"responses"}],"models":[model()]}}}),
            selector: "mock:model-a".into(),
            policy: None,
            credentials: vec![CredentialBinding {
                provider: "mock".into(),
                account: "default".into(),
                credential: slot,
            }],
        },
    )
    .await?;
    let rotated = draft(fixture, &route, "rotated-draft", 32).await?;
    activate("activate-rotated", Some(initial), rotated.revision_id).await?;

    client.ask(&create(MODEL, Some(&first), "two")).await?;
    ensure!(
        session.vias() == [Via::Socket(1), Via::Socket(2)],
        "{:?}",
        session.turns()
    );
    let second = &session.turns()[1].1;
    ensure!(second.get("previous_response_id").is_none(), "{second}");
    session.closed(1).await?;
    session.close().await
}

#[tokio::test]
async fn a_rejected_continuation_is_sent_again_as_another_attempt() -> Result<()> {
    let session = Session::start(true).await?;
    session.script([
        Step::Answer,
        Step::Reject(json!({"type":"error","status":400,"error":{
            "type":"invalid_request_error","code":"previous_response_not_found","message":"gone"}})),
    ]);
    let mut client = session.connect().await?;
    let first = client.ask(&create(MODEL, None, "one")).await?;
    client.ask(&create(MODEL, Some(&first), "two")).await?;
    let turns = session.turns();
    ensure!(
        session.vias() == [Via::Socket(1), Via::Socket(1), Via::Socket(2)],
        "{turns:?}"
    );
    ensure!(turns[2].1.get("previous_response_id").is_none());
    let receipts = session.receipts().await?;
    ensure!(
        receipts.len() == 2
            && statuses(&receipts[1])
                == [
                    (&json!("failed"), &json!(400)),
                    (&json!("completed"), &Value::Null)
                ],
        "{receipts:?}"
    );
    session.close().await
}

#[tokio::test]
async fn a_turn_of_unknown_acceptance_is_never_sent_again() -> Result<()> {
    let session = Session::start(true).await?;
    session.script([Step::Answer, Step::Disconnect]);
    let mut client = session.connect().await?;
    let first = client.ask(&create(MODEL, None, "one")).await?;
    client.send(&create(MODEL, Some(&first), "two")).await?;
    let failed = client.terminal().await?;
    ensure!(failed["type"] != "response.completed", "{failed}");
    ensure!(session.vias() == [Via::Socket(1); 2]);
    let receipts = session.receipts().await?;
    ensure!(
        receipts.len() == 2 && statuses(&receipts[1]) == [(&json!("unknown"), &Value::Null)],
        "{receipts:?}"
    );
    // The session itself continues on another connection.
    client.ask(&create(MODEL, None, "three")).await?;
    ensure!(session.vias()[2] == Via::Socket(2));
    session.close().await
}

#[tokio::test]
async fn a_rejection_records_only_a_status_the_provider_reported() -> Result<()> {
    let session = Session::start(true).await?;
    let error = json!({"type":"rate_limit_error","code":"rate_limit_exceeded","message":"slow"});
    session.script([
        Step::Reject(json!({"type":"error","status":429,"error":error})),
        Step::Reject(json!({"type":"error","error":error})),
    ]);
    let mut client = session.connect().await?;
    for _ in 0..2 {
        let refused = client.refused(&create(MODEL, None, "one")).await?;
        ensure!(refused["status"] == 429, "{refused}");
    }
    ensure!(session.vias() == [Via::Socket(1); 2]);
    let receipts = session.receipts().await?;
    ensure!(
        receipts.len() == 2
            && statuses(&receipts[0]) == [(&json!("failed"), &json!(429))]
            && statuses(&receipts[1]) == [(&json!("failed"), &Value::Null)],
        "{receipts:?}"
    );
    session.close().await
}

#[tokio::test]
async fn a_refused_handshake_is_not_an_attempt() -> Result<()> {
    for status in [
        StatusCode::UNAUTHORIZED,
        StatusCode::TOO_MANY_REQUESTS,
        StatusCode::NOT_FOUND,
    ] {
        let session = Session::start(true).await?;
        *locked(&session.provider.refusal) = Some(status);
        let mut client = session.connect().await?;
        client.ask(&create(MODEL, None, "one")).await?;
        ensure!(session.vias() == [Via::Http]);
        let receipts = session.receipts().await?;
        ensure!(
            receipts.len() == 1 && statuses(&receipts[0]) == [(&json!("completed"), &json!(200))],
            "{receipts:?}"
        );
        // Only an endpoint without WebSocket mode is not asked again.
        *locked(&session.provider.refusal) = None;
        client.ask(&create(MODEL, None, "two")).await?;
        let expected = if status == StatusCode::NOT_FOUND {
            Via::Http
        } else {
            Via::Socket(1)
        };
        ensure!(session.vias()[1] == expected, "{status}");
        session.close().await?;
    }
    Ok(())
}

#[tokio::test]
async fn turns_use_http_while_every_connection_is_busy() -> Result<()> {
    let session = Session::with_upstream_limit(true, Some(32)).await?;
    let fixture = &session.ready.fixture;
    let slot = fixture
        .service
        .admission
        .session(&fixture.tenant)
        .map_err(|code| anyhow::anyhow!("{code:?}"))?;
    let mut places: Vec<_> = std::iter::from_fn(|| slot.connect()).take(33).collect();
    ensure!(places.len() == 32, "{} places", places.len());
    let mut client = session.connect().await?;
    client.ask(&create(MODEL, None, "one")).await?;
    ensure!(session.vias() == [Via::Http]);
    // Overflow is not remembered, and an idle connection makes room.
    places[7].idle();
    let second = client.ask(&create(MODEL, None, "two")).await?;
    ensure!(session.vias()[1] == Via::Socket(1));
    ensure!(!places[7].resume() && places[0].resume());
    // The session's idle connection gives way to the next one that opens.
    places.push(slot.connect().context("evicted place")?);
    session.closed(1).await?;
    client.ask(&create(MODEL, Some(&second), "three")).await?;
    ensure!(session.vias()[2] == Via::Http);
    ensure!(session.receipts().await?.len() == 3);
    session.close().await
}

#[tokio::test]
async fn disconnecting_closes_the_upstream_connection() -> Result<()> {
    let session = Session::start(true).await?;
    session.script([Step::Hold(Arc::default())]);
    let mut client = session.connect().await?;
    client.send(&create(MODEL, None, "one")).await?;
    session.sent(1).await?;
    drop(client);
    session.closed(1).await?;
    let admission = &session.ready.fixture.service.admission;
    tokio::time::timeout(WAIT, admission.wait_drained()).await?;
    let receipts = session.receipts().await?;
    ensure!(
        receipts.len() == 1 && statuses(&receipts[0]) == [(&json!("unknown"), &Value::Null)],
        "{receipts:?}"
    );
    session.close().await
}

#[tokio::test]
async fn shutdown_finishes_the_active_turn_and_closes_its_connection() -> Result<()> {
    let mut session = Session::start(true).await?;
    let release = Arc::new(tokio::sync::Notify::new());
    session.script([Step::Hold(release.clone())]);
    let mut client = session.connect().await?;
    client.send(&create(MODEL, None, "one")).await?;
    session.sent(1).await?;
    session.gateway.begin_shutdown();
    release.notify_one();
    let finished = client.terminal().await?;
    ensure!(finished["type"] == "response.completed", "{finished}");
    ensure!(client.event().await?.is_none());
    ensure!(session.receipts().await?.len() == 1);
    session.close().await
}
