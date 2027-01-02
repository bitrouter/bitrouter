//! `ConfigRoutingTable` — a `RoutingTable` backed by `bitrouter.yaml`.
//!
//! Implements the full model-name resolution pipeline:
//!
//! - **Stage 0** — resolve a named router to its effective model and
//!   derive `RoutingPrefs`.
//! - **Strategy 1** — `provider:model_id` → direct route (chain length 1).
//! - **Strategy 2** — an explicit `models:` virtual model → its endpoint chain.
//! - **Strategy 3** — *auto-cascade* (the v1 built-in default): scan every
//!   active provider that declares the model and order them into a fallback
//!   chain. There is **no `DEFAULT_PROVIDER` fallback** — a model no provider
//!   declares is a clean 404.

use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;

use crate::config::Config;
use crate::gateway::caller::CallerContext;
use crate::gateway::error::{BitrouterError, Result};
use crate::gateway::pipeline::stream::{UsagePricing, UsagePricingBracket, UsagePricingTier};
use crate::gateway::pipeline::types::RoutingTarget;
use bitrouter_ai::types::{ApiProtocol, ModelOperation};
use {
    crate::gateway::pipeline::routing::RoutingPrefs,
    crate::gateway::pipeline::routing::RoutingTable, bitrouter_ai::routing::ModelInfo,
    bitrouter_ai::routing::SortOrder,
};

fn usage_pricing(pricing: &crate::config::PricingConfig) -> UsagePricing {
    let base = UsagePricingBracket {
        input_micro_usd_per_token: pricing.input_micro_usd_per_token,
        cache_read_micro_usd_per_token: pricing.cache_read_micro_usd_per_token,
        cache_write_micro_usd_per_token: pricing.cache_write_micro_usd_per_token,
        cache_write_1h_micro_usd_per_token: pricing.cache_write_1h_micro_usd_per_token,
        output_micro_usd_per_token: pricing.output_micro_usd_per_token,
        reasoning_output_micro_usd_per_token: None,
    };
    let context_tiers = pricing
        .context_tiers
        .iter()
        .map(|tier| UsagePricingTier {
            above_input_tokens: tier.above_input_tokens,
            bracket: UsagePricingBracket {
                input_micro_usd_per_token: tier
                    .input_micro_usd_per_token
                    .or(base.input_micro_usd_per_token),
                cache_read_micro_usd_per_token: tier
                    .cache_read_micro_usd_per_token
                    .or(base.cache_read_micro_usd_per_token),
                cache_write_micro_usd_per_token: tier
                    .cache_write_micro_usd_per_token
                    .or(base.cache_write_micro_usd_per_token),
                cache_write_1h_micro_usd_per_token: tier
                    .cache_write_1h_micro_usd_per_token
                    .or(base.cache_write_1h_micro_usd_per_token),
                output_micro_usd_per_token: tier
                    .output_micro_usd_per_token
                    .or(base.output_micro_usd_per_token),
                reasoning_output_micro_usd_per_token: None,
            },
        })
        .collect();
    UsagePricing {
        registry_price: None,
        base,
        context_tiers,
    }
}

// Pure projection shared with authenticated immutable routing artifacts.
pub(crate) fn retained_usage_pricing(
    config: &Config,
    target: &RoutingTarget,
) -> Option<UsagePricing> {
    config
        .providers
        .get(&target.provider_name)?
        .model_config(&target.service_id)?
        .pricing_for(&target.api_protocol)
        .filter(|pricing| {
            pricing.endpoint_profile.is_none_or(|profile| {
                matches_pricing_endpoint(profile, target.effective_api_base())
            })
        })
        .map(usage_pricing)
}

/// A `RoutingTable` over an in-memory `bitrouter.yaml` config. Reloadable.
pub(crate) struct ConfigRoutingTable {
    config: RwLock<Config>,
    /// Advances under the config write lock, including A -> B -> A reloads.
    generation: AtomicU64,
    /// Serialises prepared configuration replacement.
    reload_lock: tokio::sync::Mutex<()>,
}

