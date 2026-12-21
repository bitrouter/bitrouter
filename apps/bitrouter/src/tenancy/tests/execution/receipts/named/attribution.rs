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
        "spec_version": "executions/1.0.0-beta.4",
        "routing": {"policy": h.revision.revision_id},
        "input": {"protocol": protocol, "body": h.request}
    }))?)
}

/// Output frames and the inline receipt, if the caller read that far.
struct Seen {
    frames: Vec<bitrouter_ai::executions::Output>,
    error: Option<bitrouter_ai::executions::conversion::ExecutionError>,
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
        error: None,
        receipt: None,
    };
    while let Some(item) = tokio::time::timeout(TIMEOUT, stream.next()).await? {
        match item {
            Ok(Event::Output(frame)) => seen.frames.push(frame),
            Ok(Event::ExecutionError(error)) => {
                ensure!(seen.error.is_none());
                seen.error = Some(error);
            }
            Ok(Event::SourceEvidence(_)) => anyhow::bail!("unrequested private source evidence"),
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
    for (status, code, class, streamed) in [
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            "upstream_rejected",
            FailureClass::RequestRejected,
            false,
        ),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            "upstream_rejected",
            FailureClass::RequestRejected,
            true,
        ),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "upstream_error",
            FailureClass::UpstreamError,
            false,
        ),
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "upstream_error",
            FailureClass::UpstreamError,
            true,
        ),
    ] {
        let body = json!({"error":{"message":"seller fault","type":"server_error"}});
        let mut h = Harness::with_reply(
            PROTOCOL,
            status,
            serde_json::to_string(&body)?,
            streamed,
            None,
        )
        .await?;
        let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
        let seen = submit(&client, &submission(&h)?, None).await?;
        ensure!(seen.frames.is_empty(), "no output before the failure");
        let error = &seen.error.as_ref().context("outer execution_error")?.error;
        ensure!(error.code == code && error.upstream_status == Some(status.as_u16()));
        tokio::time::timeout(TIMEOUT, h.received.recv())
            .await?
            .context("provider request")?;
        let (view, receipt) = settled(&client, seen.receipt.as_ref()).await?;
        ensure!(view.state == State::Failed, "{view:?}");
        let failure = attributed(&receipt, class)?;
        ensure!(
            failure.upstream_status == Some(status.as_u16())
                && failure.progress_floor_secs.is_none()
        );
        ensure!(receipt.attempts[0].upstream_error.as_ref() == Some(error));
        ensure!(
            receipt
                .presentation
                .as_ref()
                .is_some_and(|p| p.error.is_none())
        );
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
        let Submitted::Opened(mut events) = client
            .put_execution_retained(TEST_ID, &submission(&h)?, None)
            .await?
        else {
            anyhow::bail!("expected first retained execution");
        };
        let Some(Ok(Event::Output(first))) = tokio::time::timeout(TIMEOUT, events.next()).await?
        else {
            anyhow::bail!("expected initial native output");
        };
        ensure!(first.terminal.is_none());
        drop(events);
        let (view, receipt) = settled(&client, None).await?;
        // The disconnect neither cancels nor fails the upstream work.
        ensure!(view.state == State::Succeeded, "{view:?}");
        ensure!(receipt.failure.is_none());
        let output = receipt.output.as_ref().context("output progress")?;
        ensure!(output.events == 4, "{output:?}");
        let recovered = client.execution_output(TEST_ID).await?;
        let frames = recovered
            .lines()
            .map(serde_json::from_str)
            .collect::<std::result::Result<Vec<bitrouter_ai::executions::Output>, _>>()?;
        ensure!(
            frames.len() == 4 && serde_json::to_value(&frames[0])? == serde_json::to_value(&first)?
        );
        ensure!(frames.last().is_some_and(|frame| frame.terminal.is_some()));
        ensure!(h.calls.load(Ordering::SeqCst) == 1);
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
            && receipt.input_protocol.is_none()
            && receipt.presentation.is_none()
            && receipt.attempts.len() == upgraded.attempts.len()
            && receipt.owner == upgraded.owner
            && receipt.accepted_at == upgraded.accepted_at
            && receipt.first_output_at == upgraded.first_output_at
            && receipt.ended_at == upgraded.ended_at
            && receipt.revision == upgraded.revision
    );
    for (historical, current) in receipt.attempts.iter().zip(&upgraded.attempts) {
        ensure!(
            historical.attempt_id == current.attempt_id
                && historical.deployment.starts_with("observed1_")
        );
        ensure!(
            historical.outcome == current.outcome
                && historical.usage == current.usage
                && historical.finish_reason == current.finish_reason
        );
        ensure!(
            historical.target_protocol.is_none()
                && historical.upstream_error.is_none()
                && historical.source_evidence.is_none()
        );
    }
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
        ensure!(seen.error.is_some() && seen.receipt.is_some());
        let (view, receipt) = settled(&client, seen.receipt.as_ref()).await?;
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
        ("audio_too_large", FailureClass::RequestRejected),
        ("content_policy_violation", FailureClass::RequestRejected),
    ] {
        let usage = if code == "audio_too_large" {
            full_usage("responses")
        } else {
            Value::Null
        };
        let mut failed = json_response("responses", usage)?;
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
                seen.frames.is_empty()
                    && seen.error.as_ref().is_some_and(|e| e.error.stage
                        == bitrouter_ai::executions::conversion::Stage::Upstream
                        && e.error.upstream_status == Some(200)),
                "{code} stream={stream}"
            );
            let error = &seen.error.as_ref().context("outer execution_error")?.error;
            let expected = if class == FailureClass::RequestRejected {
                "upstream_rejected"
            } else {
                "upstream_error"
            };
            ensure!(error.code == expected, "{code} stream={stream}: {error:?}");
            let inline = seen
                .receipt
                .context("inline receipt after response.failed")?;
            let (view, receipt) = settled(&client, Some(&inline)).await?;
            ensure!(view.state == State::Failed && receipt.attempts[0].outcome == Outcome::Failed);
            let failure = attributed(&receipt, class)?;
            ensure!(failure.upstream_status == Some(200));
            if code == "audio_too_large" {
                let usage = receipt.attempts[0].usage.as_ref().context("failed usage")?;
                ensure!(
                    usage.cached_input_tokens == Some(3) && usage.output_tokens == Some(7),
                    "{usage:?}"
                );
            }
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

