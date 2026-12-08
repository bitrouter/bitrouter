//! Deploy an exact retained route under an immutable execution configuration.

use serde::{Deserialize, Serialize};

use crate::{
    executions::deployment::Deployment,
    tenancy::{
        admission::AdmissionMode,
        authority::ResourceKind,
        configuration::ConfigurationPut,
        identity::{InstallationId, OperationId, RevisionId, TenantId},
        ordered::{CandidateDescriptor, GenerationProtocol},
        validation::{Validate, ValidationError, require, unique},
    },
};

/// Publish a single retained route and its selected native protocol.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeploymentPut {
    /// The route, defaults, limits and expected authority revision to publish.
    pub configuration: ConfigurationPut,
    /// Native protocol to make available for execution.
    pub protocol: GenerationProtocol,
}

impl Validate for DeploymentPut {
    fn validate(&self) -> Result<(), ValidationError> {
        self.configuration.validate()?;
        let configuration = &self.configuration.document;
        require(
            matches!(configuration.routes.as_slice(), [route] if route.resource_kind == ResourceKind::Route)
                && configuration.policy.is_none()
                && !configuration.eval_publication
                && self.protocol != GenerationProtocol::GenerateContent,
            "deployment requires one retained route and a supported native protocol",
        )
    }
}

/// Nonsecret replayable result of publishing a deployment.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeploymentPublished {
    /// Persistent authority store that published the deployment.
    pub installation_id: InstallationId,
    /// Authority domain that owns this installation's configuration.
    pub tenant_id: TenantId,
    /// Original operation identity.
    pub operation_id: OperationId,
    /// Retained configuration revision used by all returned references.
    pub revision_id: RevisionId,
    /// Exact native protocol.
    pub protocol: GenerationProtocol,
    /// Opaque references in configured order. Each reference names one target.
    pub deployment_refs: Vec<String>,
    /// The candidate behind each reference, at the same position: provider,
    /// upstream model, configured account, upstream credential and its exact
    /// revision, and any admission profile. Visible to the publishing tenant.
    /// Absent only on a publication recorded before this field; never empty.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub candidates: Option<Vec<CandidateDescriptor>>,
}

/// A present list stays present; only omission means a pre-candidate record.
fn present<'de, D: serde::Deserializer<'de>>(
    decoder: D,
) -> Result<Option<Vec<CandidateDescriptor>>, D::Error> {
    Vec::deserialize(decoder).map(Some)
}

impl Validate for DeploymentPublished {
    fn validate(&self) -> Result<(), ValidationError> {
        unique(&self.deployment_refs, 1, 256)?;
        require(
            self.candidates
                .as_ref()
                .is_none_or(|candidates| candidates.len() == self.deployment_refs.len()),
            "deployment candidate count",
        )?;
        for (position, reference) in self.deployment_refs.iter().enumerate() {
            let decoded = Deployment::decode(reference)
                .map_err(|_| ValidationError("invalid deployment reference"))?;
            require(
                decoded.installation == self.installation_id
                    && decoded.tenant == self.tenant_id
                    && decoded.configuration == self.revision_id
                    && decoded.protocol == self.protocol,
                "deployment reference differs from publication",
            )?;
            if let Some(candidate) = self
                .candidates
                .as_ref()
                .and_then(|candidates| candidates.get(position))
            {
                candidate.validate()?;
                require(
                    candidate.candidate_index == decoded.ordinal
                        && candidate.admission_profile.is_some()
                            == (decoded.admission == AdmissionMode::Profiled),
                    "deployment candidate differs from its reference",
                )?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Two references in one admission mode, with the given candidates member.
    fn publication(
        admission: &str,
        candidates: Option<serde_json::Value>,
    ) -> Result<DeploymentPublished, Box<dyn std::error::Error>> {
        let route = json!({"owner_kind":"tenant","owner_id":"tenant","resource_kind":"route","resource_id":"model","revision_id":"route-rev"});
        let reference = |ordinal: u16| -> Result<String, Box<dyn std::error::Error>> {
            let deployment: Deployment = serde_json::from_value(json!({
                "installation":"install", "tenant":"tenant", "configuration":"rev",
                "route": route, "protocol":"chat_completions", "ordinal": ordinal,
                "admission": admission
            }))?;
            Ok(deployment.encode()?)
        };
        let mut value = json!({
            "installation_id":"install", "tenant_id":"tenant", "operation_id":"publish",
            "revision_id":"rev", "protocol":"chat_completions",
            "deployment_refs":[reference(0)?, reference(1)?]
        });
        if let Some(candidates) = candidates {
            value["candidates"] = candidates;
        }
        Ok(serde_json::from_value(value)?)
    }

    fn candidate(index: u16, profiled: bool) -> serde_json::Value {
        let profile = profiled.then(|| {
            json!({"owner_kind":"operator_pool","owner_id":"pool","resource_kind":"policy",
                "resource_id":"profile","revision_id":"p1"})
        });
        json!({
            "candidate_index": index,
            "target": {"provider_id":"mock","model_id":format!("model-{index}"),
                "account_id":"acct1-a","credential_id":"cred1-a","credential_version":"c1"},
            "credential": {"owner_kind":"tenant","owner_id":"tenant","resource_kind":"credential",
                "resource_id":"slot","revision_id":"c1"},
            "admission_profile": profile
        })
    }

    #[test]
    fn candidates_align_with_references_and_old_records_omit_them()
    -> Result<(), Box<dyn std::error::Error>> {
        let unprofiled = |candidates| publication("unprofiled", candidates);
        let published = unprofiled(Some(json!([candidate(0, false), candidate(1, false)])))?;
        published.validate()?;
        let candidates = published.candidates.as_deref().unwrap_or_default();
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[1].target.model_id, "model-1");
        // A publication recorded before candidates were returned still reads.
        let recorded = unprofiled(None)?;
        recorded.validate()?;
        assert!(recorded.candidates.is_none());
        assert!(serde_json::to_value(&recorded)?.get("candidates").is_none());
        // A present list is never empty or null, and covers every reference.
        assert!(unprofiled(Some(json!([])))?.validate().is_err());
        assert!(unprofiled(Some(serde_json::Value::Null)).is_err());
        assert!(
            unprofiled(Some(json!([candidate(0, false)])))?
                .validate()
                .is_err()
        );
        // Each candidate sits at its reference's ordinal.
        assert!(
            unprofiled(Some(json!([candidate(1, false), candidate(0, false)])))?
                .validate()
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn candidate_profiles_follow_the_reference_admission_mode()
    -> Result<(), Box<dyn std::error::Error>> {
        let both = |profiled| json!([candidate(0, profiled), candidate(1, profiled)]);
        publication("profiled", Some(both(true)))?.validate()?;
        assert!(
            publication("profiled", Some(both(false)))?
                .validate()
                .is_err()
        );
        assert!(
            publication("unprofiled", Some(both(true)))?
                .validate()
                .is_err()
        );
        Ok(())
    }
}
