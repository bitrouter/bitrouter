//! Output and attributed failure evidence on the execution receipt.
use super::*;
use bitrouter_ai::executions::{FailureClass, Outcome, Receipt, View};

const CHUNK: &str = "data: {\"id\":\"chatcmpl-native\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"model-a\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hel\"},\"finish_reason\":null}]}\n\n";
const REST: &str = concat!(
    "data: {\"id\":\"chatcmpl-native\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"model-a\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: {\"id\":\"chatcmpl-native\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"model-a\",\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,\"total_tokens\":18}}\n\n",
    "data: [DONE]\n\n",
);

const MESSAGE_START: &str = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_native\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"model-a\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":11,\"output_tokens\":0}}}\n\n";

type Chunk = std::result::Result<axum::body::Bytes, std::io::Error>;

fn submission(h: &Harness) -> Result<Submission> {
    submission_for(h, PROTOCOL)
}

fn submission_for(h: &Harness, protocol: &str) -> Result<Submission> {
    Ok(serde_json::from_value(json!({
        "spec_version": "executions/1.0.0-beta.3",
        "routing": {"policy": h.revision.revision_id},
        "input": {"protocol": protocol, "body": h.request}
    }))?)
}

/// Output frames and the inline receipt, if the caller read that far.
struct Seen {
    frames: Vec<bitrouter_ai::executions::Output>,
    receipt: Option<Receipt>,
}

/// Submit, read output frames until EOF or `stop` frames, and return them with
/// the inline receipt.
async fn submit(client: &GatewayClient, request: &Submission, stop: Option<usize>) -> Result<Seen> {
    let Submitted::Opened(mut stream) = client.put_execution(TEST_ID, request, None).await? else {
        anyhow::bail!("expected first named execution");
    };
    let mut seen = Seen {
        frames: Vec::new(),
        receipt: None,
    };
    while let Some(item) = tokio::time::timeout(TIMEOUT, stream.next()).await? {
        match item {
            Ok(Event::Output(frame)) => seen.frames.push(frame),
            Ok(Event::Receipt(receipt)) => seen.receipt = Some(*receipt),
            // A truncated submission stream reports incomplete output.
            Err(_) => break,
        }
        if stop.is_some_and(|count| seen.frames.len() >= count) {
            break;
        }
    }
    Ok(seen)
}

/// Poll `GET` until the terminal receipt commits. The inline receipt, when the
/// caller received one, carries the same evidence.
async fn settled(client: &GatewayClient, inline: Option<&Receipt>) -> Result<(View, Receipt)> {
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        let view = client.get_execution(TEST_ID).await?;
        if view.ended_at.is_some() {
            let receipt = view.receipt.clone().context("terminal receipt")?;
            ensure!(
                inline.is_none_or(|inline| inline == &receipt),
                "{inline:?} != {receipt:?}"
            );
            // Re-procurement stays with the caller: one upstream attempt.
            ensure!(receipt.attempts.len() == 1);
            return Ok((view, receipt));
        }
        ensure!(
            tokio::time::Instant::now() < deadline,
            "terminal not settled"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The failure names the singleton attempt with the expected class.
fn attributed(
    receipt: &Receipt,
    class: FailureClass,
) -> Result<&bitrouter_ai::executions::FailureObservation> {
    let failure = receipt.failure.as_ref().context("failure evidence")?;
    ensure!(failure.class == class, "{failure:?}");
    ensure!(
        failure.attempt_id.as_deref() == Some(receipt.attempts[0].attempt_id.as_str()),
        "{failure:?}"
    );
    Ok(failure)
}

fn time(value: Option<&str>) -> Result<chrono::DateTime<chrono::FixedOffset>> {
    Ok(chrono::DateTime::parse_from_rfc3339(
        value.context("lifecycle timestamp")?,
    )?)
}

#[tokio::test]
async fn named_seller_error_before_output_is_upstream_attributed() -> Result<()> {
    for streamed in [false, true] {
        let body = json!({"error":{"message":"seller fault","type":"server_error"}});
        let mut h = Harness::with_reply(
            PROTOCOL,
            StatusCode::INTERNAL_SERVER_ERROR,
            serde_json::to_string(&body)?,
            streamed,
            None,
        )
        .await?;
        let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
        let seen = submit(&client, &submission(&h)?, None).await?;
        ensure!(seen.frames.is_empty(), "no output before the failure");
        tokio::time::timeout(TIMEOUT, h.received.recv())
            .await?
            .context("provider request")?;
        let (view, receipt) = settled(&client, seen.receipt.as_ref()).await?;
        ensure!(view.state == State::Failed, "{view:?}");
        let failure = attributed(&receipt, FailureClass::UpstreamError)?;
        ensure!(failure.upstream_status == Some(500) && failure.progress_floor_secs.is_none());
        let output = receipt.output.as_ref().context("output progress")?;
        ensure!(output.events == 0 && output.bytes == 0 && output.last_output_at.is_none());
        ensure!(receipt.first_output_at.is_none());
        ensure!(time(Some(&failure.observed_at))? <= time(receipt.ended_at.as_deref())?);
        ensure!(h.calls.load(Ordering::SeqCst) == 1);
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn named_responses_reject_malformed_frames_before_a_valid_terminal() -> Result<()> {
    // Exercise both invalid JSON and a valid Chat sentinel on the wrong protocol.
    for invalid in ["invalid", "[DONE]"] {
        let body = provider_stream("responses", full_usage("responses"))?.replacen(
            "\n\n",
            &format!("\n\ndata: {invalid}\n\n"),
            1,
        );
        let h = Harness::with_reply("responses", StatusCode::OK, body, true, None).await?;
        let bearer = h.credential.secret.as_deref().context("test bearer")?;
        let client = GatewayClient::new(&h.base, Some(bearer))?;
        let http = reqwest::Client::new();
        let url = format!("{}/v1beta/executions/{TEST_ID}", h.base);
        let response = http
            .put(&url)
            .header("accept", "text/event-stream")
            .header("bitrouter-retain-output", "responses-ndjson-v1")
            .bearer_auth(bearer)
            .json(&submission_for(&h, "responses")?)
            .send()
            .await?;
        ensure!(response.status() == StatusCode::CREATED);
        tokio::time::timeout(TIMEOUT, response.bytes()).await??;
        let (view, receipt) = settled(&client, None).await?;
        ensure!(view.state == State::Failed, "{view:?}");
        attributed(&receipt, FailureClass::UpstreamError)?;
        let output = receipt.output.as_ref().context("output progress")?;
        ensure!(output.events == 1, "{output:?}");
        let result = format!("{url}/output");
        for request in [http.get(&result), http.head(&result)] {
            let response = request.bearer_auth(bearer).send().await?;
            ensure!(response.status() == StatusCode::NOT_FOUND);
            ensure!(!response.headers().contains_key("bitrouter-output-sha256"));
        }
        ensure!(h.calls.load(Ordering::SeqCst) == 1);
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn named_disconnect_after_partial_output_is_upstream_attributed() -> Result<()> {
    {
        let script: Script = Arc::new(|| {
            // Let the gateway read the partial output before the reset.
            let stream = async_stream::stream! {
                yield Ok::<_, std::io::Error>(axum::body::Bytes::from_static(CHUNK.as_bytes()));
                tokio::time::sleep(Duration::from_millis(200)).await;
                yield Err(std::io::Error::other("seller dropped the connection"));
            };
            axum::body::Body::from_stream(stream)
        });
        let h = Harness::scripted(PROTOCOL, script, Some(300), None).await?;
        let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
        let seen = submit(&client, &submission(&h)?, None).await?;
        ensure!(
            seen.frames.len() == 1 && seen.frames[0].terminal.is_none(),
            "{:?}",
            seen.frames
        );
        let (view, receipt) = settled(&client, seen.receipt.as_ref()).await?;
        // The broken accepted stream is a failed generation, not unknown work.
        ensure!(view.state == State::Failed, "{view:?}");
        ensure!(receipt.attempts[0].outcome == Outcome::Failed);
        let failure = attributed(&receipt, FailureClass::UpstreamDisconnect)?;
        ensure!(failure.upstream_status == Some(200));
        let output = receipt.output.as_ref().context("output progress")?;
        let expected = CHUNK.trim_start_matches("data: ").trim_end().len();
        ensure!(output.events == 1 && output.bytes == u64::try_from(expected)?);
        ensure!(output.last_output_at.is_some() && receipt.first_output_at.is_some());
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn named_stall_past_the_progress_floor_is_a_seller_stall() -> Result<()> {
    {
        let script: Script = Arc::new(|| {
            let first =
                futures::stream::iter([Ok(axum::body::Bytes::from_static(CHUNK.as_bytes()))]);
            axum::body::Body::from_stream(first.chain(futures::stream::pending::<Chunk>()))
        });
        let h = Harness::scripted(PROTOCOL, script, Some(1), None).await?;
        let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
        let seen = submit(&client, &submission(&h)?, None).await?;
        ensure!(seen.frames.len() == 1);
        let (view, receipt) = settled(&client, seen.receipt.as_ref()).await?;
        ensure!(view.state == State::Failed, "{view:?}");
        let failure = attributed(&receipt, FailureClass::UpstreamStall)?;
        ensure!(failure.progress_floor_secs == Some(1) && failure.upstream_status == Some(200));
        let output = receipt.output.as_ref().context("output progress")?;
        ensure!(output.events == 1);
        // A third party can check the floor against the recorded times.
        let silent = time(Some(&failure.observed_at))? - time(output.last_output_at.as_deref())?;
        ensure!(silent >= chrono::TimeDelta::seconds(1), "{silent}");
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn named_caller_disconnect_is_not_attributed_to_the_seller() -> Result<()> {
    {
        let script: Script = Arc::new(|| {
            let stream = async_stream::stream! {
                yield Ok::<_, std::io::Error>(axum::body::Bytes::from_static(CHUNK.as_bytes()));
                tokio::time::sleep(Duration::from_millis(300)).await;
                yield Ok(axum::body::Bytes::from_static(REST.as_bytes()));
            };
            axum::body::Body::from_stream(stream)
        });
        // The upstream pause stays under the floor; only the caller leaves.
        let h = Harness::scripted(PROTOCOL, script, Some(5), None).await?;
        let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
        let seen = submit(&client, &submission(&h)?, Some(1)).await?;
        ensure!(seen.frames.len() == 1 && seen.frames[0].terminal.is_none());
        let (view, receipt) = settled(&client, None).await?;
        // The disconnect neither cancels nor fails the upstream work.
        ensure!(view.state == State::Succeeded, "{view:?}");
        ensure!(receipt.failure.is_none());
        let output = receipt.output.as_ref().context("output progress")?;
        ensure!(output.events == 4, "{output:?}");
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn named_native_error_events_are_not_disconnects() -> Result<()> {
    for (native, class) in [
        (Some("invalid_request_error"), FailureClass::RequestRejected),
        (Some("overloaded_error"), FailureClass::UpstreamError),
        (None, FailureClass::UpstreamDisconnect),
    ] {
        let script: Script = Arc::new(move || {
            let stream = async_stream::stream! {
                yield Ok::<_, std::io::Error>(axum::body::Bytes::from_static(MESSAGE_START.as_bytes()));
                tokio::time::sleep(Duration::from_millis(200)).await;
                match native {
                    Some(kind) => yield Ok(axum::body::Bytes::from(format!(
                        "event: error\ndata: {{\"type\":\"error\",\"error\":{{\"type\":\"{kind}\",\"message\":\"native\"}}}}\n\n"
                    ))),
                    None => yield Err(std::io::Error::other("seller dropped the connection")),
                }
            };
            axum::body::Body::from_stream(stream)
        });
        let h = Harness::scripted("messages", script, Some(300), None).await?;
        let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
        let seen = submit(&client, &submission_for(&h, "messages")?, None).await?;
        ensure!(!seen.frames.is_empty(), "{native:?}: partial output");
        let (view, receipt) = settled(&client, seen.receipt.as_ref()).await?;
        ensure!(view.state == State::Failed, "{native:?}: {view:?}");
        ensure!(receipt.attempts[0].outcome == Outcome::Failed);
        // The HTTP status stays the observed 200; the native category decides.
        let failure = attributed(&receipt, class)?;
        ensure!(
            failure.upstream_status == Some(200),
            "{native:?}: {failure:?}"
        );
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn named_progress_floor_covers_the_wait_for_headers() -> Result<()> {
    {
        let script: Script = Arc::new(|| axum::body::Body::from(CHUNK));
        // The gate never opens: the upstream accepts the request and stays silent.
        let gate = Arc::new(Semaphore::new(0));
        let h = Harness::scripted(PROTOCOL, script, Some(1), Some(gate)).await?;
        let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
        let seen = submit(&client, &submission(&h)?, None).await?;
        ensure!(seen.frames.is_empty());
        let (view, receipt) = settled(&client, seen.receipt.as_ref()).await?;
        ensure!(view.state == State::Failed, "{view:?}");
        ensure!(receipt.attempts[0].outcome == Outcome::Failed);
        let failure = attributed(&receipt, FailureClass::UpstreamStall)?;
        ensure!(
            failure.upstream_status.is_none() && failure.progress_floor_secs == Some(1),
            "{failure:?}"
        );
        let output = receipt.output.as_ref().context("output progress")?;
        ensure!(output.events == 0 && output.last_output_at.is_none());
        let silent = time(Some(&failure.observed_at))? - time(Some(&receipt.accepted_at))?;
        ensure!(silent >= chrono::TimeDelta::seconds(1), "{silent}");
        ensure!(h.calls.load(Ordering::SeqCst) == 1);
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn named_progress_floor_ends_at_the_native_terminal() -> Result<()> {
    {
        let script: Script = Arc::new(|| {
            // The native terminal arrives, then EOF waits past the floor.
            let stream = async_stream::stream! {
                yield Ok::<_, std::io::Error>(axum::body::Bytes::from_static(CHUNK.as_bytes()));
                yield Ok(axum::body::Bytes::from_static(REST.as_bytes()));
                tokio::time::sleep(Duration::from_millis(2500)).await;
            };
            axum::body::Body::from_stream(stream)
        });
        let h = Harness::scripted(PROTOCOL, script, Some(1), None).await?;
        let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
        let seen = submit(&client, &submission(&h)?, None).await?;
        ensure!(
            seen.frames
                .last()
                .is_some_and(|frame| frame.terminal.is_some()),
            "{:?}",
            seen.frames
        );
        let (view, receipt) = settled(&client, seen.receipt.as_ref()).await?;
        ensure!(view.state == State::Succeeded, "{view:?}");
        ensure!(seen.receipt.is_some() && receipt.failure.is_none());
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn named_progress_floor_is_off_unless_configured() -> Result<()> {
    {
        let script: Script = Arc::new(|| {
            // Silence well past any short floor, then a normal end.
            let stream = async_stream::stream! {
                yield Ok::<_, std::io::Error>(axum::body::Bytes::from_static(CHUNK.as_bytes()));
                tokio::time::sleep(Duration::from_millis(1500)).await;
                yield Ok(axum::body::Bytes::from_static(REST.as_bytes()));
            };
            axum::body::Body::from_stream(stream)
        });
        // An existing configuration that omits the setting keeps its behavior.
        let h = Harness::scripted(PROTOCOL, script, None, None).await?;
        ensure!(
            h.fixture
                .service
                .execution_settings
                .progress_floor_secs
                .is_none()
        );
        let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
        let seen = submit(&client, &submission(&h)?, None).await?;
        let (view, receipt) = settled(&client, seen.receipt.as_ref()).await?;
        ensure!(view.state == State::Succeeded, "{view:?}");
        ensure!(seen.receipt.is_some() && receipt.failure.is_none());
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn named_progress_floor_ignores_keepalives() -> Result<()> {
    {
        let script: Script = Arc::new(|| {
            // SSE comments keep the transport alive but are not native output.
            let stream = async_stream::stream! {
                yield Ok::<_, std::io::Error>(axum::body::Bytes::from_static(CHUNK.as_bytes()));
                for _ in 0..20 {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    yield Ok(axum::body::Bytes::from_static(b": keepalive\n\n"));
                }
            };
            axum::body::Body::from_stream(stream)
        });
        let h = Harness::scripted(PROTOCOL, script, Some(1), None).await?;
        let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
        let seen = submit(&client, &submission(&h)?, None).await?;
        let (view, receipt) = settled(&client, seen.receipt.as_ref()).await?;
        ensure!(view.state == State::Failed, "{view:?}");
        let failure = attributed(&receipt, FailureClass::UpstreamStall)?;
        ensure!(failure.progress_floor_secs == Some(1), "{failure:?}");
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn named_pre_upgrade_receipt_recovers_without_evidence() -> Result<()> {
    use sea_orm::{ConnectionTrait as _, DatabaseBackend, Statement};
    let body = json!({"error":{"message":"seller fault","type":"server_error"}});
    let h = Harness::with_reply(
        PROTOCOL,
        StatusCode::INTERNAL_SERVER_ERROR,
        serde_json::to_string(&body)?,
        false,
        None,
    )
    .await?;
    let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
    let request = submission(&h)?;
    let seen = submit(&client, &request, None).await?;
    let (_, upgraded) = settled(&client, seen.receipt.as_ref()).await?;
    ensure!(upgraded.failure.is_some() && upgraded.output.is_some());
    // Model the same terminal as committed by a build without evidence.
    let claim = h
        .fixture
        .db
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "SELECT internal_id FROM tenancy_named_executions WHERE caller_id = ?",
            [TEST_ID.into()],
        ))
        .await?
        .context("named claim")?;
    let internal: String = claim.try_get("", "internal_id")?;
    crate::tenancy::receipts::store::strip_named_evidence(
        &h.fixture.db,
        &h.fixture.installation,
        &h.fixture.tenant,
        &internal.try_into()?,
    )
    .await?;
    let historical = client.get_execution(TEST_ID).await?;
    let receipt = historical.receipt.context("historical receipt")?;
    // Uncollected evidence stays unknown; recorded facts are unchanged.
    ensure!(
        receipt.output.is_none() && receipt.failure.is_none(),
        "{receipt:?}"
    );
    ensure!(
        receipt.state == upgraded.state
            && receipt.attempts == upgraded.attempts
            && receipt.owner == upgraded.owner
            && receipt.accepted_at == upgraded.accepted_at
            && receipt.first_output_at == upgraded.first_output_at
            && receipt.ended_at == upgraded.ended_at
            && receipt.revision == upgraded.revision
    );
    // Recovery by the original ID neither fails nor dispatches again.
    ensure!(matches!(
        client.put_execution(TEST_ID, &request, None).await?,
        Submitted::Existing
    ));
    ensure!(client.get_execution(TEST_ID).await?.receipt.as_ref() == Some(&receipt));
    ensure!(h.calls.load(Ordering::SeqCst) == 1);
    h.fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn truncated_or_malformed_native_stream_preserves_observed_output() -> Result<()> {
    let chat_without_done = format!(
        "{CHUNK}{}",
        REST.strip_suffix("data: [DONE]\n\n")
            .context("chat sentinel")?
    );
    let cases = [
        (
            PROTOCOL,
            chat_without_done.into_bytes(),
            3,
            FailureClass::UpstreamDisconnect,
        ),
        ("responses", Vec::new(), 0, FailureClass::UpstreamDisconnect),
        (
            PROTOCOL,
            b"data: \xff\n\n".to_vec(),
            0,
            FailureClass::UpstreamError,
        ),
    ];
    for (protocol, bytes, events, class) in cases {
        let expected_bytes: usize = std::str::from_utf8(&bytes)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(str::len)
            .sum();
        let script: Script = Arc::new(move || axum::body::Body::from(bytes.clone()));
        let h = Harness::scripted(protocol, script, None, None).await?;
        let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
        let seen = submit(&client, &submission_for(&h, protocol)?, None).await?;
        ensure!(seen.frames.len() == events && seen.frames.iter().all(|f| f.terminal.is_none()));
        ensure!(seen.receipt.is_none());
        let (view, receipt) = settled(&client, None).await?;
        ensure!(
            view.state == State::Failed && receipt.attempts[0].outcome == Outcome::Failed,
            "{receipt:?}"
        );
        let failure = attributed(&receipt, class)?;
        ensure!(failure.upstream_status == Some(200) && failure.progress_floor_secs.is_none());
        let output = receipt.output.as_ref().context("output evidence")?;
        ensure!(
            output.events == u64::try_from(events)?
                && output.bytes == u64::try_from(expected_bytes)?,
            "{output:?}"
        );
        ensure!(output.last_output_at.is_some() == (events > 0));
        ensure!(h.calls.load(Ordering::SeqCst) == 1);
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn responses_failed_terminal_has_same_attribution_in_json_and_sse() -> Result<()> {
    for (code, class) in [
        ("server_error", FailureClass::UpstreamError),
        ("invalid_request_error", FailureClass::RequestRejected),
        ("content_policy_violation", FailureClass::RequestRejected),
    ] {
        let mut failed = json_response("responses", Value::Null)?;
        failed["status"] = json!("failed");
        failed["output"] = json!([]);
        failed["error"] = json!({"code":code,"message":"fixture error"});
        for stream in [false, true] {
            let body = if stream {
                format!(
                    "event: response.failed\ndata: {}\n\n",
                    json!({"type":"response.failed","response":failed})
                )
            } else {
                failed.to_string()
            };
            let h = Harness::with_reply("responses", StatusCode::OK, body, stream, None).await?;
            let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
            let seen = submit(&client, &submission_for(&h, "responses")?, None).await?;
            ensure!(
                matches!(seen.frames.as_slice(), [frame] if frame.terminal.is_some()),
                "{code} stream={stream}"
            );
            let inline = seen
                .receipt
                .context("inline receipt after response.failed")?;
            let (view, receipt) = settled(&client, Some(&inline)).await?;
            ensure!(view.state == State::Failed && receipt.attempts[0].outcome == Outcome::Failed);
            let failure = attributed(&receipt, class)?;
            ensure!(failure.upstream_status == Some(200));
            ensure!(
                receipt
                    .output
                    .as_ref()
                    .is_some_and(|o| o.events == 1 && o.bytes > 0)
            );
            ensure!(h.calls.load(Ordering::SeqCst) == 1);
            h.fixture.service.shutdown().await?;
        }
    }
    Ok(())
}
