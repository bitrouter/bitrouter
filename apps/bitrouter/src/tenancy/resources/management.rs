//! Protected dynamic provisioning through the existing authority transaction.

#[cfg(test)]
mod tests;

mod put;

use bitrouter_ai::tenancy::{
    authority::{GrantScope, OwnerKind, Permission, ResourceKey, ResourceKind},
    configuration::ResourceRef,
    identity::{RevisionId, TenantId},
    operation::ErrorCode,
    resources::ResourceStatus,
};
use chrono::{DateTime, Utc};
use sea_orm::ConnectionTrait;

use super::{
    Resources, compiler, lifecycle,
    manifest::{Artifact, Definition, Import},
    storage,
};
use crate::tenancy::{
    Service,
    command::Command,
    configuration,
    configuration_store::StoredResource,
    error::Failure,
    model::{Caller, ReadContext, Snapshot},
    mutation::{Applied, Prepared},
    store::Change,
};

type Result<T> = std::result::Result<T, ErrorCode>;

fn reference(key: &ResourceKey, revision: RevisionId) -> ResourceRef {
    ResourceRef {
        owner_kind: key.owner_kind,
        owner_id: key.owner_id.clone(),
        resource_kind: key.resource_kind,
        resource_id: key.resource_id.clone(),
        revision_id: revision,
    }
}

fn authorize(
    state: &Snapshot,
    caller: &Caller,
    tenant: Option<&TenantId>,
    key: &ResourceKey,
    permission: Permission,
    now: DateTime<Utc>,
) -> Result<()> {
    let Some(tenant) = tenant else {
        if !matches!(caller, Caller::Installation(_)) || key.owner_kind != OwnerKind::OperatorPool {
            return Err(ErrorCode::Forbidden);
        }
        state.principal(caller, now)?;
        return Ok(());
    };
    if key.owner_kind == OwnerKind::OperatorPool
        && permission != Permission::ResourceRead
        && !matches!(caller, Caller::Installation(_))
    {
        return Err(ErrorCode::Forbidden);
    }
    let scope = reference(
        key,
        "authorization"
            .try_into()
            .map_err(|_| ErrorCode::AuthorityUnavailable)?,
    );
    configuration::authorize(state, caller, tenant, permission, &[scope], now)
}

fn permission(kind: ResourceKind, revoke: bool) -> Permission {
    if kind == ResourceKind::Credential {
        Permission::CredentialManage
    } else if revoke {
        Permission::PolicyActivate
    } else {
        Permission::ResourceDraft
    }
}

fn context(caller: &Caller, tenant: Option<&TenantId>, key: &ResourceKey) -> ReadContext {
    match (caller, tenant) {
        (Caller::Credential(_), Some(tenant)) => ReadContext::Tenant {
            tenant: tenant.clone(),
            permission: Permission::ResourceRead,
            scopes: vec![GrantScope::Resources {
                resources: vec![key.clone()],
            }],
        },
        _ => ReadContext::Installation,
    }
}

impl Resources {
    pub(in crate::tenancy) fn management_digest(
        &self,
        command: &Command,
        digest: &str,
    ) -> Result<String> {
        if command.resource_put().is_none() {
            return Ok(digest.to_owned());
        }
        self.key
            .as_ref()
            .ok_or(ErrorCode::CapabilityMismatch)?
            .fingerprint(
                "tenancy-resource-command-v1",
                "operation",
                digest.as_bytes(),
            )
            .map_err(|_| ErrorCode::AuthorityUnavailable)
    }

