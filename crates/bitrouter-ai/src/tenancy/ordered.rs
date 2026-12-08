//! Revision-bound selection for strict, ordered static-route dispatch.
//!
//! These values grant no authority. The service checks retained membership and
//! current grants; header encoding and transport remain outside this crate.

#[cfg(feature = "schema")]
mod schema;

use serde::{Deserialize, Serialize};

use super::{
    admission::{
        AdmissionMode, AvailabilityObservation, HealthObservation, RuntimeObservationV1,
        validate_profile_reference,
    },
    authority::{OwnerKind, ResourceKind},
    configuration::ResourceRef,
    execution::Target,
    identity::{AuthorityRevision, Digest, InstallationId, RevisionId, TenantId},
    validation::{Validate, ValidationError, bytes, nullable, require, unique},
};

/// Maximum selected candidates and configured attempt ceiling.
pub const MAX_ATTEMPTS: usize = 64;
/// Number of persisted ordinals in one protocol root.
pub const MAX_CANDIDATES: usize = 256;
/// Maximum serialized operator candidate manifest.
pub const MAX_MANIFEST_BYTES: usize = 1024 * 1024;

/// Ingress protocols explicitly retained for ordered dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenerationProtocol {
    /// Chat completions ingress.
    ChatCompletions,
    /// Messages ingress.
    Messages,
    /// Responses ingress.
    Responses,
    /// Explicit private ordered Generate Content ingress.
    GenerateContent,
}

/// Ordered subset of a retained protocol root; indices are stable root ordinals.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderedCandidateSelection {
    /// Selection format, exactly one.
    #[serde(deserialize_with = "super::number::integer")]
    pub schema_version: u8,
    /// Explicit enforcement mode; absence never selects a default.
    pub admission_mode: AdmissionMode,
    /// Exact retained route revision.
    pub route: ResourceRef,
    /// Unique ordinals below 256, in the requested dispatch order, length 1–64.
    #[serde(deserialize_with = "indices")]
    pub candidate_indices: Vec<u16>,
    /// Digest of canonical defaults or a domain-separated defaults envelope,
    /// omitted when unused. The requested object identifies its hash contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_defaults_digest: Option<Digest>,
}
impl Validate for OrderedCandidateSelection {
    fn validate(&self) -> Result<(), ValidationError> {
        require(self.schema_version == 1, "ordered selection version")?;
        validate_selection(&self.route, &self.candidate_indices)
    }
}
impl OrderedCandidateSelection {
    /// Record the ingress protocol observed by the accepting service.
    ///
    /// # Errors
    /// Rejects an invalid request selection. Retained membership and authority
    /// must be checked independently before accepting the request.
    pub fn accept(
        &self,
        inbound_protocol: GenerationProtocol,
    ) -> Result<AcceptedSelection, ValidationError> {
        self.validate()?;
        Ok(AcceptedSelection {
            admission_mode: self.admission_mode,
            route: self.route.clone(),
            inbound_protocol,
            candidate_indices: self.candidate_indices.clone(),
            generation_defaults_digest: self.generation_defaults_digest.clone(),
        })
    }
}

/// Accepted selection bound to the actual ingress endpoint, not a caller guess.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptedSelection {
    /// Enforcement mode accepted without downgrade.
    pub admission_mode: AdmissionMode,
    /// Exact retained route revision.
    pub route: ResourceRef,
    /// Actual ingress protocol, which qualifies the root ordinals.
    pub inbound_protocol: GenerationProtocol,
    /// Accepted order; skipped candidates never become fabricated attempts.
    #[serde(deserialize_with = "indices")]
    pub candidate_indices: Vec<u16>,
    /// Digest of canonical defaults or a domain-separated defaults envelope,
    /// omitted when unused. The requested object identifies its hash contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_defaults_digest: Option<Digest>,
}
impl Validate for AcceptedSelection {
    fn validate(&self) -> Result<(), ValidationError> {
        validate_selection(&self.route, &self.candidate_indices)
    }
}

fn validate_selection(route: &ResourceRef, indices: &[u16]) -> Result<(), ValidationError> {
    require(
        route.resource_kind == ResourceKind::Route,
        "selection route kind",
    )?;
    unique(indices, 1, MAX_ATTEMPTS)?;
    require(
        indices
            .iter()
            .all(|&index| usize::from(index) < MAX_CANDIDATES),
        "candidate ordinal range",
    )
}

pub(super) fn validate_tenant_reference(
    reference: &ResourceRef,
    tenant: &TenantId,
) -> Result<(), ValidationError> {
    // Operator-pool access still requires live authorization at the service.
    require(
        reference.owner_kind != OwnerKind::Tenant || reference.owner_id.as_str() == tenant.as_str(),
        "ordered reference tenant",
    )
}

