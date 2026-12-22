//! Present validated provider output on the original caller's wire.
use super::*;
use bitrouter_ai::conversion::stream::SseFrame;
use bitrouter_ai::executions::{
    ChatSentinel, OutputData, Receipt, Terminal,
    conversion::{Diagnostic, ExecutionError},
};
use bitrouter_ai::types::{GenerateResult, Prompt, StreamPart};

/// Private records retain a live release check until the HTTP body is polled.
pub(in crate::tenancy::executions) enum DeliveryFrame {
    Public(Bytes),
    Private(super::evidence::PendingChunk),
}

impl DeliveryFrame {
    pub(in crate::tenancy::executions) fn release(self) -> Option<Bytes> {
        match self {
            Self::Public(bytes) => Some(bytes),
            Self::Private(chunk) => chunk.release(),
        }
    }
}

impl OutputChannel {
    fn response_identity(&self, data: &str) -> crate::gateway::error::Result<String> {
        if !self.continuation || self.protocol != Protocol::Responses {
            return Ok(data.to_owned());
        }
        type Object = std::collections::BTreeMap<String, Box<serde_json::value::RawValue>>;
        let unavailable = || crate::gateway::error::BitrouterError::UpstreamUnavailable;
        let mut value: Object = serde_json::from_str(data)
            .map_err(|_| crate::gateway::error::BitrouterError::UpstreamUnavailable)?;
        let root = value.get("object").is_some_and(|raw| {
            serde_json::from_str::<String>(raw.get()).is_ok_and(|kind| kind == "response")
        });
        let nested = !root
            && value
                .get("response")
                .is_some_and(|raw| raw.get().starts_with('{'));
        if !nested && !root {
            return Ok(data.to_owned());
        }
        let mut response: Object = if nested {
            serde_json::from_str(value.get("response").ok_or_else(unavailable)?.get())
                .map_err(|_| unavailable())?
        } else {
            std::mem::take(&mut value)
        };
        if !response.contains_key("id") {
            return Ok(data.to_owned());
        }
        let id = bitrouter_ai::conversion::protocol::responses::encode_gateway_continuation_id(
            &self.id,
        )?;
        response.insert(
            "id".into(),
            serde_json::value::to_raw_value(&id).map_err(|_| unavailable())?,
        );
        if response.contains_key("previous_response_id") || self.response_parent.is_some() {
            response.insert(
                "previous_response_id".into(),
                serde_json::value::to_raw_value(&self.response_parent)
                    .map_err(|_| unavailable())?,
            );
        }
        if nested {
            value.insert(
                "response".into(),
                serde_json::value::to_raw_value(&response).map_err(|_| unavailable())?,
            );
        } else {
            value = response;
        }
        serde_json::to_string(&value)
            .map_err(|_| crate::gateway::error::BitrouterError::UpstreamUnavailable)
    }

    pub(crate) async fn capture_json(
        &self,
        data: &str,
        native: &serde_json::Value,
        result: &GenerateResult,
        prompt: &Prompt,
    ) -> crate::gateway::error::Result<()> {
        self.observe_source(data.len(), true);
        let projected = {
            let state = self
                .conversion
                .lock()
                .map_err(|_| crate::gateway::error::BitrouterError::UpstreamUnavailable)?;
            state.json(data, native, result, prompt, &self.id)
        };
        match projected {
            Ok(projected) => {
                let projected = self.response_identity(&projected)?;
                let mut slot = self
                    .complete_json
                    .lock()
                    .map_err(|_| crate::gateway::error::BitrouterError::UpstreamUnavailable)?;
                *slot = Some(projected);
            }
            Err(code) => {
                self.conversion_failed(code).await;
            }
        }
        Ok(())
    }

    fn observe_source(&self, bytes: usize, terminal: bool) {
        self.progressed(false);
        if terminal {
            self.native_terminal.store(true, Ordering::Release);
            if let Ok(mut state) = self.conversion.lock() {
                state.complete_source();
            }
        }
        if let Some(owner) = self.receipt_owner.upgrade()
            && let Some(lifecycle) = &owner.named_lifecycle
        {
            lifecycle.observe_output(bytes);
        }
    }

