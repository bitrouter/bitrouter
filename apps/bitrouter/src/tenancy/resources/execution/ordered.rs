//! A request-local ordered subset of one retained protocol root.
//!
//! Public ordinals address the persisted root sequence, never the deduplicated
//! private candidate vector. This view narrows membership without mutating the
//! cached revision or granting authority over any resource.

use super::*;
use bitrouter_ai::tenancy::{
    admission::AdmissionMode,
    authority::ResourceKind,
    ordered::{AcceptedSelection, CandidateDescriptor, CandidateManifest, GenerationProtocol},
    validation::Validate,
};
use std::collections::HashSet;

pub(super) struct Selection {
    pub(super) candidates: Vec<usize>,
    pub(super) dependencies: Vec<ResourceRef>,
    ordinals: Vec<u16>,
    origins: Vec<(GenerationProtocol, u16)>,
}

impl Selection {
    /// Preserve candidate, journal key and deployment identity in lockstep.
    pub(super) fn filter<E>(
        &mut self,
        limit: usize,
        check: impl Fn(usize) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut keep = Vec::new();
        let mut reason = None;
        for (rank, index) in self.candidates.iter().enumerate() {
            match check(*index) {
                Ok(()) => {
                    keep.push(rank);
                    if keep.len() == limit {
                        break;
                    }
                }
                Err(error) => {
                    reason.get_or_insert(error);
                }
            }
        }
        if keep.is_empty()
            && let Some(failure) = reason
        {
            return Err(failure);
        }
        self.candidates = keep.iter().map(|rank| self.candidates[*rank]).collect();
        self.ordinals = keep.iter().map(|rank| self.ordinals[*rank]).collect();
        if !self.origins.is_empty() {
            self.origins = keep.iter().map(|rank| self.origins[*rank]).collect();
            // The immutable origin is the identity. Journal keys for mixed
            // roots address the admitted subset and must fit the legacy bound.
            self.ordinals = (0u16..).take(keep.len()).collect();
        }
        Ok(())
    }
}

impl RetainedExecutionRevision {
    fn ordered_base(
        &self,
        reference: &ResourceRef,
        inbound: &ApiProtocol,
    ) -> std::result::Result<RetainedRoute, ErrorCode> {
        if self.document.policy.is_some()
            || self.document.eval_publication
            || super::generation_protocol(inbound).is_err()
        {
            return Err(ErrorCode::CapabilityMismatch);
        }
        let route = self.selected_data(reference.resource_id.as_str(), inbound)?;
        if route.reference() != reference {
            return Err(ErrorCode::CapabilityMismatch);
        }
        route.ordered_root()?;
        Ok(route)
    }

    fn selected_ordered_data(
        &self,
        reference: &ResourceRef,
        inbound: &ApiProtocol,
        ordinals: &[u16],
    ) -> std::result::Result<RetainedRoute, ErrorCode> {
        let mut route = self.ordered_base(reference, inbound)?;
        route.narrow(ordinals)?;
        Ok(route)
    }

