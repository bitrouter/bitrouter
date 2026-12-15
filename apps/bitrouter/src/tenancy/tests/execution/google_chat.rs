//! Managed Google replay admission must use the invocation's prepared credential.

use super::*;
use crate::gateway::{
    model::{
        protocol::{InboundAdapter, OutboundAdapter, chat_completions::ChatCompletionsAdapter},
        target::ModelTarget,
    },
    pipeline::{
        context::PipelineContext,
        executor::{Executor, HttpExecutor},
        types::PipelineRequest,
    },
};
use bitrouter_ai::conversion::conversion_report::{ConversionDisposition, ConversionReason};
use bitrouter_ai::types::{Content, Message, Role};

const CREDENTIAL: &str = "owned-google-replay-fixture";

async fn provision() -> Result<(Fixture, ResourceRef)> {
    let mut fixture = Fixture::new().await?;
    fixture.service.shutdown().await?;
    let resources = crate::tenancy::resources::Resources::with_key(
        fixture.installation.clone(),
        fixture.wrapping_key,
    )?;
    let reference = |kind, id: &str| -> Result<ResourceRef> {
        Ok(ResourceRef {
            owner_kind: OwnerKind::Tenant,
            owner_id: fixture.tenant.as_str().try_into()?,
            resource_kind: kind,
            resource_id: id.try_into()?,
            revision_id: "r1".try_into()?,
        })
    };
    let route = reference(ResourceKind::Route, MODEL)?;
    let slot = reference(ResourceKind::Credential, "google-slot")?;
    resources.provision_bytes(&fixture.db, &serde_json::to_vec(&json!({
        "format":1, "installation_id":fixture.installation,
        "resources":[
            {"reference":slot,"definition":{"kind":"credential","credential":{
                "type":"api_key","data":{"value":CREDENTIAL}}}},
            {"reference":route,"definition":{"kind":"route","selector":"mock:model-a","policy":null,
                "routing":{"providers":{"mock":{
                    "api_base":"https://example.invalid/v1",
                    "api_protocol":[{"*":"chat_completions"}],
                    "models":[{"id":"model-a","compatibility":{"chat_completions":{"google_extensions":true}}}]
                }}},
                "credentials":[{"provider":"mock","account":"default","credential":slot}]}}
        ]
    }))?).await?;
    let snapshot = crate::tenancy::store::load(&fixture.db, Utc::now()).await?;
    fixture.service =
        Service::start_prepared(fixture.db.clone(), None, snapshot, Arc::new(resources)).await?;
    Ok((fixture, route))
}

fn followup(producer: &ModelTarget) -> Result<bitrouter_ai::types::Prompt> {
    let result = ChatCompletionsAdapter.parse_response(json!({
        "choices":[{"message":{"role":"assistant","tool_calls":[{
            "id":"lookup-1","type":"function","function":{"name":"lookup","arguments":"{}"},
            "extra_content":{"google":{"thought_signature":"opaque-signed-tool"}}
        }]},"finish_reason":"tool_calls"}]
    }))?;
    let result = crate::gateway::providers::google_chat::bind_result(result, producer)?;
    let mut prompt = ChatCompletionsAdapter.parse_request(json!({
        "model":MODEL,"messages":[{"role":"user","content":"look up the answer"}]
    }))?;
    prompt.messages.push(Message {
        role: Role::Assistant,
        content: result.content,
        prefix: None,
    });
    prompt.messages.push(Message {
        role: Role::Tool,
        prefix: None,
        content: vec![Content::ToolResult {
            call_id: "lookup-1".into(),
            tool_name: None,
            output: bitrouter_ai::types::ToolResultOutput::Text {
                value: "answer".into(),
            },
            dynamic: false,
            provider_metadata: Default::default(),
        }],
    });
    Ok(prompt)
}

#[tokio::test]
async fn managed_google_followup_preflight_uses_the_prepared_invocation_credential() -> Result<()> {
    let (fixture, route) = provision().await?;
    let revision = draft(&fixture, &route, "draft-google-followup", 25).await?;
    let credential = fixture.issue("issue-google-followup").await?;
    fixture
        .service
        .dispatch_test_ready
        .store(true, Ordering::Release);
    let headers = headers(
        &fixture,
        credential.secret.as_deref().context("credential secret")?,
        &revision.revision_id,
    )?;
    let execution = admitted(&fixture, &headers).await?;
    let target = execution
        .route()
        .route_chain(MODEL, &RoutingPrefs::default(), &execution.caller())
        .await?
        .into_iter()
        .next()
        .context("managed Google target")?;
    ensure!(target.api_key.is_empty());
    let mut producer = target.model_target();
    producer.api_key = CREDENTIAL.into();
    let prompt = followup(&producer)?;
    let mut request = PipelineRequest::new(MODEL, execution.caller(), prompt.clone());
    request.extensions.insert(execution.clone());
    let ctx = PipelineContext::new(request);
    let executor = HttpExecutor::with_defaults()?;

    // Admission must not resolve a secret before the authorized preparation
    // phase. The synchronous target accessor can only read the prepared slot.
    ensure!(matches!(
        execution.google_chat_target(&target),
        Err(ErrorCode::AuthorityUnavailable)
    ));
    // The executor may only run after preparation. Calling it prematurely
    // correctly rejects the managed execution permanently, so do not reuse
    // such a rejected invocation for the valid followup checks below.
    ensure!(
        execution
            .prepare_google_chat(&target)
            .await
            .map_err(|code| anyhow::anyhow!("{code:?}"))
            .context("prepare admitted Google credential")?
    );

    for streamed in [false, true] {
        let report = executor
            .preflight_managed(&target, &prompt, streamed, &ctx)
            .with_context(|| format!("same-credential followup, stream={streamed}"))?;
        ensure!(report.issues.is_empty());
        producer.api_key = "different-google-credential".into();
        let wrong = followup(&producer)?;
        let failure = executor
            .preflight_managed(&target, &wrong, streamed, &ctx)
            .err()
            .context("wrong credential replay admitted")?;
        let crate::gateway::error::BitrouterError::Incompatible { report } = failure else {
            anyhow::bail!("wrong credential lost replay diagnostic");
        };
        ensure!(report.issues.iter().any(|issue| issue.reason
            == ConversionReason::NativeReasoningAuthorityUnproven
            && issue.disposition == ConversionDisposition::RejectReplay));
    }
    ensure!(target.api_key.is_empty());
    ensure!(ctx.require_generation_prompt()? == &prompt);
    drop(ctx);
    drop(execution);
    fixture.service.shutdown().await?;
    Ok(())
}
