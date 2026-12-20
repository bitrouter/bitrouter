//! Bounded native delivery independent from durable terminal ownership.
use std::{
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use super::{
    authority::Owner,
    claim::{self, Action, Disposition},
    projection,
    routing::protocols,
};
use crate::tenancy::{Service, execution::TenantExecution, receipts::owner::Owner as ReceiptOwner};
use axum::body::Bytes;
use bitrouter_ai::{
    executions::{
        Attempt, ChatSentinel, FailureClass, Output, OutputData, Protocol, Receipt, Terminal,
        deployment::Deployment,
    },
    tenancy::operation::ErrorCode,
};
use tokio::sync::mpsc;

pub(crate) struct OutputChannel {
    sender: mpsc::Sender<Bytes>,
    owner: Arc<Owner>,
    id: String,
    receipt_owner: Weak<ReceiptOwner>,
    protocol: Protocol,
    idle: Duration,
    progress_floor: Option<Duration>,
    progress: std::sync::Mutex<Progress>,
    failed: AtomicBool,
    native_terminal: AtomicBool,
    complete_json: std::sync::Mutex<Option<String>>,
}

/// Upstream generation progress, excluding time spent blocked on the caller's
/// reads. Timing ends once the upstream has sent its native terminal.
struct Progress {
    last: tokio::time::Instant,
    sending: bool,
}

impl OutputChannel {
    pub(super) fn new(
        protocol: Protocol,
        (idle, progress_floor): (Duration, Option<Duration>),
        owner: Arc<Owner>,
        id: String,
        receipt_owner: &Arc<ReceiptOwner>,
    ) -> (Self, mpsc::Receiver<Bytes>) {
        let (sender, receiver) = mpsc::channel(1);
        (
            Self {
                sender,
                owner,
                id,
                receipt_owner: Arc::downgrade(receipt_owner),
                protocol,
                idle,
                progress_floor,
                progress: std::sync::Mutex::new(Progress {
                    last: tokio::time::Instant::now(),
                    sending: false,
                }),
                failed: AtomicBool::new(false),
                native_terminal: AtomicBool::new(false),
                complete_json: std::sync::Mutex::new(None),
            },
            receiver,
        )
    }

    pub(in crate::tenancy) async fn record_possible_attempts(
        &self,
        service: &Service,
        execution: &TenantExecution,
    ) -> Result<(), ErrorCode> {
        let facts = execution
            .journal()?
            .possible_attempts()
            .map_err(crate::tenancy::receipts::journal_error)?
            .into_iter()
            .map(|attempt| {
                let deployment = match (execution.named_selection(), attempt.ordinal) {
                    (Some(selection), Some(ordinal)) => Deployment {
                        installation: self.owner.installation.clone(),
                        tenant: self.owner.tenant.clone(),
                        configuration: execution.configuration_revision().clone(),
                        route: selection.route.clone(),
                        protocol: protocols(self.protocol).1,
                        ordinal,
                        admission: selection.admission_mode,
                    }
                    .encode()
                    .map_err(|_| ErrorCode::StorageUnavailable)?,
                    (None, None) => projection::strict_deployment(
                        execution.installation_id(),
                        execution.configuration_revision(),
                        &attempt.target,
                    )
                    .map_err(|_| ErrorCode::StorageUnavailable)?,
                    _ => return Err(ErrorCode::CapabilityMismatch),
                };
                Ok(Attempt {
                    attempt_id: attempt.id.to_string(),
                    deployment,
                    outcome: projection::outcome(attempt.outcome),
                    usage: None,
                    finish_reason: None,
                })
            })
            .collect::<Result<Vec<_>, ErrorCode>>()?;
        let result = claim::execute(
            service,
            self.owner.clone(),
            self.id.clone(),
            Action::RecordPossibleAttempts {
                execution: execution.id().clone(),
                facts,
            },
        )
        .await
        .map_err(|failure| failure.0.code)?;
        match result {
            Disposition::Observed => Ok(()),
            _ => Err(ErrorCode::StorageUnavailable),
        }
    }

    pub(crate) fn require_protocol(
        &self,
        actual: &bitrouter_ai::types::ApiProtocol,
    ) -> crate::gateway::error::Result<()> {
        use bitrouter_ai::types::ApiProtocol;
        if matches!(
            (self.protocol, actual),
            (Protocol::ChatCompletions, ApiProtocol::ChatCompletions)
                | (Protocol::Responses, ApiProtocol::Responses)
                | (Protocol::Messages, ApiProtocol::Messages)
        ) {
            Ok(())
        } else {
            Err(crate::gateway::error::BitrouterError::bad_request(
                "named execution requires a matching native deployment protocol",
            ))
        }
    }

    pub(crate) fn capture_json(&self, data: &str) -> crate::gateway::error::Result<()> {
        let mut slot = self
            .complete_json
            .lock()
            .map_err(|_| crate::gateway::error::BitrouterError::UpstreamUnavailable)?;
        *slot = Some(data.to_owned());
        Ok(())
    }

    /// Start the progress floor when Core sends the upstream request, so local
    /// admission waits are not counted as upstream silence.
    pub(crate) fn dispatched(&self) {
        self.progressed(false);
    }

    /// Resolve once the upstream has made no output progress for the configured
    /// floor, counted from dispatch through the wait for response headers.
    /// Time blocked on a caller that does not read is not counted, and timing
    /// ends at the native terminal; trailing data waits on the idle timeout.
    /// Without a configured floor this never resolves.
    pub(crate) async fn stalled(&self) {
        let Some(floor) = self.progress_floor else {
            return std::future::pending().await;
        };
        loop {
            let (last, sending) = match self.progress.lock() {
                Ok(progress) => (progress.last, progress.sending),
                Err(_) => return,
            };
            let due = last + floor;
            if self.observed_native_terminal() {
                return std::future::pending().await;
            } else if sending {
                tokio::time::sleep(floor).await;
            } else if tokio::time::Instant::now() >= due {
                return;
            } else {
                tokio::time::sleep_until(due).await;
            }
        }
    }

    /// True once a validated native terminal arrived, even if the receiver disconnected.
    pub(crate) fn observed_native_terminal(&self) -> bool {
        self.native_terminal.load(Ordering::Acquire)
    }

    /// Record that the upstream made no output progress within the floor.
    pub(crate) fn record_stall(&self) {
        self.record_cause(
            FailureClass::UpstreamStall,
            self.progress_floor.map(|floor| floor.as_secs()),
        );
    }

    /// Record a failure observed on an accepted stream: a native error event,
    /// invalid output, a transport break or a premature end.
    pub(crate) fn record_upstream(&self, class: FailureClass) {
        self.record_cause(class, None);
    }

    /// Preserve the provider's original verdict before the pipeline aggregates route errors.
    pub(crate) fn record_native_error(&self, error: &crate::gateway::model::error::ModelError) {
        use crate::gateway::model::error::ModelError;
        let class = match error {
            ModelError::PolicyViolation { .. }
            | ModelError::Provider {
                status: 400 | 413 | 422,
                ..
            } => FailureClass::RequestRejected,
            _ => FailureClass::UpstreamError,
        };
        self.record_upstream(class);
    }

    /// Record a failure cause that the attempt facts cannot show, before the
    /// terminal receipt is prepared. The first recorded cause wins. Core's own
    /// refusal of admitted work is a platform fault, whatever error it surfaced
    /// as, and so is a cancellation Core started itself (a deadline, shutdown or
    /// lost admission): only the caller cancel operation records
    /// `caller_cancelled`. Upstream errors are attributed from the attempt's status.
    pub(crate) fn record_error(
        &self,
        error: &crate::gateway::error::BitrouterError,
        rejected: bool,
    ) {
        use crate::gateway::error::BitrouterError as Error;
        let class = match error {
            _ if rejected => FailureClass::PlatformFault,
            Error::Cancelled => FailureClass::PlatformFault,
            Error::Incompatible { .. }
            | Error::BadRequest { .. }
            | Error::UpstreamBadRequest { .. }
            | Error::UpstreamPolicyViolation { .. } => FailureClass::RequestRejected,
            Error::UpstreamTimeout => FailureClass::UpstreamTimeout,
            Error::UpstreamInvalidResponse { .. } => FailureClass::UpstreamError,
            _ => return,
        };
        self.record_cause(class, None);
    }

    fn record_cause(&self, class: FailureClass, progress_floor_secs: Option<u64>) {
        if let Some(owner) = self.receipt_owner.upgrade()
            && let Some(lifecycle) = &owner.named_lifecycle
        {
            lifecycle
                .cause
                .get_or_init(|| crate::tenancy::receipts::owner::NamedCause {
                    class,
                    observed_at: chrono::Utc::now(),
                    progress_floor_secs,
                });
        }
    }

    fn progressed(&self, sending: bool) {
        if let Ok(mut progress) = self.progress.lock() {
            progress.last = tokio::time::Instant::now();
            progress.sending = sending;
        }
    }

    pub(crate) async fn finish_json(&self) -> crate::gateway::error::Result<()> {
        let data = self
            .complete_json
            .lock()
            .map_err(|_| crate::gateway::error::BitrouterError::UpstreamUnavailable)?
            .take()
            .ok_or(crate::gateway::error::BitrouterError::UpstreamUnavailable)?;
        self.native_json(&data).await;
        Ok(())
    }

    pub(crate) async fn native_json(&self, data: &str) {
        if self.output(data, None, None, false).await.is_err() {
            self.failed.store(true, Ordering::Release);
        }
    }

    pub(crate) async fn native_frame(
        &self,
        data: &str,
        event: Option<String>,
        id: Option<String>,
    ) -> crate::gateway::error::Result<()> {
        self.output(data, event, id, true).await
    }

    async fn output(
        &self,
        raw: &str,
        event: Option<String>,
        id: Option<String>,
        streaming: bool,
    ) -> crate::gateway::error::Result<()> {
        if self.observed_native_terminal() {
            return Ok(());
        }
        self.progressed(false);
        // A skipped provider event would leave a gap in both the output
        // counters and the retained log, even if a valid terminal follows.
        let malformed = || crate::gateway::error::BitrouterError::UpstreamInvalidResponse {
            message: "malformed upstream model event".into(),
            usage: None,
        };
        let data = if raw == "[DONE]" && streaming {
            OutputData::Sentinel(ChatSentinel::Done)
        } else {
            serde_json::from_str(raw).map_err(|_| malformed())?
        };
        let mut output = Output {
            event,
            id,
            data,
            terminal: None,
        };
        if !output.valid_for(self.protocol, streaming) {
            output.terminal = Some(Terminal);
        }
        if !output.valid_for(self.protocol, streaming) {
            return Err(malformed());
        }
        if output.terminal.is_some() {
            self.native_terminal.store(true, Ordering::Release);
        }
        if let Some(owner) = self.receipt_owner.upgrade()
            && let Some(lifecycle) = &owner.named_lifecycle
        {
            lifecycle.retained.push(raw);
            lifecycle.observe_output(raw.len());
        }
        // A caller that stopped reading never stops the upstream reader. Its
        // frames are dropped while their output still counts as progress.
        if self.failed.load(Ordering::Acquire) {
            return Ok(());
        }
        self.progressed(true);
        self.frame("output", &output).await;
        self.progressed(false);
        Ok(())
    }

    pub(super) async fn receipt(&self, receipt: &Receipt) {
        if self.observed_native_terminal() {
            self.frame("receipt", receipt).await;
        }
    }

    async fn frame(&self, event: &str, value: &impl serde::Serialize) {
        if self.failed.load(Ordering::Acquire) {
            return;
        }
        let Ok(payload) = serde_json::to_string(value) else {
            self.failed.store(true, Ordering::Release);
            return;
        };
        // The original JSON can contain structural line breaks. SSE joins data
        // lines with LF before the JSON decoder sees the outer frame.
        // https://html.spec.whatwg.org/multipage/server-sent-events.html#parsing-an-event-stream
        let mut wire = format!("event: {event}\n");
        for line in payload.lines() {
            wire.push_str("data: ");
            wire.push_str(line);
            wire.push('\n');
        }
        wire.push('\n');
        let sent = tokio::time::timeout(self.idle, self.sender.send(Bytes::from(wire)))
            .await
            .is_ok_and(|item| item.is_ok());
        if !sent {
            self.failed.store(true, Ordering::Release);
        }
    }
}