    pub(in crate::tenancy) fn candidate_manifest(
        &self,
        reference: &ResourceRef,
        inbound_protocol: GenerationProtocol,
        authority_revision: AuthorityRevision,
    ) -> std::result::Result<CandidateManifest, ErrorCode> {
        let inbound = match inbound_protocol {
            GenerationProtocol::ChatCompletions => ApiProtocol::ChatCompletions,
            GenerationProtocol::Messages => ApiProtocol::Messages,
            GenerationProtocol::Responses => ApiProtocol::Responses,
            GenerationProtocol::GenerateContent => {
                ApiProtocol::Custom(bitrouter_ai::tenancy::generate_content::PROTOCOL.into())
            }
        };
        let route = self.ordered_base(reference, &inbound)?;
        let candidates = route
            .ordered_root()?
            .candidates
            .iter()
            .enumerate()
            .map(|(ordinal, index)| {
                let candidate = route
                    .data
                    .candidates
                    .get(*index)
                    .ok_or(ErrorCode::AuthorityUnavailable)?;
                let target = crate::tenancy::receipts::journal::project_target(
                    &self.installation,
                    reference,
                    &candidate.credential,
                    &candidate.target.provider_name,
                    &candidate.target.service_id,
                    candidate.target.account_label.as_deref(),
                )
                .map_err(|_| ErrorCode::CapabilityMismatch)?;
                Ok(CandidateDescriptor {
                    admission_profile: route
                        .profile_for_ordinal(
                            u16::try_from(ordinal).map_err(|_| ErrorCode::CapacityExceeded)?,
                        )?
                        .cloned(),
                    candidate_index: u16::try_from(ordinal)
                        .map_err(|_| ErrorCode::CapacityExceeded)?,
                    target,
                    credential: candidate.credential.clone(),
                })
            })
            .collect::<std::result::Result<Vec<_>, ErrorCode>>()?;
        let manifest = CandidateManifest {
            schema_version: 1,
            admission_mode: route.admission_mode(),
            runtime_observation: None,
            installation_id: self.installation.clone(),
            tenant_id: self.tenant.clone(),
            execution_revision: self.revision.clone(),
            authority_revision,
            route: reference.clone(),
            inbound_protocol,
            candidates,
        };
        manifest
            .validate()
            .map_err(|_| ErrorCode::CapacityExceeded)?;
        Ok(manifest)
    }

    #[cfg(test)]
    pub(in crate::tenancy) fn select_ordered_for_test(
        &self,
        reference: &ResourceRef,
        inbound: &ApiProtocol,
        ordinals: &[u16],
    ) -> std::result::Result<Arc<RetainedRoute>, ErrorCode> {
        self.selected_ordered_data(reference, inbound, ordinals)
            .map(Arc::new)
    }
}

impl CachePin<RetainedExecutionRevision> {
    /// Combine separately checked native roots while preserving every credential
    /// and enforcing ordered-route restrictions on each individual entry.
    pub(in crate::tenancy) fn select_named_targets(
        &self,
        selection: &bitrouter_ai::tenancy::ordered::OrderedCandidateSelection,
        inbound: &ApiProtocol,
        origins: &[(GenerationProtocol, u16)],
    ) -> std::result::Result<Arc<RetainedRoute>, ErrorCode> {
        if origins.is_empty() || origins.len() != selection.candidate_indices.len() {
            return Err(ErrorCode::InvalidRequest);
        }
        let native = origins
            .iter()
            .all(|(protocol, _)| generation_protocol(inbound).ok() == Some(*protocol));
        if native && origins.len() <= bitrouter_ai::tenancy::ordered::MAX_ATTEMPTS {
            let route = self.select_ordered(
                &selection.route,
                inbound,
                &selection.candidate_indices,
                selection.admission_mode,
            )?;
            route.require_native_execution(inbound)?;
            return Ok(route);
        }
        let mut base = None;
        let mut selected = Selection {
            candidates: Vec::new(),
            dependencies: Vec::new(),
            ordinals: selection.candidate_indices.clone(),
            origins: if native { Vec::new() } else { origins.to_vec() },
        };
        for (protocol, ordinal) in origins {
            let root = match protocol {
                GenerationProtocol::ChatCompletions => ApiProtocol::ChatCompletions,
                GenerationProtocol::Messages => ApiProtocol::Messages,
                GenerationProtocol::Responses => ApiProtocol::Responses,
                GenerationProtocol::GenerateContent => return Err(ErrorCode::CapabilityMismatch),
            };
            let mut route = self.selected_ordered_data(&selection.route, &root, &[*ordinal])?;
            if route.admission_mode() != selection.admission_mode {
                return Err(ErrorCode::CapabilityMismatch);
            }
            let part = route
                .ordered
                .take()
                .ok_or(ErrorCode::AuthorityUnavailable)?;
            let index = *part
                .candidates
                .first()
                .ok_or(ErrorCode::AuthorityUnavailable)?;
            if route
                .data
                .candidates
                .get(index)
                .is_none_or(|c| c.target.api_protocol != root)
            {
                return Err(ErrorCode::CapabilityMismatch);
            }
            if selection.admission_mode == AdmissionMode::Unprofiled
                && selected.candidates.contains(&index)
            {
                return Err(ErrorCode::InvalidRequest);
            }
            selected.candidates.push(index);
            for reference in part.dependencies {
                if !selected.dependencies.contains(&reference) {
                    selected.dependencies.push(reference);
                }
            }
            base.get_or_insert(route);
        }
        let mut route = base.ok_or(ErrorCode::InvalidRequest)?;
        route.selection = RouteSelection::Wire(inbound.clone());
        route.ordered = Some(selected);
        route._revision = Some(self.clone());
        Ok(Arc::new(route))
    }

