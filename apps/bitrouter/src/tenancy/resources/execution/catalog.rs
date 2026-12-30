//! Tenant-neutral configured graph. Tenant wrappers borrow selected immutable roots.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use bitrouter_ai::{
    tenancy::{
        admission::{AdmissionMode, AdmissionProfile},
        authority::{OwnerKind, ResourceKind},
        configuration::{Configuration, GenerationDefaults, Limits, ResourceRef},
        identity::{AuthorityRevision, InstallationId, ResourceId, RevisionId, TenantId},
        operation::ErrorCode,
        ordered::{GenerationProtocol, OrderedCandidateSelection},
    },
    types::ApiProtocol,
};
use serde::Serialize;

use super::{Candidate, Chain, RetainedExecutionRevision, RouteData, target};
use crate::{
    config::{AccountStrategy, Config},
    tenancy::resources::{Resources, compiler},
};

mod management;

/// One compiled file-owned graph, shared by all authenticated tenant wrappers.
pub(in crate::tenancy) struct Catalog {
    pub(in crate::tenancy) revision: RevisionId,
    installation: InstallationId,
    pool: String,
    roots: HashMap<String, Root>,
    credentials: HashMap<ResourceRef, String>,
    profiles: HashMap<ResourceRef, AdmissionProfile>,
    membership: HashMap<ResourceRef, HashMap<ResourceRef, HashSet<Vec<u8>>>>,
    heads: HashMap<ResourceKind, BTreeMap<ResourceId, ResourceRef>>,
}

struct Root {
    route: Arc<RouteData>,
}
struct Template {
    inbound: GenerationProtocol,
    descriptor: CatalogTemplateV1,
    profile: ResourceRef,
    byok_profile: ResourceRef,
}

/// Field names and order are part of the configured root fingerprint.
#[derive(Serialize)]
struct CatalogTemplateV1 {
    template_id: RevisionId,
    source_id: String,
    provider: String,
    account: Option<String>,
    model: String,
    outbound_protocol: ApiProtocol,
    credential_ref: Option<ResourceRef>,
    platform_profile: ResourceRef,
    byok_profile: ResourceRef,
}

fn identity(resources: &Resources, purpose: &str, value: &impl Serialize) -> Result<String> {
    let key = resources
        .key
        .as_ref()
        .context("configured catalog requires wrapping key")?;
    key.fingerprint(
        "configured-catalog-v1",
        purpose,
        &serde_json::to_vec(value)?,
    )
}

fn reference(pool: &str, kind: ResourceKind, id: &str, revision: &str) -> Result<ResourceRef> {
    Ok(ResourceRef {
        owner_kind: OwnerKind::OperatorPool,
        owner_id: pool.try_into()?,
        resource_kind: kind,
        resource_id: id.try_into()?,
        revision_id: revision.try_into()?,
    })
}

impl Catalog {
    pub(in crate::tenancy) fn pool(&self) -> &str {
        &self.pool
    }

