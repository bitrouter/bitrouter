//! Merge public registry data into a parsed [`Config`].
//!
//! [`apply_registry`] is the bridge from "what the registry says exists" to
//! "what this bitrouter instance will route to". Its job is the subsystem's
//! whole purpose: make a canonical model id routable to a provider that serves
//! it. The rules (from the feature's principles):
//!
//! 1. Route a *canonical* model id to a provider that provides it.
//! 2. Merge every **public** registry provider — never `private` ones. Public
//!    `local_oauth` / `local_pkce` providers ARE merged (the OSS authenticates
//!    them with a local login); only the activation credential differs.
//! 3. The auto-cascade orders providers by class.
//!
//! Registry defaults fill missing transport, protocol and credential fields.
//! Fields explicitly configured by the operator take precedence.

use crate::config::pattern::{Pattern, PatternMap};
use crate::config::{
    Config, PricingConfig, PricingTierConfig, ProviderClass, ProviderConfig, ProviderModel,
    RateLimit, env_lookup, substitute_with,
};
use bitrouter_ai::types::ProtocolList;

use crate::gateway::catalog::RegistryData;
use crate::gateway::catalog::types::{
    Billing, RegistryKind, RegistryPricing, RegistryProvider, RegistryRateLimits,
};

/// Merge `data` into `config`. No-op when `inherit_defaults` or
/// `registry.enabled` is false. Rebuild registry-owned inventories on each
/// application while preserving complete explicit local inventories.
pub fn apply_registry(config: &mut Config, data: &RegistryData) {
    if !config.inherit_defaults || !config.registry.enabled {
        return;
    }
    if let Some(document) = &data.document {
        apply_v1(config, data, document);
        return;
    }
    for provider in &data.providers {
        // Principle #2: merge every public, active registry provider.
        if !provider.is_active() || !provider.is_public() {
            continue;
        }
        merge_provider(config, provider);
    }
    // The model view owns canonical capacities. Fill only absent values on
    // known provider mappings; explicit per-provider limits remain authoritative.
    for (provider_id, provider) in &mut config.providers {
        for model in &mut provider.models {
            let canonical_id =
                data.providers
                    .iter()
                    .find(|entry| entry.name == *provider_id)
                    .and_then(|entry| {
                        entry.models.iter().find(|entry| {
                            entry.id == model.id || entry.provider_model_id == model.id
                        })
                    })
                    .map_or(model.id.as_str(), |entry| entry.id.as_str());
            if let Some(metadata) = data.canonical.iter().find(|entry| entry.id == canonical_id) {
                let limits = &mut model.token_limits;
                limits.max_input_tokens = limits.max_input_tokens.or(metadata.max_input_tokens);
                limits.max_output_tokens = limits.max_output_tokens.or(metadata.max_output_tokens);
                limits.context_window = limits.context_window.or(metadata.context_window);
            }
        }
    }
}

fn withhold_registry_inventory(provider: &mut ProviderConfig) {
    provider.models.clear();
    provider.registry = Some(registry_json::json!({"status":"unavailable","models":[]}));
}

/// Capture explicit inventories before built-ins or discovery enrich local stubs.
pub(crate) fn explicit_inventory_ids(config: &Config) -> std::collections::BTreeSet<String> {
    config
        .providers
        .iter()
        .filter(|(_, provider)| !provider.models.is_empty() && provider.registry.is_none())
        .map(|(id, _)| id.clone())
        .collect()
}

/// Keep established same-source authority after enrichment, before discovery.
/// Complete local inventories and newly selected sources retain startup semantics.
pub(crate) fn retain_registry_authority(
    config: &mut Config,
    previous: &Config,
    explicit_inventories: &std::collections::BTreeSet<String>,
) {
    if !config.inherit_defaults
        || !config.registry.enabled
        || !previous.inherit_defaults
        || !previous.registry.enabled
        || config.registry.source() != previous.registry.source()
    {
        return;
    }
    for (id, prior) in &previous.providers {
        if prior.registry.is_some()
            && !explicit_inventories.contains(id)
            && let Some(local) = config.providers.get_mut(id)
            && local.registry.is_none()
        {
            withhold_registry_inventory(local);
        }
    }
}

fn apply_v1(config: &mut Config, data: &RegistryData, document: &registry_json::Value) {
    use bitrouter_registry::document::ReaderPolicy;
    config.registry_models = document["data"]["models"].as_array().cloned();
    config.model_aliases = std::sync::Arc::new(
        crate::config::aliases::ModelAliases::from_document(document),
    );
    for raw in document["data"]["providers"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let Some(id) = raw["name"].as_str() else {
            continue;
        };
        if config
            .providers
            .get(id)
            .is_some_and(|provider| provider.api_base.executions().is_some())
        {
            continue;
        }
        // Rejected records still own matching stubs; they cannot become generic
        // direct routes merely because their execution contract is unavailable.
        if let Some(local) = config.providers.get_mut(id)
            && (local.registry.is_some() || local.models.is_empty())
        {
            withhold_registry_inventory(local);
        }
        let Some(provider) = data.providers.iter().find(|p| p.name == id) else {
            continue;
        };
        if !provider.is_active()
            || (!provider.is_public() && !config.providers.contains_key(id))
            || !ReaderPolicy::default().supports(raw)
        {
            continue;
        }
        let env = raw["auth"]["env"].as_str();
        let key = env.and_then(env_lookup).filter(|s| !s.is_empty());
        let handler = matches!(raw["auth"]["kind"].as_str(), Some("oauth" | "native"));
        if matches!(raw["access"].as_str(), Some("local_oauth" | "local_pkce"))
            && (raw["auth"]["kind"] != "oauth"
                || !crate::gateway::catalog::bundled::supported_auth(id, &raw["auth"]))
        {
            continue;
        }
        let handler_supported =
            !handler || crate::gateway::catalog::bundled::supported_auth(id, &raw["auth"]);
        if !handler_supported {
            tracing::warn!(
                provider = id,
                "registry auth handler contract unsupported; upgrade BitRouter"
            );
            continue;
        }
        if !config.providers.contains_key(id)
            && (handler || (raw["auth"]["kind"] != "none" && key.is_none()))
        {
            continue;
        }
        let entry = config.providers.entry(id.into()).or_default();
        let local_inventory = !entry.models.is_empty() && entry.registry.is_none();
        let manual_subscription_opt_in = local_inventory
            && (!entry.api_key.is_empty() || !entry.accounts.is_empty())
            && raw["billing"] == "subscription";
        if entry.api_base.is_empty() {
            entry.api_base = raw["api_base"].as_str().unwrap_or_default().into();
        }
        if entry.api_key.is_empty() {
            entry.api_key = key.unwrap_or_default();
        }
        if !local_inventory {
            entry.models = build_models(provider);
        }
        if entry.class.is_none() && !manual_subscription_opt_in {
            entry.class = match (raw["kind"].as_str(), raw["billing"].as_str()) {
                (Some("first_party"), Some("subscription")) => {
                    Some(ProviderClass::FirstPartySubscription)
                }
                (Some("aggregator"), Some("subscription")) => {
                    Some(ProviderClass::GatewaySubscription)
                }
                (Some("first_party"), Some("usage")) => Some(ProviderClass::FirstPartyApi),
                (Some("aggregator"), Some("usage")) => Some(ProviderClass::ThirdPartyApi),
                _ => None,
            };
        }
        if !matches!(
            raw["auth"]["kind"].as_str(),
            Some("none" | "oauth" | "native")
        ) && entry.api_key.is_empty()
            && entry.accounts.is_empty()
        {
            entry.active = false;
        }
        // A locally declared models list is an explicit complete routing
        // inventory. Registry refresh cannot replace its constraints or prices.
        entry.registry = (!local_inventory).then(|| raw.clone());
        // Declared inference credential env names are used verbatim. There is
        // no provider-name convention, feed-secret fallback, or protocol guess.
    }
}

