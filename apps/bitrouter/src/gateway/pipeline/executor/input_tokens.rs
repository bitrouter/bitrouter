//! A native count HTTP call, with no generation attempts or usage accounting.

use crate::gateway::input_tokens::{
    CountInput, CountReply, PROFILE_HEADER, Protocol, profile_header,
};
use futures::StreamExt;
use tokio_util::sync::CancellationToken;

use super::*;

pub(crate) struct PreparedCount {
    client: ModelClient,
    request: reqwest::Request,
    protocol: Protocol,
    profile: Option<http::HeaderValue>,
}

impl HttpExecutor {
    pub(crate) async fn prepare_input_count(
        &self,
        target: &RoutingTarget,
        count: &CountInput,
        headers: &http::HeaderMap,
    ) -> Result<PreparedCount> {
        if target.api_protocol != count.protocol.api()
            || target.executions.is_some()
            || self.auth_applier(target).is_some_and(|_| {
                target.provider_name != "bitrouter" || target.effective_api_key().is_empty()
            })
            || target.registry.as_ref().is_some_and(|selected| {
                !matches!(
                    selected.auth["kind"].as_str(),
                    Some("none" | "bearer" | "header")
                )
            })
        {
            return Err(BitrouterError::bad_request(
                "native input counting is unavailable for this target",
            ));
        }
        let (_, transport) = self
            .dispatch
            .lookup(&count.protocol.api())
            .ok_or_else(|| Self::no_dispatch_error(target))?;
        let url = count_url(
            count.protocol,
            &transport.endpoint_url(&target.model_target(), false),
        )?;
        self.egress
            .check_url(url.as_str())
            .map_err(|e| BitrouterError::bad_request(e.to_string()))?;
        let (client, _) = self.client_for(target, true);
        let (_, prompt) = CountInput::parse(count.protocol, count.body.clone(), headers)?;
        // Count exactly the representation produced for the native target,
        // including role boundaries, function schemas and media projection.
        let (mut body, _) =
            client.render_request_with_report(&target.model_target(), &prompt, false)?;
        body.as_object_mut()
            .ok_or_else(|| BitrouterError::internal("invalid native count projection"))?
            .retain(|name, _| name == "model" || count.protocol.parameter(name));
        if count.protocol == Protocol::Responses
            && count
                .body
                .get("input")
                .is_none_or(serde_json::Value::is_null)
        {
            body.as_object_mut()
                .ok_or_else(|| BitrouterError::internal("invalid native count projection"))?
                .remove("input");
            if count.body.get("input").is_some() {
                body["input"] = serde_json::Value::Null;
            }
        }
        let profile = profile_header(headers)?;
        let mut request = client.build_request(url.as_str(), &body)?;
        if let Some(profile) = &profile {
            request
                .headers_mut()
                .insert(PROFILE_HEADER, profile.clone());
        }
        let destination = request.url().clone();
        forward_anthropic_beta_headers(&mut request, target, headers);
        apply_provider_header_rules(&mut request, target, headers, true);
        let mut applied = self.apply_auth(request, target, transport).await?;
        apply_provider_header_rules(&mut applied, target, headers, false);
        let (request, _) = applied.into_parts();
        if request.url() != &destination {
            return Err(BitrouterError::bad_request(
                "count authentication changed the destination",
            ));
        }
        Ok(PreparedCount {
            client,
            request,
            protocol: count.protocol,
            profile,
        })
    }
}

fn count_url(protocol: Protocol, endpoint: &str) -> Result<url::Url> {
    let invalid = || BitrouterError::bad_request("invalid native count endpoint");
    let mut url = url::Url::parse(endpoint).map_err(|_| invalid())?;
    if url.query().is_some() || url.fragment().is_some() {
        return Err(invalid());
    }
    let (suffix, expected) = match protocol {
        Protocol::Responses => ("input_tokens", "/responses/input_tokens"),
        Protocol::Messages => ("count_tokens", "/messages/count_tokens"),
    };
    url.set_path(&format!("{}/{suffix}", url.path().trim_end_matches('/')));
    if !url.path().ends_with(expected) {
        return Err(invalid());
    }
    Ok(url)
}

impl PreparedCount {
    pub(crate) async fn send(self) -> Result<CountReply> {
        let response = self
            .client
            .send(self.request, &CancellationToken::new())
            .await?;
        let status = response.status();
        let retry = parse_retry_after(response.headers().get(http::header::RETRY_AFTER));
        if !status.is_success() {
            // Never poll or retain provider diagnostics containing input or secrets.
            return Err(classify_upstream_error(
                status.as_u16(),
                "upstream input counting failed",
                retry,
            ));
        }
        if status != http::StatusCode::OK {
            return Err(invalid());
        }
        let profile = profile_header(response.headers()).map_err(|_| invalid())?;
        if self
            .profile
            .as_ref()
            .is_some_and(|expected| profile.as_ref() != Some(expected))
        {
            return Err(invalid());
        }
        let json = response
            .headers()
            .get(http::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| {
                v.split(';')
                    .next()
                    .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
            });
        let source = response_body::bounded(response.bytes_stream(), Some(64 * 1024));
        futures::pin_mut!(source);
        let mut body = Vec::new();
        while let Some(chunk) = source.next().await {
            body.extend_from_slice(&chunk?);
        }
        if !json {
            return Err(invalid());
        }
        Ok(CountReply {
            body: self.protocol.reply(&body)?,
            profile,
        })
    }
}

fn invalid() -> BitrouterError {
    BitrouterError::UpstreamInvalidResponse {
        message: "invalid input-count response".into(),
        usage: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_endpoints_require_an_unambiguous_native_path() -> anyhow::Result<()> {
        for (protocol, resource, operation) in [
            (Protocol::Responses, "responses", "input_tokens"),
            (Protocol::Messages, "messages", "count_tokens"),
        ] {
            let base = format!("https://example.invalid/prefix/v1/{resource}");
            assert_eq!(
                count_url(protocol, &base)?.path(),
                format!("/prefix/v1/{resource}/{operation}")
            );
            for suffix in ["?version=1", "#section", "?", "#"] {
                assert!(count_url(protocol, &format!("{base}{suffix}")).is_err());
            }
            assert!(count_url(protocol, "https://example.invalid/wrong").is_err());
        }
        Ok(())
    }
}
