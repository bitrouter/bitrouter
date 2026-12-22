//! A prepared target change is rejected before JSON/SSE execution. The same
//! physical-attempt policy also fences ordinary fallback after an unknown send.
use super::*;
use crate::gateway::pipeline::compaction::{Admission, Certainty, Dispatch, control};

struct PreparedExecutor(std::sync::Mutex<Vec<String>>);

#[async_trait]
impl Executor for PreparedExecutor {
    async fn prepare_compaction(
        &self,
        target: &RoutingTarget,
        _prompt: &Prompt,
        _stream: bool,
        _ctx: &PipelineContext,
    ) -> Result<Admission> {
        Ok(Admission {
            target: target.provider_name.clone(),
            body: "fixture-renderer/v1".into(),
            input_tokens: 10,
            safe_input: if target.provider_name == "smaller" {
                5
            } else {
                100
            },
            output_tokens: 10,
            backend: None,
            estimated: false,
        })
    }
    async fn execute(
        &self,
        target: &RoutingTarget,
        _prompt: &Prompt,
        ctx: &PipelineContext,
    ) -> Result<ExecutionResult> {
        self.sent(target, ctx)?;
        Err(BitrouterError::UpstreamTimeout)
    }
    async fn execute_stream(
        &self,
        target: &RoutingTarget,
        _prompt: &Prompt,
        ctx: &PipelineContext,
    ) -> Result<StreamPartStream> {
        self.sent(target, ctx)?;
        Err(BitrouterError::UpstreamTimeout)
    }
}

impl PreparedExecutor {
    fn sent(&self, target: &RoutingTarget, ctx: &PipelineContext) -> Result<()> {
        self.0
            .lock()
            .map_err(|_| BitrouterError::internal("fixture unavailable"))?
            .push(target.provider_name.clone());
        if let Some(control) = control(ctx) {
            control.record(|evidence| evidence.sent = true)?;
        }
        Ok(())
    }
}

#[tokio::test]
async fn prepared_target_changes_and_unknown_dispatch_fence_json_and_sse_fallback() -> Result<()> {
    for streamed in [false, true] {
        let routes = routing_table(&["large", "smaller"]);
        let executor = Arc::new(PreparedExecutor(std::sync::Mutex::new(Vec::new())));
        let mut builder = PipelineBuilder::new();
        builder
            .routing_table(routes.clone())
            .executor(executor.clone());
        let pipeline = Arc::new(builder.build()?);
        let inspect = Arc::new(Dispatch::new(None));
        let request_with = |control: Arc<Dispatch>| {
            let mut request = request();
            request
                .extensions
                .insert(Arc::new(crate::orchestrator::ModelStep(Some(control))));
            request
        };
        if streamed {
            assert!(
                pipeline
                    .clone()
                    .execute_stream(request_with(inspect.clone()))
                    .await
                    .is_err()
            );
        } else {
            assert!(
                pipeline
                    .execute(request_with(inspect.clone()))
                    .await
                    .is_err()
            );
        }
        let expected = inspect
            .evidence
            .lock()
            .map_err(|_| BitrouterError::internal("fixture unavailable"))?
            .admission
            .clone()
            .ok_or_else(|| BitrouterError::internal("missing fixture admission"))?;
        assert_eq!(inspect.certainty(), Certainty::NotDispatched);
        routes.insert("test-model", vec![target("smaller")]);
        let stale = Arc::new(Dispatch::new(Some(expected.clone())));
        if streamed {
            assert!(
                pipeline
                    .clone()
                    .execute_stream(request_with(stale.clone()))
                    .await
                    .is_err()
            );
        } else {
            assert!(pipeline.execute(request_with(stale.clone())).await.is_err());
        }
        assert_eq!(stale.certainty(), Certainty::NotDispatched);
        assert!(
            executor
                .0
                .lock()
                .map_err(|_| BitrouterError::internal("fixture unavailable"))?
                .is_empty()
        );
        routes.insert("test-model", vec![target("large"), target("smaller")]);
        let dispatched = Arc::new(Dispatch::new(Some(expected)));
        if streamed {
            assert!(
                pipeline
                    .clone()
                    .execute_stream(request_with(dispatched.clone()))
                    .await
                    .is_err()
            );
        } else {
            assert!(
                pipeline
                    .execute(request_with(dispatched.clone()))
                    .await
                    .is_err()
            );
        }
        assert_eq!(dispatched.certainty(), Certainty::Unconfirmed);
        assert_eq!(
            *executor
                .0
                .lock()
                .map_err(|_| BitrouterError::internal("fixture unavailable"))?,
            vec!["large"]
        );
    }
    Ok(())
}