    async fn prepare_resource(
        &self,
        db: &impl ConnectionTrait,
        state: &Snapshot,
        caller: &Caller,
        tenant: Option<&TenantId>,
        input: put::Put<'_>,
    ) -> Result<StoredResource> {
        if self.key.is_none() {
            return Err(ErrorCode::CapabilityMismatch);
        }
        let revision = uuid::Uuid::new_v4()
            .to_string()
            .try_into()
            .map_err(|_| ErrorCode::AuthorityUnavailable)?;
        let definition = input.definition()?;
        let import = Import {
            reference: reference(input.key, revision),
            definition,
        };
        import.validate().map_err(|_| ErrorCode::InvalidRequest)?;
        // Only variables the operator listed can become provider credentials.
        if let Definition::EnvironmentCredential { secret_env } = &import.definition
            && !self.secret_env.contains_key(secret_env)
        {
            return Err(ErrorCode::Forbidden);
        }
        let dependencies = import.definition.dependencies();
        for dependency in &dependencies {
            authorize(
                state,
                caller,
                tenant,
                &dependency.key(),
                Permission::ResourceRead,
                Utc::now(),
            )?;
        }
        let closure = self.closure(db, &dependencies).await?;
        for artifact in &closure {
            authorize(
                state,
                caller,
                tenant,
                &artifact.reference.key(),
                Permission::ResourceRead,
                Utc::now(),
            )?;
            super::lifecycle::check_in(
                db,
                &state.installation,
                state.revision,
                &artifact.reference,
            )
            .await?;
            if artifact.reference.resource_kind == ResourceKind::Credential {
                authorize(
                    state,
                    caller,
                    tenant,
                    &artifact.reference.key(),
                    Permission::CredentialUse,
                    Utc::now(),
                )?;
            }
        }
        super::qualify_model_policies(&closure)?;
        let envelope = if import.definition.is_route() {
            let policy = import.definition.policy_reference().and_then(|reference| {
                closure
                    .iter()
                    .find(|artifact| &artifact.reference == reference)
            });
            let envelope =
                compiler::prepare_route(&import, policy).map_err(|_| ErrorCode::InvalidRequest)?;
            self.authorize_endpoints(caller, &envelope)?;
            self.authorize_secret_env(&envelope, &closure)?;
            Some(envelope)
        } else {
            None
        };
        let artifact = Artifact {
            reference: import.reference,
            definition: import.definition,
            envelope,
        };
        if artifact.definition.is_profiled() {
            let mut complete = closure;
            complete.push(artifact.clone());
            super::admission::validate_graph(&complete).map_err(|_| ErrorCode::InvalidRequest)?;
        }
        storage::seal(self, &artifact).map_err(|_| ErrorCode::InvalidRequest)
    }

    /// An environment-sourced key reaches only the origins its operator
    /// allowlist entry names, whoever writes the route.
    pub(super) fn authorize_secret_env(
        &self,
        envelope: &compiler::RouteEnvelope,
        closure: &[Artifact],
    ) -> Result<()> {
        for target in envelope.chains.iter().flat_map(|chain| &chain.targets) {
            let Some(Definition::EnvironmentCredential { secret_env }) = closure
                .iter()
                .find(|artifact| artifact.reference == target.credential)
                .map(|artifact| &artifact.definition)
            else {
                continue;
            };
            let api_base = target
                .target
                .get("api_base")
                .and_then(serde_json::Value::as_str)
                .ok_or(ErrorCode::InvalidRequest)?;
            if !self.secret_env_allows(secret_env, api_base) {
                return Err(ErrorCode::Forbidden);
            }
        }
        Ok(())
    }

    fn authorize_endpoints(
        &self,
        caller: &Caller,
        envelope: &compiler::RouteEnvelope,
    ) -> Result<()> {
        for target in envelope.chains.iter().flat_map(|chain| &chain.targets) {
            let raw = target
                .target
                .get("api_base")
                .and_then(serde_json::Value::as_str)
                .ok_or(ErrorCode::InvalidRequest)?;
            let url = url::Url::parse(raw).map_err(|_| ErrorCode::InvalidRequest)?;
            if !url.username().is_empty()
                || url.password().is_some()
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err(ErrorCode::InvalidRequest);
            }
            if matches!(caller, Caller::Installation(_)) {
                continue;
            }
            // Origins are operator-controlled network authority. DNS and routing
            // for an approved origin must remain under the operator's control.
            // https://url.spec.whatwg.org/#origin
            if !self
                .approved_origins
                .iter()
                .any(|origin| origin.trim_end_matches('/') == url.origin().ascii_serialization())
            {
                return Err(ErrorCode::Forbidden);
            }
            // A selected origin cannot be overridden with a tenant-supplied Host,
            // credential, forwarding or hop-by-hop header.
            if let Some(headers) = target
                .target
                .get("headers")
                .and_then(serde_json::Value::as_array)
            {
                for header in headers {
                    let name = header
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .ok_or(ErrorCode::InvalidRequest)?;
                    if !matches!(
                        name.to_ascii_lowercase().as_str(),
                        "anthropic-version" | "anthropic-beta" | "openai-beta" | "accept"
                    ) {
                        return Err(ErrorCode::Forbidden);
                    }
                }
            }
        }
        Ok(())
    }
}

