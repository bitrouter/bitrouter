//! Protected tenancy HTTP branch, separate from host inspection credentials.

mod control;

use axum::{
    Router,
    extract::{Path, Request, State, rejection::PathRejection},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use bitrouter_ai::{
    control::ControlScope,
    tenancy::{identity::InstallationId, operation::ErrorCode},
};

use super::{Service, error::Failure, model::Caller, store::StoredResponse};
use crate::{
    gateway::error::BitrouterError,
    remote_control::{ControlError, auth::ControlAuth},
};

#[derive(Clone)]
struct AuthState {
    service: Service,
    operators: ControlAuth,
}

pub(crate) fn inference_router(router: Router, service: Service) -> Router {
    use axum::routing::any;
    async fn unavailable() -> StatusCode {
        StatusCode::NOT_FOUND
    }
    router
        .route("/v1beta/executions", any(unavailable))
        .route("/v1beta/executions/{id}", any(unavailable))
        .route("/v1beta/executions/{id}/fence", any(unavailable))
        .route("/v1beta/executions/{id}/lifecycle", any(unavailable))
        .layer(axum::middleware::from_fn_with_state(service, dispatch))
}

pub(crate) async fn dispatch(
    State(service): State<Service>,
    request: Request,
    next: Next,
) -> Response {
    dispatch_request(service, request, next).await
}

/// Detect retired routing directives before a request can acquire dispatch custody.
pub(crate) fn retired_execution_headers(headers: &HeaderMap) -> bool {
    [
        "bitrouter-tenancy-version",
        "bitrouter-installation-id",
        "bitrouter-instance-id",
        "bitrouter-capability-revision",
        "bitrouter-execution-revision",
        "bitrouter-correlation-id",
        "bitrouter-receipt-mode",
        "bitrouter-capture-link",
        "bitrouter-candidate-selection",
        "bitrouter-native-controls",
    ]
    .into_iter()
    .any(|name| headers.contains_key(name))
}

pub(crate) fn retired_execution_body(body: &serde_json::Value) -> bool {
    [
        "bitrouter_catalog_selection",
        bitrouter_ai::tenancy::generation_defaults::ENVELOPE_BODY_MEMBER,
        "bitrouter_generation_defaults",
    ]
    .into_iter()
    .any(|name| body.get(name).is_some())
}

async fn dispatch_request(service: Service, mut request: Request, next: Next) -> Response {
    let path = request.uri().path();
    let count_protocol = match path {
        crate::gateway::input_tokens::PATH => {
            Some(crate::gateway::input_tokens::Protocol::Responses)
        }
        crate::gateway::input_tokens::MESSAGES_PATH => {
            Some(crate::gateway::input_tokens::Protocol::Messages)
        }
        _ => None,
    };
    if let Some(protocol) = count_protocol {
        return super::execution::input_tokens::dispatch(&service, request, protocol).await;
    }
    if super::executions::http::handles(path) {
        return super::executions::http::dispatch(&service, request).await;
    }
    if path == "/v1/tenancy/ordered/generate-content" {
        return StatusCode::NOT_FOUND.into_response();
    }
    let native = matches!(
        path,
        "/v1/models" | "/v1/chat/completions" | "/v1/messages" | "/v1/responses" | "/v1/decisions"
    );
    if !native {
        return next.run(request).await;
    }
    if retired_execution_headers(request.headers()) {
        return Failure::from(ErrorCode::CapabilityMismatch).into_response();
    }
    if path == "/v1/models" {
        if !matches!(*request.method(), Method::GET | Method::HEAD) {
            return next.run(request).await;
        }
        return match service.native_models(request.headers()).await {
            Ok(models) => crate::gateway::http::model_list(
                request.headers(),
                models
                    .into_iter()
                    .map(|id| serde_json::json!({"id": id, "object": "model", "providers": []}))
                    .collect(),
            )
            .into_response(),
            Err(error) => error.into_response(),
        };
    }
    let state = match service.current() {
        Ok(state) => state,
        Err(error) => return error.into_response(),
    };
    if !service.dispatch_ready(&state) {
        return Failure::from(ErrorCode::CapabilityMismatch).into_response();
    }
    if path == "/v1/responses" && matches!(*request.method(), Method::GET | Method::HEAD) {
        // The session handler runs tenant turns only when it finds this owner.
        if !direct_request(request.headers()) {
            return Failure::from(ErrorCode::InvalidRequest).into_response();
        }
        let session = match super::sessions::Session::open(&service, request.headers()).await {
            Ok(session) => session,
            Err(error) => return error.into_response(),
        };
        request.extensions_mut().insert(session);
        return next.run(request).await;
    }
    if request.method() != Method::POST {
        return next.run(request).await;
    }
    let inbound = match request.uri().path() {
        "/v1/chat/completions" => bitrouter_ai::types::ApiProtocol::ChatCompletions,
        "/v1/messages" => bitrouter_ai::types::ApiProtocol::Messages,
        "/v1/responses" => bitrouter_ai::types::ApiProtocol::Responses,
        "/v1/decisions" => bitrouter_ai::types::ApiProtocol::Decisions,
        _ => return Failure::from(ErrorCode::Forbidden).into_response(),
    };
    let (parts, body) = request.into_parts();
    if !direct_request(&parts.headers) {
        return Failure::from(ErrorCode::InvalidRequest).into_response();
    }
    let submission = match service
        .native_submission(
            &parts.headers,
            inbound == bitrouter_ai::types::ApiProtocol::Messages,
        )
        .await
    {
        Ok(submission) => submission,
        Err(error) => return error.into_response(),
    };
    let bound = match one_header(&parts.headers, "content-length") {
        Ok(Some(value)) => match value.parse::<usize>() {
            Ok(value) => value,
            Err(_) => return Failure::from(ErrorCode::InvalidRequest).into_response(),
        },
        Ok(None) => 16 * 1024 * 1024,
        Err(error) => return error.into_response(),
    };
    let ingress = match service.admission.ingress(bound) {
        Ok(ingress) => ingress,
        Err(code) => return Failure::from(code).into_response(),
    };
    let body =
        match tokio::time::timeout_at(submission.deadline(), axum::body::to_bytes(body, bound))
            .await
        {
            Ok(Ok(body)) => body,
            Ok(Err(_)) => return Failure::from(ErrorCode::PayloadTooLarge).into_response(),
            Err(_) => return Failure::from(ErrorCode::CapacityExceeded).into_response(),
        };
    let input = match parse_native_input(&inbound, &body) {
        Ok(input) => input,
        // A documented provider refusal tells the client how to recover.
        Err(error @ BitrouterError::UpstreamBadRequest { .. }) => return error.into_response(),
        Err(_) => return Failure::from(ErrorCode::InvalidRequest).into_response(),
    };
    drop(body);
    crate::gateway::http::handle_tenant(
        &service,
        submission,
        parts.headers,
        inbound,
        input,
        ingress,
        crate::gateway::http::Replay::Client,
    )
    .await
}

/// An unencoded request that no other web origin sent.
fn direct_request(headers: &HeaderMap) -> bool {
    one_header(headers, "origin").is_ok()
        && one_header(headers, "host").is_ok()
        && crate::remote_control::origin_matches_host(headers)
        && !headers.contains_key(header::CONTENT_ENCODING)
}

fn parse_native_input(
    protocol: &bitrouter_ai::types::ApiProtocol,
    bytes: &[u8],
) -> Result<crate::gateway::pipeline::types::PipelineInput, BitrouterError> {
    let invalid = || BitrouterError::bad_request("invalid tenancy request");
    if *protocol == bitrouter_ai::types::ApiProtocol::Decisions {
        let text = std::str::from_utf8(bytes).map_err(|_| invalid())?;
        return crate::gateway::model::protocol::decisions::DecisionsCodec::parse_request_json(
            text,
        )
        .map(crate::gateway::pipeline::types::PipelineInput::Decisions)
        .map_err(|_| invalid());
    }
    let body = serde_json::from_slice(bytes).map_err(|_| invalid())?;
    let input = crate::gateway::http::parse_input(protocol, body)?;
    if input
        .generation_prompt()
        .is_some_and(crate::gateway::pipeline::threads::requested)
    {
        return Err(crate::gateway::pipeline::threads::unsupported());
    }
    Ok(input)
}

pub(crate) fn router(service: Service, operators: ControlAuth) -> Router {
    control::router(service.clone(), operators.clone())
        .merge(super::eval::http::router(service.clone()))
        .merge(super::profile_observation::http::control_router(
            service, operators,
        ))
}

pub(super) fn one_header<'a>(
    headers: &'a HeaderMap,
    name: &str,
) -> Result<Option<&'a str>, Failure> {
    let mut values = headers.get_all(name).iter();
    let value = values
        .next()
        .map(|value| value.to_str())
        .transpose()
        .map_err(|_| Failure::from(ErrorCode::InvalidRequest))?;
    if values.next().is_some() {
        return Err(ErrorCode::InvalidRequest.into());
    }
    Ok(value)
}

