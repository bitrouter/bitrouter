//! Model pricing and charge calculation.
//!
//! v0 bug defences baked in here:
//! - **#180** — a default (all-zero) `ModelPricing` is treated as *unconfigured*,
//!   not as *free*: settlement records an explicit unknown charge rather than
//!   silently treating the request as zero cost.
//! - **#440 → #441** — pricing lookup covers every level; a `(provider, model)`
//!   miss is reported, not papered over.
//! - **#443 → #445** — the lookup is keyed by `(provider, service_id)` so a
//!   service id that differs from the public model name still resolves.

use std::collections::HashMap;

use bitrouter_ai::types::{
    ApiProtocol, ModelOperation, NormalizedUsage, Usage, UsageNormalizationError,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Per-model pricing, in **micro-USD per token**.
///
/// Each rate is `Option<f64>` so an omitted price differs from an explicit zero.
/// An all-`None` entry is unconfigured. If any token bucket with nonzero usage
/// lacks a rate, `calculate_charge_evidence` records an unknown charge; settlement records
/// an unknown charge instead of treating those tokens as free.
///
/// Pricing lookup reports missing rates and uses `(provider, service_id)` so
/// provider-native service identifiers resolve independently of public model names.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelPricing {
    /// Published processing-profile provenance, retained across tier selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_profile: Option<crate::config::PricingEndpointProfile>,
    /// Micro-USD charged per prompt (input) token (base bracket). `None` =
    /// unconfigured.
    pub input_micro_usd_per_token: Option<f64>,
    /// Micro-USD charged per cache-read input token. `None` = unconfigured.
    pub cache_read_micro_usd_per_token: Option<f64>,
    /// Micro-USD charged per cache-write input token. `None` = unconfigured.
    pub cache_write_micro_usd_per_token: Option<f64>,
    /// Micro-USD per one-hour cache-write token. No fallback to the default TTL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h_micro_usd_per_token: Option<f64>,
    /// Micro-USD charged per completion (output) token (base bracket).
    /// `None` = unconfigured.
    pub output_micro_usd_per_token: Option<f64>,
    /// Optional higher context brackets, applied by total input-token count.
    /// Empty ⇒ flat pricing. See [`ContextTier`] and
    /// [`resolve_for_input_tokens`](Self::resolve_for_input_tokens).
    pub context_tiers: Vec<ContextTier>,
}

/// A higher context-pricing bracket: a steeper per-token rate that applies
/// once a request's input (prompt) token count crosses
/// [`above_input_tokens`](Self::above_input_tokens). The selected bracket's
/// rates apply to the whole request (a step function, not graduated marginal
/// brackets). Mirrors the base [`ModelPricing`] rate fields.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ContextTier {
    /// Exclusive lower bound on total input tokens. A request whose input
    /// size is strictly greater than this enters the bracket; one exactly at
    /// the bound stays in the lower bracket.
    pub above_input_tokens: u64,
    /// Micro-USD per prompt (input) token for this bracket.
    pub input_micro_usd_per_token: Option<f64>,
    /// Micro-USD per cache-read input token for this bracket. `None` inherits
    /// the base rate.
    pub cache_read_micro_usd_per_token: Option<f64>,
    /// Micro-USD per cache-write input token for this bracket. `None` inherits
    /// the base rate.
    pub cache_write_micro_usd_per_token: Option<f64>,
    /// Micro-USD per one-hour cache-write token. No fallback to the default TTL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h_micro_usd_per_token: Option<f64>,
    /// Micro-USD per completion (output) token for this bracket.
    pub output_micro_usd_per_token: Option<f64>,
}

impl ModelPricing {
    /// Build a pricing entry with both base rates set and no context tiers.
    /// Use [`partial`](Self::partial) when only some rates are known.
    #[cfg(test)]
    pub fn new(input_micro_usd_per_token: f64, output_micro_usd_per_token: f64) -> Self {
        Self {
            endpoint_profile: None,
            input_micro_usd_per_token: Some(input_micro_usd_per_token),
            cache_read_micro_usd_per_token: None,
            cache_write_micro_usd_per_token: None,
            cache_write_1h_micro_usd_per_token: None,
            output_micro_usd_per_token: Some(output_micro_usd_per_token),
            context_tiers: Vec::new(),
        }
    }

    /// Build a partial pricing entry. Buckets with nonzero usage but no rate
    /// are billed as `None` (charge is skipped).
    #[cfg(test)]
    pub fn partial(input: Option<f64>, output: Option<f64>) -> Self {
        Self {
            endpoint_profile: None,
            input_micro_usd_per_token: input,
            cache_read_micro_usd_per_token: None,
            cache_write_micro_usd_per_token: None,
            cache_write_1h_micro_usd_per_token: None,
            output_micro_usd_per_token: output,
            context_tiers: Vec::new(),
        }
    }

    /// Build cache-aware pricing. Each rate remains optional so a missing
    /// provider rate is distinguishable from an explicitly free bucket.
    #[cfg(test)]
    pub fn cache_aware(
        input: Option<f64>,
        cache_read: Option<f64>,
        cache_write: Option<f64>,
        output: Option<f64>,
    ) -> Self {
        Self {
            endpoint_profile: None,
            input_micro_usd_per_token: input,
            cache_read_micro_usd_per_token: cache_read,
            cache_write_micro_usd_per_token: cache_write,
            cache_write_1h_micro_usd_per_token: None,
            output_micro_usd_per_token: output,
            context_tiers: Vec::new(),
        }
    }

