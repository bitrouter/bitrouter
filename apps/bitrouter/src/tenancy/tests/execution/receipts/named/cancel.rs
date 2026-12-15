//! A caller cancel stops the upstream read and settles a `cancelled` receipt
//! that carries the provider usage reported before the cancel.
use super::*;
use bitrouter_ai::executions::{FailureClass, Outcome, View};

type Chunk = std::result::Result<axum::body::Bytes, std::io::Error>;

/// A provider stream that sends `frames`, then never sends anything else.
fn stalled(frames: Vec<Value>, named: bool) -> Script {
    Arc::new(move || {
        let body = frames
            .iter()
            .map(|frame| match frame["type"].as_str().filter(|_| named) {
                Some(kind) => format!("event: {kind}\ndata: {frame}\n\n"),
                None => format!("data: {frame}\n\n"),
            })
            .collect::<String>();
        let first = futures::stream::iter([Ok::<_, std::io::Error>(axum::body::Bytes::from(body))]);
        axum::body::Body::from_stream(first.chain(futures::stream::pending::<Chunk>()))
    })
}

/// Submit, read `outputs` native frames and cancel while the provider stalls.
async fn cancelled_midstream(
    h: &Harness,
    protocol: &str,
    outputs: usize,
) -> Result<(GatewayClient, View)> {
    let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
    let submission: Submission = serde_json::from_value(json!({
        "spec_version": bitrouter_ai::executions::SPEC_VERSION,
        "routing": {"policy": h.revision.revision_id},
        "input": {"protocol": protocol, "body": h.request}
    }))?;
    let headers = (protocol == "messages").then(|| MessagesHeaders {
        version: Some("2023-06-01".into()),
        beta: Vec::new(),
    });
    let Submitted::Opened(mut stream) = client
        .put_execution("ex_cancel", &submission, headers.as_ref())
        .await?
    else {
        anyhow::bail!("expected first {protocol} submission");
    };
    for index in 0..outputs {
        let Some(Ok(Event::Output(frame))) = tokio::time::timeout(TIMEOUT, stream.next()).await?
        else {
            anyhow::bail!("missing {protocol} output {index}");
        };
        ensure!(frame.terminal.is_none());
    }
    let view = client.cancel_execution("ex_cancel").await?;
    let mut cancelled = false;
    let mut inline = None;
    while let Some(event) = tokio::time::timeout(TIMEOUT, stream.next()).await? {
        match event? {
            Event::ExecutionError(error) => {
                ensure!(!cancelled && error.error.code == "execution_cancelled");
                cancelled = true;
            }
            Event::Receipt(receipt) => {
                ensure!(cancelled);
                inline = Some(*receipt);
            }
            other => anyhow::bail!("unexpected {protocol} event after cancel: {other:?}"),
        }
    }
    ensure!(cancelled && inline.is_some() && inline == view.receipt);
    Ok((client, view))
}

/// The cancelled receipt names the caller, not an attempt or the platform.
fn caller_cancelled(view: &View) -> Result<&bitrouter_ai::executions::Attempt> {
    ensure!(view.state == State::Cancelled, "{view:?}");
    let receipt = view.receipt.as_ref().context("cancelled receipt")?;
    let failure = receipt.failure.as_ref().context("cancel evidence")?;
    ensure!(
        failure.class == FailureClass::CallerCancelled
            && failure.attempt_id.is_none()
            && failure.upstream_status.is_none(),
        "{failure:?}"
    );
    ensure!(receipt.attempts.len() == 1, "{receipt:?}");
    let attempt = &receipt.attempts[0];
    ensure!(attempt.outcome == Outcome::Cancelled && attempt.finish_reason.is_none());
    Ok(attempt)
}