pub(super) fn bearer(headers: &HeaderMap) -> Result<&str, Failure> {
    if headers.contains_key("x-api-key") {
        return Err(ErrorCode::InvalidRequest.into());
    }
    let authorization = one_header(headers, "authorization")?
        .ok_or_else(|| Failure::from(ErrorCode::Unauthorized))?;
    let (scheme, token) = authorization
        .split_once(' ')
        .ok_or_else(|| Failure::from(ErrorCode::Unauthorized))?;
    if !scheme.eq_ignore_ascii_case("bearer")
        || token.is_empty()
        || token.len() > 4096
        || token.bytes().any(|byte| byte.is_ascii_whitespace())
    {
        return Err(ErrorCode::Unauthorized.into());
    }
    Ok(token)
}

pub(super) fn operator(operators: &ControlAuth, token: &str) -> Result<Option<Caller>, Failure> {
    if let Some(operator) = operators.authenticate(token.as_bytes()) {
        if !operator.permits(ControlScope::Tenancy) {
            return Err(ErrorCode::Forbidden.into());
        }
        return Ok(Some(Caller::Installation(super::operator_principal(
            operator.id(),
        )?)));
    }
    Ok(None)
}

async fn caller(state: &AuthState, headers: &HeaderMap) -> Result<Caller, Failure> {
    let token = bearer(headers)?;
    if let Some(caller) = operator(&state.operators, token)? {
        return Ok(caller);
    }
    state
        .service
        .authenticate_live(token)
        .await
        .map(|authenticated| authenticated.caller)
}

