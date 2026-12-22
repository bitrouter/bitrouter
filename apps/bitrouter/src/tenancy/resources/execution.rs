//! Immutable, selected-route execution views. Membership never caches grants.

mod budget;
pub(in crate::tenancy) mod catalog;
mod compact;
mod ordered;
mod retained;
mod target;
mod weight;

use std::{collections::HashMap, sync::Arc};

use anyhow::Result;
use async_trait::async_trait;
use bitrouter_ai::{
    routing::{ModelInfo, SortOrder},
    tenancy::{
        configuration::{Configuration, GenerationDefaults, ResourceRef},
        identity::{AuthorityRevision, InstallationId, RevisionId, TenantId},
        operation::ErrorCode,
    },
    types::{ApiProtocol, ModelOperation},
};
use serde_json::Value;

use crate::{
    config::Config,
    gateway::{
        caller::CallerContext,
        error::{BitrouterError, Result as GatewayResult},
        pipeline::{
            routing::{ModelResolution, PromptOverrides, RoutingPrefs, RoutingTable},
            types::RoutingTarget,
        },
    },
    tenancy::cache::Pin as CachePin,
};

use super::{Envelope, compiler};

pub(in crate::tenancy) fn generation_protocol(
    inbound: &ApiProtocol,
) -> Result<bitrouter_ai::tenancy::ordered::GenerationProtocol> {
    use bitrouter_ai::tenancy::ordered::GenerationProtocol;
    match inbound {
        ApiProtocol::ChatCompletions => Ok(GenerationProtocol::ChatCompletions),
        ApiProtocol::Messages => Ok(GenerationProtocol::Messages),
        ApiProtocol::Responses => Ok(GenerationProtocol::Responses),
        ApiProtocol::Custom(name) if name == bitrouter_ai::tenancy::generate_content::PROTOCOL => {
            Ok(GenerationProtocol::GenerateContent)
        }
        _ => anyhow::bail!("unsupported admission protocol"),
    }
}

pub(super) fn qualify_profiled_target(value: &Value) -> Result<()> {
    let (target, _) = target::decode(value.clone())?;
    anyhow::ensure!(
        target.model_constraints.input_token_counting.is_none()
            && target.api_key_override.is_none()
            && target.api_base_override.is_none()
            && !target.headers.iter().any(|header| header.passthrough()),
        "profiled target requires static ordered execution"
    );
    Ok(())
}

/// A validated retained revision. No mutable source or authority handles live here.
pub(crate) struct RetainedExecutionRevision {
    installation: InstallationId,
    tenant: TenantId,
    revision: RevisionId,
    authority_revision: AuthorityRevision,
    document: Configuration,
    routes: HashMap<String, Arc<RouteData>>,
}

/// The result of the single authenticated decode, consumed without rereading JSON.
pub(super) struct ValidatedEnvelope {
    document: Configuration,

    routes: HashMap<String, Arc<RouteData>>,
}

pub(super) fn validate(envelope: Envelope) -> Result<ValidatedEnvelope> {
    retained::decode(envelope)
}

pub(super) fn validate_with_operation(
    envelope: Envelope,
    operation: Option<&crate::storage::operation_budget::OperationBudget<'_>>,
) -> Result<ValidatedEnvelope> {
    retained::decode_with_operation(envelope, operation)
}

impl ValidatedEnvelope {
    /// Create/activate/restore qualify every exposed route. Integrity-only
    /// reads keep the same authenticated decode without enabling execution.
    pub(super) fn require_capabilities(&self) -> std::result::Result<(), ErrorCode> {
        for route in self.routes.values() {
            route.require_capabilities()?;
        }
        Ok(())
    }
}

impl RetainedExecutionRevision {
    pub(in crate::tenancy) fn native_model_dependencies(&self) -> Vec<ResourceRef> {
        self.routes
            .values()
            .flat_map(|route| route.dependencies.iter())
            .collect::<std::collections::HashSet<_>>()
            .into_iter()
            .cloned()
            .collect()
    }