pub(in crate::tenancy) async fn prepare(
    db: &impl ConnectionTrait,
    resources: &Resources,
    state: &Snapshot,
    caller: &Caller,
    command: &Command,
    now: DateTime<Utc>,
) -> Result<(ReadContext, Option<StoredResource>)> {
    if let Some((tenant, input)) = put::input(command) {
        if resources.file_owned_key(input.key) {
            return Err(ErrorCode::Forbidden);
        }
        input.authorize(state, caller)?;
        authorize(
            state,
            caller,
            tenant,
            input.key,
            permission(input.key.resource_kind, false),
            now,
        )?;
        // Authorized CAS rejection belongs to the durable operation path.
        // Do not spend compilation/crypto work on a known stale head, but
        // still let apply retain its exact keyed digest and scoped outcome.
        if state.resource_lifecycle.head(input.key) != input.expected_revision.as_ref() {
            return Ok((context(caller, tenant, input.key), None));
        }
        if input.definition()?.is_admission_profile()
            && !state.resource_admission.has_profile_key(input.key)
            && super::storage::resource_key_exists(db, input.key)
                .await
                .map_err(|_| ErrorCode::StorageUnavailable)?
        {
            return Err(ErrorCode::InvalidRequest);
        }
        let record = resources
            .prepare_resource(db, state, caller, tenant, input)
            .await?;
        return Ok((context(caller, tenant, input.key), Some(record)));
    }
    match command.resource_revoke() {
        Some((tenant, input)) => {
            let key = input.reference.key();
            if resources.file_owned_key(&key) {
                return Err(ErrorCode::Forbidden);
            }
            authorize(
                state,
                caller,
                tenant,
                &key,
                permission(key.resource_kind, true),
                now,
            )?;
            resources.load(db, &input.reference).await?;
            Ok((context(caller, tenant, &key), None))
        }
        _ => Err(ErrorCode::InvalidRequest),
    }
}

pub(in crate::tenancy) fn apply(
    state: &mut Snapshot,
    caller: &Caller,
    command: &Command,
    prepared: &Prepared,
    now: DateTime<Utc>,
) -> Result<Applied> {
    let authority_revision = state
        .revision
        .get()
        .checked_add(1)
        .and_then(|value| value.try_into().ok())
        .ok_or(ErrorCode::AuthorityUnavailable)?;
    let mut changes = Vec::new();
    let record = if let Some((tenant, input)) = put::input(command) {
        input.authorize(state, caller)?;
        authorize(
            state,
            caller,
            tenant,
            input.key,
            permission(input.key.resource_kind, false),
            now,
        )?;
        if state.resource_lifecycle.head(input.key) != input.expected_revision.as_ref() {
            return Err(ErrorCode::RevisionConflict);
        }
        let retained = prepared
            .resource
            .as_ref()
            .ok_or(ErrorCode::AuthorityUnavailable)?;
        if let Some(previous) = state.resource_lifecycle.head(input.key) {
            let previous = reference(input.key, previous.clone());
            let mut old = state
                .resource_lifecycle
                .record(&previous)
                .cloned()
                .ok_or(ErrorCode::AuthorityUnavailable)?;
            old.is_head = false;
            old.authority_revision = authority_revision;
            state.resource_lifecycle.insert(old.clone());
            changes.push(Change::ResourceLifecycle {
                installation: state.installation.clone(),
                record: old,
            });
        }
        changes.push(Change::Resource(retained.clone()));
        for entry in super::admission::index::entries(&retained.reference, &input.definition()?)
            .map_err(|_| ErrorCode::AuthorityUnavailable)?
        {
            changes.push(Change::AdmissionIndex(entry));
        }
        if input.affects_admission() {
            input.apply(
                std::sync::Arc::make_mut(&mut state.resource_admission),
                &retained.reference,
            );
        }
        lifecycle::Record {
            reference: retained.reference.clone(),
            is_head: true,
            revoked: false,
            authority_revision,
        }
    } else {
        match command.resource_revoke() {
            Some((tenant, input)) => {
                let key = input.reference.key();
                authorize(
                    state,
                    caller,
                    tenant,
                    &key,
                    permission(key.resource_kind, true),
                    now,
                )?;
                if state.revision != input.expected_authority_revision {
                    return Err(ErrorCode::RevisionConflict);
                }
                lifecycle::Record {
                    reference: input.reference.clone(),
                    is_head: state
                        .resource_lifecycle
                        .record(&input.reference)
                        .is_some_and(|r| r.is_head),
                    revoked: true,
                    authority_revision,
                }
            }
            _ => return Err(ErrorCode::InvalidRequest),
        }
    };
    let resource = record.reference.resource_id.clone();
    let revision = record.reference.revision_id.clone();
    if state.resource_admission.tracks(&record.reference) {
        let admission = std::sync::Arc::make_mut(&mut state.resource_admission);
        for change in &changes {
            if let Change::ResourceLifecycle { record, .. } = change
                && admission.tracks(&record.reference)
            {
                admission.apply_lifecycle(record);
            }
        }
        admission.apply_lifecycle(&record);
    }
    state.resource_lifecycle.insert(record.clone());
    changes.push(Change::ResourceLifecycle {
        installation: state.installation.clone(),
        record,
    });
    Ok(Applied {
        changes,
        resource,
        revision,
        issued: None,
        configuration: None,
    })
}

