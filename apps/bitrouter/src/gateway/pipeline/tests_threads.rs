//! A message thread stays with the caller, selector and target that hold it.
use super::*;
use crate::continuation::{ContinuationKey, ContinuationKeySource};
use crate::gateway::pipeline::threads::{Thread, ThreadTurn};
use serde_json::json;

/// Keeps threads at the named providers only.
struct ThreadTable {
    routes: StaticRoutingTable,
    keeping: &'static [&'static str],
}

#[async_trait]
impl RoutingTable for ThreadTable {
    async fn route_chain(
        &self,
        model: &str,
        prefs: &RoutingPrefs,
        caller: &CallerContext,
    ) -> Result<Vec<RoutingTarget>> {
        self.routes.route_chain(model, prefs, caller).await
    }

    fn message_threads(&self, provider: &str) -> bool {
        self.keeping.contains(&provider)
    }

    fn list_models(&self) -> Vec<ModelInfo> {
        self.routes.list_models()
    }

    fn model_info(&self, model: &str) -> Option<ModelInfo> {
        self.routes.model_info(model)
    }
}

const ROUTE: [&str; 3] = ["a-provider", "b-provider", "c-provider"];

fn table() -> ThreadTable {
    let routes = StaticRoutingTable::new();
    routes.insert("test-model", chain(&ROUTE));
    routes.insert("single-model", chain(&ROUTE[..1]));
    ThreadTable {
        routes,
        keeping: &ROUTE[..2],
    }
}

fn chain(providers: &[&str]) -> Vec<RoutingTarget> {
    providers
        .iter()
        .map(|provider| RoutingTarget {
            api_protocol: ApiProtocol::Messages,
            ..target(provider)
        })
        .collect()
}

fn random_keys() -> Result<ContinuationKeySource> {
    ContinuationKey::from_bytes(rand::random())
        .map(ContinuationKeySource::fixed)
        .map_err(|error| BitrouterError::internal(error.to_string()))
}

fn threaded(model: &str, user: &str, thread: serde_json::Value) -> PipelineRequest {
    let mut prompt = prompt();
    prompt.params.extra_protocol = Some(ApiProtocol::Messages);
    prompt.params.extra.insert("thread".into(), thread);
    let mut request = PipelineRequest::new(model, CallerContext::new("k1", user), prompt);
    request.inbound_protocol = Some(ApiProtocol::Messages);
    request
}

fn continuing(id: &str) -> serde_json::Value {
    json!({"type": "continue", "previous_message_id": id})
}

fn route(
    request: PipelineRequest,
    chain: &mut Vec<RoutingTarget>,
    keys: &ContinuationKeySource,
) -> Result<ThreadTurn> {
    let ctx = PipelineContext::new(request);
    Thread::of(ctx.require_generation_prompt()?)?
        .ok_or_else(|| BitrouterError::internal("no thread"))?
        .route(chain, &ctx, &table(), Some(keys))
}

/// The id of a message that `issuer` returned as `msg_native` in a new thread.
fn issued(issuer: &RoutingTarget, keys: &ContinuationKeySource) -> Result<String> {
    let request = threaded("test-model", "u1", json!({"type": "create"}));
    let mut candidates = chain(&ROUTE);
    let turn = route(request, &mut candidates, keys)?;
    assert_eq!(candidates.len(), ROUTE.len());
    turn.message_ids(issuer)
        .ok_or_else(|| BitrouterError::internal("the target keeps no threads"))?
        .public("msg_native")
}

#[test]
fn a_message_id_continues_at_the_target_that_issued_it() -> Result<()> {
    let keys = random_keys()?;
    let id = issued(&chain(&ROUTE)[1], &keys)?;
    assert!(id.starts_with("msg_") && !id.contains("native"), "{id}");

    let mut candidates = chain(&ROUTE);
    let turn = route(
        threaded("test-model", "u1", continuing(&id)),
        &mut candidates,
        &keys,
    )?;
    assert_eq!(candidates.len(), 1);
    assert_eq!(candidates[0].provider_name, "b-provider");
    let mut body = json!({"thread": continuing(&id), "messages": []});
    assert_eq!(
        turn.prepare_body(&mut body, &candidates[0]),
        Some(("msg_native".into(), id))
    );
    assert_eq!(
        body,
        json!({"thread": continuing("msg_native"), "messages": []})
    );
    Ok(())
}

