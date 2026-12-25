//! One immutable terminal obligation. Waiters never own its durable transaction.
use super::{
    journal::Journal,
    store::{Candidate, Disposition, format::Terminal},
};
use crate::tenancy::{actor::Job, admission::Lease, transaction::Proof};
use bitrouter_ai::tenancy::{
    execution::{ExecutionReceipt, Outcome, ReceiptState},
    identity::{CorrelationId, ExecutionId, InstallationId, PrincipalId, RevisionId, TenantId},
    operation::ErrorCode,
};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

pub(in crate::tenancy) struct Identity {
    pub installation: InstallationId,
    pub tenant: TenantId,
    pub principal: PrincipalId,
    pub execution: ExecutionId,
    pub correlation: CorrelationId,
    pub revision: RevisionId,
    pub named: bool,
    pub ordered: Option<(bitrouter_ai::tenancy::ordered::AcceptedSelection, u8)>,
}

#[derive(Default)]
pub(in crate::tenancy) struct NamedLifecycle {
    pub conversion: std::sync::OnceLock<
        Arc<Mutex<crate::tenancy::executions::output::presentation::Conversion>>,
    >,
    pub first_output_at: std::sync::OnceLock<chrono::DateTime<chrono::Utc>>,
    pub terminal_at: std::sync::OnceLock<chrono::DateTime<chrono::Utc>>,
    /// Valid native output observed from the upstream, recorded with the terminal.
    pub output: Mutex<NamedOutput>,
    pub retained: crate::tenancy::executions::retained::Capture,
    /// The first classified cause of a failure, before its terminal is prepared.
    pub cause: std::sync::OnceLock<NamedCause>,
}

#[derive(Default)]
pub(in crate::tenancy) struct NamedOutput {
    pub events: u64,
    pub bytes: u64,
    pub last_at: Option<chrono::DateTime<chrono::Utc>>,
}

pub(in crate::tenancy) struct NamedCause {
    pub class: bitrouter_ai::executions::FailureClass,
    pub observed_at: chrono::DateTime<chrono::Utc>,
    pub progress_floor_secs: Option<u64>,
}

impl NamedLifecycle {
    pub(in crate::tenancy) fn observe_output(&self, bytes: usize) {
        let now = chrono::Utc::now();
        self.first_output_at.get_or_init(|| now);
        if let Ok(mut output) = self.output.lock() {
            output.events = output.events.saturating_add(1);
            output.bytes = output
                .bytes
                .saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
            output.last_at = Some(now);
        }
    }

