//! Provider finish reasons through the real decoders into durable receipts,
//! read back through Executions inline and by GET.
use super::*;
use bitrouter_ai::executions::{FinishReason as Finish, Outcome, State, Submission, View};
use bitrouter_sdk::gateway::{
    GatewayClient,
    executions::{Event, Submitted},
};
use futures::StreamExt;

fn sse(events: &[Value], named: bool) -> Result<String> {
    Ok(events
        .iter()
        .map(|event| {
            let data = serde_json::to_string(event)?;
            Ok(match event["type"].as_str().filter(|_| named) {
                Some(kind) => format!("event: {kind}\ndata: {data}\n\n"),
                None => format!("data: {data}\n\n"),
            })
        })
        .collect::<Result<Vec<_>>>()?
        .concat())
}

fn chat_json(finish: &str) -> Result<String> {
    let mut body = json_response("chat_completions", full_usage("chat_completions"))?;
    body["choices"][0]["finish_reason"] = json!(finish);
    Ok(serde_json::to_string(&body)?)
}

fn chat_refusal_json(finish: &str) -> Result<String> {
    let mut body = json_response("chat_completions", full_usage("chat_completions"))?;
    body["choices"][0]["finish_reason"] = json!(finish);
    body["choices"][0]["message"]["refusal"] = json!("request declined");
    Ok(serde_json::to_string(&body)?)
}

fn chat_stream(finish: Option<&str>, error_after_content: bool) -> Result<String> {
    let chunk = |choices: Value, usage: Value| {
        json!({"id":"chatcmpl-finish","object":"chat.completion.chunk","created":0,
            "model":"model-a","choices":choices,"usage":usage})
    };
    let mut events = vec![chunk(
        json!([{"index":0,"delta":{"role":"assistant","content":"partial"},"finish_reason":null}]),
        Value::Null,
    )];
    if error_after_content {
        events.push(json!({"error":{"message":"upstream failed","status":503}}));
    }
    if let Some(finish) = finish {
        events.push(chunk(
            json!([{"index":0,"delta":{},"finish_reason":finish}]),
            Value::Null,
        ));
        events.push(chunk(json!([]), full_usage("chat_completions")));
    }
    let mut body = sse(&events, false)?;
    if !error_after_content {
        body.push_str("data: [DONE]\n\n");
    }
    Ok(body)
}

fn messages_json(stop: &str) -> Result<String> {
    let mut body = json_response("messages", full_usage("messages"))?;
    body["stop_reason"] = json!(stop);
    Ok(serde_json::to_string(&body)?)
}

fn messages_stream(stop: Option<&str>) -> Result<String> {
    let mut events = vec![
        json!({"type":"message_start","message":{"id":"msg_finish","type":"message","role":"assistant","model":"model-a","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":11,"output_tokens":0}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial"}}),
    ];
    match stop {
        Some(stop) => events.extend([
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":stop,"stop_sequence":null},"usage":{"output_tokens":7}}),
            json!({"type":"message_stop"}),
        ]),
        None => events.push(
            json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}),
        ),
    }
    sse(&events, true)
}

fn responses_body(status: &str, incomplete: Option<&str>) -> Result<Value> {
    let mut body = json_response("responses", full_usage("responses"))?;
    body["status"] = json!(status);
    if let Some(reason) = incomplete {
        body["incomplete_details"] = json!({"reason": reason});
    }
    if status == "failed" {
        body["error"] = json!({"code":"server_error","message":"upstream failed"});
    }
    Ok(body)
}

fn responses_stream(status: &str, incomplete: Option<&str>) -> Result<String> {
    let response = responses_body(status, incomplete)?;
    sse(
        &[
            json!({"type":"response.created","response":{"id":"resp_receipts","status":"in_progress"}}),
            json!({"type":"response.output_text.delta","delta":"partial"}),
            json!({"type":format!("response.{status}"),"response":response}),
        ],
        true,
    )
}

/// Submit once and return the attempt's committed facts. The inline receipt,
/// when the stream delivers one, equals the receipt read by GET.
async fn executed(protocol: &str, stream: bool, body: String) -> Result<(Outcome, Option<Finish>)> {
    let harness = Harness::with_reply(protocol, StatusCode::OK, body, stream, None).await?;
    let result: Result<(Outcome, Option<Finish>)> = async {
        let client = GatewayClient::new(&harness.base, harness.credential.secret.as_deref())?;
        let request: Submission = serde_json::from_value(json!({
            "spec_version": bitrouter_ai::executions::SPEC_VERSION,
            "routing": {"policy": harness.revision.revision_id},
            "input": {"protocol": protocol, "body": harness.request}
        }))?;
        let Submitted::Opened(mut events) =
            client.put_execution("ex_finish", &request, None).await?
        else {
            anyhow::bail!("expected first submission");
        };
        let mut inline = None;
        // A native error without a terminal event ends the stream early; the
        // committed receipt is then recovered by GET.
        while let Some(Ok(event)) = tokio::time::timeout(TIMEOUT, events.next()).await? {
            if let Event::Receipt(receipt) = event {
                inline = Some(receipt);
            }
        }
        let view = settled(&client, "ex_finish").await?;
        let receipt = view.receipt.context("terminal receipt")?;
        ensure!(inline.as_deref().is_none_or(|inline| inline == &receipt));
        ensure!(receipt.attempts.len() == 1);
        let attempt = &receipt.attempts[0];
        Ok((attempt.outcome, attempt.finish_reason))
    }
    .await;
    let stopped = harness.fixture.service.shutdown().await;
    let observed = result?;
    stopped?;
    Ok(observed)
}

