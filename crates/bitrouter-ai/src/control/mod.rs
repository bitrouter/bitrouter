//! Public contracts for the authenticated administration control service.
//!
//! These credentials and scopes are independent of inference authorization.

/// Canonical service-message contract; independent of transport and software versions.
pub const SPEC_VERSION: &str = "service-api/1.0.0-beta.6";

pub mod action;
pub mod administration;
pub mod credentials;
pub mod deployment;
pub mod error;
pub mod models;
pub mod reload;
pub mod requests;
pub mod resources;
pub mod route;
pub mod status;

use serde::{Deserialize, Serialize};

/// Version of the Control HTTP contract, independent of its URL and the binary version.
pub const CONTROL_SPEC_VERSION: &str = "control/1.0.0-beta.1";

/// Exact Control wire revision supported by this implementation.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Version {
    /// The first version of the standalone Control contract.
    #[serde(rename = "control/1.0.0-beta.1")]
    Beta1,
}
exact_beta_version!(Version, CONTROL_SPEC_VERSION, Self::Beta1);

/// Versioned request for a typed tenant-management mutation.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Write<T> {
    /// Exact Control contract for the request.
    pub spec_version: Version,
    /// Command body including its operation and compare-and-swap identities.
    pub input: T,
}

/// Successful Control response carrying a typed resource or operation result.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report<T> {
    /// Exact Control contract for the report.
    pub spec_version: Version,
    /// The endpoint's typed result.
    pub result: T,
}

impl<T: crate::tenancy::validation::Validate> crate::tenancy::validation::Validate for Report<T> {
    fn validate(&self) -> Result<(), crate::tenancy::validation::ValidationError> {
        self.result.validate()
    }
}

/// Authorized durable outcome of a tenant-management operation.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenantOperation {
    /// Safe persisted result, available even after a client disconnects.
    pub operation: crate::tenancy::operation::OperationResult,
    /// Published deployment, if the command produced execution references.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deployment: Option<deployment::DeploymentPublished>,
}

impl crate::tenancy::validation::Validate for TenantOperation {
    fn validate(&self) -> Result<(), crate::tenancy::validation::ValidationError> {
        self.operation.validate()?;
        if let Some(deployment) = &self.deployment {
            deployment.validate()?;
            crate::tenancy::validation::require(
                deployment.operation_id == self.operation.operation_id
                    && Some(&deployment.revision_id) == self.operation.resource_revision.as_ref(),
                "deployment operation identity",
            )?;
        }
        Ok(())
    }
}

/// Minimum UTF-8 byte length accepted for a control bearer credential.
pub const MIN_TOKEN_BYTES: usize = 32;

/// Authority granted by a host operator, independently of inference credentials.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum ControlScope {
    /// Host-wide operational inspection, including usage and policy metadata.
    #[serde(rename = "control:read")]
    Read,
    /// Reload server-owned configuration; requires the read grant as well.
    #[serde(rename = "control:reload")]
    Reload,
    /// Manage installation resource authority; grants no host inspection or reload.
    #[serde(rename = "control:tenancy")]
    Tenancy,
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionDescriptor {
    /// Expected HTTP method for this action.
    pub method: String,
    /// Absolute path on the same management origin.
    pub path: String,
    pub version: u32,
    pub required_scope: ControlScope,
    pub input_schema: serde_json::Value,
    pub output_schema: serde_json::Value,
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilitiesReport {
    #[serde(default)]
    pub resources: std::collections::BTreeMap<String, ResourceDescriptor>,
    #[serde(default)]
    pub limits: std::collections::BTreeMap<String, u64>,
    /// Contract that defines the capability report.
    pub spec_version: Version,
    pub server_version: String,
    /// Compiled server distribution, independent of this caller's permissions.
    /// Absence is not evidence of a gateway profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact: Option<crate::artifact::ArtifactIdentity>,
    pub action_descriptors: std::collections::BTreeMap<String, ActionDescriptor>,
    #[serde(default)]
    pub server_instance_id: Option<String>,
    #[serde(default)]
    pub scopes: Vec<ControlScope>,
    /// Tenant management present for the current authenticated caller.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenancy: Option<TenantManagement>,
}

/// Capabilities of the installation's tenant management service.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TenantManagement {
    /// Persistent installation, used to bind subsequent tenant operations.
    #[cfg_attr(feature = "schema", schemars(with = "String"))]
    pub installation_id: crate::tenancy::identity::InstallationId,
    /// This caller holds installation-wide management authority.
    pub installation_admin: bool,
    /// The installation accepts credential publication, subject to resource grants.
    pub upstream_credential_provisioning: bool,
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceDescriptor {
    pub version: u32,
    pub path: String,
    pub required_scope: ControlScope,
}

#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateReport {
    /// Reload-coordinator state sampled after `config_state`. The nested
    /// configuration evidence carries its own instance and generation; callers
    /// must use those fields when a concurrent reload separates the samples.
    #[serde(flatten)]
    pub reload: reload::ReloadState,
    pub live_policy_digest: Option<String>,
    /// Redaction-safe evidence from this server's own saved and running
    /// configuration. Absent when an older or limited reloader cannot inspect
    /// both sides; absence never implies that they match.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_state: Option<reload::ConfigurationState>,
}
