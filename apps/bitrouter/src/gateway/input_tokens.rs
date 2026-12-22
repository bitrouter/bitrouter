//! Explicit, native input counting. This path never enters the generation pipeline.

use std::{sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Request},
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::post,
};
use bitrouter_ai::{protocol::responses::input_tokens::CountRequest, types::ApiProtocol};
use serde_json::Value;
use tokio::sync::Semaphore;

use super::{
    caller::CallerContext,
    error::{BitrouterError, Result},
    pipeline::{
        context::PipelineContext,
        executor::HttpExecutor,
        hooks::{HookDecision, PreRequestHook},
        routing::RoutingTable,
        types::PipelineRequest,
    },
};
use crate::{auth::AuthHook, config::routing_table::ConfigRoutingTable, policy::hook::PolicyHook};

pub(crate) const PATH: &str = "/v1/responses/input_tokens";
pub(crate) const MESSAGES_PATH: &str = "/v1/messages/count_tokens";
pub(crate) const MAX_BODY: usize = 16 * 1024 * 1024;
pub(crate) const PROFILE_HEADER: &str = "bitrouter-input-profile";

pub(crate) fn profile_header(headers: &HeaderMap) -> Result<Option<http::HeaderValue>> {
    let mut values = headers.get_all(PROFILE_HEADER).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    let valid = value.to_str().is_ok_and(|value| {
        value.len() == 71
            && value.starts_with("sha256:")
            && value[7..]
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    });
    if !valid || values.next().is_some() {
        return Err(BitrouterError::bad_request("invalid input profile header"));
    }
    Ok(Some(value.clone()))
}

pub(crate) struct CountReply {
    pub(crate) body: Value,
    pub(crate) profile: Option<http::HeaderValue>,
}

impl IntoResponse for CountReply {
    fn into_response(self) -> Response {
        let mut response = Json(self.body).into_response();
        if let Some(profile) = self.profile {
            response.headers_mut().insert(PROFILE_HEADER, profile);
        }
        response
    }
}

mod messages;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Protocol {
    Responses,
    Messages,
}

impl Protocol {
    pub(crate) fn api(self) -> ApiProtocol {
        match self {
            Self::Responses => ApiProtocol::Responses,
            Self::Messages => ApiProtocol::Messages,
        }
    }

    pub(crate) fn path(self) -> &'static str {
        match self {
            Self::Responses => PATH,
            Self::Messages => MESSAGES_PATH,
        }
    }

    pub(crate) fn parameter(self, name: &str) -> bool {
        match self {
            Self::Responses => parameter(name),
            Self::Messages => messages::parameter(name),
        }
    }

    pub(crate) fn reply(self, body: &[u8]) -> Result<Value> {
        let invalid = || BitrouterError::UpstreamInvalidResponse {
            message: "invalid input-count response".into(),
            usage: None,
        };
        match self {
            Self::Responses => serde_json::from_slice::<
                bitrouter_ai::protocol::responses::input_tokens::CountResponse,
            >(body)
            .map_err(|_| invalid())
            .and_then(|reply| serde_json::to_value(reply).map_err(|_| invalid())),
            Self::Messages => serde_json::from_slice::<
                bitrouter_ai::protocol::messages::count_tokens::CountResponse,
            >(body)
            .map_err(|_| invalid())
            .and_then(|reply| serde_json::to_value(reply).map_err(|_| invalid())),
        }
    }
}

pub(crate) struct CountInput {
    pub(crate) protocol: Protocol,
    pub(crate) model: String,
    pub(crate) body: Value,
}

impl CountInput {
    pub(crate) fn parse(
        protocol: Protocol,
        body: Value,
        headers: &HeaderMap,
    ) -> Result<(Self, bitrouter_ai::types::Prompt)> {
        let (model, prompt) = match protocol {
            Protocol::Responses => {
                let (request, prompt) = parse(body.clone())?;
                (request.model, prompt)
            }
            Protocol::Messages => {
                let (request, prompt) = messages::parse(body.clone(), headers)?;
                (request.model, prompt)
            }
        };
        Ok((
            Self {
                protocol,
                model,
                body,
            },
            prompt,
        ))
    }
}

#[cfg(test)]
pub(crate) mod tests;

/// Validate native count parameters before shared request preparation.
/// Generation-only controls must fail before dispatch.
pub(crate) fn parse(body: Value) -> Result<(CountRequest, bitrouter_ai::types::Prompt)> {
    let request: CountRequest = serde_json::from_value(body.clone())
        .map_err(|_| BitrouterError::bad_request("count requires an explicit model"))?;
    if request.model.is_empty() || request.model.trim() != request.model {
        return Err(BitrouterError::bad_request(
            "count requires an explicit model",
        ));
    }
    for (name, value) in &request.parameters {
        if !parameter(name) {
            return Err(BitrouterError::bad_request(
                "unsupported input-count parameter",
            ));
        }
        if matches!(name.as_str(), "previous_response_id" | "conversation") && !value.is_null() {
            return Err(BitrouterError::bad_request(
                "count currently requires inline history",
            ));
        }
    }
    if request
        .parameters
        .get("input")
        .is_some_and(|v| !v.is_null() && !v.is_string() && !v.is_array())
    {
        return Err(BitrouterError::bad_request("invalid count input"));
    }
    // Validate the same supported native input/tool shapes as generation. An
    // omitted input is valid for instruction/tool-only counts; the empty input
    // is used only for local policy checks and is never added to the wire body.
    let declared_tools = body
        .get("tools")
        .and_then(Value::as_array)
        .map_or(0, Vec::len)
        + body
            .get("input")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter(|item| item["type"] == "additional_tools")
            .filter_map(|item| item.get("tools").and_then(Value::as_array))
            .map(Vec::len)
            .sum::<usize>();
    let mut projection = body;
    if projection.get("input").is_none_or(Value::is_null) {
        projection["input"] = Value::String(String::new());
    }
    if projection.get("tools").is_some_and(Value::is_null) {
        projection
            .as_object_mut()
            .ok_or_else(|| BitrouterError::bad_request("invalid count request"))?
            .remove("tools");
    }
    let input = super::http::parse_input(&ApiProtocol::Responses, projection)?;
    let prompt = input
        .generation_prompt()
        .ok_or_else(|| BitrouterError::bad_request("invalid count input"))?;
    if prompt.tools.len() != declared_tools {
        return Err(BitrouterError::bad_request(
            "invalid count tool declaration",
        ));
    }
    if prompt
        .tools
        .iter()
        .any(|tool| tool.name().starts_with("bitrouter:"))
    {
        return Err(BitrouterError::bad_request(
            "count does not expand gateway tools",
        ));
    }
    Ok((request, prompt.clone()))
}