    pub(in crate::tenancy) fn compile(config: &Config, resources: &Resources) -> Result<Self> {
        let exposure = config
            .tenancy
            .catalog
            .as_ref()
            .context("configured catalog absent")?;
        exposure.validate()?;
        let mut source = config.clone();
        for provider in source.providers.values_mut() {
            provider.account_strategy = AccountStrategy::Failover;
        }
        let mut roots = HashMap::new();
        let mut credentials = HashMap::new();
        let mut profiles = HashMap::new();
        for (id, selector) in &exposure.routes {
            let resolution = source.resolve_router(selector)?;
            ensure!(
                resolution.policy.is_none() && resolution.request_checks.is_empty(),
                "configured catalog exposure does not support router policies or request checks"
            );
            canonical_defaults(&resolution.overrides)?;
            let mut candidates: Vec<Candidate> = Vec::new();
            let mut attachments = Vec::new();
            let mut chains = Vec::new();
            let mut templates = Vec::new();
            for inbound in [
                ApiProtocol::ChatCompletions,
                ApiProtocol::Messages,
                ApiProtocol::Responses,
                ApiProtocol::Custom(bitrouter_ai::tenancy::generate_content::PROTOCOL.into()),
            ] {
                let templates_start = templates.len();
                let mut prefs = resolution.prefs.clone();
                prefs.operation = inbound.operation();
                prefs.inbound_protocol = Some(inbound.clone());
                let targets = match crate::config::routing_table::resolve_clean_route_chain(
                    &source,
                    &resolution.clean_model,
                    &prefs,
                ) {
                    Ok(targets) => targets,
                    Err(_) => continue,
                };
                let protocol = super::generation_protocol(&inbound)?;
                // The native envelope seals its own absence/default choice.
                // File defaults that cannot enter that layer are not advertised
                // as a native exposure. The three canonical wires remain valid.
                if protocol == GenerationProtocol::GenerateContent
                    && !resolution.overrides.is_empty()
                {
                    continue;
                }
                let mut indices = Vec::new();
                for mut resolved in targets {
                    let account = resolved.account_label.as_deref().unwrap_or("default");
                    let canonical = resolved
                        .registry
                        .as_ref()
                        .and_then(|selected| selected.canonical_id.as_deref())
                        .or_else(|| {
                            source
                                .providers
                                .get(&resolved.provider_name)
                                .and_then(|provider| provider.model_config(&resolved.service_id))
                                .map(|model| model.id.as_str())
                        })
                        .unwrap_or(resolution.clean_model.as_str());
                    let source_id = format!("{}/{}/{canonical}", resolved.provider_name, account);
                    let member = exposure
                        .profiles
                        .get(&source_id)
                        .context("configured target has no exact source/profile membership")?;
                    ensure!(
                        resolved.api_key_override.is_none() && resolved.api_base_override.is_none(),
                        "configured catalog does not permit request credential/endpoint overrides"
                    );
                    let secret = std::mem::take(&mut resolved.api_key);
                    let slot = identity(
                        resources,
                        "account",
                        &(&resolved.provider_name, &resolved.account_label),
                    )?;
                    let credential_revision = identity(resources, "credential", &(&slot, &secret))?;
                    let credential = reference(
                        &exposure.pool_id,
                        ResourceKind::Credential,
                        &slot,
                        &credential_revision,
                    )?;
                    let available = !secret.is_empty();
                    if available {
                        credentials.insert(credential.clone(), secret);
                    }
                    let profile_id = identity(resources, "membership", &source_id)?;
                    let profile_revision = identity(resources, "rules", member)?;
                    let profile = reference(
                        &exposure.pool_id,
                        ResourceKind::Policy,
                        &profile_id,
                        &profile_revision,
                    )?;
                    profiles.insert(profile.clone(), member.clone());
                    let mut neutral = member.clone();
                    neutral.observe_rate_group_id = member
                        .observe_rate_group_id
                        .clone()
                        .or_else(|| member.rate.as_ref().map(|rate| rate.rate_group_id.clone()));
                    neutral.rate = None;
                    neutral.health = None;
                    neutral.health_group_id = None;
                    let neutral_id = identity(resources, "byok-membership", &source_id)?;
                    let neutral_revision = identity(resources, "rules", &neutral)?;
                    let byok_profile = reference(
                        &exposure.pool_id,
                        ResourceKind::Policy,
                        &neutral_id,
                        &neutral_revision,
                    )?;
                    profiles.insert(byok_profile.clone(), neutral);
                    let native = matches!(inbound, ApiProtocol::Custom(_))
                        || matches!(&resolved.api_protocol, ApiProtocol::Custom(name)
                            if name == bitrouter_ai::tenancy::generate_content::BRIDGE_PROTOCOL);
                    let encoded = compiler::target_value_scoped(&resolved, native)?;
                    let (target, projection) = target::decode(encoded)?;
                    let template_id = identity(
                        resources,
                        "template",
                        &(id, protocol, &source_id, &projection),
                    )?
                    .try_into()?;
                    templates.push(Template {
                        inbound: protocol,
                        descriptor: CatalogTemplateV1 {
                            template_id,
                            source_id: source_id.clone(),
                            provider: target.provider_name.clone(),
                            account: target.account_label.clone(),
                            model: target.service_id.clone(),
                            outbound_protocol: target.api_protocol.clone(),
                            credential_ref: available.then(|| credential.clone()),
                            platform_profile: profile.clone(),
                            byok_profile: byok_profile.clone(),
                        },
                        profile: profile.clone(),
                        byok_profile,
                    });
                    if !available {
                        continue;
                    }
                    let ordinal = u16::try_from(indices.len())?;
                    ensure!(
                        usize::from(ordinal) < bitrouter_ai::tenancy::ordered::MAX_CANDIDATES,
                        "configured protocol root exceeds ordered candidate bound"
                    );
                    let index = candidates.len();
                    candidates.push(Candidate {
                        routing: crate::tenancy::routing::Metadata::from_config(&source, &target),
                        target,
                        projection,
                        credential: credential.clone(),
                    });
                    indices.push(index);
                    attachments.push(bitrouter_ai::tenancy::admission::AdmissionAttachment {
                        inbound_protocol: protocol,
                        candidate_index: ordinal,
                        credential,
                        profile,
                    });
                }
                ensure!(
                    templates.len() - templates_start
                        <= bitrouter_ai::tenancy::ordered::MAX_CANDIDATES,
                    "configured protocol root exceeds catalog template bound"
                );
                if templates
                    .iter()
                    .any(|template| template.inbound == protocol)
                {
                    chains.push(Chain {
                        selector: selector.clone(),
                        inbound,
                        candidates: indices,
                        sort: resolution.prefs.sort,
                    });
                }
            }
            let version = identity(
                resources,
                "root",
                &(
                    id,
                    selector,
                    &resolution.overrides,
                    candidates
                        .iter()
                        .map(|candidate| {
                            (
                                &candidate.projection,
                                &candidate.credential,
                                &candidate.routing,
                            )
                        })
                        .collect::<Vec<_>>(),
                    &attachments,
                    templates
                        .iter()
                        .map(|template| {
                            (
                                &template.descriptor,
                                &template.profile,
                                &template.byok_profile,
                            )
                        })
                        .collect::<Vec<_>>(),
                ),
            )?;
            let root = reference(&exposure.pool_id, ResourceKind::Route, id, &version)?;
            let mut dependencies = vec![root.clone()];
            for attachment in &attachments {
                for reference in [&attachment.credential, &attachment.profile] {
                    if !dependencies.contains(reference) {
                        dependencies.push(reference.clone());
                    }
                }
            }
            roots.insert(
                id.clone(),
                Root {
                    route: Arc::new(RouteData {
                        reference: root.clone(),
                        authority_root: Some(root),
                        admission: Some(attachments),
                        dependencies,
                        selector: selector.clone(),
                        overrides: resolution.overrides,
                        policy: None,
                        chains,
                        candidates,
                    }),
                },
            );
        }
        let mut revisions: Vec<_> = roots.values().map(|root| &root.route.reference).collect();
        revisions.sort_by(|a, b| a.resource_id.as_str().cmp(b.resource_id.as_str()));
        let revision = identity(resources, "snapshot", &revisions)?.try_into()?;
        let mut membership: HashMap<ResourceRef, HashMap<ResourceRef, HashSet<Vec<u8>>>> =
            HashMap::new();
        let mut references: HashSet<_> =
            credentials.keys().chain(profiles.keys()).cloned().collect();
        for root in roots.values() {
            references.insert(root.route.reference.clone());
            for attachment in root.route.admission.iter().flatten() {
                let chain = root
                    .route
                    .chains
                    .iter()
                    .find(|chain| {
                        super::generation_protocol(&chain.inbound).ok()
                            == Some(attachment.inbound_protocol)
                    })
                    .context("configured membership protocol absent")?;
                let index = chain
                    .candidates
                    .get(usize::from(attachment.candidate_index))
                    .context("configured membership ordinal absent")?;
                let candidate = root
                    .route
                    .candidates
                    .get(*index)
                    .context("configured membership candidate absent")?;
                membership
                    .entry(candidate.credential.clone())
                    .or_default()
                    .entry(attachment.profile.clone())
                    .or_default()
                    .insert(candidate.projection.clone());
            }
        }
        let mut heads: HashMap<_, BTreeMap<_, _>> = HashMap::new();
        for reference in references {
            let previous = heads
                .entry(reference.resource_kind)
                .or_default()
                .insert(reference.resource_id.clone(), reference);
            ensure!(
                previous.is_none(),
                "conflicting file catalog resource heads"
            );
        }
        Ok(Self {
            revision,
            installation: resources.installation.clone(),
            pool: exposure.pool_id.clone(),
            roots,
            credentials,
            profiles,
            membership,
            heads,
        })
    }