#[cfg(test)]
mod v1_tests {
    use super::*;
    use crate::config::routing_table::resolve_route_chain;
    use crate::gateway::pipeline::routing::RoutingPrefs;
    use registry_json as serde_json;
    use serde_json::{Value, json};

    fn local_stub() -> anyhow::Result<Config> {
        Ok(serde_json::from_value(json!({"providers":{"fixture":{
            "api_base":"https://local.example/v1","api_key":"fixture-key"
        }}}))?)
    }

    #[test]
    fn registry_empty_stubs_preserve_rejected_contracts_and_manual_inventories()
    -> anyhow::Result<()> {
        let active = crate::gateway::catalog::tests::document("native");
        for change in ["status", "auth", "features", "access", "handler"] {
            let mut raw = active.clone();
            let provider = &mut raw["data"]["providers"][0];
            match change {
                "status" => provider["status"] = json!("suspended"),
                "auth" => provider["auth"] = json!({"kind":"future-auth"}),
                "features" => provider["requires"] = json!(["future.feature"]),
                "access" => provider["access"] = json!("local_oauth"),
                _ => {
                    provider["auth"] =
                        json!({"kind":"oauth","handler":"future-handler","params":{}})
                }
            }
            let rejected = data(&raw)?;
            let mut config = local_stub()?;
            apply_registry(&mut config, &rejected);
            assert!(config.providers["fixture"].registry.is_some(), "{change}");
            for selector in [
                "fixture:native".to_owned(),
                bitrouter_registry::selector::encode("fixture", "native")?,
            ] {
                assert!(
                    resolve_route_chain(&config, &selector, &RoutingPrefs::default())?.is_empty(),
                    "{change}"
                );
            }
            apply_registry(&mut config, &data(&active)?);
            assert_eq!(
                resolve_route_chain(&config, "fixture:native", &RoutingPrefs::default())?.len(),
                1
            );
            let mut manual = local_stub()?;
            manual
                .providers
                .get_mut("fixture")
                .ok_or_else(|| anyhow::anyhow!("missing stub"))?
                .models = serde_json::from_value(json!([{"id":"manual"}]))?;
            apply_registry(&mut manual, &rejected);
            assert!(manual.providers["fixture"].registry.is_none());
            assert_eq!(
                resolve_route_chain(&manual, "fixture:manual", &RoutingPrefs::default())?.len(),
                1
            );
        }
        let mut disabled = local_stub()?;
        disabled
            .providers
            .get_mut("fixture")
            .ok_or_else(|| anyhow::anyhow!("missing stub"))?
            .active = false;
        apply_registry(&mut disabled, &data(&active)?);
        assert!(!disabled.providers["fixture"].active);
        Ok(())
    }

    #[test]
    fn registry_application_preserves_ownership_and_updates_projection() -> anyhow::Result<()> {
        let mut raw = crate::gateway::catalog::tests::document("native");
        let mut config = local_stub()?;
        apply_registry(&mut config, &data(&raw)?);
        apply_registry(&mut config, &data(&raw)?);
        let target = resolve_route_chain(&config, "fixture:native", &RoutingPrefs::default())?;
        assert!(
            target
                .first()
                .is_some_and(|target| target.registry.is_some())
        );
        let mut added = raw["data"]["providers"][0]["models"][0].clone();
        added["provider_model_id"] = json!("next-native");
        added["canonical_id"] = json!("org/next");
        raw["data"]["providers"][0]["models"]
            .as_array_mut()
            .ok_or_else(|| anyhow::anyhow!("missing offers"))?
            .push(added);
        apply_registry(&mut config, &data(&raw)?);
        assert_eq!(
            resolve_route_chain(&config, "org/next", &RoutingPrefs::default())?.len(),
            1
        );
        Ok(())
    }

    #[test]
    fn registry_authority_distinguishes_explicit_and_enriched_inventories() -> anyhow::Result<()> {
        let mut previous = local_stub()?;
        apply_registry(
            &mut previous,
            &data(&crate::gateway::catalog::tests::document("native"))?,
        );
        let mut fresh = local_stub()?;
        let explicit = explicit_inventory_ids(&fresh);
        fresh
            .providers
            .get_mut("fixture")
            .ok_or_else(|| anyhow::anyhow!("missing stub"))?
            .models = serde_json::from_value(json!([{"id":"enriched-native"}]))?;
        let mut manual = fresh.clone();
        let manual_ids = explicit_inventory_ids(&manual);
        retain_registry_authority(&mut fresh, &previous, &explicit);
        assert!(
            resolve_route_chain(&fresh, "fixture:enriched-native", &RoutingPrefs::default())?
                .is_empty()
        );
        retain_registry_authority(&mut manual, &previous, &manual_ids);
        assert_eq!(
            resolve_route_chain(&manual, "fixture:enriched-native", &RoutingPrefs::default())?
                .len(),
            1
        );
        apply_registry(
            &mut fresh,
            &data(&crate::gateway::catalog::tests::document("native"))?,
        );
        retain_registry_authority(&mut fresh, &previous, &explicit);
        assert_eq!(
            resolve_route_chain(&fresh, "fixture:native", &RoutingPrefs::default())?.len(),
            1
        );
        Ok(())
    }

