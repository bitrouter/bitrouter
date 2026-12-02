//! Typed, target-bound management commands and their versioned identity digest.

use bitrouter_ai::control::deployment::DeploymentPut;
use bitrouter_ai::tenancy::{
    authority::{
        AuditReaderCreate, BindingPut, CredentialCreate, PrincipalPut, TenantPut, TenantState,
    },
    configuration::{Activation, ConfigurationPut},
    identity::{BindingId, CredentialId, InstallationId, OperationId, PrincipalId, TenantId},
    operation::Mutation,
    resources::{ResourcePut, ResourceRevoke},
    validation::{Validate, ValidationError},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub(super) enum Command {
    Tenant(TenantId, TenantPut),
    Principal(PrincipalId, PrincipalPut),
    Binding(TenantId, BindingId, BindingPut),
    Issue(TenantId, CredentialCreate),
    AuditReader(TenantId, AuditReaderCreate),
    Detach(TenantId, BindingId, Mutation),
    Revoke(TenantId, CredentialId, Mutation),
    Configuration(TenantId, ConfigurationPut),
    Deployment(TenantId, DeploymentPut),
    Activate(TenantId, Activation),
    Resource(TenantId, ResourcePut),
    RevokeResource(TenantId, ResourceRevoke),
    PoolResource(ResourcePut),
    PoolRevokeResource(ResourceRevoke),
}

impl Command {
    pub fn validate(&self) -> Result<(), ValidationError> {
        match self {
            Self::Tenant(_, body) => body.validate(),
            Self::Principal(_, body) => body.validate(),
            Self::Binding(_, _, body) => body.validate(),
            Self::Issue(_, body) => body.validate(),
            Self::AuditReader(_, body) => body.validate(),
            Self::Detach(_, _, body) | Self::Revoke(_, _, body) => body.validate(),
            Self::Configuration(_, body) => body.validate(),
            Self::Deployment(_, body) => body.validate(),
            Self::Activate(_, body) => body.validate(),
            Self::Resource(_, body) | Self::PoolResource(body) => body.validate(),
            Self::RevokeResource(_, body) | Self::PoolRevokeResource(body) => body.validate(),
        }
    }

    pub fn operation_id(&self) -> &OperationId {
        match self {
            Self::Tenant(_, body) => &body.operation_id,
            Self::Principal(_, body) => &body.operation_id,
            Self::Binding(_, _, body) => &body.operation_id,
            Self::Issue(_, body) => &body.operation_id,
            Self::AuditReader(_, body) => &body.operation_id,
            Self::Detach(_, _, body) | Self::Revoke(_, _, body) => &body.operation_id,
            Self::Configuration(_, body) => &body.operation_id,
            Self::Deployment(_, body) => &body.configuration.operation_id,
            Self::Activate(_, body) => &body.operation_id,
            Self::Resource(_, body) | Self::PoolResource(body) => &body.operation_id,
            Self::RevokeResource(_, body) | Self::PoolRevokeResource(body) => &body.operation_id,
        }
    }

    pub fn installation(&self) -> &InstallationId {
        match self {
            Self::Tenant(_, body) => &body.installation_id,
            Self::Principal(_, body) => &body.installation_id,
            Self::Binding(_, _, body) => &body.installation_id,
            Self::Issue(_, body) => &body.installation_id,
            Self::AuditReader(_, body) => &body.installation_id,
            Self::Detach(_, _, body) | Self::Revoke(_, _, body) => &body.installation_id,
            Self::Configuration(_, body) => &body.installation_id,
            Self::Deployment(_, body) => &body.configuration.installation_id,
            Self::Activate(_, body) => &body.installation_id,
            Self::Resource(_, body) | Self::PoolResource(body) => &body.installation_id,
            Self::RevokeResource(_, body) | Self::PoolRevokeResource(body) => &body.installation_id,
        }
    }

    pub fn safety(&self) -> bool {
        matches!(
            self,
            Self::Revoke(..) | Self::RevokeResource(..) | Self::PoolRevokeResource(..)
        ) || matches!(self, Self::Tenant(_, body) if body.state != TenantState::Active && body.expected_revision.is_some())
    }

    pub fn resource_put(&self) -> Option<(Option<&TenantId>, &ResourcePut)> {
        match self {
            Self::Resource(tenant, body) => Some((Some(tenant), body)),
            Self::PoolResource(body) => Some((None, body)),
            _ => None,
        }
    }

    pub fn resource_revoke(&self) -> Option<(Option<&TenantId>, &ResourceRevoke)> {
        match self {
            Self::RevokeResource(tenant, body) => Some((Some(tenant), body)),
            Self::PoolRevokeResource(body) => Some((None, body)),
            _ => None,
        }
    }

    pub fn digest(&self, principal: &PrincipalId) -> anyhow::Result<String> {
        let (method, kind, targets, body) = match self {
            Self::Resource(tenant, body) => (
                "POST",
                "resource.put",
                json!({"tenant_id": tenant}),
                serde_json::to_value(body)?,
            ),
            Self::RevokeResource(tenant, body) => (
                "POST",
                "resource.revoke",
                json!({"tenant_id": tenant}),
                serde_json::to_value(body)?,
            ),
            Self::PoolResource(body) => (
                "PUT",
                "pool.resource.put",
                json!({"pool_id": body.key.owner_id}),
                serde_json::to_value(body)?,
            ),
            Self::PoolRevokeResource(body) => (
                "DELETE",
                "pool.resource.revoke",
                json!({"pool_id": body.reference.owner_id}),
                serde_json::to_value(body)?,
            ),
            Self::Tenant(tenant, body) => (
                "PUT",
                "tenant.put",
                json!({"tenant_id": tenant}),
                serde_json::to_value(body)?,
            ),
            Self::Principal(principal, body) => (
                "PUT",
                "principal.put",
                json!({"principal_id": principal}),
                serde_json::to_value(body)?,
            ),
            Self::Binding(tenant, binding, body) => (
                "PUT",
                "binding.put",
                json!({"tenant_id": tenant, "binding_id": binding}),
                serde_json::to_value(body)?,
            ),
            Self::Issue(tenant, body) => (
                "POST",
                "credential.create",
                json!({"tenant_id": tenant}),
                serde_json::to_value(body)?,
            ),
            Self::AuditReader(tenant, body) => (
                "POST",
                "audit-reader.create",
                json!({"tenant_id": tenant}),
                serde_json::to_value(body)?,
            ),
            Self::Detach(tenant, binding, body) => (
                "DELETE",
                "binding.detach",
                json!({"tenant_id": tenant, "binding_id": binding}),
                serde_json::to_value(body)?,
            ),
            Self::Revoke(tenant, credential, body) => (
                "DELETE",
                "credential.revoke",
                json!({"tenant_id": tenant, "credential_id": credential}),
                serde_json::to_value(body)?,
            ),
            Self::Configuration(tenant, body) => (
                "POST",
                "configuration.create",
                json!({"tenant_id": tenant}),
                serde_json::to_value(body)?,
            ),
            Self::Deployment(tenant, body) => (
                "PUT",
                "deployment.publish",
                json!({"tenant_id": tenant}),
                serde_json::to_value(body)?,
            ),
            Self::Activate(tenant, body) => (
                "POST",
                "configuration.activate",
                json!({"tenant_id": tenant}),
                serde_json::to_value(body)?,
            ),
        };
        let mut value = json!({
            "hash_version": 1,
            "installation_id": self.installation(),
            "principal_id": principal,
            "method": method,
            "operation_kind": kind,
            "target_ids": targets,
            "body": body,
        });
        sort(&mut value);
        Ok(hex::encode(Sha256::digest(serde_json::to_vec(&value)?)))
    }
}

pub(super) fn sort(value: &mut Value) {
    match value {
        Value::Object(object) => {
            object.sort_keys();
            for value in object.values_mut() {
                sort(value);
            }
        }
        Value::Array(array) => array.iter_mut().for_each(sort),
        _ => {}
    }
}
