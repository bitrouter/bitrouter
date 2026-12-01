use bitrouter_ai::{
    control::{
        Report,
        credentials::{CredentialPut, CredentialRevoke},
        resources::{ResourcePage, ResourcePageQuery, ResourceWrite},
    },
    tenancy::{
        authority::{OwnerKind, ResourceKind},
        identity::{InstallationId, OperationId, OwnerId, ResourceId, RevisionId, TenantId},
        operation::OperationResult,
        resources::{Definition, PolicySource, ResourceStatus},
        validation::Validate,
    },
};
use reqwest::{Method, RequestBuilder};

use super::{ControlClient, management::definite_rejection};
use crate::{
    error::{Error, Result},
    tenancy::transport,
};

/// Owner namespace of a managed resource.
#[derive(Debug, Clone, Copy)]
pub enum ResourceOwner<'a> {
    /// A tenant owns this resource.
    Tenant(&'a TenantId),
    /// This resource belongs to an installation-managed pool.
    Pool(&'a OwnerId),
}

impl<'a> ResourceOwner<'a> {
    fn identity(self) -> (OwnerKind, &'a str) {
        match self {
            Self::Tenant(id) => (OwnerKind::Tenant, id.as_str()),
            Self::Pool(id) => (OwnerKind::OperatorPool, id.as_str()),
        }
    }

    fn path(self, collection: ResourceCollection) -> String {
        let (kind, id) = self.identity();
        let owners = match kind {
            OwnerKind::Tenant => "tenants",
            OwnerKind::OperatorPool => "pools",
        };
        let name = match collection {
            ResourceCollection::UpstreamCredentials => "upstream-credentials",
            ResourceCollection::Routes => "routes",
            ResourceCollection::Policies => "policies",
            ResourceCollection::AdmissionProfiles => "admission-profiles",
        };
        format!("{owners}/{id}/{name}")
    }
}

/// Named resource collection on the Control API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceCollection {
    /// Write-only upstream credentials and their nonsecret status.
    UpstreamCredentials,
    /// Routes and profiled routes.
    Routes,
    /// Named policy documents.
    Policies,
    /// Installation-managed operational admission profiles.
    AdmissionProfiles,
}

impl ResourceCollection {
    fn kind(self) -> ResourceKind {
        match self {
            Self::UpstreamCredentials => ResourceKind::Credential,
            Self::Routes => ResourceKind::Route,
            Self::Policies | Self::AdmissionProfiles => ResourceKind::Policy,
        }
    }

    fn matches(self, owner: ResourceOwner<'_>, entry: &ResourceStatus) -> bool {
        (
            entry.reference.owner_kind,
            entry.reference.owner_id.as_str(),
        ) == owner.identity()
            && self.kind() == entry.reference.resource_kind
    }
}

impl ControlClient {
    /// List managed heads with installation administrator authority.
    ///
    /// # Errors
    /// Returns invalid pagination, insufficient authority, or transport errors.
    pub async fn managed_resource_page(
        &self,
        installation: &InstallationId,
        owner: ResourceOwner<'_>,
        collection: ResourceCollection,
        query: &ResourcePageQuery,
    ) -> Result<ResourcePage> {
        query
            .validate()
            .map_err(|_| Error::Request("invalid resource page query"))?;
        let request = self
            .managed_request(Method::GET, &owner.path(collection), installation)?
            .query(query);
        let result: ResourcePage = self.tenant_response(request).await?;
        transport::response_matches(
            result.installation_id == *installation
                && query
                    .authority_revision
                    .is_none_or(|revision| result.authority_revision.get() == revision)
                && result.entries.len() <= usize::from(query.limit)
                && result
                    .entries
                    .iter()
                    .all(|entry| collection.matches(owner, entry)),
        )?;
        Ok(result)
    }

    /// Read the current managed head and its lifecycle.
    ///
    /// # Errors
    /// Returns authority, transport, missing resource or response identity errors.
    pub async fn managed_resource_head(
        &self,
        installation: &InstallationId,
        owner: ResourceOwner<'_>,
        collection: ResourceCollection,
        id: &ResourceId,
    ) -> Result<ResourceStatus> {
        let status: ResourceStatus = self
            .tenant_read(&format!("{}/{id}", owner.path(collection)), installation)
            .await?;
        Self::bind_status(installation, owner, collection, id, &status)?;
        transport::response_matches(
            status.head_revision.as_ref() == Some(&status.reference.revision_id),
        )?;
        Ok(status)
    }

    /// Read the nonsecret lifecycle of an exact revision. Use `managed_policy_source` for policy content.
    ///
    /// # Errors
    /// Returns authority, transport, missing revision or response identity errors.
    pub async fn managed_resource_revision(
        &self,
        installation: &InstallationId,
        owner: ResourceOwner<'_>,
        collection: ResourceCollection,
        id: &ResourceId,
        revision: &RevisionId,
    ) -> Result<ResourceStatus> {
        if collection == ResourceCollection::Policies {
            return self
                .managed_policy_source(installation, owner, id, revision)
                .await
                .map(|result| result.status);
        }
        let status: ResourceStatus = self
            .tenant_read(
                &format!("{}/{id}/revisions/{revision}", owner.path(collection)),
                installation,
            )
            .await?;
        Self::bind_status(installation, owner, collection, id, &status)?;
        transport::response_matches(status.reference.revision_id == *revision)?;
        Ok(status)
    }

