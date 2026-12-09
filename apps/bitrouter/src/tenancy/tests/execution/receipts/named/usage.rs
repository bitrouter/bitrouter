//! Beta.3 receipt usage: the input total, cache writes, reasoning, web search
//! and media counts from the provider's original usage reports.
use super::*;
use bitrouter_ai::executions::Usage;

/// Provider usage with every reported dimension, and the expected receipt counts.
fn reported(protocol: &str) -> (Value, [Option<u64>; 9]) {
    let mut usage = full_usage(protocol);
    match protocol {
        "messages" => {
            usage["server_tool_use"] = json!({"web_search_requests": 2});
            // Anthropic input excludes both cache buckets: 11 + 3 + 2 in all.
            (
                usage,
                [
                    Some(16),
                    Some(13),
                    Some(3),
                    Some(2),
                    Some(7),
                    None,
                    Some(2),
                    None,
                    None,
                ],
            )
        }
        "chat_completions" => {
            usage["prompt_tokens_details"]["audio_tokens"] = json!(1);
            usage["prompt_tokens_details"]["image_tokens"] = json!(2);
            usage["completion_tokens_details"]["audio_tokens"] = json!(1);
            (
                usage,
                [
                    Some(11),
                    Some(8),
                    Some(3),
                    Some(2),
                    Some(7),
                    Some(4),
                    None,
                    Some(3),
                    Some(1),
                ],
            )
        }
        _ => {
            usage["input_tokens_details"]["image_tokens"] = json!(3);
            (
                usage,
                [
                    Some(11),
                    Some(8),
                    Some(3),
                    Some(2),
                    Some(7),
                    Some(4),
                    None,
                    Some(3),
                    None,
                ],
            )
        }
    }
}

fn counts(usage: &Usage) -> [Option<u64>; 9] {
    [
        usage.input_tokens,
        usage.uncached_input_tokens,
        usage.cached_input_tokens,
        usage.cache_write_tokens,
        usage.output_tokens,
        usage.reasoning_tokens,
        usage.web_search_requests,
        usage.media_input_tokens,
        usage.media_output_tokens,
    ]
}

#[tokio::test]
async fn named_receipts_carry_cache_write_reasoning_web_search_and_media_counts() -> Result<()> {
    for protocol in ["chat_completions", "messages", "responses"] {
        let (usage, expected) = reported(protocol);
        for streamed in [false, true] {
            let body = if streamed {
                provider_stream(protocol, usage.clone())?
            } else {
                serde_json::to_string(&json_response(protocol, usage.clone())?)?
            };
            let h = Harness::with_reply(protocol, StatusCode::OK, body, streamed, None).await?;
            let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
            let submission = json!({
                "spec_version": bitrouter_ai::executions::SPEC_VERSION,
                "routing": {"policy": h.revision.revision_id},
                "input": {"protocol": protocol, "body": h.request}
            });
            let headers = (protocol == "messages").then(|| MessagesHeaders {
                version: Some("2023-06-01".into()),
                beta: Vec::new(),
            });
            // The replaced beta.2 grammar fails before dispatch.
            let mut retired = submission.clone();
            retired["spec_version"] = json!("executions/1.0.0-beta.2");
            let response = Harness::client(false)?
                .put(format!("{}/v1beta/executions/ex_usage", h.base))
                .bearer_auth(h.credential.secret.as_deref().context("bearer")?)
                .header("content-type", "application/json")
                .header("anthropic-version", "2023-06-01")
                .json(&retired)
                .send()
                .await?;
            ensure!(response.status() == StatusCode::BAD_REQUEST);
            ensure!(h.calls.load(Ordering::SeqCst) == 0);

            let submission: Submission = serde_json::from_value(submission)?;
            let Submitted::Opened(mut stream) = client
                .put_execution("ex_usage", &submission, headers.as_ref())
                .await?
            else {
                anyhow::bail!("expected first {protocol} submission");
            };
            let mut inline = None;
            while let Some(Ok(event)) = tokio::time::timeout(TIMEOUT, stream.next()).await? {
                if let Event::Receipt(receipt) = event {
                    inline = Some(receipt);
                }
            }
            let receipt = inline.context("inline receipt")?;
            let usage = receipt.attempts[0]
                .usage
                .as_ref()
                .context("provider usage")?;
            ensure!(
                counts(usage) == expected,
                "{protocol} stream={streamed}: {usage:?}"
            );
            let view = client.get_execution("ex_usage").await?;
            ensure!(view.receipt.as_ref() == Some(receipt.as_ref()));
            h.fixture.service.shutdown().await?;
        }
    }
    Ok(())
}

/// The usage of one named execution's only attempt, checked against its GET.
async fn attempt_usage(protocol: &str, usage: Value, streamed: bool) -> Result<Option<Usage>> {
    let body = if streamed {
        provider_stream(protocol, usage)?
    } else {
        serde_json::to_string(&json_response(protocol, usage)?)?
    };
    let h = Harness::with_reply(protocol, StatusCode::OK, body, streamed, None).await?;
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
        .put_execution("ex_input", &submission, headers.as_ref())
        .await?
    else {
        anyhow::bail!("expected first {protocol} submission");
    };
    let mut inline = None;
    while let Some(Ok(event)) = tokio::time::timeout(TIMEOUT, stream.next()).await? {
        if let Event::Receipt(receipt) = event {
            inline = Some(receipt);
        }
    }
    let receipt = inline.context("inline receipt")?;
    ensure!(receipt.matches("ex_input"));
    let view = client.get_execution("ex_input").await?;
    ensure!(view.receipt.as_ref() == Some(receipt.as_ref()));
    h.fixture.service.shutdown().await?;
    Ok(receipt.attempts[0].usage.clone())
}

