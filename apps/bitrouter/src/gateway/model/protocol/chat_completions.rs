//! Core HTTP transport and shared ChatCompletions codec adapter.

use super::Transport;
use crate::gateway::model::error::{ModelError, Result};
use crate::gateway::model::target::ModelTarget;
use async_trait::async_trait;
use bitrouter_ai::conversion::admission::ReportAdmission;
use bitrouter_ai::types::ApiProtocol;
use bitrouter_ai::types::Prompt;

/// vLLM and SGLang option for cumulative usage on every chunk.
const CONTINUOUS_USAGE: &str = "continuous_usage_stats";

/// Core adapter backed by the shared protocol library.
pub struct ChatCompletionsAdapter;
/// Provider HTTP transport, owned by Core.
pub struct ChatCompletionsTransport;

/// Snapshot the caller's preference before transforms, defaults and target
/// rendering. Named Executions do not install this HTTP presentation policy.
#[derive(Clone, Copy)]
pub(crate) struct StreamUsage {
    policy: crate::config::ChatStreamUsage,
    requested: Option<bool>,
    continuous: Option<bool>,
    had_options: bool,
}

impl StreamUsage {
    pub(crate) fn new(
        policy: crate::config::ChatStreamUsage,
        input: &crate::gateway::pipeline::types::PipelineInput,
    ) -> Self {
        let options = input
            .generation_prompt()
            .and_then(|p| p.params.chat_stream_options.as_ref());
        Self {
            policy,
            requested: options.and_then(|options| options.include_usage),
            continuous: options.and_then(|options| options.extra.get(CONTINUOUS_USAGE)?.as_bool()),
            had_options: options.is_some(),
        }
    }

    pub(crate) fn expose(&self) -> bool {
        match self.policy.exposure {
            crate::config::ChatUsageExposure::Always => true,
            crate::config::ChatUsageExposure::RespectClient => self.requested == Some(true),
            crate::config::ChatUsageExposure::Suppress => false,
        }
    }

    /// The shared codec requests usage by default. Adjust just that field
    /// after target compatibility, never recreating unsupported stream_options.
    pub(crate) fn apply_capture(&self, body: &mut serde_json::Value) {
        if self.policy.capture == crate::config::ChatUsageCapture::Force {
            return;
        }
        let Some(fields) = body.as_object_mut() else {
            return;
        };
        let Some(options) = fields
            .get_mut("stream_options")
            .and_then(serde_json::Value::as_object_mut)
        else {
            return;
        };
        // The target's setting extends a usage request, never creates one.
        if self.requested != Some(true) {
            match self.continuous {
                Some(continuous) => options.insert(CONTINUOUS_USAGE.into(), continuous.into()),
                None => options.remove(CONTINUOUS_USAGE),
            };
        }
        if let Some(requested) = self.requested {
            options.insert("include_usage".into(), requested.into());
        } else {
            options.remove("include_usage");
            if !self.had_options && options.is_empty() {
                fields.remove("stream_options");
            }
        }
    }
}

pub(crate) fn stream_encoder(
    request_id: &str,
    model: &str,
    emit_usage: bool,
) -> Box<dyn super::StreamEncoder> {
    Box::new(super::Encoder(
        bitrouter_ai::conversion::protocol::chat_completions::ChatCompletionsAdapter
            .stream_encoder_with_usage(request_id, model, emit_usage),
    ))
}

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
                if target.compatibility.chat_completions.reasoning_placeholder
                    && message.get("tool_calls").is_some()
                    && let Some(message) = message.as_object_mut()
                {
                    message
                        .entry("reasoning_content")
                        .or_insert_with(|| "".into());
                }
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
            if target.compatibility.chat_completions.continuous_usage_stats
                && let Some(options) = object
                    .get_mut("stream_options")
                    .and_then(serde_json::Value::as_object_mut)
            {
                options.insert(CONTINUOUS_USAGE.into(), true.into());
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
