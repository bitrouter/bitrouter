//! PolicyHook enforcement + combination-semantics tests.

use std::sync::Arc;

use crate::gateway::caller::CallerContext;
use crate::gateway::extensions::plugin::PluginId;
use crate::gateway::pipeline::context::PipelineContext;
use crate::gateway::pipeline::hooks::{HookDecision, PreRequestHook};
use crate::gateway::pipeline::types::PipelineRequest;
use crate::metering::db::RequestMetric;
use crate::metering::pricing::{
    ChargeEvidence, ChargeStatus, EffectivePricingRates, PricingSource,
};
use crate::metering::store::MeteringStore;
use crate::policy::hook::PolicyHook;
use crate::policy::policy::Policy;
use crate::policy::store::PolicyStore;
use bitrouter_ai::types::{GenerationParams, Message, Prompt, Role, Tool};

#[tokio::test]
async fn router_authorization_checks_the_requested_selector() -> anyhow::Result<()> {
    let store = Arc::new(PolicyStore::from_policies([
        Policy {
            id: "router-access".into(),
            allowed_models: Some(vec!["bitrouter/coding".into()]),
            ..Default::default()
        },
        Policy {
            id: "physical-access".into(),
            allowed_models: Some(vec!["vendor:physical".into()]),
            ..Default::default()
        },
    ]));
    let hook = PolicyHook::new(store, None);
    let mut alias = ctx("bitrouter/coding", Some("router-access"));
    assert!(matches!(hook.check(&mut alias).await?, HookDecision::Allow));
    let mut physical_only = ctx("bitrouter/coding", Some("physical-access"));
    assert!(matches!(
        hook.check(&mut physical_only).await?,
        HookDecision::Deny(_)
    ));
    Ok(())
}

fn test_charge_evidence(charge_micro_usd: i64) -> ChargeEvidence {
    ChargeEvidence {
        exact_registry_charge: None,
        tariff_snapshot: None,
        status: ChargeStatus::Computed,
        charge_micro_usd: Some(charge_micro_usd),
        normalized_usage: Default::default(),
        effective_rates: EffectivePricingRates::default(),
        pricing_source: PricingSource::Configured,
        pricing_version: "sha256:test".to_string(),
        unknown_reason: None,
    }
}

fn ctx(model: &str, policy_id: Option<&str>) -> PipelineContext {
    let prompt = Prompt {
        model: model.to_string(),
        system: None,
        system_provider_metadata: Default::default(),
        messages: vec![Message::text(Role::User, "hi")],
        tools: Vec::new(),
        params: GenerationParams::default(),
        response_format: None,
        tool_choice: None,
        stream: false,
    };
    let req = PipelineRequest::new(model, CallerContext::new("k1", "u1"), prompt);
    let mut ctx = PipelineContext::new(req);
    // simulate what AuthHook writes into the context metadata
    if let Some(pid) = policy_id {
        ctx.set_metadata(
            &PluginId::new("bitrouter-auth"),
            serde_json::json!({ "api_key_id": "k1", "user_id": "u1", "policy_id": pid }),
        );
    }
    ctx
}

/// Build a context whose request declares the given tools.
fn ctx_with_tools(tools: &[&str], policy_id: Option<&str>) -> PipelineContext {
    let prompt = Prompt {
        model: "m".to_string(),
        system: None,
        system_provider_metadata: Default::default(),
        messages: vec![Message::text(Role::User, "hi")],
        tools: tools
            .iter()
            .map(|name| Tool::Function {
                name: name.to_string(),
                description: None,
                parameters: serde_json::json!({}),
                strict: None,
                provider_metadata: Default::default(),
            })
            .collect(),
        params: GenerationParams::default(),
        response_format: None,
        tool_choice: None,
        stream: false,
    };
    let req = PipelineRequest::new("m", CallerContext::new("k1", "u1"), prompt);
    let mut ctx = PipelineContext::new(req);
    if let Some(pid) = policy_id {
        ctx.set_metadata(
            &PluginId::new("bitrouter-auth"),
            serde_json::json!({ "api_key_id": "k1", "user_id": "u1", "policy_id": pid }),
        );
    }
    ctx
}