impl ConfigRoutingTable {
    /// Build a routing table from an already-parsed config (no reload source).
    pub fn from_config(config: Config) -> Self {
        Self {
            config: RwLock::new(config),
            generation: AtomicU64::new(0),
            reload_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Snapshot the current `Config` — used by the daemon reload integration
    /// test to assert the table adopted a hot-reloaded config.
    pub fn snapshot_config(&self) -> Config {
        self.config
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    /// Registry aliases in force, for comparing names outside route resolution.
    pub(crate) fn model_aliases(&self) -> std::sync::Arc<crate::config::aliases::ModelAliases> {
        let config = self.config.read().unwrap_or_else(|p| p.into_inner());
        config.model_aliases.clone()
    }

    /// Every name of each model that `selector` can reach. See [`reachable_names`].
    pub(crate) fn reachable_names(&self, selector: &str) -> Vec<String> {
        let config = self.config.read().unwrap_or_else(|p| p.into_inner());
        reachable_names(&config, selector)
    }

    /// Read the generation at the same synchronization boundary as routing.
    /// A matching value only fences work through this check; the caller must
    /// dispatch an already resolved chain after checking it.
    pub fn generation(&self) -> u64 {
        let _config = match self.config.read() {
            Ok(config) => config,
            Err(poisoned) => poisoned.into_inner(),
        };
        self.generation.load(Ordering::Relaxed)
    }

    /// Swap a configuration whose model discovery has already completed.
    ///
    /// The app reload coordinator prepares provider discovery alongside every
    /// other reload participant before it mutates live state. This entry point
    /// preserves that prepared-candidate boundary while retaining the routing
    /// table's own serialization with callers outside that coordinator.
    pub async fn replace_prepared_config(&self, fresh: Config) -> Result<()> {
        let _guard = self.reload_lock.lock().await;
        self.replace_prepared_config_locked(fresh)?;
        Ok(())
    }

    fn replace_prepared_config_locked(&self, fresh: Config) -> Result<()> {
        fresh.validate_router_config()?;
        let mut current = match self.config.write() {
            Ok(current) => current,
            Err(poisoned) => poisoned.into_inner(),
        };
        let next = self
            .generation
            .load(Ordering::Relaxed)
            .checked_add(1)
            .ok_or_else(|| BitrouterError::internal("routing generation overflow"))?;
        *current = fresh;
        self.generation.store(next, Ordering::Relaxed);
        Ok(())
    }
}

/// Build the routing target(s) for one `(provider, model)` pair.
///
/// A single-credential provider yields exactly one target. A
/// multi-account provider (`accounts:` set) yields one target per
/// account: `failover` keeps the declared order, `balance` applies a
/// round-robin rotation so the primary advances by one each request
/// and the load splits evenly. Either way the remaining accounts sit
/// later in the chain that `execute_with_fallback` walks, so they act
/// as failover targets for that request.
fn build_targets(
    provider_id: &str,
    provider: &crate::config::ProviderConfig,
    model_id: &str,
    inbound: Option<&ApiProtocol>,
    operation: ModelOperation,
    eligible: fn(&ApiProtocol) -> bool,
) -> Result<Vec<RoutingTarget>> {
    if provider.registry.is_some() {
        return build_registry_targets(
            provider_id,
            provider,
            model_id,
            false,
            &RoutingPrefs {
                inbound_protocol: inbound.cloned(),
                operation,
                ..Default::default()
            },
            eligible,
        );
    }
    // Protocol-native routing: prefer the inbound protocol when this upstream
    // supports it (a faithful same-protocol round-trip), else the provider's
    // configured default head.
    let Some(protocol) = select_protocol(
        &provider.protocols_for(model_id),
        inbound,
        operation,
        eligible,
    ) else {
        return Ok(Vec::new());
    };
    // A per-protocol endpoint override lets one provider serve different
    // protocols at different paths (e.g. OpenAI under `/v1`, Anthropic Messages
    // under `/anthropic`). It applies to the provider base, not to an account
    // that pins its own host.
    let protocol_base = provider.endpoint_for(&protocol);
    // Canonical → upstream id translation: when `model_id` matches a declared
    // model carrying a distinct `provider_model_id` (the registry case, e.g.
    // canonical `zhipuai/glm-5.3` → upstream `glm-5.3`),
    // dispatch against the upstream id. Hand-written configs leave
    // `provider_model_id` unset, so `model_id` is used verbatim — and a direct
    // `provider:upstream-id` route that matches no declared model also passes
    // through unchanged.
    let service_id = provider
        .model_config(model_id)
        .and_then(|m| m.provider_model_id.as_deref())
        .unwrap_or(model_id);
    let mut compatibility = provider
        .model_config(model_id)
        .map(|m| m.compatibility.clone())
        .unwrap_or_default();
    let chat_compatibility = &mut compatibility.chat_completions;
    let chat_token_limit_field = chat_compatibility.token_limit_field;
    let chat_supports_store = chat_compatibility.supports_store;
    let chat_supports_stream_options = chat_compatibility.supports_stream_options;
    let chat_google_extensions = chat_compatibility.google_extensions;
    // Keep the legacy controls in their existing authoritative fields. Leaving
    // duplicate values in the new object would change retained old-route bytes
    // even when no new compatibility setting was requested.
    chat_compatibility.token_limit_field = None;
    chat_compatibility.supports_store = None;
    chat_compatibility.supports_stream_options = None;
    chat_compatibility.google_extensions = false;
    let reasoning_effort = provider
        .model_config(model_id)
        .and_then(|model| model.reasoning_effort.clone());
    let model_constraints = provider
        .model_config(model_id)
        .map(
            |model| crate::inference_contract::evidence::NativeRouteConstraints {
                capabilities: model.capabilities.clone(),
                token_limits: model.token_limits.clone(),
                input_token_counting: model.input_token_counting,
                source: Some("provider_model_config".into()),
            },
        )
        .unwrap_or_default();
    let headers = provider.outbound_headers()?;

    if provider.accounts.is_empty() {
        let api_base = protocol_base
            .map(str::to_string)
            .unwrap_or_else(|| provider.api_base.as_str().to_owned());
        return Ok(vec![RoutingTarget {
            executions: provider.api_base.executions(),
            registry: None,
            provider_name: provider_id.to_string(),
            service_id: service_id.to_string(),
            api_base,
            api_key: provider.api_key.clone(),
            api_protocol: protocol,
            compatibility,
            chat_token_limit_field,
            chat_supports_store,
            chat_supports_stream_options,
            chat_google_extensions,
            reasoning_effort: reasoning_effort.clone(),
            model_constraints: model_constraints.clone(),
            account_label: None,
            api_key_override: None,
            api_base_override: None,
            auth_scheme: provider.auth_scheme.unwrap_or_default(),
            headers,
        }]);
    }

    let n = provider.accounts.len();
    let offset = match provider.account_strategy {
        crate::config::AccountStrategy::Failover => 0,
        crate::config::AccountStrategy::Balance => balance_offset(provider_id, n),
    };
    Ok((0..n)
        .map(|i| {
            let idx = (i + offset) % n;
            let account = &provider.accounts[idx];
            let label = if account.label.is_empty() {
                format!("account-{}", idx + 1)
            } else {
                account.label.clone()
            };
            // An account that pins its own base keeps it (multi-region /
            // multi-org); otherwise the per-protocol endpoint, else the
            // provider base.
            let api_base = if !account.api_base.is_empty() {
                account.api_base.clone()
            } else {
                protocol_base
                    .map(str::to_string)
                    .unwrap_or_else(|| provider.api_base.as_str().to_owned())
            };
            RoutingTarget {
                executions: provider.api_base.executions(),
                registry: None,
                provider_name: provider_id.to_string(),
                service_id: service_id.to_string(),
                api_base,
                api_key: account.api_key.clone(),
                api_protocol: protocol.clone(),
                compatibility: compatibility.clone(),
                chat_token_limit_field,
                chat_supports_store,
                chat_supports_stream_options,
                chat_google_extensions,
                reasoning_effort: reasoning_effort.clone(),
                model_constraints: model_constraints.clone(),
                account_label: Some(label),
                api_key_override: None,
                api_base_override: None,
                auth_scheme: provider.auth_scheme.unwrap_or_default(),
                headers: headers.clone(),
            }
        })
        .collect())
}

/// Pick the wire protocol for a target: the inbound protocol when the upstream
/// supports it (native — a faithful same-protocol round-trip), else the
/// provider's preferred head. `protocols` is non-empty —
/// [`ProviderConfig::protocols_for`](crate::config::ProviderConfig::protocols_for)
/// always yields at least one.
fn build_registry_targets(
    provider_id: &str,
    provider: &crate::config::ProviderConfig,
    model_id: &str,
    native_only: bool,
    prefs: &RoutingPrefs,
    eligible: fn(&ApiProtocol) -> bool,
) -> Result<Vec<RoutingTarget>> {
    refuse_rotating_accounts(provider_id, provider, prefs)?;
    let Some((projected, selected)) =
        crate::gateway::catalog::execution::select(provider, model_id, native_only, prefs)
    else {
        return Ok(vec![]);
    };
    let Some(model) = projected.models.first() else {
        return Ok(vec![]);
    };
    let mut targets = build_targets(
        provider_id,
        &projected,
        &model.id,
        prefs.inbound_protocol.as_ref(),
        prefs.operation,
        eligible,
    )?;
    for target in &mut targets {
        target.registry = Some(selected.clone());
    }
    Ok(targets)
}

/// Refuse a provider whose primary account rotates per request when the
/// request carries a provider file reference or a Messages resumption token:
/// only the account that issued it accepts it, and the client cannot know which
/// account a `balance` provider serves next. A `failover` provider keeps its
/// declared order, so its first account serves the request.
fn refuse_rotating_accounts(
    provider_id: &str,
    provider: &crate::config::ProviderConfig,
    prefs: &RoutingPrefs,
) -> Result<()> {
    if prefs.account_bound
        && provider.accounts.len() > 1
        && provider.account_strategy == crate::config::AccountStrategy::Balance
    {
        return Err(BitrouterError::bad_request(format!(
            "provider '{provider_id}' balances requests across accounts, so it cannot \
             serve a provider file reference or resumption token issued to one account"
        )));
    }
    Ok(())
}

/// Whether an admitted registry provider record lists `model` by either ID.
fn offers(record: &registry_json::Value, model: &str) -> bool {
    record["models"].as_array().is_some_and(|offers| {
        offers
            .iter()
            .any(|offer| offer["provider_model_id"] == model || offer["canonical_id"] == model)
    })
}

/// Name to look up at one registry provider. Its own IDs win over an alias.
///
/// A local inventory passes undeclared names upstream, so it gets no alias.
fn offered_name<'a>(
    config: &'a Config,
    provider: &crate::config::ProviderConfig,
    model: &'a str,
) -> &'a str {
    match (config.model_aliases.canonical(model), &provider.registry) {
        (Some(name), Some(record)) if !offers(record, model) => name,
        _ => model,
    }
}

/// Name to look up without a provider. A name that a virtual model or an active
/// provider declares wins over an alias.
fn declared_name<'a>(config: &'a Config, model: &'a str) -> &'a str {
    match config.model_aliases.canonical(model) {
        Some(name)
            if !config.models.contains_key(model)
                && !config
                    .providers
                    .values()
                    .any(|p| p.active && p.models.iter().any(|m| m.id == model)) =>
        {
            name
        }
        _ => model,
    }
}

/// Every name of each model that `selector` can reach, so that an access policy
/// cannot be avoided by naming a denied model differently.
///
/// Follows the strategies of [`resolve_clean_route_chain_allowed`] without
/// request preferences, which only narrow the result. A named router stands for
/// itself: its policy, not the client, selects the model.
fn reachable_names(config: &Config, selector: &str) -> Vec<String> {
    let mut names = vec![selector.to_owned()];
    if let Ok(Some(native)) = bitrouter_registry::selector::decode(selector) {
        push_provider_names(config, &native.provider, &native.model, &mut names);
        return names;
    }
    if let Some((provider_id, model)) = selector.split_once(':')
        && config.providers.get(provider_id).is_some_and(|p| p.active)
    {
        push_provider_names(config, provider_id, model, &mut names);
        return names;
    }
    let name = declared_name(config, selector);
    if let Some(virtual_model) = config.models.get(name) {
        for endpoint in &virtual_model.endpoints {
            push_provider_names(config, &endpoint.provider, &endpoint.service_id, &mut names);
        }
        return names;
    }
    for (provider_id, provider) in &config.providers {
        if !provider_requires_pin(provider) && provider.models.iter().any(|m| m.id == name) {
            push_provider_names(config, provider_id, name, &mut names);
        }
    }
    names
}

/// Add the names of `model` at one active provider, with and without its prefix.
///
/// Case is ignored because a local inventory passes undeclared names upstream.
fn push_provider_names(config: &Config, provider_id: &str, model: &str, names: &mut Vec<String>) {
    let Some(provider) = config.providers.get(provider_id).filter(|p| p.active) else {
        return;
    };
    let model = offered_name(config, provider, model);
    let mut ids = vec![model];
    for declared in &provider.models {
        let native = declared.provider_model_id.as_deref();
        if declared.id.eq_ignore_ascii_case(model)
            || native.is_some_and(|native| native.eq_ignore_ascii_case(model))
        {
            ids.push(&declared.id);
            ids.extend(native);
        }
    }
    for id in ids {
        names.push(format!("{provider_id}:{id}"));
        names.extend(bitrouter_registry::selector::encode(provider_id, id));
        names.push(id.to_owned());
    }
}

fn build_targets_for_prefs(
    config: &Config,
    provider_id: &str,
    provider: &crate::config::ProviderConfig,
    model_id: &str,
    prefs: &RoutingPrefs,
    eligible: fn(&ApiProtocol) -> bool,
) -> Result<Vec<RoutingTarget>> {
    if provider.registry.is_some() {
        let model_id = offered_name(config, provider, model_id);
        build_registry_targets(provider_id, provider, model_id, false, prefs, eligible)
    } else {
        refuse_rotating_accounts(provider_id, provider, prefs)?;
        build_targets(
            provider_id,
            provider,
            model_id,
            prefs.inbound_protocol.as_ref(),
            prefs.operation,
            eligible,
        )
    }
}

fn select_protocol(
    protocols: &[ApiProtocol],
    inbound: Option<&ApiProtocol>,
    operation: ModelOperation,
    eligible: fn(&ApiProtocol) -> bool,
) -> Option<ApiProtocol> {
    if let Some(protocol) = inbound
        && protocol.operation() == operation
        && protocols.contains(protocol)
        && eligible(protocol)
    {
        return Some(protocol.clone());
    }
    protocols
        .iter()
        .find(|protocol| protocol.operation() == operation && eligible(protocol))
        .cloned()
}

/// The rotation offset in `0..n` for a `balance` provider's next
/// request — a round-robin counter, so the primary account advances by
/// one each call and the load splits *exactly* evenly.
///
/// The counter is keyed per provider id (a `balance` provider with 2
/// accounts and one with 3 must each cycle over their own `n`, not a
/// shared sequence) and lives in a process-global map. A wall-clock
/// seed was tried first but fails on platforms whose `SystemTime` has
/// only microsecond granularity — `subsec_nanos() % 2` is then always
/// `0`. The brief `Mutex` (one `HashMap` lookup + increment) is the
/// one bit of state in this otherwise-pure resolution path.
fn balance_offset(provider_id: &str, n: usize) -> usize {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static COUNTERS: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();
    if n <= 1 {
        return 0;
    }
    let mut counters = COUNTERS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let counter = counters.entry(provider_id.to_string()).or_insert(0);
    let offset = *counter % n;
    *counter = counter.wrapping_add(1);
    offset
}

/// Whether a provider carries every tag in `require_tags`.
fn provider_matches_tags(provider: &crate::config::ProviderConfig, require: &[String]) -> bool {
    require.iter().all(|t| provider.tags.contains(t))
}

/// Build the fallback chain for an explicit virtual model (Strategy 2),
/// honouring its [`VirtualModelStrategy`].
///
/// Each endpoint that names an *active* provider contributes one-or-more
/// (account-expanded) targets. The endpoint's `strategy` then decides the
/// chain order:
///
/// - [`Priority`](crate::config::VirtualModelStrategy::Priority): keep the
///   endpoints in declared YAML order; `prefs` do not reorder or filter them.
///   The operator's declared priority is authoritative — the chain only
///   *advances* past an endpoint when it fails with a retryable error.
/// - [`Cascade`](crate::config::VirtualModelStrategy::Cascade): treat the
///   endpoints as an unordered candidate set — apply `prefs.only` /
///   `prefs.ignore` / `prefs.require_tags` per-endpoint, then sort by
///   `prefs.sort` exactly as Strategy-3 auto-cascade does. Ordering is keyed
///   on the endpoint's provider id so account-expanded targets stay grouped.
fn resolve_virtual_model(
    clean: &str,
    virtual_model: &crate::config::VirtualModel,
    config: &Config,
    prefs: &RoutingPrefs,
    eligible: fn(&ApiProtocol) -> bool,
) -> Result<Vec<RoutingTarget>> {
    use crate::config::VirtualModelStrategy;

    // Per-endpoint targets, paired with the provider id so `cascade` can sort
    // on it while keeping each provider's account-expanded targets together.
    let mut endpoints: Vec<(String, Vec<RoutingTarget>)> = Vec::new();
    for endpoint in &virtual_model.endpoints {
        let Some(provider) = config.providers.get(&endpoint.provider) else {
            continue;
        };
        if !provider.active {
            continue;
        }
        if virtual_model.strategy == VirtualModelStrategy::Cascade {
            // `priority` is an explicit, authoritative order, so only the
            // cascade strategy consults the `only` / `ignore` / `require_tags`
            // filters — the same filter set Strategy-3 auto-cascade applies.
            if !prefs.only.is_empty() && !prefs.only.contains(&endpoint.provider) {
                continue;
            }
            if prefs.ignore.contains(&endpoint.provider) {
                continue;
            }
            if !provider_matches_tags(provider, &prefs.require_tags) {
                continue;
            }
        }
        endpoints.push((
            endpoint.provider.clone(),
            build_targets_for_prefs(
                config,
                &endpoint.provider,
                provider,
                &endpoint.service_id,
                prefs,
                eligible,
            )?,
        ));
    }

    // `cascade` re-orders the candidate endpoints by the request's SortOrder
    // (`Latency` / `Cost` have no metrics source yet, so they currently fall
    // back to the alphabetical-by-provider order — same as Strategy-3). A
    // stable sort keeps the declared order as the tiebreaker for endpoints
    // that share a provider id.
    if virtual_model.strategy == VirtualModelStrategy::Cascade {
        match prefs.sort {
            SortOrder::Alphabetical
            | SortOrder::Latency
            | SortOrder::Cost
            | SortOrder::Throughput => {
                endpoints.sort_by(|a, b| a.0.cmp(&b.0));
            }
        }
    }

    let chain: Vec<RoutingTarget> = endpoints.into_iter().flat_map(|(_, t)| t).collect();
    if chain.is_empty() {
        if prefs.operation == ModelOperation::Decisions {
            return require_compatible_chain(chain, prefs.operation);
        }
        return Err(BitrouterError::NotFound(format!(
            "virtual model '{clean}' has no active endpoints"
        )));
    }
    Ok(chain)
}

/// The shared Stage-0 + Strategy-1/2/3 resolution. Synchronous —
/// `ConfigRoutingTable` calls it under a read lock.
pub(crate) fn resolve_route_chain(
    config: &Config,
    model: &str,
    caller_prefs: &RoutingPrefs,
) -> Result<Vec<RoutingTarget>> {
    if bitrouter_registry::selector::decode(model)
        .map_err(|e| BitrouterError::bad_request(e.to_string()))?
        .is_some()
    {
        config.validate_router_config()?;
        return resolve_clean_route_chain(config, model, caller_prefs);
    }
    // Resolve the named router and derive its routing preferences.
    let resolution = config.resolve_router(model)?;
    let clean = resolution.clean_model;
    // Caller-supplied prefs are additive on top of definition-derived ones.
    let mut prefs = resolution.prefs;
    merge_prefs(&mut prefs, caller_prefs);

    resolve_clean_route_chain(config, &clean, &prefs)
}

/// Resolve an effective model after Stage 0 has already run.
pub(crate) fn resolve_clean_route_chain(
    config: &Config,
    clean: &str,
    prefs: &RoutingPrefs,
) -> Result<Vec<RoutingTarget>> {
    resolve_clean_route_chain_allowed(config, clean, prefs, |_| true)
}

/// Resolve against an explicit wire eligibility predicate before choosing the
/// preferred protocol or its endpoint. Existing routing permits every wire.
pub(crate) fn resolve_clean_route_chain_allowed(
    config: &Config,
    clean: &str,
    prefs: &RoutingPrefs,
    eligible: fn(&ApiProtocol) -> bool,
) -> Result<Vec<RoutingTarget>> {
    if let Some(native) = bitrouter_registry::selector::decode(clean)
        .map_err(|e| BitrouterError::bad_request(e.to_string()))?
    {
        let provider = config
            .providers
            .get(&native.provider)
            .filter(|p| p.active)
            .ok_or_else(|| BitrouterError::NotFound("native provider unavailable".into()))?;
        if provider.registry.is_some() {
            return build_registry_targets(
                &native.provider,
                provider,
                &native.model,
                true,
                prefs,
                eligible,
            )
            .and_then(|chain| require_compatible_chain(chain, prefs.operation));
        }
        return Err(BitrouterError::NotFound(
            "native selector requires a declared registry inventory entry".into(),
        ));
    }
    // ---- Strategy 1: provider:model_id direct route ----
    if let Some((provider_id, model_id)) = clean.split_once(':')
        && let Some(provider) = config.providers.get(provider_id)
        && provider.active
    {
        return build_targets_for_prefs(config, provider_id, provider, model_id, prefs, eligible)
            .and_then(|chain| require_compatible_chain(chain, prefs.operation));
    }

    let name = declared_name(config, clean);

    // ---- Strategy 2: explicit virtual model ----
    if let Some(virtual_model) = config.models.get(name) {
        return resolve_virtual_model(name, virtual_model, config, prefs, eligible);
    }

    // ---- Strategy 3: auto-cascade across every provider declaring it ----
    // Collect per-provider, tagged with the provider's priority rank, so the
    // cascade orders by (rank, provider id); each provider then contributes
    // one-or-more (account-expanded) targets.
    let order = &config.registry.provider_priority;
    let mut chain: Vec<(i32, String, Vec<RoutingTarget>)> = Vec::new();
    for (provider_id, provider) in &config.providers {
        if !provider.active {
            continue;
        }
        if !prefs.only.is_empty() && !prefs.only.contains(provider_id) {
            continue;
        }
        if prefs.ignore.contains(provider_id) {
            continue;
        }
        if !provider_matches_tags(provider, &prefs.require_tags) {
            continue;
        }
        // Subscription providers (a caller's own plan, reached by a local OAuth
        // login) are explicit-route-only: a `provider:model` route (Strategy 1)
        // or an explicit `only` preference reaches them, but they never join the
        // canonical auto-cascade — so a plain canonical request never silently
        // bills a personal subscription. In particular, a Claude Code
        // subscription is reachable only through an explicit provider-qualified
        // route (including the ingress transform for genuine Claude Code traffic).
        // A bare Claude request therefore reaches the pay-as-you-go provider (or
        // 404), never the subscription.
        if provider_requires_pin(provider) && !prefs.only.contains(provider_id) {
            continue;
        }
        if provider.models.iter().any(|m| m.id == name) {
            chain.push((
                provider_rank(provider, order),
                provider_id.clone(),
                build_targets_for_prefs(config, provider_id, provider, name, prefs, eligible)?,
            ));
        }
    }

    if chain.is_empty() {
        // No `DEFAULT_PROVIDER` fallback — a clean 404.
        return Err(BitrouterError::NotFound(format!(
            "no active provider declares model '{clean}'"
        )));
    }

    // Order the cascade. The primary key is the provider's priority rank
    // (class position in `registry.provider_priority`, or an explicit
    // per-provider `priority`); unclassed providers rank last and so keep the
    // historical alphabetical order among themselves. `Latency` / `Cost` have
    // no metrics source yet, so they fall back to this rank order.
    // Account-expanded targets within one provider keep their build order.
    //
    // Native-protocol preference is a *tie-break only*: a stable tertiary key
    // ranking providers that already serve the inbound protocol natively ahead
    // of those that would translate — but only among candidates the rank +
    // provider-id keys rank equal. Provider id is total within a rank, so this
    // is currently inert; it becomes load-bearing once cost/latency scoring
    // (which can tie) replaces the rank fallback. It never overrides the rank
    // or id order, so priority stays authoritative.
    let inbound = prefs.inbound_protocol.as_ref();
    let serves_inbound_natively = |targets: &[RoutingTarget]| -> bool {
        matches!(inbound, Some(p) if targets.first().is_some_and(|t| &t.api_protocol == p))
    };
    match prefs.sort {
        SortOrder::Alphabetical | SortOrder::Latency | SortOrder::Cost | SortOrder::Throughput => {
            chain.sort_by(|a, b| {
                a.0.cmp(&b.0) // priority rank ascending (lower = preferred)
                    .then_with(|| a.1.cmp(&b.1)) // provider id alphabetical
                    // native-capable (true) sorts first → compare b against a.
                    .then_with(|| serves_inbound_natively(&b.2).cmp(&serves_inbound_natively(&a.2)))
            });
        }
    }
    require_compatible_chain(
        chain.into_iter().flat_map(|(_, _, t)| t).collect(),
        prefs.operation,
    )
}

fn require_compatible_chain(
    chain: Vec<RoutingTarget>,
    operation: ModelOperation,
) -> Result<Vec<RoutingTarget>> {
    if chain.is_empty() && operation == ModelOperation::Decisions {
        return Err(BitrouterError::bad_request(
            "no compatible Decisions target for the selected model",
        ));
    }
    Ok(chain)
}

/// Whether a provider may only be selected explicitly.
///
/// Subscription-backed providers use the caller's personal plan, so a bare
/// canonical selector must never choose one implicitly. Keeping this predicate
/// shared by route resolution and model listing prevents the catalog from
/// advertising a bare selector that routing will reject.
fn provider_requires_pin(provider: &crate::config::ProviderConfig) -> bool {
    if provider
        .registry
        .as_ref()
        .is_some_and(|p| p["billing"] == "subscription")
    {
        return true;
    }
    matches!(
        provider.class,
        Some(
            crate::config::ProviderClass::FirstPartySubscription
                | crate::config::ProviderClass::GatewaySubscription
        )
    )
}

/// The auto-cascade priority rank of a provider (lower = preferred). An
/// explicit [`ProviderConfig::priority`] wins; otherwise the provider's
/// [`class`](crate::config::ProviderConfig::class) is ranked by its position in
/// `order` ([`RegistryConfig::provider_priority`](crate::config::RegistryConfig::provider_priority)).
/// An unclassed provider, or a class absent from `order`, ranks last
/// ([`i32::MAX`]) — so plain configs keep the historical alphabetical order.
fn provider_rank(
    provider: &crate::config::ProviderConfig,
    order: &[crate::config::ProviderClass],
) -> i32 {
    if let Some(p) = provider.priority {
        return p;
    }
    match provider.class {
        Some(class) => order
            .iter()
            .position(|c| *c == class)
            .map_or(i32::MAX, |i| i as i32),
        None => i32::MAX,
    }
}

/// List models for a config (the §5.7 aggregation logic, shared by both tables).
pub fn list_models_for(config: &Config) -> Vec<ModelInfo> {
    // §5.7: an explicit `models:` segment is the source of truth when set.
    if !config.models.is_empty() {
        let mut models = config
            .models
            .iter()
            .map(|(id, vm)| ModelInfo {
                id: id.clone(),
                providers: vm.endpoints.iter().map(|e| e.provider.clone()).collect(),
            })
            .collect::<Vec<_>>();
        models.extend(config.routers.keys().map(|id| ModelInfo {
            id: format!("bitrouter/{id}"),
            providers: Vec::new(),
        }));
        models.sort_by(|left, right| left.id.cmp(&right.id));
        return models;
    }
    // Otherwise: the de-duplicated union of every active provider's routable
    // selectors. Subscription providers are explicit-route-only, so expose a
    // `provider:canonical-model` selector for them instead of placing them
    // behind a bare canonical selector that Strategy 3 intentionally skips.
    let mut by_model: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for (provider_id, provider) in &config.providers {
        if !provider.active {
            continue;
        }
        for model in &provider.models {
            if provider.registry.is_some()
                && crate::gateway::catalog::execution::select(
                    provider,
                    model.provider_model_id.as_deref().unwrap_or(&model.id),
                    true,
                    &RoutingPrefs::default(),
                )
                .is_none()
                && crate::gateway::catalog::execution::select(
                    provider,
                    model.provider_model_id.as_deref().unwrap_or(&model.id),
                    true,
                    &RoutingPrefs {
                        operation: ModelOperation::Decisions,
                        ..Default::default()
                    },
                )
                .is_none()
            {
                continue;
            }
            let selector = if provider_requires_pin(provider) && !model.id.contains(":~native/") {
                format!("{provider_id}:{}", model.id)
            } else {
                model.id.clone()
            };
            by_model
                .entry(selector)
                .or_default()
                .push(provider_id.clone());
        }
    }
    let mut models = by_model
        .into_iter()
        .map(|(id, mut providers)| {
            providers.sort();
            ModelInfo { id, providers }
        })
        .collect::<Vec<_>>();
    models.extend(config.routers.keys().map(|id| ModelInfo {
        id: format!("bitrouter/{id}"),
        providers: Vec::new(),
    }));
    models.sort_by(|left, right| left.id.cmp(&right.id));
    models
}

#[async_trait]
impl RoutingTable for ConfigRoutingTable {
    async fn resolve_model(
        &self,
        model: &str,
    ) -> Result<crate::gateway::pipeline::routing::ModelResolution> {
        let config = self.config.read().unwrap_or_else(|p| p.into_inner());
        let resolution = config.resolve_router(model)?;
        Ok(crate::gateway::pipeline::routing::ModelResolution {
            clean_model: resolution.clean_model,
            prefs: resolution.prefs,
            overrides: resolution.overrides,
            policy: resolution.policy,

            router: resolution.router,
            request_checks: resolution.request_checks,
        })
    }

