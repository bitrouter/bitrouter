//! Core HTTP transport and shared Responses codec adapter.

use super::Transport;
use crate::gateway::model::error::{ModelError, Result};
use crate::gateway::model::target::ModelTarget;
use async_trait::async_trait;
use bitrouter_ai::types::ApiProtocol;

/// Core adapter backed by the shared protocol library.
pub struct ResponsesAdapter;
/// Provider HTTP transport, owned by Core.
pub struct ResponsesTransport;

struct StatelessResponsesAdapter;

pub(crate) fn inbound_stateless() -> Box<dyn super::InboundAdapter> {
    Box::new(StatelessResponsesAdapter)
}

impl super::InboundAdapter for StatelessResponsesAdapter {
    fn parse_request(&self, body: serde_json::Value) -> Result<bitrouter_ai::types::Prompt> {
        super::InboundAdapter::parse_request(&ResponsesAdapter, body)
    }

    fn render_response(
        &self,
        result: &bitrouter_ai::types::GenerateResult,
        prompt: &bitrouter_ai::types::Prompt,
        request_id: &str,
    ) -> Result<serde_json::Value> {
        bitrouter_ai::conversion::protocol::responses::ResponsesAdapter
            .stateless_render_response(result, prompt, request_id)
            .map_err(Into::into)
    }

    fn stream_encoder(&self, request_id: &str, model: &str) -> Box<dyn super::StreamEncoder> {
        Box::new(super::Encoder(
            bitrouter_ai::conversion::protocol::responses::ResponsesAdapter
                .stateless_stream_encoder(request_id, model),
        ))
    }
}

shared_adapter!(
    ResponsesAdapter,
    bitrouter_ai::conversion::protocol::responses::ResponsesAdapter,
    fn render_request_for_target(
        &self,
        prompt: &bitrouter_ai::types::Prompt,
        target: &ModelTarget,
    ) -> Result<serde_json::Value> {
        use bitrouter_ai::conversion::admission::ReportAdmission;
        use bitrouter_ai::conversion::protocol::OutboundAdapter;
        crate::gateway::providers::native_agents::admission(prompt, target).require_admitted()?;
        let body = bitrouter_ai::conversion::protocol::responses::ResponsesAdapter
            .render_request(prompt)?;
        Ok(for_target(body, target))
    },
    fn render_request_with(
        &self,
        prompt: &bitrouter_ai::types::Prompt,
        target: &ModelTarget,
        replay: &bitrouter_ai::conversion::admission::ReasoningReplay,
    ) -> Result<serde_json::Value> {
        use bitrouter_ai::conversion::admission::ReportAdmission;
        crate::gateway::providers::native_agents::admission(prompt, target).require_admitted()?;
        let body = bitrouter_ai::conversion::protocol::responses::ResponsesAdapter
            .render_request_with(prompt, replay)?;
        Ok(for_target(body, target))
    },
    fn admission_with(
        &self,
        prompt: &bitrouter_ai::types::Prompt,
        replay: &bitrouter_ai::conversion::admission::ReasoningReplay,
    ) -> bitrouter_ai::conversion::conversion_report::ConversionReport {
        bitrouter_ai::conversion::admission::request_admission_with(
            prompt,
            &ApiProtocol::Responses,
            replay,
        )
    }
);

/// Open each replayed assistant turn that calls tools without any reasoning with
/// a blank `reasoning` item, if the target needs one. The one space is
/// deliberate: DeepSeek refuses an empty text.
fn for_target(mut body: serde_json::Value, target: &ModelTarget) -> serde_json::Value {
    if !target.compatibility.responses.reasoning_placeholder {
        return body;
    }
    let Some(items) = body["input"].as_array_mut() else {
        return body;
    };
    let mut held = Vec::with_capacity(items.len());
    let mut turn = Vec::new();
    for item in std::mem::take(items) {
        if from_assistant(&item) {
            turn.push(item);
        } else {
            hold_reasoning_place(&mut held, &mut turn);
            held.push(item);
        }
    }
    hold_reasoning_place(&mut held, &mut turn);
    *items = held;
    body
}

fn from_assistant(item: &serde_json::Value) -> bool {
    item["role"] == "assistant"
        || matches!(
            item["type"].as_str(),
            Some("reasoning" | "function_call" | "custom_tool_call")
        )
}

/// Move one assistant turn to `held`, behind a blank reasoning item if needed.
fn hold_reasoning_place(held: &mut Vec<serde_json::Value>, turn: &mut Vec<serde_json::Value>) {
    let calls = |item: &serde_json::Value| {
        matches!(
            item["type"].as_str(),
            Some("function_call" | "custom_tool_call")
        )
    };
    if turn.iter().any(calls) && !turn.iter().any(|item| item["type"] == "reasoning") {
        held.push(serde_json::json!({
            "type": "reasoning",
            "summary": [],
            "content": [{"type": "reasoning_text", "text": " "}],
        }));
    }
    held.append(turn);
}

#[async_trait]
impl Transport for ResponsesTransport {
    fn protocol(&self) -> ApiProtocol {
        ApiProtocol::Responses
    }

    fn endpoint_url(&self, target: &ModelTarget, _stream: bool) -> String {
        let base = target.api_base.as_str().trim_end_matches('/');
        format!("{base}/responses")
    }

    fn model_catalog_url(&self, target: &ModelTarget) -> Option<String> {
        Some(format!("{}/models", target.api_base.trim_end_matches('/')))
    }

    fn parse_model_catalog(&self, body: &serde_json::Value) -> Option<Vec<String>> {
        super::catalog_ids(body)
    }

    async fn authorise(
        &self,
        mut request: reqwest::Request,
        target: &ModelTarget,
    ) -> Result<reqwest::Request> {
        let key = target.api_key.as_str();
        let value = format!("Bearer {key}");
        let header = reqwest::header::HeaderValue::from_str(&value).map_err(|e| {
            ModelError::invalid_credential(format!("invalid api key for Authorization header: {e}"))
        })?;
        request
            .headers_mut()
            .insert(reqwest::header::AUTHORIZATION, header);
        Ok(request)
    }
}
