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
use crate::remote_control::{ControlError, auth::ControlAuth};

#[cfg(test)]
use {
    super::command::Command,
    axum::{
        Extension, Json,
        extract::{DefaultBodyLimit, rejection::JsonRejection},
        routing::{delete, get, post, put},
    },
    bitrouter_ai::tenancy::{
        authority::{AuditReaderCreate, BindingPut, CredentialCreate, PrincipalPut, TenantPut},
        configuration::{Activation, ConfigurationPut},
        identity::{BindingId, CredentialId, OperationId, PrincipalId, RevisionId, TenantId},
        operation::Mutation,
        validation::Validate,
    },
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
    dispatch_request(service, request, next, false).await
}

#[cfg(test)]
pub(crate) async fn dispatch_legacy(
    State(service): State<Service>,
    request: Request,
    next: Next,
) -> Response {
    dispatch_request(service, request, next, true).await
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
        "idempotency-key",
    ]
    .into_iter()
    .any(|name| headers.contains_key(name))
}

pub(crate) fn retired_execution_body(body: &serde_json::Value) -> bool {
    [
        bitrouter_ai::tenancy::catalog::BODY_MEMBER,
        bitrouter_ai::tenancy::generation_defaults::ENVELOPE_BODY_MEMBER,
        "bitrouter_generation_defaults",
    ]
    .into_iter()
    .any(|name| body.get(name).is_some())
}