async fn fresh_metering() -> MeteringStore {
    let db = crate::db::connect("sqlite::memory:").await.unwrap();
    crate::db::run_migrations(&db).await.unwrap();
    MeteringStore::new(db)
}

#[tokio::test]
async fn no_policy_bound_permits_everything() {
    let store = Arc::new(PolicyStore::new());
    let hook = PolicyHook::new(store, None);
    let mut c = ctx("any-model", None);
    assert!(matches!(
        hook.check(&mut c).await.unwrap(),
        HookDecision::Allow
    ));
}

#[tokio::test]
async fn a_bound_policy_that_is_not_loaded_denies() -> anyhow::Result<()> {
    let other = Policy {
        id: "other".into(),
        ..Default::default()
    };
    for store in [
        PolicyStore::new(),
        PolicyStore::from_policies([other.clone()]),
    ] {
        let hook = PolicyHook::new(Arc::new(store), None);
        let mut bound = ctx("any-model", Some("missing"));
        let HookDecision::Deny(reason) = hook.check(&mut bound).await? else {
            anyhow::bail!("a missing access policy must deny");
        };
        let error: crate::gateway::error::BitrouterError = reason.into();
        anyhow::ensure!(error.status() == 403);
        anyhow::ensure!(matches!(
            hook.check_input_count(&bound).await?,
            HookDecision::Deny(_)
        ));
    }
    Ok(())
}

#[tokio::test]
async fn denied_model_is_forbidden() {
    let store = Arc::new(PolicyStore::from_policies([Policy {
        id: "p1".into(),
        denied_models: vec!["forbidden-model".into()],
        ..Default::default()
    }]));
    let hook = PolicyHook::new(store, None);

    let mut allowed = ctx("ok-model", Some("p1"));
    assert!(matches!(
        hook.check(&mut allowed).await.unwrap(),
        HookDecision::Allow
    ));

    let mut denied = ctx("forbidden-model", Some("p1"));
    match hook.check(&mut denied).await.unwrap() {
        HookDecision::Deny(reason) => {
            let err: crate::gateway::error::BitrouterError = reason.into();
            assert_eq!(err.status(), 403);
        }
        HookDecision::Allow => panic!("denied model must be forbidden"),
    }
}

#[tokio::test]
async fn model_lists_treat_a_registry_alias_as_the_same_model() -> anyhow::Result<()> {
    let store = Arc::new(PolicyStore::from_policies([
        Policy {
            id: "deny".into(),
            denied_models: vec!["org/a".into(), "lab/b".into(), "vendor:org/c".into()],
            ..Default::default()
        },
        Policy {
            id: "allow".into(),
            allowed_models: Some(vec!["org/a".into(), "lab/b".into(), "vendor:org/c".into()]),
            ..Default::default()
        },
    ]));
    let config = crate::config::Config {
        model_aliases: Arc::new(crate::config::aliases::ModelAliases::from_document(
            &registry_json::json!({"data":{"model_aliases":{
                "lab/a":"org/a","lab/b":"org/b","lab/c":"org/c"
            }}}),
        )),
        ..Default::default()
    };
    let hook = PolicyHook::new(store, None).with_routing(Arc::new(
        crate::config::routing_table::ConfigRoutingTable::from_config(config),
    ));
    for (model, listed) in [
        ("org/a", true),
        ("lab/a", true),
        ("org/b", true),
        ("lab/b", true),
        ("vendor:lab/c", true),
        ("other:lab/c", false),
        ("lab/c", false),
        ("vendor:lab/a", false),
    ] {
        let denied = hook.check(&mut ctx(model, Some("deny"))).await?;
        assert_eq!(matches!(denied, HookDecision::Deny(_)), listed, "{model}");
        let allowed = hook.check(&mut ctx(model, Some("allow"))).await?;
        assert_eq!(matches!(allowed, HookDecision::Allow), listed, "{model}");
    }
    Ok(())
}

