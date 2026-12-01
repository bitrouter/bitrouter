//! Versioned Control endpoints backed by the single-instance authority.

mod management;
mod resources;

use super::{AuthState, authenticate, path};
use crate::tenancy::{
    Service, command::Command, error::Failure, model::Caller, store::StoredResponse,
};
use axum::{
    Extension, Json, Router,
    extract::{
        DefaultBodyLimit, Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    response::{IntoResponse, Response},
    routing::get,
};
use bitrouter_ai::{
    control::{
        Report, Version,
        credentials::{CredentialPut, CredentialRevoke},
        resources::ResourcePageQuery,
    },
    tenancy::{
        authority::{OwnerKind, ResourceKey, ResourceKind},
        configuration::ResourceRef,
        identity::{OwnerId, ResourceId, RevisionId, TenantId},
        operation::ErrorCode,
        resources::{Definition, ResourcePut, ResourceRevoke},
        validation::Validate,
    },
};
use serde::Serialize;

use crate::remote_control::auth::ControlAuth;

async fn resource_page(
    service: Service,
    caller: Caller,
    owner: (OwnerKind, OwnerId),
    kind: ResourceKind,
    profile: Option<bool>,
    query: Result<Query<ResourcePageQuery>, QueryRejection>,
) -> Result<Response, Response> {
    let Query(query) =
        query.map_err(|_| Failure::from(ErrorCode::InvalidRequest).into_control_response())?;
    service
        .resource_heads(&caller, (owner.0, &owner.1), kind, profile, query)
        .await
        .map(report)
        .map_err(Failure::into_control_response)
}

async fn credential_page(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    Extension(kind): Extension<OwnerKind>,
    address: Result<Path<OwnerId>, PathRejection>,
    query: Result<Query<ResourcePageQuery>, QueryRejection>,
) -> Result<Response, Response> {
    let owner = path(address).map_err(Failure::into_control_response)?;
    resource_page(
        service,
        caller,
        (kind, owner),
        ResourceKind::Credential,
        None,
        query,
    )
    .await
}

pub(super) fn router(service: Service, operators: ControlAuth) -> Router {
    let mut router = Router::new().merge(management::routes());
    for (path, owner) in [
        ("/v1beta/control/tenants/{owner_id}", OwnerKind::Tenant),
        ("/v1beta/control/pools/{owner_id}", OwnerKind::OperatorPool),
    ] {
        let credentials = format!("{path}/upstream-credentials");
        router = router
            .route(&credentials, get(credential_page).layer(Extension(owner)))
            .route(
                &format!("{credentials}/{{credential_id}}"),
                get(credential_head)
                    .put(put_credential)
                    .layer(Extension(owner)),
            )
            .route(
                &format!("{credentials}/{{credential_id}}/revisions/{{revision_id}}"),
                get(credential_revision)
                    .delete(revoke_credential)
                    .layer(Extension(owner)),
            )
            .merge(resources::routes(path, owner));
    }
    router
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .layer(axum::middleware::from_fn_with_state(
            AuthState {
                service: service.clone(),
                operators,
            },
            authenticate,
        ))
        .with_state(service)
}

fn owner_tenant(kind: OwnerKind, id: &OwnerId) -> Result<Option<TenantId>, Failure> {
    match kind {
        OwnerKind::Tenant => id
            .as_str()
            .try_into()
            .map(Some)
            .map_err(|_| ErrorCode::InvalidRequest.into()),
        OwnerKind::OperatorPool => Ok(None),
    }
}

fn resource_key(
    owner_kind: OwnerKind,
    owner_id: OwnerId,
    resource_kind: ResourceKind,
    resource_id: ResourceId,
) -> ResourceKey {
    ResourceKey {
        owner_kind,
        owner_id,
        resource_kind,
        resource_id,
    }
}

fn resource_put(tenant: Option<TenantId>, put: ResourcePut) -> Command {
    match tenant {
        Some(tenant) => Command::Resource(tenant, put),
        None => Command::PoolResource(put),
    }
}

fn resource_revoke(tenant: Option<TenantId>, revoke: ResourceRevoke) -> Command {
    match tenant {
        Some(tenant) => Command::RevokeResource(tenant, revoke),
        None => Command::PoolRevokeResource(revoke),
    }
}

fn resource_reference(key: ResourceKey, revision: RevisionId) -> ResourceRef {
    ResourceRef {
        owner_kind: key.owner_kind,
        owner_id: key.owner_id,
        resource_kind: key.resource_kind,
        resource_id: key.resource_id,
        revision_id: revision,
    }
}

fn report(value: impl Serialize) -> Response {
    Json(Report {
        spec_version: Version::Beta1,
        result: value,
    })
    .into_response()
}

fn operation_response(result: StoredResponse) -> Response {
    match result {
        StoredResponse::Operation(operation) => report(operation),
        StoredResponse::Failure(error) => Failure(error).into_control_response(),
        StoredResponse::Configuration(configuration) => report(configuration),
        StoredResponse::Deployment(deployment) => report(deployment),
        StoredResponse::Issued(credential) => report(credential),
    }
}

fn payload<T>(input: Result<Json<T>, JsonRejection>) -> Result<T, Failure> {
    input.map(|Json(input)| input).map_err(|error| {
        if error.status() == axum::http::StatusCode::PAYLOAD_TOO_LARGE {
            ErrorCode::PayloadTooLarge.into()
        } else {
            ErrorCode::InvalidRequest.into()
        }
    })
}

async fn put_credential(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    Extension(owner_kind): Extension<OwnerKind>,
    address: Result<Path<(OwnerId, ResourceId)>, PathRejection>,
    input: Result<Json<CredentialPut>, JsonRejection>,
) -> Result<Response, Response> {
    let command = (|| {
        let (owner, id) = path(address)?;
        let tenant = owner_tenant(owner_kind, &owner)?;
        let input = payload(input)?;
        let put = ResourcePut {
            format: 1,
            operation_id: input.operation_id,
            installation_id: input.installation_id,
            key: resource_key(owner_kind, owner, ResourceKind::Credential, id),
            expected_revision: input.expected_revision,
            definition: Definition::Credential {
                secret: input.secret,
            },
        };
        put.validate().map_err(|_| ErrorCode::InvalidRequest)?;
        Ok(resource_put(tenant, put))
    })()
    .map_err(Failure::into_control_response)?;
    service
        .execute(caller, command)
        .await
        .map(operation_response)
        .map_err(Failure::into_control_response)
}

async fn credential_head(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    Extension(owner_kind): Extension<OwnerKind>,
    address: Result<Path<(OwnerId, ResourceId)>, PathRejection>,
) -> Result<Response, Response> {
    let (owner, id) = path(address).map_err(Failure::into_control_response)?;
    let tenant = owner_tenant(owner_kind, &owner).map_err(Failure::into_control_response)?;
    let key = resource_key(owner_kind, owner, ResourceKind::Credential, id);
    service
        .managed_resource_head(&caller, tenant.as_ref(), &key)
        .await
        .map(report)
        .map_err(Failure::into_control_response)
}

async fn credential_revision(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    Extension(owner_kind): Extension<OwnerKind>,
    address: Result<Path<(OwnerId, ResourceId, RevisionId)>, PathRejection>,
) -> Result<Response, Response> {
    let (owner, id, revision) = path(address).map_err(Failure::into_control_response)?;
    let tenant = owner_tenant(owner_kind, &owner).map_err(Failure::into_control_response)?;
    let reference = resource_reference(
        resource_key(owner_kind, owner, ResourceKind::Credential, id),
        revision,
    );
    service
        .addressed_resource_status(&caller, tenant.as_ref(), &reference)
        .await
        .map(report)
        .map_err(Failure::into_control_response)
}

async fn revoke_credential(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    Extension(owner_kind): Extension<OwnerKind>,
    address: Result<Path<(OwnerId, ResourceId, RevisionId)>, PathRejection>,
    input: Result<Json<CredentialRevoke>, JsonRejection>,
) -> Result<Response, Response> {
    let command = (|| {
        let (owner, id, revision) = path(address)?;
        let tenant = owner_tenant(owner_kind, &owner)?;
        let input = payload(input)?;
        let revoke = ResourceRevoke {
            format: 1,
            operation_id: input.operation_id,
            installation_id: input.installation_id,
            reference: resource_reference(
                resource_key(owner_kind, owner, ResourceKind::Credential, id),
                revision,
            ),
            expected_authority_revision: input.expected_authority_revision,
        };
        revoke.validate().map_err(|_| ErrorCode::InvalidRequest)?;
        Ok(resource_revoke(tenant, revoke))
    })()
    .map_err(Failure::into_control_response)?;
    service
        .execute(caller, command)
        .await
        .map(operation_response)
        .map_err(Failure::into_control_response)
}