    /// Persisted with the terminal receipt in the same transaction and
    /// projected onto the execution receipt. Attribution prefers the attempt's
    /// observed HTTP status over the gateway error, which can merge route
    /// failures. Core refusal, caller cancellation, request rejection, native
    /// error events, transport breaks and stalls are recorded as observed.
    /// Upstream causes name their attempt; without one, Core has no upstream
    /// evidence and reports a platform fault.
    fn evidence(
        &self,
        outcome: Outcome,
        last_attempt: Option<(String, Option<u16>)>,
        terminal_at: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<super::store::NamedEvidence> {
        use bitrouter_ai::executions::{FailureClass as Class, FailureObservation, OutputProgress};
        let output = self
            .output
            .lock()
            .map_err(|_| anyhow::anyhow!("named output unavailable"))?;
        let output = OutputProgress {
            events: output.events,
            bytes: output.bytes,
            last_output_at: output.last_at.map(|at| at.to_rfc3339()),
        };
        self.retained
            .seal(outcome == Outcome::Completed, output.events, output.bytes);
        let failure = matches!(outcome, Outcome::Failed | Outcome::Cancelled).then(|| {
            let cause = self.cause.get();
            let status = last_attempt.as_ref().and_then(|(_, status)| *status);
            let class = match (cause.map(|cause| cause.class), status) {
                (
                    Some(
                        recorded @ (Class::UpstreamStall
                        | Class::PlatformFault
                        | Class::RequestRejected),
                    ),
                    _,
                ) => recorded,
                // A provider terminal validated after a caller cancel wins: a
                // failed one keeps its own class.
                (Some(Class::CallerCancelled), _) if outcome == Outcome::Cancelled => {
                    Class::CallerCancelled
                }
                (_, Some(400 | 413 | 422)) => Class::RequestRejected,
                (_, Some(300..)) => Class::UpstreamError,
                // The provider ended the attempt with an error terminal.
                (Some(Class::CallerCancelled), Some(_)) => Class::UpstreamError,
                (recorded, _) => recorded
                    .filter(|class| *class != Class::CallerCancelled)
                    .unwrap_or(Class::PlatformFault),
            };
            let upstream = !matches!(
                class,
                Class::PlatformFault | Class::CallerCancelled | Class::RequestRejected
            );
            let attempt_id = last_attempt
                .map(|(attempt, _)| attempt)
                .filter(|_| upstream || (class == Class::RequestRejected && status.is_some()));
            let class = if upstream && attempt_id.is_none() {
                Class::PlatformFault
            } else {
                class
            };
            FailureObservation {
                class,
                upstream_status: status.filter(|_| attempt_id.is_some()),
                attempt_id,
                progress_floor_secs: cause
                    .and_then(|cause| cause.progress_floor_secs)
                    .filter(|_| class == Class::UpstreamStall),
                observed_at: cause
                    .map_or(terminal_at, |cause| cause.observed_at)
                    .to_rfc3339(),
            }
        });
        let caller_requested = failure
            .as_ref()
            .is_some_and(|failure| failure.class == Class::CallerCancelled);
        let conversion = self
            .conversion
            .get()
            .map(|c| {
                let mut c = c
                    .lock()
                    .map_err(|_| anyhow::anyhow!("execution presentation unavailable"))?;
                anyhow::Ok(c.snapshot(outcome))
            })
            .transpose()?;
        Ok(super::store::NamedEvidence {
            conversion,
            output,
            failure,
            caller_requested,
        })
    }
}

enum Phase {
    Open,
    Queued(Outcome),
    Prepared(Arc<Terminal>),
    Durable(Arc<Terminal>),
    Failed {
        code: ErrorCode,
        candidate: Option<Arc<Terminal>>,
        retryable: bool,
    },
}

pub(crate) struct Owner {
    pub(in crate::tenancy) identity: Identity,
    pub(in crate::tenancy) named_lifecycle: Option<NamedLifecycle>,
    /// Whether a later execution may replay this one's encrypted reasoning.
    records_reasoning: std::sync::atomic::AtomicBool,
    /// Reasoning items completed attempts produced, recorded with the terminal.
    pub(in crate::tenancy) reasoning:
        std::sync::OnceLock<Vec<crate::tenancy::executions::provenance::Produced>>,
    pub(in crate::tenancy) intent: std::sync::OnceLock<Arc<super::ordered::intent::Intent>>,
    pub(in crate::tenancy) intent_ready: std::sync::atomic::AtomicBool,
    pub(in crate::tenancy) observation: crate::telemetry::receipt_latency::Timing,
    // Retain the exact encrypted replacement independently of adapter/future
    // lifetime, including a confirmed rollback whose bounded reconciliation
    // also fails. No token bytes or second lifecycle registry escape this owner.
    oauth_replacement: std::sync::OnceLock<Arc<crate::tenancy::oauth::storage::Row>>,
    oauth_acknowledged: std::sync::atomic::AtomicBool,
    pub(in crate::tenancy) auxiliary: Arc<super::auxiliary::Journal>,
    pub(in crate::tenancy) journal: Arc<Journal>,
    sender: tokio::sync::mpsc::Sender<Job>,
    phase: Mutex<Phase>,
    proposal: std::sync::OnceLock<Outcome>,
    changed: Notify,
    cancel_actions: Mutex<Vec<Box<dyn FnOnce() + Send>>>,
    admission: Arc<crate::tenancy::admission::Admission>,
    lease: Mutex<Option<Arc<Lease>>>,
    pub(in crate::tenancy) origin: Arc<Proof>,
    pub(crate) deadline: crate::tenancy::execution::deadline::Deadline,
    pub(in crate::tenancy) attachment_deadline: tokio::time::Instant,
    pub(in crate::tenancy) output_idle: std::time::Duration,
    cleanup: Mutex<Option<tokio::time::Instant>>,
    cancellation_cleanup: Mutex<Option<tokio::time::Instant>>,
    pub(crate) cancelled: tokio_util::sync::CancellationToken,
}

impl Owner {
    pub(in crate::tenancy) fn new(
        identity: Identity,
        journal: Arc<Journal>,
        sender: tokio::sync::mpsc::Sender<Job>,
        lease: Arc<Lease>,
        admission: Arc<crate::tenancy::admission::Admission>,
        origin: Arc<Proof>,
        observed_deadline: (
            crate::tenancy::execution::deadline::Deadline,
            tokio_util::sync::CancellationToken,
            &crate::config::tenancy::TenancyConfig,
            crate::telemetry::receipt_latency::Timing,
        ),
    ) -> Arc<Self> {
        let (deadline, cancelled, settings, observation) = observed_deadline;
        Arc::new(Self {
            named_lifecycle: identity.named.then(NamedLifecycle::default),
            records_reasoning: std::sync::atomic::AtomicBool::new(identity.named),
            reasoning: std::sync::OnceLock::new(),
            identity,
            intent: std::sync::OnceLock::new(),
            intent_ready: std::sync::atomic::AtomicBool::new(false),
            observation,
            oauth_replacement: std::sync::OnceLock::new(),
            oauth_acknowledged: std::sync::atomic::AtomicBool::new(false),
            auxiliary: super::auxiliary::Journal::new(),
            journal,
            sender,
            phase: Mutex::new(Phase::Open),
            proposal: std::sync::OnceLock::new(),
            changed: Notify::new(),
            cancel_actions: Mutex::new(Vec::new()),
            lease: Mutex::new(Some(lease)),
            admission,
            origin,
            deadline,
            attachment_deadline: deadline.min(
                tokio::time::Instant::now()
                    + std::time::Duration::from_secs(settings.submission_timeout_secs),
            ),
            output_idle: std::time::Duration::from_secs(settings.stream_idle_timeout_secs),
            cleanup: Mutex::new(None),
            cancellation_cleanup: Mutex::new(None),
            cancelled,
        })
    }
    pub(in crate::tenancy) fn retain_oauth_replacement(
        &self,
        row: Arc<crate::tenancy::oauth::storage::Row>,
    ) -> Result<(), ErrorCode> {
        self.oauth_replacement
            .set(row)
            .map_err(|_| ErrorCode::Forbidden)
    }
    pub(in crate::tenancy) fn acknowledge_oauth_replacement(
        &self,
        row: &crate::tenancy::oauth::storage::Row,
    ) -> Result<(), ErrorCode> {
        if !self
            .oauth_replacement
            .get()
            .is_some_and(|retained| retained.same(row))
        {
            return Err(ErrorCode::Forbidden);
        }
        self.oauth_acknowledged
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }
    pub(crate) fn on_cancel(
        &self,
        action: Box<dyn FnOnce() + Send>,
    ) -> crate::gateway::error::Result<()> {
        let mut actions = self
            .cancel_actions
            .lock()
            .map_err(|_| crate::gateway::error::BitrouterError::UpstreamUnavailable)?;
        if self.cancelled.is_cancelled() {
            drop(actions);
            action();
            return Err(crate::gateway::error::BitrouterError::UpstreamUnavailable);
        }
        if actions.len() >= 6 {
            return Err(crate::gateway::error::BitrouterError::internal(
                "execution output slot limit",
            ));
        }
        actions.push(action);
        Ok(())
    }
    pub(in crate::tenancy) fn cleanup_deadline(&self) -> tokio::time::Instant {
        self.cleanup.lock().map_or_else(
            |_| tokio::time::Instant::now(),
            |value| value.unwrap_or_else(|| self.cleanup_bound()),
        )
    }
    fn cleanup_bound(&self) -> tokio::time::Instant {
        let grace = std::time::Duration::from_secs(30);
        let bound = tokio::time::Instant::now() + grace;
        self.deadline
            .instant()
            .and_then(|deadline| deadline.checked_add(grace))
            .map_or(bound, |deadline| deadline.min(bound))
    }
    fn start_cleanup(&self) {
        if let Ok(mut deadline) = self.cleanup.lock() {
            deadline.get_or_insert_with(|| self.cleanup_bound());
        }
        self.changed.notify_waiters();
    }
    /// Output may remain unread after durable settlement. Its cancellation gets
    /// one independent join budget; it never renews the receipt transaction or
    /// any callback's already captured settlement deadline.
    pub(in crate::tenancy) fn cancellation_deadline(&self) -> tokio::time::Instant {
        self.cancellation_cleanup.lock().map_or_else(
            |_| tokio::time::Instant::now(),
            |deadline| deadline.unwrap_or_else(|| self.cleanup_bound()),
        )
    }
    pub(crate) fn cancel(&self) {
        if let Ok(mut deadline) = self.cancellation_cleanup.lock() {
            deadline.get_or_insert_with(|| self.cleanup_bound());
        }
        self.start_cleanup();
        let actions = {
            let mut actions = self
                .cancel_actions
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            self.cancelled.cancel();
            std::mem::take(&mut *actions)
        };
        for action in actions {
            action();
        }
    }
    /// Stop a caller-addressed execution at its caller's request. Only work
    /// whose receipt is still open and that has observed no validated provider
    /// terminal can be cancelled; the caller-cancel cause must also be the first
    /// recorded cause. Returns whether this execution now settles as a caller
    /// cancel. Repeating the request is harmless.
    pub(in crate::tenancy) fn request_caller_cancel(&self) -> bool {
        let Some(lifecycle) = &self.named_lifecycle else {
            return false;
        };
        {
            let Ok(phase) = self.phase.lock() else {
                return false;
            };
            if !matches!(*phase, Phase::Open) || self.journal.terminal_observed().unwrap_or(true) {
                return false;
            }
            // The cause decides first. The journal flag is set only once the
            // caller cancel owns the cause, so it never outlives a stall, an
            // upstream error or a Core-side cancel recorded first.
            let cause = lifecycle.cause.get_or_init(|| NamedCause {
                class: bitrouter_ai::executions::FailureClass::CallerCancelled,
                observed_at: chrono::Utc::now(),
                progress_floor_secs: None,
            });
            if cause.class != bitrouter_ai::executions::FailureClass::CallerCancelled
                || !matches!(self.journal.cancel_for_caller(), Ok(true))
            {
                return false;
            }
        }
        self.cancel();
        true
    }
    fn caller_cancelled(&self) -> bool {
        self.named_lifecycle
            .as_ref()
            .and_then(|lifecycle| lifecycle.cause.get())
            .is_some_and(|cause| {
                cause.class == bitrouter_ai::executions::FailureClass::CallerCancelled
            })
    }
    pub(crate) fn id(&self) -> &ExecutionId {
        &self.identity.execution
    }
    pub(in crate::tenancy) fn installation(&self) -> &InstallationId {
        &self.identity.installation
    }