#[tokio::test]
async fn a_denied_model_is_denied_under_every_name_that_reaches_it() -> anyhow::Result<()> {
    let config = crate::config::parse(
        r#"
inherit_defaults: false
providers:
  first:
    api_base: http://127.0.0.1:1
    api_key: fixture
    api_protocol: [{"*": chat_completions}]
    models:
      - { id: lab/strong, provider_model_id: strong-native }
      - { id: lab/weak }
  second:
    api_base: http://127.0.0.1:1
    api_key: fixture
    api_protocol: [{"*": chat_completions}]
    models: [{ id: lab/strong }, { id: lab/weak }]
  plan:
    api_base: http://127.0.0.1:1
    api_key: fixture
    class: first-party-subscription
    api_protocol: [{"*": chat_completions}]
    models: [{ id: lab/weak }]
models:
  fast:
    endpoints: [{ provider: first, service_id: lab/strong }]
routers:
  coding:
    selection: { kind: model, model: lab/strong }
"#,
    )?;
    let routing = Arc::new(crate::config::routing_table::ConfigRoutingTable::from_config(config));
    let store = Arc::new(PolicyStore::from_policies(
        [
            ("canonical", "lab/strong"),
            ("native", "first:strong-native"),
            ("escaped", "first:~native/strong-native"),
            ("plan", "plan:lab/weak"),
        ]
        .map(|(id, denied)| Policy {
            id: id.into(),
            denied_models: vec![denied.into()],
            ..Default::default()
        }),
    ));
    let hook = PolicyHook::new(store, None).with_routing(routing);
    for (policy, model, denied) in [
        ("canonical", "lab/strong", true),
        ("canonical", "first:lab/strong", true),
        ("canonical", "first:strong-native", true),
        ("canonical", "first:STRONG-native", true),
        ("canonical", "first:~native/strong-native", true),
        ("canonical", "second:Lab/Strong", true),
        ("canonical", "fast", true),
        ("canonical", "lab/weak", false),
        ("canonical", "first:lab/weak", false),
        // A router is authorized by its own name.
        ("canonical", "bitrouter/coding", false),
        // A denied provider also refuses names that may fall back to it.
        ("native", "first:lab/strong", true),
        ("native", "lab/strong", true),
        ("native", "fast", true),
        ("native", "second:lab/strong", false),
        ("escaped", "first:lab/strong", true),
        // Only an explicit selector reaches a subscription.
        ("plan", "plan:lab/weak", true),
        ("plan", "lab/weak", false),
    ] {
        let decision = hook.check(&mut ctx(model, Some(policy))).await?;
        assert_eq!(
            matches!(decision, HookDecision::Deny(_)),
            denied,
            "{policy} {model}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn allowlist_restricts_models() {
    let store = Arc::new(PolicyStore::from_policies([Policy {
        id: "p1".into(),
        allowed_models: Some(vec!["gpt-5".into()]),
        ..Default::default()
    }]));
    let hook = PolicyHook::new(store, None);

    let mut ok = ctx("gpt-5", Some("p1"));
    assert!(matches!(
        hook.check(&mut ok).await.unwrap(),
        HookDecision::Allow
    ));
    let mut nope = ctx("claude", Some("p1"));
    assert!(matches!(
        hook.check(&mut nope).await.unwrap(),
        HookDecision::Deny(_)
    ));
}

#[tokio::test]
async fn expired_policy_is_forbidden() {
    let store = Arc::new(PolicyStore::from_policies([Policy {
        id: "p1".into(),
        expires_at: Some(chrono::Utc::now() - chrono::Duration::hours(1)),
        ..Default::default()
    }]));
    let hook = PolicyHook::new(store, None);
    let mut c = ctx("gpt-5", Some("p1"));
    assert!(matches!(
        hook.check(&mut c).await.unwrap(),
        HookDecision::Deny(_)
    ));
}

#[tokio::test]
async fn store_loads_from_yaml_dir() {
    let dir = std::env::temp_dir().join(format!("brpolicy-{}", uuid_like()));
    tokio::fs::create_dir_all(&dir).await.unwrap();
    tokio::fs::write(
        dir.join("team.yaml"),
        "id: team\nallowed_models: [gpt-5, claude]\nmax_spend_micro_usd: 5000\n",
    )
    .await
    .unwrap();
    let store = PolicyStore::load_dir(&dir).await.unwrap();
    let policy = store.effective_for(&["team"]).unwrap();
    assert_eq!(policy.max_spend_micro_usd, Some(5000));
    assert!(policy.check_model("gpt-5", &Default::default()).is_ok());
    assert!(policy.check_model("claude", &Default::default()).is_ok());
    assert!(policy.check_model("other", &Default::default()).is_err());
    let _ = tokio::fs::remove_dir_all(&dir).await;
}

#[tokio::test]
async fn reload_re_reads_the_policy_dir() -> anyhow::Result<()> {
    let dir = std::env::temp_dir().join(format!("brpolicy-reload-{}", uuid_like()));
    tokio::fs::create_dir_all(&dir).await.unwrap();
    tokio::fs::write(
        dir.join("a.yaml"),
        "id: team-a\nmax_spend_micro_usd: 5000\n",
    )
    .await
    .unwrap();
    let store = PolicyStore::load_dir(&dir).await.unwrap();
    let spend = |id: &str| store.effective_for(&[id]).map(|p| p.max_spend_micro_usd);
    assert_eq!(spend("team-a"), Some(Some(5000)));

    // Add a second policy file and drop the first.
    tokio::fs::remove_file(dir.join("a.yaml")).await.unwrap();
    tokio::fs::write(
        dir.join("b.yaml"),
        "id: team-b\nmax_spend_micro_usd: 9000\n",
    )
    .await
    .unwrap();

    let prepared = store
        .prepare_reload()
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing configured policy source"))?;
    store.commit_prepared(prepared)?;
    assert_eq!(spend("team-a"), None);
    assert_eq!(spend("team-b"), Some(Some(9000)));
    let _ = tokio::fs::remove_dir_all(&dir).await;
    Ok(())
}

fn uuid_like() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos() as u64
}

#[tokio::test]
async fn tool_rules_gate_requested_tools() {
    let store = Arc::new(PolicyStore::from_policies([Policy {
        id: "p1".into(),
        allowed_tools: Some(vec!["search".into()]),
        ..Default::default()
    }]));
    let hook = PolicyHook::new(store, None);

    // a request using only the allowed tool passes
    let mut ok = ctx_with_tools(&["search"], Some("p1"));
    assert!(matches!(
        hook.check(&mut ok).await.unwrap(),
        HookDecision::Allow
    ));

    // a request using a tool not in the allowlist is forbidden
    let mut nope = ctx_with_tools(&["search", "filesystem"], Some("p1"));
    match hook.check(&mut nope).await.unwrap() {
        HookDecision::Deny(reason) => {
            let err: crate::gateway::error::BitrouterError = reason.into();
            assert_eq!(err.status(), 403);
        }
        HookDecision::Allow => panic!("disallowed tool must be forbidden"),
    }
}

#[tokio::test]
async fn spend_cap_is_enforced_via_metering_store() {
    let store = Arc::new(PolicyStore::from_policies([Policy {
        id: "p1".into(),
        max_spend_micro_usd: Some(100),
        ..Default::default()
    }]));
    let metering = fresh_metering().await;

    // Seed an existing 60µ$ row for the caller — under the cap.
    metering
        .record_request(RequestMetric {
            request_id: "r1".into(),
            user_id: "u1".into(),
            api_key_id: "k1".into(),
            launch_id: None,
            session_identity: None,
            router_id: None,
            binding_digest: None,
            original_selector: None,
            model_id: "gpt-5".into(),
            provider_id: "openai".into(),
            prompt_tokens: 10,
            completion_tokens: 5,
            reasoning_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            uncached_input_tokens: 10,
            output_tokens: 5,
            usage_origin: Default::default(),
            raw_usage: None,
            charge_status: ChargeStatus::Computed,
            charge_evidence: test_charge_evidence(60),
            reconciliation_status: Default::default(),
            estimated_charge_micro_usd: 60,
            latency_ms: 100,
            generation_time_ms: 80,
            streamed: false,
            error: None,
        })
        .await
        .unwrap();
    let hook = PolicyHook::new(store.clone(), Some(metering.clone()));
    let mut c = ctx("gpt-5", Some("p1"));
    assert!(
        matches!(hook.check(&mut c).await.unwrap(), HookDecision::Allow),
        "60µ$ < 100µ$ cap → allow"
    );

    // Push the rolling spend over the cap.
    metering
        .record_request(RequestMetric {
            request_id: "r2".into(),
            user_id: "u1".into(),
            api_key_id: "k1".into(),
            launch_id: None,
            session_identity: None,
            router_id: None,
            binding_digest: None,
            original_selector: None,
            model_id: "gpt-5".into(),
            provider_id: "openai".into(),
            prompt_tokens: 10,
            completion_tokens: 5,
            reasoning_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            uncached_input_tokens: 10,
            output_tokens: 5,
            usage_origin: Default::default(),
            raw_usage: None,
            charge_status: ChargeStatus::Computed,
            charge_evidence: test_charge_evidence(50),
            reconciliation_status: Default::default(),
            estimated_charge_micro_usd: 50,
            latency_ms: 100,
            generation_time_ms: 80,
            streamed: false,
            error: None,
        })
        .await
        .unwrap();
    let mut c2 = ctx("gpt-5", Some("p1"));
    match hook.check(&mut c2).await.unwrap() {
        HookDecision::Deny(reason) => {
            let err: crate::gateway::error::BitrouterError = reason.into();
            assert_eq!(err.status(), 403);
        }
        HookDecision::Allow => panic!("110µ$ > 100µ$ cap should deny"),
    }
}

#[tokio::test]
async fn spend_cap_fails_closed_when_prior_charge_is_unknown() {
    let store = Arc::new(PolicyStore::from_policies([Policy {
        id: "p1".into(),
        max_spend_micro_usd: Some(100),
        ..Default::default()
    }]));
    let metering = fresh_metering().await;
    metering
        .record_request(RequestMetric {
            request_id: "unknown-charge".into(),
            user_id: "u1".into(),
            api_key_id: "k1".into(),
            launch_id: None,
            session_identity: None,
            router_id: None,
            binding_digest: None,
            original_selector: None,
            model_id: "unpriced-model".into(),
            provider_id: "unknown-provider".into(),
            prompt_tokens: 10,
            completion_tokens: 5,
            reasoning_tokens: 0,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            uncached_input_tokens: 10,
            output_tokens: 5,
            usage_origin: Default::default(),
            raw_usage: None,
            charge_status: ChargeStatus::Unknown,
            charge_evidence: ChargeEvidence {
                exact_registry_charge: None,
                tariff_snapshot: None,
                status: ChargeStatus::Unknown,
                charge_micro_usd: None,
                normalized_usage: Default::default(),
                effective_rates: EffectivePricingRates::default(),
                pricing_source: PricingSource::Unknown,
                pricing_version: "sha256:unavailable".to_string(),
                unknown_reason: Some("pricing_not_found".to_string()),
            },
            reconciliation_status: Default::default(),
            estimated_charge_micro_usd: 0,
            latency_ms: 100,
            generation_time_ms: 80,
            streamed: false,
            error: None,
        })
        .await
        .unwrap();
    let hook = PolicyHook::new(store, Some(metering));
    let mut request = ctx("unpriced-model", Some("p1"));

    match hook.check(&mut request).await.unwrap() {
        HookDecision::Deny(reason) => {
            let error: crate::gateway::error::BitrouterError = reason.into();
            assert_eq!(error.status(), 403);
        }
        HookDecision::Allow => panic!("unknown historical spend must fail a hard ceiling closed"),
    }
}

#[tokio::test]
async fn rate_limit_is_enforced_via_metering_store() {
    let store = Arc::new(PolicyStore::from_policies([Policy {
        id: "p1".into(),
        max_requests_per_minute: Some(2),
        ..Default::default()
    }]));
    let metering = fresh_metering().await;

    // Two requests recorded in the trailing minute (this minute) → at limit.
    for i in 0..2 {
        metering
            .record_request(RequestMetric {
                request_id: format!("r{i}"),
                user_id: "u1".into(),
                api_key_id: "k1".into(),
                launch_id: None,
                session_identity: None,
                router_id: None,
                binding_digest: None,
                original_selector: None,
                model_id: "gpt-5".into(),
                provider_id: "openai".into(),
                prompt_tokens: 1,
                completion_tokens: 1,
                reasoning_tokens: 0,
                cache_read_tokens: 0,
                cache_write_tokens: 0,
                uncached_input_tokens: 1,
                output_tokens: 1,
                usage_origin: Default::default(),
                raw_usage: None,
                charge_status: ChargeStatus::Computed,
                charge_evidence: test_charge_evidence(0),
                reconciliation_status: Default::default(),
                estimated_charge_micro_usd: 0,
                latency_ms: 0,
                generation_time_ms: 0,
                streamed: false,
                error: None,
            })
            .await
            .unwrap();
    }
    let hook = PolicyHook::new(store, Some(metering));
    let mut c = ctx("gpt-5", Some("p1"));
    match hook.check(&mut c).await.unwrap() {
        HookDecision::Deny(reason) => {
            let err: crate::gateway::error::BitrouterError = reason.into();
            assert_eq!(err.status(), 429);
        }
        HookDecision::Allow => panic!("at-limit request must be rate-limited"),
    }
}

#[tokio::test]
async fn revalidation_preserves_selector_binding_and_reads_live_policy() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let file = directory.path().join("policy.yaml");
    tokio::fs::write(
        &file,
        "id: router-access\nallowed_models: [bitrouter/coding]\n",
    )
    .await?;
    let store = Arc::new(PolicyStore::load_dir(directory.path()).await?);
    let hook = PolicyHook::new(store.clone(), None);
    let mut context = ctx("bitrouter/coding", Some("router-access"));
    assert!(matches!(
        hook.check(&mut context).await?,
        HookDecision::Allow
    ));
    context.set_model("vendor:physical");
    assert!(matches!(
        hook.revalidate_context(&context).await?,
        HookDecision::Allow
    ));
    context.set_metadata(
        &PluginId::new("bitrouter-auth"),
        serde_json::json!({"policy_id":"other"}),
    );
    assert!(hook.revalidate_context(&context).await.is_err());
    context.set_metadata(
        &PluginId::new("bitrouter-auth"),
        serde_json::json!({"policy_id":"router-access"}),
    );
    tokio::fs::write(
        &file,
        "id: router-access\ndenied_models: [bitrouter/coding]\n",
    )
    .await?;
    let prepared = store
        .prepare_reload()
        .await?
        .ok_or_else(|| anyhow::anyhow!("missing configured policy source"))?;
    store.commit_prepared(prepared)?;
    assert!(matches!(
        hook.revalidate_context(&context).await?,
        HookDecision::Deny(_)
    ));
    Ok(())
}