    async fn route_chain(
        &self,
        model: &str,
        prefs: &RoutingPrefs,
        _caller: &CallerContext,
    ) -> Result<Vec<RoutingTarget>> {
        // The resolution is synchronous; the read guard is dropped before we
        // return (no `.await` is held across it).
        let config = self.config.read().unwrap_or_else(|p| p.into_inner());
        registry_route_result(
            &config,
            model,
            prefs,
            resolve_route_chain(&config, model, prefs),
        )
    }

    async fn route_resolved(
        &self,
        model: &str,
        prefs: &RoutingPrefs,
        _caller: &CallerContext,
    ) -> Result<Vec<RoutingTarget>> {
        let config = self.config.read().unwrap_or_else(|p| p.into_inner());
        config.validate_router_config()?;
        registry_route_result(
            &config,
            model,
            prefs,
            resolve_clean_route_chain(&config, model, prefs),
        )
    }

    fn usage_pricing(&self, _model: &str, target: &RoutingTarget) -> Option<UsagePricing> {
        let config = self.config.read().ok()?;
        retained_usage_pricing(&config, target)
    }

    fn canonical_model_id(&self, model: &str, target: &RoutingTarget) -> Option<String> {
        if let Some(selected) = &target.registry {
            return selected.canonical_id.clone();
        }
        let config = self.config.read().unwrap_or_else(|p| p.into_inner());
        let provider = config.providers.get(&target.provider_name)?;
        provider
            .models
            .iter()
            .find(|candidate| {
                candidate
                    .provider_model_id
                    .as_deref()
                    .unwrap_or(&candidate.id)
                    == target.service_id
            })
            .map(|candidate| candidate.id.clone())
            .or_else(|| Some(model.to_owned()))
    }

