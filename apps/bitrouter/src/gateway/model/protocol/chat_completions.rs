//! Core HTTP transport and shared ChatCompletions codec adapter.

use super::Transport;
use crate::gateway::model::error::{ModelError, Result};
use crate::gateway::model::target::ModelTarget;
use async_trait::async_trait;
use bitrouter_ai::conversion::admission::ReportAdmission;
use bitrouter_ai::types::ApiProtocol;
use bitrouter_ai::types::Prompt;

/// Core adapter backed by the shared protocol library.
pub struct ChatCompletionsAdapter;
/// Provider HTTP transport, owned by Core.
pub struct ChatCompletionsTransport;

shared_adapter!(
    ChatCompletionsAdapter,
    bitrouter_ai::conversion::protocol::chat_completions::ChatCompletionsAdapter,
    fn admission_for_target(
        &self,
        prompt: &Prompt,
        target: &ModelTarget,
        _replay: &bitrouter_ai::conversion::admission::ReasoningReplay,
    ) -> bitrouter_ai::conversion::conversion_report::ConversionReport {
        bitrouter_ai::conversion::admission::chat_target_admission(
            prompt,
            &target.compatibility.chat_completions,
        )
    },
    fn render_request_for_target(
        &self,
        prompt: &Prompt,
        target: &ModelTarget,
    ) -> Result<serde_json::Value> {
        crate::gateway::providers::google_chat::admission(prompt, target).require_admitted()?;
        bitrouter_ai::conversion::admission::chat_target_admission(
            prompt,
            &target.compatibility.chat_completions,
        )
        .require_admitted()?;
        if target.compatibility.chat_completions.supports_store == Some(false)
            && prompt.params.store == Some(true)
        {
            return Err(ModelError::invalid_request(format!(
                "store: true is not supported by Chat Completions target {}/{}",
                target.provider_name, target.service_id
            )));
        }
        let mut prompt = prompt.clone();
        if let Some(field) = target.compatibility.chat_completions.token_limit_field {
            prompt.params.chat_token_limit_field = Some(field);
        }
        let mut rendered =
            bitrouter_ai::conversion::protocol::chat_completions::ChatCompletionsAdapter
                .render_request_with_compatibility(
                    &prompt,
                    &target.compatibility.chat_completions,
                )?;
        if let Some(messages) = rendered
            .get_mut("messages")
            .and_then(|value| value.as_array_mut())
        {
            for message in messages {
                if let Some(calls) = message
                    .get_mut("tool_calls")
                    .and_then(|value| value.as_array_mut())
                {
                    for call in calls {
                        if let Some(extra) = call
                            .get_mut("extra_content")
                            .and_then(|value| value.as_object_mut())
                        {
                            extra.remove("bitrouter");
                        }
                    }
                }
            }
        }
        if let Some(object) = rendered.as_object_mut() {
            if target.compatibility.chat_completions.supports_store == Some(false) {
                object.remove("store");
            }
            if target
                .compatibility
                .chat_completions
                .supports_stream_options
                == Some(false)
            {
                object.remove("stream_options");
            }
        }
        Ok(rendered)
    }
);

#[async_trait]
impl Transport for ChatCompletionsTransport {
    fn protocol(&self) -> ApiProtocol {
        ApiProtocol::ChatCompletions
    }

    fn endpoint_url(&self, target: &ModelTarget, _stream: bool) -> String {
        let base = target.api_base.as_str().trim_end_matches('/');
        format!("{base}/chat/completions")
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
