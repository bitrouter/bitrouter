//! Nested web search calls use the same durable task budget and authenticated model transport.
use std::sync::{Arc, Mutex};

use anyhow::{Result, ensure};
use async_trait::async_trait;
use serde_json::json;

use super::runtime::{Model, Runtime};
use super::server_tools::nested::{NestedOutcome, NestedRequest, NestedRunner};
use super::server_tools::toolset::ToolContext;
use super::state::Run;
use bitrouter_ai::types::{Content, GenerationParams, Message, Prompt, ProviderMetadata, Role};

pub(super) struct Budgeted<'a> {
    pub runtime: &'a Runtime,
    pub model: &'a dyn Model,
    pub run: Arc<Mutex<Run>>,
    pub scheduler: Arc<super::scheduler::Scheduler>,
    pub intents: Mutex<std::collections::BTreeSet<String>>,
}

impl Budgeted<'_> {
    async fn dispatch(&self, request: NestedRequest) -> Result<NestedOutcome> {
        use bitrouter_ai::conversion::protocol::OutboundAdapter;
        let _slot = self.scheduler.model_slot().await?;
        let prompt = Prompt {
            model: request.model.clone(),
            system: request.system,
            system_provider_metadata: ProviderMetadata::new(),
            messages: vec![Message::text(Role::User, request.user)],
            tools: request.tools,
            params: GenerationParams::default(),
            response_format: None,
            tool_choice: None,
            stream: false,
        };
        let mut body = bitrouter_ai::conversion::protocol::responses::ResponsesAdapter
            .render_request(&prompt)?;
        let id = uuid::Uuid::new_v4().to_string();
        body["store"] = json!(false);
        body["__orchestrator_request_id"] = json!(id);
        let context_managed = self
            .run
            .lock()
            .map_err(|_| anyhow::anyhow!("nested journal unavailable"))?
            .context
            .enabled;
        let admission = if context_managed {
            let admission = self.model.prepare(body.clone()).await?;
            ensure!(
                admission.input_tokens <= admission.safe_input,
                "compaction_context_limit_exceeded"
            );
            Some(admission)
        } else {
            None
        };
        {
            let mut run = self
                .run
                .lock()
                .map_err(|_| anyhow::anyhow!("nested journal unavailable"))?;
            ensure!(
                !run.recovery_required && run.model_calls < self.runtime.config.max_model_calls,
                "task model-call budget exhausted or recovery required"
            );
            run.model_calls += 1;
            self.intents
                .lock()
                .map_err(|_| anyhow::anyhow!("nested journal unavailable"))?
                .insert(id.clone());
            run.nested_intents
                .insert(id.clone(), json!({"model":request.model,"request_id":id,"admission":admission,"phase":"dispatch_intent"}));
            self.runtime.persist(&run)?;
        }
        let response = if let Some(admission) = admission {
            let outcome = self.model.send_prepared(body, admission, None).await;
            if outcome.certainty == crate::gateway::pipeline::compaction::Certainty::Unconfirmed {
                let mut run = self
                    .run
                    .lock()
                    .map_err(|_| anyhow::anyhow!("nested journal unavailable"))?;
                if let Some(intent) = run.nested_intents.get_mut(&id) {
                    intent["evidence"] = outcome.evidence;
                    intent["certainty"] = json!(outcome.certainty);
                }
                run.usage_known = false;
                self.runtime.persist(&run)?;
                anyhow::bail!("nested model completion requires recovery");
            }
            if outcome.certainty == crate::gateway::pipeline::compaction::Certainty::NotDispatched
                || outcome.response.is_err()
            {
                let mut run = self
                    .run
                    .lock()
                    .map_err(|_| anyhow::anyhow!("nested journal unavailable"))?;
                run.nested_intents.remove(&id);
                self.intents
                    .lock()
                    .map_err(|_| anyhow::anyhow!("nested journal unavailable"))?
                    .remove(&id);
                if outcome.certainty
                    == crate::gateway::pipeline::compaction::Certainty::NotDispatched
                {
                    run.model_calls = run.model_calls.saturating_sub(1);
                } else {
                    run.usage_known = false;
                }
                run.executions.push(json!({"request_id":id,"model":request.model,"evidence":outcome.evidence,"certainty":outcome.certainty}));
                self.runtime.persist(&run)?;
            }
            outcome.response?
        } else {
            self.model.generate(body).await?
        };
        {
            let mut run = self
                .run
                .lock()
                .map_err(|_| anyhow::anyhow!("nested journal unavailable"))?;
            run.nested_intents.remove(&id);
            self.intents
                .lock()
                .map_err(|_| anyhow::anyhow!("nested journal unavailable"))?
                .remove(&id);
            run.executions.push(json!({"request_id":id,"model":request.model,"evidence":response.get("__orchestrator_execution")}));
            let usage = &response["usage"];
            run.input_tokens = run
                .input_tokens
                .saturating_add(usage["input_tokens"].as_u64().unwrap_or(0));
            run.output_tokens = run
                .output_tokens
                .saturating_add(usage["output_tokens"].as_u64().unwrap_or(0));
            run.cached_tokens = run.cached_tokens.saturating_add(
                usage["input_tokens_details"]["cached_tokens"]
                    .as_u64()
                    .unwrap_or(0),
            );
            run.reasoning_tokens = run.reasoning_tokens.saturating_add(
                usage["output_tokens_details"]["reasoning_tokens"]
                    .as_u64()
                    .unwrap_or(0),
            );
            run.usage_known &= usage["input_tokens"].is_u64() && usage["output_tokens"].is_u64();
            if context_managed {
                run.usage_known &= super::compaction::usage(&response).is_ok();
                run.cache_write_tokens = run.cache_write_tokens.saturating_add(
                    usage["input_tokens_details"]["cache_write_tokens"]
                        .as_u64()
                        .unwrap_or(0),
                );
            }
            self.runtime.persist(&run)?;
        }
        ensure!(
            response["status"] == "completed",
            "nested model did not complete"
        );
        let result = bitrouter_ai::conversion::protocol::responses::ResponsesAdapter
            .parse_response(response)?;
        let text = result
            .content
            .iter()
            .filter_map(|part| match part {
                Content::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");
        Ok(NestedOutcome {
            model: request.model,
            text,
            usage: result.usage.unwrap_or_default(),
        })
    }
}

#[async_trait]
impl NestedRunner for Budgeted<'_> {
    async fn run(
        &self,
        request: NestedRequest,
        _ctx: &ToolContext,
    ) -> std::result::Result<NestedOutcome, String> {
        self.dispatch(request)
            .await
            .map_err(|error| error.to_string())
    }
}
