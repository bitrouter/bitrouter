//! Real provider decoding, raw evidence, normalized receipt and final metering.
use super::*;
use crate::gateway::{
    error::BitrouterError,
    pipeline::{
        operations::HookRegistration,
        settlement::{SettlementContext, SettlementRecorder},
        types::{PipelineInput, PipelineRequest},
    },
};
use async_trait::async_trait;
use bitrouter_ai::{
    tenancy::{
        execution::Outcome,
        usage_evidence::{Dimension, ExecutionUsageEvidence},
    },
    types::{ApiProtocol, OperationScope, UsageOrigin},
};
use futures::StreamExt;
use std::{any::TypeId, sync::Mutex};

#[derive(Debug, Clone)]
struct Meter {
    input: u64,
    output: u64,
    read: u64,
    write: u64,
    origin: UsageOrigin,
    raw: bool,
    raw_hit: Option<u64>,
    raw_miss: Option<u64>,
    failed: bool,
}
struct Recorder(Arc<Mutex<Vec<Meter>>>);
#[async_trait]
impl SettlementRecorder for Recorder {
    async fn record(&self, ctx: &mut SettlementContext) -> crate::gateway::error::Result<()> {
        self.0
            .lock()
            .map_err(|_| BitrouterError::UpstreamUnavailable)?
            .push(Meter {
                input: ctx.prompt_tokens,
                output: ctx.completion_tokens,
                read: ctx.cache_read_tokens,
                write: ctx.cache_write_tokens,
                origin: ctx.usage_origin,
                raw: ctx.raw_usage.is_some(),
                raw_hit: ctx
                    .raw_usage
                    .as_ref()
                    .and_then(|raw| raw.get("prompt_cache_hit_tokens"))
                    .and_then(Value::as_u64),
                raw_miss: ctx
                    .raw_usage
                    .as_ref()
                    .and_then(|raw| raw.get("prompt_cache_miss_tokens"))
                    .and_then(Value::as_u64),
                failed: ctx.error.is_some(),
            });
        Ok(())
    }
}

fn fixture_pricing() -> crate::gateway::pipeline::stream::UsagePricing {
    use crate::gateway::pipeline::stream::{UsagePricing, UsagePricingBracket};
    // Synthetic asymmetric rates, never provider price declarations.
    UsagePricing {
        base: UsagePricingBracket {
            input_micro_usd_per_token: Some(10.0),
            output_micro_usd_per_token: Some(1.0),
            cache_read_micro_usd_per_token: Some(1.0),
            cache_write_micro_usd_per_token: Some(1000.0),
            ..Default::default()
        },
        ..Default::default()
    }
}
struct FixtureRates;
#[async_trait]
impl crate::gateway::pipeline::hooks::RouteHook for FixtureRates {
    async fn after_resolve(
        &self,
        chain: &[crate::gateway::pipeline::types::RoutingTarget],
        ctx: &mut crate::gateway::pipeline::context::PipelineContext,
    ) -> crate::gateway::error::Result<()> {
        let target = chain
            .first()
            .ok_or_else(|| BitrouterError::internal("missing fixture target"))?;
        ctx.emit(crate::gateway::pipeline::stream::UsagePricingSnapshot {
            target: crate::gateway::pipeline::stream::PricingTargetKey::from_target(target),
            pricing: Some(fixture_pricing()),
        });
        Ok(())
    }
}

