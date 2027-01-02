//! `PolicyHook` — a `language_model::PreRequestHook` enforcing per-API-key
//! policy: model allow/deny, spend ceiling, expiry, tool-access rules,
//! request-rate limits.
//!
//! The caller's `policy_id` is read from the auth module's `PipelineContext`
//! metadata (not by importing the auth crate's event type). Spend and rate
//! are read from the sibling [`crate::metering::MeteringStore`] — a direct
//! concrete-type call, no SDK trait in between.

use std::sync::Arc;

use async_trait::async_trait;

use crate::config::routing_table::ConfigRoutingTable;
use crate::gateway::error::Result;
use crate::gateway::extensions::plugin::PluginId;
use crate::gateway::pipeline::context::PipelineContext;
use crate::gateway::pipeline::hooks::DenyReason;
use crate::gateway::pipeline::hooks::HookDecision;
use crate::gateway::pipeline::hooks::PreRequestHook;

use crate::metering::{MeteringStore, TimeWindow};
use crate::policy::policy::PolicyViolation;
use crate::policy::store::PolicyStore;

/// Enforces per-API-key policy at Stage 1.
pub struct PolicyHook {
    store: Arc<PolicyStore>,
    /// Optional — without a [`MeteringStore`], spend / rate ceilings cannot
    /// be enforced (model allow/deny, expiry, and tool-access checks still
    /// are).
    metering: Option<MeteringStore>,
    /// Live aliases and provider inventories. Without a routing table, a name
    /// matches only itself.
    routing: Option<Arc<ConfigRoutingTable>>,
}

impl PolicyHook {
    /// Build a `PolicyHook` over a policy store, optionally with a metering
    /// store for spend + rate enforcement.
    pub fn new(store: Arc<PolicyStore>, metering: Option<MeteringStore>) -> Self {
        Self {
            store,
            metering,
            routing: None,
        }
    }

    /// Recognize the other names that this table currently routes to a model.
    pub(crate) fn with_routing(mut self, routing: Arc<ConfigRoutingTable>) -> Self {
        self.routing = Some(routing);
        self
    }

