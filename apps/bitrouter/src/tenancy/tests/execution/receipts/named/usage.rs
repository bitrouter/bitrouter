//! Beta.3 receipt usage: cache writes, reasoning, web search and media counts
//! from the provider's original usage reports.
use super::*;
use bitrouter_ai::executions::Usage;

/// Provider usage with every reported dimension, and the expected receipt counts.
fn reported(protocol: &str) -> (Value, [Option<u64>; 8]) {
    let mut usage = full_usage(protocol);
    match protocol {
        "messages" => {
            usage["server_tool_use"] = json!({"web_search_requests": 2});
            // Anthropic input excludes both cache buckets: 11 + 3 + 2 in all.
            (
                usage,
                [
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

fn counts(usage: &Usage) -> [Option<u64>; 8] {
    [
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
