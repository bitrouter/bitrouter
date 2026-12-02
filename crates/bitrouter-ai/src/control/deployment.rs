//! Deploy an exact retained route under an immutable execution configuration.

use serde::{Deserialize, Serialize};

use crate::{
    executions::deployment::Deployment,
    tenancy::{
        authority::ResourceKind,
        configuration::ConfigurationPut,
        identity::{InstallationId, OperationId, RevisionId, TenantId},
        ordered::GenerationProtocol,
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
}

impl Validate for DeploymentPublished {
    fn validate(&self) -> Result<(), ValidationError> {
        unique(&self.deployment_refs, 1, 256)?;
        for reference in &self.deployment_refs {
            let decoded = Deployment::decode(reference)
                .map_err(|_| ValidationError("invalid deployment reference"))?;
            require(
                decoded.installation == self.installation_id
                    && decoded.tenant == self.tenant_id
                    && decoded.configuration == self.revision_id
                    && decoded.protocol == self.protocol,
                "deployment reference differs from publication",
            )?;
        }
        Ok(())
    }
}
