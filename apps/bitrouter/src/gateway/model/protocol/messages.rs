//! Core HTTP transport and shared Messages codec adapter.

pub(crate) mod version;

use super::Transport;
use crate::gateway::model::error::{ModelError, Result};
use crate::gateway::model::target::{AuthScheme, ModelTarget};
use async_trait::async_trait;
use bitrouter_ai::types::ApiProtocol;

/// Core adapter backed by the shared protocol library.
pub struct MessagesAdapter;
/// Provider HTTP transport, owned by Core.
pub struct MessagesTransport;

shared_adapter!(
    MessagesAdapter,
    bitrouter_ai::conversion::protocol::messages::MessagesAdapter,
    fn render_request_for_target(
        &self,
        prompt: &bitrouter_ai::types::Prompt,
        target: &ModelTarget,
    ) -> Result<serde_json::Value> {
        use bitrouter_ai::conversion::protocol::OutboundAdapter;
        crate::gateway::providers::native_agents::admission(prompt, target).require_admitted()?;
        let mut body = dialect_for_target(target).render_request(prompt)?;
        if target.compatibility.messages.reasoning_placeholder {
            hold_thinking_places(&mut body);
        }
        Ok(body)
    }
);

/// Open each replayed assistant turn that calls tools without any thinking with
/// an empty `thinking` block.
fn hold_thinking_places(body: &mut serde_json::Value) {
    let messages = body["messages"].as_array_mut().into_iter().flatten();
    for message in messages.filter(|message| message["role"] == "assistant") {
        let Some(blocks) = message["content"].as_array_mut() else {
            continue;
        };
        if blocks.iter().any(|block| block["type"] == "tool_use")
            && !blocks.iter().any(|block| {
                matches!(
                    block["type"].as_str(),
                    Some("thinking" | "redacted_thinking")
                )
            })
        {
            blocks.insert(
                0,
                serde_json::json!({"type": "thinking", "thinking": "", "signature": ""}),
            );
        }
    }
}

use bitrouter_ai::conversion::admission::ReportAdmission;
use bitrouter_ai::conversion::protocol::messages::MessagesDialect;

fn dialect_for_target(target: &ModelTarget) -> MessagesDialect {
    if target.compatibility.messages.unsigned_thinking {
        MessagesDialect::Deepseek
    } else {
        MessagesDialect::Anthropic
    }
}

/// Explicit representation selected by Core; not caller-supplied authority.
pub(crate) fn inbound_for_dialect(dialect: MessagesDialect) -> Box<dyn super::InboundAdapter> {
    Box::new(dialect)
}

impl super::InboundAdapter for MessagesDialect {
    fn parse_request(&self, body: serde_json::Value) -> Result<bitrouter_ai::types::Prompt> {
        bitrouter_ai::conversion::protocol::InboundAdapter::parse_request(self, body)
            .map_err(Into::into)
    }

    fn render_response(
        &self,
        result: &bitrouter_ai::types::GenerateResult,
        prompt: &bitrouter_ai::types::Prompt,
        request_id: &str,
    ) -> Result<serde_json::Value> {
        bitrouter_ai::conversion::protocol::InboundAdapter::render_response(
            self, result, prompt, request_id,
        )
        .map_err(Into::into)
    }

    fn stream_encoder(&self, request_id: &str, model: &str) -> Box<dyn super::StreamEncoder> {
        Box::new(super::Encoder(
            bitrouter_ai::conversion::protocol::InboundAdapter::stream_encoder(
                self, request_id, model,
            ),
        ))
    }
}

#[async_trait]
impl Transport for MessagesTransport {
    fn protocol(&self) -> ApiProtocol {
        ApiProtocol::Messages
    }

    fn endpoint_url(&self, target: &ModelTarget, _stream: bool) -> String {
        let base = target.api_base.as_str().trim_end_matches('/');
        format!("{base}/messages")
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
        let headers = request.headers_mut();
        // Exactly one credential header — never both. The Anthropic API
        // rejects a request carrying `x-api-key` and `Authorization` together,
        // so the scheme is chosen per target (`ModelTarget::auth_scheme`).
        match target.auth_scheme {
            AuthScheme::XApiKey => {
                let value = reqwest::header::HeaderValue::from_str(key).map_err(|e| {
                    ModelError::invalid_credential(format!(
                        "invalid api key for x-api-key header: {e}"
                    ))
                })?;
                headers.insert("x-api-key", value);
            }
            AuthScheme::Bearer => {
                let value = reqwest::header::HeaderValue::from_str(&format!("Bearer {key}"))
                    .map_err(|e| {
                        ModelError::invalid_credential(format!(
                            "invalid api key for authorization header: {e}"
                        ))
                    })?;
                headers.insert(reqwest::header::AUTHORIZATION, value);
            }
        }
        headers.insert(
            "anthropic-version",
            reqwest::header::HeaderValue::from_static(version::DEFAULT_API_VERSION),
        );
        Ok(request)
    }
}