    pub(in crate::tenancy) fn native_models(
        &self,
        mut permits: impl FnMut(&ResourceRef, &[ResourceRef]) -> bool,
    ) -> Vec<String> {
        let mut models: Vec<_> = self
            .routes
            .iter()
            .filter(|(_, route)| {
                route.chains.iter().any(|chain| {
                    matches!(
                        chain.inbound,
                        ApiProtocol::ChatCompletions
                            | ApiProtocol::Responses
                            | ApiProtocol::Messages
                            | ApiProtocol::Decisions
                    )
                })
            })
            .filter(|(_, route)| permits(&route.reference, &route.dependencies))
            .map(|(model, _)| model.clone())
            .collect();
        models.sort_unstable();
        models
    }

    /// Match Eval evidence to the exact immutable source actually bound to a route.
    pub(in crate::tenancy) fn matches_eval_policy(
        &self,
        reference: &ResourceRef,
        name: &str,
        source_digest: Option<&str>,
        classifier_digest: Option<&str>,
    ) -> bool {
        self.document.policy.as_ref() == Some(reference)
            && self.routes.values().any(|route| {
                let Some(policy) = &route.policy else {
                    return false;
                };
                policy.reference() == reference
                    && policy.name() == name
                    && policy
                        .document()
                        .policies
                        .get(name)
                        .is_some_and(|definition| {
                            classifier_digest.is_none_or(|digest| {
                                definition.classifier_digest.as_deref() == Some(digest)
                            }) && source_digest.is_none_or(|digest| {
                                crate::policy_source::semantic_digest(policy.document())
                                    .is_ok_and(|actual| actual == digest)
                            })
                        })
            })
    }

    /// Resolve the route actually evidenced by an immutable receipt, rather than
    /// any route available in its configuration. The target projection includes
    /// route ownership/id; this revision fixes the exact version of that route.
    pub(in crate::tenancy) fn eval_receipt_policy(
        &self,
        accepted_route: Option<&ResourceRef>,
        targets: &[&bitrouter_ai::tenancy::execution::Target],
    ) -> std::result::Result<Option<&RetainedPolicy>, ErrorCode> {
        if accepted_route.is_none() && targets.is_empty() {
            return Err(ErrorCode::InvalidRequest);
        }
        let mut routes = self.routes.values().filter(|route| {
            accepted_route.is_none_or(|reference| &route.reference == reference)
                && targets.iter().all(|target| {
                    route.candidates.iter().any(|candidate| {
                        candidate.receipt_target(&self.installation, &route.reference, target)
                    })
                })
        });
        let route = routes.next().ok_or(ErrorCode::InvalidRequest)?;
        if routes.next().is_some() {
            return Err(ErrorCode::InvalidRequest);
        }
        Ok(route.policy.as_ref())
    }

    pub(super) fn new(
        installation: InstallationId,
        tenant: TenantId,
        revision: RevisionId,
        authority_revision: AuthorityRevision,
        validated: ValidatedEnvelope,
    ) -> std::result::Result<Self, ErrorCode> {
        let mut value = Self {
            installation,
            tenant,
            revision,
            authority_revision,
            document: validated.document,
            routes: validated.routes,
        };
        compact::identifiers(&mut value)?;
        Ok(value)
    }

    pub(crate) fn installation_id(&self) -> &InstallationId {
        &self.installation
    }
    pub(crate) fn tenant_id(&self) -> &TenantId {
        &self.tenant
    }
    pub(crate) fn revision_id(&self) -> &RevisionId {
        &self.revision
    }
    pub(crate) fn is_configured(&self) -> bool {
        !self.routes.is_empty()
            && self
                .routes
                .values()
                .all(|route| route.authority_root.is_some())
    }

    pub(crate) fn document(&self) -> &Configuration {
        &self.document
    }

    pub(crate) fn authority_revision(&self) -> AuthorityRevision {
        self.authority_revision
    }

    pub(crate) fn retained_heap_bytes(&self) -> std::result::Result<usize, ErrorCode> {
        weight::retained_heap_bytes(self)
    }

