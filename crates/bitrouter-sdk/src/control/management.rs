use bitrouter_ai::{
    control::{
        Report, Version, Write,
        credentials::AccessCredentialCreate,
        deployment::{DeploymentPublished, DeploymentPut},
        resources::ResourceWrite,
    },
    tenancy::{
        authority::{
            AuditReaderCreate, BindingPut, CredentialCreate, CredentialIssued, CredentialStatus,
            PrincipalPut, ResourceKind, TenantPut,
        },
        configuration::{Activation, ActiveRevision, ConfigurationPut, ConfigurationRevision},
        directory::{DirectoryCursorV1, DirectoryEntryV1, DirectoryPageV1},
        identity::{
            AuthorityRevision, BindingId, CredentialId, InstallationId, OperationId, PrincipalId,
            ResourceId, RevisionId, TenantId,
        },
        operation::{Mutation, OperationResult},
        validation::Validate,
    },
};
use reqwest::{Method, RequestBuilder};
use serde::{Serialize, de::DeserializeOwned};

use super::{ControlClient, ResourceOwner};
use crate::{
    error::{Error, Result},
    tenancy::transport,
};

impl ControlClient {
    /// Create a tenant or change lifecycle with installation-operator authority.
    ///
    /// # Errors
    /// Returns validation/authorization/CAS errors or an unknown command outcome.
    pub async fn put_tenant(
        &self,
        tenant: &TenantId,
        input: &TenantPut,
    ) -> Result<OperationResult> {
        let result: OperationResult = self
            .tenant_write(
                Method::PUT,
                &format!("tenants/{tenant}"),
                &input.installation_id,
                &input.operation_id,
                input,
            )
            .await?;
        transport::operation_result(result, &input.operation_id, Some(tenant.as_str()), None)
    }

    /// Provision an immutable issuer/subject identity as an installation operator.
    ///
    /// # Errors
    /// Returns validation/authorization/CAS errors or an unknown command outcome.
    pub async fn put_principal(
        &self,
        principal: &PrincipalId,
        input: &PrincipalPut,
    ) -> Result<OperationResult> {
        let result = self
            .tenant_write(
                Method::PUT,
                &format!("principals/{principal}"),
                &input.installation_id,
                &input.operation_id,
                input,
            )
            .await?;
        transport::operation_result(result, &input.operation_id, Some(principal.as_str()), None)
    }

    /// Create/update a scoped managed binding; current server grant ceilings apply.
    ///
    /// # Errors
    /// Returns validation/authorization/managed-writer/CAS errors or an unknown outcome.
    pub async fn put_binding(
        &self,
        tenant: &TenantId,
        binding: &BindingId,
        input: &BindingPut,
    ) -> Result<OperationResult> {
        let result = self
            .tenant_write(
                Method::PUT,
                &format!("tenants/{tenant}/bindings/{binding}"),
                &input.installation_id,
                &input.operation_id,
                input,
            )
            .await?;
        transport::operation_result(result, &input.operation_id, Some(binding.as_str()), None)
    }

    /// Issue or atomically rotate a credential. A replay never recovers the secret.
    ///
    /// # Errors
    /// Returns invalid delegation, CAS or service errors; lost responses are unknown.
    pub async fn issue_credential(
        &self,
        tenant: &TenantId,
        input: &CredentialCreate,
    ) -> Result<CredentialIssued> {
        let result = self
            .tenant_write(
                Method::POST,
                &format!("tenants/{tenant}/access-credentials"),
                &input.installation_id,
                &input.operation_id,
                &AccessCredentialCreate::Bound(input.clone()),
            )
            .await?;
        transport::issued(result, tenant, &input.principal_id, &input.operation_id)
    }

    /// Read the current credential revision and lifecycle; never its secret.
    ///
    /// # Errors
    /// Returns current-authority, not-found, transport or response-binding errors.
    pub async fn credential(
        &self,
        installation: &InstallationId,
        tenant: &TenantId,
        credential: &CredentialId,
    ) -> Result<CredentialStatus> {
        let result: CredentialStatus = self
            .tenant_read(
                &format!("tenants/{tenant}/access-credentials/{credential}"),
                installation,
            )
            .await?;
        transport::response_matches(
            result.tenant_id == *tenant && result.credential_id == *credential,
        )?;
        Ok(result)
    }

