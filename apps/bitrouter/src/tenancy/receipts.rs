//! Strict receipts reuse the admitted execution, writer and completion custody.
//! Public receipt DTOs are evidence; none of them creates an execution authority.

#[cfg(test)]
pub(in crate::tenancy) mod authority_test;
pub(crate) mod auxiliary;
pub(in crate::tenancy) mod auxiliary_store;
pub(crate) mod capacity;
pub(crate) mod evidence;
pub(crate) mod journal;
pub(in crate::tenancy) mod ordered;
pub(crate) mod output;
pub(crate) mod owner;
pub(crate) mod provider_technical;
#[cfg(test)]
pub(in crate::tenancy) mod read;
pub(crate) mod store;
pub(in crate::tenancy) mod usage_evidence;

use bitrouter_ai::tenancy::{
    authority::{GrantScope, Permission},
    execution::Outcome,
    identity::TenantId,
    operation::ErrorCode,
};

use super::model::{Caller, Snapshot};

pub(in crate::tenancy) fn authorize_read(
    state: &Snapshot,
    caller: &Caller,
    tenant: &TenantId,
) -> Result<(), ErrorCode> {
    if matches!(caller, Caller::Installation(_)) {
        return Ok(());
    }
    let now = chrono::Utc::now();
    let credential = state.credential(caller, now)?;
    if &credential.tenant != tenant {
        return Err(ErrorCode::Forbidden);
    }
    if credential.audit_reader {
        // Audit authority is separately provisioned by the installation operator.
        // No lifecycle bypass is granted to an ordinary ReceiptRead permission.
        // Its only possible grant is the opt-in recovery fence.
        if credential.binding.is_none()
            && credential
                .permissions
                .iter()
                .all(|permission| *permission == Permission::ExecutionRecover)
            && matches!(&credential.scope,GrantScope::Tenant{operator_pools} if operator_pools.is_empty())
        {
            return Ok(());
        }
        return Err(ErrorCode::Forbidden);
    }
    state.authorize(
        caller,
        tenant,
        Permission::ReceiptRead,
        &GrantScope::Tenant {
            operator_pools: Vec::new(),
        },
        now,
    )
}

pub(crate) fn journal_error(error: journal::Error) -> ErrorCode {
    match error {
        journal::Error::Capacity => ErrorCode::CapacityExceeded,
        journal::Error::Binding => ErrorCode::Forbidden,
        journal::Error::Target => ErrorCode::CapabilityMismatch,
        journal::Error::Closed
        | journal::Error::Busy
        | journal::Error::Phase
        | journal::Error::Conflict
        | journal::Error::Poisoned => ErrorCode::AuthorityUnavailable,
    }
}

impl super::execution::TenantExecution {
    pub(crate) fn provider_technical_capture(
        &self,
    ) -> Option<std::sync::Arc<provider_technical::Capture>> {
        self.journal().ok().map(|journal| journal.technical.clone())
    }

    /// Evidence can forbid another attempt, never authorize one. The ordinary
    /// fallback policy and the current-authority send gate still both apply.
    pub(crate) fn receipt_blocks_fallback(&self) -> bool {
        match self
            .journal()
            .and_then(|journal| journal.fallback_evidence().map_err(journal_error))
        {
            Ok(None) => false,
            Ok(Some(attempt)) => {
                attempt.outcome != Outcome::Failed
                    || attempt.http_status.is_none_or(|status| {
                        if self.profiled() {
                            status < 300
                        } else {
                            // Once a named generation was accepted upstream, a
                            // body failure does not authorize another send.
                            matches!(status, 401 | 403)
                                || (self.named_output().is_some() && status < 300)
                        }
                    })
            }
            Err(_) => true,
        }
    }
}