    /// Match the literal public resource ID, without trimming or selector parsing.
    fn selected_data(
        &self,
        raw_model: &str,
        inbound: &ApiProtocol,
    ) -> std::result::Result<RetainedRoute, ErrorCode> {
        if matches!(inbound, ApiProtocol::Custom(name) if name != bitrouter_ai::tenancy::generate_content::PROTOCOL)
        {
            return Err(ErrorCode::InvalidRequest);
        }
        let data = self.routes.get(raw_model).ok_or(ErrorCode::NotFound)?;
        if !data
            .chains
            .iter()
            .any(|chain| chain.selector == data.selector && chain.inbound == *inbound)
        {
            return Err(ErrorCode::InvalidRequest);
        }
        Ok(RetainedRoute {
            data: data.clone(),
            selection: RouteSelection::Wire(inbound.clone()),
            ordered: None,
            named_chains: None,
            generation_defaults: self.document.generation_defaults.clone(),
            _revision: None,
        })
    }

    /// Uncached decoder fixtures do not participate in a live service budget.
    #[cfg(test)]
    pub(crate) fn select(
        &self,
        raw_model: &str,
        inbound: &ApiProtocol,
    ) -> std::result::Result<Arc<RetainedRoute>, ErrorCode> {
        self.selected_data(raw_model, inbound).map(Arc::new)
    }
}

impl CachePin<RetainedExecutionRevision> {
    /// Discover native generation roots under the same immutable route, using
    /// the submitted protocol to break ties. Keep each policy selector separate.
    pub(in crate::tenancy) fn named_discovery(
        &self,
        model: &str,
        inbound: &ApiProtocol,
    ) -> std::result::Result<RetainedRoute, ErrorCode> {
        let data = self.routes.get(model).ok_or(ErrorCode::NotFound)?;
        let mut chains = Vec::<(String, Vec<usize>)>::new();
        for protocol in [
            inbound,
            &ApiProtocol::ChatCompletions,
            &ApiProtocol::Responses,
            &ApiProtocol::Messages,
        ] {
            for chain in data
                .chains
                .iter()
                .filter(|chain| &chain.inbound == protocol)
            {
                let at = chains
                    .iter()
                    .position(|(name, _)| name == &chain.selector)
                    .unwrap_or_else(|| {
                        chains.push((chain.selector.clone(), Vec::new()));
                        chains.len() - 1
                    });
                for index in &chain.candidates {
                    if !chains[at].1.contains(index) {
                        chains[at].1.push(*index);
                    }
                }
            }
        }
        if !chains.iter().any(|(name, _)| name == &data.selector) {
            return Err(ErrorCode::CapabilityMismatch);
        }
        Ok(RetainedRoute {
            data: data.clone(),
            selection: RouteSelection::Wire(inbound.clone()),
            ordered: None,
            named_chains: Some(chains),
            generation_defaults: self.document.generation_defaults.clone(),
            _revision: Some(self.clone()),
        })
    }

    /// Every escaping route retains the entire charged revision, including its
    /// unselected routes. A selected route cannot outlive cache accounting.
    pub(crate) fn select(
        &self,
        raw_model: &str,
        inbound: &ApiProtocol,
    ) -> std::result::Result<Arc<RetainedRoute>, ErrorCode> {
        let mut route = self.selected_data(raw_model, inbound)?;
        route._revision = Some(self.clone());
        Ok(Arc::new(route))
    }
}

enum RouteSelection {
    Wire(ApiProtocol),
}

impl RouteSelection {
    fn operation(&self) -> ModelOperation {
        match self {
            Self::Wire(inbound) => inbound.operation(),
        }
    }

    fn accepts(&self, prefs: &RoutingPrefs) -> bool {
        prefs.operation == self.operation()
            && match self {
                Self::Wire(inbound) => prefs.inbound_protocol.as_ref().is_none_or(|p| p == inbound),
            }
    }
}

/// One request's selection-bound view of exactly one qualified route.
pub(crate) struct RetainedRoute {
    data: Arc<RouteData>,
    selection: RouteSelection,
    ordered: Option<ordered::Selection>,
    named_chains: Option<Vec<(String, Vec<usize>)>>,
    generation_defaults: Option<GenerationDefaults>,
    _revision: Option<CachePin<RetainedExecutionRevision>>,
}

struct RouteData {
    reference: ResourceRef,
    authority_root: Option<ResourceRef>,
    admission: Option<Vec<bitrouter_ai::tenancy::admission::AdmissionAttachment>>,
    dependencies: Vec<ResourceRef>,
    selector: String,
    overrides: PromptOverrides,
    policy: Option<RetainedPolicy>,
    chains: Vec<Chain>,
    candidates: Vec<Candidate>,
}