    /// Resolve the effective bracket for a request with `input_tokens` total
    /// prompt tokens: the `context_tiers` entry with the greatest
    /// `above_input_tokens` strictly below `input_tokens`, or the base rates
    /// when none qualifies. Returns flat pricing (no tiers); order-independent.
    pub fn resolve_for_input_tokens(&self, input_tokens: u64) -> ModelPricing {
        match self
            .context_tiers
            .iter()
            .filter(|t| input_tokens > t.above_input_tokens)
            .max_by_key(|t| t.above_input_tokens)
        {
            Some(tier) => ModelPricing {
                endpoint_profile: self.endpoint_profile,
                input_micro_usd_per_token: tier
                    .input_micro_usd_per_token
                    .or(self.input_micro_usd_per_token),
                cache_read_micro_usd_per_token: tier
                    .cache_read_micro_usd_per_token
                    .or(self.cache_read_micro_usd_per_token),
                cache_write_micro_usd_per_token: tier
                    .cache_write_micro_usd_per_token
                    .or(self.cache_write_micro_usd_per_token),
                cache_write_1h_micro_usd_per_token: tier
                    .cache_write_1h_micro_usd_per_token
                    .or(self.cache_write_1h_micro_usd_per_token),
                output_micro_usd_per_token: tier
                    .output_micro_usd_per_token
                    .or(self.output_micro_usd_per_token),
                context_tiers: Vec::new(),
            },
            None => ModelPricing {
                endpoint_profile: self.endpoint_profile,
                input_micro_usd_per_token: self.input_micro_usd_per_token,
                cache_read_micro_usd_per_token: self.cache_read_micro_usd_per_token,
                cache_write_micro_usd_per_token: self.cache_write_micro_usd_per_token,
                cache_write_1h_micro_usd_per_token: self.cache_write_1h_micro_usd_per_token,
                output_micro_usd_per_token: self.output_micro_usd_per_token,
                context_tiers: Vec::new(),
            },
        }
    }

    /// Whether this pricing has no rates set at all — i.e. **unconfigured**.
    /// Distinct from `partial` (some rates set, some not) and from
    /// explicitly-zero rates.
    pub fn is_unconfigured(&self) -> bool {
        self.input_micro_usd_per_token.is_none()
            && self.cache_read_micro_usd_per_token.is_none()
            && self.cache_write_micro_usd_per_token.is_none()
            && self.cache_write_1h_micro_usd_per_token.is_none()
            && self.output_micro_usd_per_token.is_none()
    }
}

impl From<&crate::config::PricingConfig> for ModelPricing {
    fn from(pricing: &crate::config::PricingConfig) -> Self {
        Self {
            endpoint_profile: pricing.endpoint_profile,
            input_micro_usd_per_token: pricing.input_micro_usd_per_token,
            cache_read_micro_usd_per_token: pricing.cache_read_micro_usd_per_token,
            cache_write_micro_usd_per_token: pricing.cache_write_micro_usd_per_token,
            cache_write_1h_micro_usd_per_token: pricing.cache_write_1h_micro_usd_per_token,
            output_micro_usd_per_token: pricing.output_micro_usd_per_token,
            context_tiers: pricing
                .context_tiers
                .iter()
                .map(|tier| ContextTier {
                    above_input_tokens: tier.above_input_tokens,
                    input_micro_usd_per_token: tier.input_micro_usd_per_token,
                    cache_read_micro_usd_per_token: tier.cache_read_micro_usd_per_token,
                    cache_write_micro_usd_per_token: tier.cache_write_micro_usd_per_token,
                    cache_write_1h_micro_usd_per_token: tier.cache_write_1h_micro_usd_per_token,
                    output_micro_usd_per_token: tier.output_micro_usd_per_token,
                })
                .collect(),
        }
    }
}

/// Whether a charge was computed from complete evidence.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChargeStatus {
    /// All nonzero token buckets had valid rates.
    Computed,
    /// An authoritative receipt confirms that the request was not charged.
    NotCharged,
    /// Usage, normalization, or pricing evidence was incomplete.
    Unknown,
    /// A pre-evidence row retained from an older database schema.
    #[default]
    LegacyUnknown,
}

impl ChargeStatus {
    /// Stable database and JSON value.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Computed => "computed",
            Self::NotCharged => "not_charged",
            Self::Unknown => "unknown",
            Self::LegacyUnknown => "legacy_unknown",
        }
    }

    /// Parse a persisted status, treating unrecognized historical values as
    /// legacy unknown rather than computed.
    pub fn from_persisted(value: &str) -> Self {
        match value {
            "computed" => Self::Computed,
            "not_charged" => Self::NotCharged,
            "unknown" => Self::Unknown,
            _ => Self::LegacyUnknown,
        }
    }
}

/// Origin of the rates used for settlement evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PricingSource {
    /// Rates came from the effective provider/model configuration.
    Configured,
    /// Rates came from an explicit benchmark/export override.
    Override,
    /// Final cost came directly from an authenticated authoritative receipt.
    /// Per-token rates are intentionally absent in this mode.
    AuthoritativeReceipt,
    /// No usable pricing entry was found.
    Unknown,
}

/// Effective rates after context-tier inheritance.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct EffectivePricingRates {
    /// Uncached input rate.
    pub uncached_input_micro_usd_per_token: Option<f64>,
    /// Cache-read input rate.
    pub cache_read_micro_usd_per_token: Option<f64>,
    /// Cache-write input rate.
    pub cache_write_micro_usd_per_token: Option<f64>,
    /// Micro-USD per one-hour cache-write token. No fallback to the default TTL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h_micro_usd_per_token: Option<f64>,
    /// Output rate, applied to text and reasoning output.
    pub output_micro_usd_per_token: Option<f64>,
}