    pub(crate) fn select_ordered(
        &self,
        reference: &ResourceRef,
        inbound: &ApiProtocol,
        ordinals: &[u16],
        mode: AdmissionMode,
    ) -> std::result::Result<Arc<RetainedRoute>, ErrorCode> {
        let mut route = self.selected_ordered_data(reference, inbound, ordinals)?;
        if route.admission_mode() != mode {
            return Err(ErrorCode::CapabilityMismatch);
        }
        route._revision = Some(self.clone());
        Ok(Arc::new(route))
    }
}

impl RetainedRoute {
    pub(crate) fn admission_mode(&self) -> AdmissionMode {
        if self.data.admission.is_some() {
            AdmissionMode::Profiled
        } else {
            AdmissionMode::Unprofiled
        }
    }

    fn profile_for_ordinal(
        &self,
        ordinal: u16,
    ) -> std::result::Result<Option<&ResourceRef>, ErrorCode> {
        let RouteSelection::Wire(inbound) = &self.selection;
        self.profile_for_origin(
            generation_protocol(inbound).map_err(|_| ErrorCode::CapabilityMismatch)?,
            ordinal,
        )
    }

    fn profile_for_origin(
        &self,
        protocol: GenerationProtocol,
        ordinal: u16,
    ) -> std::result::Result<Option<&ResourceRef>, ErrorCode> {
        let Some(attachments) = &self.data.admission else {
            return Ok(None);
        };
        attachments
            .iter()
            .find(|item| item.inbound_protocol == protocol && item.candidate_index == ordinal)
            .map(|item| Some(&item.profile))
            .ok_or(ErrorCode::AuthorityUnavailable)
    }

    fn ordered_root(&self) -> std::result::Result<&Chain, ErrorCode> {
        if self.ordered.is_some() || self.data.policy.is_some() {
            return Err(ErrorCode::CapabilityMismatch);
        }
        if [
            "previous_response_id",
            "conversation",
            "context_management",
            "cachedContent",
        ]
        .iter()
        .any(|field| {
            self.data
                .overrides
                .params
                .get(*field)
                .is_some_and(|value| !value.is_null())
        }) {
            return Err(ErrorCode::CapabilityMismatch);
        }
        let RouteSelection::Wire(inbound) = &self.selection;
        let root = self
            .data
            .chains
            .iter()
            .find(|chain| chain.selector == self.data.selector && chain.inbound == *inbound)
            .ok_or(ErrorCode::CapabilityMismatch)?;
        if root.candidates.len() > 256 {
            return Err(ErrorCode::CapacityExceeded);
        }
        // A dependency not explained by this static root is mandatory and may
        // not be removed merely because the caller supplied a shorter list.
        if self.data.dependencies.iter().any(|reference| {
            reference != self.reference()
                && self.data.authority_root.as_ref() != Some(reference)
                && !(self.data.authority_root.is_some()
                    && reference.owner_kind == bitrouter_ai::tenancy::authority::OwnerKind::Tenant
                    && reference.resource_kind == ResourceKind::Route)
                && !self.data.admission.as_ref().is_some_and(|attachments| {
                    attachments.iter().any(|item| &item.profile == reference)
                })
                && (reference.resource_kind != ResourceKind::Credential
                    || !self
                        .data
                        .candidates
                        .iter()
                        .any(|candidate| candidate.credential == *reference))
        }) {
            return Err(ErrorCode::CapabilityMismatch);
        }
        Ok(root)
    }