fn indices<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<u16>, D::Error> {
    #[derive(Deserialize)]
    #[serde(transparent)]
    struct Index(#[serde(deserialize_with = "super::number::integer")] u16);
    Vec::<Index>::deserialize(deserializer).map(|values| values.into_iter().map(|v| v.0).collect())
}

/// Identity of a persisted protocol-root entry, without secrets or endpoints.
/// Operators read it in a manifest. A deployment publication also returns it
/// to the publishing tenant, including operator-pool credential and admission
/// profile references of fallback candidates, so the tenant can price attempts.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateDescriptor {
    /// Persisted root ordinal, not a deduplicated runtime-vector index.
    #[serde(deserialize_with = "super::number::integer")]
    pub candidate_index: u16,
    /// Existing opaque public receipt identity; no endpoint or header defaults.
    pub target: Target,
    /// Exact retained upstream credential reference.
    pub credential: ResourceRef,
    /// Exact pinned profile association, or explicit null for an unprofiled root.
    #[serde(deserialize_with = "nullable")]
    pub admission_profile: Option<ResourceRef>,
}
impl Validate for CandidateDescriptor {
    fn validate(&self) -> Result<(), ValidationError> {
        require(
            usize::from(self.candidate_index) < MAX_CANDIDATES,
            "candidate ordinal range",
        )?;
        require(
            self.credential.resource_kind == ResourceKind::Credential,
            "candidate credential kind",
        )?;
        require(
            self.target.credential_version == self.credential.revision_id,
            "candidate credential revision",
        )?;
        if let Some(profile) = &self.admission_profile {
            validate_profile_reference(profile)?;
        }
        self.target.validate()
    }
}

/// Operator-only readback of one retained root. A manifest is not an execution
/// grant. Its `candidates` also reach the publishing tenant through a deployment
/// publication; the manifest itself does not.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateManifest {
    /// Manifest format, exactly one.
    #[serde(deserialize_with = "super::number::integer")]
    pub schema_version: u8,
    /// Enforcement required by the retained root.
    pub admission_mode: AdmissionMode,
    /// Bound authority store.
    pub installation_id: InstallationId,
    /// Owning tenant.
    pub tenant_id: TenantId,
    /// Exact retained configuration.
    pub execution_revision: RevisionId,
    /// Authority snapshot observed during the operator read.
    pub authority_revision: AuthorityRevision,
    /// Exact addressed route.
    pub route: ResourceRef,
    /// Protocol whose persisted root is described.
    pub inbound_protocol: GenerationProtocol,
    /// At most 256 entries in strictly increasing root-ordinal order.
    /// Sparse ordinals retain their original meaning; duplicate targets may occur.
    pub candidates: Vec<CandidateDescriptor>,
    /// Advisory process-local facts; absent runtime data is explicit null.
    #[serde(deserialize_with = "nullable")]
    pub runtime_observation: Option<RuntimeObservationV1>,
}
impl Validate for CandidateManifest {
    fn validate(&self) -> Result<(), ValidationError> {
        require(self.schema_version == 1, "candidate manifest version")?;
        require(
            self.route.resource_kind == ResourceKind::Route,
            "manifest route kind",
        )?;
        validate_tenant_reference(&self.route, &self.tenant_id)?;
        require(
            self.candidates.len() <= MAX_CANDIDATES,
            "candidate manifest count",
        )?;
        require(
            self.candidates
                .windows(2)
                .all(|pair| pair[0].candidate_index < pair[1].candidate_index),
            "candidate manifest ordinal order",
        )?;
        for candidate in &self.candidates {
            candidate.validate()?;
            require(
                candidate.admission_profile.is_some()
                    == (self.admission_mode == AdmissionMode::Profiled),
                "manifest admission mode",
            )?;
            validate_tenant_reference(&candidate.credential, &self.tenant_id)?;
        }
        if let Some(observation) = &self.runtime_observation {
            require(
                self.admission_mode == AdmissionMode::Profiled,
                "unprofiled runtime observation",
            )?;
            require(
                observation.candidates.len() == self.candidates.len(),
                "observation candidate count",
            )?;
            for (descriptor, observed) in self.candidates.iter().zip(&observation.candidates) {
                require(
                    descriptor.candidate_index == observed.candidate_index,
                    "observation ordinal order",
                )?;
                if observed.current_profile_revision.is_none() {
                    require(
                        observed.rate.is_none()
                            && observed.observed_shared_count.is_none()
                            && observed.health == HealthObservation::Unavailable
                            && observed.availability == AvailabilityObservation::AuthorityDenied,
                        "missing profile authority observation",
                    )?;
                }
                if let Some(rate) = &observed.rate {
                    require(
                        rate.shared_count <= AuthorityRevision::MAX,
                        "observed shared count",
                    )?;
                }
                if let Some(count) = observed.observed_shared_count {
                    require(count <= AuthorityRevision::MAX, "observed read-only count")?;
                    require(
                        observed
                            .rate
                            .as_ref()
                            .is_none_or(|rate| rate.shared_count == count),
                        "conflicting observed shared count",
                    )?;
                }
            }
        }
        bytes(self, MAX_MANIFEST_BYTES)
    }
}

pub(super) fn validate_attempt_limit(limit: u8) -> Result<(), ValidationError> {
    require(
        (1..=MAX_ATTEMPTS).contains(&usize::from(limit)),
        "ordered attempt limit",
    )
}