impl RouteData {
    fn require_capabilities(&self) -> std::result::Result<(), ErrorCode> {
        // A retained routing artifact owns routing, never provider-global state.
        // Keep old encrypted bytes readable, but reject execution qualification
        // even when another inbound wire would hide these supplemental extras.
        if ["previous_response_id", "conversation"]
            .iter()
            .any(|field| {
                self.overrides
                    .params
                    .get(*field)
                    .is_some_and(|value| !value.is_null())
            })
        {
            return Err(ErrorCode::InvalidRequest);
        }
        match &self.policy {
            Some(policy) => policy.require_capabilities(),
            None => Ok(()),
        }
    }
}

struct Chain {
    selector: String,
    inbound: ApiProtocol,
    candidates: Vec<usize>,
    sort: SortOrder,
}

struct Candidate {
    target: RoutingTarget,
    projection: Vec<u8>,
    credential: ResourceRef,
    routing: crate::tenancy::routing::Metadata,
}

impl Candidate {
    fn receipt_target(
        &self,
        installation: &InstallationId,
        route: &ResourceRef,
        target: &bitrouter_ai::tenancy::execution::Target,
    ) -> bool {
        // Receipts retain opaque configured-slot identities. Reuse their exact
        // projection; raw account/credential names cannot establish a match.
        crate::tenancy::receipts::journal::project_target(
            installation,
            route,
            &self.credential,
            &self.target.provider_name,
            &self.target.service_id,
            self.target.account_label.as_deref(),
        )
        .is_ok_and(|expected| {
            expected.provider_id == target.provider_id
                && expected.model_id == target.model_id
                && expected.account_id == target.account_id
                && expected.credential_id == target.credential_id
                && expected.credential_version == target.credential_version
        })
    }
}

/// Immutable policy artifact plus the explicit routing source it was bound to.
pub(crate) struct RetainedPolicy {
    reference: ResourceRef,
    name: String,
    document: Arc<bitrouter_ai::policy::Document>,
    routing_source: Arc<Value>,
}

impl RetainedPolicy {
    fn require_capabilities(&self) -> std::result::Result<(), ErrorCode> {
        let config = self.configuration()?;
        crate::policy_source::validate_for_config(&config, self.document())
            .map_err(|_| ErrorCode::CapabilityMismatch)
    }

    pub(crate) fn reference(&self) -> &ResourceRef {
        &self.reference
    }
    pub(crate) fn name(&self) -> &str {
        &self.name
    }
    pub(crate) fn document(&self) -> &bitrouter_ai::policy::Document {
        &self.document
    }

    /// Parse only the retained explicit source for PolicyRuntime::from_document.
    /// No environment substitution, registry, credential backend or file is read;
    /// executable candidates still come exclusively from the retained chains.
    pub(crate) fn configuration(&self) -> std::result::Result<Config, ErrorCode> {
        compiler::routing_config(&self.routing_source)
            .map(|(config, _)| config)
            .map_err(|_| ErrorCode::AuthorityUnavailable)
    }
}

impl RetainedRoute {
    /// Counting has no policy selection, input rewriting or fallback. A
    /// deployment may narrow a larger root to its one immutable candidate.
    pub(in crate::tenancy) fn input_count_target(
        &self,
    ) -> std::result::Result<RoutingTarget, ErrorCode> {
        if self.policy().is_some() || !self.overrides().is_empty() {
            return Err(ErrorCode::CapabilityMismatch);
        }
        let mut chains = self.selected_chains();
        let (_, indices) = chains.next().ok_or(ErrorCode::NotFound)?;
        if chains.next().is_some() || indices.len() != 1 {
            return Err(ErrorCode::CapabilityMismatch);
        }
        self.data
            .candidates
            .get(indices[0])
            .map(|candidate| candidate.target.clone())
            .ok_or(ErrorCode::AuthorityUnavailable)
    }

    #[cfg(any(feature = "otel-http", feature = "otel-grpc"))]
    pub(crate) fn inbound_protocol(&self) -> Option<&ApiProtocol> {
        match &self.selection {
            RouteSelection::Wire(protocol) => Some(protocol),
        }
    }