impl Service {
    pub(in crate::tenancy) async fn management_capabilities(
        &self,
        caller: &Caller,
    ) -> std::result::Result<bitrouter_ai::control::TenantManagement, Failure> {
        self.with_capability_authority(caller, |state| {
            Ok(bitrouter_ai::control::TenantManagement {
                installation_id: state.installation.clone(),
                installation_admin: matches!(caller, Caller::Installation(_)),
                upstream_credential_provisioning: self.resources.key.is_some(),
            })
        })
        .await
    }

    pub(in crate::tenancy) async fn resource_heads(
        &self,
        caller: &Caller,
        owner: (OwnerKind, &bitrouter_ai::tenancy::identity::OwnerId),
        kind: ResourceKind,
        profile: Option<bool>,
        query: bitrouter_ai::control::resources::ResourcePageQuery,
    ) -> std::result::Result<bitrouter_ai::control::resources::ResourcePage, Failure> {
        if !matches!(caller, Caller::Installation(_)) {
            return Err(ErrorCode::Forbidden.into());
        }
        use bitrouter_ai::tenancy::validation::Validate;
        query.validate().map_err(|_| ErrorCode::InvalidRequest)?;
        let (installation_id, authority_revision) = self
            .with_capability_authority(caller, |state| {
                if query
                    .authority_revision
                    .is_some_and(|expected| state.revision.get() != expected)
                {
                    return Err(ErrorCode::RevisionConflict);
                }
                Ok((state.installation.clone(), state.revision))
            })
            .await?;
        if let Some(catalog) = self.resources.file_pool(owner.0, owner.1.as_str()) {
            return Ok(catalog.page(kind, profile, &query, authority_revision));
        }
        let _permit = self.read_permit()?;
        let (entries, next_after) =
            tokio::time::timeout(crate::tenancy::MANAGEMENT_TIMEOUT, async {
                let mut records = lifecycle::head_page(
                    &self.db,
                    &installation_id,
                    owner,
                    kind,
                    query.after.as_ref(),
                    query.limit,
                )
                .await
                .map_err(|error| self.retained_read_failure(error))?;
                let next_after = if records.len() > usize::from(query.limit) {
                    records.pop();
                    records
                        .last()
                        .map(|record| record.reference.resource_id.clone())
                } else {
                    None
                };
                let mut entries = Vec::new();
                for record in records {
                    if record.authority_revision > authority_revision {
                        return Err(ErrorCode::RevisionConflict.into());
                    }
                    if let Some(profile) = profile {
                        let artifact = self
                            .resources
                            .load(&self.db, &record.reference)
                            .await
                            .map_err(|code| self.retained_access_failure(code))?;
                        if artifact.definition.is_admission_profile() != profile {
                            continue;
                        }
                    }
                    entries.push(ResourceStatus {
                        format: 1,
                        installation_id: installation_id.clone(),
                        authority_revision,
                        head_revision: Some(record.reference.revision_id.clone()),
                        reference: record.reference,
                        revoked: record.revoked,
                    });
                }
                Ok::<_, Failure>((entries, next_after))
            })
            .await
            .map_err(|_| Failure::from(ErrorCode::CapacityExceeded))??;
        if self.current()?.revision != authority_revision {
            return Err(ErrorCode::RevisionConflict.into());
        }
        Ok(bitrouter_ai::control::resources::ResourcePage {
            installation_id,
            authority_revision,
            entries,
            next_after,
        })
    }

