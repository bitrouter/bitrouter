//! Provider finish reasons through the real decoders into durable usage evidence.
use super::{text_tokens::evidence, *};
use bitrouter_ai::tenancy::{
    execution::Outcome,
    usage_evidence::{ExecutionUsageEvidence, Finish},
};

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

async fn observed(protocol: &str, stream: bool, body: String) -> Result<(Outcome, Option<Finish>)> {
    let harness = Harness::with_reply(protocol, StatusCode::OK, body, stream, None).await?;
    let result: Result<(Outcome, Option<Finish>)> = async {
        let client = Harness::client(false)?;
        let response = harness.send(&client).send().await?;
        let id = execution_id(&response)?;
        let _ = response.bytes().await;
        let receipt = harness.receipt(&client, &id).await?;
        ensure!(receipt.attempts.len() == 1);
        let document: ExecutionUsageEvidence =
            serde_json::from_slice(&evidence(&harness, &id).await?)?;
        document.validate_against(&receipt)?;
        let attempt = &document.attempts[0];
        ensure!(
            attempt.finish.is_none_or(|finish| finish == Finish::Absent)
                || attempt.terminal_observed
        );
        Ok((receipt.attempts[0].outcome, attempt.finish))
    }
    .await;
    let stopped = harness.fixture.service.shutdown().await;
    let observed = result?;
    stopped?;
    Ok(observed)
}

#[tokio::test]
async fn chat_finish_reasons_reach_evidence_for_json_and_sse() -> Result<()> {
    use Outcome::{Completed, Failed};
    for (finish, outcome, expected) in [
        ("stop", Completed, Finish::Stop),
        ("length", Completed, Finish::Length),
        ("content_filter", Completed, Finish::ContentFilter),
        ("provider_specific", Completed, Finish::Other),
        // An HTTP 200 error finish is a failed provider terminal.
        ("error", Failed, Finish::Error),
    ] {
        for stream in [false, true] {
            let body = if stream {
                chat_stream(Some(finish), false)?
            } else {
                chat_json(finish)?
            };
            let actual = observed("chat_completions", stream, body).await?;
            ensure!(
                actual == (outcome, Some(expected)),
                "{finish} stream={stream}: {actual:?}"
            );
        }
    }
    // A provider error chunk after partial output fails the attempt.
    let actual = observed("chat_completions", true, chat_stream(None, true)?).await?;
    ensure!(actual == (Failed, Some(Finish::Error)), "{actual:?}");
    Ok(())
}

#[tokio::test]
async fn messages_stop_reasons_reach_evidence_for_json_and_sse() -> Result<()> {
    use Outcome::{Completed, Failed};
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
            let actual = observed("messages", stream, body).await?;
            ensure!(
                actual == (Completed, Some(expected)),
                "{stop} stream={stream}: {actual:?}"
            );
        }
    }
    let actual = observed("messages", true, messages_stream(None)?).await?;
    ensure!(actual == (Failed, Some(Finish::Error)), "{actual:?}");
    Ok(())
}

#[tokio::test]
async fn responses_terminal_status_reaches_evidence_for_json_and_sse() -> Result<()> {
    use Outcome::{Completed, Failed};
    for (status, incomplete, outcome, expected) in [
        ("completed", None, Completed, Finish::Stop),
        (
            "incomplete",
            Some("max_output_tokens"),
            Completed,
            Finish::Length,
        ),
        (
            "incomplete",
            Some("content_filter"),
            Completed,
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
            let actual = observed("responses", stream, body).await?;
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
            ensure!(receipt.attempts.len() == 1 && receipt.attempts[0].outcome == Outcome::Failed);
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
