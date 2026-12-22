//! Qualified accounting for static Responses and opt-in native Messages targets.
use super::*;
use crate::gateway::pipeline::compaction::{
    Admission, authority_binding, binding, control, digest,
};

impl HttpExecutor {
    pub(super) async fn prepare_context_request(
        &self,
        target: &RoutingTarget,
        prompt: &Prompt,
        stream: bool,
        ctx: &PipelineContext,
    ) -> Result<Admission> {
        // Native compaction support is independent of this counting contract.
        // Dynamic body shaping and remote execution require separate qualification.
        let native = target.api_protocol == ApiProtocol::Messages
            && target.model_constraints.compaction_backend.is_some()
            && target.model_constraints.input_token_counting
                == Some(crate::config::model::InputTokenCounting::Messages);
        if !(target.api_protocol == ApiProtocol::Responses
            && target.model_constraints.input_token_counting
                == Some(crate::config::model::InputTokenCounting::Responses)
            && target.model_constraints.compaction_backend.is_none()
            || native)
            || target.executions.is_some()
            || tenancy::has_execution(ctx)
            || self.needs_body_shaping(target, ctx)?
            || ctx.extension::<ProviderContinuation>().is_some()
        {
            return Err(BitrouterError::bad_request(
                "compaction_accounting_unavailable",
            ));
        }
        let limits = &target.model_constraints.token_limits;
        let output = prompt
            .params
            .max_tokens
            .map(u64::from)
            .or(limits.max_output_tokens)
            .ok_or_else(|| BitrouterError::bad_request("compaction_output_limit_unavailable"))?;
        if output == 0 || limits.max_output_tokens.is_some_and(|limit| output > limit) {
            return Err(BitrouterError::bad_request(
                "compaction_invalid_output_limit",
            ));
        }
        let window = limits
            .context_window
            .ok_or_else(|| BitrouterError::bad_request("compaction_context_limit_unavailable"))?;
        let safe_input = window
            .checked_sub(output)
            .filter(|value| *value > 0)
            .ok_or_else(|| BitrouterError::bad_request("compaction_invalid_output_limit"))?;
        let safe_input = limits
            .max_input_tokens
            .map_or(safe_input, |limit| limit.min(safe_input));
        self.preflight_managed(target, prompt, stream, ctx)?
            .require_admitted()?;
        let (adapter, transport) = self
            .dispatch
            .lookup(&target.api_protocol)
            .ok_or_else(|| Self::no_dispatch_error(target))?;
        let body = self.render_execution_request(adapter.as_ref(), target, prompt, ctx, stream)?;
        if body["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["type"] == "video_read"))
        {
            return Err(BitrouterError::bad_request(
                "compaction native video is not qualified",
            ));
        }
        let (client, _) = self.client_for(target, true);
        let url = transport.endpoint_url(&target.model_target(), stream);
        let prepared = self
            .build_authenticated_request_inner(&RequestBuildInput {
                client: &client,
                url: &url,
                body: &body,
                exact_body: None,
                target,
                transport,
                ctx,
                trace_headers: None,
            })
            .await?;
        let target_binding = digest(
            &serde_json::to_vec(&(authority_binding(&prepared)?, &target.model_constraints))
                .map_err(|_| BitrouterError::bad_request("invalid target constraints"))?,
        );
        let body_binding = binding(&prepared)?;
        let mut counting_body = body.clone();
        let object = counting_body
            .as_object_mut()
            .ok_or_else(|| BitrouterError::bad_request("invalid countable request"))?;
        for field in [
            "stream",
            "store",
            "max_output_tokens",
            "temperature",
            "top_p",
            "metadata",
            "include",
            "stream_options",
            "safety_identifier",
            "service_tier",
            "prompt_cache_key",
            "prompt_cache_retention",
            "max_tool_calls",
            "max_tokens",
            "top_k",
            "stop_sequences",
            "inference_geo",
            "speed",
        ] {
            object.remove(field);
        }
        if object
            .get("truncation")
            .is_some_and(|value| !value.is_null() && value != "disabled")
        {
            return Err(BitrouterError::bad_request(
                "compaction requires truncation disabled",
            ));
        }
        let count_url = format!(
            "{}/{}",
            url.trim_end_matches('/'),
            if native {
                "count_tokens"
            } else {
                "input_tokens"
            }
        );
        let mut count_request = client.build_request(&count_url, &counting_body)?;
        forward_inbound_anthropic_beta(&mut count_request, target, ctx);
        apply_provider_headers(&mut count_request, target, ctx, true);
        let mut count_request = self.apply_auth(count_request, target, transport).await?;
        apply_provider_headers(&mut count_request, target, ctx, false);
        native_headers(count_request.headers_mut(), target, ctx)?;
        let (count_request, _) = count_request.into_parts();
        let stable_headers = |headers: &http::HeaderMap| {
            let mut headers = headers
                .iter()
                .filter(|(name, _)| {
                    !matches!(
                        name.as_str(),
                        "x-bitrouter-request-id"
                            | "traceparent"
                            | "tracestate"
                            | "baggage"
                            | "content-length"
                    )
                })
                .map(|(name, value)| (name.as_str().to_owned(), value.as_bytes().to_vec()))
                .collect::<Vec<_>>();
            headers.sort();
            headers
        };
        if stable_headers(prepared.headers()) != stable_headers(count_request.headers())
            || prepared.url().as_str() != url
            || count_request.url().as_str() != count_url
            || count_request
                .body()
                .and_then(reqwest::Body::as_bytes)
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok())
                .as_ref()
                != Some(&counting_body)
            || prepared
                .body()
                .and_then(reqwest::Body::as_bytes)
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(bytes).ok())
                .as_ref()
                != Some(&body)
        {
            return Err(BitrouterError::bad_request(
                "compaction_accounting_authority_changed",
            ));
        }
        let cancellation = tokio_util::sync::CancellationToken::new();
        let response = client.send(count_request, &cancellation).await?;
        if !response.status().is_success() {
            return Err(BitrouterError::bad_request(
                "compaction_accounting_unavailable",
            ));
        }
        let mut response = response;
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| BitrouterError::bad_request("compaction_accounting_unavailable"))?
        {
            if bytes.len().saturating_add(chunk.len()) > 4096 {
                return Err(BitrouterError::bad_request(
                    "invalid compaction token count",
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        let counted: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|_| BitrouterError::bad_request("invalid compaction token count"))?;
        if !native && counted["object"] != "response.input_tokens" {
            return Err(BitrouterError::bad_request(
                "invalid compaction token count",
            ));
        }
        let input_tokens = counted["input_tokens"]
            .as_u64()
            .ok_or_else(|| BitrouterError::bad_request("invalid compaction token count"))?;
        Ok(Admission {
            target: target_binding,
            body: body_binding,
            input_tokens,
            safe_input,
            output_tokens: output,
            backend: target.model_constraints.compaction_backend,
            estimated: native,
        })
    }
}

pub(super) fn native_headers(
    headers: &mut http::HeaderMap,
    target: &RoutingTarget,
    ctx: &PipelineContext,
) -> Result<()> {
    if target.api_protocol != ApiProtocol::Messages
        || target.model_constraints.compaction_backend.is_none()
        || control(ctx).is_none()
    {
        return Ok(());
    }
    if headers.get_all("anthropic-beta").iter().any(|value| {
        value.to_str().ok().is_none_or(|value| {
            value
                .split(',')
                .any(|beta| !matches!(beta.trim(), "compact-2026-01-12" | "compact-2026-09-04"))
        })
    }) {
        return Err(BitrouterError::bad_request(
            "compaction native beta combination is not qualified",
        ));
    }
    headers.insert(
        "anthropic-beta",
        http::HeaderValue::from_static(crate::gateway::pipeline::compaction::anthropic::BETA),
    );
    headers.insert(
        "anthropic-version",
        http::HeaderValue::from_static("2026-10-21"),
    );
    Ok(())
}

pub(super) fn sent(ctx: &PipelineContext) -> Result<()> {
    if let Some(control) = control(ctx) {
        control.record(|evidence| evidence.sent = true)?;
    }
    Ok(())
}

pub(super) fn reply(ctx: &PipelineContext, status: u16, body: &str) -> Result<()> {
    if let Some(control) = control(ctx) {
        let json =
            serde_json::from_str::<serde_json::Value>(body).unwrap_or(serde_json::Value::Null);
        control.observe_native(status, &json)?;
    }
    Ok(())
}