    async fn resource_identity(
        &self,
        caller: &Caller,
        tenant: Option<&TenantId>,
        resource: Option<ResourceRef>,
    ) -> std::result::Result<crate::tenancy::authority::live::Authenticated, Failure> {
        use crate::tenancy::actor::AuthoritySubject;
        let subject = if let Some(tenant) = tenant {
            AuthoritySubject::Tenant {
                caller: caller.clone(),
                tenant: tenant.clone(),
                active: false,
                resource,
            }
        } else {
            if !matches!(caller, Caller::Installation(_)) {
                return Err(ErrorCode::Forbidden.into());
            }
            match resource {
                Some(resource) => AuthoritySubject::PoolResource {
                    caller: caller.clone(),
                    resource,
                },
                None => AuthoritySubject::Caller(caller.clone()),
            }
        };
        self.authority_read(subject).await
    }

    pub(in crate::tenancy) async fn managed_resource_head(
        &self,
        caller: &Caller,
        tenant: Option<&TenantId>,
        key: &ResourceKey,
    ) -> std::result::Result<ResourceStatus, Failure> {
        if let Some(catalog) = self
            .resources
            .file_pool(key.owner_kind, key.owner_id.as_str())
        {
            return self
                .with_capability_authority(caller, |state| {
                    authorize(
                        state,
                        caller,
                        tenant,
                        key,
                        Permission::ResourceRead,
                        Utc::now(),
                    )?;
                    catalog.head(key, state.revision).ok_or(ErrorCode::NotFound)
                })
                .await;
        }
        let identity = self.resource_identity(caller, tenant, None).await?;
        let installation = self
            .authority
            .read()
            .map_err(Failure::from)?
            .check(&identity.lease, |view| {
                let state = view.facts();
                authorize(
                    state,
                    caller,
                    tenant,
                    key,
                    Permission::ResourceRead,
                    Utc::now(),
                )?;
                Ok(state.installation.clone())
            })
            .map_err(Failure::from)?;
        let record = {
            let _permit = self.read_permit()?;
            tokio::time::timeout(
                crate::tenancy::MANAGEMENT_TIMEOUT,
                lifecycle::head(&self.db, &installation, key),
            )
            .await
            .map_err(|_| self.unavailable())?
            .map_err(|error| self.retained_read_failure(error))?
        };
        self.authority
            .read()
            .map_err(Failure::from)?
            .check(&identity.lease, |view| {
                let state = view.facts();
                authorize(
                    state,
                    caller,
                    tenant,
                    key,
                    Permission::ResourceRead,
                    Utc::now(),
                )?;
                if state.revision != identity.observed_revision {
                    return Err(ErrorCode::RevisionConflict);
                }
                let record = record.ok_or(ErrorCode::NotFound)?;
                if record.authority_revision > state.revision {
                    return Err(ErrorCode::RevisionConflict);
                }
                Ok(ResourceStatus {
                    format: 1,
                    installation_id: installation,
                    authority_revision: state.revision,
                    head_revision: Some(record.reference.revision_id.clone()),
                    reference: record.reference,
                    revoked: record.revoked,
                })
            })
            .map_err(Failure::from)
    }

    #[cfg(test)]
    pub(in crate::tenancy) async fn resource_status(
        &self,
        caller: &Caller,
        tenant: &TenantId,
        reference: &ResourceRef,
    ) -> std::result::Result<ResourceStatus, Failure> {
        self.addressed_resource_status(caller, Some(tenant), reference)
            .await
    }

