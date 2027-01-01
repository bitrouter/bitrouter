//! A resumption token stays with the model and account that issued it.
use super::*;
use serde_json::json;

fn messages_request(resumption: serde_json::Value) -> PipelineRequest {
    let mut request = request();
    request.inbound_protocol = Some(ApiProtocol::Messages);
    if let crate::gateway::pipeline::types::PipelineInput::Generation(prompt) = &mut request.input {
        prompt.params.extra_protocol = Some(ApiProtocol::Messages);
        prompt.params.extra.insert("resumption".into(), resumption);
    }
    request
}

fn resuming() -> PipelineRequest {
    messages_request(json!({"type":"enabled","token":"opaque"}))
}

fn messages_target(provider: &str) -> RoutingTarget {
    RoutingTarget {
        api_protocol: ApiProtocol::Messages,
        ..target(provider)
    }
}

/// A route whose first dispatch fails retryably and whose second answers.
fn flaky(targets: Vec<RoutingTarget>) -> Arc<Pipeline> {
    let routes = Arc::new(StaticRoutingTable::new());
    routes.insert("test-model", targets);
    pipeline_with(
        routes,
        Arc::new(MockExecutor::new(vec![
            MockResponse::Error(BitrouterError::UpstreamRateLimited {
                retry_after: None,
                detail: None,
            }),
            MockResponse::Generate(GenerateResult {
                content: vec![Content::Text {
                    text: "second".into(),
                    provider_metadata: Default::default(),
                }],
                usage: None,
                finish_reason: None,
                response_id: None,
                stop_details: None,
                provider_metadata: Default::default(),
            }),
        ])),
        |_| {},
    )
}

#[tokio::test]
async fn a_token_dispatches_one_messages_target_without_fallback() -> Result<()> {
    let accounts = || vec![messages_target("a-provider"), messages_target("a-provider")];
    assert!(matches!(
        flaky(accounts()).execute(resuming()).await,
        Err(BitrouterError::UpstreamRateLimited { .. })
    ));
    // A request that only enables resumption falls back as usual.
    flaky(accounts())
        .execute(messages_request(json!({"type":"enabled"})))
        .await?;
    Ok(())
}

#[tokio::test]
async fn a_token_is_refused_without_one_messages_route() -> Result<()> {
    let other_model = RoutingTarget {
        service_id: "other-model".into(),
        ..messages_target("a-provider")
    };
    for (targets, guidance) in [
        (
            vec![messages_target("a-provider"), messages_target("b-provider")],
            "provider:model",
        ),
        (
            vec![messages_target("a-provider"), other_model],
            "provider:model",
        ),
        (vec![target("a-provider")], "speaks Messages"),
    ] {
        let Err(error) = flaky(targets).execute(resuming()).await else {
            return Err(BitrouterError::internal("an unpinned token was routed"));
        };
        assert!(
            matches!(error, BitrouterError::BadRequest { .. }),
            "{error:?}"
        );
        assert!(error.to_string().contains(guidance), "{error}");
    }
    Ok(())
}

#[tokio::test]
async fn a_policy_cannot_choose_the_model_of_a_token() -> Result<()> {
    let mut builder = PipelineBuilder::new();
    builder
        .routing_table(Arc::new(NamedRoutingTable))
        .executor(Arc::new(MockExecutor::new(Vec::new())));
    let pipeline = Arc::new(builder.build()?);
    let mut input = resuming();
    input.original_model = "bitrouter/adaptive".into();
    input.model = "bitrouter/adaptive".into();
    let Err(error) = pipeline.execute(input).await else {
        return Err(BitrouterError::internal("a policy routed a token"));
    };
    assert!(error.to_string().contains("provider:model"), "{error}");
    Ok(())
}