#[tokio::test]
async fn original_entity_is_scoped_and_bound_to_one_receipt() -> Result<()> {
    use crate::tenancy::command::Command;
    use base64::Engine;
    use bitrouter_ai::tenancy::authority::Permission;
    use sha2::{Digest, Sha256};
    // Preserve CRLF, comments and all original JSON spelling.
    let original = format!(": captured\r\n\r\n{CHUNK}{REST}");
    let h = Harness::with_reply(PROTOCOL, StatusCode::OK, original.clone(), true, None).await?;
    let mut request = submission(&h)?;
    request.source_evidence = true;
    let mut restricted = h.fixture.issuance("without-source-permission").await?;
    restricted
        .permissions
        .retain(|p| *p != Permission::ExecutionEvidenceRead);
    let issued = crate::tenancy::tests::issued(
        h.fixture
            .service
            .execute(
                h.fixture.operator.clone(),
                Command::Issue(h.fixture.tenant.clone(), restricted),
            )
            .await
            .map_err(failure)?,
    )?;
    let restricted = GatewayClient::new(&h.base, issued.secret.as_deref())?;
    ensure!(
        matches!(restricted.put_execution(TEST_ID, &request, None).await,
            Err(ExecutionError::Service(error)) if error.status == 403)
    );
    ensure!(h.calls.load(Ordering::SeqCst) == 0);
    let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
    let Submitted::Opened(mut stream) = client.put_execution(TEST_ID, &request, None).await? else {
        anyhow::bail!("expected admission")
    };
    let mut bytes = Vec::new();
    let mut next = 0;
    let mut attempt = None;
    let mut receipt = None;
    while let Some(event) = tokio::time::timeout(TIMEOUT, stream.next()).await? {
        match event? {
            Event::SourceEvidence(chunk) => {
                ensure!(chunk.execution_id == TEST_ID && chunk.seq == next);
                ensure!(attempt.get_or_insert(chunk.attempt_id.clone()) == &chunk.attempt_id);
                bytes.extend(base64::engine::general_purpose::STANDARD.decode(chunk.data_b64)?);
                next += 1;
            }
            Event::Output(_) => {}
            Event::Receipt(facts) => receipt = Some(facts),
            Event::ExecutionError(error) => anyhow::bail!("unexpected {error:?}"),
        }
    }
    ensure!(bytes == original.as_bytes());
    let receipt = receipt.context("missing evidence receipt")?;
    let fact = &receipt.attempts[0];
    ensure!(attempt.as_deref() == Some(fact.attempt_id.as_str()));
    let evidence = fact.source_evidence.as_ref().context("source digest")?;
    ensure!(evidence.complete && evidence.byte_count == u64::try_from(bytes.len())?);
    ensure!(evidence.sha256 == hex::encode(Sha256::digest(&bytes)));
    ensure!(h.calls.load(Ordering::SeqCst) == 1);
    ensure!(client.get_execution(TEST_ID).await?.receipt.as_ref() == Some(receipt.as_ref()));
    h.fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn revoked_source_reader_gets_no_subsequent_private_chunks() -> Result<()> {
    use crate::tenancy::command::Command;
    use bitrouter_ai::tenancy::authority::{BindingPut, TenantRole};
    use sha2::{Digest, Sha256};
    use tower::ServiceExt;

    let h = Harness::with_reply(
        PROTOCOL,
        StatusCode::OK,
        format!("{CHUNK}{REST}"),
        true,
        None,
    )
    .await?;
    let mut submission = submission(&h)?;
    submission.source_evidence = true;
    let token = h.credential.secret.as_deref().context("tenant token")?;
    let request = axum::http::Request::put(format!("/v1beta/executions/{TEST_ID}"))
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(axum::body::Body::from(serde_json::to_vec(&submission)?))?;
    // Pull the HTTP body directly. Unlike buffering the small stream inside
    // an HTTP client, this leaves the next private frame awaiting actual release.
    let router = crate::tenancy::http::inference_router(Router::new(), h.fixture.service.clone());
    let response = router.oneshot(request).await?;
    ensure!(response.status() == StatusCode::CREATED);
    let mut stream = response.into_body().into_data_stream();
    let first = tokio::time::timeout(TIMEOUT, stream.next())
        .await?
        .context("first chunk")??;
    ensure!(first.starts_with(b"event: source_evidence\n"));
    let output = tokio::time::timeout(TIMEOUT, stream.next())
        .await?
        .context("first model output")??;
    ensure!(output.starts_with(b"event: output\n"));

    let fixture = &h.fixture;
    let narrowing = BindingPut {
        operation_id: "remove-private-evidence".try_into()?,
        expected_revision: fixture.binding_result.resource_revision.clone(),
        principal_id: fixture.principal.clone(),
        role: TenantRole::Editor,
        scope: crate::tenancy::mutation::tenant_scope(),
        expires_at: crate::tenancy::tests::expiry()?,
        expected_management_owner: Some(match &fixture.operator {
            crate::tenancy::model::Caller::Installation(id) => id.clone(),
            _ => anyhow::bail!("expected installation operator"),
        }),
        installation_id: fixture.installation.clone(),
    };
    crate::tenancy::tests::result(
        fixture
            .service
            .execute(
                fixture.operator.clone(),
                Command::Binding(fixture.tenant.clone(), fixture.binding.clone(), narrowing),
            )
            .await
            .map_err(failure)?,
    )?;
    let mut receipt_seen = false;
    while let Some(bytes) = tokio::time::timeout(TIMEOUT, stream.next()).await? {
        let bytes = bytes?;
        ensure!(
            !bytes.starts_with(b"event: source_evidence\n"),
            "revoked private frame was released"
        );
        receipt_seen |= bytes.starts_with(b"event: receipt\n");
    }
    ensure!(receipt_seen);
    let client = GatewayClient::new(&h.base, Some(token))?;
    let receipt = client
        .get_execution(TEST_ID)
        .await?
        .receipt
        .context("receipt after evidence grant narrowing")?;
    let [attempt] = receipt.attempts.as_slice() else {
        anyhow::bail!("expected one attempt");
    };
    let capture = attempt
        .source_evidence
        .as_ref()
        .context("captured prefix")?;
    ensure!(!capture.complete && capture.byte_count == CHUNK.len() as u64);
    ensure!(capture.sha256 == hex::encode(Sha256::digest(CHUNK.as_bytes())));
    h.fixture.service.shutdown().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn private_reasoning_and_provider_tools_never_become_client_actions() -> Result<()> {
    use crate::tenancy::tests::resources::pinned_attribution::with_published_target;
    use bitrouter_ai::{
        executions::{
            Protocol,
            conversion::{PresentationState, Stage},
        },
        tenancy::ordered::GenerationProtocol,
    };
    let mut complete = json_response("messages", full_usage("messages"))?;
    complete["content"] = json!([{"type":"text","text":"hello"},{"type":"thinking","thinking":"content","signature":"private"}]);
    let events = [
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":{"type":"thinking","thinking":""}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"thinking_delta","thinking":"content"}}),
        json!({"type":"content_block_delta","index":1,"delta":{"type":"signature_delta","signature":"private"}}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":7}}),
        json!({"type":"message_stop"}),
    ];
    let mut streamed = String::from(MESSAGE_START);
    for e in events {
        let kind = e["type"].as_str().context("type")?;
        streamed.push_str(&format!("event: {kind}\ndata: {e}\n\n"));
    }
    let mut tool_result = json_response("messages", full_usage("messages"))?;
    let server_tool = json!({"type":"server_tool_use","id":"srvtoolu_1","name":"web_search","input":{"query":"Paris"}});
    tool_result["content"] = json!([{"type":"text","text":"hello"}, server_tool]);
    let tool_stream = [
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":server_tool}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":7}}),
        json!({"type":"message_stop"}),
    ].into_iter().fold(String::from(MESSAGE_START), |mut stream, event| {
        use std::fmt::Write;
        if let Some(kind) = event["type"].as_str() {
            let _ = write!(stream, "event: {kind}\ndata: {event}\n\n");
        }
        stream
    });
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let router = Router::new().route(
        "/v1/messages",
        post(move |Json(input): Json<Value>| {
            let tool = count.fetch_add(1, Ordering::SeqCst) >= 2;
            let response = if input["stream"] == true {
                let body = if tool { &tool_stream } else { &streamed };
                ([("content-type", "text/event-stream")], body.clone()).into_response()
            } else {
                Json(if tool {
                    tool_result.clone()
                } else {
                    complete.clone()
                })
                .into_response()
            };
            async move { response }
        }),
    );
    with_published_target(
        Default::default(),
        router,
        GenerationProtocol::Messages,
        false,
        |_| {},
        async |client, template, _| {
            for (id, streaming) in [
                ("signed-buffered", false),
                ("signed-streamed", true),
                ("server-tool-buffered", false),
                ("server-tool-streamed", true),
            ] {
                let mut submission = template.clone();
                submission.input.protocol = Protocol::ChatCompletions;
                submission.input.body = serde_json::from_value(json!({
                    "model": "pinned-route",
                    "messages": [{"role": "user", "content": "hello"}],
                    "max_completion_tokens": 20,
                    "stream": streaming
                }))?;
                let Submitted::Opened(mut opened) =
                    client.put_execution(id, &submission, None).await?
                else {
                    anyhow::bail!("expected new execution");
                };
                let mut errors = 0;
                let mut frames = 0;
                let mut seen = None;
                while let Some(event) = tokio::time::timeout(TIMEOUT, opened.next()).await? {
                    match event? {
                        Event::Output(frame) => {
                            ensure!(errors == 0 && frame.terminal.is_none());
                            if let bitrouter_ai::executions::OutputData::Json(data) = &frame.data {
                                ensure!(!data.as_json().contains("tool_calls"));
                                ensure!(!data.as_json().contains("srvtoolu_1"));
                            }
                            frames += 1;
                        }
                        Event::ExecutionError(failure) => {
                            ensure!(failure.error.stage == Stage::ResponseConversion);
                            ensure!(failure.error.code == "output_unrepresentable");
                            ensure!(failure.error.upstream_status.is_none());
                            errors += 1;
                        }
                        Event::Receipt(facts) => {
                            ensure!(errors == 1);
                            seen = Some(facts);
                        }
                        Event::SourceEvidence(_) => anyhow::bail!("unexpected source evidence"),
                    }
                }
                ensure!(errors == 1 && (frames > 0) == streaming);
                let facts = seen.context("projected receipt")?;
                ensure!(facts.state == Outcome::Failed);
                let presentation = facts
                    .presentation
                    .as_ref()
                    .context("missing presentation")?;
                ensure!(
                    presentation.state == PresentationState::Failed && presentation.error.is_some()
                );
                let [attempt] = facts.attempts.as_slice() else {
                    anyhow::bail!("expected one attempt");
                };
                ensure!(attempt.outcome == Outcome::Succeeded && attempt.upstream_error.is_none());
                ensure!(
                    attempt.finish_reason == Some(bitrouter_ai::executions::FinishReason::Stop)
                );
                ensure!(attempt.usage.as_ref().and_then(|u| u.output_tokens) == Some(7));
                ensure!(client.get_execution(id).await?.receipt.as_ref() == Some(facts.as_ref()));
            }
            Ok(())
        },
    )
    .await?;
    ensure!(calls.load(Ordering::SeqCst) == 4);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn explicit_replacement_keeps_rejected_and_successful_attempts_independent() -> Result<()> {
    use crate::tenancy::tests::resources::pinned_attribution::with_published_target;
    use bitrouter_ai::{
        executions::{Protocol, Routing, conversion::Stage},
        tenancy::ordered::GenerationProtocol,
    };
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let success = json_response("messages", full_usage("messages"))?;
    let router = Router::new().route(
        "/v1/messages",
        post(move |Json(input): Json<Value>| {
            counter.fetch_add(1, Ordering::SeqCst);
            let reply = if input["model"] == "model-a" {
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    Json(json!({"error":{"type":"rate_limit_error"}})),
                )
                    .into_response()
            } else {
                Json(success.clone()).into_response()
            };
            async move { reply }
        }),
    );
    with_published_target(
        Default::default(),
        router,
        GenerationProtocol::Messages,
        false,
        |_| {},
        async |client, template, deployments| {
            let mut submission = template.clone();
            submission.input.protocol = Protocol::ChatCompletions;
            submission.input.body = serde_json::from_value(json!({
                "model": "pinned-route",
                "messages": [{"role": "user", "content": "hello"}],
                "max_completion_tokens": 20,
                "stream": false
            }))?;
            submission.routing = Some(Routing::Targets {
                targets: deployments.to_vec(),
            });
            let Submitted::Opened(mut opened) = client
                .put_execution("replacement", &submission, None)
                .await?
            else {
                anyhow::bail!("expected admission");
            };
            let mut terminal = false;
            let mut receipt = None;
            while let Some(event) = tokio::time::timeout(TIMEOUT, opened.next()).await? {
                match event? {
                    Event::Output(output) => {
                        ensure!(!terminal && output.terminal.is_some());
                        terminal = true;
                    }
                    Event::Receipt(facts) => {
                        ensure!(terminal);
                        receipt = Some(facts);
                    }
                    other => anyhow::bail!("unexpected event {other:?}"),
                }
            }
            let receipt = receipt.context("missing receipt")?;
            let [first, second] = receipt.attempts.as_slice() else {
                anyhow::bail!("expected ordered replacement: {receipt:?}");
            };
            ensure!(receipt.state == Outcome::Succeeded && calls.load(Ordering::SeqCst) == 2);
            ensure!(first.deployment == deployments[0] && second.deployment == deployments[1]);
            let error = first
                .upstream_error
                .as_ref()
                .context("missing first rejection")?;
            ensure!(first.outcome == Outcome::Failed && error.stage == Stage::Upstream);
            ensure!(error.code == "upstream_rate_limited" && error.upstream_status == Some(429));
            ensure!(error.attempt_id.as_ref() == Some(&first.attempt_id));
            ensure!(first.usage.is_none() && first.finish_reason.is_none());
            ensure!(second.outcome == Outcome::Succeeded && second.upstream_error.is_none());
            ensure!(second.usage.as_ref().and_then(|usage| usage.output_tokens) == Some(7));
            ensure!(
                client.get_execution("replacement").await?.receipt.as_ref()
                    == Some(receipt.as_ref())
            );
            Ok(())
        },
    )
    .await
}

