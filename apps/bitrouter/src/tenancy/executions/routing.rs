//! Map public references into a frozen, checked tenant execution selection.
use bitrouter_ai::{
    executions::{Protocol, Routing, deployment::Deployment},
    tenancy::{
        identity::RevisionId,
        operation::ErrorCode,
        ordered::{GenerationProtocol, OrderedCandidateSelection},
    },
    types::ApiProtocol,
};

use super::authority::Owner;

pub(super) fn protocols(protocol: Protocol) -> (ApiProtocol, GenerationProtocol) {
    match protocol {
        Protocol::ChatCompletions => (
            ApiProtocol::ChatCompletions,
            GenerationProtocol::ChatCompletions,
        ),
        Protocol::Responses => (ApiProtocol::Responses, GenerationProtocol::Responses),
        Protocol::Messages => (ApiProtocol::Messages, GenerationProtocol::Messages),
    }
}

pub(super) struct Selection {
    pub(super) revision: Option<RevisionId>,
    pub(super) ordered: Option<OrderedCandidateSelection>,
}

impl Selection {
    pub(super) fn resolve(
        owner: &Owner,
        protocol: GenerationProtocol,
        routing: Option<&Routing>,
    ) -> Result<Self, ErrorCode> {
        match routing {
            None => Ok(Self {
                revision: None,
                ordered: None,
            }),
            Some(Routing::Policy { policy }) => Ok(Self {
                revision: Some(
                    policy
                        .as_str()
                        .try_into()
                        .map_err(|_| ErrorCode::CapabilityMismatch)?,
                ),
                ordered: None,
            }),
            Some(Routing::Targets { targets }) => {
                let mut ordered = targets.iter().map(|encoded| {
                    let reference =
                        Deployment::decode(encoded).map_err(|_| ErrorCode::CapabilityMismatch)?;
                    if reference.installation != owner.installation
                        || reference.tenant != owner.tenant
                    {
                        return Err(ErrorCode::Forbidden);
                    }
                    if reference.protocol != protocol {
                        return Err(ErrorCode::CapabilityMismatch);
                    }
                    Ok(reference)
                });
                let first = ordered.next().ok_or(ErrorCode::CapabilityMismatch)??;
                let mut candidate_indices = vec![first.ordinal];
                for candidate in ordered {
                    let candidate = candidate?;
                    // Ordinals can only be interpreted within the same immutable
                    // configuration and protocol root.
                    if candidate.configuration != first.configuration
                        || candidate.route != first.route
                        || candidate.admission != first.admission
                        || candidate_indices.contains(&candidate.ordinal)
                    {
                        return Err(ErrorCode::CapabilityMismatch);
                    }
                    candidate_indices.push(candidate.ordinal);
                }
                Ok(Self {
                    revision: Some(first.configuration),
                    ordered: Some(OrderedCandidateSelection {
                        schema_version: 1,
                        admission_mode: first.admission,
                        route: first.route,
                        candidate_indices,
                        generation_defaults_digest: None,
                    }),
                })
            }
        }
    }
}