    /// Technical metadata for exactly the retained credential-bound target.
    pub(crate) fn routing_metadata(
        &self,
        target: &RoutingTarget,
    ) -> std::result::Result<&crate::tenancy::routing::Metadata, ErrorCode> {
        Ok(&self.candidate(target)?.routing)
    }

    /// Sort preference belongs to the authenticated selected source, including
    /// policy tiers. The selector is already resolved by the pipeline; public
    /// resource IDs must not be reinterpreted here.
    pub(crate) fn routing_sort(&self, selector: &str) -> std::result::Result<SortOrder, ErrorCode> {
        self.data
            .chains
            .iter()
            .find(|chain| chain.selector == selector)
            .map(|chain| chain.sort)
            .ok_or(ErrorCode::Forbidden)
    }

    /// Admission checks only the literal selected route, before acquiring a
    /// lease. Unused policy documents do not confer or require capabilities.
    pub(crate) fn require_capabilities(&self) -> std::result::Result<(), ErrorCode> {
        self.data.require_capabilities()
    }

    /// Filter discovered candidates, or validate the entire explicit ordered list.
    pub(in crate::tenancy) fn qualify_named<E>(
        &mut self,
        discover: bool,
        limit: usize,
        check: impl Fn(&RoutingTarget) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        if let Some(ref mut chains) = self.named_chains {
            let mut failure = None;
            for (_, indices) in chains.iter_mut() {
                indices.retain(|index| match check(&self.data.candidates[*index].target) {
                    Ok(()) => true,
                    Err(error) => {
                        failure.get_or_insert(error);
                        false
                    }
                });
            }
            if chains.iter().all(|(_, indices)| indices.is_empty())
                && let Some(error) = failure
            {
                return Err(error);
            }
        } else if let Some(ref mut selected) = self.ordered {
            if discover {
                selected.filter(limit, |index| check(&self.data.candidates[index].target))?;
                return Ok(());
            }
            for index in &selected.candidates {
                check(&self.data.candidates[*index].target)?;
            }
        }
        Ok(())
    }

    pub(in crate::tenancy) fn require_native_execution(
        &self,
        inbound: &ApiProtocol,
    ) -> std::result::Result<(), ErrorCode> {
        let permitted = |index: &usize| {
            self.data
                .candidates
                .get(*index)
                .is_some_and(|candidate| candidate.target.api_protocol == *inbound)
        };
        let supported = if let Some(ordered) = &self.ordered {
            ordered.candidates.iter().all(permitted)
        } else {
            self.data
                .chains
                .iter()
                .filter(|chain| &chain.inbound == inbound)
                .flat_map(|chain| &chain.candidates)
                .all(permitted)
        };
        if supported {
            Ok(())
        } else {
            Err(ErrorCode::CapabilityMismatch)
        }
    }

    /// Configuration defaults enter canonical fields before routing, accounting
    /// or rendering. Explicit request values win; Decisions has no generation
    /// fields. The compiler-v1 retained bytes remain compatible on disk.
    pub(crate) fn apply_generation_defaults(
        &self,
        input: &mut crate::gateway::pipeline::types::PipelineInput,
    ) {
        if self.data.authority_root.is_some() {
            if let crate::gateway::pipeline::types::PipelineInput::Generation(prompt) = input {
                if prompt.system.is_none() {
                    prompt.system.clone_from(&self.data.overrides.system_prompt);
                }
                if let Ok(defaults) = catalog::canonical_defaults(&self.data.overrides) {
                    crate::tenancy::execution::generation_defaults::apply(
                        &defaults,
                        &mut prompt.params,
                    );
                }
                crate::gateway::pipeline::context::apply_parameter_defaults(
                    &mut prompt.params,
                    self.data.overrides.params.iter().filter(|(name, _)| {
                        !matches!(
                            name.as_str(),
                            "temperature"
                                | "top_p"
                                | "max_tokens"
                                | "max_completion_tokens"
                                | "max_output_tokens"
                                | "reasoning_effort"
                                | "top_k"
                                | "seed"
                                | "stop"
                                | "presence_penalty"
                                | "frequency_penalty"
                        )
                    }),
                );
            }
            return;
        }
        // Without configured defaults an omitted output limit or temperature
        // stays omitted, so the provider applies its own protocol default.
        if let (Some(defaults), Some(prompt)) =
            (&self.generation_defaults, input.generation_prompt_mut())
        {
            prompt
                .params
                .max_tokens
                .get_or_insert(defaults.max_output_tokens);
            prompt
                .params
                .temperature
                .get_or_insert(defaults.temperature);
        }
    }

