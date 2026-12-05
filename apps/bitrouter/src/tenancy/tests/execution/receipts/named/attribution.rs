//! Attributed failure evidence on the `beta.2` lifecycle read.
use super::*;
use bitrouter_ai::executions::{
    Outcome,
    lifecycle::{Facts, FailureClass, Party, Version},
};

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
        "spec_version": "executions/1.0.0-beta.1",
        "routing": {"policy": h.revision.revision_id},
        "input": {"protocol": protocol, "body": h.request}
    }))?)
}

/// Submit, read output frames until EOF or `stop` frames, and return them.
async fn submit(
    client: &GatewayClient,
    request: &Submission,
    stop: Option<usize>,
) -> Result<Vec<bitrouter_ai::executions::Output>> {
    let Submitted::Opened(mut stream) = client.put_execution(TEST_ID, request, None).await? else {
        anyhow::bail!("expected first named execution");
    };
    let mut frames = Vec::new();
    while let Some(item) = tokio::time::timeout(TIMEOUT, stream.next()).await? {
        match item {
            Ok(Event::Output(frame)) => frames.push(frame),
            Ok(Event::Receipt(_)) => {}
            // A truncated submission stream reports incomplete output.
            Err(_) => break,
        }
        if stop.is_some_and(|count| frames.len() >= count) {
            break;
        }
    }
    Ok(frames)
}