#[test]
fn a_message_id_works_nowhere_else() -> Result<()> {
    let (keys, other_keys) = (random_keys()?, random_keys()?);
    let id = issued(&chain(&ROUTE)[1], &keys)?;
    let altered = format!("{}A", &id[..id.len() - 1]);
    let altered = if altered == id {
        format!("{}B", &id[..id.len() - 1])
    } else {
        altered
    };
    let other_account = RoutingTarget {
        account_label: Some("other".into()),
        ..chain(&ROUTE)[1].clone()
    };
    for (case, model, user, id, mut candidates, keys) in [
        (
            "caller",
            "test-model",
            "u2",
            id.as_str(),
            chain(&ROUTE),
            &keys,
        ),
        (
            "selector",
            "bitrouter/checked",
            "u1",
            &id,
            chain(&ROUTE),
            &keys,
        ),
        ("key", "test-model", "u1", &id, chain(&ROUTE), &other_keys),
        ("route", "test-model", "u1", &id, chain(&ROUTE[..1]), &keys),
        (
            "account",
            "test-model",
            "u1",
            &id,
            vec![chain(&ROUTE)[0].clone(), other_account],
            &keys,
        ),
        (
            "altered",
            "test-model",
            "u1",
            &altered,
            chain(&ROUTE),
            &keys,
        ),
        (
            "native",
            "test-model",
            "u1",
            "msg_native",
            chain(&ROUTE),
            &keys,
        ),
        ("foreign", "test-model", "u1", "é", chain(&ROUTE), &keys),
    ] {
        let result = route(threaded(model, user, continuing(id)), &mut candidates, keys);
        assert!(
            matches!(result, Err(BitrouterError::ThreadNotFound)),
            "{case}"
        );
    }
    Ok(())
}

#[test]
fn a_candidate_that_keeps_no_threads_gets_the_plain_conversation() -> Result<()> {
    let create = || threaded("test-model", "u1", json!({"type": "create"}));
    let plain = chain(&ROUTE)[2].clone();
    let keys = random_keys()?;
    let turn = route(create(), &mut chain(&ROUTE), &keys)?;
    let mut body = json!({"thread": {"type": "create"}, "messages": ["all"]});
    assert_eq!(turn.prepare_body(&mut body, &plain), None);
    assert_eq!(body, json!({"messages": ["all"]}));
    assert!(turn.message_ids(&plain).is_none());

    // As the first candidate, it means the route keeps no threads.
    let result = route(create(), &mut vec![plain], &keys);
    assert!(matches!(
        result,
        Err(BitrouterError::UpstreamBadRequest { error })
            if error["details"]["error_code"] == "thread_unsupported_request"
    ));
    Ok(())
}

#[tokio::test]
async fn a_failed_continuation_asks_for_the_full_conversation_if_another_target_could_serve_it()
-> Result<()> {
    for (model, lost) in [("test-model", true), ("single-model", false)] {
        let keys = random_keys()?;
        let id = {
            let mut candidates = chain(&ROUTE);
            let create = threaded(model, "u1", json!({"type": "create"}));
            let turn = route(create, &mut candidates, &keys)?;
            turn.message_ids(&candidates[0])
                .ok_or_else(|| BitrouterError::internal("the target keeps no threads"))?
                .public("msg_native")?
        };
        let mut builder = PipelineBuilder::new();
        builder
            .routing_table(Arc::new(table()))
            .executor(Arc::new(MockExecutor::new(vec![MockResponse::Error(
                BitrouterError::UpstreamRateLimited {
                    retry_after: None,
                    detail: None,
                },
            )])))
            .message_threads(keys);
        let pipeline = Arc::new(builder.build()?);
        let result = pipeline
            .execute(threaded(model, "u1", continuing(&id)))
            .await;
        assert_eq!(
            matches!(result, Err(BitrouterError::ThreadNotFound)),
            lost,
            "{model}"
        );
        assert_eq!(
            matches!(result, Err(BitrouterError::UpstreamRateLimited { .. })),
            !lost,
            "{model}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_policy_cannot_choose_the_model_of_a_thread() -> Result<()> {
    let mut builder = PipelineBuilder::new();
    builder
        .routing_table(Arc::new(NamedRoutingTable))
        .executor(Arc::new(MockExecutor::new(Vec::new())))
        .message_threads(random_keys()?);
    let pipeline = Arc::new(builder.build()?);
    let request = threaded("bitrouter/adaptive", "u1", json!({"type": "create"}));
    let result = pipeline.execute(request).await;
    assert!(matches!(
        result,
        Err(BitrouterError::UpstreamBadRequest { error })
            if error["details"]["error_code"] == "thread_unsupported_request"
    ));
    Ok(())
}