/// Auditable result of normalizing usage and applying effective pricing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChargeEvidence {
    /// Exact Registry v1 USD rational amount. Integer micro-USD remains a
    /// rounded operational estimate, not a substitute for this amount.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exact_registry_charge: Option<ExactRegistryCharge>,
    /// Frozen wire/profile/tariff evidence; absent for legacy or explicit offline calculations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tariff_snapshot: Option<crate::metering::tariff::FrozenTariff>,
    /// Whether the final charge is usable.
    pub status: ChargeStatus,
    /// Computed charge, absent when status is not `computed`.
    pub charge_micro_usd: Option<i64>,
    /// Non-overlapping usage buckets used by the calculation.
    pub normalized_usage: NormalizedUsage,
    /// Effective per-token rates.
    pub effective_rates: EffectivePricingRates,
    /// Where those rates came from.
    pub pricing_source: PricingSource,
    /// Deterministic digest of the full pricing entry.
    pub pricing_version: String,
    /// Stable reason when a charge could not be computed.
    pub unknown_reason: Option<String>,
}

/// Lossless, nonnegative rational currency value for one proven scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExactRegistryCharge {
    pub currency: String,
    pub numerator: String,
    pub denominator: String,
    /// `attempt` estimates must not be mistaken for complete logical totals.
    pub scope: String,
}

/// A `(provider, service_id)` → `ModelPricing` table. In Phase 4 this is built
/// from the registry-style provider config; for Phase 3 it is constructed
/// directly (and by tests).
#[derive(Debug, Clone, Default)]
pub struct PricingTable {
    entries: HashMap<(String, String), ModelTariffs>,
    endpoint_profiles: HashMap<(String, Option<ApiProtocol>), String>,
}

#[derive(Debug, Clone, Default)]
struct ModelTariffs {
    generation: Option<ModelPricing>,
    by_protocol: HashMap<ApiProtocol, ModelPricing>,
}

impl PricingTable {
    /// Bind configured endpoint profiles at assembly time. Protocol None is
    /// the provider default; explicit protocol endpoints override that anchor.
    pub fn configure_endpoint(
        &mut self,
        provider: &str,
        protocol: Option<ApiProtocol>,
        api_base: &str,
    ) {
        self.endpoint_profiles.insert(
            (provider.to_owned(), protocol),
            crate::metering::tariff::endpoint_profile(api_base),
        );
    }

    pub(crate) fn endpoint_profile_for(
        &self,
        provider: &str,
        protocol: &ApiProtocol,
    ) -> Option<&str> {
        self.endpoint_profiles
            .get(&(provider.to_owned(), Some(protocol.clone())))
            .or_else(|| self.endpoint_profiles.get(&(provider.to_owned(), None)))
            .map(String::as_str)
    }

    /// An empty table.
    pub fn new() -> Self {
        Self::default()
    }

    /// Register pricing for `(provider, service_id)`.
    pub fn insert(
        &mut self,
        provider: impl Into<String>,
        service_id: impl Into<String>,
        pricing: ModelPricing,
    ) {
        self.entries
            .entry((provider.into(), service_id.into()))
            .or_default()
            .generation = Some(pricing);
    }

    /// Resolve pricing for a `(provider, service_id)` pair. Returns `None` when
    /// no entry exists — the caller must treat that as "unconfigured", not free
    /// (#180 / #440 / #443).
    ///
    /// Called on every charge / streaming usage event, so it avoids
    /// `provider.to_string() + service_id.to_string()` (a fresh allocation
    /// per lookup): a 2-tuple of `&str` hashes the same as `(String, String)`
    /// under the standard `Hash` derivation, so `HashMap::get` with the
    /// `BorrowedKey` newtype reuses the borrow.
    pub fn resolve(
        &self,
        provider: &str,
        service_id: &str,
        protocol: &ApiProtocol,
    ) -> Option<ModelPricing> {
        let tariffs = self
            .entries
            .get(&BorrowedKey(provider, service_id) as &dyn KeyLike)?;
        tariffs
            .by_protocol
            .get(protocol)
            .or_else(|| {
                if protocol.operation() == ModelOperation::Generation {
                    tariffs.generation.as_ref()
                } else {
                    None
                }
            })
            .cloned()
    }

    /// Install an independent tariff for this exact outbound wire.
    pub fn insert_for_protocol(
        &mut self,
        provider: impl Into<String>,
        service_id: impl Into<String>,
        protocol: ApiProtocol,
        pricing: ModelPricing,
    ) {
        self.entries
            .entry((provider.into(), service_id.into()))
            .or_default()
            .by_protocol
            .insert(protocol, pricing);
    }
}

/// Newtype wrapping `(&str, &str)` so `HashMap<(String, String), _>::get`
/// can take a borrowed key without allocating two `String`s per lookup.
/// We use a small trait-object trick: the map's key (`(String, String)`)
/// and `BorrowedKey<'_>` both implement `KeyLike`, which `Hash + Eq`-equals
/// the pair so the map can find the entry by reference.
struct BorrowedKey<'a>(&'a str, &'a str);

trait KeyLike {
    fn parts(&self) -> (&str, &str);
}

impl KeyLike for (String, String) {
    fn parts(&self) -> (&str, &str) {
        (self.0.as_str(), self.1.as_str())
    }
}

impl KeyLike for BorrowedKey<'_> {
    fn parts(&self) -> (&str, &str) {
        (self.0, self.1)
    }
}