    /// Revoke only the observed credential revision; no implicit latest lookup.
    ///
    /// # Errors
    /// Returns authority/CAS errors or an unknown command outcome requiring recovery.
    pub async fn revoke_credential(
        &self,
        tenant: &TenantId,
        credential: &CredentialId,
        input: &Mutation,
    ) -> Result<OperationResult> {
        let result = self
            .tenant_write(
                Method::DELETE,
                &format!("tenants/{tenant}/access-credentials/{credential}"),
                &input.installation_id,
                &input.operation_id,
                input,
            )
            .await?;
        transport::operation_result(result, &input.operation_id, Some(credential.as_str()), None)
    }

    /// Provision a receipt-only audit reader with installation-operator authority.
    ///
    /// # Errors
    /// Returns authorization/CAS errors or an unknown issuance outcome.
    pub async fn issue_audit_reader(
        &self,
        tenant: &TenantId,
        input: &AuditReaderCreate,
    ) -> Result<CredentialIssued> {
        let result = self
            .tenant_write(
                Method::POST,
                &format!("tenants/{tenant}/access-credentials"),
                &input.installation_id,
                &input.operation_id,
                &AccessCredentialCreate::AuditReader(input.clone()),
            )
            .await?;
        transport::issued(result, tenant, &input.principal_id, &input.operation_id)
    }

    /// Detach a managed writer as an installation operator; ordinary writers cannot reclaim it.
    ///
    /// # Errors
    /// Returns authorization/CAS errors or an unknown command outcome.
    pub async fn detach_binding_management(
        &self,
        tenant: &TenantId,
        binding: &BindingId,
        input: &Mutation,
    ) -> Result<OperationResult> {
        let result = self
            .tenant_write(
                Method::DELETE,
                &format!("tenants/{tenant}/bindings/{binding}/management"),
                &input.installation_id,
                &input.operation_id,
                input,
            )
            .await?;
        transport::operation_result(result, &input.operation_id, Some(binding.as_str()), None)
    }

    /// Submit a bounded typed draft; this does not activate it.
    ///
    /// # Errors
    /// Rejects invalid local documents before HTTP; server authority/compile errors
    /// and unknown command outcomes remain explicit.
    pub async fn put_configuration(
        &self,
        tenant: &TenantId,
        input: &ConfigurationPut,
    ) -> Result<ConfigurationRevision> {
        let result: ConfigurationRevision = self
            .tenant_write(
                Method::POST,
                &format!("tenants/{tenant}/configurations"),
                &input.installation_id,
                &input.operation_id,
                input,
            )
            .await?;
        transport::response_matches(
            result.tenant_id == *tenant && result.document == input.document,
        )
        .map_err(|e| transport::unknown(&input.operation_id, e))?;
        Ok(result)
    }

    /// Read an exact retained revision under current resource grants.
    ///
    /// # Errors
    /// Returns current-authority, not-found or transport/response-binding errors.
    pub async fn configuration(
        &self,
        installation: &InstallationId,
        tenant: &TenantId,
        revision: &RevisionId,
    ) -> Result<ConfigurationRevision> {
        let result: ConfigurationRevision = self
            .tenant_read(
                &format!("tenants/{tenant}/configurations/{revision}"),
                installation,
            )
            .await?;
        transport::response_matches(
            result.tenant_id == *tenant && result.revision_id == *revision,
        )?;
        Ok(result)
    }

    /// Activate or roll back an immutable revision with whole-tenant scope and CAS.
    ///
    /// # Errors
    /// Returns authority/reference/CAS errors or an unknown command outcome.
    pub async fn activate(&self, tenant: &TenantId, input: &Activation) -> Result<OperationResult> {
        let result = self
            .tenant_write(
                Method::PUT,
                &format!("tenants/{tenant}/active-configuration"),
                &input.installation_id,
                &input.operation_id,
                input,
            )
            .await?;
        transport::operation_result(result, &input.operation_id, None, Some(&input.revision_id))
    }

    /// Read the active revision without substituting it into an existing submission.
    ///
    /// # Errors
    /// Returns current-authority or bounded transport/response errors.
    pub async fn active_revision(
        &self,
        installation: &InstallationId,
        tenant: &TenantId,
    ) -> Result<ActiveRevision> {
        let result: ActiveRevision = self
            .tenant_read(
                &format!("tenants/{tenant}/active-configuration"),
                installation,
            )
            .await?;
        transport::response_matches(result.tenant_id == *tenant)?;
        Ok(result)
    }