    pub(in crate::tenancy) async fn addressed_resource_status(
        &self,
        caller: &Caller,
        tenant: Option<&TenantId>,
        reference: &ResourceRef,
    ) -> std::result::Result<ResourceStatus, Failure> {
        if self.resources.file_owned_key(&reference.key()) {
            let head = self
                .managed_resource_head(caller, tenant, &reference.key())
                .await?;
            return (head.reference == *reference)
                .then_some(head)
                .ok_or_else(|| ErrorCode::NotFound.into());
        }
        self.resource_view(caller, tenant, reference)
            .await
            .map(|(status, _)| status)
    }

    pub(in crate::tenancy) async fn typed_policy_status(
        &self,
        caller: &Caller,
        tenant: Option<&TenantId>,
        reference: &ResourceRef,
        admission_profile: bool,
    ) -> std::result::Result<ResourceStatus, Failure> {
        if self.resources.file_owned_key(&reference.key()) {
            let status = self
                .addressed_resource_status(caller, tenant, reference)
                .await?;
            return admission_profile
                .then_some(status)
                .ok_or_else(|| ErrorCode::NotFound.into());
        }
        let (status, artifact) = self.resource_view(caller, tenant, reference).await?;
        if !matches!(
            (admission_profile, artifact.definition),
            (true, super::manifest::Definition::AdmissionProfile { .. })
                | (false, super::manifest::Definition::Policy { .. })
        ) {
            return Err(ErrorCode::NotFound.into());
        }
        Ok(status)
    }

    #[cfg(test)]
    pub(in crate::tenancy) async fn policy_source(
        &self,
        caller: &Caller,
        tenant: &TenantId,
        reference: &ResourceRef,
    ) -> std::result::Result<bitrouter_ai::tenancy::resources::PolicySource, Failure> {
        self.addressed_policy_source(caller, Some(tenant), reference)
            .await
    }

    pub(in crate::tenancy) async fn addressed_policy_source(
        &self,
        caller: &Caller,
        tenant: Option<&TenantId>,
        reference: &ResourceRef,
    ) -> std::result::Result<bitrouter_ai::tenancy::resources::PolicySource, Failure> {
        let (status, artifact) = self.resource_view(caller, tenant, reference).await?;
        let super::manifest::Definition::Policy { document, name, .. } = artifact.definition else {
            return Err(ErrorCode::NotFound.into());
        };
        Ok(bitrouter_ai::tenancy::resources::PolicySource {
            status,
            document,
            name,
        })
    }

    async fn resource_view(
        &self,
        caller: &Caller,
        tenant: Option<&TenantId>,
        reference: &ResourceRef,
    ) -> std::result::Result<(ResourceStatus, Artifact), Failure> {
        let identity = self
            .resource_identity(caller, tenant, Some(reference.clone()))
            .await?;
        self.authority
            .read()
            .map_err(Failure::from)?
            .check(&identity.lease, |view| {
                authorize(
                    view.facts(),
                    caller,
                    tenant,
                    &reference.key(),
                    Permission::ResourceRead,
                    Utc::now(),
                )
            })
            .map_err(Failure::from)?;
        let _permit = self.read_permit()?;
        // Authenticate encrypted content without disclosing it.
        let artifact = tokio::time::timeout(
            crate::tenancy::MANAGEMENT_TIMEOUT,
            self.resources.load(&self.db, reference),
        )
        .await
        .map_err(|_| self.unavailable())?
        .map_err(|code| self.retained_access_failure(code))?;
        self.authority
            .read()
            .map_err(Failure::from)?
            .check(&identity.lease, |view| {
                let state = view.facts();
                authorize(
                    state,
                    caller,
                    tenant,
                    &reference.key(),
                    Permission::ResourceRead,
                    Utc::now(),
                )?;
                // The exact revision's grant stays live, but a newly published head
                // may be outside this read set. Never report it under a newer stamp.
                if state.revision != identity.observed_revision {
                    return Err(ErrorCode::AuthorityUnavailable);
                }
                Ok((
                    ResourceStatus {
                        format: 1,
                        installation_id: state.installation.clone(),
                        reference: reference.clone(),
                        authority_revision: state.revision,
                        head_revision: state.resource_lifecycle.head(&reference.key()).cloned(),
                        revoked: state.resource_lifecycle.revoked(reference),
                    },
                    artifact,
                ))
            })
            .map_err(Failure::from)
    }
}
