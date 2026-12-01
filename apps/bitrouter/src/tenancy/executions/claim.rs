//! The tenant writer serializes first admission and fences on the same key.
use bitrouter_ai::tenancy::{identity::ExecutionId, operation::ErrorCode};
use chrono::{DateTime, Utc};
use std::sync::Arc;
use tokio::{sync::oneshot, time::Instant};

use crate::tenancy::{
    MANAGEMENT_TIMEOUT, Service,
    actor::{self, Worker},
    error::Failure,
    transaction::Control,
};

use super::{
    authority::{Operation, Owner},
    identity::Fingerprint,
    store::{self, Claim},
};

pub(in crate::tenancy) struct Job {
    owner: Arc<Owner>,
    id: String,
    action: Action,
    pub(in crate::tenancy) deadline: Instant,
    pub(in crate::tenancy) reply: oneshot::Sender<Result<Disposition, Failure>>,
}

pub(super) enum Action {
    Admit {
        fingerprint: Fingerprint,
        execution: ExecutionId,
        accept_before: Option<DateTime<Utc>>,
    },
    Fence,
    ObserveOutput {
        execution: ExecutionId,
        at: DateTime<Utc>,
    },
}

pub(in crate::tenancy) enum Disposition {
    Inserted(Claim),
    Existing(Claim),
    Expired,
    Observed,
}

impl Action {
    fn operation(&self) -> Operation {
        match self {
            Self::Admit { .. } => Operation::Submit,
            Self::Fence => Operation::Fence,
            Self::ObserveOutput { .. } => Operation::Read,
        }
    }
}

pub(super) async fn execute(
    service: &Service,
    owner: Arc<Owner>,
    id: String,
    action: Action,
) -> Result<Disposition, Failure> {
    let (reply, waiter) = oneshot::channel();
    let deadline = Instant::now() + MANAGEMENT_TIMEOUT;
    let safety = matches!(action, Action::Fence | Action::ObserveOutput { .. });
    service.enqueue(
        actor::Job::NamedClaim(Box::new(Job {
            owner,
            id,
            action,
            deadline,
            reply,
        })),
        safety,
    )?;
    tokio::time::timeout_at(deadline, waiter)
        .await
        .map_err(|_| Failure::from(ErrorCode::AuthorityUnavailable))?
        .map_err(|_| Failure::from(ErrorCode::AuthorityUnavailable))?
}

impl Worker {
    pub(in crate::tenancy) async fn execute_named_claim(
        &self,
        job: &Job,
        control: &Control,
    ) -> Result<Disposition, Failure> {
        let storage = || Failure::from(ErrorCode::StorageUnavailable);
        self.current()?;
        job.owner.check(&self.authority, job.action.operation())?;
        control
            .reserve_write(
                2048,
                matches!(job.action, Action::Fence | Action::ObserveOutput { .. }),
            )
            .map_err(Failure::from)?;
        let tx = control.begin_write(&self.db).await.map_err(|_| storage())?;
        let result = async {
            job.owner.check(&self.authority, job.action.operation())?;
            let key = job.owner.key(&job.id);
            if let Action::ObserveOutput { execution, at } = &job.action {
                if store::observe_output(&tx, &key, execution, *at)
                    .await
                    .map_err(|_| storage())?
                {
                    return Ok(Disposition::Observed);
                }
                return Err(storage());
            }
            if let Some(original) = store::get(&tx, &key).await.map_err(|_| storage())? {
                return Ok(Disposition::Existing(original));
            }
            if control.check_read().is_err() || Instant::now() >= job.deadline {
                return Err(ErrorCode::AuthorityUnavailable.into());
            }
            let now = Utc::now();
            let claim = match &job.action {
                Action::Admit { accept_before, .. }
                    if accept_before.is_some_and(|before| now >= before) =>
                {
                    return Ok(Disposition::Expired);
                }
                Action::Admit {
                    fingerprint,
                    execution,
                    ..
                } => Claim::Admitted {
                    fingerprint: *fingerprint,
                    execution: execution.clone(),
                    accepted_at: now,
                    first_output_at: None,
                },
                Action::ObserveOutput { .. } => return Err(storage()),
                Action::Fence => Claim::Fenced { fenced_at: now },
            };
            if store::insert(&tx, &key, &claim)
                .await
                .map_err(|_| storage())?
            {
                Ok(Disposition::Inserted(claim))
            } else {
                store::get(&tx, &key)
                    .await
                    .map_err(|_| storage())?
                    .map(Disposition::Existing)
                    .ok_or_else(storage)
            }
        }
        .await;
        match result {
            Ok(result @ (Disposition::Inserted(_) | Disposition::Observed)) => {
                control
                    .commit(tx)
                    .await
                    .map_err(|_| self.unavailable(ErrorCode::StorageUnavailable))?;
                Ok(result)
            }
            result => {
                control
                    .rollback(tx)
                    .await
                    .map_err(|_| self.unavailable(ErrorCode::StorageUnavailable))?;
                result
            }
        }
    }
}
