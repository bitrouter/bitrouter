//! A refused wire terminal is a delivery failure, not an unacknowledged
//! continuation transaction when that invocation never reserved one.
use super::*;
use crate::{
    continuation::{ContinuationRuntime, tenant::runtime::Runtime},
    gateway::pipeline::{
        context::PipelineContext,
        hooks::{HookDecision, PreRequestHook},
        settlement::{RequiredFinalizationReceipt, RequiredFinalizer},
        types::{PipelineInput, PipelineRequest},
    },
};
use bitrouter_ai::{
    tenancy::{execution::Outcome, operation::ErrorCode, usage_evidence::ExecutionUsageEvidence},
    types::ApiProtocol,
};

struct Bound {
    harness: Harness,
    context: PipelineContext,
    continuation: ContinuationRuntime,
}
impl Bound {
    async fn new(protocol: &str, wire: ApiProtocol) -> Result<Self> {
        let harness = Harness::new(
            protocol,
            StatusCode::OK,
            json_response(protocol, full_usage(protocol))?,
        )
        .await?;
        let service = &harness.fixture.service;
        let execution = service
            .admit_execution(
                service
                    .submission(&harness.headers)
                    .await
                    .map_err(failure)?,
                MODEL,
                &wire,
            )
            .await
            .map_err(failure)?;
        let pipeline = execution.pipeline()?;
        let PipelineInput::Generation(prompt) =
            crate::gateway::http::parse_input(&wire, harness.request.clone())?
        else {
            anyhow::bail!("generation fixture");
        };
        let mut request = PipelineRequest::new(MODEL, execution.caller(), *prompt);
        request.request_id = execution.id().to_string();
        request.inbound_protocol = Some(wire);
        request.headers = harness.headers.clone();
        execution.attach(pipeline, &mut request)?;
        let mut context = PipelineContext::new(request);
        let continuation =
            ContinuationRuntime::for_tenant(service.continuation_registry().clone(), execution)?;
        ensure!(matches!(
            PreRequestHook::check(&continuation, &mut context).await?,
            HookDecision::Allow
        ));
        Ok(Self {
            harness,
            context,
            continuation,
        })
    }

    fn runtime(&self) -> Result<Arc<Runtime>> {
        self.context
            .extension::<Runtime>()
            .context("request-local continuation runtime")
    }

    async fn stop(self) -> Result<()> {
        let Self {
            harness,
            context,
            continuation,
        } = self;
        drop((context, continuation));
        ensure!(harness.calls.load(Ordering::SeqCst) == 0);
        tokio::time::timeout(TIMEOUT, harness.fixture.service.shutdown()).await??;
        Ok(())
    }
}

#[tokio::test]
async fn no_work_finalization_requires_the_original_recorded_invocation() -> Result<()> {
    let bound = Bound::new("messages", ApiProtocol::Messages).await?;
    let runtime = bound.runtime()?;
    let receipt = RequiredFinalizationReceipt::new();
    let other = RequiredFinalizationReceipt::new();
    ensure!(!runtime.confirmed_compensation(&receipt));
    let finalization = bound.context.required_finalization_context(true);
    bound.continuation.finalize(&finalization).await?;
    ensure!(
        !runtime.confirmed_compensation(&receipt),
        "a receipt-free call must not certify another invocation"
    );
    bound
        .continuation
        .finalize_with_receipt(&finalization, &receipt)
        .await?;
    ensure!(runtime.confirmed_compensation(&receipt.clone()));
    ensure!(!runtime.confirmed_compensation(&other));
    ensure!(bound.continuation.finalize(&finalization).await.is_err());
    ensure!(
        bound
            .continuation
            .finalize_with_receipt(&finalization, &receipt)
            .await
            .is_err()
    );
    ensure!(
        bound
            .continuation
            .finalize_with_receipt(&finalization, &other)
            .await
            .is_err(),
        "a duplicate finalizer invocation must not replace no-work proof"
    );
    ensure!(!runtime.confirmed_compensation(&other));
    drop(runtime);
    bound.stop().await
}

#[tokio::test]
async fn no_work_finalization_cannot_certify_unproven_or_corrupt_source_state() -> Result<()> {
    let bound = Bound::new("messages", ApiProtocol::Messages).await?;
    let runtime = bound.runtime()?;
    let receipt = RequiredFinalizationReceipt::new();
    runtime.record(Err(ErrorCode::AuthorityUnavailable));
    ensure!(
        bound
            .continuation
            .finalize_with_receipt(&bound.context.required_finalization_context(true), &receipt)
            .await
            .is_err()
    );
    ensure!(!runtime.confirmed_compensation(&receipt));
    drop(runtime);
    bound.stop().await
}

