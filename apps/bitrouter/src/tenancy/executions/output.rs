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
        Attempt, ChatSentinel, Output, OutputData, Protocol, Receipt, Terminal,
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
    terminal: AtomicBool,
    complete_json: std::sync::Mutex<Option<String>>,
}

/// Upstream generation progress, excluding time spent blocked on the caller's
/// reads. Timing ends once the upstream has sent its native terminal.
struct Progress {
    last: tokio::time::Instant,
    sending: bool,
    ended: bool,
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
                    ended: false,
                }),
                failed: AtomicBool::new(false),
                terminal: AtomicBool::new(false),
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
            let (last, sending, ended) = match self.progress.lock() {
                Ok(progress) => (progress.last, progress.sending, progress.ended),
                Err(_) => return,
            };
            let due = last + floor;
            if ended {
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

    /// Record that the upstream made no output progress within the floor.
    pub(crate) fn record_stall(&self) {
        use bitrouter_ai::executions::lifecycle::{FailureClass, Party};
        self.record_cause(
            Party::Upstream,
            FailureClass::UpstreamStall,
            self.progress_floor.map(|floor| floor.as_secs()),
        );
    }

    /// Record an upstream failure observed on an accepted stream: a native error
    /// event, invalid output, a transport break or a premature end.
    pub(crate) fn record_upstream(
        &self,
        party: bitrouter_ai::executions::lifecycle::Party,
        class: bitrouter_ai::executions::lifecycle::FailureClass,
    ) {
        self.record_cause(party, class, None);
    }

    /// Record a failure cause that the attempt facts cannot show, before the
    /// terminal receipt is prepared. The first recorded cause wins. Core's own
    /// refusal of admitted work is a platform fault, whatever error it surfaced
    /// as. Upstream errors are attributed from the attempt's status and outcome.
    pub(crate) fn record_error(
        &self,
        error: &crate::gateway::error::BitrouterError,
        rejected: bool,
    ) {
        use crate::gateway::error::BitrouterError as Error;
        use bitrouter_ai::executions::lifecycle::{FailureClass, Party};
        let (party, class) = match error {
            _ if rejected => (Party::Platform, FailureClass::PlatformFault),
            Error::Cancelled => (Party::Caller, FailureClass::CallerCancelled),
            Error::Incompatible { .. }
            | Error::BadRequest { .. }
            | Error::UpstreamBadRequest { .. }
            | Error::UpstreamPolicyViolation { .. } => {
                (Party::Request, FailureClass::RequestRejected)
            }
            Error::UpstreamTimeout => (Party::Upstream, FailureClass::UpstreamTimeout),
            Error::UpstreamInvalidResponse { .. } => (Party::Upstream, FailureClass::UpstreamError),
            _ => return,
        };
        self.record_cause(party, class, None);
    }

    fn record_cause(
        &self,
        party: bitrouter_ai::executions::lifecycle::Party,
        class: bitrouter_ai::executions::lifecycle::FailureClass,
        progress_floor_secs: Option<u64>,
    ) {
        if let Some(owner) = self.receipt_owner.upgrade()
            && let Some(lifecycle) = &owner.named_lifecycle
        {
            lifecycle
                .cause
                .get_or_init(|| crate::tenancy::receipts::owner::NamedCause {
                    party,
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
        self.output(data, None, None, false).await;
    }

    pub(crate) async fn native_frame(&self, data: &str, event: Option<String>, id: Option<String>) {
        self.output(data, event, id, true).await;
    }

    async fn output(&self, data: &str, event: Option<String>, id: Option<String>, streaming: bool) {
        if self.terminal.load(Ordering::Acquire) {
            return;
        }
        self.progressed(false);
        let bytes = data.len();
        let data = if data == "[DONE]" && streaming {
            Ok(OutputData::Sentinel(ChatSentinel::Done))
        } else {
            serde_json::from_str::<OutputData>(data)
        };
        let Ok(data) = data else {
            self.failed.store(true, Ordering::Release);
            return;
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
            self.failed.store(true, Ordering::Release);
            return;
        }
        if output.terminal.is_some()
            && let Ok(mut progress) = self.progress.lock()
        {
            progress.ended = true;
        }
        if let Some(owner) = self.receipt_owner.upgrade()
            && let Some(lifecycle) = &owner.named_lifecycle
        {
            lifecycle.observe_output(bytes);
        }
        // A caller that stopped reading never stops the upstream reader. Its
        // frames are dropped while their output still counts as progress.
        if self.failed.load(Ordering::Acquire) {
            return;
        }
        self.progressed(true);
        let delivered = self.frame("output", &output).await;
        self.progressed(false);
        if delivered && output.terminal.is_some() {
            self.terminal.store(true, Ordering::Release);
        }
    }

    pub(super) async fn receipt(&self, receipt: &Receipt) {
        if self.terminal.load(Ordering::Acquire) {
            self.frame("receipt", receipt).await;
        }
    }

    async fn frame(&self, event: &str, value: &impl serde::Serialize) -> bool {
        if self.failed.load(Ordering::Acquire) {
            return false;
        }
        let Ok(payload) = serde_json::to_string(value) else {
            self.failed.store(true, Ordering::Release);
            return false;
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
        sent
    }
}
