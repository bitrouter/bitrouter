//! Gateway-owned canonical request admission, observation and settlement.

use std::sync::{Arc, Mutex, OnceLock};

use crate::gateway::observability::event::PipelineEvent;
use anyhow::Result;
use async_trait::async_trait;
use bitrouter_ai::types::StreamPart;
use sea_orm::DatabaseConnection;
use serde::Serialize;

use super::inventory::{BeginResult, GatewayInventory, GatewayRequest};
use crate::auth::events::ApiPrincipalEstablished;
use crate::gateway::error::BitrouterError;
use crate::gateway::metering::replay::CanonicalRequestReplayRejected;
use crate::gateway::pipeline::context::{PipelineContext, StreamContext};
use crate::gateway::pipeline::hooks::{
    HookDecision, HopOutcome, ObserveHook, Phase, PreRequestHook, RequestOutcome,
};
use crate::gateway::pipeline::settlement::{SettlementContext, SettlementRecorder};
use crate::gateway::pipeline::types::RoutingTarget;
use crate::metering::recorder::MeteringSettlementEvent;
use crate::session_identity::RequestSessionContext;
use crate::storage::execution::{ExecutionHop, ExecutionOutcome, ExecutionSettlement};

#[derive(Debug, Serialize)]
pub(crate) struct GatewayRequestObserved {
    pub(crate) request: GatewayRequest,
    #[serde(skip)]
    hops: Arc<Mutex<Vec<ExecutionHop>>>,
}

impl PipelineEvent for GatewayRequestObserved {
    fn event_name(&self) -> &'static str {
        "gateway.request_observed"
    }
}

fn allocation(
    ctx: &PipelineContext,
) -> Option<Arc<crate::gateway::pipeline::types::AllocatedRequestId>> {
    ctx.extension::<crate::gateway::pipeline::types::AllocatedRequestId>()
        .filter(|origin| origin.id == ctx.request_id())
}

/// Protect the ordinary ledger even when a native client or embedding host
/// supplies an ID and authentication fails before route preparation.
pub(crate) struct RequestIdOrigin;
#[async_trait]
impl PreRequestHook for RequestIdOrigin {
    async fn revalidate_context(
        &self,
        ctx: &PipelineContext,
    ) -> crate::gateway::error::Result<HookDecision> {
        // Context reduction retains the admitted ID and delivery. Reading the
        // original proof neither consumes another allocation nor writes the ledger.
        let owned = match allocation(ctx) {
            Some(origin) => origin.belongs_to(ctx.delivery_attempt_id()),
            None => ctx
                .get_event::<GatewayRequestObserved>()
                .is_some_and(|event| event.request.request_id == ctx.request_id()),
        };
        if !owned {
            return Err(BitrouterError::bad_request(
                "context has no matching gateway request admission",
            ));
        }
        Ok(HookDecision::Allow)
    }

    async fn check(
        &self,
        ctx: &mut PipelineContext,
    ) -> crate::gateway::error::Result<HookDecision> {
        if let Some(origin) = allocation(ctx) {
            if !origin.claim(ctx.delivery_attempt_id()) {
                ctx.emit(CanonicalRequestReplayRejected);
                return Err(BitrouterError::bad_request(
                    "gateway request ID already dispatched",
                ));
            }
        } else {
            ctx.emit(crate::gateway::metering::replay::ClientRequestIdClaim);
            crate::gateway::pipeline::types::validate_client_request_id(ctx.request_id())?;
        }
        Ok(HookDecision::Allow)
    }
}

/// Request evidence independent of optional policy learning and capture workers.
#[derive(Clone)]
pub struct GatewayRequestTracker {
    inventory: GatewayInventory,
}

impl GatewayRequestTracker {
    pub fn new(db: DatabaseConnection) -> Self {
        Self {
            inventory: GatewayInventory::new(db),
        }
    }