async fn dispatch_request(
    service: Service,
    request: Request,
    next: Next,
    legacy_ordered: bool,
) -> Response {
    let path = request.uri().path();
    if super::executions::http::handles(path) {
        return super::executions::http::dispatch(&service, request).await;
    }
    if !legacy_ordered && path == "/v1/tenancy/ordered/generate-content" {
        return StatusCode::NOT_FOUND.into_response();
    }
    let native = matches!(
        path,
        "/v1/models" | "/v1/chat/completions" | "/v1/messages" | "/v1/responses" | "/v1/decisions"
    );
    if !legacy_ordered && !native {
        return next.run(request).await;
    }
    if !legacy_ordered && retired_execution_headers(request.headers()) {
        return Failure::from(ErrorCode::CapabilityMismatch).into_response();
    }
    if path == "/health" && matches!(*request.method(), Method::GET | Method::HEAD) {
        return next.run(request).await;
    }
    if !legacy_ordered && path == "/v1/models" {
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
    if request.method() != Method::POST {
        return next.run(request).await;
    }
    let inbound = match request.uri().path() {
        "/v1/chat/completions" => bitrouter_ai::types::ApiProtocol::ChatCompletions,
        "/v1/messages" => bitrouter_ai::types::ApiProtocol::Messages,
        "/v1/responses" => bitrouter_ai::types::ApiProtocol::Responses,
        "/v1/decisions" => bitrouter_ai::types::ApiProtocol::Decisions,
        "/v1/tenancy/ordered/generate-content" => {
            if service.private_adapter.is_none()
                || request.uri().query().is_some()
                || one_header(request.headers(), "content-type").ok().flatten()
                    != Some(bitrouter_ai::tenancy::generate_content::MIME)
            {
                return Failure::from(ErrorCode::CapabilityMismatch).into_response();
            }
            bitrouter_ai::types::ApiProtocol::Custom(
                bitrouter_ai::tenancy::generate_content::PROTOCOL.into(),
            )
        }
        _ => return Failure::from(ErrorCode::Forbidden).into_response(),
    };
    let (parts, body) = request.into_parts();
    if one_header(&parts.headers, "origin").is_err()
        || one_header(&parts.headers, "host").is_err()
        || !crate::remote_control::origin_matches_host(&parts.headers)
        || parts.headers.contains_key(header::CONTENT_ENCODING)
    {
        return Failure::from(ErrorCode::InvalidRequest).into_response();
    }
    let submission = if legacy_ordered {
        service.submission(&parts.headers).await
    } else {
        service
            .native_submission(
                &parts.headers,
                inbound == bitrouter_ai::types::ApiProtocol::Messages,
            )
            .await
    };
    let mut submission = match submission {
        Ok(submission) => submission,
        Err(error) => return error.into_response(),
    };
    if matches!(&inbound, bitrouter_ai::types::ApiProtocol::Custom(name)
        if name == bitrouter_ai::tenancy::generate_content::PROTOCOL)
        && !submission.has_ordered_selection()
    {
        return Failure::from(ErrorCode::CapabilityMismatch).into_response();
    }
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
    let input = match submission.parse_http_input(&inbound, &body) {
        Ok(input) => input,
        Err(error) => return error.into_response(),
    };
    drop(body);
    crate::gateway::http::handle_tenant(
        &service,
        submission,
        parts.headers,
        inbound,
        input,
        ingress,
    )
    .await
}

pub(crate) fn router(service: Service, operators: ControlAuth) -> Router {
    control::router(service.clone(), operators.clone())
        .merge(super::eval::http::router(service.clone()))
        .merge(super::profile_observation::http::control_router(
            service, operators,
        ))
}

#[cfg(test)]
pub(crate) fn legacy_router(service: Service, operators: ControlAuth) -> Router {
    administration_routes(service, operators, true)
}

#[cfg(test)]
fn administration_routes(service: Service, operators: ControlAuth, legacy_ordered: bool) -> Router {
    let observations = super::profile_observation::http::router(service.clone(), operators.clone());
    let router = Router::new()
        .route("/control/v1/tenancy/capabilities", get(capabilities))
        .route("/control/v1/tenancy/directory", get(super::directory::http))
        .route(
            "/control/v1/tenants/{tenant_id}/executions/{execution_id}/provider-technical-facts",
            get(super::receipts::provider_technical::http::read),
        )
        .route(
            "/control/v1/tenancy/usage-evidence/capabilities",
            get(super::receipts::usage_evidence::http::capabilities),
        )
        .route(
            "/control/v1/tenants/{tenant_id}/executions/{execution_id}/usage-evidence",
            get(super::receipts::usage_evidence::http::read),
        )
        .route(
            "/control/v1/tenancy/resource-capabilities",
            get(resource_capabilities),
        )
        .route(
            "/control/v1/tenancy/policy-capabilities",
            get(policy_capabilities),
        )
        .route(
            "/control/v1/tenants/{tenant_id}/resources",
            get(resource_status).post(put_resource),
        )
        .route(
            "/control/v1/tenants/{tenant_id}/resources/revoke",
            post(revoke_resource),
        )
        .route(
            "/control/v1/tenants/{tenant_id}/resources/policy",
            get(policy_source),
        )
        .route(
            "/control/v1/tenancy/operations/{operation_id}",
            get(operation),
        )
        .route("/control/v1/tenants/{tenant_id}", put(tenant))
        .route(
            "/control/v1/tenants/{tenant_id}/executions/{execution_id}",
            get(receipt),
        )
        .route(
            "/control/v1/tenants/{tenant_id}/executions",
            get(receipt_page),
        )
        .route("/control/v1/principals/{principal_id}", put(principal))
        .route(
            "/control/v1/tenants/{tenant_id}/bindings/{binding_id}",
            put(binding),
        )
        .route(
            "/control/v1/tenants/{tenant_id}/bindings/{binding_id}/management",
            delete(detach),
        )
        .route("/control/v1/tenants/{tenant_id}/credentials", post(issue))
        .route(
            "/control/v1/tenants/{tenant_id}/credentials/{credential_id}",
            get(credential).delete(revoke),
        )
        .route(
            "/control/v1/tenants/{tenant_id}/audit-readers",
            post(audit_reader),
        )
        .route(
            "/control/v1/tenants/{tenant_id}/configurations",
            post(put_configuration),
        )
        .route(
            "/control/v1/tenants/{tenant_id}/configurations/{revision_id}",
            get(configuration),
        )
        .route(
            "/control/v1/tenants/{tenant_id}/activation",
            get(active_revision).post(activate),
        );
    // Legacy protocol conformance fixtures exercise these routes explicitly.
    // The product listener never mounts them.
    let router = if legacy_ordered {
        router
            .route(
                "/control/v1/tenants/{tenant_id}/catalog/routes/{route_id}/candidates",
                get(super::catalog::candidates),
            )
            .route(
                "/control/v1/tenants/{tenant_id}/catalog/selections",
                post(super::catalog::prepare),
            )
            .route(
                "/control/v1/tenancy/ordered/capabilities",
                get(super::ordered::capabilities),
            )
            .route(
                "/control/v1/tenancy/ordered/generate-content/capabilities",
                get(super::ordered::generate_content_capabilities),
            )
            .route(
                "/control/v1/tenancy/ordered/native-controls/capabilities",
                get(super::ordered::native_controls_capabilities),
            )
            .route(
                "/control/v1/tenancy/tenants/{tenant}/configurations/{revision}/candidates",
                get(super::ordered::manifest),
            )
    } else {
        router
    };
    let router = router
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .layer(axum::middleware::from_fn_with_state(
            AuthState {
                service: service.clone(),
                operators: operators.clone(),
            },
            authenticate,
        ))
        .with_state(service.clone());
    let router = router.merge(control::router(service.clone(), operators));
    let router = router.merge(super::eval::http::router(service));
    router.merge(observations)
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
    let resources = service.resource_capabilities(&caller).await?;
    Ok(bitrouter_ai::control::TenantManagement {
        installation_id: resources.installation_id,
        installation_admin: operator.is_some(),
        upstream_credential_provisioning: resources.provisioning_enabled,
    })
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
        spec_version: bitrouter_ai::control::Version::Beta1,
        result: bitrouter_ai::control::TenantOperation {
            operation: record.result,
            deployment,
        },
    })
}

