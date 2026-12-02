use bitrouter_ai::{
    control::{
        Report,
        credentials::{CredentialPut, CredentialRevoke},
    },
    tenancy::{
        identity::{InstallationId, OperationId, ResourceId, RevisionId, TenantId},
        operation::OperationResult,
        resources::ResourceStatus,
        validation::Validate,
    },
};

use crate::error::{Error, Result};

use super::{ControlClient, ResourceCollection, ResourceOwner};

impl ControlClient {
    /// Create or rotate the managed head of an upstream credential slot.
    ///
    /// # Errors
    /// Returns transport, validation, authorization, or revision errors. After
    /// a transport failure the outcome may be unknown. Keep the same input and
    /// operation ID for an explicit retry.
    pub async fn put_upstream_credential(
        &self,
        tenant: &TenantId,
        id: &ResourceId,
        input: &CredentialPut,
    ) -> Result<OperationResult> {
        self.put_managed_upstream_credential(ResourceOwner::Tenant(tenant), id, input)
            .await
    }

    /// Read the current managed revision of an upstream credential slot.
    ///
    /// # Errors
    /// Returns transport, response or authorization errors, or if no head exists.
    pub async fn upstream_credential_head(
        &self,
        installation: &InstallationId,
        tenant: &TenantId,
        id: &ResourceId,
    ) -> Result<ResourceStatus> {
        self.managed_resource_head(
            installation,
            ResourceOwner::Tenant(tenant),
            ResourceCollection::UpstreamCredentials,
            id,
        )
        .await
    }

    /// Read nonsecret status for an exact upstream credential revision.
    ///
    /// # Errors
    /// Returns transport, response, authorization or unknown-resource errors.
    pub async fn upstream_credential_revision(
        &self,
        installation: &InstallationId,
        tenant: &TenantId,
        id: &ResourceId,
        revision: &RevisionId,
    ) -> Result<ResourceStatus> {
        self.managed_resource_revision(
            installation,
            ResourceOwner::Tenant(tenant),
            ResourceCollection::UpstreamCredentials,
            id,
            revision,
        )
        .await
    }

    /// Revoke an exact upstream credential revision for future sends.
    ///
    /// # Errors
    /// Returns transport, validation, authorization or revision errors. After
    /// a transport failure the outcome may be unknown. Keep the same input and
    /// operation ID for an explicit retry.
    pub async fn revoke_upstream_credential_revision(
        &self,
        tenant: &TenantId,
        id: &ResourceId,
        revision: &RevisionId,
        input: &CredentialRevoke,
    ) -> Result<OperationResult> {
        self.revoke_managed_resource_revision(
            ResourceOwner::Tenant(tenant),
            ResourceCollection::UpstreamCredentials,
            id,
            revision,
            input,
        )
        .await
    }

    /// Recover the retained result of a tenant management write.
    ///
    /// # Errors
    /// Returns transport, response, authorization or operation availability errors.
    pub async fn tenant_operation(
        &self,
        installation: &InstallationId,
        id: &OperationId,
    ) -> Result<OperationResult> {
        Ok(self
            .tenant_operation_details(installation, id)
            .await?
            .operation)
    }

    /// Recover a tenant operation, including its deployment references when published.
    ///
    /// # Errors
    /// Returns transport, response, authorization or operation availability errors.
    pub async fn tenant_operation_details(
        &self,
        installation: &InstallationId,
        id: &OperationId,
    ) -> Result<bitrouter_ai::control::TenantOperation> {
        let url = self.action_url(&format!("operations/{id}"))?;
        let request = self
            .http
            .get(url)
            .bearer_auth(&self.token)
            .header("Bitrouter-Installation-Id", installation.as_str());
        let report: Report<bitrouter_ai::control::TenantOperation> = self.send(request).await?;
        if report.result.operation.operation_id != *id
            || report
                .result
                .deployment
                .as_ref()
                .is_some_and(|value| value.installation_id != *installation)
        {
            return Err(Error::Response("tenant operation identity mismatch"));
        }
        report
            .result
            .validate()
            .map_err(|_| Error::Response("invalid tenant operation result"))?;
        Ok(report.result)
    }
}