async fn settled(client: &GatewayClient, id: &str) -> Result<View> {
    let deadline = tokio::time::Instant::now() + TIMEOUT;
    loop {
        let view = client.get_execution(id).await?;
        if !matches!(view.state, State::Accepted | State::Running) {
            return Ok(view);
        }
        ensure!(tokio::time::Instant::now() < deadline, "receipt pending");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn chat_finish_reasons_reach_beta2_receipts_for_json_and_sse() -> Result<()> {
    use Outcome::{Failed, Succeeded};
    for (finish, outcome, expected) in [
        ("stop", Succeeded, Finish::Stop),
        ("length", Succeeded, Finish::Length),
        ("content_filter", Succeeded, Finish::ContentFilter),
        ("provider_specific", Succeeded, Finish::Other),
        // An HTTP 200 error finish is a failed provider terminal.
        ("error", Failed, Finish::Error),
    ] {
        for stream in [false, true] {
            let body = if stream {
                chat_stream(Some(finish), false)?
            } else {
                chat_json(finish)?
            };
            let actual = executed("chat_completions", stream, body).await?;
            ensure!(
                actual == (outcome, Some(expected)),
                "{finish} stream={stream}: {actual:?}"
            );
        }
    }
    // A refusal is content-filter, except with an explicit error finish, which
    // commits one failed attempt (inline and by GET).
    let actual = executed("chat_completions", false, chat_refusal_json("stop")?).await?;
    ensure!(
        actual == (Succeeded, Some(Finish::ContentFilter)),
        "{actual:?}"
    );
    let actual = executed("chat_completions", false, chat_refusal_json("error")?).await?;
    ensure!(actual == (Failed, Some(Finish::Error)), "{actual:?}");
    // A provider error chunk after partial output fails the attempt.
    let actual = executed("chat_completions", true, chat_stream(None, true)?).await?;
    ensure!(actual == (Failed, Some(Finish::Error)), "{actual:?}");
    // Loss after partial output but before any terminal leaves the finish
    // unobserved.
    let mut truncated = chat_stream(None, false)?;
    truncated.truncate(truncated.rfind("data: [DONE]").context("terminal")?);
    let (outcome, finish) = executed("chat_completions", true, truncated).await?;
    ensure!(
        outcome != Succeeded && finish.is_none(),
        "{outcome:?} {finish:?}"
    );
    Ok(())
}

#[tokio::test]
async fn messages_stop_reasons_reach_beta2_receipts_for_json_and_sse() -> Result<()> {
    use Outcome::{Failed, Succeeded};
    for (stop, expected) in [
        ("end_turn", Finish::Stop),
        ("stop_sequence", Finish::Stop),
        ("max_tokens", Finish::Length),
        ("refusal", Finish::ContentFilter),
        ("pause_turn", Finish::Other),
    ] {
        for stream in [false, true] {
            let body = if stream {
                messages_stream(Some(stop))?
            } else {
                messages_json(stop)?
            };
            let actual = executed("messages", stream, body).await?;
            ensure!(
                actual == (Succeeded, Some(expected)),
                "{stop} stream={stream}: {actual:?}"
            );
        }
    }
    let actual = executed("messages", true, messages_stream(None)?).await?;
    ensure!(actual == (Failed, Some(Finish::Error)), "{actual:?}");
    Ok(())
}

#[tokio::test]
async fn responses_terminal_status_reaches_beta2_receipts_for_json_and_sse() -> Result<()> {
    use Outcome::{Failed, Succeeded};
    for (status, incomplete, outcome, expected) in [
        ("completed", None, Succeeded, Finish::Stop),
        (
            "incomplete",
            Some("max_output_tokens"),
            Succeeded,
            Finish::Length,
        ),
        (
            "incomplete",
            Some("content_filter"),
            Succeeded,
            Finish::ContentFilter,
        ),
        ("failed", None, Failed, Finish::Error),
    ] {
        for stream in [false, true] {
            let body = if stream {
                responses_stream(status, incomplete)?
            } else {
                serde_json::to_string(&responses_body(status, incomplete)?)?
            };
            let actual = executed("responses", stream, body).await?;
            ensure!(
                actual == (outcome, Some(expected)),
                "{status} {incomplete:?} stream={stream}: {actual:?}"
            );
        }
    }
    Ok(())
}

/// An HTTP 200 Chat error finish is selected terminal work: it is not retried,
/// and the client receives the provider's content with `finish_reason: "error"`.
#[tokio::test]
async fn chat_error_finish_is_delivered_once_without_fallback() -> Result<()> {
    for stream in [false, true] {
        let body = if stream {
            chat_stream(Some("error"), false)?
        } else {
            chat_json("error")?
        };
        let harness =
            Harness::with_reply("chat_completions", StatusCode::OK, body, stream, None).await?;
        let result: Result<()> = async {
            let client = Harness::client(false)?;
            let response = harness.send(&client).send().await?;
            ensure!(response.status() == StatusCode::OK, "stream={stream}");
            let id = execution_id(&response)?;
            let text = response.text().await?;
            if stream {
                let finishes = text
                    .lines()
                    .filter_map(|line| line.strip_prefix("data: "))
                    .filter_map(|data| serde_json::from_str::<Value>(data).ok())
                    .filter_map(|chunk| {
                        chunk["choices"][0]["finish_reason"]
                            .as_str()
                            .map(str::to_owned)
                    })
                    .collect::<Vec<_>>();
                ensure!(
                    text.contains("partial") && text.contains("[DONE]"),
                    "{text}"
                );
                ensure!(finishes == ["error"], "{text}");
            } else {
                let json: Value = serde_json::from_str(&text)?;
                ensure!(json["choices"][0]["finish_reason"] == "error", "{text}");
                ensure!(
                    json["choices"][0]["message"]["content"] == "receipt reply",
                    "{text}"
                );
            }
            let receipt = harness.receipt(&client, &id).await?;
            ensure!(
                receipt.attempts.len() == 1
                    && receipt.attempts[0].outcome
                        == bitrouter_ai::tenancy::execution::Outcome::Failed
            );
            ensure!(harness.calls.load(Ordering::SeqCst) == 1);
            Ok(())
        }
        .await;
        let stopped = harness.fixture.service.shutdown().await;
        result?;
        stopped?;
    }
    Ok(())
}

struct ReleaseCommit(crate::tenancy::Service);
impl Drop for ReleaseCommit {
    fn drop(&mut self) {
        self.0.cleanup.release_gate();
    }
}

/// A relay finishes downstream on terminal output. If its Core stream is lost
/// before the receipt, GET recovers the same committed finish.
#[tokio::test]
async fn get_recovers_the_finish_after_terminal_output_before_the_receipt() -> Result<()> {
    for stream in [false, true] {
        let body = if stream {
            chat_stream(Some("length"), false)?
        } else {
            chat_json("length")?
        };
        let provider_gate = Arc::new(Semaphore::new(0));
        let mut harness = Harness::with_reply(
            "chat_completions",
            StatusCode::OK,
            body,
            stream,
            Some(provider_gate.clone()),
        )
        .await?;
        let result: Result<()> = async {
            let client = GatewayClient::new(&harness.base, harness.credential.secret.as_deref())?;
            let request: Submission = serde_json::from_value(json!({
                "spec_version": bitrouter_ai::executions::SPEC_VERSION,
                "routing": {"policy": harness.revision.revision_id},
                "input": {"protocol": "chat_completions", "body": harness.request}
            }))?;
            let Submitted::Opened(mut events) =
                client.put_execution("ex_recover", &request, None).await?
            else {
                anyhow::bail!("expected first submission");
            };
            tokio::time::timeout(TIMEOUT, harness.received.recv())
                .await?
                .context("provider request")?;
            let receipt_gate = harness
                .fixture
                .service
                .cleanup
                .hold(crate::tenancy::transaction::Phase::Committing);
            let commit = ReleaseCommit(harness.fixture.service.clone());
            provider_gate.add_permits(1);
            loop {
                let Some(Ok(Event::Output(frame))) =
                    tokio::time::timeout(TIMEOUT, events.next()).await?
                else {
                    anyhow::bail!("missing native output");
                };
                if frame.terminal.is_some() {
                    break;
                }
            }
            tokio::time::timeout(TIMEOUT, receipt_gate.entered.notified()).await?;
            drop(events);
            drop(commit);
            let view = settled(&client, "ex_recover").await?;
            let receipt = view.receipt.context("recovered receipt")?;
            ensure!(
                receipt.attempts.len() == 1
                    && receipt.attempts[0].outcome == Outcome::Succeeded
                    && receipt.attempts[0].finish_reason == Some(Finish::Length),
                "stream={stream}: {receipt:?}"
            );
            Ok(())
        }
        .await;
        let stopped = harness.fixture.service.shutdown().await;
        result?;
        stopped?;
    }
    Ok(())
}