pub(crate) fn parameter(name: &str) -> bool {
    matches!(
        name,
        "input"
            | "instructions"
            | "tools"
            | "tool_choice"
            | "parallel_tool_calls"
            | "personality"
            | "reasoning"
            | "text"
            | "truncation"
            | "previous_response_id"
            | "conversation"
    )
}

pub(crate) fn allow(decision: HookDecision) -> Result<()> {
    match decision {
        HookDecision::Allow => Ok(()),
        HookDecision::Deny(reason) => Err(reason.into()),
    }
}

pub(crate) struct LocalCounter {
    pub(crate) routing: Arc<ConfigRoutingTable>,
    pub(crate) executor: Arc<HttpExecutor>,
    pub(crate) auth: AuthHook,
    pub(crate) policy: PolicyHook,
    pub(crate) skip_auth: bool,
    capacity: Semaphore,
}

impl LocalCounter {
    pub(crate) fn new(
        routing: Arc<ConfigRoutingTable>,
        executor: Arc<HttpExecutor>,
        auth: AuthHook,
        policy: PolicyHook,
        skip_auth: bool,
    ) -> Self {
        Self {
            routing,
            executor,
            auth,
            policy,
            skip_auth,
            capacity: Semaphore::new(16),
        }
    }

    pub(crate) fn mount(self: &Arc<Self>, router: Router) -> Router {
        [Protocol::Responses, Protocol::Messages]
            .into_iter()
            .fold(router, |router, protocol| {
                let counter = self.clone();
                router.route(
                    protocol.path(),
                    post(move |request: Request| {
                        let counter = counter.clone();
                        async move { counter.handle(request, protocol).await }
                    })
                    .layer(DefaultBodyLimit::max(MAX_BODY)),
                )
            })
    }

    async fn handle(&self, request: Request, protocol: Protocol) -> Response {
        let result = async {
            let _permit = self.capacity.try_acquire().map_err(|_| {
                BitrouterError::RateLimited {
                    retry_after: Some(1),
                }
                .into_response()
            })?;
            tokio::time::timeout(Duration::from_secs(60), async {
                let headers = request.headers().clone();
                if headers.contains_key("bitrouter-beta")
                    || crate::tenancy::http::retired_execution_headers(&headers)
                {
                    return Err(
                        BitrouterError::bad_request("unsupported count headers").into_response()
                    );
                }
                let Json(body) = Json::<Value>::from_request(request, &())
                    .await
                    .map_err(IntoResponse::into_response)?;
                self.count(headers, body, protocol)
                    .await
                    .map_err(IntoResponse::into_response)
            })
            .await
            .map_err(|_| BitrouterError::UpstreamTimeout.into_response())?
        }
        .await;
        match result {
            Ok(count) => count.into_response(),
            Err(response) => response,
        }
    }

    async fn count(
        &self,
        headers: HeaderMap,
        body: Value,
        protocol: Protocol,
    ) -> Result<CountReply> {
        let (request, prompt) = CountInput::parse(protocol, body, &headers)?;
        let caller = if self.skip_auth {
            CallerContext::local()
        } else {
            CallerContext::anonymous()
        };
        let mut pipeline_request = PipelineRequest::new(request.model.clone(), caller, prompt);
        pipeline_request.headers = headers;
        let mut context = PipelineContext::new(pipeline_request);
        allow(self.auth.check(&mut context).await?)?;
        allow(self.policy.check_input_count(&context).await?)?;
        let mut resolution = self.routing.resolve_model(&request.model).await?;
        if resolution.policy.is_some()
            || !resolution.request_checks.is_empty()
            || !resolution.overrides.is_empty()
        {
            return Err(BitrouterError::bad_request(
                "count requires a fixed target without request overrides or checks",
            ));
        }
        resolution.prefs.inbound_protocol = Some(protocol.api());
        // Reject account rotation, including file-only requests whose content
        // cannot establish affinity to a different provider account.
        resolution.prefs.provider_file_reference = true;
        let chain = self
            .routing
            .route_chain(&resolution.clean_model, &resolution.prefs, context.caller())
            .await?;
        let [target] = chain.as_slice() else {
            return Err(BitrouterError::bad_request(
                "count requires exactly one explicit target",
            ));
        };
        let prepared = self
            .executor
            .prepare_input_count(target, &request, context.headers())
            .await?;
        allow(self.auth.revalidate_context(&context).await?)?;
        allow(self.policy.check_input_count(&context).await?)?;
        prepared.send().await
    }
}