    pub(crate) fn fail(&self, code: ErrorCode) {
        self.admission.stop_receipt_admission();
        if let Ok(mut state) = self.phase.lock()
            && !matches!(*state, Phase::Durable(_))
        {
            let candidate = match &*state {
                Phase::Prepared(value)
                | Phase::Failed {
                    candidate: Some(value),
                    ..
                } => Some(value.clone()),
                _ => None,
            };
            *state = Phase::Failed {
                code,
                candidate,
                retryable: false,
            };
        }
        self.changed.notify_waiters();
    }
    pub(in crate::tenancy) fn storage_failed(&self, retryable: bool) {
        if retryable {
            self.admission.stop_receipt_admission();
        } else {
            self.admission.fence_receipts();
        }
        if let Ok(mut state) = self.phase.lock()
            && !matches!(*state, Phase::Durable(_))
        {
            // A timeout or failed producer already denied further preparation.
            // A later NoTransaction result cannot manufacture retry authority.
            let retryable = retryable
                && !matches!(
                    *state,
                    Phase::Failed {
                        retryable: false,
                        ..
                    }
                );
            let candidate = match &*state {
                Phase::Prepared(value)
                | Phase::Failed {
                    candidate: Some(value),
                    ..
                } => Some(value.clone()),
                _ => None,
            };
            *state = Phase::Failed {
                code: ErrorCode::StorageUnavailable,
                candidate,
                retryable,
            };
        }
        self.changed.notify_waiters();
    }
    /// Explicit cleanup retries immutable bytes only after confirmed rollback.
    pub(in crate::tenancy) fn reconcile(self: &Arc<Self>) -> Result<(), ErrorCode> {
        let queue = {
            let mut phase = self
                .phase
                .lock()
                .map_err(|_| ErrorCode::StorageUnavailable)?;
            match &*phase {
                Phase::Failed {
                    candidate,
                    retryable: true,
                    ..
                } => {
                    *phase = match candidate {
                        Some(candidate) => Phase::Prepared(candidate.clone()),
                        None => Phase::Queued(
                            *self.proposal.get().ok_or(ErrorCode::StorageUnavailable)?,
                        ),
                    };
                    *self
                        .cleanup
                        .lock()
                        .map_err(|_| ErrorCode::StorageUnavailable)? =
                        Some(tokio::time::Instant::now() + std::time::Duration::from_secs(30));
                    true
                }
                _ => false,
            }
        };
        if queue {
            self.observation
                .event(crate::telemetry::receipt_latency::Event::Retry);
        }
        if queue && self.sender.try_send(Job::Receipt(self.clone())).is_err() {
            self.observation
                .event(crate::telemetry::receipt_latency::Event::QueueFailure);
            self.fail(ErrorCode::StorageUnavailable);
            return Err(ErrorCode::StorageUnavailable);
        }
        Ok(())
    }
    pub(crate) fn http_failure(&self) -> Option<crate::tenancy::error::Failure> {
        let mut failure = crate::tenancy::error::Failure::new(self.failure()?, None);
        failure.0.execution_id = Some(self.identity.execution.clone());
        failure.0.dispatch_state = self
            .journal
            .dispatch()
            .unwrap_or(bitrouter_ai::tenancy::operation::DispatchState::Unknown);
        Some(failure)
    }
    pub(crate) fn failure(&self) -> Option<ErrorCode> {
        match self.phase.lock() {
            Ok(state) => match *state {
                Phase::Failed { code, .. } => Some(code),
                _ => None,
            },
            Err(_) => Some(ErrorCode::StorageUnavailable),
        }
    }
    pub(in crate::tenancy) fn release_active(&self) -> Result<(), ErrorCode> {
        if !self.durable() {
            return Err(ErrorCode::StorageUnavailable);
        }
        let lease = self
            .lease
            .lock()
            .map_err(|_| ErrorCode::StorageUnavailable)?
            .take();
        drop(lease);
        Ok(())
    }
    pub(crate) fn durable(&self) -> bool {
        self.phase
            .lock()
            .is_ok_and(|state| matches!(*state, Phase::Durable(_)))
    }