impl std::hash::Hash for dyn KeyLike + '_ {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let (a, b) = self.parts();
        a.hash(state);
        b.hash(state);
    }
}

impl PartialEq for dyn KeyLike + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.parts() == other.parts()
    }
}

impl Eq for dyn KeyLike + '_ {}

impl<'a> std::borrow::Borrow<dyn KeyLike + 'a> for (String, String) {
    fn borrow(&self) -> &(dyn KeyLike + 'a) {
        self
    }
}

/// Maximum trusted upstream-reported token count per bucket. Clamps the
/// charge math against an adversarial upstream returning `u64::MAX` tokens
/// (v0 bitrouter#463 / cloud#251 audit B9). A real provider response has at
/// most a few hundred-thousand tokens; this cap is two orders of magnitude
/// above any plausible real value.
pub const MAX_TRUSTED_TOKENS: u64 = 10_000_000;

/// Normalize inclusive provider totals and calculate a charge with
/// sufficient evidence to audit the result later.
pub fn calculate_charge_evidence(
    usage: &Usage,
    pricing: &ModelPricing,
    pricing_source: PricingSource,
) -> ChargeEvidence {
    let pricing_version = pricing_version(pricing);
    let resolved = pricing.resolve_for_input_tokens(usage.prompt_tokens);
    let effective_rates = EffectivePricingRates {
        uncached_input_micro_usd_per_token: resolved.input_micro_usd_per_token,
        cache_read_micro_usd_per_token: resolved.cache_read_micro_usd_per_token,
        cache_write_micro_usd_per_token: resolved.cache_write_micro_usd_per_token,
        cache_write_1h_micro_usd_per_token: resolved.cache_write_1h_micro_usd_per_token,
        output_micro_usd_per_token: resolved.output_micro_usd_per_token,
    };
    let normalized_usage = match usage.normalized_buckets() {
        Ok(normalized) => normalized,
        Err(error) => {
            let reason = match error {
                UsageNormalizationError::InputBucketsOverlap => "invalid_input_buckets",
                UsageNormalizationError::OutputBucketsOverlap => "invalid_output_buckets",
                UsageNormalizationError::InvalidCacheCreation => "invalid_cache_creation",
            };
            return unknown_evidence(
                NormalizedUsage::default(),
                effective_rates,
                pricing_source,
                pricing_version,
                reason,
            );
        }
    };

    let charge_micro_usd =
        match calculate_normalized_charge_micro_usd(&normalized_usage, &effective_rates) {
            Ok(charge) => charge,
            Err(reason) => {
                return unknown_evidence(
                    normalized_usage,
                    effective_rates,
                    pricing_source,
                    pricing_version,
                    reason,
                );
            }
        };

    ChargeEvidence {
        exact_registry_charge: None,
        tariff_snapshot: None,
        status: ChargeStatus::Computed,
        charge_micro_usd: Some(charge_micro_usd),
        normalized_usage,
        effective_rates,
        pricing_source,
        pricing_version,
        unknown_reason: None,
    }
}

/// Reconstruct a charge from frozen normalized usage and rates.
///
/// Every bucket with the exact same frozen rate is combined before the single
/// multiplication and final rounding. Settlement and benchmark verification
/// both call this helper so their provider-receipt semantics cannot drift.
pub(crate) fn calculate_normalized_charge_micro_usd(
    normalized_usage: &NormalizedUsage,
    effective_rates: &EffectivePricingRates,
) -> std::result::Result<i64, &'static str> {
    let (short, long) = match normalized_usage.cache_creation {
        Some(split) if split.matches_total(normalized_usage.cache_write_tokens) => (
            split.ephemeral_5m_input_tokens,
            split.ephemeral_1h_input_tokens,
        ),
        Some(_) => return Err("invalid_cache_creation"),
        None => (normalized_usage.cache_write_tokens, 0),
    };
    let buckets = [
        (
            normalized_usage.uncached_input_tokens,
            effective_rates.uncached_input_micro_usd_per_token,
            "missing_uncached_input_rate",
            "invalid_uncached_input_rate",
        ),
        (
            normalized_usage.cache_read_tokens,
            effective_rates.cache_read_micro_usd_per_token,
            "missing_cache_read_rate",
            "invalid_cache_read_rate",
        ),
        (
            short,
            effective_rates.cache_write_micro_usd_per_token,
            "missing_cache_write_rate",
            "invalid_cache_write_rate",
        ),
        (
            long,
            effective_rates.cache_write_1h_micro_usd_per_token,
            "missing_cache_write_1h_rate",
            "invalid_cache_write_1h_rate",
        ),
        (
            normalized_usage.output_tokens,
            effective_rates.output_micro_usd_per_token,
            "missing_output_rate",
            "invalid_output_rate",
        ),
        (
            normalized_usage.reasoning_tokens,
            effective_rates.output_micro_usd_per_token,
            "missing_output_rate",
            "invalid_output_rate",
        ),
    ];
    // Providers multiply the total token count for each distinct frozen rate
    // once, then round the final charge. Keep groups in first-seen bucket order
    // so addition across different rates is deterministic. `to_bits` is the
    // stable identity for rates that came from the same frozen price field.
    let mut rate_groups: Vec<(u64, f64)> = Vec::new();
    for (tokens, rate, missing_reason, invalid_reason) in buckets {
        if tokens == 0 {
            continue;
        }
        let Some(rate) = rate else {
            return Err(missing_reason);
        };
        if !rate.is_finite() || rate < 0.0 {
            return Err(invalid_reason);
        }
        let tokens = tokens.min(MAX_TRUSTED_TOKENS);
        if let Some((group_tokens, _)) = rate_groups
            .iter_mut()
            .find(|(_, group_rate)| group_rate.to_bits() == rate.to_bits())
        {
            *group_tokens = group_tokens.saturating_add(tokens);
        } else {
            rate_groups.push((tokens, rate));
        }
    }
    let charge = rate_groups
        .into_iter()
        .map(|(tokens, rate)| tokens as f64 * rate)
        .sum::<f64>();
    if !charge.is_finite() {
        return Err("invalid_charge_total");
    }
    Ok(charge.round().max(0.0) as i64)
}