#[tokio::test]
async fn named_receipts_keep_the_input_total_when_the_cache_split_is_unknown() -> Result<()> {
    // Known split: the total is the sum of the two buckets.
    for protocol in ["chat_completions", "messages", "responses"] {
        for streamed in [false, true] {
            let usage = attempt_usage(protocol, full_usage(protocol), streamed)
                .await?
                .context("provider usage")?;
            let split = usage
                .uncached_input_tokens
                .zip(usage.cached_input_tokens)
                .context("known split")?;
            ensure!(
                usage.input_tokens == Some(split.0 + split.1),
                "{protocol} stream={streamed}: {usage:?}"
            );
        }
    }
    // No cache split reported: both buckets are null, the total stays.
    for (protocol, reported) in [
        (
            "chat_completions",
            json!({"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}),
        ),
        (
            "responses",
            json!({"input_tokens":11,"output_tokens":7,"total_tokens":18}),
        ),
        // An Anthropic-compatible provider without cache fields.
        ("messages", json!({"input_tokens":11,"output_tokens":7})),
    ] {
        for streamed in [false, true] {
            let usage = attempt_usage(protocol, reported.clone(), streamed)
                .await?
                .context("provider usage")?;
            ensure!(
                usage.input_tokens == Some(11)
                    && usage.uncached_input_tokens.is_none()
                    && usage.cached_input_tokens.is_none()
                    && usage.output_tokens == Some(7),
                "{protocol} stream={streamed}: {usage:?}"
            );
        }
    }
    // No provider usage at all: no usage object, not a zero total.
    for streamed in [false, true] {
        let usage = attempt_usage("chat_completions", Value::Null, streamed).await?;
        ensure!(usage.is_none(), "stream={streamed}: {usage:?}");
    }
    Ok(())
}

/// A Messages stream shaped like Anthropic's: initial input in `message_start`,
/// then the final cumulative counts and server tool use in `message_delta`.
fn messages_stream(start: Value, delta: Value) -> Result<String> {
    [
        json!({"type":"message_start","message":{"id":"msg_usage","type":"message","role":"assistant","model":"model-0","content":[],"stop_reason":null,"stop_sequence":null,"usage":start}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"receipt reply"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":delta}),
        json!({"type":"message_stop"}),
    ]
    .iter()
    .map(|event| {
        Ok(format!(
            "event: {}\ndata: {}\n\n",
            event["type"].as_str().context("event type")?,
            serde_json::to_string(event)?
        ))
    })
    .collect::<Result<Vec<_>>>()
    .map(|events| events.concat())
}

#[tokio::test]
async fn messages_streams_take_final_counts_and_server_tool_use_from_message_delta() -> Result<()> {
    let start = json!({"input_tokens":11,"output_tokens":1,"cache_read_input_tokens":3,"cache_creation_input_tokens":2});
    for (delta, web_search) in [
        // Final cumulative counts, including server tool use, arrive last.
        (
            json!({"input_tokens":11,"output_tokens":7,"cache_read_input_tokens":3,"cache_creation_input_tokens":2,"server_tool_use":{"web_search_requests":2}}),
            Some(2),
        ),
        // Counters the update does not report may be explicit nulls.
        (
            json!({"input_tokens":null,"output_tokens":7,"cache_read_input_tokens":null,"cache_creation_input_tokens":null,"server_tool_use":{"web_search_requests":2}}),
            Some(2),
        ),
        (json!({"output_tokens":7,"server_tool_use":null}), None),
    ] {
        let body = messages_stream(start.clone(), delta.clone())?;
        let h = Harness::with_reply("messages", StatusCode::OK, body, true, None).await?;
        let client = GatewayClient::new(&h.base, h.credential.secret.as_deref())?;
        let submission: Submission = serde_json::from_value(json!({
            "spec_version": bitrouter_ai::executions::SPEC_VERSION,
            "routing": {"policy": h.revision.revision_id},
            "input": {"protocol": "messages", "body": h.request}
        }))?;
        let headers = MessagesHeaders {
            version: Some("2023-06-01".into()),
            beta: Vec::new(),
        };
        let Submitted::Opened(mut stream) = client
            .put_execution("ex_delta", &submission, Some(&headers))
            .await?
        else {
            anyhow::bail!("expected first Messages submission");
        };
        let mut inline = None;
        while let Some(Ok(event)) = tokio::time::timeout(TIMEOUT, stream.next()).await? {
            if let Event::Receipt(receipt) = event {
                inline = Some(receipt);
            }
        }
        let receipt = inline.context("inline receipt")?;
        let usage = receipt.attempts[0]
            .usage
            .as_ref()
            .context("provider usage")?;
        // Anthropic input excludes both cache buckets: 11 + 3 + 2 in all.
        ensure!(
            usage.input_tokens == Some(16)
                && usage.uncached_input_tokens == Some(13)
                && usage.cached_input_tokens == Some(3)
                && usage.cache_write_tokens == Some(2)
                && usage.output_tokens == Some(7)
                && usage.web_search_requests == web_search,
            "{delta}: {usage:?}"
        );
        h.fixture.service.shutdown().await?;
    }
    Ok(())
}