    pub(in crate::tenancy) fn committed_terminal(&self) -> Option<Arc<Terminal>> {
        match &*self.phase.lock().ok()? {
            Phase::Durable(terminal) => Some(terminal.clone()),
            _ => None,
        }
    }

    pub(in crate::tenancy) fn effective_outcome(&self, outcome: Outcome) -> Outcome {
        // A provider terminal validated after a caller cancel was accepted wins:
        // the caller may already hold that complete output.
        let terminal_won =
            self.caller_cancelled() && self.journal.terminal_observed().unwrap_or(false);
        if !terminal_won
            && ((outcome == Outcome::Completed && self.cancelled.is_cancelled())
                || (outcome != Outcome::Unknown && self.caller_cancelled()))
        {
            Outcome::Cancelled
        } else {
            outcome
        }
    }

    /// The first terminal proposal owns classification. Later disconnects join it
    /// and cannot rewrite provider facts after commit has begun.
    fn begin(self: &Arc<Self>, outcome: Outcome, join: bool) -> Result<(), ErrorCode> {
        let outcome = self.effective_outcome(outcome);
        let queue = {
            let mut state = self
                .phase
                .lock()
                .map_err(|_| ErrorCode::StorageUnavailable)?;
            match *state {
                Phase::Open => {
                    self.proposal
                        .set(outcome)
                        .map_err(|_| ErrorCode::StorageUnavailable)?;
                    *state = Phase::Queued(outcome);
                    self.observation.ready();
                    true
                }
                Phase::Failed { code, .. } => return Err(code),
                _ => {
                    if !join && self.proposal.get() != Some(&outcome) {
                        self.admission.stop_receipt_admission();
                        return Err(ErrorCode::StorageUnavailable);
                    }
                    false
                }
            }
        };
        if queue {
            self.observation.queued();
        }
        if queue && self.sender.try_send(Job::Receipt(self.clone())).is_err() {
            self.observation
                .event(crate::telemetry::receipt_latency::Event::QueueFailure);
            self.fail(ErrorCode::StorageUnavailable);
            return Err(ErrorCode::StorageUnavailable);
        }
        Ok(())
    }
    pub(crate) async fn finish(self: &Arc<Self>, outcome: Outcome) -> Result<(), ErrorCode> {
        if self.deadline.expired() {
            self.cancel();
        }
        self.start_cleanup();
        self.wait_ordered_intent().await?;
        self.close_auxiliary().await?;
        self.begin(outcome, false)?;
        self.wait_bounded(true).await
    }
    /// Join durable settlement without turning a refused success ACK into a
    /// storage failure. This cannot acknowledge delivery: callers retain their
    /// error/cancellation, and uncertain storage still fails in every mode.
    pub(crate) async fn finish_or_join(
        self: &Arc<Self>,
        fallback: Outcome,
    ) -> Result<(), ErrorCode> {
        // A committed receipt has already joined its auxiliary producers. A
        // later output disconnect joins that immutable fact without reopening
        // settlement or applying its now-expired transaction budget.
        if self.durable() {
            return self.wait(false).await;
        }
        self.start_cleanup();
        self.wait_ordered_intent().await?;
        self.close_auxiliary().await?;
        self.begin(fallback, true)?;
        self.wait_bounded(false).await
    }