    /// Read one immutable policy revision, including the retained source.
    ///
    /// # Errors
    /// Returns authority, transport, missing revision or response identity errors.
    pub async fn managed_policy_source(
        &self,
        installation: &InstallationId,
        owner: ResourceOwner<'_>,
        id: &ResourceId,
        revision: &RevisionId,
    ) -> Result<PolicySource> {
        let collection = ResourceCollection::Policies;
        let result: PolicySource = self
            .tenant_read(
                &format!("{}/{id}/revisions/{revision}", owner.path(collection)),
                installation,
            )
            .await?;
        Self::bind_status(installation, owner, collection, id, &result.status)?;
        transport::response_matches(result.status.reference.revision_id == *revision)?;
        Ok(result)
    }

    /// Create or conditionally update a route, policy, or admission profile.
    ///
    /// # Errors
    /// Returns invalid definition, authorization, conflict, or unknown operation errors.
    pub async fn put_managed_resource(
        &self,
        owner: ResourceOwner<'_>,
        id: &ResourceId,
        input: &ResourceWrite,
    ) -> Result<OperationResult> {
        let collection = match &input.definition {
            Definition::Route { .. } | Definition::ProfiledRoute { .. } => {
                ResourceCollection::Routes
            }
            Definition::Policy { .. } => ResourceCollection::Policies,
            Definition::AdmissionProfile { .. } => ResourceCollection::AdmissionProfiles,
            Definition::Credential { .. } => {
                return Err(Error::Request("use the upstream credential write contract"));
            }
        };
        let result = self
            .tenant_write(
                Method::PUT,
                &format!("{}/{id}", owner.path(collection)),
                &input.installation_id,
                &input.operation_id,
                input,
            )
            .await?;
        transport::operation_result(result, &input.operation_id, Some(id.as_str()), None)
    }

    /// Create or rotate a write-only upstream credential for either owner namespace.
    ///
    /// # Errors
    /// Returns invalid input, authorization, conflict, or unknown operation errors.
    pub async fn put_managed_upstream_credential(
        &self,
        owner: ResourceOwner<'_>,
        id: &ResourceId,
        input: &CredentialPut,
    ) -> Result<OperationResult> {
        let path = format!(
            "{}/{id}",
            owner.path(ResourceCollection::UpstreamCredentials)
        );
        let request = self
            .managed_request(Method::PUT, &path, &input.installation_id)?
            .json(input);
        self.managed_mutation(request, id, None, &input.operation_id)
            .await
    }

    /// Revoke the exact revision for future use.
    ///
    /// # Errors
    /// Returns authorization, conflict, or unknown operation errors.
    pub async fn revoke_managed_resource_revision(
        &self,
        owner: ResourceOwner<'_>,
        collection: ResourceCollection,
        id: &ResourceId,
        revision: &RevisionId,
        input: &CredentialRevoke,
    ) -> Result<OperationResult> {
        let path = format!("{}/{id}/revisions/{revision}", owner.path(collection));
        let request = self
            .managed_request(Method::DELETE, &path, &input.installation_id)?
            .json(input);
        self.managed_mutation(request, id, Some(revision), &input.operation_id)
            .await
    }

    fn bind_status(
        installation: &InstallationId,
        owner: ResourceOwner<'_>,
        collection: ResourceCollection,
        id: &ResourceId,
        status: &ResourceStatus,
    ) -> Result<()> {
        transport::response_matches(
            status.installation_id == *installation
                && collection.matches(owner, status)
                && status.reference.resource_id == *id,
        )
    }

    fn managed_request(
        &self,
        method: Method,
        path: &str,
        installation: &InstallationId,
    ) -> Result<RequestBuilder> {
        Ok(self
            .http
            .request(method, self.action_url(path)?)
            .bearer_auth(&self.token)
            .header("Bitrouter-Installation-Id", installation.as_str()))
    }

    async fn managed_mutation(
        &self,
        request: RequestBuilder,
        id: &ResourceId,
        revision: Option<&RevisionId>,
        operation: &OperationId,
    ) -> Result<OperationResult> {
        match self.send::<Report<OperationResult>>(request).await {
            Ok(report) => {
                report.result.validate().map_err(|_| {
                    transport::unknown(operation, Error::Response("invalid resource operation"))
                })?;
                transport::operation_result(report.result, operation, Some(id.as_str()), revision)
            }
            Err(error) if definite_rejection(&error, operation) => Err(error),
            Err(error) => Err(transport::unknown(operation, error)),
        }
    }
}