    pub(crate) async fn finish_json(&self) -> crate::gateway::error::Result<()> {
        if self.terminal_sent.load(Ordering::Acquire) {
            return Ok(());
        }
        let data = self
            .complete_json
            .lock()
            .map_err(|_| crate::gateway::error::BitrouterError::UpstreamUnavailable)?
            .take()
            .ok_or(crate::gateway::error::BitrouterError::UpstreamUnavailable)?;
        let output = Self::native(&data, None, None, self.protocol, false, false)
            .ok_or(crate::gateway::error::BitrouterError::UpstreamUnavailable)?;
        self.emit_output(output).await;
        Ok(())
    }

    fn native(
        data: &str,
        event: Option<String>,
        id: Option<String>,
        protocol: Protocol,
        stream: bool,
        source: bool,
    ) -> Option<Output> {
        let data = if data == "[DONE]" && stream {
            OutputData::Sentinel(ChatSentinel::Done)
        } else {
            serde_json::from_str(data).ok()?
        };
        let mut output = Output {
            event,
            id,
            data,
            terminal: None,
        };
        let valid = |frame: &Output| {
            if source {
                frame.valid_native_for(protocol, stream)
            } else {
                frame.valid_for(protocol, stream)
            }
        };
        if !valid(&output) {
            output.terminal = Some(Terminal);
        }
        valid(&output).then_some(output)
    }

    async fn emit_output(&self, output: Output) {
        if self.terminal_sent.load(Ordering::Acquire) {
            return;
        }
        if output.terminal.is_some() {
            if self.terminal_sent.swap(true, Ordering::AcqRel) {
                return;
            }
            if let Ok(mut state) = self.conversion.lock() {
                state.presentation.state = PresentationState::Completed;
                state.presentation.error = None;
            }
        }
        if let Some(owner) = self.receipt_owner.upgrade()
            && let Some(lifecycle) = &owner.named_lifecycle
        {
            lifecycle.retained.push_output(&output);
        }
        self.progressed(true);
        self.frame("output", &output).await;
        self.progressed(false);
    }

    pub(crate) async fn native_frame(
        &self,
        data: &str,
        event: Option<String>,
        id: Option<String>,
        parts: &[StreamPart],
        tail: &[StreamPart],
        native_failure: bool,
    ) -> crate::gateway::error::Result<()> {
        if self.observed_native_terminal() {
            return Ok(());
        }
        let target = self.conversion.lock().ok().and_then(|c| c.target);
        let Some(target) = target else { return Ok(()) };
        let Some(mut native) = Self::native(data, event, id, target, true, true) else {
            self.record_upstream(FailureClass::UpstreamError);
            return Err(
                crate::gateway::error::BitrouterError::UpstreamInvalidResponse {
                    message: "malformed upstream model event".into(),
                    usage: None,
                },
            );
        };
        let terminal = native.terminal.is_some();
        if terminal && !parts.iter().chain(tail).any(StreamPart::is_terminal) {
            self.record_upstream(FailureClass::UpstreamError);
            return Err(
                crate::gateway::error::BitrouterError::UpstreamInvalidResponse {
                    message: "upstream terminal has no validated finish".into(),
                    usage: None,
                },
            );
        }
        if target == self.protocol
            && !native_failure
            && let Some(owner) = self.receipt_owner.upgrade()
            && let Some(lifecycle) = &owner.named_lifecycle
        {
            lifecycle.retained.push(data);
        }
        self.observe_source(data.len(), terminal || native_failure);
        if native_failure {
            self.native_failed(data.len()).await;
            return Ok(());
        }
        if self.terminal_sent.load(Ordering::Acquire) {
            return Ok(());
        }
        if target == self.protocol {
            if self.continuation && self.protocol == Protocol::Responses {
                native.data = serde_json::from_str(&self.response_identity(data)?)
                    .map_err(|_| crate::gateway::error::BitrouterError::UpstreamUnavailable)?;
            }
            self.emit_output(native).await;
            return Ok(());
        }
        if let OutputData::Json(object) = &native.data
            && serde_json::from_str::<serde_json::Value>(object.as_json())
                .is_ok_and(|body| !representability::supported(target, &body))
        {
            self.conversion_failed("output_unrepresentable").await;
            return Ok(());
        }
        let frames = self
            .conversion
            .lock()
            .map_err(|_| "conversion_internal_error")
            .and_then(|mut s| s.frames(parts, terminal, tail));
        match frames {
            Ok(frames) => {
                for frame in frames {
                    if let SseFrame::Event { event, data } = frame {
                        let Some(out) =
                            Self::native(&data, event, None, self.protocol, true, false)
                        else {
                            self.conversion_failed("conversion_internal_error").await;
                            return Ok(());
                        };
                        if out.terminal.is_some() && !terminal {
                            if let Ok(mut slot) = self.held_terminal.lock() {
                                *slot = Some(out)
                            }
                        } else {
                            self.emit_output(out).await;
                        }
                    }
                }
            }
            Err(code) => {
                self.conversion_failed(code).await;
                return Ok(());
            }
        }
        if terminal && !self.terminal_sent.load(Ordering::Acquire) {
            let held = self.held_terminal.lock().ok().and_then(|mut h| h.take());
            if let Some(out) = held {
                self.emit_output(out).await;
            } else {
                self.conversion_failed("output_unrepresentable").await;
            }
        }
        Ok(())
    }