    fn list_models(&self) -> Vec<ModelInfo> {
        let config = self.config.read().unwrap_or_else(|p| p.into_inner());
        list_models_for(&config)
    }

    fn model_info(&self, model: &str) -> Option<ModelInfo> {
        self.list_models().into_iter().find(|m| m.id == model)
    }
}

fn registry_route_result(
    config: &Config,
    model: &str,
    prefs: &RoutingPrefs,
    result: Result<Vec<RoutingTarget>>,
) -> Result<Vec<RoutingTarget>> {
    if result.as_ref().is_ok_and(|chain| !chain.is_empty()) {
        return result;
    }
    let clean = config
        .resolve_router(model)
        .map(|r| r.clean_model)
        .unwrap_or_else(|_| model.into());
    let native = bitrouter_registry::selector::decode(&clean).ok().flatten();
    let direct = clean.split_once(':');
    let known = config.providers.iter().any(|(id, provider)| {
        let (filter, wanted, native_only) = if let Some(native) = &native {
            (Some(native.provider.as_str()), native.model.as_str(), true)
        } else if let Some((id, model)) = direct {
            (Some(id), model, false)
        } else {
            (None, clean.as_str(), false)
        };
        filter.is_none_or(|filter| filter == id)
            && provider.registry.as_ref().is_some_and(|raw| {
                if native_only {
                    raw["models"].as_array().is_some_and(|offers| {
                        offers
                            .iter()
                            .any(|offer| offer["provider_model_id"] == wanted)
                    })
                } else {
                    offers(raw, offered_name(config, provider, wanted))
                }
            })
    });
    if known {
        return Err(BitrouterError::bad_request(format!(
            "registry.unsupported_interface: no available interface for model '{clean}' and operation {:?}; verify model availability and request requirements, or upgrade BitRouter/use a supported registry revision",
            prefs.operation
        )));
    }
    result
}

/// Merge `extra`'s knobs additively into `base` (caller prefs refine defaults).
pub(crate) fn merge_prefs(base: &mut RoutingPrefs, extra: &RoutingPrefs) {
    base.operation = extra.operation;
    if extra.registry_requirements.is_some() {
        base.registry_requirements = extra.registry_requirements.clone();
    }
    if extra.sort != SortOrder::default() {
        base.sort = extra.sort;
    }
    for t in &extra.require_tags {
        if !base.require_tags.contains(t) {
            base.require_tags.push(t.clone());
        }
    }
    for p in &extra.only {
        if !base.only.contains(p) {
            base.only.push(p.clone());
        }
    }
    for p in &extra.ignore {
        if !base.ignore.contains(p) {
            base.ignore.push(p.clone());
        }
    }
    for capability in &extra.require_capabilities {
        if !base.require_capabilities.contains(capability) {
            base.require_capabilities.push(*capability);
        }
    }
    // A request fact, not a router preference: carry it through unchanged.
    base.account_bound |= extra.account_bound;
    // Carry the request's inbound protocol so target construction can route natively.
    if extra.inbound_protocol.is_some() {
        base.inbound_protocol = extra.inbound_protocol.clone();
    }
}

/// Whether a configured endpoint matches these published rates. This is
/// applicability only: it never applies a regional price multiplier.
fn matches_pricing_endpoint(
    profile: crate::config::PricingEndpointProfile,
    api_base: &str,
) -> bool {
    let Ok(url) = reqwest::Url::parse(api_base) else {
        return false;
    };
    let host = match profile {
        crate::config::PricingEndpointProfile::OpenaiGlobal => "api.openai.com",
        crate::config::PricingEndpointProfile::OpenaiUs => "us.api.openai.com",
        crate::config::PricingEndpointProfile::OpenaiEurope => "eu.api.openai.com",
    };
    url.scheme() == "https"
        && url.host_str() == Some(host)
        && url.port().is_none_or(|port| port == 443)
        && url.path().trim_end_matches('/') == "/v1"
        && url.query().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parse;
    use bitrouter_ai::types::Capability;

    fn table(yaml: &str) -> ConfigRoutingTable {
        ConfigRoutingTable::from_config(parse(yaml).unwrap())
    }

    #[tokio::test]
    async fn capability_metadata_is_positive_not_an_exhaustive_denylist()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let table = table(
            r#"
providers:
  alpha:
    api_base: https://alpha.example/v1
    api_key: alpha
    models:
      - id: shared
        capabilities: [tools]
  beta:
    api_base: https://beta.example/v1
    api_key: beta
    models:
      - id: shared
        capabilities: [reasoning]
"#,
        );
        let prefs = RoutingPrefs {
            require_capabilities: vec![Capability::Tools],
            ..RoutingPrefs::default()
        };

        let cascade = table
            .route_chain("shared", &prefs, &CallerContext::local())
            .await?;
        assert_eq!(cascade.len(), 2);
        assert_eq!(cascade[0].provider_name, "alpha");
        assert_eq!(cascade[1].provider_name, "beta");
        let direct = table
            .route_chain("beta:shared", &prefs, &CallerContext::local())
            .await?;
        assert_eq!(direct[0].provider_name, "beta");
        Ok(())
    }

