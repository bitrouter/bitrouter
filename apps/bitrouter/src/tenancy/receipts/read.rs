//! Current tenant-wide read authority; no legacy caller inference or cached grant.
use crate::tenancy::{
    Service,
    actor::{self, Job},
    authority::live::{Authenticated, Lease},
    error::Failure,
    model::Caller,
};
use bitrouter_ai::tenancy::{
    identity::{CorrelationId, ExecutionId, InstallationId, TenantId},
    operation::ErrorCode,
};
use std::sync::Arc;

use super::authorize_read;

pub(in crate::tenancy) enum Request {
    One(ExecutionId),
    UsageEvidence(ExecutionId),
    ProviderTechnical(ExecutionId),
    Page {
        correlation: CorrelationId,
        after: Option<ExecutionId>,
        limit: u64,
    },
}
pub(in crate::tenancy) struct Read {
    pub caller: Caller,
    pub lease: Lease,
    pub installation: InstallationId,
    pub tenant: TenantId,
    pub request: Request,
    pub deadline: tokio::time::Instant,
    pub _permit: tokio::sync::OwnedSemaphorePermit,
    pub reply: tokio::sync::oneshot::Sender<Result<Vec<u8>, Failure>>,
}
impl Service {
    pub(in crate::tenancy) async fn read_receipt(
        &self,
        caller: Caller,
        tenant: TenantId,
        request: Request,
    ) -> Result<Vec<u8>, Failure> {
        let Authenticated { caller, lease, .. } = self
            .authority_read(actor::AuthoritySubject::Caller(caller.clone()))
            .await?;
        let installation = self
            .authority
            .read()
            .map_err(Failure::from)?
            .check(&lease, |view| {
                authorize_read(view.facts(), &caller, &tenant)?;
                Ok(view.facts().installation.clone())
            })
            .map_err(Failure::from)?;
        let permit = Arc::clone(&self.reads)
            .try_acquire_owned()
            .map_err(|_| Failure::from(ErrorCode::CapacityExceeded))?;
        let deadline = tokio::time::Instant::now() + crate::tenancy::MANAGEMENT_TIMEOUT;
        let (reply, wait) = tokio::sync::oneshot::channel();
        self.commands
            .try_send(Job::ReceiptRead(Read {
                caller: caller.clone(),
                lease: lease.clone(),
                installation,
                tenant: tenant.clone(),
                request,
                deadline,
                _permit: permit,
                reply,
            }))
            .map_err(|_| Failure::from(ErrorCode::CapacityExceeded))?;
        let body = tokio::time::timeout_at(deadline, wait)
            .await
            .map_err(|_| Failure::from(ErrorCode::AuthorityUnavailable))?
            .map_err(|_| Failure::from(ErrorCode::AuthorityUnavailable))??;
        self.authority
            .read()
            .map_err(Failure::from)?
            .check(&lease, |view| {
                authorize_read(view.facts(), &caller, &tenant)
            })
            .map_err(Failure::from)?;
        Ok(body)
    }
}

/// The receipt decode/serialization body shared by the live actor and archive owner.
pub(in crate::tenancy) async fn body(
    db: &impl sea_orm::ConnectionTrait,
    installation: &InstallationId,
    tenant: &TenantId,
    request: &Request,
    storage_failure: impl Fn() -> Failure,
) -> Result<Vec<u8>, Failure> {
    let encoded = match request {
        Request::One(id) | Request::UsageEvidence(id) | Request::ProviderTechnical(id) => {
            use super::store::format::Terminal;
            let terminal = super::store::lookup_terminal(db, installation, tenant, id)
                .await
                .map_err(|_| storage_failure())?
                .ok_or_else(|| Failure::from(ErrorCode::NotFound))?;
            if matches!(request, Request::ProviderTechnical(_)) {
                // Optional corruption refuses only this getter. Do not call the
                // original receipt storage-health failure callback for it.
                let facts = super::provider_technical::storage::read(db, &terminal)
                    .await
                    .map_err(|_| Failure::from(ErrorCode::AuthorityUnavailable))?;
                return serde_json::to_vec(&facts)
                    .map_err(|_| Failure::from(ErrorCode::AuthorityUnavailable));
            }
            if matches!(request, Request::One(_)) {
                return Ok(terminal.json().as_bytes().to_vec());
            }
            return Ok(match terminal {
                Terminal::Strict(candidate) => candidate.usage_evidence.json.as_bytes().to_vec(),
                Terminal::Ordered(candidate) => candidate.evidence.json.as_bytes().to_vec(),
            });
        }
        Request::Page {
            correlation,
            after,
            limit,
        } => {
            let page = super::store::page(
                db,
                installation,
                tenant,
                correlation,
                after.as_ref(),
                *limit,
            )
            .await
            .map_err(|_| storage_failure())?;
            serde_json::to_vec(&page)
        }
    };
    encoded.map_err(|_| Failure::from(ErrorCode::StorageUnavailable))
}