    /// Read a nonsecret operator directory page using current `control:tenancy` authority.
    /// The first page establishes a revision. Pass it with every subsequent cursor;
    /// on revision conflict discard the partial scan and explicitly start again.
    /// `limit` is an upper bound: encoded bytes or server working capacity may
    /// shorten a page. Follow `next_after`, not the returned row count. Readers
    /// must share the server's grant-scope byte contract for scopes above 256 keys.
    ///
    /// # Errors
    /// Rejects limits outside 1..=100 and a cursor without a revision before HTTP.
    /// Returns authority, revision conflict, bounded transport or response-binding errors.
    pub async fn directory(
        &self,
        installation: &InstallationId,
        authority_revision: Option<AuthorityRevision>,
        after: Option<&DirectoryCursorV1>,
        limit: u16,
    ) -> Result<DirectoryPageV1> {
        if !(1..=100).contains(&limit) || (after.is_some() && authority_revision.is_none()) {
            return Err(Error::Request("invalid directory pagination"));
        }
        let mut url = self.action_url("directory")?;
        url.query_pairs_mut()
            .append_pair("limit", &limit.to_string());
        if let Some(revision) = authority_revision {
            url.query_pairs_mut()
                .append_pair("authority_revision", &revision.get().to_string());
        }
        if let Some(after) = after {
            url.query_pairs_mut().append_pair("after", after.as_str());
        }
        let result: DirectoryPageV1 = self
            .tenant_response(
                self.http
                    .get(url)
                    .bearer_auth(&self.token)
                    .header("Bitrouter-Installation-Id", installation.as_str()),
            )
            .await?;
        transport::response_matches(
            result.installation_id == *installation
                && authority_revision.is_none_or(|revision| result.authority_revision == revision)
                && result.entries.len() <= usize::from(limit)
                && after.is_none_or(|cursor| {
                    result
                        .entries
                        .iter()
                        .all(|entry| entry.key() > cursor.key())
                }),
        )?;
        Ok(result)
    }

    /// Read a tenant lifecycle record under installation authority.
    ///
    /// # Errors
    /// Returns authorization, transport, missing record or identity errors.
    pub async fn tenant(
        &self,
        installation: &InstallationId,
        tenant: &TenantId,
    ) -> Result<DirectoryEntryV1> {
        let entry = self
            .tenant_read(&format!("tenants/{tenant}"), installation)
            .await?;
        transport::response_matches(
            matches!(&entry, DirectoryEntryV1::Tenant { tenant_id, .. } if tenant_id == tenant),
        )?;
        Ok(entry)
    }

    /// Read a principal by its stable ID under installation authority.
    ///
    /// # Errors
    /// Returns authorization, transport, missing record or identity errors.
    pub async fn principal(
        &self,
        installation: &InstallationId,
        principal: &PrincipalId,
    ) -> Result<DirectoryEntryV1> {
        let entry = self
            .tenant_read(&format!("principals/{principal}"), installation)
            .await?;
        transport::response_matches(
            matches!(&entry, DirectoryEntryV1::Principal { principal_id, .. } if principal_id == principal),
        )?;
        Ok(entry)
    }

    /// Read a managed binding under installation authority.
    ///
    /// # Errors
    /// Returns authorization, transport, missing record or identity errors.
    pub async fn binding(
        &self,
        installation: &InstallationId,
        tenant: &TenantId,
        binding: &BindingId,
    ) -> Result<DirectoryEntryV1> {
        let entry = self
            .tenant_read(
                &format!("tenants/{tenant}/bindings/{binding}"),
                installation,
            )
            .await?;
        transport::response_matches(
            matches!(&entry, DirectoryEntryV1::Binding { tenant_id, binding_id, .. } if tenant_id == tenant && binding_id == binding),
        )?;
        Ok(entry)
    }

    /// Create or conditionally replace a tenant's immutable route.
    ///
    /// # Errors
    /// Returns invalid definition, authority, revision conflict or command
    /// recovery errors. Secrets belong in upstream credential writes.
    pub async fn put_route(
        &self,
        tenant: &TenantId,
        id: &ResourceId,
        input: &ResourceWrite,
    ) -> Result<OperationResult> {
        if input.definition.resource_kind() != ResourceKind::Route {
            return Err(Error::Request("route endpoint requires a route definition"));
        }
        self.put_managed_resource(ResourceOwner::Tenant(tenant), id, input)
            .await
    }

    /// Publish the named policy document under an immutable revision.
    ///
    /// # Errors
    /// Returns invalid definition, transport, permission or revision errors.
    pub async fn put_policy(
        &self,
        tenant: &TenantId,
        id: &ResourceId,
        input: &ResourceWrite,
    ) -> Result<OperationResult> {
        if !matches!(
            input.definition,
            bitrouter_ai::tenancy::resources::Definition::Policy { .. }
        ) {
            return Err(Error::Request(
                "policy endpoint requires a policy definition",
            ));
        }
        self.put_managed_resource(ResourceOwner::Tenant(tenant), id, input)
            .await
    }