    const PROVIDERS: &str = r#"
providers:
  openai:
    api_base: https://api.openai.com/v1
    api_key: k-openai
    models: [{ id: gpt-5 }, { id: shared-model }]
  anthropic:
    api_base: https://api.anthropic.com/v1
    api_key: k-anthropic
    models: [{ id: claude-sonnet-4-6 }, { id: shared-model }]
"#;

    #[tokio::test]
    async fn strategy_1_provider_prefix_routes_direct() {
        let t = table(PROVIDERS);
        let chain = t
            .route_chain(
                "openai:gpt-5",
                &RoutingPrefs::default(),
                &CallerContext::local(),
            )
            .await
            .unwrap();
        assert_eq!(chain.len(), 1, "provider:model is a length-1 chain");
        assert_eq!(chain[0].provider_name, "openai");
        assert_eq!(chain[0].service_id, "gpt-5");
    }

    #[tokio::test]
    async fn resolved_provider_model_preserves_its_literal_name() {
        let t = table(
            r#"providers:
  vendor:
    api_base: https://vendor.example/v1
    api_key: k
    models: [{ id: free }]
"#,
        );

        let chain = t
            .route_resolved(
                "vendor:free",
                &RoutingPrefs::default(),
                &CallerContext::local(),
            )
            .await
            .unwrap();

        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].provider_name, "vendor");
        assert_eq!(chain[0].service_id, "free");
    }

    #[tokio::test]
    async fn strategy_3_bare_name_auto_cascades_alphabetically() {
        let t = table(PROVIDERS);
        // `shared-model` is declared by both providers — auto-cascade builds a
        // fallback chain, ordered alphabetically by provider name.
        let chain = t
            .route_chain(
                "shared-model",
                &RoutingPrefs::default(),
                &CallerContext::local(),
            )
            .await
            .unwrap();
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[0].provider_name, "anthropic");
        assert_eq!(chain[1].provider_name, "openai");
    }

    // `shared-model` is served by a pay-as-you-go provider (`anthropic`,
    // first-party-api) and a subscription provider (`claude-code`,
    // first-party-subscription). The subscription must stay out of the
    // auto-cascade.
    const SUBSCRIPTION_CASCADE: &str = r#"
providers:
  anthropic:
    api_base: https://api.anthropic.com/v1
    api_key: k-anthropic
    class: first-party-api
    models: [{ id: shared-model }]
  claude-code:
    api_base: https://api.anthropic.com/v1
    api_key: k-cc
    class: first-party-subscription
    models: [{ id: shared-model }]
"#;

    #[tokio::test]
    async fn strategy_3_excludes_subscription_providers_from_cascade() {
        // A bare canonical request must NOT cascade onto the subscription
        // provider — only the pay-as-you-go one answers.
        let t = table(SUBSCRIPTION_CASCADE);
        let chain = t
            .route_chain(
                "shared-model",
                &RoutingPrefs::default(),
                &CallerContext::local(),
            )
            .await
            .unwrap();
        let order: Vec<&str> = chain.iter().map(|h| h.provider_name.as_str()).collect();
        assert_eq!(
            order,
            vec!["anthropic"],
            "a subscription provider must not join the canonical auto-cascade"
        );
    }

    #[tokio::test]
    async fn subscription_provider_reachable_by_explicit_route_and_only() {
        let t = table(SUBSCRIPTION_CASCADE);
        // Strategy-1 `provider:model` reaches it directly (the transform's path).
        let direct = t
            .route_chain(
                "claude-code:shared-model",
                &RoutingPrefs::default(),
                &CallerContext::local(),
            )
            .await
            .unwrap();
        assert_eq!(
            direct
                .iter()
                .map(|h| h.provider_name.as_str())
                .collect::<Vec<_>>(),
            vec!["claude-code"]
        );
        // An explicit `only` preference also reaches it in the cascade.
        let only = RoutingPrefs {
            only: vec!["claude-code".to_string()],
            ..Default::default()
        };
        let chain = t
            .route_chain("shared-model", &only, &CallerContext::local())
            .await
            .unwrap();
        assert_eq!(
            chain
                .iter()
                .map(|h| h.provider_name.as_str())
                .collect::<Vec<_>>(),
            vec!["claude-code"]
        );
    }

    #[tokio::test]
    async fn model_catalog_exposes_only_selectors_that_route() -> crate::gateway::error::Result<()>
    {
        let t = table(SUBSCRIPTION_CASCADE);
        let models = t.list_models();

        assert_eq!(
            models,
            vec![
                ModelInfo {
                    id: "claude-code:shared-model".to_string(),
                    providers: vec!["claude-code".to_string()],
                },
                ModelInfo {
                    id: "shared-model".to_string(),
                    providers: vec!["anthropic".to_string()],
                },
            ],
            "the bare selector must not claim an explicit-only provider"
        );

        for model in models {
            let chain = t
                .route_chain(&model.id, &RoutingPrefs::default(), &CallerContext::local())
                .await?;
            assert_eq!(
                chain
                    .iter()
                    .map(|target| target.provider_name.as_str())
                    .collect::<Vec<_>>(),
                model
                    .providers
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>(),
                "listed selector {} must preview to its advertised chain",
                model.id
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn subscription_selector_keeps_canonical_id_and_maps_native_id()
    -> crate::gateway::error::Result<()> {
        let t = table(
            r#"
providers:
  openai-codex:
    api_base: https://chatgpt.com/backend-api/codex
    api_key: subscription
    class: first-party-subscription
    models:
      - id: openai/gpt-5.6-sol
        provider_model_id: gpt-5.6-sol
"#,
        );
        let models = t.list_models();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "openai-codex:openai/gpt-5.6-sol");

        let chain = t
            .route_chain(
                &models[0].id,
                &RoutingPrefs::default(),
                &CallerContext::local(),
            )
            .await?;
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].provider_name, "openai-codex");
        assert_eq!(chain[0].service_id, "gpt-5.6-sol");
        Ok(())
    }

    #[tokio::test]
    async fn strategy_2_virtual_model_beats_auto_cascade() {
        // `shared-model` is also defined as an explicit virtual model — the
        // explicit definition wins over Strategy-3 auto-cascade.
        let yaml = format!(
            "{PROVIDERS}\nmodels:\n  shared-model:\n    strategy: priority\n    \
             endpoints:\n      - {{ provider: openai, service_id: gpt-5 }}\n"
        );
        let t = table(&yaml);
        let chain = t
            .route_chain(
                "shared-model",
                &RoutingPrefs::default(),
                &CallerContext::local(),
            )
            .await
            .unwrap();
        assert_eq!(chain.len(), 1, "virtual model's explicit endpoints win");
        assert_eq!(chain[0].provider_name, "openai");
        assert_eq!(chain[0].service_id, "gpt-5");
    }

    // A virtual model whose endpoints are declared in *non-alphabetical*
    // provider order, so `priority` (declared order) and `cascade`
    // (alphabetical re-sort) produce observably different chains.
    const VIRTUAL_OUT_OF_ORDER: &str = r#"
providers:
  alpha:
    api_base: https://alpha.example/v1
    api_key: k-alpha
    models: [{ id: backend-a }]
  zeta:
    api_base: https://zeta.example/v1
    api_key: k-zeta
    models: [{ id: backend-z }]
models:
  combo:
    strategy: STRATEGY
    endpoints:
      - { provider: zeta, service_id: backend-z }
      - { provider: alpha, service_id: backend-a }
"#;

    #[tokio::test]
    async fn strategy_2_priority_keeps_declared_endpoint_order() {
        // `priority` is authoritative: the chain is exactly the declared
        // order (zeta, then alpha), regardless of provider-name ordering.
        let t = table(&VIRTUAL_OUT_OF_ORDER.replace("STRATEGY", "priority"));
        let chain = t
            .route_chain("combo", &RoutingPrefs::default(), &CallerContext::local())
            .await
            .unwrap();
        let order: Vec<&str> = chain.iter().map(|h| h.provider_name.as_str()).collect();
        assert_eq!(order, vec!["zeta", "alpha"], "declared order preserved");
    }

    #[tokio::test]
    async fn strategy_2_cascade_reorders_endpoints_by_sort() {
        // `cascade` treats the endpoints as a candidate set and applies the
        // cascade ordering (alphabetical-by-provider today) — flipping the
        // declared (zeta, alpha) into (alpha, zeta). Same config, different
        // strategy, provably different chain.
        let t = table(&VIRTUAL_OUT_OF_ORDER.replace("STRATEGY", "cascade"));
        let chain = t
            .route_chain("combo", &RoutingPrefs::default(), &CallerContext::local())
            .await
            .unwrap();
        let order: Vec<&str> = chain.iter().map(|h| h.provider_name.as_str()).collect();
        assert_eq!(order, vec!["alpha", "zeta"], "cascade re-sorts the chain");
    }

    #[tokio::test]
    async fn strategy_2_priority_ignores_routing_prefs_filters() {
        // The declared priority order is authoritative: an `ignore` pref must
        // NOT prune a `priority` virtual model's endpoints (contrast the
        // cascade test below).
        let t = table(&VIRTUAL_OUT_OF_ORDER.replace("STRATEGY", "priority"));
        let prefs = RoutingPrefs {
            ignore: vec!["zeta".to_string()],
            ..Default::default()
        };
        let chain = t
            .route_chain("combo", &prefs, &CallerContext::local())
            .await
            .unwrap();
        let order: Vec<&str> = chain.iter().map(|h| h.provider_name.as_str()).collect();
        assert_eq!(
            order,
            vec!["zeta", "alpha"],
            "priority is authoritative — ignore pref has no effect"
        );
    }

    #[tokio::test]
    async fn strategy_2_cascade_honors_ignore_pref() {
        // Under `cascade` the endpoints are an unordered candidate set, so an
        // `ignore` pref drops the matching endpoint from the chain.
        let t = table(&VIRTUAL_OUT_OF_ORDER.replace("STRATEGY", "cascade"));
        let prefs = RoutingPrefs {
            ignore: vec!["zeta".to_string()],
            ..Default::default()
        };
        let chain = t
            .route_chain("combo", &prefs, &CallerContext::local())
            .await
            .unwrap();
        let order: Vec<&str> = chain.iter().map(|h| h.provider_name.as_str()).collect();
        assert_eq!(order, vec!["alpha"], "cascade drops the ignored endpoint");
    }

    // `combo` over a tagged `alpha` (paid) and an untagged `zeta`, so a
    // `require_tags=[paid]` pref can prove cascade filters on tags while
    // priority does not.
    const VIRTUAL_TAGGED: &str = r#"
