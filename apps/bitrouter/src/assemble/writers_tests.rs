//! Assembly boundary tests. The shared fixture invokes the installed callbacks;
//! it does not substitute for the separate ingress/receiver process campaign.

use std::any::TypeId;

use anyhow::{Context, Result, ensure};
use bitrouter_ai::types::{GenerationParams, Message, ModelOperation, Prompt, Role, UsageOrigin};
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

use super::Assembled;
use crate::gateway::caller::CallerContext;
use crate::gateway::pipeline::context::PipelineContext;
use crate::gateway::pipeline::execution::Pipeline;
use crate::gateway::pipeline::types::PipelineRequest;

fn combine(results: impl IntoIterator<Item = Result<()>>) -> Result<()> {
    let errors = results
        .into_iter()
        .filter_map(Result::err)
        .map(|error| format!("{error:#}"))
        .collect::<Vec<_>>();
    ensure!(errors.is_empty(), "{}", errors.join("\n"));
    Ok(())
}

fn context(id: &str, model: &str) -> PipelineContext {
    let prompt = Prompt {
        model: model.into(),
        system: None,
        system_provider_metadata: Default::default(),
        messages: vec![Message::text(Role::User, "assembly fixture")],
        tools: Vec::new(),
        params: GenerationParams::default(),
        response_format: None,
        tool_choice: None,
        stream: false,
    };
    let mut request = PipelineRequest::new(
        model,
        CallerContext::new("fixture-key", "fixture-owner"),
        prompt,
    );
    request.request_id = id.into();
    PipelineContext::new(request)
}

fn hook_types(pipeline: &Pipeline) -> Vec<TypeId> {
    let mut ids = Vec::new();
    ids.extend(
        pipeline
            .pre_resolution_hooks
            .iter()
            .map(|hook| hook.type_id),
    );
    ids.extend(
        pipeline
            .router_preparation_hooks
            .iter()
            .map(|hook| hook.type_id),
    );
    ids.extend(pipeline.pre_request_hooks.iter().map(|hook| hook.type_id));
    ids.extend(pipeline.route_hooks.iter().map(|hook| hook.type_id));
    ids.extend(pipeline.observe_hooks.iter().map(|hook| hook.type_id));
    ids.extend(
        pipeline
            .settlement_recorders
            .iter()
            .map(|hook| hook.type_id),
    );
    ids
}

fn assert_writer_mode(pipeline: &Pipeline, shared: bool) {
    let ids = hook_types(pipeline);
    for local in [
        TypeId::of::<super::MeteringRecorder>(),
        TypeId::of::<super::PolicySettlementRecorder>(),
        TypeId::of::<crate::gateway::observability::binding::CanonicalRequestBinding>(),
        TypeId::of::<crate::gateway::observability::requests::GatewayRequestTracker>(),
        TypeId::of::<crate::gateway::metering::judge::JudgeCosts>(),
    ] {
        assert_eq!(ids.contains(&local), !shared);
    }
    for operation in [ModelOperation::Generation, ModelOperation::Decisions] {
        assert!(
            pipeline
                .route_hooks
                .iter()
                .any(|hook| hook.type_id == TypeId::of::<super::CaptureTariffs>()
                    && hook.supports(operation))
        );
        assert!(
            pipeline
                .pre_request_hooks
                .iter()
                .any(|hook| hook.type_id == TypeId::of::<super::PolicyHook>()
                    && hook.supports(operation))
        );
    }
}

async fn record(assembled: &Assembled, context: &mut PipelineContext) -> Result<()> {
    let mut settlement = context.settlement_context();
    settlement.provider_id = "vendor".into();
    settlement.model_id = "model".into();
    settlement.prompt_tokens = 10;
    settlement.completion_tokens = 5;
    settlement.usage_origin = UsageOrigin::ProviderReported;
    settlement.request_duration_ms = 100;
    for recorder in &assembled
        .app
        .language_model()
        .context("pipeline missing")?
        .settlement_recorders
    {
        if recorder.supports(settlement.operation) {
            recorder.record(&mut settlement).await?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn local_assembly_keeps_durable_hooks_and_metering() -> Result<()> {
    let home = tempfile::tempdir()?;
    let config = crate::config::parse_with(
        "inherit_defaults: false\nregistry:\n  enabled: false\nserver:\n  listen: '127.0.0.1:0'\ndatabase:\n  url: 'sqlite::memory:'\n",
        |_| None,
    )?;
    let config_path = home.path().join("bitrouter.yaml");
    let assembled = super::build_app_with_path(&config, Some(&config_path)).await?;
    let result = async {
        let pipeline = assembled.app.language_model().context("pipeline missing")?;
        assert_writer_mode(pipeline, false);
        let mut request = context("local-writer-positive", "vendor:model");
        record(&assembled, &mut request).await?;
        let row = assembled
            .db
            .query_one(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT COUNT(*) AS count FROM requests WHERE request_id = 'local-writer-positive'"
                    .to_owned(),
            ))
            .await?
            .context("metering count missing")?;
        ensure!(row.try_get::<i64>("", "count")? == 1);
        Ok::<(), anyhow::Error>(())
    }
    .await;
    let drained = assembled
        .app
        .language_model()
        .context("pipeline missing")?
        .drain_required_pending_settlements()
        .await;
    combine([
        result.context("local writer exercise"),
        drained.map(|_| ()).context("local settlement cleanup"),
    ])
}

/// A `container_auto` request reuses the sandbox container of the response
/// it continues, so the continuation runtime resolves that response before
/// the sandbox selection hook picks the container.
#[cfg(feature = "server-tools")]
#[tokio::test]
async fn continuations_resolve_before_sandbox_selection() -> Result<()> {
    use crate::gateway::pipeline::server_tools::sandbox::selection::SandboxSelectionHook;

    let home = tempfile::tempdir()?;
    let config = crate::config::parse_with(
        "inherit_defaults: false\nregistry:\n  enabled: false\nserver:\n  listen: '127.0.0.1:0'\ndatabase:\n  url: 'sqlite::memory:'\nserver_tools:\n  sandbox:\n    driver: {kind: docker, image: unused}\n    network: none\n",
        |_| None,
    )?;
    let config_path = home.path().join("bitrouter.yaml");
    let assembled = super::build_app_with_path(&config, Some(&config_path)).await?;
    let result = (|| {
        let pipeline = assembled.app.language_model().context("pipeline missing")?;
        let position = |type_id: TypeId| {
            pipeline
                .pre_resolution_hooks
                .iter()
                .position(|hook| hook.type_id == type_id)
        };
        let continuation = position(TypeId::of::<crate::continuation::ContinuationRuntime>())
            .context("continuation runtime missing")?;
        let selection =
            position(TypeId::of::<SandboxSelectionHook>()).context("sandbox selection missing")?;
        ensure!(
            continuation < selection,
            "sandbox selection runs before the continuation runtime"
        );
        Ok(())
    })();
    let stopped = assembled.shutdown_state().finish().await;
    if let Some(sandbox) = &assembled.sandbox {
        sandbox.stop().await;
    }
    combine([
        result.context("hook order"),
        stopped.context("assembly shutdown"),
    ])
}
