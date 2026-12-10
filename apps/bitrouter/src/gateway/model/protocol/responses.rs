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

shared_adapter!(
    ResponsesAdapter,
    bitrouter_protocol::protocol::responses::ResponsesAdapter,
    fn render_request_with(
        &self,
        prompt: &bitrouter_ai::types::Prompt,
        _target: &ModelTarget,
        replay: &bitrouter_protocol::conversion::ReasoningReplay,
    ) -> Result<serde_json::Value> {
        bitrouter_protocol::protocol::responses::ResponsesAdapter
            .render_request_with(prompt, replay)
            .map_err(Into::into)
    },
    fn admission_with(
        &self,
        prompt: &bitrouter_ai::types::Prompt,
        replay: &bitrouter_protocol::conversion::ReasoningReplay,
    ) -> bitrouter_protocol::conversion_report::ConversionReport {
        bitrouter_protocol::conversion::request_admission_with(
            prompt,
            &ApiProtocol::Responses,
            replay,
        )
    }
);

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
