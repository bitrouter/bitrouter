//! Startup resource budgets, independent of persistent directory cardinality.

use anyhow::{Result, ensure};
use serde::Deserialize;
use std::time::{Duration, Instant};

/// Process budgets. Omitted optional counts impose no concurrency cap.
/// Effective values are traced at startup; the existing receipt-latency telemetry
/// opt-in also exports numeric cache/routing usage and cached volume observations.
/// These are accounting estimates, not measured RSS or an allocation guarantee.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct CapacityConfig {
    pub execution: Execution,
    pub ingress: Ingress,
    pub management: Management,
    pub caches: Caches,
    pub authority_views: AuthorityViews,
    pub routing: Routing,
    pub receipts: Receipts,
    pub transport: Transport,
    pub sessions: Sessions,
}

/// Active owners retain their slot through required cleanup, including disconnects.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Execution {
    pub instance_active: Option<usize>,
    pub tenant_active: Option<usize>,
    /// Zero disables waiting; it never means an unbounded queue.
    pub instance_queue: usize,
    /// Request limits and the instance queue can further narrow this value.
    pub tenant_queue: usize,
    pub queue_wait_ms: u64,
}

impl Default for Execution {
    fn default() -> Self {
        Self {
            instance_active: None,
            tenant_active: None,
            instance_queue: 256,
            tenant_queue: 32,
            queue_wait_ms: 5_000,
        }
    }
}

/// Aggregate upload ownership, separate from the fixed protocol body ceiling.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Ingress {
    pub requests: Option<usize>,
    pub bytes: usize,
}

impl Default for Ingress {
    fn default() -> Self {
        Self {
            requests: None,
            bytes: 64 * 1024 * 1024,
        }
    }
}

/// Bounded management work; safety has a distinct queue from ordinary requests.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Management {
    pub queue: usize,
    pub safety_queue: usize,
    pub reads: usize,
}

impl Default for Management {
    fn default() -> Self {
        Self {
            queue: 16,
            safety_queue: 8,
            reads: 8,
        }
    }
}

/// Immutable caches charge both metadata and pinned value allocations.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Caches {
    pub execution_entries: usize,
    pub execution_bytes: usize,
    pub credential_entries: usize,
    pub credential_bytes: usize,
}

impl Default for Caches {
    fn default() -> Self {
        Self {
            execution_entries: 64,
            execution_bytes: 128 * 1024 * 1024,
            credential_entries: 256,
            credential_bytes: 8 * 1024 * 1024,
        }
    }
}

/// Authorization views loaded on demand; directory entries are not preallocated.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct AuthorityViews {
    /// Optional live-view count. Each active execution can own a distinct view.
    pub entries: Option<usize>,
    /// One third holds leased and optionally retained facts; two thirds cover
    /// staged replacements and construction overlap. Allocation is lazy.
    pub bytes: usize,
}

impl Default for AuthorityViews {
    fn default() -> Self {
        Self {
            entries: None,
            bytes: 64 * 1024 * 1024,
        }
    }
}

/// Retained routing windows and health state; active send ownership is derived.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Routing {
    pub entries: usize,
    pub bytes: usize,
}

impl Default for Routing {
    fn default() -> Self {
        Self {
            entries: 2048,
            bytes: 64 * 1024 * 1024,
        }
    }
}

/// Admission policy does not invalidate retained evidence on restart.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Receipts {
    pub high_water_bytes: u64,
    pub admission_free_bytes: u64,
    pub maintenance_free_bytes: u64,
    pub unknown_instance: Option<usize>,
    pub unknown_tenant: Option<usize>,
}

impl Default for Receipts {
    fn default() -> Self {
        Self {
            high_water_bytes: 8 * 1024 * 1024 * 1024,
            admission_free_bytes: 768 * 1024 * 1024,
            maintenance_free_bytes: 256 * 1024 * 1024,
            unknown_instance: None,
            unknown_tenant: None,
        }
    }
}

/// Connections are owned before parsing; request slots share the ingress budget.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Transport {
    pub connections: Option<usize>,
    pub header_timeout_ms: u64,
}

impl Default for Transport {
    fn default() -> Self {
        Self {
            connections: None,
            header_timeout_ms: 30_000,
        }
    }
}

/// Responses WebSocket sessions. Each also occupies one transport connection.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Sessions {
    pub instance_connections: Option<usize>,
    pub tenant_connections: Option<usize>,
    /// Queued events, running context and retained responses of all sessions.
    pub instance_bytes: usize,
    pub tenant_bytes: usize,
    /// Upstream WebSocket connections opened for these sessions. At a limit,
    /// the least recently used idle one closes; without one, turns use HTTP.
    pub instance_upstream_connections: Option<usize>,
    pub tenant_upstream_connections: Option<usize>,
}

impl Default for Sessions {
    fn default() -> Self {
        Self {
            instance_connections: None,
            tenant_connections: None,
            instance_bytes: 1024 * 1024 * 1024,
            tenant_bytes: 256 * 1024 * 1024,
            instance_upstream_connections: None,
            tenant_upstream_connections: None,
        }
    }
}