#[tokio::test]
async fn invalid_native_json_usage_is_an_error_not_successful_absence_or_zero() -> Result<()> {
    for (protocol, usage) in [
        (
            "chat_completions",
            json!({"prompt_tokens":10,"completion_tokens":5,"prompt_cache_hit_tokens":8,"prompt_cache_miss_tokens":3,"private":"canary-never-retained"}),
        ),
        (
            "responses",
            json!({"input_tokens":10,"output_tokens":5,"total_tokens":14,"private":"canary-never-retained"}),
        ),
        (
            "messages",
            json!({"input_tokens":9007199254740992_u64,"output_tokens":5,"private":"canary-never-retained"}),
        ),
    ] {
        let harness =
            Harness::new(protocol, StatusCode::OK, json_response(protocol, usage)?).await?;
        let client = Harness::client(false)?;
        let response = harness.send(&client).send().await?;
        let id = execution_id(&response)?;
        ensure!(response.status() == StatusCode::BAD_GATEWAY);
        let public = response.text().await?;
        ensure!(public.contains("upstream_invalid_response") && !public.contains("canary"));
        let receipt = harness.receipt(&client, &id).await?;
        ensure!(receipt.outcome != Outcome::Completed);
        ensure!(receipt.usage.input_tokens.is_none() && receipt.usage.output_tokens.is_none());
        let bytes = super::text_tokens::evidence(&harness, &id).await?;
        let evidence: ExecutionUsageEvidence = serde_json::from_slice(&bytes)?;
        ensure!(evidence.frames.len() == 1 && evidence.frames[0].invalid);
        ensure!(
            evidence.frames[0]
                .quantities
                .iter()
                .any(|q| q.dimension == Dimension::OutputTokens && q.value == Some(5))
        );
        ensure!(!String::from_utf8_lossy(&bytes).contains("canary"));
        harness.fixture.service.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn messages_unknown_delivery_cannot_complete_with_initial_zero_framing() -> Result<()> {
    for case in ["missing", "null", "partial"] {
        let harness = Harness::with_reply(
            "messages",
            StatusCode::OK,
            scripted("messages", case),
            true,
            None,
        )
        .await?;
        let client = Harness::client(false)?;
        let response = harness.send(&client).send().await?;
        let id = execution_id(&response)?;
        ensure!(response.status() == StatusCode::OK);
        let body = response.text().await?;
        ensure!(
            body.contains("\"type\":\"error\"") && !body.contains("event: message_stop"),
            "a stock client must not successfully finalize initial zero framing: {body}"
        );
        let receipt = harness.receipt(&client, &id).await?;
        ensure!(receipt.usage.output_tokens.is_none());
        let raw: ExecutionUsageEvidence =
            serde_json::from_slice(&super::text_tokens::evidence(&harness, &id).await?)?;
        ensure!(
            raw.frames.iter().any(|frame| frame
                .quantities
                .iter()
                .any(|q| q.dimension == Dimension::OutputTokens && q.value == Some(2))),
            "independent interim observations must remain in native evidence"
        );
        harness
            .fixture
            .service
            .shutdown()
            .await
            .with_context(|| format!("unknown Messages stream {case}"))?;
    }
    for usage in [
        Value::Null,
        json!({"input_tokens":2}),
        json!({"input_tokens":2,"output_tokens":0,"cache_read_input_tokens":8,"cache_creation_input_tokens":0}),
    ] {
        let known = usage.get("output_tokens").is_some();
        let harness = Harness::new(
            "messages",
            StatusCode::OK,
            json_response("messages", usage)?,
        )
        .await?;
        let response = harness.send(&Harness::client(false)?).send().await?;
        ensure!(
            response.status()
                == if known {
                    StatusCode::OK
                } else {
                    StatusCode::BAD_GATEWAY
                }
        );
        let body: Value = response.json().await?;
        if known {
            ensure!(body["usage"]["output_tokens"].as_u64() == Some(0));
            ensure!(body["usage"]["input_tokens"].as_u64() == Some(2));
        } else {
            ensure!(body["error"]["code"] == "upstream_invalid_response");
        }
        harness
            .fixture
            .service
            .shutdown()
            .await
            .with_context(|| format!("unknown Messages JSON, output known: {known}"))?;
    }
    Ok(())
}

fn sse(kind: Option<&str>, body: Value) -> String {
    format!(
        "{}data: {body}\n\n",
        kind.map(|kind| format!("event: {kind}\n"))
            .unwrap_or_default()
    )
}
fn scripted(protocol: &str, case: &str) -> String {
    match protocol {
        "chat_completions" => {
            if case == "total_regression" {
                return sse(
                    None,
                    json!({"choices":[{"delta":{"content":"before"}}],"usage":{"total_tokens":999}}),
                ) + &sse(None, json!({"choices":[],"usage":{"total_tokens":998}}))
                    + &sse(
                        None,
                        json!({"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":1000,"completion_tokens":0,"total_tokens":1000}}),
                    )
                    + "data: [DONE]\n\n";
            }
            let complement = matches!(case, "complement" | "complement_zero");
            let mut valid = json!({"prompt_tokens":10,"completion_tokens":5,"prompt_cache_miss_tokens":if case=="complement_zero"{0}else{2}});
            if !complement {
                valid["prompt_cache_hit_tokens"] = 8.into();
            }
            if matches!(case, "cache_grow" | "cache_regress" | "late_priced") {
                valid = match case {
                    "cache_regress" => {
                        json!({"prompt_tokens":10,"completion_tokens":1,"prompt_cache_hit_tokens":2,"prompt_cache_miss_tokens":8})
                    }
                    "late_priced" => json!({"prompt_tokens":10,"completion_tokens":1}),
                    _ => {
                        json!({"prompt_tokens":10,"completion_tokens":1,"prompt_cache_hit_tokens":8,"prompt_cache_miss_tokens":2})
                    }
                };
            }
            let mut body = sse(
                None,
                json!({"choices":[{"delta":{"content":"before"}}],"usage":if case=="never"{Value::Null}else{valid.clone()}}),
            );
            let usage = match case {
                "decrease" | "error_decrease" => {
                    json!({"prompt_tokens":10,"completion_tokens":4,"prompt_cache_hit_tokens":8,"prompt_cache_miss_tokens":2})
                }
                "partial" => json!({"prompt_tokens":10}),
                "missing" | "null" | "never" => Value::Null,
                "content" | "complement" | "complement_zero" => valid,
                "post_done" | "post_done_invalid" => valid,
                "cache_grow" => {
                    json!({"prompt_tokens":12,"completion_tokens":2,"prompt_cache_hit_tokens":8})
                }
                "cache_regress" => {
                    json!({"prompt_tokens":10,"completion_tokens":2,"prompt_cache_hit_tokens":8})
                }
                "late_priced" => {
                    json!({"prompt_tokens":10,"completion_tokens":2,"prompt_cache_hit_tokens":9,"prompt_cache_miss_tokens":1})
                }
                _ => {
                    json!({"prompt_tokens":10,"completion_tokens":5,"prompt_cache_hit_tokens":8,"prompt_cache_miss_tokens":3,"private":"canary-never-retained"})
                }
            };
            let choices = if case == "content" {
                json!([{"delta":{"tool_calls":[{"index":4096,"function":{"arguments":"{}"}}]}}])
            } else {
                json!([{"delta":{},"finish_reason":"stop"}])
            };
            let mut last = if matches!(case, "error_alias" | "error_decrease") {
                json!({"error":{"type":"server_error","message":"fixture failure"},"usage":usage})
            } else {
                json!({"choices":choices,"usage":usage})
            };
            if case == "missing"
                && let Some(object) = last.as_object_mut()
            {
                object.remove("usage");
            }
            body.push_str(&sse(None, last));
            body.push_str("data: [DONE]\n\n");
            if matches!(case, "post_done" | "post_done_invalid") {
                body.push_str(&sse(
                    None,
                    json!({"choices":[],"usage":if case=="post_done"{
                    json!({"prompt_tokens":1000,"completion_tokens":500})
                }else{json!({"prompt_tokens":10,"total_tokens":1,"prompt_cache_miss_tokens":2})}}),
                ));
            }
            body
        }
        "messages" => {
            let mut body = sse(
                Some("message_start"),
                json!({"type":"message_start","message":{"id":"m","role":"assistant","content":[],
                "usage":if case=="never"{Value::Null}else{json!({"input_tokens":2,"output_tokens":0,"cache_read_input_tokens":8,"cache_creation_input_tokens":0})}}}),
            );
            body.push_str(&sse(Some("content_block_start"),json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}})));
            body.push_str(&sse(Some("content_block_delta"),json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"before"}})));
            body.push_str(&sse(
                Some("content_block_stop"),
                json!({"type":"content_block_stop","index":0}),
            ));
            if !matches!(case, "final_zero" | "never") {
                body.push_str(&sse(
                Some("message_delta"),
                json!({"type":"message_delta","delta":{},"usage":{"output_tokens":if matches!(case,"missing"|"null"|"partial"){2}else{5}}}),
            ));
            }
            let usage = match case {
                "decrease" => json!({"output_tokens":4}),
                "missing" | "null" | "never" => Value::Null,
                "partial" => json!({"input_tokens":2,"output_tokens":null}),
                "final_zero" => json!({"output_tokens":0}),
                _ => {
                    json!({"output_tokens":9007199254740992_u64,"private":"canary-never-retained"})
                }
            };
            let mut last =
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":usage});
            if case == "missing"
                && let Some(object) = last.as_object_mut()
            {
                object.remove("usage");
            }
            body.push_str(&sse(Some("message_delta"), last));
            body.push_str(&sse(Some("message_stop"), json!({"type":"message_stop"})));
            body
        }
        _ => {
            let mut body = sse(
                Some("response.created"),
                json!({"type":"response.created","response":{"id":"r","status":"in_progress","usage":if matches!(case,"missing"|"null"){json!({"input_tokens":10,"output_tokens":2})}else{Value::Null}}}),
            );
            body.push_str(&sse(
                Some("response.output_text.delta"),
                json!({"type":"response.output_text.delta","delta":"before"}),
            ));
            let usage = match case {
                "missing" | "null" | "never" => Value::Null,
                "partial" => json!({"input_tokens":10}),
                "failed_partial" => json!({"input_tokens":10}),
                "failed_complete" => json!({"input_tokens":10,"output_tokens":5}),
                _ => {
                    json!({"input_tokens":10,"output_tokens":5,"total_tokens":14,"private":"canary-never-retained"})
                }
            };
            let mut last = if matches!(case, "failed_partial" | "failed_complete") {
                json!({"type":"response.failed","response":{"id":"r","status":"failed","error":{"code":"server_error","message":"fixture failure"},"usage":usage}})
            } else {
                json!({"type":"response.completed","response":{"id":"r","status":"completed","output":[],"usage":usage}})
            };
            if case == "missing"
                && let Some(object) = last.get_mut("response").and_then(Value::as_object_mut)
            {
                object.remove("usage");
            }
            body.push_str(&sse(
                Some(if matches!(case, "failed_partial" | "failed_complete") {
                    "response.failed"
                } else {
                    "response.completed"
                }),
                last,
            ));
            body
        }
    }
}

