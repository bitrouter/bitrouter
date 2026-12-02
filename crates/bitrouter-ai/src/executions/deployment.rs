//! Revision-pinned deployment references derived from protected manifests.
//!
//! The reference carries no address or credentials. On admission the service
//! resolves it against the retained manifest and checks live tenant authority.

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};

use crate::tenancy::{
    admission::AdmissionMode,
    configuration::ResourceRef,
    identity::{InstallationId, RevisionId, TenantId},
    ordered::{CandidateManifest, GenerationProtocol, OrderedCandidateSelection},
    validation::Validate,
};

const PREFIX: &str = "deploy1_";
const MAX_REFERENCE_BYTES: usize = 4096;

/// A nonsecret, immutable dispatch reference. Possession grants no access.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deployment {
    /// Installation whose immutable resources define the route.
    pub installation: InstallationId,
    /// Tenant for which this route was compiled.
    pub tenant: TenantId,
    /// Immutable execution configuration.
    pub configuration: RevisionId,
    /// Exact route within the configuration.
    pub route: ResourceRef,
    /// Native protocol whose root is selected.
    pub protocol: GenerationProtocol,
    /// Exact individual entry in the immutable root.
    pub ordinal: u16,
    /// Required admission mode of the original root.
    pub admission: AdmissionMode,
}

/// A reference cannot be represented or the manifest does not contain it.
#[derive(Debug, thiserror::Error)]
#[error("invalid deployment reference")]
pub struct InvalidDeployment;

impl Deployment {
    /// Map a published manifest entry to a deployment reference.
    ///
    /// # Errors
    ///
    /// Returns an error if the manifest is invalid or omits the ordinal.
    pub fn from_manifest(
        manifest: &CandidateManifest,
        ordinal: u16,
    ) -> Result<Self, InvalidDeployment> {
        manifest.validate().map_err(|_| InvalidDeployment)?;
        if !manifest
            .candidates
            .iter()
            .any(|candidate| candidate.candidate_index == ordinal)
        {
            return Err(InvalidDeployment);
        }
        Ok(Self {
            installation: manifest.installation_id.clone(),
            tenant: manifest.tenant_id.clone(),
            configuration: manifest.execution_revision.clone(),
            route: manifest.route.clone(),
            protocol: manifest.inbound_protocol,
            ordinal,
            admission: manifest.admission_mode,
        })
    }

    /// Encode for use in an Executions routing selection.
    ///
    /// # Errors
    ///
    /// Returns an error if the reference violates its intrinsic wire bounds.
    pub fn encode(&self) -> Result<String, InvalidDeployment> {
        self.validate()?;
        // RFC 4648 §5 URL-safe, canonical base64 with no padding.
        // https://www.rfc-editor.org/rfc/rfc4648.html#section-5
        let payload = serde_json::to_vec(self).map_err(|_| InvalidDeployment)?;
        let reference = format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(payload));
        (reference.len() <= MAX_REFERENCE_BYTES)
            .then_some(reference)
            .ok_or(InvalidDeployment)
    }

    /// Decode the canonical reference from an Executions routing selection.
    ///
    /// # Errors
    ///
    /// Returns an error if the format, canonical spelling or intrinsic bounds are invalid.
    pub fn decode(reference: &str) -> Result<Self, InvalidDeployment> {
        if reference.len() > MAX_REFERENCE_BYTES {
            return Err(InvalidDeployment);
        }
        let encoded = reference.strip_prefix(PREFIX).ok_or(InvalidDeployment)?;
        let payload = URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|_| InvalidDeployment)?;
        let parsed: Self = serde_json::from_slice(&payload).map_err(|_| InvalidDeployment)?;
        if parsed.encode()? != reference {
            return Err(InvalidDeployment);
        }
        Ok(parsed)
    }

    fn validate(&self) -> Result<(), InvalidDeployment> {
        if self.protocol == GenerationProtocol::GenerateContent {
            return Err(InvalidDeployment);
        }
        OrderedCandidateSelection {
            schema_version: 1,
            admission_mode: self.admission,
            route: self.route.clone(),
            candidate_indices: vec![self.ordinal],
            generation_defaults_digest: None,
        }
        .validate()
        .map_err(|_| InvalidDeployment)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deployment_reference_keeps_exact_route_and_protocol_root()
    -> Result<(), Box<dyn std::error::Error>> {
        let reference: Deployment = serde_json::from_str(
            r#"{
          "installation":"install", "tenant":"tenant", "configuration":"rev",
          "route":{"owner_kind":"tenant","owner_id":"tenant","resource_kind":"route","resource_id":"model","revision_id":"route-rev"},
          "protocol":"chat_completions","ordinal":7,"admission":"unprofiled"
        }"#,
        )?;
        let encoded = reference.encode()?;
        assert_eq!(Deployment::decode(&encoded)?, reference);
        assert!(Deployment::decode(&format!("{encoded}=")).is_err());
        assert!(
            Deployment {
                ordinal: 256,
                ..reference
            }
            .encode()
            .is_err()
        );
        Ok(())
    }
}