    /// Exact private candidate identity, used to bind authentication to the same
    /// approved candidate at send time. These bytes contain no credential secret.
    pub(crate) fn candidate_key(
        &self,
        candidate: &RoutingTarget,
    ) -> std::result::Result<Vec<u8>, ErrorCode> {
        Ok(self.candidate(candidate)?.projection.clone())
    }

    pub(crate) fn reference(&self) -> &ResourceRef {
        &self.data.reference
    }
    pub(crate) fn dependencies(&self) -> &[ResourceRef] {
        self.ordered
            .as_ref()
            .map_or(&self.data.dependencies, |selection| &selection.dependencies)
    }
    pub(crate) fn policy(&self) -> Option<&RetainedPolicy> {
        self.data.policy.as_ref()
    }

    /// Candidate membership only. The caller must check live CredentialUse and
    /// execution authority separately, including after all waits and refreshes.
    pub(crate) fn match_candidate(
        &self,
        candidate: &RoutingTarget,
    ) -> std::result::Result<ResourceRef, ErrorCode> {
        Ok(self.candidate(candidate)?.credential.clone())
    }

    pub(in crate::tenancy) fn require_oauth_messages(
        &self,
        target: &RoutingTarget,
    ) -> std::result::Result<(), ErrorCode> {
        if !matches!(self.selection, RouteSelection::Wire(ApiProtocol::Messages))
            || target.api_protocol != ApiProtocol::Messages
            || target.provider_name != "claude-code"
            || self.data.policy.is_some()
            || self
                .selected_chains()
                .any(|(_, indices)| indices.len() != 1)
            || target.headers.iter().any(|header| {
                header.passthrough()
                    || matches!(
                        header.name().as_str(),
                        "authorization"
                            | "x-api-key"
                            | "anthropic-version"
                            | "anthropic-beta"
                            | "user-agent"
                            | "x-app"
                    )
            })
        {
            return Err(ErrorCode::CapabilityMismatch);
        }
        self.candidate(target)?;
        Ok(())
    }

    fn candidate(&self, candidate: &RoutingTarget) -> std::result::Result<&Candidate, ErrorCode> {
        let projection = target::project(candidate).map_err(|_| ErrorCode::Forbidden)?;
        self.selected_chains()
            .flat_map(|(_, indices)| indices)
            .filter_map(|index| self.data.candidates.get(*index))
            .find(|retained| retained.projection == projection)
            .ok_or(ErrorCode::Forbidden)
    }

    fn selected_chains(&self) -> impl Iterator<Item = (&str, &[usize])> {
        let ordered = self
            .ordered
            .as_ref()
            .map(|selection| (self.data.selector.as_str(), selection.candidates.as_slice()));
        let wire = self
            .data
            .chains
            .iter()
            .filter(|_| self.ordered.is_none() && self.named_chains.is_none())
            .filter_map(|chain| match &self.selection {
                RouteSelection::Wire(inbound) if chain.inbound == *inbound => {
                    Some((chain.selector.as_str(), chain.candidates.as_slice()))
                }
                _ => None,
            });
        let named = self
            .named_chains
            .iter()
            .flatten()
            .map(|(name, indices)| (name.as_str(), indices.as_slice()));
        ordered.into_iter().chain(wire).chain(named)
    }

    fn selector<'a>(&'a self, model: &'a str, raw: bool) -> GatewayResult<&'a str> {
        let selector = if raw && model == self.data.reference.resource_id.as_str() {
            self.data.selector.as_str()
        } else {
            model
        };
        if self
            .selected_chains()
            .any(|(selected, _)| selected == selector)
        {
            Ok(selector)
        } else {
            Err(BitrouterError::NotFound(
                "model is outside the selected retained route".into(),
            ))
        }
    }

