//! Named tenant resource collections and immutable revision management.

use super::{
    ControlError, operation_response, owner_tenant, path, payload, report, resource_key,
    resource_page, resource_put, resource_reference, resource_revoke,
};
use crate::tenancy::{Service, error::Failure, model::Caller};
use axum::{
    Extension, Json, Router,
    extract::{
        Path, Query, State,
        rejection::{JsonRejection, PathRejection, QueryRejection},
    },
    response::Response,
    routing::get,
};
use bitrouter_ai::{
    control::{
        Write,
        credentials::CredentialRevoke,
        resources::{ResourcePageQuery, ResourceWrite},
    },
    tenancy::{
        authority::{OwnerKind, ResourceKind},
        identity::{OwnerId, ResourceId, RevisionId},
        operation::ErrorCode,
        resources::{Definition, ResourcePut, ResourceRevoke},
    },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Collection {
    Route,
    Policy,
    AdmissionProfile,
}

impl Collection {
    fn kind(self) -> ResourceKind {
        match self {
            Self::Route => ResourceKind::Route,
            Self::Policy | Self::AdmissionProfile => ResourceKind::Policy,
        }
    }

    fn accepts(self, definition: &Definition) -> bool {
        matches!(
            (self, definition),
            (
                Self::Route,
                Definition::Route { .. } | Definition::ProfiledRoute { .. }
            ) | (Self::Policy, Definition::Policy { .. })
                | (Self::AdmissionProfile, Definition::AdmissionProfile { .. })
        )
    }
}

pub(super) fn routes(path: &str, owner: OwnerKind) -> Router<Service> {
    let mut router = Router::new();
    for (name, collection) in [
        ("routes", Collection::Route),
        ("policies", Collection::Policy),
        ("admission-profiles", Collection::AdmissionProfile),
    ] {
        let collection_path = format!("{path}/{name}");
        let root = format!("{collection_path}/{{resource_id}}");
        router = router
            .route(&collection_path, get(page).layer(Extension(collection)))
            .route(&root, get(head).put(put).layer(Extension(collection)))
            .route(
                &format!("{root}/revisions/{{revision_id}}"),
                get(revision).delete(revoke).layer(Extension(collection)),
            );
    }
    router.layer(Extension(owner))
}

async fn page(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    Extension(collection): Extension<Collection>,
    Extension(owner_kind): Extension<OwnerKind>,
    address: Result<Path<OwnerId>, PathRejection>,
    query: Result<Query<ResourcePageQuery>, QueryRejection>,
) -> Result<Response, ControlError> {
    let owner = path(address)?;
    let profile = match collection {
        Collection::Route => None,
        Collection::Policy => Some(false),
        Collection::AdmissionProfile => Some(true),
    };
    resource_page(
        service,
        caller,
        (owner_kind, owner),
        collection.kind(),
        profile,
        query,
    )
    .await
}

async fn put(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    Extension(collection): Extension<Collection>,
    Extension(owner_kind): Extension<OwnerKind>,
    address: Result<Path<(OwnerId, ResourceId)>, PathRejection>,
    input: Result<Json<Write<ResourceWrite>>, JsonRejection>,
) -> Result<Response, ControlError> {
    let (owner, id) = path(address)?;
    let input = payload(input)?.input;
    if !collection.accepts(&input.definition) {
        return Err(Failure::from(ErrorCode::InvalidRequest).into());
    }
    let tenant = owner_tenant(owner_kind, &owner)?;
    let key = resource_key(owner_kind, owner, collection.kind(), id);
    let command = resource_put(
        tenant,
        ResourcePut {
            format: 1,
            operation_id: input.operation_id,
            installation_id: input.installation_id,
            key,
            expected_revision: input.expected_revision,
            definition: input.definition,
        },
    );
    service
        .execute(caller, command)
        .await
        .map(operation_response)
        .map_err(ControlError::from)
}

async fn head(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    Extension(collection): Extension<Collection>,
    Extension(owner_kind): Extension<OwnerKind>,
    address: Result<Path<(OwnerId, ResourceId)>, PathRejection>,
) -> Result<Response, ControlError> {
    let (owner, id) = path(address)?;
    let tenant = owner_tenant(owner_kind, &owner)?;
    let key = resource_key(owner_kind, owner, collection.kind(), id);
    let head = service
        .managed_resource_head(&caller, tenant.as_ref(), &key)
        .await?;
    // Policy and admission-profile revisions share the on-disk resource kind.
    // Verify the exact head still belongs to the addressed collection.
    if collection != Collection::Route {
        let status = service
            .typed_policy_status(
                &caller,
                tenant.as_ref(),
                &head.reference,
                collection == Collection::AdmissionProfile,
            )
            .await?;
        if status.authority_revision != head.authority_revision {
            return Err(Failure::from(ErrorCode::RevisionConflict).into());
        }
    }
    Ok(report(head))
}

async fn revision(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    Extension(collection): Extension<Collection>,
    Extension(owner_kind): Extension<OwnerKind>,
    address: Result<Path<(OwnerId, ResourceId, RevisionId)>, PathRejection>,
) -> Result<Response, ControlError> {
    let (owner, id, revision) = path(address)?;
    let tenant = owner_tenant(owner_kind, &owner)?;
    let key = resource_key(owner_kind, owner, collection.kind(), id);
    let reference = resource_reference(key, revision);
    if collection == Collection::Policy {
        return service
            .addressed_policy_source(&caller, tenant.as_ref(), &reference)
            .await
            .map(report)
            .map_err(ControlError::from);
    }
    let status = if collection == Collection::AdmissionProfile {
        service
            .typed_policy_status(&caller, tenant.as_ref(), &reference, true)
            .await
    } else {
        service
            .addressed_resource_status(&caller, tenant.as_ref(), &reference)
            .await
    };
    status.map(report).map_err(ControlError::from)
}

async fn revoke(
    State(service): State<Service>,
    Extension(caller): Extension<Caller>,
    Extension(collection): Extension<Collection>,
    Extension(owner_kind): Extension<OwnerKind>,
    address: Result<Path<(OwnerId, ResourceId, RevisionId)>, PathRejection>,
    input: Result<Json<CredentialRevoke>, JsonRejection>,
) -> Result<Response, ControlError> {
    let (owner, id, revision) = path(address)?;
    let tenant = owner_tenant(owner_kind, &owner)?;
    let key = resource_key(owner_kind, owner, collection.kind(), id);
    let reference = resource_reference(key, revision);
    let input = payload(input)?;
    if collection != Collection::Route {
        service
            .typed_policy_status(
                &caller,
                tenant.as_ref(),
                &reference,
                collection == Collection::AdmissionProfile,
            )
            .await?;
    }
    let command = resource_revoke(
        tenant,
        ResourceRevoke {
            format: 1,
            operation_id: input.operation_id,
            installation_id: input.installation_id,
            reference,
            expected_authority_revision: input.expected_authority_revision,
        },
    );
    service
        .execute(caller, command)
        .await
        .map(operation_response)
        .map_err(ControlError::from)
}
