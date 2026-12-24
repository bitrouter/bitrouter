//! Resolve each operation to one stable caller namespace without client hints.
use axum::http::HeaderMap;
use bitrouter_ai::tenancy::{
    authority::Permission,
    identity::{CredentialId, InstallationId, PrincipalId, TenantId},
    operation::ErrorCode,
};
use chrono::Utc;

use crate::tenancy::{
    Service,
    authority::live::{Authenticated, Authority},
    error::Failure,
    receipts::authorize_read,
};

use super::store::Key;

pub(in crate::tenancy) struct Owner {
    pub(in crate::tenancy) auth: Authenticated,
    pub(in crate::tenancy) installation: InstallationId,
    pub(in crate::tenancy) tenant: TenantId,
    pub(in crate::tenancy) principal: PrincipalId,
    pub(in crate::tenancy) credential: CredentialId,
}

#[derive(Clone, Copy)]
pub(in crate::tenancy) enum Operation {
    Submit,
    Read,
    Fence,
    Cancel,
    FilesRead,
    FilesWrite,
}

impl Owner {
    pub(in crate::tenancy) async fn resolve(
        service: &Service,
        headers: &HeaderMap,
        operation: Operation,
    ) -> Result<Self, Failure> {
        let token = crate::tenancy::execution::native_credential(
            headers,
            matches!(operation, Operation::FilesRead | Operation::FilesWrite),
        )?;
        // A default-routed submission needs the tenant's active pointer in
        // the same indexed authority read as its credential.
        let auth = service
            .authenticate_token(token, false, matches!(operation, Operation::Submit))
            .await?;
        let (installation, tenant, principal, credential) = service
            .authority
            .read()
            .map_err(Failure::from)?
            .check(&auth.lease, |view| {
                let snapshot = view.facts();
                let credential = snapshot.credential(&auth.caller, Utc::now())?;
                Ok((
                    snapshot.installation.clone(),
                    credential.tenant.clone(),
                    credential.principal.clone(),
                    credential.id.clone(),
                ))
            })
            .map_err(Failure::from)?;
        let owner = Self {
            auth,
            installation,
            tenant,
            principal,
            credential,
        };
        owner.check(&service.authority, operation)?;
        Ok(owner)
    }

    pub(in crate::tenancy) fn check(
        &self,
        authority: &Authority,
        operation: Operation,
    ) -> Result<(), Failure> {
        authority
            .read()
            .map_err(Failure::from)?
            .check(&self.auth.lease, |view| {
                let snapshot = view.facts();
                let credential = snapshot.credential(&self.auth.caller, Utc::now())?;
                if snapshot.installation != self.installation
                    || credential.tenant != self.tenant
                    || credential.principal != self.principal
                    || credential.id != self.credential
                {
                    return Err(ErrorCode::Forbidden);
                }
                if matches!(operation, Operation::FilesRead | Operation::FilesWrite) {
                    let effective =
                        snapshot.effective(&self.auth.caller, &self.tenant, Utc::now())?;
                    let permission = if matches!(operation, Operation::FilesWrite) {
                        Permission::FilesWrite
                    } else {
                        Permission::FilesRead
                    };
                    return if !credential.audit_reader
                        && effective.permits(permission)
                        && effective.covers(&crate::tenancy::mutation::tenant_scope())
                    {
                        Ok(())
                    } else {
                        Err(ErrorCode::Forbidden)
                    };
                }
                // A provisioned audit reader receives only the stable principal
                // attached to this credential on the named path, even though the
                // older control-plane receipt API has tenant-wide authorization.
                // It is the delegated recovery path for that principal: it may
                // read and fence, which never sends, but never submit. Its
                // shape and the tenant are checked by `authorize_read` below.
                let delegated = matches!(operation, Operation::Fence)
                    && credential.audit_reader
                    && credential
                        .permissions
                        .contains(&Permission::ExecutionRecover);
                if matches!(
                    operation,
                    Operation::Submit | Operation::Fence | Operation::Cancel
                ) && !delegated
                {
                    let effective =
                        snapshot.effective(&self.auth.caller, &self.tenant, Utc::now())?;
                    if !effective.permits(Permission::ExecutionSubmit) {
                        return Err(ErrorCode::Forbidden);
                    }
                }
                authorize_read(snapshot, &self.auth.caller, &self.tenant)
            })
            .map_err(Failure::from)
    }

    /// Recheck the evidence permission on the original submitting credential.
    pub(in crate::tenancy) fn check_evidence(&self, authority: &Authority) -> Result<(), Failure> {
        authority
            .read()
            .map_err(Failure::from)?
            .check(&self.auth.lease, |view| {
                let effective =
                    view.facts()
                        .effective(&self.auth.caller, &self.tenant, Utc::now())?;
                if effective.permits(Permission::ExecutionSubmit)
                    && effective.permits(Permission::ExecutionEvidenceRead)
                {
                    Ok(())
                } else {
                    Err(ErrorCode::Forbidden)
                }
            })
            .map_err(Failure::from)
    }

    pub(super) fn key<'a>(&'a self, id: &'a str) -> Key<'a> {
        Key {
            installation: &self.installation,
            tenant: &self.tenant,
            principal: &self.principal,
            id,
        }
    }
}