    #[tokio::test]
    async fn registry_fences_skip_manual_discovery() -> anyhow::Result<()> {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"data":[{"id":"unverified"}]})),
            )
            .mount(&server)
            .await;
        let mut config = local_stub()?;
        let stub = config
            .providers
            .get_mut("fixture")
            .ok_or_else(|| anyhow::anyhow!("missing stub"))?;
        stub.api_base = server.uri().into();
        stub.auto_discover = true;
        let mut raw = crate::gateway::catalog::tests::document("native");
        raw["data"]["providers"][0]["status"] = json!("suspended");
        apply_registry(&mut config, &data(&raw)?);
        crate::config::discover_models(&mut config).await;
        assert!(
            server
                .received_requests()
                .await
                .ok_or_else(|| anyhow::anyhow!("missing requests"))?
                .is_empty()
        );
        Ok(())
    }

    fn data(raw: &Value) -> anyhow::Result<RegistryData> {
        crate::gateway::catalog::decode::from_slice(&serde_json::to_vec(raw)?)
    }
    /// A registry whose `org/model` is also called `lab/model`.
    fn aliased() -> anyhow::Result<RegistryData> {
        let mut raw = crate::gateway::catalog::tests::document("native");
        raw["data"]["model_aliases"] = json!({"lab/model":"org/model"});
        data(&raw)
    }

    #[test]
    fn a_registry_alias_routes_like_the_canonical_name() -> anyhow::Result<()> {
        let mut config: Config = serde_json::from_value(json!({
            "providers":{"fixture":{}},
            "models":{"team/model":{"endpoints":[{"provider":"fixture","service_id":"lab/model"}]}}
        }))?;
        assert!(resolve_route_chain(&config, "lab/model", &RoutingPrefs::default()).is_err());
        apply_registry(&mut config, &aliased()?);
        for selector in ["lab/model", "fixture:lab/model", "team/model"] {
            let chain = resolve_route_chain(&config, selector, &RoutingPrefs::default())?;
            assert_eq!(chain.len(), 1, "{selector}");
            assert_eq!(chain[0].service_id, "native", "{selector}");
            assert_eq!(
                chain[0]
                    .registry
                    .as_ref()
                    .and_then(|r| r.canonical_id.as_deref()),
                Some("org/model"),
                "{selector}"
            );
        }
        // Listings keep one entry for the model.
        config.models.clear();
        let listed = crate::config::routing_table::list_models_for(&config);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "org/model");
        // A refresh without the alias withdraws it.
        apply_registry(
            &mut config,
            &data(&crate::gateway::catalog::tests::document("native"))?,
        );
        assert!(resolve_route_chain(&config, "lab/model", &RoutingPrefs::default()).is_err());
        Ok(())
    }

    #[test]
    fn names_configured_exactly_win_over_an_alias() -> anyhow::Result<()> {
        let route = |config: &Config, selector: &str| -> anyhow::Result<Vec<String>> {
            Ok(
                resolve_route_chain(config, selector, &RoutingPrefs::default())?
                    .into_iter()
                    .map(|target| format!("{}:{}", target.provider_name, target.service_id))
                    .collect(),
            )
        };
        let local = json!({"api_base":"https://local.example/v1","models":[{"id":"lab/model"}]});
        let mut config: Config =
            serde_json::from_value(json!({"providers":{"fixture":{},"local":local}}))?;
        apply_registry(&mut config, &aliased()?);
        assert_eq!(route(&config, "lab/model")?, ["local:lab/model"]);
        assert_eq!(route(&config, "org/model")?, ["fixture:native"]);
        // A virtual model for the alias, and then only for the canonical name.
        for (name, expected) in [("lab/model", "local:a"), ("org/model", "local:b")] {
            let mut config: Config = serde_json::from_value(json!({
                "providers":{"fixture":{},"local":{"api_base":"https://local.example/v1","models":[{"id":"a"},{"id":"b"}]}},
                "models":{"org/model":{"endpoints":[{"provider":"local","service_id":"b"}]}}
            }))?;
            if name == "lab/model" {
                config.models.insert(
                    name.into(),
                    serde_json::from_value(
                        json!({"endpoints":[{"provider":"local","service_id":"a"}]}),
                    )?,
                );
            }
            apply_registry(&mut config, &aliased()?);
            assert_eq!(route(&config, "lab/model")?, [expected]);
        }
        // A local inventory still passes undeclared names upstream unchanged.
        let mut manual: Config = serde_json::from_value(json!({"providers":{"local":{
            "api_base":"https://local.example/v1","models":[{"id":"org/model","provider_model_id":"mine"}]
        }}}))?;
        apply_registry(&mut manual, &aliased()?);
        assert_eq!(route(&manual, "local:lab/model")?, ["local:lab/model"]);
        assert_eq!(
            route(&manual, "lab/model")?,
            ["fixture:native", "local:mine"]
        );
        Ok(())
    }

    #[test]
    fn explicit_local_inventory_is_complete_and_preserves_constraints() -> anyhow::Result<()> {
        let raw = crate::gateway::catalog::tests::document("native");
        let mut config: Config = serde_json::from_value(
            json!({"providers":{"fixture":{"api_base":"https://local.example/v1","models":[{"id":"org/model","provider_model_id":"local-native","capabilities":["image_input"],"token_limits":{"max_output_tokens":7}},{"id":"local-only"}]}}}),
        )?;
        apply_registry(&mut config, &data(&raw)?);
        let target = resolve_route_chain(&config, "org/model", &RoutingPrefs::default())?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("no local route"))?;
        assert_eq!(target.service_id, "local-native");
        assert_eq!(
            target.model_constraints.token_limits.max_output_tokens,
            Some(7)
        );
        assert!(target.registry.is_none());
        assert_eq!(
            resolve_route_chain(&config, "local-only", &RoutingPrefs::default())?.len(),
            1
        );
        Ok(())
    }
    #[test]
    fn subscription_pin_does_not_depend_on_classification_and_local_consent_is_required()
    -> anyhow::Result<()> {
        let mut raw = crate::gateway::catalog::tests::document("native");
        raw["data"]["providers"][0]["kind"] = json!("future-classification");
        raw["data"]["providers"][0]["billing"] = json!("subscription");
        let mut config = Config::default();
        apply_registry(&mut config, &data(&raw)?);
        assert!(matches!(
            resolve_route_chain(&config, "org/model", &RoutingPrefs::default()),
            Err(crate::gateway::error::BitrouterError::NotFound(_))
        ));
        assert_eq!(
            resolve_route_chain(&config, "fixture:org/model", &RoutingPrefs::default())?.len(),
            1
        );
        raw["data"]["providers"][0]["access"] = json!("local_oauth");
        let mut unsupported = Config::default();
        apply_registry(&mut unsupported, &data(&raw)?);
        assert!(!unsupported.providers.contains_key("fixture"));
        raw["data"]["providers"][0]["access"] = json!("private");
        let mut private = Config::default();
        apply_registry(&mut private, &data(&raw)?);
        assert!(!private.providers.contains_key("fixture"));
        private
            .providers
            .insert("fixture".into(), ProviderConfig::default());
        apply_registry(&mut private, &data(&raw)?);
        assert_eq!(
            resolve_route_chain(&private, "fixture:org/model", &RoutingPrefs::default())?.len(),
            1
        );
        Ok(())
    }
}