#[tokio::test]
async fn caller_cancel_settles_cancelled_with_the_partial_provider_usage() -> Result<()> {
    let start = json!({"type":"message_start","message":{"id":"msg_cancel","type":"message",
        "role":"assistant","model":"model-a","content":[],"stop_reason":null,"stop_sequence":null,
        "usage":{"input_tokens":11,"output_tokens":1,"cache_read_input_tokens":3,"cache_creation_input_tokens":2}}});
    let frames = vec![
        start,
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}),
    ];
    let h = Harness::scripted("messages", stalled(frames, true), None, None).await?;
    let (client, view) = cancelled_midstream(&h, "messages", 3).await?;
    let attempt = caller_cancelled(&view)?;
    // The provider's message_start report: 11 input plus 2 cache writes are
    // uncached (13), 3 cache reads are cached, and one output token.
    let usage = attempt.usage.as_ref().context("partial provider usage")?;
    ensure!(
        usage.uncached_input_tokens == Some(13)
            && usage.cached_input_tokens == Some(3)
            && usage.output_tokens == Some(1),
        "{usage:?}"
    );
    let output = view
        .receipt
        .as_ref()
        .and_then(|receipt| receipt.output.as_ref())
        .context("output progress")?;
    ensure!(output.events == 3);
    // Idempotent: GET, a repeated cancel and a fence all return the same view.
    ensure!(client.get_execution("ex_cancel").await? == view);
    ensure!(client.cancel_execution("ex_cancel").await? == view);
    ensure!(client.fence_execution("ex_cancel").await? == view);
    ensure!(h.calls.load(Ordering::SeqCst) == 1);
    h.fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn caller_cancel_without_reported_usage_has_null_usage() -> Result<()> {
    let chunk = json!({"id":"chatcmpl-cancel","object":"chat.completion.chunk","created":0,
        "model":"model-a","choices":[{"index":0,"delta":{"role":"assistant","content":"partial"},"finish_reason":null}]});
    let h = Harness::scripted(PROTOCOL, stalled(vec![chunk], false), None, None).await?;
    let (client, view) = cancelled_midstream(&h, PROTOCOL, 1).await?;
    // Chat reports usage only at the end of its stream; Core estimates nothing.
    ensure!(caller_cancelled(&view)?.usage.is_none());
    ensure!(client.get_execution("ex_cancel").await? == view);
    ensure!(h.calls.load(Ordering::SeqCst) == 1);
    h.fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn cancel_of_settled_or_missing_executions_changes_nothing() -> Result<()> {
    let h = Harness::with_reply(
        PROTOCOL,
        StatusCode::OK,
        serde_json::to_string(&json_response(PROTOCOL, full_usage(PROTOCOL))?)?,
        false,
        None,
    )
    .await?;
    let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
    let request: Submission = serde_json::from_value(json!({
        "spec_version": bitrouter_ai::executions::SPEC_VERSION,
        "routing": {"policy": h.revision.revision_id},
        "input": {"protocol": PROTOCOL, "body": h.request}
    }))?;
    let Submitted::Opened(mut stream) = client.put_execution(TEST_ID, &request, None).await? else {
        anyhow::bail!("expected first submission");
    };
    while tokio::time::timeout(TIMEOUT, stream.next())
        .await?
        .is_some()
    {}
    let settled = client.get_execution(TEST_ID).await?;
    ensure!(settled.state == State::Succeeded);
    ensure!(client.cancel_execution(TEST_ID).await? == settled);
    let fenced = client.fence_execution("ex_fenced").await?;
    ensure!(client.cancel_execution("ex_fenced").await? == fenced);
    ensure!(matches!(
        client.cancel_execution("ex_missing").await,
        Err(ExecutionError::Service(error)) if error.status == 404
    ));
    // A retired version fails before any lookup.
    let response = Harness::client(false)?
        .put(format!("{}/v1beta/executions/{TEST_ID}/cancel", h.base))
        .bearer_auth(h.credential.secret.as_deref().context("bearer")?)
        .json(&json!({"spec_version": "executions/1.0.0-beta.2"}))
        .send()
        .await?;
    ensure!(response.status() == StatusCode::BAD_REQUEST);
    ensure!(h.calls.load(Ordering::SeqCst) == 1);
    h.fixture.service.shutdown().await?;
    Ok(())
}