async fn authenticate(State(state): State<AuthState>, request: Request, next: Next) -> Response {
    let (parts, body) = request.into_parts();
    let control = parts.uri.path().starts_with("/v1beta/control/");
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
        let catalog_read = parts.uri.path().starts_with("/control/v1/tenants/")
            && parts.uri.path().contains("/catalog/");
        if (control
            || parts.method == Method::GET
            || catalog_read && matches!(parts.method, Method::HEAD | Method::POST))
            && parts.uri.path() != "/control/v1/tenancy/capabilities"
            && parts.uri.path() != "/control/v1/tenancy/ordered/capabilities"
            && parts.uri.path() != "/control/v1/tenancy/ordered/generate-content/capabilities"
            && parts.uri.path() != "/control/v1/tenancy/ordered/native-controls/capabilities"
            && installation.is_none()
        {
            return Err(Failure::from(ErrorCode::InvalidRequest));
        }
        if let Some(installation) = installation {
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
        Err(error) if control => error.into_control_response(),
        Err(error) => error.into_response(),
    };
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

#[cfg(test)]
fn body<T: Validate>(input: Result<Json<T>, JsonRejection>) -> Result<T, Failure> {
    let Json(value) = input.map_err(|error| {
        Failure::from(if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ErrorCode::PayloadTooLarge
        } else {
            ErrorCode::InvalidRequest
        })
    })?;
    value
        .validate()
        .map_err(|_| Failure::from(ErrorCode::InvalidRequest))?;
    Ok(value)
}

fn path<T>(input: Result<Path<T>, PathRejection>) -> Result<T, Failure> {
    input
        .map(|Path(value)| value)
        .map_err(|_| ErrorCode::InvalidRequest.into())
}

#[cfg(test)]
fn response(value: StoredResponse) -> Response {
    match value {
        StoredResponse::Operation(result) => Json(result).into_response(),
        StoredResponse::Issued(issued) => Json(issued).into_response(),
        StoredResponse::Configuration(configuration) => Json(configuration).into_response(),
        StoredResponse::Deployment(deployment) => Json(deployment).into_response(),
        StoredResponse::Failure(error) => Failure(error).into_response(),
    }
}

