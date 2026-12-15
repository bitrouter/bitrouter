use super::*;
use bitrouter_ai::tenancy::{
    authority::{OwnerKind, ResourceKey, ResourceKind},
    configuration::ResourceRef,
    resources::{Definition, ResourcePut, ResourceRevoke},
};
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use std::sync::Arc;

mod admission;
#[cfg(unix)]
mod deployment_defaults;
mod model_policy;
#[cfg(unix)]
mod native_catalog;
#[cfg(unix)]
pub(super) mod pinned_attribution;
mod profile_observation;
#[cfg(unix)]
mod secret_env;
mod shared_admission;

async fn keyed_fixture() -> Result<Fixture> {
    let mut fixture = Fixture::new().await?;
    restart(&mut fixture).await?;
    Ok(fixture)
}

async fn restart(fixture: &mut Fixture) -> Result<()> {
    fixture.service.shutdown().await?;
    let initial = super::super::store::load(&fixture.db, Utc::now()).await?;
    fixture.service = Service::start_resources(
        fixture.db.clone(),
        None,
        initial,
        Arc::new(super::super::resources::Resources::with_key(
            fixture.installation.clone(),
            [43; 32],
        )?),
        None,
        None,
    )
    .await?;
    Ok(())
}

fn credential(fixture: &Fixture, operation: &str) -> Result<ResourcePut> {
    Ok(ResourcePut {
        format: 1,
        operation_id: operation.try_into()?,
        installation_id: fixture.installation.clone(),
        key: ResourceKey {
            owner_kind: OwnerKind::Tenant,
            owner_id: fixture.tenant.as_str().try_into()?,
            resource_kind: ResourceKind::Credential,
            resource_id: "slot".try_into()?,
        },
        expected_revision: None,
        definition: Definition::Credential {
            secret: "WRITE_ONLY_PROVIDER_SECRET".into(),
        },
    })
}

async fn put(fixture: &Fixture, caller: Caller, input: ResourcePut) -> Result<OperationResult> {
    result(
        fixture
            .service
            .execute(caller, Command::Resource(fixture.tenant.clone(), input))
            .await
            .map_err(failure)?,
    )
}

fn reference(input: &ResourcePut, result: &OperationResult) -> Result<ResourceRef> {
    Ok(ResourceRef {
        owner_kind: input.key.owner_kind,
        owner_id: input.key.owner_id.clone(),
        resource_kind: input.key.resource_kind,
        resource_id: input.key.resource_id.clone(),
        revision_id: result
            .resource_revision
            .clone()
            .context("applied revision")?,
    })
}