/// Poll until the terminal receipt commits, then check that the beta.1 read is
/// unchanged by the evidence beta.2 adds.
async fn settled(client: &GatewayClient) -> Result<Facts> {
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        let facts = client
            .execution_lifecycle_version(TEST_ID, Version::Beta2)
            .await?;
        if facts.ended_at.is_some() {
            let beta1 = client.execution_lifecycle(TEST_ID).await?;
            ensure!(beta1.spec_version == Version::Beta1);
            ensure!(beta1.output.is_none() && beta1.failure.is_none());
            ensure!(beta1.execution == facts.execution && beta1.ended_at == facts.ended_at);
            let receipt = facts
                .execution
                .receipt
                .as_ref()
                .context("terminal receipt")?;
            // Re-procurement stays with the caller: one upstream attempt.
            ensure!(receipt.attempts.len() == 1);
            return Ok(facts);
        }
        ensure!(
            tokio::time::Instant::now() < deadline,
            "terminal not settled"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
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
        let request = submission(&h)?;
        let frames = submit(&client, &request, None).await?;
        ensure!(frames.is_empty(), "no output before the failure");
        tokio::time::timeout(TIMEOUT, h.received.recv())
            .await?
            .context("provider request")?;
        let facts = settled(&client).await?;
        ensure!(facts.execution.state == State::Failed, "{facts:?}");
        let failure = facts.failure.as_ref().context("failure evidence")?;
        ensure!(
            failure.party == Party::Upstream && failure.class == FailureClass::UpstreamError,
            "{failure:?}"
        );
        ensure!(failure.upstream_status == Some(500) && failure.progress_floor_secs.is_none());
        let output = facts.output.as_ref().context("output progress")?;
        ensure!(output.events == 0 && output.bytes == 0 && output.last_output_at.is_none());
        ensure!(facts.first_output_at.is_none());
        ensure!(time(Some(&failure.observed_at))? <= time(facts.ended_at.as_deref())?);
        ensure!(h.calls.load(Ordering::SeqCst) == 1);
        // Only the lifecycle read selects a version, and only an exact one.
        let raw = reqwest::Client::new();
        let secret = h.credential.secret.as_deref().context("credential")?;
        for (suffix, expected) in [
            (
                "/lifecycle?spec_version=executions-lifecycle%2F1.0.0-beta.1",
                200,
            ),
            (
                "/lifecycle?spec_version=executions-lifecycle/1.0.0-beta.2",
                200,
            ),
            (
                "/lifecycle?spec_version=executions-lifecycle/1.0.0-beta.3",
                400,
            ),
            (
                "/lifecycle?spec_version=executions-lifecycle/1.0.0-beta.2&x=1",
                400,
            ),
            ("?spec_version=executions-lifecycle/1.0.0-beta.2", 400),
        ] {
            let status = raw
                .get(format!("{}/v1beta/executions/{TEST_ID}{suffix}", h.base))
                .bearer_auth(secret)
                .send()
                .await?
                .status();
            ensure!(status.as_u16() == expected, "{suffix}: {status}");
        }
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
        let frames = submit(&client, &submission(&h)?, None).await?;
        ensure!(
            frames.len() == 1 && frames[0].terminal.is_none(),
            "{frames:?}"
        );
        let facts = settled(&client).await?;
        // The broken accepted stream is a failed generation, not unknown work.
        ensure!(facts.execution.state == State::Failed, "{facts:?}");
        let receipt = facts.execution.receipt.as_ref().context("receipt")?;
        ensure!(receipt.attempts[0].outcome == Outcome::Failed);
        let failure = facts.failure.as_ref().context("failure evidence")?;
        ensure!(
            failure.party == Party::Upstream && failure.class == FailureClass::UpstreamDisconnect,
            "{failure:?}"
        );
        ensure!(failure.upstream_status == Some(200));
        let output = facts.output.as_ref().context("output progress")?;
        let expected = CHUNK.trim_start_matches("data: ").trim_end().len();
        ensure!(output.events == 1 && output.bytes == u64::try_from(expected)?);
        ensure!(output.last_output_at.is_some() && facts.first_output_at.is_some());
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
        let frames = submit(&client, &submission(&h)?, None).await?;
        ensure!(frames.len() == 1);
        let facts = settled(&client).await?;
        ensure!(facts.execution.state == State::Failed, "{facts:?}");
        let failure = facts.failure.as_ref().context("failure evidence")?;
        ensure!(
            failure.party == Party::Upstream && failure.class == FailureClass::UpstreamStall,
            "{failure:?}"
        );
        ensure!(failure.progress_floor_secs == Some(1) && failure.upstream_status == Some(200));
        let output = facts.output.as_ref().context("output progress")?;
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
        let frames = submit(&client, &submission(&h)?, Some(1)).await?;
        ensure!(frames.len() == 1 && frames[0].terminal.is_none());
        let facts = settled(&client).await?;
        // The disconnect neither cancels nor fails the upstream work.
        ensure!(facts.execution.state == State::Succeeded, "{facts:?}");
        ensure!(facts.failure.is_none());
        let output = facts.output.as_ref().context("output progress")?;
        ensure!(output.events == 4, "{output:?}");
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn named_native_error_events_are_not_disconnects() -> Result<()> {
    for (native, party, class) in [
        (
            Some("invalid_request_error"),
            Party::Request,
            FailureClass::RequestRejected,
        ),
        (
            Some("overloaded_error"),
            Party::Upstream,
            FailureClass::UpstreamError,
        ),
        (None, Party::Upstream, FailureClass::UpstreamDisconnect),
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
        let frames = submit(&client, &submission_for(&h, "messages")?, None).await?;
        ensure!(!frames.is_empty(), "{native:?}: partial output");
        let facts = settled(&client).await?;
        ensure!(
            facts.execution.state == State::Failed,
            "{native:?}: {facts:?}"
        );
        let receipt = facts.execution.receipt.as_ref().context("receipt")?;
        ensure!(receipt.attempts[0].outcome == Outcome::Failed);
        let failure = facts.failure.as_ref().context("failure evidence")?;
        // The HTTP status stays the observed 200; the native category decides.
        ensure!(
            failure.party == party
                && failure.class == class
                && failure.upstream_status == Some(200),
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
        let frames = submit(&client, &submission(&h)?, None).await?;
        ensure!(frames.is_empty());
        let facts = settled(&client).await?;
        ensure!(facts.execution.state == State::Failed, "{facts:?}");
        let receipt = facts.execution.receipt.as_ref().context("receipt")?;
        ensure!(receipt.attempts[0].outcome == Outcome::Failed);
        let failure = facts.failure.as_ref().context("failure evidence")?;
        ensure!(
            failure.party == Party::Upstream
                && failure.class == FailureClass::UpstreamStall
                && failure.upstream_status.is_none()
                && failure.progress_floor_secs == Some(1),
            "{failure:?}"
        );
        let output = facts.output.as_ref().context("output progress")?;
        ensure!(output.events == 0 && output.last_output_at.is_none());
        let silent = time(Some(&failure.observed_at))? - time(facts.accepted_at.as_deref())?;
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
        let frames = submit(&client, &submission(&h)?, None).await?;
        ensure!(
            frames.last().is_some_and(|frame| frame.terminal.is_some()),
            "{frames:?}"
        );
        let facts = settled(&client).await?;
        ensure!(facts.execution.state == State::Succeeded, "{facts:?}");
        ensure!(facts.failure.is_none());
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
        submit(&client, &submission(&h)?, None).await?;
        let facts = settled(&client).await?;
        ensure!(facts.execution.state == State::Succeeded, "{facts:?}");
        ensure!(facts.failure.is_none());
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
        submit(&client, &submission(&h)?, None).await?;
        let facts = settled(&client).await?;
        ensure!(facts.execution.state == State::Failed, "{facts:?}");
        let failure = facts.failure.as_ref().context("failure evidence")?;
        ensure!(
            failure.class == FailureClass::UpstreamStall && failure.progress_floor_secs == Some(1),
            "{failure:?}"
        );
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}