    /// Read the caller's `policy_id` from the auth module's context metadata.
    fn policy_id(ctx: &PipelineContext) -> Option<String> {
        ctx.get_metadata(&PluginId::new("bitrouter-auth"))
            .and_then(|m| m.get("policy_id"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    }
}

impl PolicyHook {
    async fn evaluate(
        &self,
        ctx: &PipelineContext,
        model: &str,
        include_usage: bool,
    ) -> Result<HookDecision> {
        let policy_id = Self::policy_id(ctx);
        // No policy bound → no constraints (the combination is permissive).
        let ids: Vec<&str> = policy_id.as_deref().into_iter().collect();
        let Some(effective) = self.store.effective_for(&ids) else {
            tracing::warn!(
                ?policy_id,
                "denied a request: the access policy bound to its key is not loaded"
            );
            return Ok(HookDecision::Deny(DenyReason::Forbidden(
                "the access policy bound to this API key is not loaded".to_string(),
            )));
        };

        // 1. model allow / deny
        let aliases = self
            .routing
            .as_ref()
            .map(|table| table.model_aliases())
            .unwrap_or_default();
        if let Err(violation) = effective.check_model(model, &aliases) {
            return Ok(HookDecision::Deny(DenyReason::Forbidden(
                violation.to_string(),
            )));
        }

        // A denied model stays denied under every name that reaches it.
        if effective.has_denied_models()
            && let Some(table) = &self.routing
            && table
                .reachable_names(model)
                .iter()
                .any(|name| effective.denies(name, &aliases))
        {
            return Ok(HookDecision::Deny(DenyReason::Forbidden(
                PolicyViolation::ModelNotAllowed(model.to_string()).to_string(),
            )));
        }

        // 2. hard expiry
        if let Err(violation) = effective.check_expiry(chrono::Utc::now()) {
            return Ok(HookDecision::Deny(DenyReason::Forbidden(
                violation.to_string(),
            )));
        }

        // 3. tool-access rules — checked against the request's declared tools
        if effective.has_tool_restriction() {
            let tools = ctx
                .generation_prompt()
                .into_iter()
                .flat_map(|prompt| &prompt.tools)
                .map(|tool| tool.name());
            if let Err(violation) = effective.check_tools(tools) {
                return Ok(HookDecision::Deny(DenyReason::Forbidden(
                    violation.to_string(),
                )));
            }
        }

        // Counts retain model, expiry and tool restrictions but do not create
        // inference usage or depend on inference spend/rate admission.
        if !include_usage {
            return Ok(HookDecision::Allow);
        }

        // 4. spend ceiling — only enforceable with a MeteringStore
        if effective.max_spend_micro_usd.is_some()
            && let Some(metering) = &self.metering
        {
            let Some(spent) = metering
                .get_enforceable_spend(ctx.caller().api_key_id(), TimeWindow::ThisMonth)
                .await?
            else {
                return Ok(HookDecision::Deny(DenyReason::Forbidden(
                    "spend ceiling cannot be evaluated: prior charge evidence is incomplete"
                        .to_string(),
                )));
            };
            if let Err(violation) = effective.check_spend(spent) {
                return Ok(HookDecision::Deny(DenyReason::Forbidden(
                    violation.to_string(),
                )));
            }
        }

        // 5. request-rate ceiling — also reads the MeteringStore. A rate
        //    violation maps to 429 (RateLimited) rather than 403, with a
        //    Retry-After hint.
        if effective.max_requests_per_minute.is_some()
            && let Some(metering) = &self.metering
        {
            let rate = metering.get_rate(ctx.caller().api_key_id()).await?;
            let observed = rate.requests_per_minute.round().max(0.0) as u32;
            if let Err(violation) = effective.check_rate(observed) {
                tracing::debug!(%violation, "policy rate limit hit");
                return Ok(HookDecision::Deny(DenyReason::RateLimited {
                    retry_after: Some(60),
                }));
            }
        }

        Ok(HookDecision::Allow)
    }

    pub(crate) async fn check_input_count(&self, ctx: &PipelineContext) -> Result<HookDecision> {
        self.evaluate(ctx, ctx.model(), false).await
    }
}

struct FrozenPolicyBinding {
    model: String,
    policy_id: Option<String>,
}

#[async_trait]
impl PreRequestHook for PolicyHook {
    async fn check(&self, ctx: &mut PipelineContext) -> Result<HookDecision> {
        let binding = FrozenPolicyBinding {
            model: ctx.model().into(),
            policy_id: Self::policy_id(ctx),
        };
        let result = self.evaluate(ctx, &binding.model, true).await?;
        if matches!(&result, HookDecision::Allow) {
            ctx.insert_extension(Arc::new(binding));
        }
        Ok(result)
    }

    async fn revalidate_context(&self, ctx: &PipelineContext) -> Result<HookDecision> {
        let binding = ctx.extension::<FrozenPolicyBinding>().ok_or_else(|| {
            crate::gateway::error::BitrouterError::bad_request(
                "policy revalidation lost its ingress binding",
            )
        })?;
        if binding.policy_id != Self::policy_id(ctx) {
            return Err(crate::gateway::error::BitrouterError::bad_request(
                "policy binding changed after admission",
            ));
        }
        // Stage 1 checks the normalized selector, not the later policy-selected
        // model. Preserve that contract while rechecking live policy and spend.
        self.evaluate(ctx, &binding.model, true).await
    }
}

#[cfg(test)]
mod input_count_tests {
    use super::*;
    use crate::gateway::{caller::CallerContext, pipeline::types::PipelineRequest};
    use crate::policy::Policy;

    #[tokio::test]
    async fn input_counts_enforce_model_rules_without_inference_spend_or_rate_reads() -> Result<()>
    {
        let store = Arc::new(PolicyStore::from_policies([Policy {
            id: "count-policy".into(),
            allowed_models: Some(vec!["allowed".into()]),
            max_spend_micro_usd: Some(0),
            max_requests_per_minute: Some(0),
            ..Default::default()
        }]));
        let hook = PolicyHook::new(
            store,
            Some(MeteringStore::new(
                sea_orm::DatabaseConnection::Disconnected,
            )),
        );
        let mut ctx = PipelineContext::new(PipelineRequest::new(
            "allowed",
            CallerContext::local(),
            crate::gateway::input_tokens::parse(
                serde_json::json!({"model":"allowed", "input":"hello"}),
            )?
            .1,
        ));
        ctx.set_metadata(
            &PluginId::new("bitrouter-auth"),
            serde_json::json!({"policy_id":"count-policy"}),
        );
        assert!(matches!(
            hook.check_input_count(&ctx).await?,
            HookDecision::Allow
        ));
        ctx.set_model("denied");
        assert!(matches!(
            hook.check_input_count(&ctx).await?,
            HookDecision::Deny(_)
        ));
        Ok(())
    }
}