impl CapacityConfig {
    /// Validate representation and budget relationships without allocating owners.
    pub(crate) fn validate(&self) -> Result<()> {
        for (name, value) in [
            ("execution.instance_active", self.execution.instance_active),
            ("execution.tenant_active", self.execution.tenant_active),
            ("ingress.requests", self.ingress.requests),
            ("authority_views.entries", self.authority_views.entries),
            ("transport.connections", self.transport.connections),
            ("receipts.unknown_instance", self.receipts.unknown_instance),
            ("receipts.unknown_tenant", self.receipts.unknown_tenant),
            (
                "sessions.instance_connections",
                self.sessions.instance_connections,
            ),
            (
                "sessions.tenant_connections",
                self.sessions.tenant_connections,
            ),
            (
                "sessions.instance_upstream_connections",
                self.sessions.instance_upstream_connections,
            ),
            (
                "sessions.tenant_upstream_connections",
                self.sessions.tenant_upstream_connections,
            ),
        ] {
            ensure!(
                value.is_none_or(|n| n > 0 && n <= tokio::sync::Semaphore::MAX_PERMITS),
                "tenancy.capacity.{name} exceeds the runtime permit range"
            );
        }
        for (name, value, zero) in [
            (
                "execution.instance_queue",
                self.execution.instance_queue,
                true,
            ),
            ("execution.tenant_queue", self.execution.tenant_queue, true),
            ("management.queue", self.management.queue, false),
            (
                "management.safety_queue",
                self.management.safety_queue,
                false,
            ),
            ("management.reads", self.management.reads, false),
        ] {
            // Tokio constructors panic above this representational limit.
            // https://docs.rs/tokio/latest/tokio/sync/struct.Semaphore.html#associatedconstant.MAX_PERMITS
            ensure!(
                (zero || value > 0) && value <= tokio::sync::Semaphore::MAX_PERMITS,
                "tenancy.capacity.{name} exceeds the runtime permit range"
            );
        }
        for (name, value) in [
            ("ingress.bytes", self.ingress.bytes),
            ("caches.execution_entries", self.caches.execution_entries),
            ("caches.execution_bytes", self.caches.execution_bytes),
            ("caches.credential_entries", self.caches.credential_entries),
            ("caches.credential_bytes", self.caches.credential_bytes),
            ("authority_views.bytes", self.authority_views.bytes),
            ("routing.entries", self.routing.entries),
            ("routing.bytes", self.routing.bytes),
            ("sessions.instance_bytes", self.sessions.instance_bytes),
            ("sessions.tenant_bytes", self.sessions.tenant_bytes),
        ] {
            ensure!(
                value > 0 && value <= isize::MAX as usize,
                "tenancy.capacity.{name} exceeds the addressable range"
            );
        }
        ensure!(
            self.execution
                .tenant_active
                .zip(self.execution.instance_active)
                .is_none_or(|(tenant, instance)| tenant <= instance)
                && self.execution.tenant_queue <= self.execution.instance_queue,
            "tenancy.capacity tenant execution budgets exceed instance budgets"
        );
        ensure!(
            self.receipts
                .unknown_tenant
                .zip(self.receipts.unknown_instance)
                .is_none_or(|(tenant, instance)| tenant <= instance),
            "tenancy.capacity.receipts unknown tenant budget exceeds instance budget"
        );
        ensure!(
            self.sessions
                .tenant_connections
                .zip(self.sessions.instance_connections)
                .is_none_or(|(tenant, instance)| tenant <= instance)
                && self.sessions.tenant_bytes <= self.sessions.instance_bytes
                && self
                    .sessions
                    .tenant_upstream_connections
                    .zip(self.sessions.instance_upstream_connections)
                    .is_none_or(|(tenant, instance)| tenant <= instance),
            "tenancy.capacity.sessions tenant budgets exceed instance budgets"
        );
        ensure!(
            self.receipts.high_water_bytes > 0
                && self.receipts.high_water_bytes <= i64::MAX as u64
                && self.receipts.maintenance_free_bytes > 0
                && self.receipts.admission_free_bytes > self.receipts.maintenance_free_bytes
                && self.receipts.admission_free_bytes <= i64::MAX as u64,
            "tenancy.capacity.receipts has invalid disk budgets"
        );
        for (name, millis) in [
            ("execution.queue_wait_ms", self.execution.queue_wait_ms),
            (
                "transport.header_timeout_ms",
                self.transport.header_timeout_ms,
            ),
        ] {
            ensure!(
                millis > 0
                    && Instant::now()
                        .checked_add(Duration::from_millis(millis))
                        .is_some(),
                "tenancy.capacity.{name} exceeds the host clock range"
            );
        }
        // Validate aggregate owner bookkeeping before any channel is constructed.
        self.execution
            .instance_active
            .unwrap_or_default()
            .checked_add(self.execution.instance_queue)
            .and_then(|n| n.checked_add(self.management.reads))
            .and_then(|n| n.checked_mul(std::mem::size_of::<usize>()))
            .filter(|n| *n <= isize::MAX as usize)
            .ok_or_else(|| anyhow::anyhow!("tenancy.capacity aggregate owner budget overflows"))?;
        self.caches
            .execution_bytes
            .checked_add(self.caches.credential_bytes)
            .and_then(|n| n.checked_add(self.authority_views.bytes))
            .and_then(|n| n.checked_add(self.routing.bytes))
            .and_then(|n| n.checked_add(self.ingress.bytes))
            .and_then(|n| n.checked_add(self.sessions.instance_bytes))
            .filter(|n| *n <= isize::MAX as usize)
            .ok_or_else(|| anyhow::anyhow!("tenancy.capacity aggregate memory budget overflows"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
