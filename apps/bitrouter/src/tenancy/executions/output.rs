//! Bounded caller-format delivery independent from durable terminal ownership.
mod delivery;
pub(in crate::tenancy) mod presentation;
mod representability;

use bitrouter_ai::executions::conversion::{PresentationState, Stage};
use presentation::Conversion;
mod evidence;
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
};
use crate::tenancy::{Service, execution::TenantExecution, receipts::owner::Owner as ReceiptOwner};
use axum::body::Bytes;
use bitrouter_ai::{
    executions::{Attempt, FailureClass, Output, Protocol, deployment::Deployment},
    tenancy::operation::ErrorCode,
};
use tokio::sync::mpsc;

pub(crate) struct OutputChannel {
    sender: mpsc::Sender<delivery::DeliveryFrame>,
    owner: Arc<Owner>,
    id: String,
    receipt_owner: Weak<ReceiptOwner>,
    execution: Weak<TenantExecution>,
    protocol: Protocol,
    continuation: bool,
    response_parent: Option<String>,
    conversion: Arc<std::sync::Mutex<Conversion>>,
    evidence_authority: std::sync::OnceLock<Arc<crate::tenancy::authority::live::Authority>>,
    capture_source: bool,
    terminal_sent: AtomicBool,
    held_terminal: std::sync::Mutex<Option<Output>>,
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
        caller: (Protocol, String, Option<String>),
        capture_source: bool,
        (idle, progress_floor): (Duration, Option<Duration>),
        owner: Arc<Owner>,
        id: String,
        execution: &Arc<TenantExecution>,
        receipt_owner: &Arc<ReceiptOwner>,
    ) -> (Self, mpsc::Receiver<delivery::DeliveryFrame>) {
        let (protocol, model, response_parent) = caller;
        let (sender, receiver) = mpsc::channel(1);
        let conversion = Arc::new(std::sync::Mutex::new(Conversion::new(protocol, model)));
        if let Some(lifecycle) = &receipt_owner.named_lifecycle {
            lifecycle.conversion.get_or_init(|| conversion.clone());
        }
        (
            Self {
                sender,
                conversion,
                capture_source,
                evidence_authority: Default::default(),
                terminal_sent: AtomicBool::new(false),
                held_terminal: Default::default(),
                owner,
                id,
                receipt_owner: Arc::downgrade(receipt_owner),
                execution: Arc::downgrade(execution),
                protocol,
                continuation: execution.named_http_continuation(),
                response_parent,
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
        self.evidence_authority
            .get_or_init(|| service.authority.clone());
        let possible = execution
            .journal()?
            .possible_attempts()
            .map_err(crate::tenancy::receipts::journal_error)?;
        let facts = {
            let mut conversion = self
                .conversion
                .lock()
                .map_err(|_| ErrorCode::StorageUnavailable)?;
            if let Some(current) = possible.last() {
                let target = conversion.target.ok_or(ErrorCode::CapabilityMismatch)?;
                conversion.begin(current.id.to_string(), target, self.capture_source);
            }
            possible
                .into_iter()
                .map(|attempt| {
                    let observed = conversion.attempts.get(attempt.id.as_str());
                    let deployment = match (execution.named_selection(), attempt.ordinal) {
                        (Some(selection), Some(ordinal)) => {
                            let (protocol, ordinal) = execution
                                .named_origin(ordinal)
                                .ok_or(ErrorCode::CapabilityMismatch)?;
                            Deployment {
                                installation: self.owner.installation.clone(),
                                tenant: self.owner.tenant.clone(),
                                configuration: execution.configuration_revision().clone(),
                                route: selection.route.clone(),
                                protocol,
                                ordinal,
                                admission: selection.admission_mode,
                            }
                            .encode()
                            .map_err(|_| ErrorCode::StorageUnavailable)?
                        }
                        (None, None) => match observed
                            .map(|observed| observed.original(conversion.deployment_base.as_ref()))
                            .transpose()
                            .map_err(|_| ErrorCode::StorageUnavailable)?
                            .flatten()
                        {
                            Some(reference) => reference,
                            None => projection::strict_deployment(
                                execution.installation_id(),
                                execution.configuration_revision(),
                                &attempt.target,
                            )
                            .map_err(|_| ErrorCode::StorageUnavailable)?,
                        },
                        _ => return Err(ErrorCode::CapabilityMismatch),
                    };
                    Ok(Attempt {
                        attempt_id: attempt.id.to_string(),
                        deployment,
                        outcome: projection::outcome(attempt.outcome),
                        target_protocol: observed.map(|facts| facts.protocol),
                        source_evidence: observed.and_then(|facts| facts.source.clone()),
                        upstream_error: observed.and_then(|facts| facts.failure.clone()),
                        usage: None,
                        finish_reason: None,
                    })
                })
                .collect::<Result<Vec<_>, ErrorCode>>()?
        };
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

    pub(crate) fn select_target(
        &self,
        actual: &crate::gateway::pipeline::types::RoutingTarget,
    ) -> crate::gateway::error::Result<()> {
        let target = presentation::native(&actual.api_protocol).ok_or_else(|| {
            crate::gateway::error::BitrouterError::bad_request("unsupported generation protocol")
        })?;
        let execution = self
            .execution
            .upgrade()
            .ok_or(crate::gateway::error::BitrouterError::UpstreamUnavailable)?;
        let deployment = execution
            .discovered_deployment(actual)
            .map_err(|code| execution.reject(code))?;
        if self
            .conversion
            .lock()
            .is_ok_and(|mut state| state.select(target, &self.id, deployment))
        {
            Ok(())
        } else {
            Err(crate::gateway::error::BitrouterError::internal(
                "execution codec unavailable",
            ))
        }
    }

    pub(crate) fn status(&self, status: u16) {
        if let Ok(mut state) = self.conversion.lock() {
            state.status = Some(status);
            if status >= 300 {
                state.upstream_failure(match status {
                    400 | 413 | 422 => "upstream_rejected",
                    429 => "upstream_rate_limited",
                    _ => "upstream_error",
                });
            }
        }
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
        if let Ok(mut state) = self.conversion.lock() {
            state.upstream_failure("upstream_stall");
        }
        self.record_cause(
            FailureClass::UpstreamStall,
            self.progress_floor.map(|floor| floor.as_secs()),
        );
    }

    /// Record a failure observed on an accepted stream: a native error event,
    /// invalid output, a transport break or a premature end.
    pub(crate) fn record_upstream(&self, class: FailureClass) {
        if let Ok(mut state) = self.conversion.lock() {
            state.upstream_failure(match class {
                FailureClass::RequestRejected => "upstream_rejected",
                FailureClass::UpstreamTimeout => "upstream_timeout",
                FailureClass::UpstreamDisconnect => "upstream_disconnect",
                FailureClass::UpstreamStall => "upstream_stall",
                _ => "upstream_invalid_output",
            });
        }
        self.record_cause(class, None);
    }

    /// Preserve the provider's original verdict before the pipeline aggregates route errors.
    pub(crate) fn record_native_error(&self, error: &crate::gateway::model::error::ModelError) {
        use crate::gateway::model::error::ModelError;
        let class = match error {
            ModelError::PolicyViolation { .. }
            | ModelError::ProviderBadRequest { .. }
            | ModelError::Provider {
                status: 400 | 413 | 422,
                ..
            } => FailureClass::RequestRejected,
            _ => FailureClass::UpstreamError,
        };
        if let Ok(mut state) = self.conversion.lock() {
            state.upstream_failure(if class == FailureClass::RequestRejected {
                "upstream_rejected"
            } else if matches!(error, ModelError::Provider { .. }) {
                "upstream_error"
            } else {
                "upstream_invalid_output"
            });
        }
        self.record_cause(class, None);
    }

    /// A render failure after shared admission is local to Core. No upstream
    /// attempt exists for the request that could not be encoded.
    pub(crate) fn request_encoding_failed(&self) {
        if let Ok(mut state) = self.conversion.lock() {
            let mut error = state.diagnostic(
                Stage::RequestConversion,
                "conversion_internal_error",
                "The admitted request could not be encoded.",
            );
            error.attempt_id = None;
            state.presentation.state = PresentationState::Failed;
            state.presentation.error = Some(error);
        }
        self.record_cause(FailureClass::PlatformFault, None);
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
        if let Ok(mut state) = self.conversion.lock() {
            if !rejected && state.attempt_id.is_some() {
                let code =
                    match error {
                        Error::UpstreamTimeout => Some("upstream_timeout"),
                        Error::UpstreamInvalidResponse { .. }
                        | Error::UpstreamInvalidUsage { .. } => Some("upstream_invalid_output"),
                        Error::UpstreamBadRequest { .. }
                        | Error::UpstreamPolicyViolation { .. } => Some("upstream_rejected"),
                        _ => None,
                    };
                if let Some(code) = code {
                    state.upstream_failure(code);
                }
            }
            if !rejected
                && state.attempt_id.is_none()
                && state.presentation.error.is_none()
                && matches!(error, Error::Incompatible { .. } | Error::BadRequest { .. })
            {
                state.presentation.state = PresentationState::Failed;
                state.presentation.error = Some(state.diagnostic(
                    Stage::RequestConversion,
                    "conversion_internal_error",
                    "The admitted request could not be encoded.",
                ));
            }
        }
        let class = match error {
            _ if rejected => FailureClass::PlatformFault,
            Error::Cancelled => FailureClass::PlatformFault,
            Error::Incompatible { .. }
            | Error::BadRequest { .. }
            | Error::UpstreamBadRequest { .. }
            | Error::UpstreamPolicyViolation { .. } => FailureClass::RequestRejected,
            Error::UpstreamTimeout => FailureClass::UpstreamTimeout,
            Error::UpstreamInvalidResponse { .. } | Error::UpstreamInvalidUsage { .. } => {
                FailureClass::UpstreamError
            }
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

    fn encode_frame(event: &str, value: &impl serde::Serialize) -> Option<Bytes> {
        let payload = serde_json::to_string(value).ok()?;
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
        Some(Bytes::from(wire))
    }

    async fn frame(&self, event: &str, value: &impl serde::Serialize) {
        if self.failed.load(Ordering::Acquire) {
            return;
        }
        let Some(wire) = Self::encode_frame(event, value) else {
            self.failed.store(true, Ordering::Release);
            return;
        };
        let sent = tokio::time::timeout(
            self.idle,
            self.sender.send(delivery::DeliveryFrame::Public(wire)),
        )
        .await
        .is_ok_and(|item| item.is_ok());
        if !sent {
            self.failed.store(true, Ordering::Release);
        }
    }
}
