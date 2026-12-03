//! Compare both streaming ingress paths on the same tenant, model and upstream.
use super::*;
use eventsource_stream::Eventsource as _;
use std::time::Instant;

type Timings = (Duration, Duration, Option<Duration>);

#[tokio::test]
#[ignore = "opt-in loopback latency probe; results depend on machine load"]
async fn named_chat_loopback_latency() -> Result<()> {
    const WARMUP: usize = 10;
    const SAMPLES: usize = 100;
    let upstream = concat!(
        "data: {\"id\":\"chatcmpl-native\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"model-a\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl-native\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"model-a\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"id\":\"chatcmpl-native\",\"object\":\"chat.completion.chunk\",\"created\":0,\"model\":\"model-a\",\"choices\":[],\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7,\"total_tokens\":18,\"prompt_tokens_details\":{\"cached_tokens\":3}}}\n\n",
        "data: [DONE]\n\n",
    );
    let mut h = Harness::with_reply(PROTOCOL, StatusCode::OK, upstream.into(), true, None).await?;
    let client = Harness::client(false)?;
    let secret = h.credential.secret.as_deref().context("test credential")?;
    let execution = json!({
        "spec_version": "executions/1.0.0-beta.1",
        "routing": {"policy": h.revision.revision_id},
        "input": {"protocol": PROTOCOL, "body": h.request}
    });
    let mut native = Vec::with_capacity(SAMPLES);
    let mut named = Vec::with_capacity(SAMPLES);
    for i in 0..WARMUP + SAMPLES {
        // Alternate which path goes first within each pair. Both use the same
        // HTTP connection pool, and the fixture emits the same upstream bytes.
        for is_named in [i % 2 == 0, i % 2 != 0] {
            let request = if is_named {
                client
                    .put(format!("{}/v1beta/executions/loopback-{i}", h.base))
                    .bearer_auth(secret)
                    .header("accept", "text/event-stream")
                    .json(&execution)
            } else {
                h.send(&client)
            };
            let timings = measure(request, is_named).await?;
            let sent = tokio::time::timeout(TIMEOUT, h.received.recv())
                .await?
                .context("upstream request")?;
            ensure!(sent["model"] == "model-a" && sent["stream"] == true);
            if i >= WARMUP {
                if is_named {
                    named.push(timings);
                } else {
                    native.push(timings);
                }
            }
        }
    }
    let upstream_calls = h.calls.load(Ordering::SeqCst);
    ensure!(upstream_calls == 2 * (WARMUP + SAMPLES));
    h.fixture.service.shutdown().await?;
    println!(
        "{}",
        json!({
            "samples_per_path": SAMPLES,
            "warmup_per_path": WARMUP,
            "upstream_calls": upstream_calls,
            "native_ttft_ms": percentiles(native.iter().map(|(first, _, _)| *first)),
            "named_ttft_ms": percentiles(named.iter().map(|(first, _, _)| *first)),
            "native_terminal_ms": percentiles(native.iter().map(|(_, terminal, _)| *terminal)),
            "named_terminal_ms": percentiles(named.iter().map(|(_, terminal, _)| *terminal)),
            "named_terminal_to_receipt_ms": percentiles(named.iter().filter_map(|(_, _, receipt)| *receipt)),
        })
    );
    Ok(())
}

