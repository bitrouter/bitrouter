//! Tenant custody of Responses WebSocket sessions.
//!
//! A session authorizes nothing by itself. Every turn authenticates the
//! handshake's bearer token again and is admitted as its own execution, so a
//! revoked credential, a suspended tenant or a changed grant applies from the
//! next turn on.

use std::sync::Arc;

use axum::http::HeaderMap;

use super::{
    Service,
    admission::sessions::{Memory, Slot},
    error::Failure,
    execution::Submission,
};

/// One tenant's open session and its share of the session budgets.
#[derive(Clone)]
pub(crate) struct Session {
    service: Service,
    slot: Arc<Slot>,
}

impl Session {
    /// Authenticate a handshake exactly like the turns that will follow.
    pub(super) async fn open(service: &Service, headers: &HeaderMap) -> Result<Self, Failure> {
        let submission = service.native_submission(headers, false).await?;
        let slot = service
            .admission
            .session(submission.tenant())
            .map_err(Failure::from)?;
        Ok(Self {
            service: service.clone(),
            slot,
        })
    }

    pub(crate) fn service(&self) -> &Service {
        &self.service
    }

    pub(crate) async fn submission(&self, headers: &HeaderMap) -> Result<Submission, Failure> {
        self.service.native_submission(headers, false).await
    }

    /// Charge queued events, a running turn or retained history to the tenant.
    pub(crate) fn reserve(&self, bytes: usize) -> Result<Memory, Failure> {
        self.slot.reserve(bytes).map_err(Failure::from)
    }

    /// The session's share of the upstream connections, if WebSocket mode
    /// upstream is enabled.
    pub(crate) fn upstream(&self) -> Option<Arc<Slot>> {
        self.service
            .execution_settings()
            .upstream_websocket
            .then(|| self.slot.clone())
    }

    /// Reserve a turn's complete body like the upload of an HTTP request.
    pub(crate) fn ingress(&self, bytes: usize) -> Result<impl Send + use<>, Failure> {
        self.service.admission.ingress(bytes).map_err(Failure::from)
    }

    /// Whether this turn could name a response that its provider stores.
    /// Catalog routes accept complete input only.
    pub(crate) fn resumes_stored(&self, submission: &Submission) -> bool {
        self.service.resumes_stored(submission)
    }
}
