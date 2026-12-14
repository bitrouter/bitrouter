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

pub(in crate::tenancy) fn protocols(protocol: Protocol) -> (ApiProtocol, GenerationProtocol) {
    match protocol {
        Protocol::ChatCompletions => (
            ApiProtocol::ChatCompletions,
            GenerationProtocol::ChatCompletions,
        ),
        Protocol::Responses => (ApiProtocol::Responses, GenerationProtocol::Responses),
        Protocol::Messages => (ApiProtocol::Messages, GenerationProtocol::Messages),
    }
}

pub(in crate::tenancy) fn native(protocol: GenerationProtocol) -> Result<Protocol, ErrorCode> {
    match protocol {
        GenerationProtocol::ChatCompletions => Ok(Protocol::ChatCompletions),
        GenerationProtocol::Responses => Ok(Protocol::Responses),
        GenerationProtocol::Messages => Ok(Protocol::Messages),
        GenerationProtocol::GenerateContent => Err(ErrorCode::CapabilityMismatch),
    }
}

pub(super) struct Selection {
    pub(super) revision: Option<RevisionId>,
    pub(super) ordered: Option<OrderedCandidateSelection>,
    pub(super) origins: Vec<(GenerationProtocol, u16)>,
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
                origins: Vec::new(),
            }),
            Some(Routing::Policy { policy }) => Ok(Self {
                revision: Some(
                    policy
                        .as_str()
                        .try_into()
                        .map_err(|_| ErrorCode::CapabilityMismatch)?,
                ),
                ordered: None,
                origins: Vec::new(),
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
                    Ok(reference)
                });
                let first = ordered.next().ok_or(ErrorCode::CapabilityMismatch)??;
                let mut origins = vec![(first.protocol, first.ordinal)];
                for candidate in ordered {
                    let candidate = candidate?;
                    // Ordinals can only be interpreted within the same immutable
                    // configuration and protocol root.
                    if candidate.configuration != first.configuration
                        || candidate.route != first.route
                        || candidate.admission != first.admission
                        || origins.contains(&(candidate.protocol, candidate.ordinal))
                    {
                        return Err(ErrorCode::CapabilityMismatch);
                    }
                    origins.push((candidate.protocol, candidate.ordinal));
                }
                let native = origins.iter().all(|(root, _)| *root == protocol);
                let candidate_indices = if native {
                    origins.iter().map(|(_, ordinal)| *ordinal).collect()
                } else {
                    (0..u16::try_from(origins.len()).map_err(|_| ErrorCode::InvalidRequest)?)
                        .collect()
                };
                Ok(Self {
                    origins,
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