    pub(in crate::tenancy) fn native_models(
        &self,
        limit: u8,
        permits: impl Fn(&ResourceRef) -> bool,
    ) -> Result<Vec<String>, ErrorCode> {
        let mut models = Vec::new();
        for model in self.roots.keys() {
            for inbound in [
                ApiProtocol::ChatCompletions,
                ApiProtocol::Messages,
                ApiProtocol::Responses,
            ] {
                match self.native_selection(model, &inbound, limit, &permits) {
                    Ok(_) => {
                        models.push(model.clone());
                        break;
                    }
                    Err(ErrorCode::Forbidden) => continue,
                    Err(code) => return Err(code),
                }
            }
        }
        models.sort_unstable();
        Ok(models)
    }

    /// Bind ordinary native input to funded candidates covered by the caller's
    /// current grants. The compiled attachments are in configured dispatch order.
    pub(in crate::tenancy) fn native_selection(
        &self,
        model: &str,
        inbound: &ApiProtocol,
        limit: u8,
        permits: impl Fn(&ResourceRef) -> bool,
    ) -> Result<OrderedCandidateSelection, ErrorCode> {
        self.select_members(model, inbound, usize::from(limit), false, permits)
    }

    /// Named references qualify a physical provider under its own native root.
    /// Other roots may contain the same configured provider as a conversion candidate.
    pub(in crate::tenancy) fn named_native_selection(
        &self,
        model: &str,
        inbound: &ApiProtocol,
        permits: impl Fn(&ResourceRef) -> bool,
    ) -> Result<OrderedCandidateSelection, ErrorCode> {
        self.select_members(
            model,
            inbound,
            bitrouter_ai::tenancy::ordered::MAX_CANDIDATES,
            true,
            permits,
        )
    }