providers:
  alpha:
    api_base: https://alpha.example/v1
    api_key: k-alpha
    tags: [paid]
    models: [{ id: backend-a }]
  zeta:
    api_base: https://zeta.example/v1
    api_key: k-zeta
    models: [{ id: backend-z }]
models:
  combo:
    strategy: STRATEGY
    endpoints:
      - { provider: zeta, service_id: backend-z }
      - { provider: alpha, service_id: backend-a }
"#;

    #[tokio::test]
    async fn strategy_2_cascade_honors_require_tags() {
        // Cascade's filter set matches Strategy-3, which includes
        // `require_tags`: the untagged `zeta` endpoint is dropped.
        let t = table(&VIRTUAL_TAGGED.replace("STRATEGY", "cascade"));
        let prefs = RoutingPrefs {
            require_tags: vec!["paid".to_string()],
            ..Default::default()
        };
        let chain = t
            .route_chain("combo", &prefs, &CallerContext::local())
            .await
            .unwrap();
        let order: Vec<&str> = chain.iter().map(|h| h.provider_name.as_str()).collect();
        assert_eq!(
            order,
            vec!["alpha"],
            "cascade drops the endpoint whose provider lacks the required tag"
        );
    }

    #[tokio::test]
    async fn strategy_2_priority_ignores_require_tags() {
        // `priority` is authoritative — `require_tags` must not prune it.
        let t = table(&VIRTUAL_TAGGED.replace("STRATEGY", "priority"));
        let prefs = RoutingPrefs {
            require_tags: vec!["paid".to_string()],
            ..Default::default()
        };
        let chain = t
            .route_chain("combo", &prefs, &CallerContext::local())
            .await
            .unwrap();
        let order: Vec<&str> = chain.iter().map(|h| h.provider_name.as_str()).collect();
        assert_eq!(
            order,
            vec!["zeta", "alpha"],
            "priority is authoritative — require_tags has no effect"
        );
    }

    #[tokio::test]
    async fn strategy_2_defaults_to_priority_order() {
        // No explicit `strategy:` ⇒ Priority ⇒ declared order. Guards the
        // backward-compat default for pre-existing configs.
        let yaml = VIRTUAL_OUT_OF_ORDER
            .replace("    strategy: STRATEGY\n", "")
            .to_string();
        let t = table(&yaml);
        let chain = t
            .route_chain("combo", &RoutingPrefs::default(), &CallerContext::local())
            .await
            .unwrap();
        let order: Vec<&str> = chain.iter().map(|h| h.provider_name.as_str()).collect();
        assert_eq!(order, vec!["zeta", "alpha"], "default strategy = priority");
    }

    #[tokio::test]
    async fn no_default_provider_fallback_unknown_model_is_404() {
        let t = table(PROVIDERS);
        // v0 had a hardcoded `DEFAULT_PROVIDER = "bitrouter"` fallback. v1 does
        // not — a model no provider declares is a clean 404.
        let err = t
            .route_chain(
                "totally-unknown-model",
                &RoutingPrefs::default(),
                &CallerContext::local(),
            )
            .await
            .unwrap_err();
        assert_eq!(err.status(), 404);
    }

    #[tokio::test]
    async fn require_tags_filters_the_cascade() {
        let yaml = r#"
providers:
  paid-provider:
    api_base: https://paid.example/v1
    api_key: k1
    tags: [paid]
    models: [{ id: m1 }]
  free-provider:
    api_base: https://free.example/v1
    api_key: k2
    tags: [free]
    models: [{ id: m1 }]
"#;
        let t = table(yaml);
        let prefs = RoutingPrefs {
            require_tags: vec!["paid".to_string()],
            ..Default::default()
        };
        let chain = t
            .route_chain("m1", &prefs, &CallerContext::local())
            .await
            .unwrap();
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].provider_name, "paid-provider");
    }

    #[tokio::test]
    async fn inactive_provider_is_skipped() {
        let yaml = r#"
providers:
  on:
    api_base: https://on.example/v1
    api_key: k1
    models: [{ id: m1 }]
  off:
    api_base: https://off.example/v1
    api_key: k2
    active: false
    models: [{ id: m1 }]
"#;
        let t = table(yaml);
        let chain = t
            .route_chain("m1", &RoutingPrefs::default(), &CallerContext::local())
            .await
            .unwrap();
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].provider_name, "on");
    }

    #[tokio::test]
    async fn list_models_unions_provider_models() {
        let t = table(PROVIDERS);
        let models = t.list_models();
        let ids: Vec<_> = models.iter().map(|m| m.id.as_str()).collect();
        assert!(ids.contains(&"gpt-5"));
        assert!(ids.contains(&"shared-model"));
        // `shared-model` is offered by both providers
        let shared = models.iter().find(|m| m.id == "shared-model").unwrap();
        assert_eq!(shared.providers.len(), 2);
    }

    #[tokio::test]
    async fn named_router_routes_and_remains_visible_with_explicit_models()
    -> crate::gateway::error::Result<()> {
        let config = parse(
            r#"
providers:
  alpha:
    api_base: https://alpha.example/v1
    api_key: k
    models: [{ id: backend }]
models:
  stable:
    endpoints: [{ provider: alpha, service_id: backend }]
routers:
  project:
    selection:
      kind: model
      model: stable
"#,
        )?;
        let table = ConfigRoutingTable::from_config(config);

        let models = table.list_models();
        assert!(models.iter().any(|model| model.id == "stable"));
        assert!(models.iter().any(|model| model.id == "bitrouter/project"));

        let resolution = table.resolve_model("bitrouter/project").await?;
        assert_eq!(resolution.clean_model, "stable");
        let identity = resolution
            .router
            .ok_or_else(|| BitrouterError::internal("router identity was not resolved"))?;
        assert_eq!(identity.router_id, "project");

        let chain = table
            .route_chain(
                "bitrouter/project",
                &RoutingPrefs::default(),
                &CallerContext::local(),
            )
            .await?;
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].provider_name, "alpha");
        assert_eq!(chain[0].service_id, "backend");
        Ok(())
    }

    #[tokio::test]
    async fn first_resolution_rejects_invalid_direct_config_mutation()
    -> crate::gateway::error::Result<()> {
        let mut config = Config::default();
        config.routers.insert(
            "Bad".into(),
            crate::config::router::RouterConfig {
                selection: crate::config::router::RouterSelection::Model {
                    model: "vendor:base".into(),
                    routing: crate::config::router::RoutingConfig::default(),
                },
                defaults: crate::config::router::RouterDefaults::default(),
                checks: crate::config::router::RouterChecks::default(),
            },
        );
        let table = ConfigRoutingTable::from_config(config);

        let error = table
            .resolve_model("bitrouter/Bad")
            .await
            .err()
            .ok_or_else(|| BitrouterError::internal("invalid direct config was resolved"))?;
        assert!(error.to_string().contains("invalid router id"));
        Ok(())
    }

    #[tokio::test]
    async fn named_router_routing_flows_into_cascade() {
        // `@careful` requires the `paid` tag — only paid providers enter the chain.
        let yaml = r#"
providers:
  paid:
    api_base: https://paid.example/v1
    api_key: k1
    tags: [paid]
    models: [{ id: gpt-5 }]
  unpaid:
    api_base: https://unpaid.example/v1
    api_key: k2
    models: [{ id: gpt-5 }]
routers:
  careful:
    selection:
      kind: model
      model: gpt-5
      routing: { require_tags: [paid] }
"#;
        let t = table(yaml);
        let chain = t
            .route_chain(
                "bitrouter/careful",
                &RoutingPrefs::default(),
                &CallerContext::local(),
            )
            .await
            .unwrap();
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].provider_name, "paid");
    }

    // ===== multi-account provider =====

    const TWO_ACCOUNTS: &str = r#"
providers:
  opencode-go:
    api_base: https://opencode.ai/zen/go/v1
    models: [{ id: glm-5.1 }]
    accounts:
      - { api_key: key-a, label: sub-a }
      - { api_key: key-b, label: sub-b }