/// Resolve `${VAR}` / `${VAR:-default}` references in a registry `api_base`
/// against the environment (via [`env_lookup`], so the env overrides a
/// `bitrouter reload` installs on the daemon apply). Returns `None` when a referenced variable is unset and
/// carries no default — the provider then can't form a valid base URL. Used
/// for the parameterised big-cloud bases (Bedrock `${AWS_REGION}`, Azure
/// `${AZURE_OPENAI_RESOURCE}`); a fixed base has no `${...}` and passes through
/// unchanged.
fn resolve_api_base(raw: &str) -> Option<String> {
    substitute_with(raw, env_lookup).ok()
}

/// Merge one public (non-private) registry provider into the config. Fully
/// configures its transport, protocol map and credential from registry data.
fn merge_provider(config: &mut Config, provider: &RegistryProvider) {
    let id = provider.name.as_str();
    let class = classify(provider);
    let protocol_map = provider_protocol_map(provider);

    if let Some(existing) = config.providers.get_mut(id) {
        if existing.api_base.executions().is_some() {
            return;
        }
        // Already in the config (user-written, zero-config, or a prior pass):
        // only fill what is unset; never overwrite a user's field.
        //
        // A subscription class also gates Strategy-3 auto-cascade entry in the
        // routing table (a plain canonical request never silently bills a
        // personal subscription). Implanting it into a provider the operator
        // *fully hand-declared* (its own models AND its own credential) silently
        // demotes it from routable to explicit-route-only, so the daemon 404s a
        // canonical id that the local `bitrouter models` resolver — which does
        // not run this merge — reports as routable. A full manual declaration is
        // the operator's opt-in, so leave its class unset: it ranks last and
        // joins the cascade like any user-declared provider. Stub declarations
        // (empty models — e.g. the auto-enabled `claude-code` entry) still get
        // classified, preserving the never-silently-bill guarantee. `models` is
        // still the operator's here — it is filled from the registry just below.
        let subscription = matches!(
            class,
            ProviderClass::FirstPartySubscription | ProviderClass::GatewaySubscription
        );
        let hand_declared = !existing.models.is_empty()
            && (!existing.api_key.is_empty() || !existing.accounts.is_empty());
        if existing.class.is_none() && !(subscription && hand_declared) {
            existing.class = Some(class);
        }
        if existing.models.is_empty() {
            existing.models = build_models(provider);
        }
        if existing.api_base.is_empty()
            && let Some(api_base) = &provider.api_base
        {
            match resolve_api_base(api_base) {
                Some(base) => existing.api_base.set_url(base),
                // A parameterised `api_base` (e.g. `${AZURE_OPENAI_RESOURCE}`)
                // whose variable is unset and has no default can't form a real
                // URL — drop the provider from routing rather than dial a
                // literal `${VAR}` host.
                None => existing.active = false,
            }
        }
        // Provider-level protocol globs (the gateways) — used by discovered
        // models, which carry no per-model protocol. Providers with explicit model entries have no
        // provider-level globs (resolved per-model), so this is skipped for them.
        if existing.api_protocol.is_empty()
            && let Some(map) = &protocol_map
        {
            existing.api_protocol = map.clone();
        }
        if existing.protocol_endpoints.is_empty() {
            existing.protocol_endpoints = protocol_endpoints(provider);
        }
        // Credential: an env-keyed provider resolves its key from the env var,
        // and drops out of routing if the key is absent (so it doesn't emit
        // broken upstream requests). OAuth / native providers authenticate via a
        // local login + a request-time `AuthApplier` (no env var), so they are
        // exempt — a listed-but-not-logged-in entry stays active and surfaces
        // its own error.
        if existing.accounts.is_empty()
            && existing.api_key.is_empty()
            && let Some(var) = provider.env_credential_var()
        {
            match env_lookup(&var).filter(|v| !v.is_empty()) {
                Some(key) => existing.api_key = key,
                None => existing.active = false,
            }
        }
        return;
    }

    // Not in the config. OAuth / native providers are never auto-added (they
    // need a local `bitrouter providers login`); an env-keyed provider is
    // auto-added only when its credential is present.
    let Some(var) = provider.env_credential_var() else {
        return;
    };
    let Some(api_key) = env_lookup(&var).filter(|v| !v.is_empty()) else {
        return;
    };
    // Resolve `${VAR}` in the base URL; a parameterised base whose variable is
    // unset (and undefaulted) means we can't route to this provider yet.
    let Some(api_base) = provider.api_base.as_deref().and_then(resolve_api_base) else {
        return;
    };
    let models = build_models(provider);
    let entry = ProviderConfig {
        api_key,
        api_base: api_base.into(),
        api_protocol: protocol_map.unwrap_or_default(),
        protocol_endpoints: protocol_endpoints(provider),
        models,
        class: Some(class),
        active: true,
        ..ProviderConfig::default()
    };
    config.providers.insert(id.to_string(), entry);
}

/// Classify a registry provider into a routing-preference [`ProviderClass`].
/// Community resellers are third-party; first-party providers split by billing.
fn classify(provider: &RegistryProvider) -> ProviderClass {
    match provider.kind.unwrap_or(if provider.community {
        RegistryKind::ThirdParty
    } else {
        RegistryKind::FirstParty
    }) {
        RegistryKind::Cloud => ProviderClass::BitrouterCloud,
        RegistryKind::Gateway => ProviderClass::GatewaySubscription,
        RegistryKind::ThirdParty => ProviderClass::ThirdPartyApi,
        RegistryKind::FirstParty => {
            if provider.billing == Billing::Subscription {
                ProviderClass::FirstPartySubscription
            } else {
                ProviderClass::FirstPartyApi
            }
        }
    }
}

