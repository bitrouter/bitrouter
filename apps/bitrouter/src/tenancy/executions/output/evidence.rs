//! Scoped source bytes leave the HTTP body only after the receiver's live grant check.
use super::{delivery::DeliveryFrame, *};
use crate::tenancy::authority::live::Authority;
use base64::Engine;
use bitrouter_ai::executions::conversion::SourceChunk;
use sha2::Digest;
use tokio::sync::oneshot;

pub(in crate::tenancy::executions) struct PendingChunk {
    owner: Arc<Owner>,
    execution: Weak<TenantExecution>,
    authority: Arc<Authority>,
    conversion: Arc<std::sync::Mutex<Conversion>>,
    execution_id: String,
    bytes: Bytes,
    released: oneshot::Sender<()>,
}

impl PendingChunk {
    pub(super) fn release(self) -> Option<Bytes> {
        self.execution.upgrade()?.revalidate().ok()?;
        self.owner.check_evidence(&self.authority).ok()?;
        let mut state = self.conversion.lock().ok()?;
        let attempt_id = state.attempt_id.clone()?;
        let capture = state.capture.as_mut()?;
        if capture.truncated {
            return None;
        }
        let chunk = SourceChunk {
            execution_id: self.execution_id,
            attempt_id,
            seq: capture.seq,
            data_b64: base64::engine::general_purpose::STANDARD.encode(&self.bytes),
        };
        let wire = OutputChannel::encode_frame("source_evidence", &chunk)?;
        // A timed out/abandoned sender can no longer commit this release. Hold
        // the facts lock until the digest is updated, including during settlement.
        self.released.send(()).ok()?;
        capture.hash.update(&self.bytes);
        capture.count += self.bytes.len() as u64;
        capture.seq += 1;
        Some(wire)
    }
}

impl OutputChannel {
    /// Preserve bounded decoded entity bytes before interpreting JSON or SSE.
    pub(crate) async fn source_bytes(&self, bytes: &[u8]) {
        if !self.capture_source {
            return;
        }
        let Some(authority) = self.evidence_authority.get() else {
            return;
        };
        for part in bytes.chunks(64 * 1024) {
            if !self.conversion.lock().is_ok_and(|state| {
                state
                    .capture
                    .as_ref()
                    .is_some_and(|capture| !capture.truncated)
            }) {
                return;
            }
            let (released, ack) = oneshot::channel();
            let chunk = PendingChunk {
                owner: self.owner.clone(),
                execution: self.execution.clone(),
                authority: authority.clone(),
                conversion: self.conversion.clone(),
                execution_id: self.id.clone(),
                bytes: Bytes::copy_from_slice(part),
                released,
            };
            let waiting = tokio::time::Instant::now();
            if let Ok(mut progress) = self.progress.lock() {
                progress.sending = true;
            }
            let delivery = tokio::time::timeout(self.idle, async {
                self.sender.send(DeliveryFrame::Private(chunk)).await.ok()?;
                ack.await.ok()
            })
            .await;
            // Transport comments and private source chunks are not model
            // progress. Exclude only actual downstream backpressure.
            if let Ok(mut progress) = self.progress.lock() {
                progress.last += waiting.elapsed();
                progress.sending = false;
            }
            if !matches!(delivery, Ok(Some(()))) {
                if let Ok(mut state) = self.conversion.lock()
                    && let Some(capture) = state.capture.as_mut()
                {
                    capture.complete = false;
                    capture.truncated = true;
                }
                return;
            }
        }
    }
}
