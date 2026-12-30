//! The tenant writer serializes first admission and fences on the same key.
use bitrouter_ai::{
    executions::Attempt,
    tenancy::{
        identity::{ExecutionId, InstanceId, RevisionId},
        operation::ErrorCode,
    },
};
use chrono::{DateTime, Utc};
use std::sync::Arc;
use tokio::{sync::oneshot, time::Instant};

use crate::tenancy::{
    MANAGEMENT_TIMEOUT, Service,
    actor::{self, Worker},
    error::Failure,
    receipts::store::lookup_terminal,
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
        input_protocol: bitrouter_ai::executions::Protocol,
        source_evidence: bool,
        fingerprint: Fingerprint,
        execution: ExecutionId,
        accept_before: Option<DateTime<Utc>>,
        instance: InstanceId,
        configuration: RevisionId,
        files: Option<Arc<crate::files::input::Manifest>>,
    },
    Fence,
    ObserveUncertainty {
        execution: ExecutionId,
        current_instance: InstanceId,
    },
    RecordPossibleAttempts {
        execution: ExecutionId,
        facts: Vec<Attempt>,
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
            Self::Admit { .. } | Self::RecordPossibleAttempts { .. } => Operation::Submit,
            Self::Fence => Operation::Fence,
            Self::ObserveUncertainty { .. } => Operation::Read,
        }
    }

    fn safety(&self) -> bool {
        matches!(self, Self::Fence | Self::ObserveUncertainty { .. })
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
    let safety = action.safety();
    let job = actor::Job::NamedClaim(Box::new(Job {
        owner,
        id,
        action,
        deadline,
        reply,
    }));
    if safety {
        service.enqueue(job, true)?;
    } else {
        service.execution_job_slot(deadline).await?.send(job);
    }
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
                match &job.action {
                    Action::RecordPossibleAttempts { facts, .. } => {
                        4096 + facts
                            .iter()
                            .map(|fact| fact.attempt_id.len() + fact.deployment.len() + 128)
                            .sum::<usize>()
                    }
                    Action::Admit {
                        files: Some(manifest),
                        ..
                    } => 2048 + serde_json::to_vec(manifest).map_err(|_| storage())?.len(),
                    _ => 2048,
                },
                job.action.safety(),
            )
            .map_err(Failure::from)?;
        let tx = control.begin_write(&self.db).await.map_err(|_| storage())?;
        let result = async {
            job.owner.check(&self.authority, job.action.operation())?;
            if matches!(
                &job.action,
                Action::Admit {
                    source_evidence: true,
                    ..
                }
            ) {
                job.owner.check_evidence(&self.authority)?;
            }
            let key = job.owner.key(&job.id);
            if let Action::RecordPossibleAttempts { execution, facts } = &job.action {
                let Some(Claim::Admitted {
                    execution: original,
                    possible_attempts,
                    input_protocol,
                    ..
                }) = store::get(&tx, &key).await.map_err(|_| storage())?
                else {
                    return Err(storage());
                };
                if original != *execution
                    || facts.is_empty()
                    || !possible_attempts.iter().zip(facts).all(|(old, new)| {
                        old.attempt_id == new.attempt_id && old.deployment == new.deployment
                    })
                {
                    return Err(storage());
                }
                if facts.len() <= possible_attempts.len() {
                    return Ok(Disposition::Observed);
                }
                if store::record_possible_attempts(&tx, &key, execution, facts, input_protocol)
                    .await
                    .map_err(|_| storage())?
                {
                    return Ok(Disposition::Observed);
                }
                return Err(storage());
            }
            if let Action::ObserveUncertainty {
                execution,
                current_instance,
            } = &job.action
            {
                let original = store::get(&tx, &key)
                    .await
                    .map_err(|_| storage())?
                    .ok_or_else(storage)?;
                let Claim::Admitted {
                    execution: original_id,
                    admitted_instance,
                    uncertainty_observed_at,
                    ..
                } = &original
                else {
                    return Err(storage());
                };
                if original_id != execution || admitted_instance == current_instance {
                    return Err(storage());
                }
                if uncertainty_observed_at.is_some()
                    || lookup_terminal(&tx, key.installation, key.tenant, execution)
                        .await
                        .map_err(|_| storage())?
                        .is_some()
                {
                    return Ok(Disposition::Existing(original));
                }
                if store::record_uncertainty(&tx, &key, execution, current_instance)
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
            if let Action::Admit { execution, .. } = &job.action
                && lookup_terminal(&tx, key.installation, key.tenant, execution)
                    .await
                    .map_err(|_| storage())?
                    .is_some()
            {
                return Err(ErrorCode::AuthorityUnavailable.into());
            }
            let now = Utc::now();
            if let Action::Admit {
                files: Some(manifest),
                accept_before,
                ..
            } = &job.action
            {
                if accept_before.is_some_and(|before| now >= before) {
                    return Ok(Disposition::Expired);
                }
                job.owner.check(&self.authority, Operation::FilesRead)?;
                super::super::files::admit_manifest(&tx, &job.owner, &job.id, manifest)
                    .await
                    .map_err(|error| {
                        Failure::from(match error.status {
                            http::StatusCode::NOT_FOUND => ErrorCode::NotFound,
                            http::StatusCode::FORBIDDEN => ErrorCode::Forbidden,
                            _ => ErrorCode::StorageUnavailable,
                        })
                    })?;
                job.owner.check(&self.authority, Operation::FilesRead)?;
            }
            let now = Utc::now();
            job.owner.check(&self.authority, job.action.operation())?;
            let claim = match &job.action {
                Action::Admit { accept_before, .. }
                    if accept_before.is_some_and(|before| now >= before) =>
                {
                    return Ok(Disposition::Expired);
                }
                Action::Admit {
                    fingerprint,
                    input_protocol,
                    execution,
                    instance,
                    configuration,
                    ..
                } => Claim::Admitted {
                    fingerprint: *fingerprint,
                    input_protocol: Some(*input_protocol),
                    execution: execution.clone(),
                    accepted_at: now,
                    first_output_at: None,
                    terminal_at: None,
                    admitted_instance: instance.clone(),
                    configuration_revision: configuration.clone(),
                    uncertainty_observed_at: None,
                    possible_attempts: Vec::new(),
                },
                Action::ObserveUncertainty { .. } | Action::RecordPossibleAttempts { .. } => {
                    return Err(storage());
                }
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