    /// Intent completion and receipt completion share an actor with separate
    /// queues. Join intent custody here, outside that actor, so cancellation
    /// cannot enqueue a higher-priority terminal before its identity is durable.
    async fn wait_ordered_intent(&self) -> Result<(), ErrorCode> {
        if self.identity.ordered.is_none() {
            return Ok(());
        }
        let settled = async {
            loop {
                let notified = self.changed.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if let Some(code) = self.failure() {
                    return Err(code);
                }
                if self.intent_ready.load(std::sync::atomic::Ordering::Acquire) {
                    return Ok(());
                }
                notified.await;
            }
        };
        match tokio::time::timeout_at(self.cleanup_deadline(), settled).await {
            Ok(result) => result,
            Err(_) => {
                self.fail(ErrorCode::StorageUnavailable);
                Err(ErrorCode::StorageUnavailable)
            }
        }
    }

    pub(in crate::tenancy) fn intent_committed(&self) {
        self.intent_ready
            .store(true, std::sync::atomic::Ordering::Release);
        self.changed.notify_waiters();
    }

    #[cfg(test)]
    pub(in crate::tenancy) fn cleanup_started_for_test(&self) -> bool {
        self.cleanup.lock().is_ok_and(|deadline| deadline.is_some())
    }

    async fn close_auxiliary(&self) -> Result<(), ErrorCode> {
        let close = async {
            tokio::select! {
                result = self.auxiliary.close() => result,
                code = self.wait_failure() => Err(code),
            }
        };
        let deadline = self
            .cleanup_deadline()
            .min(tokio::time::Instant::now() + std::time::Duration::from_secs(30));
        match tokio::time::timeout_at(deadline, close).await {
            Ok(result) => result,
            Err(_) => {
                self.fail(ErrorCode::StorageUnavailable);
                Err(ErrorCode::StorageUnavailable)
            }
        }
    }
    pub(in crate::tenancy) async fn wait_failure(&self) -> ErrorCode {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if let Some(code) = self.failure() {
                return code;
            }
            notified.await;
        }
    }
    async fn wait_bounded(&self, delivery: bool) -> Result<(), ErrorCode> {
        match tokio::time::timeout_at(
            self.cleanup_deadline()
                .min(tokio::time::Instant::now() + std::time::Duration::from_secs(30)),
            self.wait(delivery),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => {
                self.observation
                    .event(crate::telemetry::receipt_latency::Event::CallerWaitFailure);
                self.fail(ErrorCode::StorageUnavailable);
                Err(ErrorCode::StorageUnavailable)
            }
        }
    }
    /// Resolve once the terminal receipt is durable or has failed.
    pub(in crate::tenancy) async fn settled(&self) -> Result<(), ErrorCode> {
        self.wait(false).await
    }
    async fn wait(&self, delivery: bool) -> Result<(), ErrorCode> {
        loop {
            let notified = self.changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let state = self
                    .phase
                    .lock()
                    .map_err(|_| ErrorCode::StorageUnavailable)?;
                match &*state {
                    Phase::Durable(candidate) => {
                        if delivery && (self.cancelled.is_cancelled() || self.deadline.expired()) {
                            return Err(ErrorCode::CapacityExceeded);
                        }
                        if delivery
                            && candidate.auxiliary_unclean()
                            && self.proposal.get() == Some(&Outcome::Completed)
                        {
                            return Err(ErrorCode::StorageUnavailable);
                        }
                        return Ok(());
                    }
                    Phase::Failed { code, .. } => return Err(*code),
                    _ => {}
                }
            }
            notified.await;
        }
    }
    pub(in crate::tenancy) async fn prepare(&self) -> anyhow::Result<Arc<Terminal>> {
        let proposed = {
            let state = self
                .phase
                .lock()
                .map_err(|_| anyhow::anyhow!("receipt owner unavailable"))?;
            match &*state {
                Phase::Queued(outcome) => *outcome,
                Phase::Prepared(candidate) | Phase::Durable(candidate) => {
                    return Ok(candidate.clone());
                }
                _ => anyhow::bail!("receipt owner not queued"),
            }
        };
        anyhow::ensure!(
            self.oauth_replacement.get().is_none()
                || self
                    .oauth_acknowledged
                    .load(std::sync::atomic::Ordering::Acquire),
            "OAuth replacement remains in owner custody without commit acknowledgement"
        );
        let auxiliary = self
            .auxiliary
            .snapshot()
            .map_err(|_| anyhow::anyhow!("auxiliary producers remain live"))?;
        let auxiliary_unclean = auxiliary.unclean();
        let mut frozen = self.journal.settled().await?;
        let reasoning = std::mem::take(&mut frozen.reasoning);
        self.journal.technical.freeze();
        anyhow::ensure!(
            frozen.belongs_to_identity(&self.identity.installation, &self.identity.execution),
            "receipt owner mismatch"
        );
        let unknown = frozen
            .attempts
            .iter()
            .any(|attempt| attempt.outcome == Outcome::Unknown);
        let outcome = if proposed == Outcome::Completed && auxiliary_unclean {
            Outcome::Failed
        } else if proposed == Outcome::Completed
            && !frozen
                .attempts
                .iter()
                .any(|attempt| attempt.outcome == Outcome::Completed)
        {
            if unknown {
                Outcome::Unknown
            } else {
                Outcome::Failed
            }
        } else {
            proposed
        };
        let state = if unknown || outcome == Outcome::Unknown {
            ReceiptState::Unknown
        } else if auxiliary_unclean {
            ReceiptState::Incomplete
        } else if frozen.usage.complete {
            ReceiptState::Committed
        } else {
            ReceiptState::Incomplete
        };
        let terminal_at = chrono::Utc::now();
        let recorded_at = terminal_at
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
            .try_into()?;
        let receipt_outcome = if unknown && self.identity.ordered.is_some() {
            Outcome::Unknown
        } else {
            outcome
        };
        let named = self
            .named_lifecycle
            .as_ref()
            .map(|lifecycle| {
                lifecycle.evidence(
                    receipt_outcome,
                    frozen.attempts.last().map(|attempt| {
                        (
                            attempt.attempt_id.to_string(),
                            frozen.http_statuses.last().copied().flatten(),
                        )
                    }),
                    terminal_at,
                )
            })
            .transpose()?;
        let terminal = if let Some((selection, attempt_limit)) = &self.identity.ordered {
            anyhow::ensure!(auxiliary.is_empty(), "ordered receipt auxiliary work");
            anyhow::ensure!(
                self.intent_ready.load(std::sync::atomic::Ordering::Acquire),
                "ordered intent not committed"
            );
            anyhow::ensure!(
                frozen.attempts.len() == frozen.candidate_ordinals.len()
                    && frozen.attempts.len() == frozen.http_statuses.len(),
                "ordered attempt facts count"
            );
            let attempts =
                frozen
                    .attempts
                    .into_iter()
                    .zip(frozen.candidate_ordinals)
                    .zip(&frozen.http_statuses)
                    .map(|((attempt, ordinal), status)| {
                        Ok(bitrouter_ai::tenancy::execution::Attempt {
                            attempt_id: attempt.attempt_id,
                            candidate_index: Some(ordinal.ok_or_else(|| {
                                anyhow::anyhow!("ordered attempt missing ordinal")
                            })?),
                            target: attempt.target,
                            outcome: attempt.outcome,
                            observed_http_status: *status,
                            usage: attempt.usage,
                            native_usage: attempt.native_usage,
                        })
                    })
                    .collect::<anyhow::Result<Vec<_>>>()?;
            let receipt = bitrouter_ai::tenancy::execution::ExecutionReceipt {
                installation_id: self.identity.installation.clone(),
                tenant_id: self.identity.tenant.clone(),
                principal_id: self.identity.principal.clone(),
                execution_id: self.identity.execution.clone(),
                correlation_id: self.identity.correlation.clone(),
                execution_revision: self.identity.revision.clone(),
                dispatch: bitrouter_ai::tenancy::execution::Dispatch::Ordered {
                    accepted_selection: selection.clone(),
                    attempt_limit: *attempt_limit,
                },
                state,
                outcome: if unknown { Outcome::Unknown } else { outcome },
                attempts,
                usage: frozen.usage,
                recorded_at,
            };
            let document = frozen.usage_evidence.document(&receipt);
            Terminal::Ordered(Arc::new(super::ordered::CandidateV2::new(
                receipt,
                Disposition {
                    dispatch: frozen.dispatch,
                    statuses: frozen.http_statuses,
                    finishes: frozen.finishes,
                    auxiliary_digest: None,
                    named,
                },
                document,
            )?))
        } else {
            let receipt = ExecutionReceipt {
                dispatch: bitrouter_ai::tenancy::execution::Dispatch::Strict,
                installation_id: self.identity.installation.clone(),
                tenant_id: self.identity.tenant.clone(),
                principal_id: self.identity.principal.clone(),
                execution_id: self.identity.execution.clone(),
                correlation_id: self.identity.correlation.clone(),
                execution_revision: self.identity.revision.clone(),
                state,
                outcome,
                attempts: frozen.attempts,
                usage: frozen.usage,
                recorded_at,
            };
            Terminal::Strict(Arc::new(
                Candidate::captured(
                    receipt,
                    Disposition {
                        dispatch: frozen.dispatch,
                        statuses: frozen.http_statuses,
                        finishes: frozen.finishes,
                        auxiliary_digest: None,
                        named,
                    },
                    frozen.usage_evidence,
                )?
                .with_auxiliary(auxiliary)?,
            ))
        };
        let candidate = Arc::new(terminal);
        let mut phase = self
            .phase
            .lock()
            .map_err(|_| anyhow::anyhow!("receipt owner unavailable"))?;
        anyhow::ensure!(
            matches!(*phase, Phase::Queued(_)),
            "receipt terminal phase conflict"
        );
        if let Some(lifecycle) = &self.named_lifecycle {
            lifecycle
                .terminal_at
                .set(terminal_at)
                .map_err(|_| anyhow::anyhow!("named terminal already prepared"))?;
        }
        if self
            .records_reasoning
            .load(std::sync::atomic::Ordering::Acquire)
        {
            self.reasoning
                .set(reasoning)
                .map_err(|_| anyhow::anyhow!("reasoning already prepared"))?;
        }
        *phase = Phase::Prepared(candidate.clone());
        Ok(candidate)
    }
    /// Record the producers of this execution's encrypted reasoning, as
    /// caller-addressed executions always do. Call it before dispatch.
    pub(in crate::tenancy) fn record_reasoning(&self) {
        self.records_reasoning
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(in crate::tenancy) fn take_provider_technical(
        &self,
    ) -> Option<(Arc<Terminal>, super::provider_technical::Pending)> {
        let phase = self.phase.try_lock().ok()?;
        let Phase::Durable(terminal) = &*phase else {
            return None;
        };
        let terminal = terminal.clone();
        drop(phase);
        self.journal
            .technical
            .pending()
            .map(|facts| (terminal, facts))
    }

    pub(in crate::tenancy) fn committed(
        &self,
        candidate: Arc<Terminal>,
        inserted: bool,
    ) -> Result<(), ErrorCode> {
        let mut phase = self
            .phase
            .lock()
            .map_err(|_| ErrorCode::StorageUnavailable)?;
        if let Phase::Durable(_) = *phase {
            return Ok(());
        }
        let lease = self
            .lease
            .lock()
            .map_err(|_| ErrorCode::StorageUnavailable)?
            .as_ref()
            .cloned()
            .ok_or(ErrorCode::StorageUnavailable)?;
        if inserted {
            let unknown = if candidate.unknown() || candidate.auxiliary_unknown() {
                Some((
                    candidate.facts().execution.clone(),
                    chrono::DateTime::parse_from_rfc3339(candidate.facts().recorded_at.as_str())
                        .map_err(|_| ErrorCode::StorageUnavailable)?
                        .with_timezone(&chrono::Utc),
                ))
            } else {
                None
            };
            lease.confirm_receipt(
                candidate
                    .bytes()
                    .checked_add(candidate.auxiliary_bytes())
                    .ok_or(ErrorCode::CapacityExceeded)?,
                unknown,
            )?;
        } else {
            lease.confirm_receipt(0, None)?;
        }
        *phase = Phase::Durable(candidate.clone());
        let publication = match candidate.as_ref() {
            Terminal::Strict(c) => Some(self.observation.publication(&c.receipt)),
            Terminal::Ordered(_) => None,
        };
        drop(phase);
        if let Some(publication) = publication {
            publication.record();
        }
        self.changed.notify_waiters();
        Ok(())
    }
}
