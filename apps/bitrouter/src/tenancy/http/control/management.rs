//! Versioned routes for tenant authority and configuration management.

use super::{ControlError, operation_response, path, payload, report};
use crate::tenancy::{
    Service, command::Command, directory::EntryId, error::Failure, model::Caller,
};
use axum::{
    Extension, Json, Router,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    response::Response,
    routing::{delete, get, post},
};
use bitrouter_ai::{
    control::{Write, credentials::AccessCredentialCreate, deployment::DeploymentPut},
    tenancy::{
        authority::{BindingPut, PrincipalPut, TenantPut},
        configuration::{Activation, ConfigurationPut},
        identity::{BindingId, CredentialId, PrincipalId, ResourceId, RevisionId, TenantId},
        operation::Mutation,
    },
};

pub(super) fn routes() -> Router<Service> {
    Router::new()
        .route("/v1beta/control/directory", get(directory))
        .route(
            "/v1beta/control/tenants/{tenant_id}/deployments/{deployment_id}",
            axum::routing::put(publish_deployment),
        )
        .route(
            "/v1beta/control/tenants/{tenant_id}",
            get(tenant).put(put_tenant),
        )
        .route(
            "/v1beta/control/principals/{principal_id}",
            get(principal).put(put_principal),
        )
        .route(
            "/v1beta/control/tenants/{tenant_id}/bindings/{binding_id}",
            get(binding).put(put_binding),
        )
        .route(
            "/v1beta/control/tenants/{tenant_id}/bindings/{binding_id}/management",
            delete(detach_binding),
        )
        .route(
            "/v1beta/control/tenants/{tenant_id}/access-credentials",
            post(issue_credential),
        )
        .route(
            "/v1beta/control/tenants/{tenant_id}/access-credentials/{credential_id}",
            get(credential).delete(revoke_credential),
        )
        .route(
            "/v1beta/control/tenants/{tenant_id}/configurations",
            post(put_configuration),
        )
        .route(
            "/v1beta/control/tenants/{tenant_id}/configurations/{revision_id}",
            get(configuration),
        )
        .route(
            "/v1beta/control/tenants/{tenant_id}/active-configuration",
            get(active_configuration).put(activate_configuration),
        )
}

async fn publish_deployment(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    address: Result<Path<(TenantId, ResourceId)>, PathRejection>,
    body: Result<Json<Write<DeploymentPut>>, JsonRejection>,
) -> Result<Response, ControlError> {
    let (tenant, id) = path(address)?;
    let input = payload(body)?.input;
    if !matches!(input.configuration.document.routes.as_slice(), [route] if route.resource_id == id)
    {
        return Err(
            Failure::from(bitrouter_ai::tenancy::operation::ErrorCode::InvalidRequest).into(),
        );
    }
    execute(service, caller, Command::Deployment(tenant, input)).await
}

async fn execute(
    service: Service,
    caller: Caller,
    command: Command,
) -> Result<Response, ControlError> {
    service
        .execute(caller, command)
        .await
        .map(operation_response)
        .map_err(ControlError::from)
}

macro_rules! write {
    ($handler:ident, $request:ty, $variant:ident, $target:ident : $id:ty) => {
        write!(@handler $handler, $request, $variant, $id, $target, ($target));
    };
    ($handler:ident, $request:ty, $variant:ident, $($target:ident : $id:ty),+) => {
        write!(@handler $handler, $request, $variant, ($($id),+), ($($target),+), ($($target),+));
    };
    (@handler $handler:ident, $request:ty, $variant:ident, $id:ty, $pattern:pat, ($($target:ident),+)) => {
        async fn $handler(
            State(service): State<Service>,
            Extension(caller): Extension<Caller>,
            address: Result<Path<$id>, PathRejection>,
            input: Result<Json<Write<$request>>, JsonRejection>,
        ) -> Result<Response, ControlError> {
            let $pattern = path(address)?;
            let input = payload(input)?.input;
            execute(service, caller, Command::$variant($($target),+, input)).await
        }
    };
}

write!(put_tenant, TenantPut, Tenant, tenant: TenantId);
write!(put_principal, PrincipalPut, Principal, principal: PrincipalId);
write!(put_binding, BindingPut, Binding, tenant: TenantId, binding: BindingId);
write!(detach_binding, Mutation, Detach, tenant: TenantId, binding: BindingId);
write!(revoke_credential, Mutation, Revoke, tenant: TenantId, credential: CredentialId);
write!(put_configuration, ConfigurationPut, Configuration, tenant: TenantId);
write!(activate_configuration, Activation, Activate, tenant: TenantId);

async fn issue_credential(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    address: Result<Path<TenantId>, PathRejection>,
    input: Result<Json<Write<AccessCredentialCreate>>, JsonRejection>,
) -> Result<Response, ControlError> {
    let tenant = path(address)?;
    let command = match payload(input)?.input {
        AccessCredentialCreate::Bound(input) => Command::Issue(tenant, input),
        AccessCredentialCreate::AuditReader(input) => Command::AuditReader(tenant, input),
    };
    execute(service, caller, command).await
}

async fn tenant(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    address: Result<Path<TenantId>, PathRejection>,
) -> Result<Response, ControlError> {
    let id = path(address)?;
    entry(service, caller, EntryId::Tenant(id)).await
}

async fn principal(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    address: Result<Path<PrincipalId>, PathRejection>,
) -> Result<Response, ControlError> {
    let id = path(address)?;
    entry(service, caller, EntryId::Principal(id)).await
}

async fn binding(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    address: Result<Path<(TenantId, BindingId)>, PathRejection>,
) -> Result<Response, ControlError> {
    let (tenant, id) = path(address)?;
    entry(service, caller, EntryId::Binding(tenant, id)).await
}

async fn entry(service: Service, caller: Caller, id: EntryId) -> Result<Response, ControlError> {
    service
        .directory_entry(&caller, id)
        .await
        .map(report)
        .map_err(ControlError::from)
}

async fn directory(
    state: State<Service>,
    caller: Extension<Caller>,
    query: Result<Query<crate::tenancy::directory::PageQuery>, QueryRejection>,
) -> Result<Response, ControlError> {
    crate::tenancy::directory::http(state, caller, query)
        .await
        .map(|Json(page)| report(page))
        .map_err(ControlError::from)
}

async fn credential(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    address: Result<Path<(TenantId, CredentialId)>, PathRejection>,
) -> Result<Response, ControlError> {
    let (tenant, credential) = path(address)?;
    service
        .credential(&caller, &tenant, &credential)
        .await
        .map(report)
        .map_err(ControlError::from)
}

async fn configuration(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    address: Result<Path<(TenantId, RevisionId)>, PathRejection>,
) -> Result<Response, ControlError> {
    let (tenant, revision) = path(address)?;
    service
        .configuration(&caller, &tenant, &revision)
        .await
        .map(report)
        .map_err(ControlError::from)
}

async fn active_configuration(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    address: Result<Path<TenantId>, PathRejection>,
) -> Result<Response, ControlError> {
    let tenant = path(address)?;
    service
        .active_revision(&caller, &tenant)
        .await
        .map(report)
        .map_err(ControlError::from)
}