    fn narrow(&mut self, ordinals: &[u16]) -> std::result::Result<(), ErrorCode> {
        if !(1..=64).contains(&ordinals.len())
            || ordinals.iter().collect::<HashSet<_>>().len() != ordinals.len()
        {
            return Err(ErrorCode::InvalidRequest);
        }
        let root = self.ordered_root()?;
        let mut candidates = Vec::with_capacity(ordinals.len());
        let mut dependencies = vec![
            self.data
                .authority_root
                .as_ref()
                .unwrap_or(self.reference())
                .clone(),
        ];
        if self.data.authority_root.is_some() {
            for reference in self.data.dependencies.iter().filter(|reference| {
                reference.owner_kind == bitrouter_ai::tenancy::authority::OwnerKind::Tenant
                    && reference.resource_kind == ResourceKind::Route
            }) {
                if !dependencies.contains(reference) {
                    dependencies.push(reference.clone());
                }
            }
        }
        for ordinal in ordinals {
            let index = *root
                .candidates
                .get(usize::from(*ordinal))
                .ok_or(ErrorCode::InvalidRequest)?;
            if self.admission_mode() == AdmissionMode::Unprofiled && candidates.contains(&index) {
                return Err(ErrorCode::InvalidRequest);
            }
            let candidate = self
                .data
                .candidates
                .get(index)
                .ok_or(ErrorCode::AuthorityUnavailable)?;
            if candidate
                .target
                .model_constraints
                .input_token_counting
                .is_some()
                || candidate.target.api_key_override.is_some()
                || candidate.target.api_base_override.is_some()
                || candidate
                    .target
                    .headers
                    .iter()
                    .any(|header| header.passthrough())
            {
                return Err(ErrorCode::CapabilityMismatch);
            }
            candidates.push(index);
            if !dependencies.contains(&candidate.credential) {
                dependencies.push(candidate.credential.clone());
            }
            if let Some(profile) = self.profile_for_ordinal(*ordinal)?
                && !dependencies.contains(profile)
            {
                dependencies.push(profile.clone());
            }
        }
        self.ordered = Some(Selection {
            candidates,
            dependencies,
            ordinals: ordinals.to_vec(),
            origins: Vec::new(),
        });
        Ok(())
    }

    pub(crate) fn is_ordered(&self) -> bool {
        self.ordered.is_some()
    }

    /// Bind a private execution cursor to its exact retained root entry. Equal
    /// target projections at different ordinals remain distinct entries.
    pub(in crate::tenancy) fn reached_profile(
        &self,
        rank: usize,
        target: &RoutingTarget,
    ) -> std::result::Result<(u16, &ResourceRef), ErrorCode> {
        let selection = self.ordered.as_ref().ok_or(ErrorCode::CapabilityMismatch)?;
        let ordinal = *selection.ordinals.get(rank).ok_or(ErrorCode::Forbidden)?;
        let index = *selection.candidates.get(rank).ok_or(ErrorCode::Forbidden)?;
        let candidate = self
            .data
            .candidates
            .get(index)
            .ok_or(ErrorCode::AuthorityUnavailable)?;
        if candidate.projection != self.candidate_key(target)? {
            return Err(ErrorCode::Forbidden);
        }
        let (protocol, source_ordinal) = self.named_origin(ordinal).ok_or(ErrorCode::Forbidden)?;
        let profile = self
            .profile_for_origin(protocol, source_ordinal)?
            .ok_or(ErrorCode::CapabilityMismatch)?;
        Ok((ordinal, profile))
    }

