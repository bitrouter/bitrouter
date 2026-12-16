//! Single-attempt OpenAI Decisions executor for internal routing assessment.
//! Uses the same native codec as the public `/v1/decisions` operation.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::DecisionExecutor;
use super::types::{DecisionError, DecisionFailure, DecisionUsage};
use crate::gateway::model::protocol::decisions::DecisionsCodec;
use bitrouter_ai::decisions::{DecisionRequest, DecisionResult};

/// One OpenAI-compatible connection. Debug never exposes the credential.
pub struct OpenAiExecutor {
    client: reqwest::Client,
    endpoint: reqwest::Url,
    authorization: http::HeaderValue,
    timeout: Duration,
    max_response_bytes: usize,
}

impl OpenAiExecutor {
    /// Build an executor with redirects disabled and an end-to-end deadline.
    /// `base_url` includes the API prefix, normally `https://api.openai.com/v1`.
    pub fn new(
        base_url: &str,
        api_key: &str,
        timeout: Duration,
        max_response_bytes: usize,
    ) -> Result<Self, DecisionError> {
        let mut endpoint = reqwest::Url::parse(base_url)
            .map_err(|_| DecisionError::invalid_request("invalid Decisions API URL"))?;
        if !matches!(endpoint.scheme(), "http" | "https")
            || endpoint.host_str().is_none()
            || !endpoint.username().is_empty()
            || endpoint.password().is_some()
            || endpoint.query().is_some()
            || endpoint.fragment().is_some()
            || api_key.trim().is_empty()
            || timeout.is_zero()
            || max_response_bytes == 0
        {
            return Err(DecisionError::invalid_request(
                "invalid Decisions connection settings",
            ));
        }
        let path = format!("{}/decisions", endpoint.path().trim_end_matches('/'));
        endpoint.set_path(&path);
        let mut authorization = http::HeaderValue::from_str(&format!("Bearer {api_key}"))
            .map_err(|_| DecisionError::invalid_request("invalid Decisions credential"))?;
        authorization.set_sensitive(true);
        let client = http_client_builder()
            .build()
            .map_err(|_| DecisionError::invalid_request("could not build Decisions HTTP client"))?;
        Ok(Self {
            client,
            endpoint,
            authorization,
            timeout,
            max_response_bytes,
        })
    }

    async fn dispatch(&self, request: &DecisionRequest) -> Result<DecisionResult, DecisionError> {
        let mut response = self
            .client
            .post(self.endpoint.clone())
            .header(http::header::AUTHORIZATION, self.authorization.clone())
            .json(request)
            .send()
            .await
            .map_err(|_| failure(DecisionFailure::Transport, "HTTP dispatch failed", None))?;
        let status = response.status();
        if response
            .content_length()
            .is_some_and(|size| size > self.max_response_bytes as u64)
        {
            return Err(failure(
                DecisionFailure::ResponseTooLarge,
                "response byte limit exceeded",
                None,
            ));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| failure(DecisionFailure::Transport, "response read failed", None))?
        {
            if chunk.len() > self.max_response_bytes.saturating_sub(body.len()) {
                return Err(failure(
                    DecisionFailure::ResponseTooLarge,
                    "response byte limit exceeded",
                    None,
                ));
            }
            body.extend_from_slice(&chunk);
        }
        let value: Value = serde_json::from_slice(&body).map_err(|_| {
            failure(
                if status.is_success() {
                    DecisionFailure::InvalidResponse
                } else {
                    DecisionFailure::Http
                },
                "provider response is not valid JSON",
                None,
            )
        })?;
        let decoded = DecisionsCodec::parse_response(value, request);
        if !status.is_success() {
            let usage = match &decoded {
                Ok(result) => Some(DecisionUsage::from(&result.usage)),
                Err(error) => error.decision_usage().map(DecisionUsage::from),
            };
            return Err(failure(
                DecisionFailure::Http,
                &format!("HTTP {}", status.as_u16()),
                usage,
            ));
        }
        decoded.map_err(|error| {
            failure(
                DecisionFailure::InvalidResponse,
                "invalid Decisions response",
                error.decision_usage().map(DecisionUsage::from),
            )
        })
    }
}

#[async_trait]
impl DecisionExecutor for OpenAiExecutor {
    async fn execute(
        &self,
        request: &DecisionRequest,
        cancellation: &CancellationToken,
    ) -> Result<DecisionResult, DecisionError> {
        DecisionsCodec::render_request_json(request)
            .map_err(|_| DecisionError::invalid_request("invalid Decisions request"))?;
        if cancellation.is_cancelled() {
            return Err(DecisionError {
                kind: DecisionFailure::Cancelled,
                message: "cancelled before dispatch".into(),
                usage: None,
                may_have_run: false,
            });
        }
        tokio::select! {
            biased;
            () = cancellation.cancelled() => Err(failure(DecisionFailure::Cancelled, "attempt cancelled", None)),
            result = tokio::time::timeout(self.timeout, self.dispatch(request)) => {
                result.map_err(|_| failure(DecisionFailure::Timeout, "attempt deadline exceeded", None))?
            }
        }
    }
}

fn http_client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
}

fn failure(kind: DecisionFailure, message: &str, usage: Option<DecisionUsage>) -> DecisionError {
    DecisionError {
        kind,
        message: message.into(),
        usage,
        may_have_run: true,
    }
}

#[cfg(all(test, feature = "http2"))]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio_util::task::AbortOnDropHandle;

    #[tokio::test]
    async fn decision_protocol_nacks_do_not_retry_http2_streams() -> anyhow::Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}/v1", listener.local_addr()?);
        let attempts = Arc::new(AtomicUsize::new(0));
        let seen = attempts.clone();
        let stop = CancellationToken::new();
        let stopped = stop.clone();
        let server = AbortOnDropHandle::new(tokio::spawn(async move {
            let mut connections = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    () = stopped.cancelled() => break,
                    accepted = listener.accept() => {
                        let (socket, _) = accepted?;
                        let seen = seen.clone();
                        connections.spawn(async move {
                            let Ok(mut connection) = h2::server::handshake(socket).await else { return; };
                            while let Some(Ok((_request, mut response))) = connection.accept().await {
                                seen.fetch_add(1, Ordering::SeqCst);
                                response.send_reset(h2::Reason::REFUSED_STREAM);
                            }
                        });
                    }
                }
            }
            connections.abort_all();
            while connections.join_next().await.is_some() {}
            Ok::<_, std::io::Error>(())
        }));
        let mut executor = OpenAiExecutor::new(&base, "fixture-key", Duration::from_secs(5), 8192)?;
        // Change only HTTP negotiation for a local h2c peer. The retry and
        // redirect policy is the exact builder used by the production executor.
        executor.client = http_client_builder()
            .no_proxy()
            .http2_prior_knowledge()
            .build()?;
        let request: DecisionRequest = serde_json::from_value(serde_json::json!({
            "model":"fixture","input":"evidence",
            "questions":[{"type":"predicate","instructions":"Check."}]
        }))?;
        let result = executor.execute(&request, &CancellationToken::new()).await;
        stop.cancel();
        tokio::time::timeout(Duration::from_secs(10), server).await???;
        let error = result
            .err()
            .ok_or_else(|| anyhow::anyhow!("reset stream succeeded"))?;
        assert_eq!(error.kind, DecisionFailure::Transport);
        assert!(error.may_have_run);
        assert!(error.usage.is_none());
        assert_eq!(
            attempts.load(Ordering::SeqCst),
            1,
            "protocol nack was replayed"
        );
        Ok(())
    }
}
