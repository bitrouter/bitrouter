//! Bounded native delivery independent from durable terminal ownership.
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use super::{
    authority::Owner,
    claim::{self, Action, Disposition},
    projection,
    routing::protocols,
    store,
};
use crate::tenancy::{Service, execution::TenantExecution};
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
    accepted_at: chrono::DateTime<chrono::Utc>,
    protocol: Protocol,
    idle: Duration,
    failed: AtomicBool,
    terminal: AtomicBool,
    first_output: std::sync::OnceLock<chrono::DateTime<chrono::Utc>>,
    complete_json: std::sync::Mutex<Option<String>>,
}

impl OutputChannel {
    pub(super) fn new(
        protocol: Protocol,
        idle: Duration,
        owner: Arc<Owner>,
        id: String,
        accepted_at: chrono::DateTime<chrono::Utc>,
    ) -> (Self, mpsc::Receiver<Bytes>) {
        let (sender, receiver) = mpsc::channel(1);
        (
            Self {
                sender,
                owner,
                id,
                accepted_at,
                protocol,
                idle,
                failed: AtomicBool::new(false),
                terminal: AtomicBool::new(false),
                first_output: std::sync::OnceLock::new(),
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

    pub(in crate::tenancy) async fn persist_lifecycle(
        &self,
        transaction: &sea_orm::DatabaseTransaction,
        execution: &bitrouter_ai::tenancy::identity::ExecutionId,
        terminal_at: chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<()> {
        let first = self.first_output.get().copied();
        let terminal_at = terminal_at.max(first.unwrap_or(self.accepted_at));
        anyhow::ensure!(
            store::record_lifecycle(
                transaction,
                &self.owner.key(&self.id),
                execution,
                first,
                terminal_at
            )
            .await?,
            "original named lifecycle missing or changed"
        );
        Ok(())
    }

    pub(crate) fn capture_json(&self, data: &str) -> crate::gateway::error::Result<()> {
        let mut slot = self
            .complete_json
            .lock()
            .map_err(|_| crate::gateway::error::BitrouterError::UpstreamUnavailable)?;
        *slot = Some(data.to_owned());
        Ok(())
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
        if self.failed.load(Ordering::Acquire) || self.terminal.load(Ordering::Acquire) {
            return;
        }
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
        self.first_output
            .get_or_init(|| chrono::Utc::now().max(self.accepted_at));
        if self.frame("output", &output).await && output.terminal.is_some() {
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