#[cfg(test)]
async fn capabilities(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
) -> Result<Response, Failure> {
    Ok(Json(service.capabilities(&caller).await?).into_response())
}

#[cfg(test)]
async fn resource_capabilities(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
) -> Result<Response, Failure> {
    Ok(Json(service.resource_capabilities(&caller).await?).into_response())
}

#[cfg(test)]
async fn policy_capabilities(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
) -> Result<Response, Failure> {
    Ok(Json(service.policy_capabilities(&caller).await?).into_response())
}

#[cfg(test)]
async fn put_resource(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    tenant: Result<Path<TenantId>, PathRejection>,
    input: Result<Json<bitrouter_ai::tenancy::resources::ResourcePut>, JsonRejection>,
) -> Result<Response, Failure> {
    let command = Command::Resource(path(tenant)?, body(input)?);
    Ok(response(service.execute(caller, command).await?))
}

#[cfg(test)]
async fn revoke_resource(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    tenant: Result<Path<TenantId>, PathRejection>,
    input: Result<Json<bitrouter_ai::tenancy::resources::ResourceRevoke>, JsonRejection>,
) -> Result<Response, Failure> {
    Ok(response(
        service
            .execute(caller, Command::RevokeResource(path(tenant)?, body(input)?))
            .await?,
    ))
}