async fn control_actor(
    service: &Service,
    headers: &HeaderMap,
    operator: Option<&crate::remote_control::auth::ControlCaller>,
) -> Result<Caller, Failure> {
    one_header(headers, "origin")?;
    one_header(headers, "host")?;
    if !crate::remote_control::origin_matches_host(headers) {
        return Err(ErrorCode::Forbidden.into());
    }
    let token = bearer(headers)?;
    if let Some(operator) = operator {
        if !operator.permits(ControlScope::Tenancy) {
            return Err(ErrorCode::Forbidden.into());
        }
        Ok(Caller::Installation(super::operator_principal(
            operator.id(),
        )?))
    } else {
        Ok(service.authenticate_live(token).await?.caller)
    }
}

pub(crate) async fn control_discovery(
    service: &Service,
    headers: &HeaderMap,
    operator: Option<&crate::remote_control::auth::ControlCaller>,
) -> Result<bitrouter_ai::control::TenantManagement, ControlError> {
    let caller = control_actor(service, headers, operator).await?;
    service
        .management_capabilities(&caller)
        .await
        .map_err(Into::into)
}

pub(crate) async fn control_operation(
    service: &Service,
    headers: &HeaderMap,
    operator: Option<&crate::remote_control::auth::ControlCaller>,
    id: &str,
) -> Result<bitrouter_ai::control::Report<bitrouter_ai::control::TenantOperation>, ControlError> {
    let caller = control_actor(service, headers, operator).await?;
    let installation = one_header(headers, "bitrouter-installation-id")?
        .ok_or_else(|| Failure::from(ErrorCode::InvalidRequest))?
        .try_into()
        .map_err(|_| Failure::from(ErrorCode::InvalidRequest))?;
    service.check_installation(&installation)?;
    let id = id
        .try_into()
        .map_err(|_| Failure::from(ErrorCode::InvalidRequest))?;
    let record = service.retained_operation(&caller, &id).await?;
    let deployment = match record.response {
        StoredResponse::Deployment(deployment) => Some(deployment),
        _ => None,
    };
    Ok(bitrouter_ai::control::Report {
        spec_version: bitrouter_ai::control::Version::Beta3,
        result: bitrouter_ai::control::TenantOperation {
            operation: record.result,
            deployment,
        },
    })
}

async fn authenticate(State(state): State<AuthState>, request: Request, next: Next) -> Response {
    let (parts, body) = request.into_parts();
    let authorized = async {
        one_header(&parts.headers, "origin")?;
        one_header(&parts.headers, "host")?;
        if !crate::remote_control::origin_matches_host(&parts.headers) {
            return Err(Failure::from(ErrorCode::Forbidden));
        }
        if parts.headers.contains_key(header::CONTENT_ENCODING) {
            return Err(Failure::from(ErrorCode::InvalidRequest));
        }
        let caller = caller(&state, &parts.headers).await?;
        let installation = one_header(&parts.headers, "bitrouter-installation-id")?;
        {
            let installation =
                installation.ok_or_else(|| Failure::from(ErrorCode::InvalidRequest))?;
            let installation: InstallationId = installation
                .try_into()
                .map_err(|_| Failure::from(ErrorCode::InvalidRequest))?;
            state.service.check_installation(&installation)?;
        }
        Ok::<_, Failure>(caller)
    }
    .await;
    let mut request = Request::from_parts(parts, body);
    let mut response = match authorized {
        Ok(caller) => {
            request.extensions_mut().insert(caller);
            next.run(request).await
        }
        Err(error) => error.into_control_response(),
    };
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

fn path<T>(input: Result<Path<T>, PathRejection>) -> Result<T, Failure> {
    input
        .map(|Path(value)| value)
        .map_err(|_| ErrorCode::InvalidRequest.into())
}