    pub(crate) async fn native_failed(&self, bytes: usize) {
        self.record_cause(FailureClass::UpstreamError, None);
        if let Ok(mut state) = self.conversion.lock() {
            state.upstream_failure("upstream_error");
        }
        if !self.observed_native_terminal() {
            self.observe_source(bytes, true);
        }
        self.send_failure().await;
    }

    async fn conversion_failed(&self, code: &'static str) {
        let error = self
            .conversion
            .lock()
            .ok()
            .map(|mut c| c.presentation_failure(code));
        if let Some(error) = error {
            self.emit_error(error).await;
        }
    }

    async fn emit_error(&self, error: Diagnostic) {
        if !self.terminal_sent.swap(true, Ordering::AcqRel) {
            self.frame(
                "execution_error",
                &ExecutionError {
                    terminal: Terminal,
                    execution_id: self.id.clone(),
                    attempt_id: error.attempt_id.clone(),
                    error,
                },
            )
            .await;
        }
    }

    /// Commit the presentation terminal before starting durable settlement.
    pub(crate) async fn before_settlement(
        &self,
        outcome: bitrouter_ai::tenancy::execution::Outcome,
    ) {
        use bitrouter_ai::tenancy::execution::Outcome;
        let outcome = self
            .receipt_owner
            .upgrade()
            .map_or(outcome, |owner| owner.effective_outcome(outcome));
        if outcome == Outcome::Cancelled && !self.terminal_sent.load(Ordering::Acquire) {
            let error = self.conversion.lock().ok().map(|mut c| {
                c.presentation.state = PresentationState::Cancelled;
                c.diagnostic(
                    Stage::Execution,
                    "execution_cancelled",
                    "The execution was cancelled.",
                )
            });
            if let Some(error) = error {
                self.emit_error(error).await;
            }
        } else if matches!(outcome, Outcome::Failed | Outcome::Completed)
            && !self.terminal_sent.load(Ordering::Acquire)
        {
            self.send_failure().await;
        }
    }

    pub(crate) async fn send_failure(&self) {
        if self.terminal_sent.load(Ordering::Acquire) {
            return;
        }
        let error = self.conversion.lock().ok().map(|mut c| {
            c.presentation.state = PresentationState::Failed;
            if let Some(error) = c
                .attempt_id
                .as_ref()
                .and_then(|id| c.attempts.get(id))
                .and_then(|a| a.failure.clone())
            {
                return error;
            }
            if let Some(error) = &c.presentation.error {
                return error.clone();
            }
            if c.status.is_some_and(|s| s >= 300) {
                return c.upstream_failure("upstream_error");
            }
            c.diagnostic(Stage::Execution, "execution_failed", "Execution failed.")
        });
        if let Some(error) = error {
            self.emit_error(error).await;
        }
    }

    pub(in crate::tenancy::executions) async fn receipt(&self, receipt: &Receipt) {
        if !self.terminal_sent.load(Ordering::Acquire) {
            if receipt.state == bitrouter_ai::executions::Outcome::Cancelled {
                self.before_settlement(bitrouter_ai::tenancy::execution::Outcome::Cancelled)
                    .await;
            } else {
                self.send_failure().await;
            }
        }
        self.frame("receipt", receipt).await;
    }
}
