//! Responses WebSocket turns are ordinary tenant executions.
use super::*;
use crate::tenancy::{
    Command,
    tests::websocket::{Client, Gateway, create},
};
use bitrouter_ai::tenancy::operation::Mutation;

struct Session {
    provider: Server,
    ready: Ready,
    gateway: Gateway,
}

impl Session {
    async fn start() -> Result<Self> {
        Self::with_session_limit(None).await
    }
    async fn with_session_limit(limit: Option<usize>) -> Result<Self> {
        let provider = Server::start().await?;
        let mut ready = ready(&provider).await?;
        if let Some(limit) = limit {
            let mut config = crate::config::tenancy::capacity::CapacityConfig::default();
            config.sessions.tenant_connections = Some(limit);
            ready.fixture.restart_with_capacity(config).await?;
        }
        let gateway = Gateway::start(&ready.fixture.service).await?;
        Ok(Self {
            provider,
            ready,
            gateway,
        })
    }

    async fn connect(&self) -> Result<Client> {
        self.gateway.connect(&self.ready.headers).await
    }

    fn options(&self, change: impl FnOnce(&mut Options)) -> Result<()> {
        change(
            &mut *self
                .provider
                .state
                .options
                .lock()
                .map_err(|_| anyhow::anyhow!("options"))?,
        );
        Ok(())
    }

    async fn receipts(&self) -> Result<i64> {
        let row = self
            .ready
            .fixture
            .db
            .query_one(Statement::from_string(
                self.ready.fixture.db.get_database_backend(),
                "SELECT COUNT(*) AS receipts FROM tenancy_execution_receipts",
            ))
            .await?
            .context("receipt count")?;
        Ok(row.try_get("", "receipts")?)
    }

    fn calls(&self) -> usize {
        self.provider.state.calls.load(Ordering::SeqCst)
    }

    async fn close(self) -> Result<()> {
        self.gateway.finish().await?;
        self.ready.fixture.service.shutdown().await?;
        self.provider.close().await
    }
}

fn answer() -> Value {
    json!({"id":"msg_1","type":"message","role":"assistant","status":"completed",
        "content":[{"type":"output_text","text":"answer","annotations":[]}]})
}

fn kinds(request: &Value) -> Vec<&str> {
    request["input"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .map(|item| {
                    item["role"]
                        .as_str()
                        .or_else(|| item["type"].as_str())
                        .unwrap_or_default()
                })
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test]
async fn every_turn_has_its_own_receipt_and_sends_complete_input() -> Result<()> {
    let mut session = Session::start().await?;
    let mut client = session.connect().await?;

    // Preparing a response starts no execution.
    let mut prepare = create(MODEL, None, "be brief");
    prepare["generate"] = false.into();
    let prepared = client.ask(&prepare).await?;
    ensure!(session.calls() == 0 && session.receipts().await? == 0);

    let first = client.ask(&create(MODEL, Some(&prepared), "one")).await?;
    ensure!(
        session.receipts().await? == 1,
        "terminal preceded its receipt"
    );
    let mut named = create(MODEL, Some(&first), "two");
    named["stream_id"] = "side".into();
    client.send(&named).await?;
    let second = client.terminal().await?;
    ensure!(
        second["stream_id"] == "side" && second["type"] == "response.completed",
        "{second}"
    );
    ensure!(session.receipts().await? == 2);

    ensure!(kinds(&session.provider.wire().await?) == ["user", "user"]);
    let wire = session.provider.wire().await?;
    ensure!(
        kinds(&wire) == ["user", "user", "assistant", "user"],
        "{wire}"
    );
    ensure!(wire.get("previous_response_id").is_none() && wire["store"] == false);
    ensure!(wire["stream"] == true);

    let error = client
        .refused(&create(MODEL, Some("resp_unknown"), "three"))
        .await?;
    ensure!(
        error["status"] == 400 && error["error"]["code"] == "previous_response_not_found",
        "{error}"
    );
    let error = client
        .refused(&create("unknown-model", None, "three"))
        .await?;
    ensure!(
        error["error"]["type"].is_string() && error["error"]["message"].is_string(),
        "{error}"
    );
    ensure!(session.calls() == 2);
    session.close().await
}

#[tokio::test]
async fn revocation_applies_to_the_next_turn_and_to_handshakes() -> Result<()> {
    let session = Session::start().await?;
    let fixture = &session.ready.fixture;
    let credential = fixture.issue("websocket-revoked").await?;
    let mut headers = session.ready.headers.clone();
    let secret = credential.secret.as_deref().context("secret")?;
    headers.insert("authorization", format!("Bearer {secret}").parse()?);
    let mut client = session.gateway.connect(&headers).await?;
    let first = client.ask(&create(MODEL, None, "one")).await?;

    fixture
        .service
        .execute(
            fixture.operator.clone(),
            Command::Revoke(
                fixture.tenant.clone(),
                credential.credential_id,
                Mutation {
                    operation_id: "revoke-websocket".try_into()?,
                    expected_revision: credential.credential_revision,
                    installation_id: fixture.installation.clone(),
                },
            ),
        )
        .await
        .map_err(failure)?;
    let error = client.refused(&create(MODEL, Some(&first), "two")).await?;
    ensure!(
        error["status"] == 401
            && error["error"]["type"] == "authentication_error"
            && error["error"]["code"] == "unauthorized",
        "{error}"
    );
    ensure!(session.calls() == 1 && session.receipts().await? == 1);

    ensure!(session.gateway.refusal(&headers).await? == 401);
    ensure!(session.gateway.refusal(&HeaderMap::new()).await? == 401);
    let mut foreign = session.ready.headers.clone();
    foreign.insert("origin", "https://example.com".parse()?);
    ensure!(session.gateway.refusal(&foreign).await? == 400);
    // A request that cannot upgrade never reaches the standalone handler.
    let address = session.gateway.address;
    let plain = reqwest::Client::builder().no_proxy().build()?;
    let plain = plain.get(format!("http://{address}/v1/responses"));
    ensure!(plain.send().await?.status() == StatusCode::UNAUTHORIZED);
    session.close().await
}

#[tokio::test]
async fn reasoning_returns_only_to_the_credential_that_produced_it() -> Result<()> {
    let mut session = Session::start().await?;
    let sealed = json!({"id":"rs_1","type":"reasoning","summary":[],"encrypted_content":"sealed"});
    session.options(|options| options.native_output = Some(vec![sealed, answer()]))?;
    let mut client = session.connect().await?;
    let first = client.ask(&create(MODEL, None, "one")).await?;
    session.provider.wire().await?;
    let mut fork = create(MODEL, Some(&first), "two");
    fork["stream_id"] = "fork".into();
    client.ask(&fork).await?;
    let wire = session.provider.wire().await?;
    ensure!(
        kinds(&wire) == ["user", "reasoning", "assistant", "user"]
            && wire["input"][1]["encrypted_content"] == "sealed",
        "{wire}"
    );

    // A new connection can replay the whole conversation with it.
    let mut client = session.connect().await?;
    let mut replay = create(MODEL, None, "again");
    replay["input"] = json!([
        {"type":"reasoning","summary":[],"encrypted_content":"sealed"},
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]},
        {"type":"message","role":"user","content":[{"type":"input_text","text":"again"}]},
    ]);
    client.ask(&replay).await?;
    let wire = session.provider.wire().await?;
    ensure!(kinds(&wire) == ["reasoning", "assistant", "user"], "{wire}");

    // The same slot holding another credential cannot read that reasoning.
    session
        .ready
        .fixture
        .db
        .execute_unprepared("UPDATE tenancy_reasoning_provenance SET credential_version='rotated'")
        .await?;
    client.ask(&replay).await?;
    let wire = session.provider.wire().await?;
    ensure!(kinds(&wire) == ["assistant", "user"], "{wire}");
    session.close().await
}