#[tokio::test]
async fn bare_chat_sentinel_and_real_provider_error_have_distinct_capture_verdicts() -> Result<()> {
    for (body, streaming, code, complete) in [
        ("data: [DONE]\n\n", true, "upstream_invalid_output", false),
        (
            r#"{"error":{"message":"private buffered failure","status":500}}"#,
            false,
            "upstream_error",
            true,
        ),
        (
            "data: {\"error\":{\"message\":\"private provider failure\",\"status\":500}}\n\n",
            true,
            "upstream_error",
            true,
        ),
    ] {
        let h =
            Harness::with_reply(PROTOCOL, StatusCode::OK, body.to_owned(), streaming, None).await?;
        let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
        let mut request = submission(&h)?;
        request.source_evidence = true;
        let Submitted::Opened(mut stream) = client.put_execution(TEST_ID, &request, None).await?
        else {
            anyhow::bail!("expected admission")
        };
        let mut errors = 0;
        let mut receipt = None;
        while let Some(event) = tokio::time::timeout(TIMEOUT, stream.next()).await? {
            match event? {
                Event::SourceEvidence(_) => {}
                Event::ExecutionError(error) => {
                    ensure!(error.error.code == code && error.error.upstream_status == Some(200));
                    errors += 1;
                }
                Event::Receipt(facts) => {
                    ensure!(errors == 1);
                    receipt = Some(facts);
                }
                Event::Output(_) => {
                    anyhow::bail!("failing native terminal produced successful model output")
                }
            }
        }
        let receipt = receipt.context("missing failed receipt")?;
        let [attempt] = receipt.attempts.as_slice() else {
            anyhow::bail!("expected one attempt")
        };
        ensure!(
            attempt.outcome == Outcome::Failed
                && attempt
                    .source_evidence
                    .as_ref()
                    .is_some_and(|s| s.complete == complete && s.byte_count == body.len() as u64)
        );
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}