    /// Recover a deployment for model/policy discovery only when the same
    /// manifest available to Control uniquely identifies the physical member.
    pub(in crate::tenancy) fn discovered_deployment(
        &self,
        target: &RoutingTarget,
    ) -> Result<Option<bitrouter_ai::executions::deployment::Deployment>, ErrorCode> {
        if self.named_chains.is_none() {
            return Ok(None);
        }
        let revision = self
            ._revision
            .as_ref()
            .ok_or(ErrorCode::AuthorityUnavailable)?;
        let reached = self.candidate(target)?;
        let base = match revision.ordered_base(self.reference(), &target.api_protocol) {
            Ok(base) => base,
            // A strict route may exceed the published manifest bound.
            Err(ErrorCode::CapabilityMismatch | ErrorCode::CapacityExceeded) => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut matches =
            base.ordered_root()?
                .candidates
                .iter()
                .enumerate()
                .filter(|(_, index)| {
                    base.data.candidates.get(**index).is_some_and(|candidate| {
                        candidate.projection == reached.projection
                            && candidate.credential == reached.credential
                    })
                });
        let Some((ordinal, _)) = matches.next() else {
            return Ok(None);
        };
        if matches.next().is_some() {
            return Ok(None);
        }
        Ok(Some(bitrouter_ai::executions::deployment::Deployment {
            installation: revision.installation.clone(),
            tenant: revision.tenant.clone(),
            configuration: revision.revision.clone(),
            route: base.reference().clone(),
            protocol: generation_protocol(&target.api_protocol)
                .map_err(|_| ErrorCode::CapabilityMismatch)?,
            ordinal: u16::try_from(ordinal).map_err(|_| ErrorCode::CapacityExceeded)?,
            admission: base.admission_mode(),
        }))
    }

    pub(in crate::tenancy) fn named_origin(&self, key: u16) -> Option<(GenerationProtocol, u16)> {
        let selection = self.ordered.as_ref()?;
        let rank = selection
            .ordinals
            .iter()
            .position(|ordinal| *ordinal == key)?;
        if selection.origins.is_empty() {
            let RouteSelection::Wire(inbound) = &self.selection;
            Some((generation_protocol(inbound).ok()?, key))
        } else {
            selection.origins.get(rank).copied()
        }
    }

    pub(crate) fn ordered_ordinals(&self) -> Option<&[u16]> {
        self.ordered
            .as_ref()
            .map(|selection| selection.ordinals.as_slice())
    }

    pub(crate) fn accepted_selection(
        &self,
        generation_defaults_digest: Option<&bitrouter_ai::tenancy::identity::Digest>,
    ) -> std::result::Result<Option<AcceptedSelection>, ErrorCode> {
        let Some(selection) = &self.ordered else {
            return Ok(None);
        };
        let inbound_protocol = match &self.selection {
            RouteSelection::Wire(ApiProtocol::ChatCompletions) => {
                GenerationProtocol::ChatCompletions
            }
            RouteSelection::Wire(ApiProtocol::Messages) => GenerationProtocol::Messages,
            RouteSelection::Wire(ApiProtocol::Responses) => GenerationProtocol::Responses,
            RouteSelection::Wire(ApiProtocol::Custom(name))
                if name == bitrouter_ai::tenancy::generate_content::PROTOCOL =>
            {
                GenerationProtocol::GenerateContent
            }
            _ => return Err(ErrorCode::CapabilityMismatch),
        };
        Ok(Some(AcceptedSelection {
            generation_defaults_digest: generation_defaults_digest.cloned(),
            admission_mode: self.admission_mode(),
            route: self.reference().clone(),
            inbound_protocol,
            candidate_indices: selection.ordinals.clone(),
            candidate_origins: selection.origins.clone(),
        }))
    }

    pub(crate) fn candidate_ordinal(
        &self,
        target: &RoutingTarget,
    ) -> std::result::Result<Option<u16>, ErrorCode> {
        let Some(selection) = &self.ordered else {
            return Ok(None);
        };
        let candidate = self.candidate(target)?;
        selection
            .candidates
            .iter()
            .zip(&selection.ordinals)
            .find(|(index, _)| {
                self.data
                    .candidates
                    .get(**index)
                    .is_some_and(|retained| retained.projection == candidate.projection)
            })
            .map(|(_, ordinal)| Some(*ordinal))
            .ok_or(ErrorCode::Forbidden)
    }
}