#[tokio::test]
async fn private_reasoning_continues_through_the_stored_response() -> Result<()> {
    let mut session = Session::start().await?;
    let private = json!({"id":"rs_1","type":"reasoning","summary":[]});
    session.options(|options| options.native_output = Some(vec![private, answer()]))?;
    let mut client = session.connect().await?;
    let mut event = create(MODEL, None, "one");
    event["store"] = true.into();
    let first = client.ask(&event).await?;
    session.provider.wire().await?;
    let mut event = create(MODEL, Some(&first), "two");
    event["store"] = true.into();
    client.ask(&event).await?;
    let wire = session.provider.wire().await?;
    ensure!(
        wire["previous_response_id"] == "resp-http-private-1" && kinds(&wire) == ["user"],
        "{wire}"
    );
    session.close().await
}

#[tokio::test]
async fn a_tenant_holds_a_bounded_number_of_sessions() -> Result<()> {
    let session = Session::with_session_limit(Some(16)).await?;
    let mut clients = Vec::new();
    for _ in 0..16 {
        clients.push(session.connect().await?);
    }
    ensure!(session.gateway.refusal(&session.ready.headers).await? == 429);
    clients.pop();
    let reopened = async {
        while session.connect().await.is_err() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::time::timeout(WAIT, reopened).await?;
    session.close().await
}

#[tokio::test]
async fn shutdown_finishes_the_active_turn_and_closes_idle_sessions() -> Result<()> {
    let mut session = Session::start().await?;
    let mut idle = session.connect().await?;
    let mut active = session.connect().await?;
    let pause = Arc::new(tokio::sync::Notify::new());
    let set = |pause| -> Result<()> {
        *session
            .provider
            .state
            .pause
            .lock()
            .map_err(|_| anyhow::anyhow!("pause"))? = pause;
        Ok(())
    };
    set(Some(pause.clone()))?;
    active.send(&create(MODEL, None, "one")).await?;
    active.send(&create(MODEL, None, "two")).await?;
    session.provider.wire().await?;
    session.gateway.begin_shutdown();
    ensure!(idle.event().await?.is_none(), "idle session stayed open");
    let queued = active.terminal().await?;
    ensure!(
        queued["error"]["code"] == "websocket_connection_limit_reached",
        "{queued}"
    );
    pause.notify_one();
    let finished = active.terminal().await?;
    ensure!(finished["type"] == "response.completed", "{finished}");
    ensure!(active.event().await?.is_none());
    ensure!(session.receipts().await? == 1);
    session.close().await
}

#[tokio::test]
async fn disconnecting_cancels_the_active_execution() -> Result<()> {
    let mut session = Session::start().await?;
    let mut client = session.connect().await?;
    *session
        .provider
        .state
        .pause
        .lock()
        .map_err(|_| anyhow::anyhow!("pause"))? = Some(Arc::new(tokio::sync::Notify::new()));
    client.send(&create(MODEL, None, "one")).await?;
    session.provider.wire().await?;
    drop(client);
    let admission = &session.ready.fixture.service.admission;
    tokio::time::timeout(WAIT, admission.wait_drained()).await?;
    session.gateway.finish().await?;
    session.ready.fixture.service.shutdown().await?;
    Ok(())
}