async fn measure(request: reqwest::RequestBuilder, named: bool) -> Result<Timings> {
    let start = Instant::now();
    let response = request.send().await?;
    let expected_status = if named {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    ensure!(
        response.status() == expected_status,
        "loopback returned {}",
        response.status()
    );
    let mut events = response.bytes_stream().eventsource();
    let (mut first, mut terminal, mut receipt) = (None, None, None);
    while let Some(event) = events.next().await {
        let event = event?;
        let at = start.elapsed();
        let native = if named {
            let frame: Value = serde_json::from_str(&event.data)?;
            if event.event == "receipt" {
                ensure!(receipt.is_none() && frame["state"] == "succeeded");
                receipt = Some(at - terminal.context("receipt before terminal")?);
                continue;
            }
            ensure!(event.event == "output");
            if frame["terminal"] == true {
                ensure!(terminal.is_none() && frame["data"] == "[DONE]");
                terminal = Some(at);
                continue;
            }
            frame["data"].clone()
        } else {
            if event.data == "[DONE]" {
                ensure!(terminal.is_none());
                terminal = Some(at);
                continue;
            }
            serde_json::from_str(&event.data)?
        };
        if native["choices"][0]["delta"]["content"] == "hello" {
            ensure!(first.is_none());
            first = Some(at);
        }
    }
    ensure!(named == receipt.is_some());
    Ok((
        first.context("first token")?,
        terminal.context("terminal")?,
        receipt,
    ))
}

fn percentiles(values: impl Iterator<Item = Duration>) -> Value {
    let mut values: Vec<_> = values.collect();
    values.sort_unstable();
    let at =
        |percent: usize| values[(values.len() * percent).div_ceil(100) - 1].as_secs_f64() * 1000.;
    json!({"p50": at(50), "p95": at(95), "p99": at(99)})
}

#[tokio::test]
async fn named_chat_releases_capacity_with_the_response_body_unpolled() -> Result<()> {
    use tower::ServiceExt as _;

    let provider_gate = Arc::new(Semaphore::new(0));
    let mut h = Harness::with_reply(
        PROTOCOL,
        StatusCode::OK,
        wire::chat_stream(full_usage(PROTOCOL), true)?,
        true,
        Some(provider_gate.clone()),
    )
    .await?;
    h.fixture
        .service
        .execution_settings
        .stream_idle_timeout_secs = 1;
    let service = &h.fixture.service;
    let router = crate::tenancy::http::inference_router(Router::new(), service.clone());
    let secret = h.credential.secret.as_deref().context("test credential")?;
    let request = axum::http::Request::put(format!("/v1beta/executions/{TEST_ID}"))
        .header("authorization", format!("Bearer {secret}"))
        .header("content-type", "application/json")
        .header("accept", "text/event-stream")
        .body(axum::body::Body::from(serde_json::to_vec(&json!({
            "spec_version": "executions/1.0.0-beta.1",
            "routing": {"policy": h.revision.revision_id},
            "input": {"protocol": PROTOCOL, "body": h.request}
        }))?))?;
    let response = tokio::time::timeout(TIMEOUT, router.oneshot(request)).await??;
    ensure!(response.status() == StatusCode::CREATED);
    tokio::time::timeout(TIMEOUT, h.received.recv())
        .await?
        .context("upstream request")?;

    let drain = service.admission.wait_drained();
    tokio::pin!(drain);
    ensure!(futures::poll!(drain.as_mut()).is_pending());
    let start = Instant::now();
    provider_gate.add_permits(1);
    // Keep the body alive and unpolled so the application output queue can
    // hold just its first frame while the next write hits the idle deadline.
    tokio::time::timeout(TIMEOUT, drain).await?;
    let occupied = start.elapsed();

    let client = GatewayClient::new(&h.base, Some(secret))?;
    let execution = client
        .get_execution(TEST_ID, bitrouter_ai::executions::Version::Beta1)
        .await?;
    let receipt = execution.receipt.context("durable original receipt")?;
    ensure!(execution.state == State::Succeeded && receipt.attempts.len() == 1);
    ensure!(h.calls.load(Ordering::SeqCst) == 1);
    let bytes =
        tokio::time::timeout(TIMEOUT, axum::body::to_bytes(response.into_body(), 4096)).await??;
    let original = std::str::from_utf8(&bytes)?;
    ensure!(original.matches("event: output\n").count() == 1);
    ensure!(!original.contains("[DONE]") && !original.contains("event: receipt\n"));
    service.shutdown().await?;
    println!(
        "named unread-body capacity released in {:.3} ms",
        occupied.as_secs_f64() * 1000.
    );
    Ok(())
}