    /// The inventory returned to local control retains this same budget cell.
    pub(crate) fn with_storage_budget(
        mut self,
        budget: Arc<OnceLock<crate::tenancy::storage::Budget>>,
    ) -> Self {
        self.inventory = self.inventory.with_storage_budget(budget);
        self
    }

    async fn admit(&self, ctx: &mut PipelineContext) -> Result<()> {
        let controller_tagged = ctx.headers().contains_key("x-bitrouter-controller-id");
        let allocated = allocation(ctx).is_some();
        if !controller_tagged && allocated {
            return Ok(());
        }
        if !allocated {
            ctx.emit(crate::gateway::metering::replay::ClientRequestIdClaim);
            crate::gateway::pipeline::types::validate_client_request_id(ctx.request_id())?;
        }
        let session = ctx.extension::<RequestSessionContext>();
        let controller = if controller_tagged {
            let Some(controller) = session
                .as_ref()
                .and_then(|session| session.claimed_controller_instance_id.as_deref())
            else {
                ctx.emit(CanonicalRequestReplayRejected);
                return Err(BitrouterError::bad_request("invalid gateway controller ID").into());
            };
            controller
        } else {
            "http"
        };
        let principal = if ctx.caller().is_local() {
            "local".to_owned()
        } else if let Some(auth) = ctx.get_event::<ApiPrincipalEstablished>() {
            auth.route_scope_id.clone()
        } else {
            ctx.emit(CanonicalRequestReplayRejected);
            anyhow::bail!("request lacks an authenticated gateway principal");
        };
        // Counting authenticates the same caller/controller but is not an
        // inference execution and must not consume its durable request ID.
        if crate::gateway::pipeline::compaction::inspection(ctx) {
            return Ok(());
        }
        let observed = match self
            .inventory
            .begin(&principal, controller, ctx.request_id())
            .await
        {
            Err(error) => {
                // An unconfirmed admission must never settle over a prior paid attempt.
                ctx.emit(CanonicalRequestReplayRejected);
                return Err(error);
            }
            Ok(BeginResult::Tracked(request)) => *request,
            Ok(BeginResult::Duplicate) => {
                ctx.emit(CanonicalRequestReplayRejected);
                return Err(BitrouterError::bad_request(
                    "gateway request ID already has an execution record",
                )
                .into());
            }
        };
        // Publish the admitted attempt before routing so failures can retain
        // the same durable identity through settlement.
        ctx.emit(GatewayRequestObserved {
            request: observed,
            hops: Arc::new(Mutex::new(Vec::new())),
        });
        Ok(())
    }
}

pub(super) fn internal(error: anyhow::Error) -> BitrouterError {
    if let Some(error) = error.downcast_ref::<BitrouterError>() {
        return error.clone();
    }
    tracing::warn!(%error, "canonical evolution operation failed");
    BitrouterError::internal("canonical evolution state could not be verified")
}

#[async_trait]
impl PreRequestHook for GatewayRequestTracker {
    async fn revalidate_context(
        &self,
        _ctx: &PipelineContext,
    ) -> crate::gateway::error::Result<HookDecision> {
        // Authorized history removal keeps the request identity and metadata
        // fixed. Reuse its inventory observation; admitting again would reject
        // this same execution as a replay. Live policy fences belong to their
        // original preparation/route hooks and are revalidated separately.
        Ok(HookDecision::Allow)
    }

    async fn check(
        &self,
        ctx: &mut PipelineContext,
    ) -> crate::gateway::error::Result<HookDecision> {
        self.admit(ctx).await.map_err(internal)?;
        Ok(HookDecision::Allow)
    }
}