    pub(in crate::tenancy) fn overrides(&self) -> PromptOverrides {
        if self.data.authority_root.is_some()
            || self.selection.operation() == ModelOperation::Decisions
        {
            PromptOverrides::default()
        } else {
            let mut overrides = self.data.overrides.clone();
            // Every token-limit spelling and temperature is supplied by the
            // canonical configuration/request fields, not a wire-shaped extra.
            for field in [
                "max_tokens",
                "max_completion_tokens",
                "max_output_tokens",
                "temperature",
            ] {
                overrides.params.remove(field);
            }
            overrides
        }
    }

    fn chain(
        &self,
        model: &str,
        prefs: &RoutingPrefs,
        raw: bool,
    ) -> GatewayResult<Vec<RoutingTarget>> {
        if !self.selection.accepts(prefs)
            || !prefs.require_tags.is_empty()
            || prefs.sort != SortOrder::default()
        {
            return Err(BitrouterError::bad_request(
                "unsupported retained routing preferences",
            ));
        }
        let selector = self.selector(model, raw)?;
        let (_, indices) = self
            .selected_chains()
            .find(|(selected, _)| *selected == selector)
            .ok_or_else(|| BitrouterError::NotFound("retained chain unavailable".into()))?;
        let mut targets = Vec::new();
        for index in indices {
            let target = &self
                .data
                .candidates
                .get(*index)
                .ok_or_else(|| BitrouterError::internal("invalid retained target index"))?
                .target;
            if (!prefs.only.is_empty() && !prefs.only.contains(&target.provider_name))
                || prefs.ignore.contains(&target.provider_name)
            {
                continue;
            }
            // Match ordinary routing: capabilities are positive observations,
            // never an exhaustive denylist. Missing facts remain unknown; actual
            // protocol/request feasibility is checked by the execution pipeline.
            let mut owned = target.clone();
            // Public RoutingTarget cannot carry the private cache pin. Header
            // clones otherwise retain shared Bytes allocations after eviction.
            // The remaining target fields clone into independently owned data.
            owned.headers = target
                .headers
                .iter()
                .map(crate::gateway::pipeline::types::OutboundHeaderRule::detached)
                .collect::<GatewayResult<_>>()?;
            targets.push(owned);
        }
        if targets.is_empty() {
            return Err(BitrouterError::NotFound(
                "no retained target satisfies the request".into(),
            ));
        }
        Ok(targets)
    }
}

#[async_trait]
impl RoutingTable for RetainedRoute {
    async fn resolve_model(&self, model: &str) -> GatewayResult<ModelResolution> {
        let selector = self.selector(model, true)?;
        let mut resolved = ModelResolution::passthrough(selector);
        if selector == self.data.selector {
            resolved.overrides = self.overrides();
            resolved.policy = self.data.policy.as_ref().map(|policy| policy.name.clone());
        }
        Ok(resolved)
    }

    async fn route_chain(
        &self,
        model: &str,
        prefs: &RoutingPrefs,
        _caller: &CallerContext,
    ) -> GatewayResult<Vec<RoutingTarget>> {
        self.chain(model, prefs, true)
    }

    async fn route_resolved(
        &self,
        model: &str,
        prefs: &RoutingPrefs,
        _caller: &CallerContext,
    ) -> GatewayResult<Vec<RoutingTarget>> {
        self.chain(model, prefs, false)
    }

    fn canonical_model_id(&self, model: &str, target: &RoutingTarget) -> Option<String> {
        (self.selector(model, true).is_ok() && self.match_candidate(target).is_ok())
            .then(|| self.data.reference.resource_id.to_string())
    }

    fn list_models(&self) -> Vec<ModelInfo> {
        self.model_info(self.data.reference.resource_id.as_str())
            .into_iter()
            .collect()
    }

    fn model_info(&self, model: &str) -> Option<ModelInfo> {
        if model != self.data.reference.resource_id.as_str() {
            return None;
        }
        let mut providers = Vec::new();
        for candidate in self
            .selected_chains()
            .flat_map(|(_, indices)| indices)
            .filter_map(|index| self.data.candidates.get(*index))
        {
            if !providers.contains(&candidate.target.provider_name) {
                providers.push(candidate.target.provider_name.clone());
            }
        }
        Some(ModelInfo {
            id: model.to_owned(),
            providers,
        })
    }
}