#[tokio::test]
async fn invalid_usage_never_settles_an_older_snapshot_and_keeps_original_evidence() -> Result<()> {
    for (protocol, wire, cases) in [
        (
            "chat_completions",
            ApiProtocol::ChatCompletions,
            &[
                "alias",
                "decrease",
                "partial",
                "missing",
                "null",
                "never",
                "content",
                "error_alias",
                "error_decrease",
                "complement",
                "complement_zero",
                "total_regression",
                "cache_grow",
                "cache_regress",
                "post_done",
                "post_done_invalid",
                "late_priced",
            ][..],
        ),
        (
            "messages",
            ApiProtocol::Messages,
            &[
                "unsafe",
                "decrease",
                "missing",
                "null",
                "partial",
                "never",
                "final_zero",
            ][..],
        ),
        (
            "responses",
            ApiProtocol::Responses,
            &[
                "total",
                "missing",
                "null",
                "partial",
                "never",
                "failed_partial",
                "failed_complete",
            ][..],
        ),
    ] {
        for case in cases {
            let unknown = matches!(*case, "partial" | "missing" | "null");
            let success = unknown
                || matches!(
                    *case,
                    "never"
                        | "final_zero"
                        | "complement"
                        | "complement_zero"
                        | "cache_grow"
                        | "late_priced"
                );
            let harness = Harness::with_reply(
                protocol,
                StatusCode::OK,
                scripted(protocol, case),
                true,
                None,
            )
            .await?;
            let execution = harness
                .fixture
                .service
                .admit_execution(
                    harness
                        .fixture
                        .service
                        .submission(&harness.headers)
                        .await
                        .map_err(failure)?,
                    MODEL,
                    &wire,
                )
                .await
                .map_err(failure)?;
            let id = execution.id().clone();
            let mut pipeline = execution.pipeline()?;
            let meters = Arc::new(Mutex::new(Vec::new()));
            if *case == "late_priced" {
                Arc::get_mut(&mut pipeline)
                    .context("fresh pipeline")?
                    .route_hooks
                    .push(HookRegistration::new(
                        Arc::new(FixtureRates),
                        OperationScope::Generation,
                        TypeId::of::<FixtureRates>(),
                    ));
            }
            Arc::get_mut(&mut pipeline)
                .context("fresh pipeline")?
                .settlement_recorders
                .push(HookRegistration::new(
                    Arc::new(Recorder(meters.clone())),
                    OperationScope::Generation,
                    TypeId::of::<Recorder>(),
                ));
            let PipelineInput::Generation(prompt) =
                crate::gateway::http::parse_input(&wire, harness.request.clone())?
            else {
                anyhow::bail!("generation");
            };
            let mut request = PipelineRequest::new(MODEL, execution.caller(), *prompt);
            request.request_id = id.to_string();
            request.inbound_protocol = Some(wire.clone());
            request.headers = harness.headers.clone();
            execution.attach(pipeline.clone(), &mut request)?;
            let mut stream = pipeline.clone().execute_stream(request).await?;
            let mut error = None;
            let mut terminal = false;
            let mut delivered_usage = None;
            while let Some(part) = tokio::time::timeout(TIMEOUT, stream.next()).await? {
                match part {
                    Ok(part) => {
                        match &part {
                            bitrouter_ai::types::StreamPart::Usage { usage } => {
                                delivered_usage = Some(usage.clone())
                            }
                            bitrouter_ai::types::StreamPart::UsageUnavailable => {
                                delivered_usage = None
                            }
                            _ => {}
                        }
                        if part.is_terminal() {
                            ensure!(success, "invalid usage released success");
                            terminal = true;
                        }
                    }
                    Err(failure) => error = Some(failure),
                }
            }
            ensure!(
                error.is_none() == success && terminal == success,
                "{protocol}/{case}: wrong lifecycle: {error:?}"
            );
            if !success
                && !matches!(
                    *case,
                    "content"
                        | "post_done"
                        | "post_done_invalid"
                        | "failed_partial"
                        | "failed_complete"
                )
            {
                ensure!(matches!(
                    error,
                    Some(BitrouterError::UpstreamInvalidUsage { .. })
                ));
            }
            drop(stream);
            let owner = execution.receipt_owner()?.clone();
            drop(execution);
            // The execution lifecycle already owns its single drain waiter.
            // Observe quiescence rather than starting a competing shared drain.
            tokio::time::timeout(TIMEOUT, async {
                loop {
                    let recorded = meters
                        .lock()
                        .map_err(|_| anyhow::anyhow!("meter lock"))?
                        .len();
                    if recorded == 1 && owner.durable() {
                        return anyhow::Ok(());
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(2)).await;
                }
            })
            .await??;
            let meter = {
                let recorded = meters.lock().map_err(|_| anyhow::anyhow!("meter lock"))?;
                ensure!(
                    recorded.len() == 1,
                    "{protocol}/{case}: expected one final settlement, found {recorded:?}"
                );
                recorded.last().cloned().context("meter")?
            };
            ensure!(meter.failed != success);
            let receipt = harness.receipt(&Harness::client(false)?, &id).await?;
            ensure!(
                (receipt.outcome == Outcome::Completed) == success && receipt.attempts.len() == 1
            );
            let bytes = super::text_tokens::evidence(&harness, &id).await?;
            let evidence: ExecutionUsageEvidence = serde_json::from_slice(&bytes)?;
            ensure!(
                evidence.attempts[0].terminal_observed
                    == (success || matches!(*case, "failed_partial" | "failed_complete")),
                "{protocol}/{case}: terminal evidence {:?}, receipt {:?}",
                evidence.attempts,
                receipt.attempts
            );
            ensure!(!String::from_utf8_lossy(&bytes).contains("canary"));
            ensure!(
                evidence.frames.len()
                    >= if *case == "never" {
                        0
                    } else if protocol == "responses" {
                        1
                    } else {
                        2
                    },
                "invalid original observation dropped"
            );
            if matches!(
                *case,
                "content" | "post_done" | "post_done_invalid" | "failed_complete"
            ) {
                ensure!(
                    meter.input == 10
                        && meter.output == 5
                        && meter.origin == UsageOrigin::ProviderReported
                        && meter.raw
                );
                ensure!(
                    receipt.usage.input_tokens == Some(10)
                        && receipt.usage.output_tokens == Some(5)
                );
                if matches!(*case, "post_done" | "post_done_invalid") {
                    ensure!(
                        evidence.frames.len() == 2
                            && evidence.frames.iter().all(|frame| !frame.invalid)
                    );
                    ensure!(
                        evidence
                            .frames
                            .iter()
                            .flat_map(|frame| &frame.quantities)
                            .all(|q| q.dimension != Dimension::InputTokens || q.value == Some(10))
                    );
                }
            } else if matches!(*case, "cache_grow" | "late_priced") {
                let (input, read) = if *case == "late_priced" {
                    (10, 9)
                } else {
                    (12, 8)
                };
                ensure!(
                    meter.input == input
                        && meter.output == 2
                        && meter.read == read
                        && meter.write == 0
                        && meter.origin == UsageOrigin::ProviderReported
                );
                ensure!(
                    meter.raw_hit == Some(read)
                        && meter.raw_miss
                            == if *case == "late_priced" {
                                Some(1)
                            } else {
                                None
                            }
                );
                ensure!(
                    receipt.usage.input_tokens == Some(input)
                        && receipt.usage.output_tokens == Some(2)
                        && receipt.usage.cache_read_tokens == Some(read)
                        && receipt.usage.cache_write_tokens.is_none()
                );
                if *case == "late_priced" {
                    let delivered = delivered_usage.as_ref().context("delivered final usage")?;
                    ensure!(
                        delivered.prompt_tokens == 10
                            && delivered.completion_tokens == 2
                            && delivered.cache_read_tokens == 9
                            && delivered.cache_write_tokens == 0
                    );
                    ensure!(
                        delivered
                            .raw
                            .as_deref()
                            .is_some_and(|raw| raw.get("prompt_cache_hit_tokens")
                                == Some(&json!(9))
                                && raw.get("prompt_cache_miss_tokens") == Some(&json!(1)))
                    );
                    let frame = evidence.frames.last().context("native final frame")?;
                    for (dimension, value) in [
                        (Dimension::InputTokens, 10),
                        (Dimension::OutputTokens, 2),
                        (Dimension::PromptCacheHitTokens, 9),
                        (Dimension::PromptCacheMissTokens, 1),
                    ] {
                        ensure!(
                            frame
                                .quantities
                                .iter()
                                .any(|q| q.dimension == dimension && q.value == Some(value))
                        );
                    }
                    ensure!(
                        !frame
                            .quantities
                            .iter()
                            .any(|q| q.dimension == Dimension::CacheWriteTokens)
                    );
                    let usage = bitrouter_ai::types::Usage {
                        prompt_tokens: meter.input,
                        completion_tokens: meter.output,
                        cache_read_tokens: meter.read,
                        cache_write_tokens: meter.write,
                        ..Default::default()
                    };
                    ensure!(
                        fixture_pricing().nominal_cost(&usage)
                            == Some(num_rational::BigRational::from_integer(21.into()))
                    );
                } else {
                    ensure!(evidence.frames.last().is_some_and(|frame| {
                        !frame
                            .quantities
                            .iter()
                            .any(|q| q.dimension == Dimension::PromptCacheMissTokens)
                    }));
                }
            } else if *case == "failed_partial" {
                ensure!(meter.origin != UsageOrigin::ProviderReported);
                ensure!(
                    receipt.usage.input_tokens == Some(10) && receipt.usage.output_tokens.is_none()
                );
                ensure!(evidence.frames.last().is_some_and(|frame| {
                    frame
                        .quantities
                        .iter()
                        .any(|q| q.dimension == Dimension::InputTokens && q.value == Some(10))
                        && !frame
                            .quantities
                            .iter()
                            .any(|q| q.dimension == Dimension::OutputTokens)
                }));
            } else if matches!(*case, "complement" | "complement_zero") {
                let read = if *case == "complement_zero" { 10 } else { 8 };
                ensure!(
                    meter.input == 10
                        && meter.output == 5
                        && meter.read == read
                        && meter.write == 0
                        && meter.origin == UsageOrigin::ProviderReported
                );
                ensure!(
                    receipt.usage.cache_read_tokens == Some(read)
                        && receipt.usage.cache_write_tokens.is_none()
                );
                ensure!(
                    !receipt.attempts[0].native_usage.iter().any(|q| q.name
                        == bitrouter_ai::tenancy::execution::UsageDimension::CacheReadTokens)
                );
                ensure!(
                    !evidence
                        .frames
                        .iter()
                        .flat_map(|frame| &frame.quantities)
                        .any(|q| matches!(
                            q.dimension,
                            Dimension::PromptCacheHitTokens
                                | Dimension::CacheReadTokens
                                | Dimension::CacheWriteTokens
                        ))
                );
            } else if *case == "never" {
                ensure!(
                    meter.origin == UsageOrigin::Estimated && !meter.raw,
                    "never-reported estimator policy changed: {meter:?}"
                );
                ensure!(
                    receipt.usage.input_tokens.is_none() && receipt.usage.output_tokens.is_none()
                );
                ensure!(
                    evidence.estimate.is_some(),
                    "legacy estimator was not recorded"
                );
            } else if *case == "final_zero" {
                ensure!(
                    meter.input == 10
                        && meter.output == 0
                        && meter.origin == UsageOrigin::ProviderReported
                );
                ensure!(
                    receipt.usage.input_tokens == Some(10)
                        && receipt.usage.output_tokens == Some(0)
                );
            } else {
                ensure!(
                    meter.input == 0
                        && meter.output == 0
                        && meter.read == 0
                        && meter.write == 0
                        && meter.origin == UsageOrigin::Unknown
                        && !meter.raw,
                    "stale usage settled: {meter:?}"
                );
                ensure!(
                    receipt.usage.input_tokens.is_none() && receipt.usage.output_tokens.is_none()
                );
                ensure!(
                    evidence.estimate.is_none(),
                    "unavailable/invalid final usage was estimated"
                );
            }
            if matches!(*case, "decrease" | "error_decrease") {
                let last = evidence.frames.last().context("last raw frame")?;
                ensure!(
                    last.quantities
                        .iter()
                        .any(|q| q.dimension == Dimension::OutputTokens && q.value == Some(4))
                );
            }
            if matches!(*case, "alias" | "error_alias") {
                let last = evidence.frames.last().context("last raw frame")?;
                ensure!(
                    last.quantities
                        .iter()
                        .any(|q| q.dimension == Dimension::PromptCacheMissTokens
                            && q.value == Some(3))
                );
            }
            ensure!(harness.calls.load(Ordering::SeqCst) == 1);
            harness.fixture.service.shutdown().await?;
        }
    }
    Ok(())
}