#[async_trait]
impl ObserveHook for GatewayRequestTracker {
    async fn after_phase(&self, _phase: Phase, _ctx: &PipelineContext) {}
    async fn on_stream_part(&self, _ctx: &StreamContext, _part: &StreamPart) {}
    async fn on_request_end(&self, ctx: &PipelineContext, outcome: &RequestOutcome) {
        let Some(bound) = ctx.get_event::<GatewayRequestObserved>() else {
            return;
        };
        let outcome = match outcome {
            RequestOutcome::Completed => ExecutionOutcome::Completed,
            RequestOutcome::Failed(error) => {
                tracing::debug!(request_id = ctx.request_id(), error_kind = ?error.kind(), "model request failed");
                ExecutionOutcome::Failed
            }
            RequestOutcome::ClientDisconnected => ExecutionOutcome::ClientDisconnected,
        };
        let save = self.inventory.terminal(&bound.request, outcome).await;
        if let Err(error) = save {
            tracing::warn!(%error, "canonical execution terminal was not persisted");
        }
    }

    async fn on_hop_start(&self, ctx: &PipelineContext, target: &RoutingTarget) {
        if let Some(bound) = ctx.get_event::<GatewayRequestObserved>() {
            let mut hops = match bound.hops.lock() {
                Ok(hops) => hops,
                Err(poisoned) => poisoned.into_inner(),
            };
            hops.push(ExecutionHop {
                provider: target.provider_name.clone(),
                model: target.service_id.clone(),
                account: target.account_label.clone(),
                protocol: target.api_protocol.as_str().into(),
                status: "attempting".into(),
                error_code: None,
            });
        }
    }

    async fn on_hop_end(
        &self,
        ctx: &PipelineContext,
        _target: &RoutingTarget,
        outcome: HopOutcome<'_>,
    ) {
        if let Some(bound) = ctx.get_event::<GatewayRequestObserved>() {
            let mut hops = match bound.hops.lock() {
                Ok(hops) => hops,
                Err(poisoned) => poisoned.into_inner(),
            };
            if let Some(hop) = hops.last_mut() {
                let (status, error) = match outcome {
                    HopOutcome::Generated(_) => ("completed", None),
                    HopOutcome::StreamStarted => ("stream_started", None),
                    HopOutcome::Failed(error) => ("failed", Some(error.error_code().into())),
                };
                hop.status = status.into();
                hop.error_code = error;
            }
        }
    }
}

#[async_trait]
impl SettlementRecorder for GatewayRequestTracker {
    async fn record(&self, ctx: &mut SettlementContext) -> crate::gateway::error::Result<()> {
        let Some(bound) = ctx.get_event::<GatewayRequestObserved>() else {
            return Ok(());
        };
        let mut hops = match bound.hops.lock() {
            Ok(hops) => hops.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        };
        let metered = ctx
            .get_event::<MeteringSettlementEvent>()
            .filter(|m| m.request_id == ctx.request_id);
        let final_cost = metered.and_then(|m| m.cost_micro_usd);
        if let Some(hop) = hops.last_mut().filter(|hop| hop.status == "stream_started") {
            hop.status = if ctx.error.is_some() {
                "failed"
            } else if ctx.finish_reason.is_some() {
                "completed"
            } else {
                "incomplete"
            }
            .into();
            hop.error_code = ctx.error.as_ref().map(|error| error.error_code().into());
        }
        let total_cost = if hops.is_empty() && ctx.error.is_some() {
            Some(0)
        } else if hops.len() == 1
            && ctx.usage_origin == bitrouter_ai::types::UsageOrigin::ProviderReported
        {
            final_cost
        } else {
            None
        };
        let settlement = ExecutionSettlement {
            settled_at: chrono::Utc::now().to_rfc3339(),
            hops,
            final_model: ctx.model_id.clone(),
            final_provider: ctx.provider_id.clone(),
            error_code: ctx.error.as_ref().map(|error| error.error_code().into()),
            duration_ms: ctx.request_duration_ms,
            outcome: None,
            final_metered_cost_micro_usd: final_cost,
            total_cost_micro_usd: total_cost,
        };
        let save = self.inventory.settle(&bound.request, settlement).await;
        save.map_err(internal)
    }
}

#[cfg(test)]
mod tests;
