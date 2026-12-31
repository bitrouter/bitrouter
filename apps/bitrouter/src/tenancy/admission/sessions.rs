//! Responses WebSocket sessions and the request memory they hold.
//!
//! A session is not an execution: it occupies no execution slot between turns
//! and never delays the execution drain. Byte totals are accounting estimates
//! of JSON text, like ingress reservations, rather than measured allocations.

use super::*;

/// Open sessions and their reserved bytes, for one tenant or the instance.
#[derive(Clone, Copy, Default)]
pub(super) struct Usage {
    connections: usize,
    bytes: usize,
}

impl Usage {
    pub(super) fn idle(&self) -> bool {
        self.connections == 0
    }
}

/// Ownership of one session. [`Memory`] keeps it, so a tenant without sessions
/// holds no session bytes either.
pub(crate) struct Slot {
    admission: Arc<Admission>,
    tenant: TenantId,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.admission.update(|state| {
            state.sessions.connections -= 1;
            if let Some(counts) = state.tenants.get_mut(&self.tenant) {
                counts.sessions.connections -= 1;
            }
            state.idle(&self.tenant);
        });
    }
}

/// Bytes one session holds in queued events, running turns or history.
pub(crate) struct Memory {
    slot: Arc<Slot>,
    bytes: usize,
}

impl Drop for Memory {
    fn drop(&mut self) {
        self.slot.admission.update(|state| {
            state.sessions.bytes -= self.bytes;
            if let Some(counts) = state.tenants.get_mut(&self.slot.tenant) {
                counts.sessions.bytes -= self.bytes;
            }
        });
    }
}

impl Admission {
    pub(in crate::tenancy) fn session(
        self: &Arc<Self>,
        tenant: &TenantId,
    ) -> Result<Arc<Slot>, ErrorCode> {
        let limits = &self.session_limits;
        self.update(|state| {
            if state.closed {
                return Err(ErrorCode::AuthorityUnavailable);
            }
            let held = state
                .tenants
                .get(tenant)
                .map_or(0, |counts| counts.sessions.connections);
            if limits.instance_connections.is_some_and(|n| state.sessions.connections >= n)
                || limits.tenant_connections.is_some_and(|n| held >= n)
            {
                return Err(ErrorCode::CapacityExceeded);
            }
            state.sessions.connections += 1;
            state
                .tenants
                .entry(tenant.clone())
                .or_default()
                .sessions
                .connections += 1;
            Ok(Arc::new(Slot {
                admission: self.clone(),
                tenant: tenant.clone(),
            }))
        })
        .inspect_err(|code| {
            tracing::debug!(component = "sessions", reason = ?code, "tenant capacity refusal")
        })
    }
}

impl Slot {
    /// Take a place for one more upstream WebSocket connection.
    pub(crate) fn connect(&self) -> Option<super::upstream::Place> {
        self.admission.upstream.claim(&self.tenant)
    }

    pub(crate) fn reserve(self: &Arc<Self>, bytes: usize) -> Result<Memory, ErrorCode> {
        let limits = &self.admission.session_limits;
        self.admission
            .update(|state| {
                let counts = state
                    .tenants
                    .get_mut(&self.tenant)
                    .ok_or(ErrorCode::AuthorityUnavailable)?;
                let within = |used: usize, limit: usize| {
                    used.checked_add(bytes).filter(|total| *total <= limit)
                };
                let (Some(tenant), Some(instance)) = (
                    within(counts.sessions.bytes, limits.tenant_bytes),
                    within(state.sessions.bytes, limits.instance_bytes),
                ) else {
                    return Err(ErrorCode::CapacityExceeded);
                };
                counts.sessions.bytes = tenant;
                state.sessions.bytes = instance;
                Ok(Memory {
                    slot: self.clone(),
                    bytes,
                })
            })
            .inspect_err(|code| {
                tracing::debug!(component = "session_bytes", reason = ?code,
                    "tenant capacity refusal")
            })
    }
}