#[tokio::test]
async fn no_work_finalization_does_not_certify_an_unregistered_responses_request() -> Result<()> {
    let bound = Bound::new("messages", ApiProtocol::Messages).await?;
    let runtime = bound.runtime()?;
    let receipt = RequiredFinalizationReceipt::new();
    let mut finalization = bound.context.required_finalization_context(true);
    finalization.inbound_protocol = Some(ApiProtocol::Responses);
    ensure!(
        bound
            .continuation
            .finalize_with_receipt(&finalization, &receipt)
            .await
            .is_err()
    );
    ensure!(!runtime.confirmed_compensation(&receipt));
    drop(runtime);
    bound.stop().await
}

#[tokio::test]
async fn no_work_compensation_rejects_source_state_that_became_unproven() -> Result<()> {
    let bound = Bound::new("messages", ApiProtocol::Messages).await?;
    let runtime = bound.runtime()?;
    let receipt = RequiredFinalizationReceipt::new();
    bound
        .continuation
        .finalize_with_receipt(&bound.context.required_finalization_context(true), &receipt)
        .await?;
    ensure!(runtime.confirmed_compensation(&receipt));
    runtime.record(Err(ErrorCode::AuthorityUnavailable));
    ensure!(!runtime.confirmed_compensation(&receipt));
    drop(runtime);
    bound.stop().await
}

#[tokio::test]
async fn real_ticket_needs_its_matching_actor_ack_even_without_a_publishable_proof() -> Result<()> {
    let bound = Bound::new("responses", ApiProtocol::Responses).await?;
    let runtime = bound.runtime()?;
    let receipt = RequiredFinalizationReceipt::new();
    let other = RequiredFinalizationReceipt::new();
    let finalization = bound.context.required_finalization_context(true);
    bound
        .continuation
        .finalize_with_receipt(&finalization, &receipt)
        .await?;
    ensure!(!runtime.confirmed_compensation(&receipt));
    bound
        .continuation
        .rollback_with_receipt(&finalization, &other)
        .await?;
    ensure!(!runtime.confirmed_compensation(&receipt));
    ensure!(!runtime.confirmed_compensation(&other));
    bound
        .continuation
        .rollback_with_receipt(&finalization, &receipt)
        .await?;
    ensure!(runtime.confirmed_compensation(&receipt));
    ensure!(!runtime.confirmed_compensation(&other));
    drop(runtime);
    bound.stop().await
}

#[tokio::test]
async fn messages_unknown_wire_terminal_without_continuation_work_releases_owned_capacity()
-> Result<()> {
    let events = [
        (
            "message_start",
            json!({"type":"message_start","message":{
                "id":"native","role":"assistant","content":[],
                "usage":{"input_tokens":2,"output_tokens":0}
            }}),
        ),
        (
            "content_block_start",
            json!({"type":"content_block_start","index":0,
            "content_block":{"type":"text","text":""}}),
        ),
        (
            "content_block_delta",
            json!({"type":"content_block_delta","index":0,
            "delta":{"type":"text_delta","text":"provisional"}}),
        ),
        (
            "content_block_stop",
            json!({"type":"content_block_stop","index":0}),
        ),
        (
            "message_delta",
            json!({"type":"message_delta","delta":{},"usage":{"output_tokens":2}}),
        ),
        (
            "message_delta",
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
        ),
        ("message_stop", json!({"type":"message_stop"})),
    ];
    let body = events
        .into_iter()
        .map(|(event, value)| format!("event: {event}\ndata: {value}\n\n"))
        .collect::<String>();
    let harness = Harness::with_reply("messages", StatusCode::OK, body, true, None).await?;
    let client = Harness::client(false)?;
    let response = harness.send(&client).send().await?;
    let id = execution_id(&response)?;
    ensure!(response.status() == StatusCode::OK);
    let body = response.text().await?;
    ensure!(body.contains("\"type\":\"error\"") && !body.contains("event: message_stop"));
    let receipt = harness.receipt(&client, &id).await?;
    ensure!(receipt.outcome == Outcome::Failed);
    ensure!(receipt.usage.input_tokens.is_none() && receipt.usage.output_tokens.is_none());
    let evidence: ExecutionUsageEvidence =
        serde_json::from_slice(&super::text_tokens::evidence(&harness, &id).await?)?;
    ensure!(evidence.estimate.is_none());
    ensure!(harness.calls.load(Ordering::SeqCst) == 1);
    tokio::time::timeout(TIMEOUT, harness.fixture.service.admission.wait_drained()).await?;
    tokio::time::timeout(TIMEOUT, harness.fixture.service.shutdown()).await??;
    Ok(())
}