/// Evidence for a request with no usable pricing entry.
pub fn unavailable_charge_evidence(usage: &Usage, reason: &str) -> ChargeEvidence {
    let normalized = usage.normalized_buckets().unwrap_or_default();
    unknown_evidence(
        normalized,
        EffectivePricingRates::default(),
        PricingSource::Unknown,
        "sha256:unavailable".to_string(),
        reason,
    )
}

fn unknown_evidence(
    normalized_usage: NormalizedUsage,
    effective_rates: EffectivePricingRates,
    pricing_source: PricingSource,
    pricing_version: String,
    reason: &str,
) -> ChargeEvidence {
    ChargeEvidence {
        exact_registry_charge: None,
        tariff_snapshot: None,
        status: ChargeStatus::Unknown,
        charge_micro_usd: None,
        normalized_usage,
        effective_rates,
        pricing_source,
        pricing_version,
        unknown_reason: Some(reason.to_string()),
    }
}

pub(crate) fn pricing_version(pricing: &ModelPricing) -> String {
    let mut hasher = Sha256::new();
    if let Some(profile) = pricing.endpoint_profile {
        hasher.update(b"endpoint-profile-v1|");
        hasher.update(profile.as_str().as_bytes());
    }
    hash_rate(&mut hasher, pricing.input_micro_usd_per_token);
    hash_rate(&mut hasher, pricing.cache_read_micro_usd_per_token);
    hash_rate(&mut hasher, pricing.cache_write_micro_usd_per_token);
    if pricing.cache_write_1h_micro_usd_per_token.is_some() {
        hasher.update(b"cache-write-1h|");
        hash_rate(&mut hasher, pricing.cache_write_1h_micro_usd_per_token);
    }
    hash_rate(&mut hasher, pricing.output_micro_usd_per_token);
    let mut tiers = pricing.context_tiers.clone();
    tiers.sort_by_key(|tier| tier.above_input_tokens);
    for tier in tiers {
        hasher.update(tier.above_input_tokens.to_be_bytes());
        hash_rate(&mut hasher, tier.input_micro_usd_per_token);
        hash_rate(&mut hasher, tier.cache_read_micro_usd_per_token);
        hash_rate(&mut hasher, tier.cache_write_micro_usd_per_token);
        if tier.cache_write_1h_micro_usd_per_token.is_some() {
            hasher.update(b"cache-write-1h|");
            hash_rate(&mut hasher, tier.cache_write_1h_micro_usd_per_token);
        }
        hash_rate(&mut hasher, tier.output_micro_usd_per_token);
    }
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

fn hash_rate(hasher: &mut Sha256, rate: Option<f64>) {
    match rate {
        Some(value) => {
            hasher.update([1]);
            hasher.update(value.to_bits().to_be_bytes());
        }
        None => hasher.update([0]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitrouter_ai::types::UsageOrigin;

    #[test]
    fn default_pricing_reads_as_unconfigured() {
        assert!(ModelPricing::default().is_unconfigured());
        assert!(!ModelPricing::new(1.0, 2.0).is_unconfigured());
    }

    #[test]
    fn charge_is_input_plus_output() {
        let pricing = ModelPricing::new(2.0, 10.0);
        let usage = Usage {
            prompt_tokens: 100,
            completion_tokens: 50,
            reasoning_tokens: 0,
            ..Default::default()
        };
        // 100*2 + 50*10 = 700
        assert_eq!(
            calculate_charge_evidence(&usage, &pricing, PricingSource::Configured).charge_micro_usd,
            Some(700)
        );
    }

    #[test]
    fn cache_write_ttl_evidence_partitions_usage_and_never_falls_back_on_missing_rates() {
        let mut pricing = ModelPricing::cache_aware(Some(1.0), Some(0.1), Some(1.25), Some(5.0));
        let mut usage = Usage {
            prompt_tokens: 278,
            completion_tokens: 1,
            cache_read_tokens: 20,
            cache_write_tokens: 248,
            cache_creation: Some(bitrouter_ai::types::CacheCreation {
                ephemeral_5m_input_tokens: 148,
                ephemeral_1h_input_tokens: 100,
            }),
            origin: UsageOrigin::ProviderReported,
            ..Default::default()
        };
        let calculate = |u: &Usage, p: &ModelPricing| {
            calculate_charge_evidence(u, p, PricingSource::Configured)
        };
        let missing = calculate(&usage, &pricing);
        assert_eq!(missing.status, ChargeStatus::Unknown);
        assert_eq!(
            missing.unknown_reason.as_deref(),
            Some("missing_cache_write_1h_rate")
        );
        pricing.cache_write_1h_micro_usd_per_token = Some(2.0);
        let evidence = calculate(&usage, &pricing);
        assert_ne!(missing.pricing_version, evidence.pricing_version);
        assert_eq!(evidence.normalized_usage.uncached_input_tokens, 10);
        assert_eq!(
            evidence.normalized_usage.cache_creation,
            usage.cache_creation
        );
        assert_eq!(
            evidence.effective_rates.cache_write_1h_micro_usd_per_token,
            Some(2.0)
        );
        assert_eq!(evidence.charge_micro_usd, Some(402));
        pricing.context_tiers.push(ContextTier {
            above_input_tokens: 277,
            cache_write_1h_micro_usd_per_token: Some(3.0),
            ..Default::default()
        });
        assert_eq!(calculate(&usage, &pricing).charge_micro_usd, Some(502));
        usage.cache_write_tokens = 249;
        assert_eq!(
            calculate(&usage, &pricing).unknown_reason.as_deref(),
            Some("invalid_cache_creation")
        );
        usage.cache_creation = None;
        usage.cache_write_tokens = 248;
        assert_eq!(calculate(&usage, &pricing).charge_micro_usd, Some(327));
    }

    #[test]
    fn cache_aware_charge_uses_four_non_overlapping_buckets() {
        let pricing = ModelPricing::cache_aware(Some(2.0), Some(0.2), Some(2.5), Some(10.0));
        let usage = Usage {
            prompt_tokens: 100,
            completion_tokens: 30,
            reasoning_tokens: 10,
            cache_read_tokens: 40,
            cache_write_tokens: 20,
            origin: UsageOrigin::ProviderReported,
            ..Default::default()
        };

        let evidence = calculate_charge_evidence(&usage, &pricing, PricingSource::Configured);

        assert_eq!(evidence.status, ChargeStatus::Computed);
        assert_eq!(evidence.charge_micro_usd, Some(438));
        assert_eq!(evidence.normalized_usage.uncached_input_tokens, 40);
        assert_eq!(evidence.normalized_usage.cache_read_tokens, 40);
        assert_eq!(evidence.normalized_usage.cache_write_tokens, 20);
        assert_eq!(evidence.normalized_usage.output_tokens, 20);
        assert_eq!(evidence.normalized_usage.reasoning_tokens, 10);
        assert_eq!(evidence.pricing_source, PricingSource::Configured);
        assert!(evidence.pricing_version.starts_with("sha256:"));
    }

    /// Regression for full89 Sol r2: output and reasoning share one provider
    /// rate, so their tokens must be combined before rounding the final charge.
    /// Multiplying the two buckets separately can move an exact half-micro-USD
    /// boundary below 1984.5 due to binary floating-point accumulation.
    #[test]
    fn shared_output_rate_rounds_after_combining_completion_tokens() {
        let pricing = ModelPricing::cache_aware(Some(0.84), Some(0.84), Some(0.84), Some(3.99));
        let usage = Usage {
            prompt_tokens: 1_137,
            completion_tokens: 258,
            reasoning_tokens: 45,
            origin: UsageOrigin::ProviderReported,
            ..Default::default()
        };

        assert_eq!(
            calculate_charge_evidence(&usage, &pricing, PricingSource::Configured).charge_micro_usd,
            Some(1_985)
        );
    }

    #[test]
    fn missing_cache_rate_keeps_charge_unknown() {
        let pricing = ModelPricing::cache_aware(Some(2.0), None, Some(2.5), Some(10.0));
        let usage = Usage {
            prompt_tokens: 100,
            cache_read_tokens: 40,
            completion_tokens: 1,
            ..Default::default()
        };

        let evidence = calculate_charge_evidence(&usage, &pricing, PricingSource::Configured);

        assert_eq!(evidence.status, ChargeStatus::Unknown);
        assert_eq!(evidence.charge_micro_usd, None);
        assert_eq!(
            evidence.unknown_reason.as_deref(),
            Some("missing_cache_read_rate")
        );
    }

    #[test]
    fn invalid_nonzero_bucket_rate_keeps_charge_unknown() {
        for (rate, reason) in [
            (f64::NAN, "invalid_uncached_input_rate"),
            (f64::INFINITY, "invalid_uncached_input_rate"),
            (-1.0, "invalid_uncached_input_rate"),
        ] {
            let pricing = ModelPricing::cache_aware(Some(rate), Some(0.2), Some(2.5), Some(10.0));
            let usage = Usage {
                prompt_tokens: 1,
                ..Default::default()
            };

            let evidence = calculate_charge_evidence(&usage, &pricing, PricingSource::Configured);

            assert_eq!(evidence.status, ChargeStatus::Unknown);
            assert_eq!(evidence.charge_micro_usd, None);
            assert_eq!(evidence.unknown_reason.as_deref(), Some(reason));
        }
    }

    #[test]
    fn absent_cache_usage_does_not_require_cache_rates() {
        let pricing = ModelPricing::new(2.0, 10.0);
        let usage = Usage {
            prompt_tokens: 100,
            completion_tokens: 5,
            ..Default::default()
        };

        assert_eq!(
            calculate_charge_evidence(&usage, &pricing, PricingSource::Configured).charge_micro_usd,
            Some(250)
        );
    }

    #[test]
    fn invalid_provider_bucket_relationship_keeps_charge_unknown() {
        let pricing = ModelPricing::cache_aware(Some(2.0), Some(0.2), Some(2.5), Some(10.0));
        let usage = Usage {
            prompt_tokens: 10,
            cache_read_tokens: 8,
            cache_write_tokens: 4,
            ..Default::default()
        };

        let evidence = calculate_charge_evidence(&usage, &pricing, PricingSource::Configured);

        assert_eq!(evidence.status, ChargeStatus::Unknown);
        assert_eq!(evidence.charge_micro_usd, None);
        assert_eq!(
            evidence.unknown_reason.as_deref(),
            Some("invalid_input_buckets")
        );
    }

    #[test]
    fn context_tier_inherits_omitted_cache_rates_from_base() {
        let pricing = ModelPricing {
            endpoint_profile: None,
            input_micro_usd_per_token: Some(2.0),
            cache_read_micro_usd_per_token: Some(0.2),
            cache_write_micro_usd_per_token: Some(2.5),
            cache_write_1h_micro_usd_per_token: None,
            output_micro_usd_per_token: Some(10.0),
            context_tiers: vec![ContextTier {
                above_input_tokens: 50,
                input_micro_usd_per_token: Some(4.0),
                cache_read_micro_usd_per_token: None,
                cache_write_micro_usd_per_token: None,
                cache_write_1h_micro_usd_per_token: None,
                output_micro_usd_per_token: Some(20.0),
            }],
        };

        let resolved = pricing.resolve_for_input_tokens(100);
        assert_eq!(resolved.input_micro_usd_per_token, Some(4.0));
        assert_eq!(resolved.cache_read_micro_usd_per_token, Some(0.2));
        assert_eq!(resolved.cache_write_micro_usd_per_token, Some(2.5));
        assert_eq!(resolved.output_micro_usd_per_token, Some(20.0));
    }

    /// v0 bitrouter#463-A regression: partial pricing (input rate set,
    /// output rate missing) must NOT silently bill the output bucket as $0.
    #[test]
    fn partial_pricing_with_nonzero_output_returns_none() {
        let pricing = ModelPricing::partial(Some(2.0), None);
        let usage = Usage {
            prompt_tokens: 100,
            completion_tokens: 50, // nonzero, but rate is missing
            ..Default::default()
        };
        assert_eq!(
            calculate_charge_evidence(&usage, &pricing, PricingSource::Configured).charge_micro_usd,
            None,
            "missing rate × nonzero usage MUST refuse to bill"
        );
    }

    /// Buckets at zero are charged zero even when the matching rate is
    /// missing — there's no work to bill.
    #[test]
    fn zero_usage_bucket_with_missing_rate_is_zero() {
        let pricing = ModelPricing::partial(Some(2.0), None);
        let usage = Usage {
            prompt_tokens: 100,
            completion_tokens: 0,
            ..Default::default()
        };
        assert_eq!(
            calculate_charge_evidence(&usage, &pricing, PricingSource::Configured).charge_micro_usd,
            Some(200)
        );
    }

    /// v0 audit B9: adversarial upstream usage gets clamped at MAX_TRUSTED_TOKENS.
    #[test]
    fn adversarial_token_count_is_clamped() {
        let pricing = ModelPricing::new(1.0, 1.0);
        let usage = Usage {
            prompt_tokens: u64::MAX,
            completion_tokens: 0,
            ..Default::default()
        };
        // u64::MAX would overflow the i64 cast; the clamp keeps the charge
        // at the bounded maximum.
        let charge = calculate_charge_evidence(&usage, &pricing, PricingSource::Configured)
            .charge_micro_usd
            .unwrap();
        assert_eq!(charge, MAX_TRUSTED_TOKENS as i64);
    }

    #[test]
    fn table_resolve_keys_by_provider_and_service_id() {
        let mut table = PricingTable::new();
        // #443: service id differs from the public model name — still resolves.
        table.insert("openai", "gpt-5-2026-01", ModelPricing::new(1.0, 4.0));
        assert!(
            table
                .resolve("openai", "gpt-5-2026-01", &ApiProtocol::ChatCompletions)
                .is_some()
        );
        assert!(
            table
                .resolve("openai", "gpt-5", &ApiProtocol::ChatCompletions)
                .is_none()
        );
        assert!(
            table
                .resolve("anthropic", "gpt-5-2026-01", &ApiProtocol::ChatCompletions)
                .is_none()
        );
    }

    /// Base ≤128k = 1.3/7.8 µ$/token; higher bracket >128k = 2.0/12.0.
    fn tiered() -> ModelPricing {
        ModelPricing {
            endpoint_profile: None,
            input_micro_usd_per_token: Some(1.3),
            cache_read_micro_usd_per_token: None,
            cache_write_micro_usd_per_token: None,
            cache_write_1h_micro_usd_per_token: None,
            output_micro_usd_per_token: Some(7.8),
            context_tiers: vec![ContextTier {
                above_input_tokens: 128_000,
                input_micro_usd_per_token: Some(2.0),
                cache_read_micro_usd_per_token: None,
                cache_write_micro_usd_per_token: None,
                cache_write_1h_micro_usd_per_token: None,
                output_micro_usd_per_token: Some(12.0),
            }],
        }
    }

    #[test]
    fn resolve_picks_base_at_or_below_threshold() {
        let p = tiered();
        assert_eq!(
            p.resolve_for_input_tokens(0).input_micro_usd_per_token,
            Some(1.3)
        );
        assert_eq!(
            p.resolve_for_input_tokens(128_000)
                .input_micro_usd_per_token,
            Some(1.3)
        );
    }

    #[test]
    fn resolve_picks_tier_above_threshold() {
        let p = tiered();
        let hi = p.resolve_for_input_tokens(128_001);
        assert_eq!(hi.input_micro_usd_per_token, Some(2.0));
        assert_eq!(hi.output_micro_usd_per_token, Some(12.0));
        assert!(hi.context_tiers.is_empty(), "resolved bracket is flat");
    }

    #[test]
    fn resolve_highest_applicable_tier_is_order_independent() {
        let p = ModelPricing {
            endpoint_profile: None,
            input_micro_usd_per_token: Some(1.0),
            cache_read_micro_usd_per_token: None,
            cache_write_micro_usd_per_token: None,
            cache_write_1h_micro_usd_per_token: None,
            output_micro_usd_per_token: Some(2.0),
            context_tiers: vec![
                ContextTier {
                    above_input_tokens: 256_000,
                    input_micro_usd_per_token: Some(4.0),
                    cache_read_micro_usd_per_token: None,
                    cache_write_micro_usd_per_token: None,
                    cache_write_1h_micro_usd_per_token: None,
                    output_micro_usd_per_token: Some(8.0),
                },
                ContextTier {
                    above_input_tokens: 128_000,
                    input_micro_usd_per_token: Some(2.0),
                    cache_read_micro_usd_per_token: None,
                    cache_write_micro_usd_per_token: None,
                    cache_write_1h_micro_usd_per_token: None,
                    output_micro_usd_per_token: Some(4.0),
                },
            ],
        };
        assert_eq!(
            p.resolve_for_input_tokens(1_000).input_micro_usd_per_token,
            Some(1.0)
        );
        assert_eq!(
            p.resolve_for_input_tokens(200_000)
                .input_micro_usd_per_token,
            Some(2.0)
        );
        assert_eq!(
            p.resolve_for_input_tokens(300_000)
                .input_micro_usd_per_token,
            Some(4.0)
        );
    }

    #[test]
    fn charge_uses_the_bracket_selected_by_prompt_size() {
        let pricing = tiered();
        // ≤128k → base: 100_000*1.3 + 1_000*7.8 = 137_800.
        let lo = Usage {
            prompt_tokens: 100_000,
            completion_tokens: 1_000,
            ..Default::default()
        };
        assert_eq!(
            calculate_charge_evidence(&lo, &pricing, PricingSource::Configured).charge_micro_usd,
            Some(137_800)
        );
        // >128k → tier: 200_000*2.0 + 1_000*12.0 = 412_000.
        let hi = Usage {
            prompt_tokens: 200_000,
            completion_tokens: 1_000,
            ..Default::default()
        };
        assert_eq!(
            calculate_charge_evidence(&hi, &pricing, PricingSource::Configured).charge_micro_usd,
            Some(412_000)
        );
    }

    #[test]
    fn flat_pricing_charges_identically_at_every_size() {
        // No tiers ⇒ base rate for any prompt size (back-compat).
        let pricing = ModelPricing::new(2.0, 10.0);
        for n in [10_u64, 200_000] {
            let usage = Usage {
                prompt_tokens: n,
                completion_tokens: 0,
                ..Default::default()
            };
            assert_eq!(
                calculate_charge_evidence(&usage, &pricing, PricingSource::Configured)
                    .charge_micro_usd,
                Some((n as f64 * 2.0) as i64)
            );
        }
    }

    #[test]
    fn tier_inherits_base_rate_when_bucket_rate_is_omitted() {
        let pricing = ModelPricing {
            endpoint_profile: None,
            input_micro_usd_per_token: Some(1.3),
            cache_read_micro_usd_per_token: None,
            cache_write_micro_usd_per_token: None,
            cache_write_1h_micro_usd_per_token: None,
            output_micro_usd_per_token: Some(7.8),
            context_tiers: vec![ContextTier {
                above_input_tokens: 128_000,
                input_micro_usd_per_token: Some(2.0),
                cache_read_micro_usd_per_token: None,
                cache_write_micro_usd_per_token: None,
                cache_write_1h_micro_usd_per_token: None,
                output_micro_usd_per_token: None,
            }],
        };
        let hi = Usage {
            prompt_tokens: 200_000,
            completion_tokens: 1_000,
            ..Default::default()
        };
        assert_eq!(
            calculate_charge_evidence(&hi, &pricing, PricingSource::Configured).charge_micro_usd,
            Some(407_800)
        );
    }
    #[test]
    fn wire_tariff_does_not_inherit_other_bucket_rates_or_native_generation_price()
    -> anyhow::Result<()> {
        let mut table = PricingTable::new();
        table.insert("fixture", "native", ModelPricing::new(2.0, 9.0));
        table.insert_for_protocol(
            "fixture",
            "native",
            ApiProtocol::Responses,
            ModelPricing::partial(Some(0.5), None),
        );
        assert!(
            table
                .resolve("fixture", "native", &ApiProtocol::Decisions)
                .is_none()
        );
        let response = table
            .resolve("fixture", "native", &ApiProtocol::Responses)
            .ok_or_else(|| anyhow::anyhow!("override missing"))?;
        let usage = Usage {
            prompt_tokens: 100,
            completion_tokens: 3,
            ..Default::default()
        };
        assert_eq!(
            calculate_charge_evidence(&usage, &response, PricingSource::Configured)
                .charge_micro_usd,
            None
        );
        let mut native = ModelPricing::cache_aware(Some(0.1), Some(0.0), Some(0.0), Some(0.0));
        native.context_tiers.push(ContextTier {
            above_input_tokens: 272000,
            input_micro_usd_per_token: Some(0.2),
            ..Default::default()
        });
        table.insert_for_protocol("fixture", "native", ApiProtocol::Decisions, native);
        let native = table
            .resolve("fixture", "native", &ApiProtocol::Decisions)
            .ok_or_else(|| anyhow::anyhow!("native tariff missing"))?;
        for (input, expected) in [(272000, 27200), (272001, 54400)] {
            let usage = Usage {
                prompt_tokens: input,
                completion_tokens: 0,
                origin: UsageOrigin::ProviderReported,
                ..Default::default()
            };
            assert_eq!(
                calculate_charge_evidence(&usage, &native, PricingSource::Configured)
                    .charge_micro_usd,
                Some(expected)
            );
        }
        Ok(())
    }
}