"#;

    #[tokio::test]
    async fn multi_account_expands_into_one_target_per_account() {
        // A provider:model route to a 2-account provider yields a
        // 2-target chain — execute_with_fallback walks it as failover.
        let t = table(TWO_ACCOUNTS);
        let chain = t
            .route_chain(
                "opencode-go:glm-5.1",
                &RoutingPrefs::default(),
                &CallerContext::local(),
            )
            .await
            .unwrap();
        assert_eq!(chain.len(), 2, "one target per account");
        // failover (the default) keeps declared order.
        assert_eq!(chain[0].api_key, "key-a");
        assert_eq!(chain[0].account_label.as_deref(), Some("sub-a"));
        assert_eq!(chain[1].api_key, "key-b");
        assert_eq!(chain[1].account_label.as_deref(), Some("sub-b"));
        // every target keeps the provider identity + service id.
        for hop in &chain {
            assert_eq!(hop.provider_name, "opencode-go");
            assert_eq!(hop.service_id, "glm-5.1");
            assert_eq!(hop.api_base, "https://opencode.ai/zen/go/v1");
        }
    }

    #[tokio::test]
    async fn single_credential_provider_still_yields_one_target() {
        // Regression: a provider with no `accounts:` is unchanged — one
        // target, `account_label` is None.
        let t = table(PROVIDERS);
        let chain = t
            .route_chain(
                "openai:gpt-5",
                &RoutingPrefs::default(),
                &CallerContext::local(),
            )
            .await
            .unwrap();
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].api_key, "k-openai");
        assert!(chain[0].account_label.is_none());
    }

    #[tokio::test]
    async fn balance_strategy_keeps_every_account_in_the_chain() {
        // `balance` rotates the primary; the chain still contains all
        // accounts (the rest are that request's failover targets).
        let yaml = r#"
providers:
  opencode-go:
    api_base: https://opencode.ai/zen/go/v1
    models: [{ id: glm-5.1 }]
    account_strategy: balance
    accounts:
      - { api_key: key-a }
      - { api_key: key-b }
"#;
        let t = table(yaml);
        let chain = t
            .route_chain(
                "opencode-go:glm-5.1",
                &RoutingPrefs::default(),
                &CallerContext::local(),
            )
            .await
            .unwrap();
        assert_eq!(chain.len(), 2);
        let keys: std::collections::HashSet<&str> =
            chain.iter().map(|t| t.api_key.as_str()).collect();
        assert_eq!(
            keys,
            ["key-a", "key-b"].into_iter().collect(),
            "both accounts present regardless of rotation"
        );
        // unlabelled accounts get a positional `account-<n>` label.
        for hop in &chain {
            assert!(
                hop.account_label
                    .as_deref()
                    .is_some_and(|l| l.starts_with("account-")),
                "default label: {:?}",
                hop.account_label
            );
        }
    }

    #[tokio::test]
    async fn provider_file_reference_refuses_balance_and_keeps_failover_order() -> Result<()> {
        // A provider file reference resolves only at the account that issued
        // it: `failover` serves it from the first declared account, while a
        // rotating `balance` primary is refused.
        let prefs = RoutingPrefs {
            account_bound: true,
            ..Default::default()
        };
        let accounts = r#"
    accounts:
      - { label: first, api_key: key-a }
      - { label: second, api_key: key-b }
"#;
        let failover = table(&format!(
            "providers:\n  openai:\n    api_base: https://api.openai.com/v1\n    models: [{{ id: gpt-5 }}]{accounts}"
        ));
        for _ in 0..2 {
            let chain = failover
                .route_chain("openai:gpt-5", &prefs, &CallerContext::local())
                .await?;
            assert_eq!(chain[0].account_label.as_deref(), Some("first"));
        }
        let balance = table(&format!(
            "providers:\n  openai:\n    api_base: https://api.openai.com/v1\n    models: [{{ id: gpt-5 }}]\n    account_strategy: balance{accounts}"
        ));
        assert!(
            balance
                .route_chain("openai:gpt-5", &prefs, &CallerContext::local())
                .await
                .is_err()
        );
        assert_eq!(
            balance
                .route_chain(
                    "openai:gpt-5",
                    &RoutingPrefs::default(),
                    &CallerContext::local()
                )
                .await?
                .len(),
            2
        );
        Ok(())
    }

    #[tokio::test]
    async fn balance_strategy_rotates_the_primary_round_robin() {
        // The whole point of `balance` — consecutive requests must not
        // all land on the same primary account. Use a provider id
        // unique to this test so the round-robin counter starts clean.
        let yaml = r#"
providers:
  bal-rr-provider:
    api_base: https://example.invalid/v1
    models: [{ id: m }]
    account_strategy: balance
    accounts:
      - { api_key: key-a, label: a }
      - { api_key: key-b, label: b }
"#;
        let t = table(yaml);
        let mut primaries = Vec::new();
        for _ in 0..4 {
            let chain = t
                .route_chain(
                    "bal-rr-provider:m",
                    &RoutingPrefs::default(),
                    &CallerContext::local(),
                )
                .await
                .unwrap();
            primaries.push(chain[0].account_label.clone().unwrap());
        }
        // Round-robin over 2 accounts → strict a, b, a, b.
        assert_eq!(primaries, vec!["a", "b", "a", "b"], "round-robin rotation");
    }

    #[tokio::test]
    async fn account_api_base_override_wins_over_provider_base() {
        // A per-account `api_base` covers multi-region / multi-org
        // setups; an empty one inherits the provider base.
        let yaml = r#"
providers:
  acme:
    api_base: https://default.example/v1
    models: [{ id: m1 }]
    accounts:
      - { api_key: key-a, api_base: "https://us.example/v1" }
      - { api_key: key-b }
"#;
        let t = table(yaml);
        let chain = t
            .route_chain("acme:m1", &RoutingPrefs::default(), &CallerContext::local())
            .await
            .unwrap();
        assert_eq!(chain[0].api_base, "https://us.example/v1");
        assert_eq!(chain[1].api_base, "https://default.example/v1");
    }

    #[tokio::test]
    async fn auto_cascade_expands_accounts_in_place() {
        // `shared` is declared by a single-credential provider and a
        // 2-account provider — the cascade is provider-ordered, and the
        // multi-account provider contributes both of its accounts.
        let yaml = r#"
providers:
  alpha:
    api_base: https://alpha.example/v1
    api_key: k-alpha
    models: [{ id: shared }]
  zeta:
    api_base: https://zeta.example/v1
    models: [{ id: shared }]
    accounts:
      - { api_key: z1 }
      - { api_key: z2 }
"#;
        let t = table(yaml);
        let chain = t
            .route_chain("shared", &RoutingPrefs::default(), &CallerContext::local())
            .await
            .unwrap();
        assert_eq!(chain.len(), 3, "alpha + zeta×2");
        assert_eq!(chain[0].provider_name, "alpha");
        assert_eq!(chain[1].provider_name, "zeta");
        assert_eq!(chain[2].provider_name, "zeta");
        assert_eq!(chain[1].api_key, "z1");
        assert_eq!(chain[2].api_key, "z2");
    }

    // ===== protocol-native routing =====

    // Case 1: one provider serving its model over several protocols, with a
    // per-protocol endpoint for the Anthropic Messages path.
    const MULTI_PROTOCOL: &str = r#"
providers:
  minimax:
    api_base: https://api.minimax.io/v1
    api_key: k-mm
    api_protocol:
      - "*": [chat_completions, responses, messages]
    protocol_endpoints:
      messages: https://api.minimax.io/anthropic/v1
    models: [{ id: MiniMax-M2 }]
"#;

    /// Routing prefs carrying an inbound protocol, the rest default.
    fn prefs_inbound(p: ApiProtocol) -> RoutingPrefs {
        RoutingPrefs {
            inbound_protocol: Some(p),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn native_routing_picks_inbound_protocol_over_per_protocol_endpoint() {
        // Inbound Messages → the upstream supports it → route Messages
        // natively, over the per-protocol /anthropic endpoint.
        let t = table(MULTI_PROTOCOL);
        let chain = t
            .route_chain(
                "minimax:MiniMax-M2",
                &prefs_inbound(ApiProtocol::Messages),
                &CallerContext::local(),
            )
            .await
            .unwrap();
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].api_protocol, ApiProtocol::Messages);
        assert_eq!(chain[0].api_base, "https://api.minimax.io/anthropic/v1");
    }

    #[tokio::test]
    async fn native_routing_picks_supported_non_head_protocol() {
        // Inbound Responses is supported but not the head; native preference
        // still selects it, at the provider's default base (no endpoint set).
        let t = table(MULTI_PROTOCOL);
        let chain = t
            .route_chain(
                "minimax:MiniMax-M2",
                &prefs_inbound(ApiProtocol::Responses),
                &CallerContext::local(),
            )
            .await
            .unwrap();
        assert_eq!(chain[0].api_protocol, ApiProtocol::Responses);
        assert_eq!(chain[0].api_base, "https://api.minimax.io/v1");
    }

    #[tokio::test]
    async fn no_inbound_protocol_uses_default_head() {
        // Today's default path: no inbound protocol → the preferred head at the
        // provider base. Guards the backward-compatible behaviour.
        let t = table(MULTI_PROTOCOL);
        let chain = t
            .route_chain(
                "minimax:MiniMax-M2",
                &RoutingPrefs::default(),
                &CallerContext::local(),
            )
            .await
            .unwrap();
        assert_eq!(chain[0].api_protocol, ApiProtocol::ChatCompletions);
        assert_eq!(chain[0].api_base, "https://api.minimax.io/v1");
    }

    #[tokio::test]
    async fn native_preference_does_not_reorder_the_cascade() {
        // `shared-model` is served by anthropic (messages-native, by host
        // inference) and openai (chat). Even with inbound Messages, the primary
        // alphabetical order is authoritative — anthropic, then openai — proving
        // native preference is a tie-break that never changes which upstream is
        // chosen. Each target still gets its own per-target protocol.
        let t = table(PROVIDERS);
        let chain = t
            .route_chain(
                "shared-model",
                &prefs_inbound(ApiProtocol::Messages),
                &CallerContext::local(),
            )
            .await
            .unwrap();
        assert_eq!(chain.len(), 2);
        assert_eq!(chain[0].provider_name, "anthropic");
        assert_eq!(chain[1].provider_name, "openai");
        // anthropic serves Messages natively; openai (host-inferred chat) does
        // not support Messages → its configured head.
        assert_eq!(chain[0].api_protocol, ApiProtocol::Messages);
        assert_eq!(chain[1].api_protocol, ApiProtocol::ChatCompletions);
    }

    #[tokio::test]
    async fn native_routing_applies_through_a_virtual_model() {
        // Strategy 2: a `models:` virtual model whose endpoint is a
        // multi-protocol provider still routes each target natively.
        let yaml = r#"
providers:
  minimax:
    api_base: https://api.minimax.io/v1
    api_key: k-mm
    api_protocol:
      - "*": [chat_completions, messages]
    models: [{ id: MiniMax-M2 }]
models:
  combo:
    endpoints:
      - { provider: minimax, service_id: MiniMax-M2 }
"#;
        let t = table(yaml);
        let chain = t
            .route_chain(
                "combo",
                &prefs_inbound(ApiProtocol::Messages),
                &CallerContext::local(),
            )
            .await
            .unwrap();
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].provider_name, "minimax");
        assert_eq!(chain[0].api_protocol, ApiProtocol::Messages);
    }

    #[tokio::test]
    async fn inbound_protocol_survives_named_router_resolution() {
        // Merging the named router's preferences preserves the request's inbound protocol.
        let yaml = r#"
providers:
  minimax:
    api_base: https://api.minimax.io/v1
    api_key: k-mm
    api_protocol:
      - "*": [chat_completions, messages]
    models: [{ id: MiniMax-M2 }]
routers:
  pick:
    selection:
      kind: model
      model: MiniMax-M2
"#;
        let t = table(yaml);
        let chain = t
            .route_chain(
                "bitrouter/pick",
                &prefs_inbound(ApiProtocol::Messages),
                &CallerContext::local(),
            )
            .await
            .unwrap();
        assert_eq!(chain[0].provider_name, "minimax");
        assert_eq!(chain[0].api_protocol, ApiProtocol::Messages);
    }

    #[tokio::test]
    async fn account_base_wins_over_per_protocol_endpoint() {
        // Per-target precedence in the multi-account branch: an account that
        // pins its own base keeps it (multi-region); an account without one
        // gets the per-protocol endpoint for the natively-selected protocol.
        let yaml = r#"
providers:
  mm:
    api_base: https://api.minimax.io/v1
    api_protocol:
      - "*": [chat_completions, messages]
    protocol_endpoints:
      messages: https://api.minimax.io/anthropic/v1
    models: [{ id: m }]
    accounts:
      - { api_key: k-pinned, label: pinned, api_base: "https://eu.minimax.io/v1" }
      - { api_key: k-default, label: default }
"#;
        let t = table(yaml);
        let chain = t
            .route_chain(
                "mm:m",
                &prefs_inbound(ApiProtocol::Messages),
                &CallerContext::local(),
            )
            .await
            .unwrap();
        assert_eq!(chain.len(), 2);
        // Both serve the inbound protocol natively.
        assert!(
            chain
                .iter()
                .all(|h| h.api_protocol == ApiProtocol::Messages)
        );
        let pinned = chain
            .iter()
            .find(|h| h.account_label.as_deref() == Some("pinned"))
            .unwrap();
        let default = chain
            .iter()
            .find(|h| h.account_label.as_deref() == Some("default"))
            .unwrap();
        // Pinned account keeps its own base, ignoring the per-protocol endpoint.
        assert_eq!(pinned.api_base, "https://eu.minimax.io/v1");
        // Account without a base gets the per-protocol /anthropic endpoint.
        assert_eq!(default.api_base, "https://api.minimax.io/anthropic/v1");
    }

    // Two providers serving one model, classed so the higher-priority class is
    // the *alphabetically later* provider — proving the rank, not the name,
    // drives the order.
    const CLASSED: &str = r#"
