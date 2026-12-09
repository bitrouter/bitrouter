//! Core HTTP transport and shared Messages codec adapter.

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
    bitrouter_protocol::protocol::messages::MessagesAdapter
);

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
            reqwest::header::HeaderValue::from_static("2023-06-01"),
        );
        Ok(request)
    }
}