/// The provider-level wire-protocol globs as the SDK's [`PatternMap`], or `None`
/// when the provider declares none (a provider with explicit model entries, whose protocol is
/// resolved onto each model instead). Longest-match precedence is the SDK's.
fn provider_protocol_map(provider: &RegistryProvider) -> Option<PatternMap<ProtocolList>> {
    if provider.api_protocol.is_empty() {
        return None;
    }
    let mut map = PatternMap::new();
    for entry in &provider.api_protocol {
        for (pattern, set) in entry {
            map.push(Pattern::parse(pattern), set.to_protocol_list());
        }
    }
    Some(map)
}

/// The provider's per-protocol base-URL overrides as the SDK config map.
fn protocol_endpoints(provider: &RegistryProvider) -> std::collections::HashMap<String, String> {
    provider
        .protocol_endpoints
        .as_ref()
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

/// Translate the registry's per-model entries into `ProviderModel`s — the
/// canonical id is the match key, `provider_model_id` the upstream dispatch id,
/// and the dist-resolved protocol set rides on each model.
fn build_models(provider: &RegistryProvider) -> Vec<ProviderModel> {
    provider
        .models
        .iter()
        .map(|m| ProviderModel {
            id: m.id.clone(),
            provider_model_id: Some(m.provider_model_id.clone()),
            api_protocol: Some(m.api_protocol.to_protocol_list()),
            rate_limits: m.rate_limits.as_ref().map(map_rate_limits),
            routing_weight: None,
            pricing: m.pricing.as_ref().and_then(map_pricing),
            pricing_by_protocol: m
                .pricing_by_protocol
                .iter()
                .map(|(protocol, pricing)| {
                    (protocol.clone(), map_pricing(pricing).unwrap_or_default())
                })
                .collect(),
            capabilities: m.capabilities.clone(),
            token_limits: Default::default(),
            input_token_counting: None,
            reasoning_effort: m.reasoning_effort.clone(),
            compatibility: m.compatibility.clone(),
        })
        .collect()
}

fn map_rate_limits(rl: &RegistryRateLimits) -> RateLimit {
    RateLimit {
        requests_per_minute: rl.requests_per_minute,
        tokens_per_minute: rl.tokens_per_minute,
    }
}

/// Map registry pricing onto cache-aware config pricing (USD per 1M tokens ==
/// µUSD per token). Missing rates remain `None`; explicit zero remains free.
fn map_pricing(p: &RegistryPricing) -> Option<PricingConfig> {
    let input = p.input_tokens.as_ref().and_then(|i| i.no_cache);
    let cache_read = p.input_tokens.as_ref().and_then(|i| i.cache_read);
    let cache_write = p.input_tokens.as_ref().and_then(|i| i.cache_write);
    let cache_write_1h = p.input_tokens.as_ref().and_then(|i| i.cache_write_1h);
    let output = p.output_tokens.as_ref().and_then(|o| o.text);
    let context_tiers: Vec<PricingTierConfig> = p
        .context_tiers
        .iter()
        .map(|t| PricingTierConfig {
            above_input_tokens: t.above_input_tokens,
            input_micro_usd_per_token: t.input_tokens.as_ref().and_then(|i| i.no_cache),
            cache_read_micro_usd_per_token: t.input_tokens.as_ref().and_then(|i| i.cache_read),
            cache_write_micro_usd_per_token: t.input_tokens.as_ref().and_then(|i| i.cache_write),
            cache_write_1h_micro_usd_per_token: t
                .input_tokens
                .as_ref()
                .and_then(|i| i.cache_write_1h),
            output_micro_usd_per_token: t.output_tokens.as_ref().and_then(|o| o.text),
        })
        .collect();
    if input.is_none()
        && cache_read.is_none()
        && cache_write.is_none()
        && cache_write_1h.is_none()
        && output.is_none()
        && context_tiers.is_empty()
        && p.endpoint_profile.is_none()
    {
        return None;
    }
    Some(PricingConfig {
        endpoint_profile: p.endpoint_profile,
        input_micro_usd_per_token: input,
        cache_read_micro_usd_per_token: cache_read,
        cache_write_micro_usd_per_token: cache_write,
        cache_write_1h_micro_usd_per_token: cache_write_1h,
        output_micro_usd_per_token: output,
        context_tiers,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::catalog::types::{
        CanonicalModel, InputTokenPricing, OutputTokenPricing, ProtocolSet, RegistryAccess,
        RegistryAuth, RegistryAuthKind, RegistryModel, RegistryProtocol, RequiredConfig,
    };
    use anyhow::Context;
    use bitrouter_ai::types::{ApiProtocol, ChatTokenLimitField, ProtocolList};

    fn provider(name: &str) -> RegistryProvider {
        RegistryProvider {
            name: name.to_string(),
            display_name: None,
            api_base: Some(format!("https://{name}.example/v1")),
            api_protocol: Vec::new(),
            protocol_endpoints: None,
            models: vec![RegistryModel {
                id: "deepseek/deepseek-v3.2".to_string(),
                provider_model_id: "deepseek-v3.2".to_string(),
                api_protocol: ProtocolSet::One(RegistryProtocol::Openai),
                pricing_by_protocol: std::collections::HashMap::new(),
                pricing: Some(RegistryPricing {
                    endpoint_profile: None,
                    input_tokens: Some(InputTokenPricing {
                        no_cache: Some(0.27),
                        cache_read: None,
                        cache_write: None,
                        cache_write_1h: None,
                    }),
                    output_tokens: Some(OutputTokenPricing { text: Some(0.41) }),
                    context_tiers: Vec::new(),
                }),
                rate_limits: None,
                capabilities: Vec::new(),
                reasoning_effort: None,
                compatibility: Default::default(),
            }],
            status: "active".to_string(),
            kind: None,
            auth: None,
            required_config: Vec::new(),
            doc_url: None,
            community: false,
            access: Some(RegistryAccess::ApiKey),

            billing: Billing::UsageToken,
        }
    }

    #[test]
    fn canonical_capacities_fill_aliases_without_overwriting_provider_limits() -> anyhow::Result<()>
    {
        let entry = provider("capacity-fixture");
        let mut config = Config::default();
        let mut models = build_models(&entry);
        models[0].id = entry.models[0].provider_model_id.clone();
        models[0].token_limits.max_output_tokens = Some(42);
        config.providers.insert(
            entry.name.clone(),
            ProviderConfig {
                models,
                ..Default::default()
            },
        );
        let data = RegistryData {
            document: None,
            canonical: vec![CanonicalModel {
                id: entry.models[0].id.clone(),
                max_input_tokens: Some(1000),
                max_output_tokens: Some(500),
                context_window: None,
            }],
            providers: vec![entry],
        };
        apply_registry(&mut config, &data);
        let model = &config
            .providers
            .get("capacity-fixture")
            .ok_or_else(|| anyhow::anyhow!("missing provider"))?
            .models[0];
        assert_eq!(model.token_limits.max_input_tokens, Some(1000));
        assert_eq!(model.token_limits.max_output_tokens, Some(42));
        assert_eq!(model.token_limits.context_window, None);
        Ok(())
    }

    #[test]
    fn model_capabilities_and_compatibility_reach_provider_model() -> anyhow::Result<()> {
        let mut registry_provider = provider("regtestprov");
        registry_provider.models[0].capabilities = vec![
            bitrouter_ai::types::Capability::Reasoning,
            bitrouter_ai::types::Capability::Tools,
        ];
        registry_provider.models[0].reasoning_effort =
            Some(crate::config::model::ReasoningEffortConfig {
                levels: vec![
                    bitrouter_ai::types::ReasoningEffort::Low,
                    bitrouter_ai::types::ReasoningEffort::High,
                ],
                default: Some(bitrouter_ai::types::ReasoningEffort::High),
            });
        registry_provider.models[0]
            .compatibility
            .chat_completions
            .token_limit_field = Some(ChatTokenLimitField::MaxCompletionTokens);

        let models = build_models(&registry_provider);
        assert_eq!(
            models[0].compatibility.chat_completions.token_limit_field,
            Some(ChatTokenLimitField::MaxCompletionTokens)
        );
        assert_eq!(
            models[0].capabilities,
            [
                bitrouter_ai::types::Capability::Reasoning,
                bitrouter_ai::types::Capability::Tools,
            ]
        );
        assert_eq!(
            models[0]
                .reasoning_effort
                .as_ref()
                .and_then(|config| config.default),
            Some(bitrouter_ai::types::ReasoningEffort::High)
        );
        Ok(())
    }

    #[test]
    fn registry_cache_rates_map_without_fabricating_missing_values() -> anyhow::Result<()> {
        let pricing = RegistryPricing {
            endpoint_profile: None,
            input_tokens: Some(InputTokenPricing {
                no_cache: Some(3.0),
                cache_read: Some(0.3),
                cache_write: Some(3.75),
                cache_write_1h: Some(6.0),
            }),
            output_tokens: Some(OutputTokenPricing { text: None }),
            context_tiers: Vec::new(),
        };

        let mapped = map_pricing(&pricing).context("partial pricing retained")?;
        assert_eq!(mapped.input_micro_usd_per_token, Some(3.0));
        assert_eq!(mapped.cache_read_micro_usd_per_token, Some(0.3));
        assert_eq!(mapped.cache_write_micro_usd_per_token, Some(3.75));
        assert_eq!(mapped.cache_write_1h_micro_usd_per_token, Some(6.0));
        assert_eq!(mapped.output_micro_usd_per_token, None);
        Ok(())
    }

    fn data_with(providers: Vec<RegistryProvider>, canonical: Vec<&str>) -> RegistryData {
        RegistryData {
            document: None,
            providers,
            canonical: canonical
                .into_iter()
                .map(|id| CanonicalModel {
                    id: id.to_string(),
                    ..Default::default()
                })
                .collect(),
        }
    }

    use crate::providers::test_env::with_env;

    #[test]
    fn classifies_by_community_and_billing() -> anyhow::Result<()> {
        let mut first_party = provider("zai");
        first_party.community = false;
        first_party.billing = Billing::UsageToken;
        assert_eq!(classify(&first_party), ProviderClass::FirstPartyApi);

        let mut sub = provider("zai_coding_plan");
        sub.billing = Billing::Subscription;
        assert_eq!(classify(&sub), ProviderClass::FirstPartySubscription);

        let mut reseller = provider("chutes");
        reseller.community = true;
        // community wins even if (oddly) flagged subscription.
        reseller.billing = Billing::Subscription;
        assert_eq!(classify(&reseller), ProviderClass::ThirdPartyApi);
        Ok(())
    }

    #[test]
    fn hand_declared_subscription_keeps_class_unset() -> anyhow::Result<()> {
        // A subscription provider the operator FULLY hand-declared (own models +
        // own credential) must keep `class: None`, so it joins the canonical
        // auto-cascade instead of being demoted to explicit-route-only. Without
        // this, the daemon (which runs the merge) 404s a canonical id that the
        // local `bitrouter models` resolver (which does not) reports routable.
        let mut sub = provider("mysub");
        sub.billing = Billing::Subscription;
        let hand_models = build_models(&sub);
        assert!(!hand_models.is_empty());

        let mut config = Config::default();
        config.providers.insert(
            "mysub".to_string(),
            ProviderConfig {
                api_key: "sub-oauth-placeholder".to_string(),
                active: true,
                models: hand_models,
                ..ProviderConfig::default()
            },
        );
        apply_registry(&mut config, &data_with(vec![sub], vec![]));

        let merged = &config.providers["mysub"];
        assert_eq!(
            merged.class, None,
            "a fully hand-declared subscription provider opts into the cascade"
        );
        assert!(!merged.models.is_empty(), "its own models are preserved");
        Ok(())
    }

    #[test]
    fn stub_subscription_still_classified() -> anyhow::Result<()> {
        // A stub subscription entry (empty models — e.g. the auto-enabled
        // `claude-code`) is still classified, preserving the guarantee that a
        // plain canonical request never silently bills a personal subscription.
        let mut sub = provider("mysub2");
        sub.billing = Billing::Subscription;

        let mut config = Config::default();
        config.providers.insert(
            "mysub2".to_string(),
            ProviderConfig {
                active: true,
                ..ProviderConfig::default()
            },
        );
        apply_registry(&mut config, &data_with(vec![sub], vec![]));

        assert_eq!(
            config.providers["mysub2"].class,
            Some(ProviderClass::FirstPartySubscription),
            "a stub subscription provider is still classified"
        );
        Ok(())
    }

    #[test]
    fn credential_present_inserts_active_provider_with_models() -> anyhow::Result<()> {
        // Unique env var name avoids racing other modules' env tests.
        with_env("REGTESTPROV_API_KEY", Some("sk-test"), || {
            let mut config = Config::default();
            let p = provider("regtestprov");
            apply_registry(
                &mut config,
                &data_with(vec![p], vec!["deepseek/deepseek-v3.2"]),
            );
            let merged = config
                .providers
                .get("regtestprov")
                .context("credentialed provider must be inserted")?;
            assert!(merged.active);
            assert_eq!(merged.api_key, "sk-test");
            assert_eq!(merged.api_base.as_str(), "https://regtestprov.example/v1");
            assert_eq!(merged.class, Some(ProviderClass::FirstPartyApi));
            assert_eq!(merged.models.len(), 1);
            let model = &merged.models[0];
            assert_eq!(model.id, "deepseek/deepseek-v3.2");
            assert_eq!(model.provider_model_id.as_deref(), Some("deepseek-v3.2"));
            // Registry-only provider (no built-in): the dist-resolved protocol
            // is the model's only source, set as the per-model override.
            assert_eq!(
                model.api_protocol,
                Some(ProtocolList(vec![ApiProtocol::ChatCompletions]))
            );
            let pricing = model.pricing.as_ref().context("pricing mapped")?;
            assert_eq!(pricing.input_micro_usd_per_token, Some(0.27));
            assert_eq!(pricing.output_micro_usd_per_token, Some(0.41));
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn merged_provider_carries_per_model_protocol() -> anyhow::Result<()> {
        // The registry merge supplies the protocol for each model from its
        // dist-resolved protocol set; ordering such as [chat, responses] is preserved.
        let mut config = Config::default();
        config.providers.insert(
            "openai".to_string(),
            ProviderConfig {
                active: true,
                ..ProviderConfig::default()
            },
        );
        // `provider("openai")`'s model resolves to `openai` (chat) in the dist.
        apply_registry(&mut config, &data_with(vec![provider("openai")], vec![]));
        let openai = &config.providers["openai"];
        assert!(!openai.models.is_empty(), "registry catalog is merged in");
        assert_eq!(
            openai.models[0].api_protocol,
            Some(ProtocolList(vec![ApiProtocol::ChatCompletions])),
            "the merge pins each model's dist-resolved protocol"
        );
        Ok(())
    }

    #[test]
    fn credential_absent_skips_provider() -> anyhow::Result<()> {
        with_env("REGABSENTPROV_API_KEY", None, || {
            let mut config = Config::default();
            let p = provider("regabsentprov");
            apply_registry(&mut config, &data_with(vec![p], vec![]));
            assert!(
                !config.providers.contains_key("regabsentprov"),
                "no credential ⇒ provider must not be activated"
            );
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn provider_requiring_base_url_is_not_auto_inserted_from_env_key_only() -> anyhow::Result<()> {
        with_env("WORKSPACEPROV_API_KEY", Some("sk-test"), || {
            let mut config = Config::default();
            let mut p = provider("workspaceprov");
            p.api_base = None;
            p.required_config = vec![RequiredConfig::ApiKey, RequiredConfig::BaseUrl];
            apply_registry(&mut config, &data_with(vec![p], vec![]));
            assert!(
                !config.providers.contains_key("workspaceprov"),
                "a provider that requires base_url must not be auto-added from the API key alone"
            );
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn listed_env_provider_without_key_is_marked_inactive() -> anyhow::Result<()> {
        // A user lists an env-keyed provider bare (active by default) but has no
        // key. The merge must drop it out of routing.
        with_env("LISTEDENVPROV_API_KEY", None, || {
            let mut config = Config::default();
            config.providers.insert(
                "listedenvprov".to_string(),
                ProviderConfig {
                    active: true,
                    ..ProviderConfig::default()
                },
            );
            apply_registry(
                &mut config,
                &data_with(vec![provider("listedenvprov")], vec![]),
            );
            assert!(
                !config.providers["listedenvprov"].active,
                "an env-keyed provider with no key must be marked inactive"
            );
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn listed_oauth_provider_without_key_stays_active() -> anyhow::Result<()> {
        // An OAuth provider listed bare has no env key — it authenticates via a
        // local login + request-time applier, so the merge must NOT mark it
        // inactive (exempt from the keyless-inactive rule).
        with_env("OAUTHPROV_API_KEY", None, || {
            let mut config = Config::default();
            config.providers.insert(
                "oauthprov".to_string(),
                ProviderConfig {
                    active: true,
                    ..ProviderConfig::default()
                },
            );
            let mut p = provider("oauthprov");
            p.auth = Some(RegistryAuth {
                kind: RegistryAuthKind::Oauth,
                env: None,
                header: None,
                extra_headers: None,
                handler: Some("oauthprov".to_string()),
                params: None,
            });
            apply_registry(&mut config, &data_with(vec![p], vec![]));
            assert!(
                config.providers["oauthprov"].active,
                "an OAuth provider authenticates via login, so it stays active"
            );
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn private_provider_is_never_merged() -> anyhow::Result<()> {
        with_env("PRIVATEPROV_API_KEY", Some("sk-test"), || {
            let mut config = Config::default();
            let mut p = provider("privateprov");
            p.access = Some(RegistryAccess::Private);
            apply_registry(&mut config, &data_with(vec![p], vec![]));
            assert!(
                !config.providers.contains_key("privateprov"),
                "access=private ⇒ never merged, even with a credential set"
            );
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn empty_model_provider_does_not_auto_discover_from_registry() -> anyhow::Result<()> {
        with_env("GATEWAYPROV_API_KEY", Some("sk-test"), || {
            let mut config = Config::default();
            let mut p = provider("gatewayprov");
            p.models = Vec::new();
            apply_registry(&mut config, &data_with(vec![p], vec![]));
            let merged = config
                .providers
                .get("gatewayprov")
                .context("empty-model provider with a credential is merged")?;
            assert!(
                !merged.auto_discover,
                "registry dist is complete, so empty model lists are not runtime discovery feeds"
            );
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn registry_dist_catalog_hints_are_ignored_at_runtime() -> anyhow::Result<()> {
        with_env("LEGACYGW_API_KEY", Some("sk-test"), || {
            let data: RegistryData = serde_json::from_str(
                r#"{
                  "providers": [{
                    "name": "legacygw",
                    "status": "active",
                    "api_base": "https://legacygw.example/v1",
                    "access": "api_key",
                    "byok": true,
                    "api_protocol": [{ "*": "openai" }],
                    "auto_sync": { "feed": "v1_models" },
                    "models": []
                  }],
                  "canonical": []
                }"#,
            )
            .context("legacy dist shape parses")?;
            let mut config = Config::default();

            apply_registry(&mut config, &data);

            let merged = config
                .providers
                .get("legacygw")
                .context("legacy gateway with a credential is merged")?;
            assert!(
                !merged.auto_discover,
                "registry dist catalog hints are maintainer metadata, not runtime discovery"
            );
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn inactive_status_provider_is_skipped() -> anyhow::Result<()> {
        with_env("STAGINGPROV_API_KEY", Some("sk-test"), || {
            let mut config = Config::default();
            let mut p = provider("stagingprov");
            p.status = "staging".to_string();
            apply_registry(&mut config, &data_with(vec![p], vec![]));
            assert!(!config.providers.contains_key("stagingprov"));
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn user_declared_fields_are_not_overwritten() -> anyhow::Result<()> {
        for active in [false, true] {
            // A user listed the provider with an explicit api_base + one model. The
            // merge must keep both and only fill the missing class.
            let mut config = Config::default();
            let mut user = ProviderConfig {
                api_base: "https://gateway.internal/v1".into(),
                api_key: "sk-user".to_string(),
                active,
                ..ProviderConfig::default()
            };
            user.models = vec![ProviderModel {
                id: "custom/model".to_string(),
                provider_model_id: None,
                api_protocol: None,
                rate_limits: None,
                routing_weight: None,
                pricing: None,
                pricing_by_protocol: std::collections::HashMap::new(),
                token_limits: Default::default(),
                input_token_counting: None,
                capabilities: Vec::new(),
                reasoning_effort: None,
                compatibility: Default::default(),
            }];
            config.providers.insert("regtestprov".to_string(), user);

            apply_registry(
                &mut config,
                &data_with(vec![provider("regtestprov")], vec![]),
            );
            // A later catalog revision changes defaults but cannot re-enable the
            // user's provider or replace its explicitly configured model/endpoint.
            let mut refreshed = provider("regtestprov");
            refreshed.api_base = Some("https://new-catalog.invalid/v1".into());
            apply_registry(&mut config, &data_with(vec![refreshed], vec![]));
            let merged = &config.providers["regtestprov"];
            assert_eq!(merged.active, active);
            assert_eq!(merged.api_base.as_str(), "https://gateway.internal/v1");
            assert_eq!(merged.models.len(), 1, "user's model list is preserved");
            assert_eq!(merged.models[0].id, "custom/model");
            assert_eq!(merged.class, Some(ProviderClass::FirstPartyApi));
        }
        Ok(())
    }

    #[test]
    fn cached_hosted_provider_cannot_activate_with_client_credentials() -> anyhow::Result<()> {
        with_env("BITROUTER_API_KEY", Some("client-only"), || {
            let raw = registry_json::json!({
                "version": 1, "spec_revision": bitrouter_registry::document::SPEC_REVISION,
                "as_of": "2026-01-01T00:00:00Z",
                "data": {"models": [], "providers": [{
                    "name": "bitrouter", "status": "active", "billing": "usage",
                    "api_base": "https://api.bitrouter.ai/v1",
                    "auth": {"kind": "bearer", "env": "BITROUTER_API_KEY"},
                    "models": []
                }]}
            });
            let data = crate::gateway::catalog::decode::from_slice(&registry_json::to_vec(&raw)?)?;
            let mut config = Config::default();
            apply_registry(&mut config, &data);
            assert!(!config.providers.contains_key("bitrouter"));
            assert!(crate::providers::apply::zero_config_env_var_providers(Some(&data)).is_empty());
            assert_eq!(data.document.as_ref(), Some(&raw));
            Ok(())
        })
    }

    #[test]
    fn disabled_registry_is_a_noop() -> anyhow::Result<()> {
        with_env("REGTESTPROV_API_KEY", Some("sk-test"), || {
            let mut config = Config::default();
            config.registry.enabled = false;
            apply_registry(
                &mut config,
                &data_with(vec![provider("regtestprov")], vec![]),
            );
            assert!(config.providers.is_empty());
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn inherit_defaults_false_is_a_noop() -> anyhow::Result<()> {
        with_env("REGTESTPROV_API_KEY", Some("sk-test"), || {
            let mut config = Config {
                inherit_defaults: false,
                ..Config::default()
            };
            apply_registry(
                &mut config,
                &data_with(vec![provider("regtestprov")], vec![]),
            );
            assert!(config.providers.is_empty());
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn apply_registry_is_idempotent() -> anyhow::Result<()> {
        // The merge re-runs on every reload, so a second pass over the same
        // data must not duplicate models or change the result.
        with_env("REGTESTPROV_API_KEY", Some("sk-test"), || {
            let data = data_with(
                vec![provider("regtestprov")],
                vec!["anthropic/claude-sonnet-4.6", "deepseek/deepseek-v3.2"],
            );
            let mut config = Config::default();
            apply_registry(&mut config, &data);
            let merged_models = config.providers["regtestprov"].models.len();

            apply_registry(&mut config, &data);
            assert_eq!(config.providers["regtestprov"].models.len(), merged_models);
            Ok(())
        })?;
        Ok(())
    }
    #[test]
    fn registry_protocol_tariffs_keep_missing_buckets_and_empty_overrides() -> anyhow::Result<()> {
        let mut registry = provider("fixture");
        let model = registry.models.first_mut().context("model missing")?;
        model.id = "fixture/model".into();
        model.provider_model_id = "native".into();
        model.pricing_by_protocol.insert(
            ApiProtocol::Decisions,
            serde_json::from_value(
                serde_json::json!({"endpoint_profile":"openai_global","input_tokens":{"no_cache":0.1},"output_tokens":{"text":0.0}}),
            )?,
        );
        model.pricing_by_protocol.insert(
            ApiProtocol::Responses,
            serde_json::from_value(serde_json::json!({}))?,
        );
        let models = build_models(&registry);
        let mapped = models.first().context("mapped model missing")?;
        let native = mapped
            .pricing_for(&ApiProtocol::Decisions)
            .context("native override missing")?;
        assert_eq!(
            native.endpoint_profile,
            Some(crate::config::PricingEndpointProfile::OpenaiGlobal)
        );
        assert_eq!(native.input_micro_usd_per_token, Some(0.1));
        assert_eq!(native.cache_read_micro_usd_per_token, None);
        assert_eq!(native.output_micro_usd_per_token, Some(0.0));
        let empty = mapped
            .pricing_for(&ApiProtocol::Responses)
            .context("empty explicit override was dropped")?;
        assert_eq!(empty.input_micro_usd_per_token, None);
        assert_eq!(empty.output_micro_usd_per_token, None);
        Ok(())
    }
}