providers:
  aardvark:
    api_base: https://aardvark.example/v1
    api_key: k-a
    class: third-party-api
    models: [{ id: shared }]
  zebra:
    api_base: https://zebra.example/v1
    api_key: k-z
    class: first-party-api
    models: [{ id: shared }]
"#;

    #[tokio::test]
    async fn strategy_3_orders_by_provider_class_then_name() {
        let t = table(CLASSED);
        let chain = t
            .route_chain("shared", &RoutingPrefs::default(), &CallerContext::local())
            .await
            .unwrap();
        let order: Vec<&str> = chain.iter().map(|h| h.provider_name.as_str()).collect();
        // first-party-api (rank 2) outranks third-party-api (rank 4), so `zebra`
        // leads despite sorting alphabetically after `aardvark`.
        assert_eq!(order, vec!["zebra", "aardvark"]);
    }

    #[tokio::test]
    async fn strategy_3_explicit_priority_overrides_class() {
        // `aardvark` keeps its low-priority class but pins an explicit priority
        // ahead of `zebra`'s class rank — the override wins.
        let yaml = CLASSED.replace(
            "    class: third-party-api\n",
            "    class: third-party-api\n    priority: -1\n",
        );
        let t = table(&yaml);
        let chain = t
            .route_chain("shared", &RoutingPrefs::default(), &CallerContext::local())
            .await
            .unwrap();
        let order: Vec<&str> = chain.iter().map(|h| h.provider_name.as_str()).collect();
        assert_eq!(order, vec!["aardvark", "zebra"]);
    }

    #[tokio::test]
    async fn strategy_3_unclassed_provider_ranks_after_classed() {
        // Add an unclassed provider; it must sort last (rank i32::MAX) even
        // though its name (`mid`) sorts between the two classed ones.
        let yaml = format!(
            "{CLASSED}  mid:\n    api_base: https://mid.example/v1\n    \
             api_key: k-m\n    models: [{{ id: shared }}]\n"
        );
        let t = table(&yaml);
        let chain = t
            .route_chain("shared", &RoutingPrefs::default(), &CallerContext::local())
            .await
            .unwrap();
        let order: Vec<&str> = chain.iter().map(|h| h.provider_name.as_str()).collect();
        assert_eq!(order, vec!["zebra", "aardvark", "mid"]);
    }

    #[tokio::test]
    async fn canonical_id_routes_to_provider_model_id() {
        // A registry-style provider: the requested canonical id is the match
        // key, but the upstream `provider_model_id` is what's dispatched.
        let yaml = r#"
providers:
  anthropic:
    api_base: https://api.anthropic.com/v1
    api_key: k
    models:
      - { id: "anthropic/claude-sonnet-4.6", provider_model_id: claude-sonnet-4-6 }
"#;
        let t = table(yaml);
        let chain = t
            .route_chain(
                "anthropic/claude-sonnet-4.6",
                &RoutingPrefs::default(),
                &CallerContext::local(),
            )
            .await
            .unwrap();
        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].provider_name, "anthropic");
        // Dispatched against the upstream id, not the canonical match key.
        assert_eq!(chain[0].service_id, "claude-sonnet-4-6");
        assert_eq!(
            t.canonical_model_id("anthropic/claude-sonnet-4.6", &chain[0])
                .as_deref(),
            Some("anthropic/claude-sonnet-4.6")
        );
    }

    #[tokio::test]
    async fn explicit_upstream_id_reuses_registry_model_protocol()
    -> crate::gateway::error::Result<()> {
        let yaml = r#"
providers:
  openai-codex:
    api_base: https://chatgpt.com/backend-api/codex
    models:
      - id: openai/gpt-5.6-sol
        provider_model_id: gpt-5.6-sol
        api_protocol: responses
"#;

        let chain = table(yaml)
            .route_chain(
                "openai-codex:gpt-5.6-sol",
                &RoutingPrefs::default(),
                &CallerContext::local(),
            )
            .await?;

        assert_eq!(chain.len(), 1);
        assert_eq!(chain[0].service_id, "gpt-5.6-sol");
        assert_eq!(chain[0].api_protocol, ApiProtocol::Responses);
        Ok(())
    }

    #[tokio::test]
    async fn model_chat_compatibility_reaches_routing_target() {
        let yaml = r#"
providers:
  openai:
    api_base: https://api.openai.com/v1
    api_key: k
    models:
      - id: openai/gpt-5.5
        provider_model_id: gpt-5.5
        compatibility:
          chat_completions:
            token_limit_field: max_completion_tokens
            supports_store: false
            supports_stream_options: false
"#;
        let chain = table(yaml)
            .route_chain(
                "openai/gpt-5.5",
                &RoutingPrefs::default(),
                &CallerContext::local(),
            )
            .await
            .unwrap();
        assert_eq!(
            chain[0].chat_token_limit_field,
            Some(bitrouter_ai::types::ChatTokenLimitField::MaxCompletionTokens)
        );
        assert_eq!(chain[0].chat_supports_store, Some(false));
        assert_eq!(chain[0].chat_supports_stream_options, Some(false));
    }

    #[tokio::test]
    async fn explicit_prefix_target_compatibility_reaches_each_account() -> Result<()> {
        let yaml = r#"
providers:
  fixture:
    api_base: https://example.invalid/beta
    api_key: k
    accounts:
      - label: first
        api_key: first-key
      - label: second
        api_key: second-key
    models:
      - id: fixture/model
        compatibility:
          chat_completions:
            supports_prefix_completion: true
"#;
        let chain = table(yaml)
            .route_chain(
                "fixture/model",
                &RoutingPrefs::default(),
                &CallerContext::local(),
            )
            .await?;
        assert_eq!(chain.len(), 2);
        for target in chain {
            assert!(
                target
                    .compatibility
                    .chat_completions
                    .supports_prefix_completion
            );
            assert!(
                target
                    .model_target()
                    .compatibility
                    .chat_completions
                    .supports_prefix_completion
            );
            assert_eq!(target.api_base, "https://example.invalid/beta");
        }
        Ok(())
    }

    #[tokio::test]
    async fn missing_provider_model_id_dispatches_the_requested_id() {
        // A hand-written entry (no `provider_model_id`) dispatches `id` verbatim
        // — the back-compat path.
        let yaml = r#"
providers:
  openai:
    api_base: https://api.openai.com/v1
    api_key: k
    models: [{ id: gpt-5 }]
"#;
        let t = table(yaml);
        let chain = t
            .route_chain("gpt-5", &RoutingPrefs::default(), &CallerContext::local())
            .await
            .unwrap();
        assert_eq!(chain[0].service_id, "gpt-5");
    }

    #[tokio::test]
    async fn custom_provider_priority_reorders_the_cascade() {
        // A configured `registry.provider_priority` that ranks third-party
        // ahead of first-party inverts the default ladder: `aardvark`
        // (third-party-api) now leads `zebra` (first-party-api). Proves the
        // ladder is configurable, not hard-coded.
        let yaml = format!(
            "registry:\n  provider_priority:\n    - third-party-api\n    \
             - first-party-api\n{CLASSED}"
        );
        let t = table(&yaml);
        let chain = t
            .route_chain("shared", &RoutingPrefs::default(), &CallerContext::local())
            .await
            .unwrap();
        let order: Vec<&str> = chain.iter().map(|h| h.provider_name.as_str()).collect();
        assert_eq!(order, vec!["aardvark", "zebra"]);
    }
}