#[cfg(test)]
async fn resource_status(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    tenant: Result<Path<TenantId>, PathRejection>,
    query: Result<
        axum::extract::Query<bitrouter_ai::tenancy::configuration::ResourceRef>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Result<Response, Failure> {
    let axum::extract::Query(reference) =
        query.map_err(|_| Failure::from(ErrorCode::InvalidRequest))?;
    Ok(Json(
        service
            .resource_status(&caller, &path(tenant)?, &reference)
            .await?,
    )
    .into_response())
}

#[cfg(test)]
async fn policy_source(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    tenant: Result<Path<TenantId>, PathRejection>,
    query: Result<
        axum::extract::Query<bitrouter_ai::tenancy::configuration::ResourceRef>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Result<Response, Failure> {
    let axum::extract::Query(reference) =
        query.map_err(|_| Failure::from(ErrorCode::InvalidRequest))?;
    Ok(Json(
        service
            .policy_source(&caller, &path(tenant)?, &reference)
            .await?,
    )
    .into_response())
}

#[cfg(test)]
async fn operation(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    input: Result<Path<OperationId>, PathRejection>,
) -> Result<Response, Failure> {
    Ok(Json(service.operation(&caller, &path(input)?).await?).into_response())
}

#[cfg(test)]
async fn credential(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    input: Result<Path<(TenantId, CredentialId)>, PathRejection>,
) -> Result<Response, Failure> {
    let (tenant, id) = path(input)?;
    Ok(Json(service.credential(&caller, &tenant, &id).await?).into_response())
}

#[cfg(test)]
async fn tenant(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    id: Result<Path<TenantId>, PathRejection>,
    input: Result<Json<TenantPut>, JsonRejection>,
) -> Result<Response, Failure> {
    Ok(response(
        service
            .execute(caller, Command::Tenant(path(id)?, body(input)?))
            .await?,
    ))
}

#[cfg(test)]
async fn principal(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    id: Result<Path<PrincipalId>, PathRejection>,
    input: Result<Json<PrincipalPut>, JsonRejection>,
) -> Result<Response, Failure> {
    Ok(response(
        service
            .execute(caller, Command::Principal(path(id)?, body(input)?))
            .await?,
    ))
}

#[cfg(test)]
async fn binding(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    ids: Result<Path<(TenantId, BindingId)>, PathRejection>,
    input: Result<Json<BindingPut>, JsonRejection>,
) -> Result<Response, Failure> {
    let (tenant, id) = path(ids)?;
    Ok(response(
        service
            .execute(caller, Command::Binding(tenant, id, body(input)?))
            .await?,
    ))
}

#[cfg(test)]
async fn issue(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    id: Result<Path<TenantId>, PathRejection>,
    input: Result<Json<CredentialCreate>, JsonRejection>,
) -> Result<Response, Failure> {
    Ok(response(
        service
            .execute(caller, Command::Issue(path(id)?, body(input)?))
            .await?,
    ))
}

#[cfg(test)]
async fn audit_reader(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    id: Result<Path<TenantId>, PathRejection>,
    input: Result<Json<AuditReaderCreate>, JsonRejection>,
) -> Result<Response, Failure> {
    Ok(response(
        service
            .execute(caller, Command::AuditReader(path(id)?, body(input)?))
            .await?,
    ))
}

#[cfg(test)]
async fn detach(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    ids: Result<Path<(TenantId, BindingId)>, PathRejection>,
    input: Result<Json<Mutation>, JsonRejection>,
) -> Result<Response, Failure> {
    let (tenant, id) = path(ids)?;
    Ok(response(
        service
            .execute(caller, Command::Detach(tenant, id, body(input)?))
            .await?,
    ))
}

#[cfg(test)]
async fn revoke(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    ids: Result<Path<(TenantId, CredentialId)>, PathRejection>,
    input: Result<Json<Mutation>, JsonRejection>,
) -> Result<Response, Failure> {
    let (tenant, id) = path(ids)?;
    Ok(response(
        service
            .execute(caller, Command::Revoke(tenant, id, body(input)?))
            .await?,
    ))
}

#[cfg(test)]
async fn put_configuration(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    tenant: Result<Path<TenantId>, PathRejection>,
    input: Result<Json<ConfigurationPut>, JsonRejection>,
) -> Result<Response, Failure> {
    Ok(response(
        service
            .execute(caller, Command::Configuration(path(tenant)?, body(input)?))
            .await?,
    ))
}

#[cfg(test)]
async fn activate(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    tenant: Result<Path<TenantId>, PathRejection>,
    input: Result<Json<Activation>, JsonRejection>,
) -> Result<Response, Failure> {
    Ok(response(
        service
            .execute(caller, Command::Activate(path(tenant)?, body(input)?))
            .await?,
    ))
}

#[cfg(test)]
async fn configuration(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    target: Result<Path<(TenantId, RevisionId)>, PathRejection>,
) -> Result<Response, Failure> {
    let (tenant, revision) = path(target)?;
    Ok(Json(service.configuration(&caller, &tenant, &revision).await?).into_response())
}

#[cfg(test)]
async fn active_revision(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    tenant: Result<Path<TenantId>, PathRejection>,
) -> Result<Response, Failure> {
    Ok(Json(service.active_revision(&caller, &path(tenant)?).await?).into_response())
}

#[cfg(test)]
async fn receipt(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    input: Result<Path<(TenantId, bitrouter_ai::tenancy::identity::ExecutionId)>, PathRejection>,
) -> Result<Response, Failure> {
    let (tenant, id) = path(input)?;
    let body = service
        .read_receipt(caller, tenant, super::receipts::read::Request::One(id))
        .await?;
    Ok(([(header::CONTENT_TYPE, "application/json")], body).into_response())
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg(test)]
struct ReceiptQuery {
    correlation_id: bitrouter_ai::tenancy::identity::CorrelationId,
    after: Option<bitrouter_ai::tenancy::identity::ExecutionId>,
    limit: Option<u64>,
}
#[cfg(test)]
async fn receipt_page(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    input: Result<Path<TenantId>, PathRejection>,
    query: Result<axum::extract::Query<ReceiptQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<Response, Failure> {
    let tenant = path(input)?;
    let axum::extract::Query(query) =
        query.map_err(|_| Failure::from(ErrorCode::InvalidRequest))?;
    let limit = query.limit.unwrap_or(100);
    if !(1..=100).contains(&limit) {
        return Err(ErrorCode::InvalidRequest.into());
    }
    let body = service
        .read_receipt(
            caller,
            tenant,
            super::receipts::read::Request::Page {
                correlation: query.correlation_id,
                after: query.after,
                limit,
            },
        )
        .await?;
    Ok(([(header::CONTENT_TYPE, "application/json")], body).into_response())
}