    /// Read the source of an exact immutable tenant policy revision.
    ///
    /// # Errors
    /// Returns authorization, transport, resource or response identity errors.
    pub async fn policy_source(
        &self,
        installation: &InstallationId,
        tenant: &TenantId,
        id: &ResourceId,
        revision: &RevisionId,
    ) -> Result<bitrouter_ai::tenancy::resources::PolicySource> {
        self.managed_policy_source(installation, ResourceOwner::Tenant(tenant), id, revision)
            .await
    }

    /// Publish an immutable configuration for one route and native protocol.
    ///
    /// # Errors
    /// Rejects route/address mismatches, unsupported protocols, revision conflicts,
    /// authorization failures, and unresolved management outcomes.
    pub async fn publish_deployment(
        &self,
        tenant: &TenantId,
        id: &ResourceId,
        input: &DeploymentPut,
    ) -> Result<DeploymentPublished> {
        let [route] = input.configuration.document.routes.as_slice() else {
            return Err(Error::Request("deployment requires one exact route"));
        };
        if route.resource_id != *id {
            return Err(Error::Request("deployment route differs from request path"));
        }
        let command = &input.configuration;
        let result: DeploymentPublished = self
            .tenant_write(
                Method::PUT,
                &format!("tenants/{tenant}/deployments/{id}"),
                &command.installation_id,
                &command.operation_id,
                input,
            )
            .await?;
        transport::response_matches(
            result.installation_id == command.installation_id
                && result.tenant_id == *tenant
                && result.operation_id == command.operation_id
                && result.protocol == input.protocol
                && result.deployment_refs.iter().all(|reference| {
                    bitrouter_ai::executions::deployment::Deployment::decode(reference)
                        .is_ok_and(|deployment| deployment.route == *route)
                }),
        )
        .map_err(|error| transport::unknown(&command.operation_id, error))?;
        Ok(result)
    }

    pub(super) async fn tenant_read<O: DeserializeOwned + Validate>(
        &self,
        path: &str,
        installation: &InstallationId,
    ) -> Result<O> {
        let request = self
            .http
            .get(self.action_url(path)?)
            .bearer_auth(&self.token)
            .header("Bitrouter-Installation-Id", installation.as_str());
        self.tenant_response(request).await
    }

    pub(super) async fn tenant_response<O: DeserializeOwned + Validate>(
        &self,
        request: RequestBuilder,
    ) -> Result<O> {
        let report: Report<O> = self.send(request).await?;
        report
            .result
            .validate()
            .map_err(|_| Error::Response("invalid tenant Control result"))?;
        Ok(report.result)
    }

    pub(super) async fn tenant_write<I: Serialize + Validate, O: DeserializeOwned + Validate>(
        &self,
        method: Method,
        path: &str,
        installation: &InstallationId,
        operation: &OperationId,
        input: &I,
    ) -> Result<O> {
        input
            .validate()
            .map_err(|_| Error::Request("invalid tenant management command"))?;
        let body = serde_json::to_vec(&Write {
            spec_version: Version::Beta2,
            input,
        })
        .map_err(|_| Error::Request("invalid tenant management command encoding"))?;
        if body.len() > 2 * 1024 * 1024 {
            return Err(Error::Request("tenant management command exceeds 2 MiB"));
        }
        let request = self
            .http
            .request(method, self.action_url(path)?)
            .bearer_auth(&self.token)
            .header("Bitrouter-Installation-Id", installation.as_str())
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body);
        match self.tenant_response(request).await {
            Ok(result) => Ok(result),
            Err(error) if definite_rejection(&error, operation) => Err(error),
            Err(error) => Err(transport::unknown(operation, error)),
        }
    }
}

pub(super) fn definite_rejection(error: &Error, operation: &OperationId) -> bool {
    let Error::Control(failure) = error else {
        return false;
    };
    let Some(body) = &failure.body else {
        return false;
    };
    if failure.body_error.is_some() || body.operation_id.as_ref().is_some_and(|id| id != operation)
    {
        return false;
    }
    matches!(
        (failure.status, body.error.code.as_str()),
        (400, "invalid_request")
            | (401, "unauthorized")
            | (403, "forbidden" | "tenant_inactive")
            | (404, "not_found")
            | (
                409,
                "revision_conflict" | "operation_conflict" | "capability_mismatch"
            )
            | (410, "operation_expired")
            | (413, "payload_too_large")
            | (429, "capacity_exceeded")
    )
}
