//! Upstream WebSocket connections of tenant sessions.
//!
//! An idle connection only makes its session's next turn faster, so a new one
//! may close the least recently used. A connection carrying a turn is never
//! closed for another. Without a free place, a turn uses HTTP.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use bitrouter_ai::tenancy::identity::TenantId;
use tokio_util::sync::CancellationToken;

/// Every open connection of the instance.
pub(super) struct Connections {
    tenant_limit: Option<usize>,
    instance_limit: Option<usize>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Orders connections by when they opened or last became idle.
    clock: u64,
    open: BTreeMap<u64, Open>,
}

struct Open {
    tenant: TenantId,
    idle_since: Option<u64>,
    evicted: CancellationToken,
}

impl State {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    /// Close the least recently used idle connection, of one tenant or of all.
    fn evict(&mut self, tenant: Option<&TenantId>) -> bool {
        let oldest = self
            .open
            .iter()
            .filter(|(_, open)| tenant.is_none_or(|tenant| open.tenant == *tenant))
            .filter_map(|(id, open)| Some((open.idle_since?, *id)))
            .min();
        let Some(open) = oldest.and_then(|(_, id)| self.open.remove(&id)) else {
            return false;
        };
        open.evicted.cancel();
        true
    }
}

impl Connections {
    pub(super) fn new(limits: &crate::config::tenancy::capacity::Sessions) -> Arc<Self> {
        Arc::new(Self {
            tenant_limit: limits.tenant_upstream_connections,
            instance_limit: limits.instance_upstream_connections,
            state: Mutex::default(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Take a place for a connection that is about to open and carry a turn.
    pub(super) fn claim(self: &Arc<Self>, tenant: &TenantId) -> Option<Place> {
        let mut state = self.state();
        let held = state.open.values().filter(|open| open.tenant == *tenant);
        if self.tenant_limit.is_some_and(|n| held.count() >= n) && !state.evict(Some(tenant)) {
            return None;
        }
        if self.instance_limit.is_some_and(|n| state.open.len() >= n) && !state.evict(None) {
            return None;
        }
        let id = state.tick();
        let evicted = CancellationToken::new();
        state.open.insert(
            id,
            Open {
                tenant: tenant.clone(),
                idle_since: None,
                evicted: evicted.clone(),
            },
        );
        Some(Place {
            connections: self.clone(),
            id,
            evicted,
        })
    }
}

/// One connection's place. The connection's owner and its I/O task each hold a
/// clone. Dropping either frees the place, because the connection ends with it.
#[derive(Clone)]
pub(crate) struct Place {
    connections: Arc<Connections>,
    id: u64,
    evicted: CancellationToken,
}

impl Place {
    /// Allow a new connection to replace this one until it resumes.
    pub(crate) fn idle(&self) {
        let mut state = self.connections.state();
        let now = state.tick();
        if let Some(open) = state.open.get_mut(&self.id) {
            open.idle_since = Some(now);
        }
    }

    /// Protect the connection for its next turn, unless it already lost its place.
    pub(crate) fn resume(&self) -> bool {
        match self.connections.state().open.get_mut(&self.id) {
            Some(open) => {
                open.idle_since = None;
                true
            }
            None => false,
        }
    }

    /// Wait until the connection has to close for another.
    pub(crate) async fn evicted(&self) {
        self.evicted.cancelled().await;
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        self.connections.state().open.remove(&self.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Context, Result, ensure};

    #[test]
    fn idle_connections_make_room_in_least_recently_used_order() -> Result<()> {
        let connections = Connections::new(&crate::config::tenancy::capacity::Sessions {
            tenant_upstream_connections: Some(2),
            instance_upstream_connections: Some(3),
            ..Default::default()
        });
        let (one, two): (TenantId, TenantId) = ("one".try_into()?, "two".try_into()?);
        let first = connections.claim(&one).context("first")?;
        let second = connections.claim(&one).context("second")?;
        // Neither carries a finished turn, so neither may be closed.
        ensure!(connections.claim(&one).is_none());

        first.idle();
        second.idle();
        ensure!(first.resume());
        first.idle();
        let third = connections.claim(&one).context("third")?;
        ensure!(second.evicted.is_cancelled() && !second.resume());
        ensure!(!first.evicted.is_cancelled());

        // Another tenant may use the instance's last place, then replace an
        // idle connection of any tenant, but never a busy one.
        let other = connections.claim(&two).context("other")?;
        ensure!(connections.claim(&two).is_some());
        ensure!(first.evicted.is_cancelled());
        let last = connections.claim(&two).context("released place")?;
        ensure!(connections.claim(&"three".try_into()?).is_none());
        ensure!(third.resume() && other.resume());

        // Either clone frees the place.
        drop(last.clone());
        ensure!(!last.resume() && connections.claim(&two).is_some());
        Ok(())
    }
}