    fn select_members(
        &self,
        model: &str,
        inbound: &ApiProtocol,
        limit: usize,
        only_native: bool,
        permits: impl Fn(&ResourceRef) -> bool,
    ) -> Result<OrderedCandidateSelection, ErrorCode> {
        let root = &self.roots.get(model).ok_or(ErrorCode::NotFound)?.route;
        if !permits(&root.reference) {
            return Err(ErrorCode::Forbidden);
        }
        let protocol =
            super::generation_protocol(inbound).map_err(|_| ErrorCode::CapabilityMismatch)?;
        let members = root
            .admission
            .as_ref()
            .ok_or(ErrorCode::AuthorityUnavailable)?;
        let chain = root
            .chains
            .iter()
            .find(|chain| chain.selector == root.selector && &chain.inbound == inbound);
        let mut candidate_indices = Vec::new();
        for member in members
            .iter()
            .filter(|member| member.inbound_protocol == protocol)
        {
            if only_native
                && !chain
                    .and_then(|chain| chain.candidates.get(usize::from(member.candidate_index)))
                    .and_then(|index| root.candidates.get(*index))
                    .is_some_and(|candidate| &candidate.target.api_protocol == inbound)
            {
                continue;
            }
            if !permits(&member.credential) || !permits(&member.profile) {
                continue;
            }
            candidate_indices.push(member.candidate_index);
            if candidate_indices.len() == limit {
                break;
            }
        }
        if candidate_indices.is_empty() {
            return Err(ErrorCode::Forbidden);
        }
        Ok(OrderedCandidateSelection {
            schema_version: 1,
            admission_mode: AdmissionMode::Profiled,
            route: root.reference.clone(),
            candidate_indices,
            generation_defaults_digest: None,
        })
    }

    /// Only the selected root's Arc is copied; the platform graph is never tenant-owned.
    pub(in crate::tenancy) fn execution(
        &self,
        tenant: &TenantId,
        route: &str,
        authority_revision: AuthorityRevision,
    ) -> Result<RetainedExecutionRevision> {
        let root = self.roots.get(route).context("configured route absent")?;
        Ok(RetainedExecutionRevision {
            installation: self.installation.clone(),
            tenant: tenant.clone(),
            revision: self.revision.clone(),
            authority_revision,
            document: Configuration {
                routes: vec![root.route.reference.clone()],
                policy: None,
                protocol_policy: Default::default(),
                generation_defaults: Some(GenerationDefaults {
                    max_output_tokens: 0,
                    temperature: 1.0,
                }),
                eval_publication: false,
                limits: Limits {
                    active_executions: Some(0),
                    queued_work: 0,
                },
            },
            routes: HashMap::from([(route.to_owned(), root.route.clone())]),
        })
    }