#[tokio::test]
async fn dynamic_credentials_rotate_replay_and_revoke_across_restart_without_plaintext()
-> Result<()> {
    let mut fixture = keyed_fixture().await?;
    let input = credential(&fixture, "create-slot")?;
    let created = put(&fixture, fixture.operator.clone(), input.clone()).await?;
    let original = reference(&input, &created)?;
    let replay = put(&fixture, fixture.operator.clone(), input.clone()).await?;
    ensure!(created.resource_revision == replay.resource_revision);
    let mut conflict = input.clone();
    conflict.definition = Definition::Credential {
        secret: "different-secret".into(),
    };
    let rejected = fixture
        .service
        .execute(
            fixture.operator.clone(),
            Command::Resource(fixture.tenant.clone(), conflict),
        )
        .await;
    ensure!(matches!(rejected, Err(error) if error.0.code == ErrorCode::OperationConflict));

    let mut rotate = input.clone();
    rotate.operation_id = "rotate-slot".try_into()?;
    rotate.expected_revision = Some(original.revision_id.clone());
    rotate.definition = Definition::Credential {
        secret: "ROTATED_WRITE_ONLY_SECRET".into(),
    };
    let rotated = put(&fixture, fixture.operator.clone(), rotate.clone()).await?;
    let current = reference(&rotate, &rotated)?;
    ensure!(current != original);
    let status = fixture
        .service
        .resource_status(&fixture.operator, &fixture.tenant, &original)
        .await
        .map_err(failure)?;
    ensure!(!status.revoked && status.head_revision.as_ref() == Some(&current.revision_id));

    let revoke = ResourceRevoke {
        format: 1,
        operation_id: "revoke-original".try_into()?,
        installation_id: fixture.installation.clone(),
        reference: original.clone(),
        expected_authority_revision: status.authority_revision,
    };
    result(
        fixture
            .service
            .execute(
                fixture.operator.clone(),
                Command::RevokeResource(fixture.tenant.clone(), revoke.clone()),
            )
            .await
            .map_err(failure)?,
    )?;
    for table in ["tenancy_resource_revisions", "tenancy_operations"] {
        let column = if table == "tenancy_operations" {
            "response_json"
        } else {
            "payload_json"
        };
        for row in fixture
            .db
            .query_all(Statement::from_string(
                DatabaseBackend::Sqlite,
                format!("SELECT {column} AS payload FROM {table}"),
            ))
            .await?
        {
            let payload: String = row.try_get("", "payload")?;
            ensure!(!payload.contains("WRITE_ONLY") && !payload.contains("ROTATED"));
        }
    }
    restart(&mut fixture).await?;
    let status = fixture
        .service
        .resource_status(&fixture.operator, &fixture.tenant, &original)
        .await
        .map_err(failure)?;
    ensure!(status.revoked && status.head_revision.as_ref() == Some(&current.revision_id));
    let replay = put(&fixture, fixture.operator.clone(), rotate).await?;
    ensure!(replay.resource_revision == rotated.resource_revision);
    let replay = result(
        fixture
            .service
            .execute(
                fixture.operator.clone(),
                Command::RevokeResource(fixture.tenant.clone(), revoke),
            )
            .await
            .map_err(failure)?,
    )?;
    ensure!(replay.resource_revision.as_ref() == Some(&original.revision_id));
    fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn resource_cas_has_one_winner_and_tenant_cannot_mutate_foreign_or_pool_keys() -> Result<()> {
    let fixture = keyed_fixture().await?;
    let first = credential(&fixture, "contender-a")?;
    let second = credential(&fixture, "contender-b")?;
    let (a, b) = tokio::join!(
        fixture.service.execute(
            fixture.operator.clone(),
            Command::Resource(fixture.tenant.clone(), first)
        ),
        fixture.service.execute(
            fixture.operator.clone(),
            Command::Resource(fixture.tenant.clone(), second)
        )
    );
    let successful = |result: &std::result::Result<
        StoredResponse,
        super::super::error::Failure,
    >| matches!(result, Ok(StoredResponse::Operation(result)) if result.status == bitrouter_ai::tenancy::operation::OperationStatus::Applied);
    ensure!(usize::from(successful(&a)) + usize::from(successful(&b)) == 1);
    for result in [a, b] {
        if !successful(&result) {
            ensure!(
                matches!(result, Ok(StoredResponse::Failure(error)) if error.code == ErrorCode::RevisionConflict)
            );
        }
    }
    let issued = fixture.issue("tenant-access").await?;
    let caller = fixture
        .service
        .authenticate(issued.secret.as_deref().context("issued secret")?)
        .await
        .map_err(failure)?;
    for (kind, owner) in [
        (OwnerKind::Tenant, "another-tenant"),
        (OwnerKind::OperatorPool, "pool"),
    ] {
        let mut input = credential(&fixture, "foreign-resource")?;
        input.key.owner_kind = kind;
        input.key.owner_id = owner.try_into()?;
        let result = fixture
            .service
            .execute(
                caller.clone(),
                Command::Resource(fixture.tenant.clone(), input),
            )
            .await;
        ensure!(matches!(result, Err(error) if error.0.code == ErrorCode::Forbidden));
    }
    fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn dynamic_routes_compile_owned_credentials_and_require_operator_approved_origins()
-> Result<()> {
    let fixture = keyed_fixture().await?;
    let input = credential(&fixture, "create-provider-slot")?;
    let created = put(&fixture, fixture.operator.clone(), input.clone()).await?;
    let slot = reference(&input, &created)?;
    let issued = fixture.issue("tenant-route-editor").await?;
    let caller = fixture
        .service
        .authenticate(issued.secret.as_deref().context("issued secret")?)
        .await
        .map_err(failure)?;
    let mut route = input;
    route.operation_id = "create-route".try_into()?;
    route.key.resource_kind = ResourceKind::Route;
    route.key.resource_id = "public-route".try_into()?;
    route.definition = Definition::Route {
        routing: serde_json::json!({"providers":{"mock":{"api_base":"https://example.invalid/v1", "models":[{"id":"model-a"}]}}}),
        selector: "mock:model-a".into(),
        policy: None,
        credentials: vec![bitrouter_ai::tenancy::resources::CredentialBinding {
            provider: "mock".into(),
            account: "default".into(),
            credential: slot.clone(),
        }],
    };
    let denied = fixture
        .service
        .execute(
            caller,
            Command::Resource(fixture.tenant.clone(), route.clone()),
        )
        .await;
    ensure!(matches!(denied, Err(error) if error.0.code == ErrorCode::Forbidden));
    let created = put(&fixture, fixture.operator.clone(), route.clone()).await?;
    let route_ref = reference(&route, &created)?;
    let mut document = fixture.configuration_input("dynamic-config")?;
    document.document.routes.push(route_ref);
    fixture
        .service
        .execute(
            fixture.operator.clone(),
            Command::Configuration(fixture.tenant.clone(), document),
        )
        .await
        .map_err(failure)?;
    let revoke = ResourceRevoke {
        format: 1,
        operation_id: "revoke-slot".try_into()?,
        installation_id: fixture.installation.clone(),
        reference: slot,
        expected_authority_revision: fixture.service.current().map_err(failure)?.revision,
    };
    fixture
        .service
        .execute(
            fixture.operator.clone(),
            Command::RevokeResource(fixture.tenant.clone(), revoke),
        )
        .await
        .map_err(failure)?;
    let mut document = fixture.configuration_input("revoked-config")?;
    document.document.routes.push(reference(&route, &created)?);
    let denied = fixture
        .service
        .execute(
            fixture.operator.clone(),
            Command::Configuration(fixture.tenant.clone(), document),
        )
        .await;
    ensure!(matches!(denied, Err(error) if error.0.code == ErrorCode::Forbidden));
    fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn resource_mutations_and_reads_recheck_narrowed_permissions_and_suspension() -> Result<()> {
    let fixture = keyed_fixture().await?;
    let input = credential(&fixture, "managed-slot")?;
    let created = put(&fixture, fixture.operator.clone(), input.clone()).await?;
    let slot = reference(&input, &created)?;
    let mut issuance = fixture.issuance("editor-key").await?;
    issuance.permissions = TenantRole::Editor.permissions().to_vec();
    let key = issued(
        fixture
            .service
            .execute(
                fixture.operator.clone(),
                Command::Issue(fixture.tenant.clone(), issuance),
            )
            .await
            .map_err(failure)?,
    )?;
    let caller = fixture
        .service
        .authenticate(key.secret.as_deref().context("key secret")?)
        .await
        .map_err(failure)?;
    let mut rotate = input.clone();
    rotate.operation_id = "editor-cannot-rotate".try_into()?;
    rotate.expected_revision = Some(slot.revision_id.clone());
    ensure!(
        matches!(fixture.service.execute(caller.clone(), Command::Resource(fixture.tenant.clone(), rotate)).await, Err(error) if error.0.code == ErrorCode::Forbidden)
    );
    fixture
        .service
        .resource_status(&caller, &fixture.tenant, &slot)
        .await
        .map_err(failure)?;
    let narrowing = BindingPut {
        operation_id: "narrow-resource-reader".try_into()?,
        expected_revision: fixture.binding_result.resource_revision.clone(),
        principal_id: fixture.principal.clone(),
        role: TenantRole::Viewer,
        scope: GrantScope::Resources {
            resources: vec![ResourceKey {
                resource_id: "another-slot".try_into()?,
                ..input.key.clone()
            }],
        },
        expires_at: expiry()?,
        expected_management_owner: Some(match &fixture.operator {
            Caller::Installation(id) => id.clone(),
            _ => anyhow::bail!("operator expected"),
        }),
        installation_id: fixture.installation.clone(),
    };
    fixture
        .service
        .execute(
            fixture.operator.clone(),
            Command::Binding(fixture.tenant.clone(), fixture.binding.clone(), narrowing),
        )
        .await
        .map_err(failure)?;
    ensure!(
        matches!(fixture.service.resource_status(&caller, &fixture.tenant, &slot).await, Err(error) if error.0.code == ErrorCode::Forbidden)
    );
    let tenant = crate::tenancy::store::directory::tenant_in(
        &fixture.db,
        &fixture.tenant,
        fixture.service.authority.load_budget(),
    )
    .await?
    .context("tenant state")?;
    fixture
        .service
        .execute(
            fixture.operator.clone(),
            Command::Tenant(
                fixture.tenant.clone(),
                TenantPut {
                    operation_id: "suspend-resource-owner".try_into()?,
                    installation_id: fixture.installation.clone(),
                    expected_revision: Some(tenant.revision.clone()),
                    state: TenantState::Suspended,
                },
            ),
        )
        .await
        .map_err(failure)?;
    let mut input = input;
    input.operation_id = "suspended-resource-write".try_into()?;
    input.key.resource_id = "new-slot".try_into()?;
    ensure!(
        matches!(fixture.service.execute(fixture.operator.clone(), Command::Resource(fixture.tenant.clone(), input)).await, Err(error) if error.0.code == ErrorCode::TenantInactive)
    );
    fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn resource_storage_fault_rolls_back_payload_lifecycle_and_operation_together() -> Result<()>
{
    let mut fixture = keyed_fixture().await?;
    let input = credential(&fixture, "atomic-resource")?;
    fixture.db.execute(Statement::from_string(DatabaseBackend::Sqlite,
        "CREATE TRIGGER fail_lifecycle BEFORE INSERT ON tenancy_resource_lifecycle BEGIN SELECT RAISE(ABORT, 'injected resource failure'); END".to_owned())).await?;
    let failed = fixture
        .service
        .execute(
            fixture.operator.clone(),
            Command::Resource(fixture.tenant.clone(), input.clone()),
        )
        .await;
    ensure!(failed.is_err());
    ensure!(fixture.service.current().is_err());
    for table in ["tenancy_resource_revisions", "tenancy_resource_lifecycle"] {
        let row = fixture
            .db
            .query_one(Statement::from_string(
                DatabaseBackend::Sqlite,
                format!("SELECT count(*) AS n FROM {table}"),
            ))
            .await?
            .context("count")?;
        ensure!(row.try_get::<i64>("", "n")? == 0);
    }
    let Caller::Installation(principal) = &fixture.operator else {
        anyhow::bail!("operator expected")
    };
    ensure!(
        super::super::store::operation(
            &fixture.db,
            &fixture.installation,
            principal,
            &input.operation_id
        )
        .await?
        .is_none()
    );
    fixture
        .db
        .execute(Statement::from_string(
            DatabaseBackend::Sqlite,
            "DROP TRIGGER fail_lifecycle".to_owned(),
        ))
        .await?;
    restart(&mut fixture).await?;
    let created = put(&fixture, fixture.operator.clone(), input.clone()).await?;
    let replay = put(&fixture, fixture.operator.clone(), input).await?;
    ensure!(replay.resource_revision == created.resource_revision);
    fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn lost_resource_reply_still_commits_once_during_shutdown() -> Result<()> {
    let mut fixture = keyed_fixture().await?;
    let input = credential(&fixture, "resource-lost-reply")?;
    let (reply, receive) = tokio::sync::oneshot::channel();
    fixture
        .service
        .commands
        .try_send(
            super::super::actor::Message {
                caller: fixture.operator.clone(),
                command: Command::Resource(fixture.tenant.clone(), input.clone()),
                reply,
            }
            .into(),
        )
        .map_err(|_| anyhow::anyhow!("admission"))?;
    drop(receive);
    fixture.service.shutdown().await?;
    restart(&mut fixture).await?;
    let recorded = fixture
        .service
        .operation(&fixture.operator, &input.operation_id)
        .await
        .map_err(failure)?;
    ensure!(recorded.status == bitrouter_ai::tenancy::operation::OperationStatus::Applied);
    let result = put(&fixture, fixture.operator.clone(), input.clone()).await?;
    ensure!(recorded.resource_revision == result.resource_revision);
    let row = fixture
        .db
        .query_one(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT count(*) AS n FROM tenancy_resource_revisions".to_owned(),
        ))
        .await?
        .context("count")?;
    ensure!(row.try_get::<i64>("", "n")? == 1);
    let status = fixture
        .service
        .resource_status(
            &fixture.operator,
            &fixture.tenant,
            &reference(&input, &result)?,
        )
        .await
        .map_err(failure)?;
    ensure!(!status.revoked);
    fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn rejected_resource_cas_is_durable_and_cannot_be_rebound_after_restart() -> Result<()> {
    let mut fixture = keyed_fixture().await?;
    let first = credential(&fixture, "first-slot")?;
    let created = put(&fixture, fixture.operator.clone(), first).await?;
    let stale = credential(&fixture, "stale-slot")?;
    let rejected = fixture
        .service
        .execute(
            fixture.operator.clone(),
            Command::Resource(fixture.tenant.clone(), stale.clone()),
        )
        .await
        .map_err(failure)?;
    ensure!(
        matches!(rejected, StoredResponse::Failure(error) if error.code == ErrorCode::RevisionConflict)
    );
    let recorded = fixture
        .service
        .operation(&fixture.operator, &stale.operation_id)
        .await
        .map_err(failure)?;
    ensure!(recorded.status == bitrouter_ai::tenancy::operation::OperationStatus::Rejected);
    ensure!(
        recorded
            .error
            .is_some_and(|error| error.code == ErrorCode::RevisionConflict)
    );
    restart(&mut fixture).await?;
    let replay = fixture
        .service
        .execute(
            fixture.operator.clone(),
            Command::Resource(fixture.tenant.clone(), stale.clone()),
        )
        .await
        .map_err(failure)?;
    ensure!(
        matches!(replay, StoredResponse::Failure(error) if error.code == ErrorCode::RevisionConflict)
    );
    let mut changed = stale;
    changed.expected_revision = created.resource_revision;
    changed.definition = Definition::Credential {
        secret: "changed-rejected-secret".into(),
    };
    ensure!(
        matches!(fixture.service.execute(fixture.operator.clone(), Command::Resource(fixture.tenant.clone(), changed)).await, Err(error) if error.0.code == ErrorCode::OperationConflict)
    );
    fixture.service.shutdown().await?;
    Ok(())
}

#[cfg(unix)]
async fn owned_fixture(
    home: &std::path::Path,
    config: &crate::config::tenancy::TenancyConfig,
) -> Result<Fixture> {
    let (db, owner, claim) = crate::db::connect_owned_tenancy(&format!(
        "sqlite://{}",
        home.join("gateway.sqlite").display()
    ))
    .await?
    .claim()?;
    let mut fixture = Fixture::with_database(db, &mut |_| {}).await?;
    fixture.service.shutdown().await?;
    fixture.service = Service::start_resources_with_continuations(
        fixture.db.clone(),
        Some(owner),
        crate::tenancy::store::load(&fixture.db, Utc::now()).await?,
        Arc::new(
            crate::tenancy::resources::Resources::with_key(
                fixture.installation.clone(),
                fixture.wrapping_key,
            )?
            .with_secret_env(config)?,
        ),
        crate::tenancy::Provisioning {
            import: None,
            continuations: &crate::config::ContinuationConfig::default(),
            claim: Some(claim),
            receipt_observer: crate::telemetry::receipt_latency::Sink::default(),
            config,
        },
        None,
    )
    .await?;
    Ok(fixture)
}

async fn control_server(
    home: &std::path::Path,
    service: &Service,
    token: &str,
    discovery_token: &str,
) -> Result<crate::remote_control::BoundControlServer> {
    use bitrouter_ai::control::ControlScope;
    crate::remote_control::ControlServer::from_config_with_auth(
        &crate::config::ControlConfig {
            enabled: true,
            listen: "127.0.0.1:0".into(),
            credentials: vec![
                crate::config::ControlCredentialConfig {
                    id: "test-operator".into(),
                    token_env: "TEST_OPERATOR_TOKEN".into(),
                    scopes: vec![ControlScope::Tenancy],
                },
                crate::config::ControlCredentialConfig {
                    id: "surface-verifier".into(),
                    token_env: "TEST_SURFACE_TOKEN".into(),
                    scopes: vec![ControlScope::Read, ControlScope::Tenancy],
                },
            ],
        },
        crate::paths::ConfigSource::Default {
            home: home.to_path_buf(),
        },
        home.join("bitrouter.sock"),
        |config| {
            crate::remote_control::auth::ControlAuth::from_lookup(config, |name| {
                Some(if name == "TEST_SURFACE_TOKEN" {
                    discovery_token.to_owned()
                } else {
                    token.to_owned()
                })
            })
        },
    )?
    .context("control server")?
    .with_tenancy(Some(service.clone()))
    .bind()
    .await
}

#[tokio::test]
async fn control_upstream_credentials_publish_rotate_and_revoke_exact_revisions() -> Result<()> {
    use bitrouter_ai::control::{
        Version,
        credentials::{CredentialPut, CredentialRevoke, CredentialSource},
    };
    use bitrouter_ai::tenancy::identity::ResourceId;
    use bitrouter_sdk::control::{ControlClient, ResourceCollection, ResourceOwner};

    let home = tempfile::tempdir()?;
    #[cfg(unix)]
    let fixture = owned_fixture(
        home.path(),
        &crate::config::tenancy::TenancyConfig::default(),
    )
    .await?;
    #[cfg(not(unix))]
    let fixture = keyed_fixture().await?;
    let token = "o".repeat(32);
    let discovery_token = "d".repeat(32);
    let server = control_server(home.path(), &fixture.service, &token, &discovery_token).await?;
    let endpoint = format!("http://{}", server.listen());
    let shutdown = tokio_util::sync::CancellationToken::new();
    let _cleanup = shutdown.clone().drop_guard();
    let serving = tokio::spawn(server.serve_with_shutdown(shutdown.clone().cancelled_owned()));

    let client = ControlClient::new(&endpoint, &token)?;
    let capabilities = client.capabilities().await?;
    let tenancy = capabilities
        .tenancy
        .context("tenant management discovery")?;
    ensure!(tenancy.installation_admin && tenancy.installation_id == fixture.installation);
    ensure!(tenancy.upstream_credential_provisioning && capabilities.action_descriptors.is_empty());
    let id: ResourceId = "slot".try_into()?;
    let mut write = CredentialPut {
        spec_version: Version::Beta2,
        installation_id: fixture.installation.clone(),
        operation_id: "create-slot".try_into()?,
        expected_revision: None,
        source: CredentialSource::Secret("WRITE_ONLY_PROVIDER_SECRET".into()),
    };
    let response = reqwest::Client::new()
        .put(format!(
            "{endpoint}/v1beta/control/tenants/{}/upstream-credentials/{id}",
            fixture.tenant
        ))
        .bearer_auth(&token)
        .json(&write)
        .send()
        .await?;
    ensure!(response.status() == reqwest::StatusCode::BAD_REQUEST);
    let error: bitrouter_ai::control::error::ErrorEnvelope = response.json().await?;
    ensure!(error.error.code == "invalid_request");

    let created = client
        .put_upstream_credential(&fixture.tenant, &id, &write)
        .await?;
    let replayed = client
        .put_upstream_credential(&fixture.tenant, &id, &write)
        .await?;
    let original = created
        .resource_revision
        .context("first credential revision")?;
    ensure!(replayed.resource_revision.as_ref() == Some(&original));
    let recovered = client
        .tenant_operation(&fixture.installation, &write.operation_id)
        .await?;
    ensure!(recovered.resource_revision.as_ref() == Some(&original));
    write.operation_id = "rotate-slot".try_into()?;
    write.expected_revision = Some(original.clone());
    write.source = CredentialSource::Secret("ROTATED_WRITE_ONLY_SECRET".into());
    let rotated = client
        .put_upstream_credential(&fixture.tenant, &id, &write)
        .await?;
    let current = rotated
        .resource_revision
        .context("rotated credential revision")?;
    ensure!(current != original);
    let head = client
        .upstream_credential_head(&fixture.installation, &fixture.tenant, &id)
        .await?;
    ensure!(head.reference.revision_id == current);

    let listed = client
        .managed_resource_page(
            &fixture.installation,
            ResourceOwner::Tenant(&fixture.tenant),
            ResourceCollection::UpstreamCredentials,
            &bitrouter_ai::control::resources::ResourcePageQuery {
                authority_revision: Some(
                    rotated
                        .authority_revision
                        .context("rotation authority")?
                        .get(),
                ),
                after: None,
                limit: 1,
            },
        )
        .await?;
    let [listed] = listed.entries.as_slice() else {
        anyhow::bail!("expected one managed credential head");
    };
    ensure!(listed.reference == head.reference);
    let status = client
        .upstream_credential_revision(&fixture.installation, &fixture.tenant, &id, &original)
        .await?;
    ensure!(!status.revoked && status.head_revision == Some(current.clone()));
    let revoke = CredentialRevoke {
        spec_version: Version::Beta2,
        installation_id: fixture.installation.clone(),
        operation_id: "revoke-old-slot".try_into()?,
        expected_authority_revision: status.authority_revision,
    };
    client
        .revoke_upstream_credential_revision(&fixture.tenant, &id, &original, &revoke)
        .await?;
    let status = client
        .upstream_credential_revision(&fixture.installation, &fixture.tenant, &id, &original)
        .await?;
    ensure!(status.revoked && status.head_revision.as_ref() == Some(&current));

    let pool = format!("{endpoint}/v1beta/control/pools/provider-pool/upstream-credentials");
    let pool_slot = format!("{pool}/pool-slot");
    let pool_write = CredentialPut {
        spec_version: Version::Beta2,
        installation_id: fixture.installation.clone(),
        operation_id: "create-pool-slot".try_into()?,
        expected_revision: None,
        source: CredentialSource::Secret("POOL_WRITE_ONLY_SECRET".into()),
    };
    let http = reqwest::Client::new();
    let response = http
        .put(&pool_slot)
        .bearer_auth(&token)
        .header("bitrouter-installation-id", fixture.installation.as_str())
        .json(&pool_write)
        .send()
        .await?
        .error_for_status()?;
    let body = response.text().await?;
    ensure!(!body.contains("POOL_WRITE_ONLY_SECRET"));
    let created: bitrouter_ai::control::Report<bitrouter_ai::tenancy::operation::OperationResult> =
        serde_json::from_str(&body)?;
    let pool_revision = created
        .result
        .resource_revision
        .context("pool credential revision")?;
    let exact = format!("{pool_slot}/revisions/{pool_revision}");
    let status: bitrouter_ai::control::Report<bitrouter_ai::tenancy::resources::ResourceStatus> =
        http.get(&exact)
            .bearer_auth(&token)
            .header("bitrouter-installation-id", fixture.installation.as_str())
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
    ensure!(status.result.reference.owner_kind == OwnerKind::OperatorPool);
    ensure!(status.result.reference.owner_id.as_str() == "provider-pool");
    let tenant_token = fixture
        .issue("pool-external-reader")
        .await?
        .secret
        .context("tenant token")?;
    let denied = http
        .get(&exact)
        .bearer_auth(&tenant_token)
        .header("bitrouter-installation-id", fixture.installation.as_str())
        .send()
        .await?;
    ensure!(denied.status() == reqwest::StatusCode::FORBIDDEN);
    let listed: bitrouter_ai::control::Report<bitrouter_ai::control::resources::ResourcePage> =
        http.get(&pool)
            .bearer_auth(&token)
            .header("bitrouter-installation-id", fixture.installation.as_str())
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
    ensure!(
        listed.result.entries.len() == 1
            && listed.result.entries[0].reference == status.result.reference
    );

    let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let upstream_base = format!("http://{}/v1", upstream.local_addr()?);
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed_calls = calls.clone();
    let expected_authorization = "Bearer ROTATED_WRITE_ONLY_SECRET".to_owned();
    let provider = axum::Router::new().route(
        "/v1/chat/completions",
        axum::routing::post(move |headers: axum::http::HeaderMap| {
            observed_calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let authenticated = headers
                .get(axum::http::header::AUTHORIZATION)
                .is_some_and(|value| value == expected_authorization.as_str());
            async move {
                use axum::response::IntoResponse as _;
                if !authenticated {
                    return axum::http::StatusCode::UNAUTHORIZED.into_response();
                }
                axum::Json(serde_json::json!({
                    "id": "chatcmpl-published",
                    "object": "chat.completion",
                    "created": 0,
                    "model": "model-a",
                    "choices": [{
                        "index": 0,
                        "message": {"role": "assistant", "content": "published"},
                        "finish_reason": "stop"
                    }],
                    "usage": {"prompt_tokens": 4, "completion_tokens": 1, "total_tokens": 5}
                }))
                .into_response()
            }
        }),
    );
    let _upstream = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(upstream, provider).await
    }));

    let route_id: ResourceId = "published-route".try_into()?;
    let credential = head.reference;
    let credential_ref = credential.clone();
    let route = client.put_route(
        &fixture.tenant,
        &route_id,
        &bitrouter_ai::control::resources::ResourceWrite {
            operation_id: "put-route".try_into()?,
            installation_id: fixture.installation.clone(),
            expected_revision: None,
            definition: Definition::Route {
                routing: serde_json::json!({
                    "providers": {"mock": {"api_base": upstream_base, "api_protocol": [{"*": "chat_completions"}], "models": [{"id": "model-a"}]}}
                }),
                selector: "mock:model-a".into(),
                policy: None,
                credentials: vec![bitrouter_ai::tenancy::resources::CredentialBinding {
                    provider: "mock".into(),
                    account: "default".into(),
                    credential,
                }],
            },
        },
    ).await?;
    let route_ref = ResourceRef {
        owner_kind: OwnerKind::Tenant,
        owner_id: fixture.tenant.as_str().try_into()?,
        resource_kind: ResourceKind::Route,
        resource_id: route_id.clone(),
        revision_id: route.resource_revision.context("route revision")?,
    };
    let mut configuration = fixture.configuration_input("publish-deployment")?;
    configuration.document.routes = vec![route_ref.clone()];
    let input = bitrouter_ai::control::deployment::DeploymentPut {
        configuration,
        protocol: bitrouter_ai::tenancy::ordered::GenerationProtocol::ChatCompletions,
    };
    let published = client
        .publish_deployment(&fixture.tenant, &route_id, &input)
        .await?;
    let restored = client
        .tenant_operation_details(&fixture.installation, &input.configuration.operation_id)
        .await?
        .deployment
        .context("retained deployment result")?;
    ensure!(restored.deployment_refs == published.deployment_refs);
    // Each reference has its candidate at the same position, from the
    // publication and from operation recovery alike.
    let Some([candidate]) = published.candidates.as_deref() else {
        anyhow::bail!("expected one candidate descriptor");
    };
    ensure!(
        candidate.candidate_index == 0
            && candidate.target.provider_id.as_str() == "mock"
            && candidate.target.model_id == "model-a"
            && candidate.credential == credential_ref
            && candidate.target.credential_version == credential_ref.revision_id
            && candidate.admission_profile.is_none(),
        "{candidate:?}"
    );
    ensure!(
        serde_json::to_value(&restored.candidates)? == serde_json::to_value(&published.candidates)?
    );
    use reqwest::Method;
    for (method, path) in [
        (Method::GET, "/control/v1/tenancy/capabilities"),
        (Method::GET, "/control/v1/tenancy/directory"),
        (Method::GET, "/control/v1/tenancy/ordered/capabilities"),
        (
            Method::GET,
            "/control/v1/tenancy/ordered/generate-content/capabilities",
        ),
        (
            Method::GET,
            "/control/v1/tenancy/ordered/native-controls/capabilities",
        ),
        (
            Method::GET,
            "/control/v1/tenants/tenant-a/catalog/routes/model/candidates",
        ),
        (
            Method::POST,
            "/control/v1/tenants/tenant-a/catalog/selections",
        ),
        (
            Method::GET,
            "/control/v1/tenancy/tenants/tenant-a/configurations/revision/candidates",
        ),
        (Method::GET, "/control/v1/tenancy/operations/create-slot"),
        (Method::PUT, "/control/v1/tenants/tenant-a"),
        (
            Method::DELETE,
            "/control/v1/tenants/tenant-a/credentials/credential",
        ),
        (Method::GET, "/control/v1/tenants/tenant-a/executions"),
        (Method::GET, "/control/v1/tenants/tenant-a/executions/exec"),
        (
            Method::GET,
            "/control/v1/tenants/tenant-a/executions/exec/provider-technical-facts",
        ),
        (
            Method::GET,
            "/control/v1/tenants/tenant-a/executions/exec/usage-evidence",
        ),
        (
            Method::GET,
            "/control/v1/tenancy/usage-evidence/capabilities",
        ),
        (
            Method::POST,
            "/control/v1/tenancy/admission-profiles/observations/v1",
        ),
        (Method::GET, "/operator/v1/status"),
    ] {
        let response = http
            .request(method, format!("{endpoint}{path}"))
            .bearer_auth(&discovery_token)
            .header("bitrouter-installation-id", fixture.installation.as_str())
            .send()
            .await?;
        ensure!(
            response.status() == reqwest::StatusCode::NOT_FOUND,
            "fully authorized Control caller must see a retired route as absent: {path}"
        );
        let error: bitrouter_ai::control::error::ErrorEnvelope = response.json().await?;
        ensure!(error.error.code == "not_found");
    }
    let replay = client
        .publish_deployment(&fixture.tenant, &route_id, &input)
        .await?;
    ensure!(published.revision_id == replay.revision_id);
    ensure!(published.deployment_refs == replay.deployment_refs);
    ensure!(
        serde_json::to_value(&replay.candidates)? == serde_json::to_value(&published.candidates)?
    );
    let [deployment_ref] = published.deployment_refs.as_slice() else {
        anyhow::bail!("expected one target for the test route");
    };
    let decoded = bitrouter_ai::executions::deployment::Deployment::decode(deployment_ref)?;
    ensure!(decoded.configuration == published.revision_id && decoded.route == route_ref);
    ensure!(decoded.protocol == input.protocol && decoded.ordinal == 0);

    #[cfg(unix)]
    {
        let active = client
            .active_revision(&fixture.installation, &fixture.tenant)
            .await?;
        client
            .activate(
                &fixture.tenant,
                &bitrouter_ai::tenancy::configuration::Activation {
                    operation_id: "activate-published".try_into()?,
                    installation_id: fixture.installation.clone(),
                    expected_authority_revision: active.authority_revision,
                    expected_active_revision: active.revision_id,
                    revision_id: published.revision_id.clone(),
                },
            )
            .await?;
        execute_published_deployment(
            &fixture.service,
            &tenant_token,
            &route_id,
            deployment_ref,
            async {
                let status = client
                    .upstream_credential_revision(
                        &fixture.installation,
                        &fixture.tenant,
                        &id,
                        &current,
                    )
                    .await?;
                client
                    .revoke_upstream_credential_revision(
                        &fixture.tenant,
                        &id,
                        &current,
                        &CredentialRevoke {
                            spec_version: Version::Beta2,
                            installation_id: fixture.installation.clone(),
                            operation_id: "revoke-deployed-slot".try_into()?,
                            expected_authority_revision: status.authority_revision,
                        },
                    )
                    .await?;
                Ok(())
            },
        )
        .await?;
        ensure!(calls.load(std::sync::atomic::Ordering::SeqCst) == 2);
    }

    shutdown.cancel();
    serving.await??;
    fixture.service.shutdown().await?;
    #[cfg(unix)]
    {
        let key = fixture.wrapping_key;
        let db = fixture.db.clone();
        drop(fixture);
        db.close().await?;
        let service = super::startup::reopen(&home.path().join("gateway.sqlite"), key).await?;
        let restored_server =
            control_server(home.path(), &service, &token, &discovery_token).await?;
        let client = ControlClient::new(&format!("http://{}", restored_server.listen()), &token)?;
        let stop = tokio_util::sync::CancellationToken::new();
        let _cleanup = stop.clone().drop_guard();
        let server =
            tokio::spawn(restored_server.serve_with_shutdown(stop.clone().cancelled_owned()));
        let recovered = client
            .tenant_operation_details(
                &input.configuration.installation_id,
                &input.configuration.operation_id,
            )
            .await?
            .deployment
            .context("deployment after service restart")?;
        ensure!(recovered.deployment_refs == published.deployment_refs);
        stop.cancel();
        server.await??;
        service.shutdown().await?;
    }
    Ok(())
}

#[cfg(unix)]
async fn execute_published_deployment(
    service: &Service,
    token: &str,
    route: &bitrouter_ai::tenancy::identity::ResourceId,
    deployment: &str,
    revoke: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    use bitrouter_ai::executions::{State, Submission};
    use bitrouter_sdk::gateway::{
        GatewayClient,
        executions::{Error as ExecutionError, Event, Submitted},
    };
    use futures::StreamExt as _;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let client = GatewayClient::new(&endpoint, Some(token))?;
    let router = crate::tenancy::http::inference_router(axum::Router::new(), service.clone());
    service
        .dispatch_test_ready
        .store(true, std::sync::atomic::Ordering::Release);
    let _inference = tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
        axum::serve(listener, router).await
    }));
    let submission: Submission = serde_json::from_value(serde_json::json!({
        "spec_version": "executions/1.0.0-beta.4",
        "routing": {"targets": [deployment]},
        "input": {"protocol": "chat_completions", "body": {
            "model": route,
            "messages": [{"role": "user", "content": "hello"}]
        }}
    }))?;
    let id = "control-published-deployment";
    let legacy = reqwest::Client::new()
        .put(format!("{endpoint}/v1beta/executions/{id}"))
        .bearer_auth(token)
        .header("bitrouter-candidate-selection", "retired")
        .json(&submission)
        .send()
        .await?;
    ensure!(legacy.status() == reqwest::StatusCode::BAD_REQUEST);
    for member in [
        "bitrouter_catalog_selection",
        bitrouter_ai::tenancy::generation_defaults::ENVELOPE_BODY_MEMBER,
        "bitrouter_generation_defaults",
    ] {
        let mut retired = serde_json::to_value(&submission)?;
        retired["input"]["body"][member] = serde_json::json!({});
        let retired: Submission = serde_json::from_value(retired)?;
        ensure!(matches!(
            client.put_execution(id, &retired, None).await,
            Err(ExecutionError::Service(failure)) if failure.status == 400
        ));
    }
    let result = client
        .put_execution(id, &submission, None)
        .await
        .map_err(|error| {
            if let ExecutionError::Service(failure) = &error
                && let Some(body) = &failure.body
            {
                return anyhow::anyhow!("{error}: {}", body.error.code);
            }
            error.into()
        })?;
    let Submitted::Opened(mut stream) = result else {
        anyhow::bail!("expected a new execution");
    };
    let timeout = std::time::Duration::from_secs(10);
    let Some(Ok(Event::Output(output))) = tokio::time::timeout(timeout, stream.next()).await?
    else {
        anyhow::bail!("missing native output");
    };
    ensure!(output.terminal.is_some());
    let Some(Ok(Event::Receipt(receipt))) = tokio::time::timeout(timeout, stream.next()).await?
    else {
        anyhow::bail!("missing durable receipt");
    };
    let [attempt] = receipt.attempts.as_slice() else {
        anyhow::bail!("expected one attempt against the published deployment");
    };
    ensure!(attempt.deployment == deployment);
    let mut unpinned = submission.clone();
    unpinned.routing = None;
    let Submitted::Opened(mut default_stream) = client
        .put_execution("active-default", &unpinned, None)
        .await?
    else {
        anyhow::bail!("expected a new default-routed execution");
    };
    ensure!(
        matches!(tokio::time::timeout(timeout, default_stream.next()).await?, Some(Ok(Event::Output(output))) if output.terminal.is_some())
    );
    ensure!(
        matches!(tokio::time::timeout(timeout, default_stream.next()).await?, Some(Ok(Event::Receipt(receipt))) if receipt.state == bitrouter_ai::executions::Outcome::Succeeded)
    );
    revoke.await?;
    let refused = client
        .put_execution("after-dependency-revoke", &submission, None)
        .await;
    ensure!(
        matches!(refused, Err(ExecutionError::Service(failure)) if failure.status == 403),
        "an execution subject to a revoked deployment dependency must be refused"
    );
    let persisted = client.get_execution(id).await?;
    ensure!(persisted.state == State::Succeeded && persisted.receipt.as_ref() == Some(&receipt));
    Ok(())
}