    pub(in crate::tenancy) fn credential(&self, reference: &ResourceRef) -> Option<&str> {
        self.credentials.get(reference).map(String::as_str)
    }

    pub(in crate::tenancy) fn require_membership(
        &self,
        credential: &ResourceRef,
        actual: &crate::gateway::pipeline::types::RoutingTarget,
        pinned: Option<&ResourceRef>,
    ) -> std::result::Result<(), bitrouter_ai::tenancy::operation::ErrorCode> {
        use bitrouter_ai::tenancy::operation::ErrorCode;
        if credential.owner_kind != OwnerKind::OperatorPool
            || credential.owner_id.as_str() != self.pool
        {
            return Ok(());
        }
        let pinned = pinned.ok_or(ErrorCode::Forbidden)?;
        if !self.credentials.contains_key(credential) || !self.profiles.contains_key(pinned) {
            return Err(ErrorCode::Forbidden);
        }
        let projection = target::project(actual).map_err(|_| ErrorCode::Forbidden)?;
        if self
            .membership
            .get(credential)
            .and_then(|profiles| profiles.get(pinned))
            .is_some_and(|projections| projections.contains(&projection))
        {
            return Ok(());
        }
        Err(ErrorCode::Forbidden)
    }

    pub(in crate::tenancy) fn contains(&self, reference: &ResourceRef) -> bool {
        reference.owner_kind == OwnerKind::OperatorPool
            && reference.owner_id.as_str() == self.pool
            && self
                .heads
                .get(&reference.resource_kind)
                .and_then(|heads| heads.get(&reference.resource_id))
                == Some(reference)
    }

    pub(in crate::tenancy) fn extend_facts(
        &self,
        state: &mut crate::tenancy::model::Snapshot,
        references: &[ResourceRef],
    ) {
        let mut admission = (*state.resource_admission).clone();
        for reference in references
            .iter()
            .filter(|reference| self.contains(reference))
        {
            let record = crate::tenancy::resources::lifecycle::Record {
                reference: reference.clone(),
                is_head: true,
                revoked: false,
                authority_revision: state.revision,
            };
            state.resource_lifecycle.insert(record.clone());
            if let Some(profile) = self.profiles.get(reference) {
                admission.record_configured_profile(reference, profile);
                admission.apply_lifecycle(&record);
            }
            if reference.resource_kind == ResourceKind::Route {
                admission.record_profiled_route(reference);
            }
        }
        state.resource_admission = Arc::new(admission);
    }
}

pub(in crate::tenancy) fn canonical_defaults(
    overrides: &crate::gateway::pipeline::routing::PromptOverrides,
) -> Result<bitrouter_ai::tenancy::generation_defaults::CanonicalGenerationDefaultsV1> {
    use bitrouter_ai::tenancy::validation::Validate;
    let mut value = serde_json::Map::from_iter([("schema_version".into(), 1.into())]);
    for name in [
        "temperature",
        "top_p",
        "max_tokens",
        "reasoning_effort",
        "top_k",
        "seed",
        "stop",
        "presence_penalty",
        "frequency_penalty",
    ] {
        if let Some(input) = overrides.params.get(name) {
            value.insert(name.into(), input.clone());
        }
    }
    for alias in ["max_completion_tokens", "max_output_tokens"] {
        if let Some(input) = overrides.params.get(alias) {
            ensure!(
                value
                    .get("max_tokens")
                    .is_none_or(|previous| previous == input),
                "conflicting configured token defaults"
            );
            value.insert("max_tokens".into(), input.clone());
        }
    }
    let defaults: bitrouter_ai::tenancy::generation_defaults::CanonicalGenerationDefaultsV1 =
        serde_json::from_value(serde_json::Value::Object(value))?;
    defaults.validate()?;
    Ok(defaults)
}