#[tokio::test]
async fn a_stored_recovery_reader_survives_restart_validation() -> Result<()> {
    use bitrouter_ai::tenancy::authority::{AuditReaderCreate, Permission};
    let mut fixture = keyed_fixture().await?;
    let reader = issued(
        fixture
            .service
            .execute(
                fixture.operator.clone(),
                crate::tenancy::command::Command::AuditReader(
                    fixture.tenant.clone(),
                    AuditReaderCreate {
                        operation_id: "recovery-reader".try_into()?,
                        principal_id: fixture.principal.clone(),
                        expected_authority_revision: fixture
                            .service
                            .current()
                            .map_err(failure)?
                            .revision,
                        expires_at: expiry()?,
                        installation_id: fixture.installation.clone(),
                        recovery: true,
                    },
                ),
            )
            .await
            .map_err(failure)?,
    )?;
    // Startup validates every retained credential, including this reader.
    restart(&mut fixture).await?;
    let credential = crate::tenancy::store::directory::credential_in(
        &fixture.db,
        &reader.credential_id,
        fixture.service.authority.load_budget(),
    )
    .await?
    .context("recovery reader after restart")?;
    ensure!(credential.audit_reader && credential.permissions == [Permission::ExecutionRecover]);
    fixture.service.shutdown().await?;
    Ok(())
}
