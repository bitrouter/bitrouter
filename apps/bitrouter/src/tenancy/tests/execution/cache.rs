//! Service cache behavior under real dispatch, read pressure and retained-data faults.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{HeaderMap, Request, StatusCode},
    routing::post,
};
use bitrouter_ai::{
    tenancy::{
        authority::{
            BindingPut, GrantScope, OwnerKind, PrincipalPut, TenantPut, TenantRole, TenantState,
        },
        configuration::ResourceRef,
        identity::{RevisionId, TenantId},
        operation::{ErrorCode, Mutation},
    },
    types::ApiProtocol,
};
use chrono::Utc;
use sea_orm::{
    ConnectionTrait,
    sea_query::{Alias, Expr, Query},
};
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, mpsc};
use tokio_util::task::AbortOnDropHandle;
use tower::ServiceExt;

use super::{Fixture, MODEL, admitted, draft, expiry, failure, headers, issued, provision, result};
use crate::{
    gateway::{
        pipeline::{
            routing::{RoutingPrefs, RoutingTable},
            types::{PipelineInput, PipelineOutput, PipelineRequest, RoutingTarget},
        },
        providers::auth::credentials::Credential,
    },
    tenancy::{
        Service,
        command::Command,
        execution::{TenantExecution, cached::Caches},
        model::Deadline,
        store,
    },
};

const TIMEOUT: Duration = Duration::from_secs(10);
const SECRET: &str = "owned-upstream-secret";

mod control;
mod replacement;

/// SDV for real cold dispatch and restart with a near-limit explicit grant.
#[tokio::test]
async fn large_scope_default_budget_keeps_cold_dispatch_and_revocation_after_restart() -> Result<()>
{
    use bitrouter_ai::tenancy::authority::{MAX_GRANT_SCOPE_BYTES, ResourceKey, ResourceKind};
    let mut provider = Provider::start().await?;
    let (mut fixture, route, slot) = provision(&provider.url).await?;
    let revision = draft(&fixture, &route, "wide-dispatch-draft", 25).await?;
    let mut issue = fixture.issuance("wide-dispatch-issue").await?;
    let mut keys = (0..740)
        .map(|index| {
            Ok(ResourceKey {
                owner_kind: OwnerKind::OperatorPool,
                owner_id: "o".repeat(128).try_into()?,
                resource_kind: ResourceKind::Configuration,
                resource_id: format!("{index:03}{}", "r".repeat(125)).try_into()?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    keys.extend([route.key(), slot.key()]);
    let scope = GrantScope::Resources { resources: keys };
    let encoded = serde_json::to_vec(&scope)?.len();
    ensure!(encoded > 250 * 1024 && encoded <= MAX_GRANT_SCOPE_BYTES);
    let crate::tenancy::model::Caller::Installation(owner) = &fixture.operator else {
        anyhow::bail!("installation operator missing");
    };
    result(
        fixture
            .service
            .execute(
                fixture.operator.clone(),
                Command::Binding(
                    fixture.tenant.clone(),
                    fixture.binding.clone(),
                    BindingPut {
                        operation_id: "wide-dispatch-binding".try_into()?,
                        expected_revision: fixture.binding_result.resource_revision.clone(),
                        principal_id: fixture.principal.clone(),
                        role: TenantRole::TenantAdmin,
                        scope: scope.clone(),
                        expires_at: issue.expires_at.clone(),
                        expected_management_owner: Some(owner.clone()),
                        installation_id: fixture.installation.clone(),
                    },
                ),
            )
            .await
            .map_err(failure)?,
    )?;
    issue.expected_authority_revision = fixture.service.current().map_err(failure)?.revision;
    issue.scope = scope;
    let credential = issued(
        fixture
            .service
            .execute(
                fixture.operator.clone(),
                Command::Issue(fixture.tenant.clone(), issue),
            )
            .await
            .map_err(failure)?,
    )?;
    let token = credential.secret.as_deref().context("issuance secret")?;
    enable_dispatch(&fixture);
    let binding = headers(&fixture, token, &revision.revision_id)?;
    provider.generation(&fixture.service, &binding, 25).await?;
    ensure!(provider.calls() == 1);

    fixture.service.shutdown().await?;
    let snapshot = store::load(&fixture.db, Utc::now()).await?;
    fixture.service = Service::start_prepared(
        fixture.db.clone(),
        None,
        snapshot,
        fixture.service.resources.clone(),
    )
    .await?;
    enable_dispatch(&fixture);
    let binding = headers(&fixture, token, &revision.revision_id)?;
    provider.generation(&fixture.service, &binding, 25).await?;
    ensure!(provider.calls() == 2);
    result(
        fixture
            .service
            .execute(
                fixture.operator.clone(),
                Command::Revoke(
                    fixture.tenant.clone(),
                    credential.credential_id,
                    Mutation {
                        operation_id: "wide-dispatch-revoke".try_into()?,
                        expected_revision: credential.credential_revision,
                        installation_id: fixture.installation.clone(),
                    },
                ),
            )
            .await
            .map_err(failure)?,
    )?;
    let (status, rejection) = dispatch(&fixture.service, &binding).await?;
    ensure!(status == StatusCode::UNAUTHORIZED && rejection["dispatch_state"] == "not_started");
    ensure!(provider.calls() == 2, "revoked wide grant reached provider");
    fixture.service.shutdown().await?;
    Ok(())
}

#[derive(Clone)]
struct Observation {
    sent: mpsc::Sender<(HeaderMap, Value)>,
    calls: Arc<AtomicUsize>,
}

async fn provider(
    State(observation): State<Observation>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    observation.calls.fetch_add(1, Ordering::SeqCst);
    if observation.sent.try_send((headers, body)).is_err() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error":"unexpected provider request"})),
        );
    }
    (
        StatusCode::OK,
        Json(json!({
            "id":"chatcmpl-cache", "object":"chat.completion", "model":"model-a",
            "choices":[{"index":0,"message":{"role":"assistant","content":"cached reply"},
                "finish_reason":"stop"}],
            "usage":{"prompt_tokens":2,"completion_tokens":1,"total_tokens":3}
        })),
    )
}

struct Provider {
    url: String,
    received: mpsc::Receiver<(HeaderMap, Value)>,
    calls: Arc<AtomicUsize>,
    _task: AbortOnDropHandle<std::io::Result<()>>,
}

impl Provider {
    async fn start() -> Result<Self> {
        let (sent, received) = mpsc::channel(16);
        let calls = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://localhost:{}/v1", listener.local_addr()?.port());
        let router = Router::new()
            .route("/v1/chat/completions", post(provider))
            .with_state(Observation {
                sent,
                calls: calls.clone(),
            });
        let task =
            AbortOnDropHandle::new(tokio::spawn(
                async move { axum::serve(listener, router).await },
            ));
        Ok(Self {
            url,
            received,
            calls,
            _task: task,
        })
    }

    async fn generation(
        &mut self,
        service: &Service,
        binding: &HeaderMap,
        tokens: u32,
    ) -> Result<()> {
        self.generation_with_secret(service, binding, tokens, SECRET)
            .await
    }

    async fn generation_with_secret(
        &mut self,
        service: &Service,
        binding: &HeaderMap,
        tokens: u32,
        secret: &str,
    ) -> Result<()> {
        self.generation_request(service, binding, tokens, secret)
            .await?;
        Ok(())
    }

    async fn generation_request(
        &mut self,
        service: &Service,
        binding: &HeaderMap,
        tokens: u32,
        secret: &str,
    ) -> Result<Value> {
        let (status, response) = dispatch(service, binding).await?;
        ensure!(status == StatusCode::OK, "dispatch returned {status}");
        ensure!(response["choices"][0]["message"]["content"] == "cached reply");
        self.observed(tokens, secret).await
    }

    async fn generation_admitted(
        &mut self,
        execution: Arc<TenantExecution>,
        tokens: u32,
        secret: &str,
    ) -> Result<()> {
        // Authentication and the dependency read already own completed custody.
        // Only retained immutable route/key use runs under the read pressure.
        let input = crate::gateway::http::parse_input(
            &ApiProtocol::ChatCompletions,
            json!({"model":MODEL,"messages":[{"role":"user","content":"hello"}]}),
        )?;
        let PipelineInput::Generation(prompt) = input else {
            anyhow::bail!("expected generation input");
        };
        let mut request = PipelineRequest::new(MODEL, execution.caller(), *prompt);
        request.request_id = execution.id().to_string();
        request.inbound_protocol = Some(ApiProtocol::ChatCompletions);
        let pipeline = execution.pipeline()?;
        execution.attach(pipeline.clone(), &mut request)?;
        let response = tokio::time::timeout(TIMEOUT, pipeline.execute_detached(request)).await??;
        let PipelineOutput::Generation(result) = response.result else {
            anyhow::bail!("expected generation output");
        };
        ensure!(result.content.iter().any(|content| matches!(content,
            bitrouter_ai::types::Content::Text { text, .. } if text == "cached reply")));
        self.observed(tokens, secret).await?;
        Ok(())
    }

    async fn observed(&mut self, tokens: u32, secret: &str) -> Result<Value> {
        let (headers, body) = tokio::time::timeout(TIMEOUT, self.received.recv())
            .await?
            .context("provider request missing")?;
        let expected = format!("Bearer {secret}");
        ensure!(
            headers
                .get("authorization")
                .is_some_and(|value| value == expected.as_str())
        );
        ensure!(body["model"] == "model-a");
        ensure!(body["max_tokens"] == tokens, "incorrect retained defaults");
        Ok(body)
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

async fn dispatch(service: &Service, binding: &HeaderMap) -> Result<(StatusCode, Value)> {
    let router = Router::new()
        .fallback(|| async { StatusCode::NOT_FOUND })
        .layer(axum::middleware::from_fn_with_state(
            service.clone(),
            crate::tenancy::http::dispatch_legacy,
        ));
    let mut request =
        Request::post("/v1/chat/completions").body(Body::from(serde_json::to_vec(&json!({
            "model":MODEL, "messages":[{"role":"user","content":"hello"}]
        }))?))?;
    *request.headers_mut() = binding.clone();
    request
        .headers_mut()
        .insert("content-type", "application/json".parse()?);
    let response = tokio::time::timeout(TIMEOUT, router.oneshot(request)).await??;
    let status = response.status();
    let body = tokio::time::timeout(
        TIMEOUT,
        axum::body::to_bytes(response.into_body(), 64 * 1024),
    )
    .await??;
    Ok((status, serde_json::from_slice(&body)?))
}

async fn occupy_reads(service: &Service) -> Result<OwnedSemaphorePermit> {
    // Wait for an acknowledged read's actor-owned permit to finish dropping,
    // then hold the entire configured budget rather than sampling availability.
    let count = u32::try_from(service.execution_settings.capacity.management.reads)?;
    let permits =
        tokio::time::timeout(TIMEOUT, service.reads.clone().acquire_many_owned(count)).await??;
    ensure!(matches!(service.read_permit(), Err(error)
        if error.0.code == ErrorCode::CapacityExceeded));
    Ok(permits)
}

async fn selected_target(execution: &TenantExecution) -> Result<RoutingTarget> {
    execution
        .route()
        .route_chain(MODEL, &RoutingPrefs::default(), &execution.caller())
        .await?
        .into_iter()
        .next()
        .context("selected route has no target")
}

async fn assert_static_key(execution: &TenantExecution, target: &RoutingTarget) -> Result<()> {
    let resolved = execution
        .credential(target)
        .await
        .map_err(|code| anyhow::anyhow!("credential lookup rejected: {code:?}"))?;
    ensure!(matches!(resolved.credential, Credential::ApiKey { value } if value == SECRET));
    Ok(())
}

async fn reject_admission(fixture: &Fixture, binding: &HeaderMap, code: ErrorCode) -> Result<()> {
    let admitted = async {
        let submission = fixture.service.submission(binding).await?;
        fixture
            .service
            .admit_execution(submission, MODEL, &ApiProtocol::ChatCompletions)
            .await
    }
    .await;
    ensure!(matches!(admitted, Err(error) if error.0.code == code));
    Ok(())
}

async fn reject_saturated_ingress(service: &Service, binding: &HeaderMap) -> Result<()> {
    let (status, rejection) = dispatch(service, binding).await?;
    ensure!(status == StatusCode::TOO_MANY_REQUESTS);
    ensure!(rejection["code"] == "capacity_exceeded");
    ensure!(rejection["dispatch_state"] == "not_started");
    ensure!(rejection["execution_id"].is_null());
    ensure!(service.current().is_ok(), "read pressure fenced authority");
    Ok(())
}

fn enable_dispatch(fixture: &Fixture) {
    fixture
        .service
        .dispatch_test_ready
        .store(true, Ordering::Release);
}

async fn corrupt_configuration(fixture: &Fixture, revision: &RevisionId) -> Result<()> {
    let update = Query::update()
        .table(Alias::new("tenancy_configurations"))
        .value(Alias::new("compiled_json"), "{}")
        .and_where(Expr::col(Alias::new("tenant_id")).eq(fixture.tenant.as_str()))
        .and_where(Expr::col(Alias::new("revision_id")).eq(revision.as_str()))
        .to_owned();
    ensure!(
        fixture
            .db
            .execute(fixture.db.get_database_backend().build(&update))
            .await?
            .rows_affected()
            == 1
    );
    Ok(())
}

async fn corrupt_credential(fixture: &Fixture, reference: &ResourceRef) -> Result<()> {
    let update = Query::update()
        .table(Alias::new("tenancy_resource_revisions"))
        .value(Alias::new("payload_json"), "{}")
        .and_where(Expr::col(Alias::new("owner_kind")).eq("tenant"))
        .and_where(Expr::col(Alias::new("owner_id")).eq(reference.owner_id.as_str()))
        .and_where(Expr::col(Alias::new("resource_kind")).eq("credential"))
        .and_where(Expr::col(Alias::new("resource_id")).eq(reference.resource_id.as_str()))
        .and_where(Expr::col(Alias::new("revision_id")).eq(reference.revision_id.as_str()))
        .to_owned();
    ensure!(
        fixture
            .db
            .execute(fixture.db.get_database_backend().build(&update))
            .await?
            .rows_affected()
            == 1
    );
    Ok(())
}

#[tokio::test]
async fn prepared_warm_dispatch_needs_no_immutable_read_and_cold_revision_pressure_is_retryable()
-> Result<()> {
    let mut provider = Provider::start().await?;
    let (fixture, route, _) = provision(&provider.url).await?;
    // All mutations precede the first load, so only the revision key differs.
    let first = draft(&fixture, &route, "cache-first", 25).await?;
    let second = draft(&fixture, &route, "cache-second", 37).await?;
    ensure!(first.revision_id != second.revision_id);
    let credential = fixture.issue("cache-user").await?;
    enable_dispatch(&fixture);
    let token = credential.secret.as_deref().context("secret")?;
    let first_headers = headers(&fixture, token, &first.revision_id)?;
    let second_headers = headers(&fixture, token, &second.revision_id)?;
    provider
        .generation(&fixture.service, &first_headers, 25)
        .await?;

    let warm = admitted(&fixture, &first_headers).await?;
    let cold = fixture
        .service
        .submission(&second_headers)
        .await
        .map_err(failure)?;
    let permits = occupy_reads(&fixture.service).await?;
    provider.generation_admitted(warm, 25, SECRET).await?;
    // Authentication has finished; this refusal is the cold immutable revision
    // read, before admission reaches its indexed dependency extension.
    ensure!(
        matches!(fixture.service.admit_execution(cold, MODEL, &ApiProtocol::ChatCompletions).await,
        Err(error) if error.0.code == ErrorCode::CapacityExceeded)
    );
    ensure!(provider.calls() == 2, "cold rejection reached the provider");
    // Management reads must still participate in the bounded DB read budget.
    ensure!(matches!(fixture.service.configuration(
        &fixture.operator, &fixture.tenant, &first.revision_id).await,
        Err(error) if error.0.code == ErrorCode::CapacityExceeded));
    ensure!(
        fixture.service.current().is_ok(),
        "read pressure fenced authority"
    );
    drop(permits);

    provider
        .generation(&fixture.service, &second_headers, 37)
        .await?;
    let first_warm = admitted(&fixture, &first_headers).await?;
    let second_warm = admitted(&fixture, &second_headers).await?;
    let permits = occupy_reads(&fixture.service).await?;
    provider.generation_admitted(first_warm, 25, SECRET).await?;
    provider
        .generation_admitted(second_warm, 37, SECRET)
        .await?;
    ensure!(provider.calls() == 5);
    drop(permits);
    fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn prepared_warm_route_with_cold_credential_needs_read_custody_without_a_send() -> Result<()>
{
    let mut provider = Provider::start().await?;
    let (fixture, route, _) = provision(&provider.url).await?;
    let revision = draft(&fixture, &route, "cache-draft", 25).await?;
    let credential = fixture.issue("cache-user").await?;
    enable_dispatch(&fixture);
    let binding = headers(
        &fixture,
        credential.secret.as_deref().context("secret")?,
        &revision.revision_id,
    )?;
    // Admission loads authority metadata and the route, not immutable key bytes.
    let execution = admitted(&fixture, &binding).await?;
    let target = selected_target(&execution).await?;
    let permits = occupy_reads(&fixture.service).await?;
    ensure!(matches!(
        execution.credential(&target).await,
        Err(ErrorCode::CapacityExceeded)
    ));
    execution
        .revalidate()
        .map_err(|code| anyhow::anyhow!("{code:?}"))?;
    ensure!(provider.calls() == 0);
    ensure!(
        fixture.service.current().is_ok(),
        "credential read pressure fenced authority"
    );
    drop(permits);
    assert_static_key(&execution, &target).await?;
    let permits = occupy_reads(&fixture.service).await?;
    provider.generation_admitted(execution, 25, SECRET).await?;
    ensure!(provider.calls() == 1);
    drop(permits);
    fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn saturated_http_authentication_is_retryable_before_execution_id_even_with_warm_caches()
-> Result<()> {
    let mut provider = Provider::start().await?;
    let (fixture, route, _) = provision(&provider.url).await?;
    let revision = draft(&fixture, &route, "cache-ingress", 25).await?;
    let credential = fixture.issue("cache-ingress-user").await?;
    enable_dispatch(&fixture);
    let binding = headers(
        &fixture,
        credential.secret.as_deref().context("secret")?,
        &revision.revision_id,
    )?;
    provider.generation(&fixture.service, &binding, 25).await?;
    let permits = occupy_reads(&fixture.service).await?;
    reject_saturated_ingress(&fixture.service, &binding).await?;
    reject_admission(&fixture, &binding, ErrorCode::CapacityExceeded).await?;
    ensure!(
        provider.calls() == 1,
        "saturated authentication reached provider"
    );
    drop(permits);
    provider.generation(&fixture.service, &binding, 25).await?;
    ensure!(provider.calls() == 2, "read pressure was not retryable");
    fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn authority_publication_separates_both_route_and_static_key_cache_namespaces() -> Result<()>
{
    let (fixture, route, _) = provision("https://example.invalid/v1").await?;
    let revision = draft(&fixture, &route, "cache-draft", 25).await?;
    let credential = fixture.issue("cache-user").await?;
    enable_dispatch(&fixture);
    let binding = headers(
        &fixture,
        credential.secret.as_deref().context("secret")?,
        &revision.revision_id,
    )?;
    let original = admitted(&fixture, &binding).await?;
    let target = selected_target(&original).await?;
    assert_static_key(&original, &target).await?;
    let before = fixture.service.current().map_err(failure)?.revision;
    result(
        fixture
            .service
            .execute(
                fixture.operator.clone(),
                Command::Principal(
                    "unrelated-principal".try_into()?,
                    PrincipalPut {
                        operation_id: "unrelated-publication".try_into()?,
                        expected_revision: None,
                        issuer: "cache-test".into(),
                        subject: "unrelated-subject".into(),
                        installation_id: fixture.installation.clone(),
                    },
                ),
            )
            .await
            .map_err(failure)?,
    )?;
    ensure!(fixture.service.current().map_err(failure)?.revision > before);
    ensure!(
        original.revalidate().is_ok(),
        "unrelated mutation changed eligibility"
    );

    let submission = fixture
        .service
        .submission(&binding)
        .await
        .map_err(failure)?;
    let permits = occupy_reads(&fixture.service).await?;
    ensure!(
        matches!(fixture.service.admit_execution(submission, MODEL, &ApiProtocol::ChatCompletions).await,
        Err(error) if error.0.code == ErrorCode::CapacityExceeded)
    );
    // An already retained route must not reuse a key from the old authority namespace.
    ensure!(matches!(
        original.credential(&target).await,
        Err(ErrorCode::CapacityExceeded)
    ));
    ensure!(fixture.service.current().is_ok());
    drop(permits);

    let current = admitted(&fixture, &binding).await?;
    let current_target = selected_target(&current).await?;
    let permits = occupy_reads(&fixture.service).await?;
    // Loading the new route namespace must not accidentally warm the credential.
    ensure!(matches!(
        current.credential(&current_target).await,
        Err(ErrorCode::CapacityExceeded)
    ));
    drop(permits);
    assert_static_key(&current, &current_target).await?;
    let warm = admitted(&fixture, &binding).await?;
    let warm_target = selected_target(&warm).await?;
    let permits = occupy_reads(&fixture.service).await?;
    assert_static_key(&warm, &warm_target).await?;
    assert_static_key(&original, &target).await?;
    assert_static_key(&current, &current_target).await?;
    ensure!(fixture.service.current().is_ok());
    drop(permits);
    drop(warm);
    drop(current);
    drop(original);
    fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn warm_dispatch_and_retained_execution_recheck_revocation_suspension_and_scope() -> Result<()>
{
    for change in ["revoke", "suspend", "scope"] {
        let mut provider = Provider::start().await?;
        let (fixture, route, _) = provision(&provider.url).await?;
        let revision = draft(&fixture, &route, "cache-draft", 25).await?;
        let credential = fixture.issue("cache-user").await?;
        enable_dispatch(&fixture);
        let binding = headers(
            &fixture,
            credential.secret.as_deref().context("secret")?,
            &revision.revision_id,
        )?;
        provider.generation(&fixture.service, &binding, 25).await?;
        let execution = admitted(&fixture, &binding).await?;
        let target = selected_target(&execution).await?;
        assert_static_key(&execution, &target).await?;
        let command = match change {
            "revoke" => Command::Revoke(
                fixture.tenant.clone(),
                credential.credential_id,
                Mutation {
                    operation_id: "cache-revoke".try_into()?,
                    expected_revision: credential.credential_revision,
                    installation_id: fixture.installation.clone(),
                },
            ),
            "suspend" => Command::Tenant(
                fixture.tenant.clone(),
                TenantPut {
                    operation_id: "cache-suspend".try_into()?,
                    expected_revision: Some(
                        store::directory::tenant_in(
                            &fixture.db,
                            &fixture.tenant,
                            fixture.service.authority.load_budget(),
                        )
                        .await?
                        .context("tenant")?
                        .revision,
                    ),
                    state: TenantState::Suspended,
                    installation_id: fixture.installation.clone(),
                },
            ),
            _ => Command::Binding(
                fixture.tenant.clone(),
                fixture.binding.clone(),
                BindingPut {
                    operation_id: "cache-reduce-scope".try_into()?,
                    expected_revision: fixture.binding_result.resource_revision.clone(),
                    principal_id: fixture.principal.clone(),
                    role: TenantRole::TenantAdmin,
                    scope: GrantScope::Resources {
                        resources: vec![route.key()],
                    },
                    expires_at: expiry()?,
                    expected_management_owner: Some(
                        crate::tenancy::operator_principal("test-operator").map_err(failure)?,
                    ),
                    installation_id: fixture.installation.clone(),
                },
            ),
        };
        result(
            fixture
                .service
                .execute(fixture.operator.clone(), command)
                .await
                .map_err(failure)?,
        )?;
        let expected = match change {
            "revoke" => ErrorCode::Unauthorized,
            "suspend" => ErrorCode::TenantInactive,
            _ => ErrorCode::Forbidden,
        };
        let permits = occupy_reads(&fixture.service).await?;
        ensure!(matches!(execution.credential(&target).await, Err(code) if code == expected));
        ensure!(matches!(execution.admit_send(&target), Err(code) if code == expected));
        // Existing leases deny immediately. A fresh HTTP caller first needs
        // indexed authentication custody, so pressure wins before grant lookup.
        reject_saturated_ingress(&fixture.service, &binding).await?;
        ensure!(provider.calls() == 1, "{change} allowed an additional send");
        ensure!(fixture.service.current().is_ok());
        drop(permits);
        let (status, rejection) = dispatch(&fixture.service, &binding).await?;
        ensure!(
            status
                == if change == "revoke" {
                    StatusCode::UNAUTHORIZED
                } else {
                    StatusCode::FORBIDDEN
                }
        );
        ensure!(rejection["code"] == serde_json::to_value(expected)?);
        ensure!(provider.calls() == 1, "{change} allowed an additional send");
        drop(execution);
        fixture.service.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn warmed_entries_recheck_credential_and_binding_expiry_without_publication() -> Result<()> {
    for expire_binding in [false, true] {
        let mut provider = Provider::start().await?;
        let (fixture, route, _) = provision(&provider.url).await?;
        let revision = draft(&fixture, &route, "cache-draft", 25).await?;
        let credential = fixture.issue("cache-user").await?;
        enable_dispatch(&fixture);
        let binding = headers(
            &fixture,
            credential.secret.as_deref().context("secret")?,
            &revision.revision_id,
        )?;
        provider.generation(&fixture.service, &binding, 25).await?;
        let execution = admitted(&fixture, &binding).await?;
        let target = selected_target(&execution).await?;
        assert_static_key(&execution, &target).await?;
        let before = fixture.service.current().map_err(failure)?.revision;
        let publication = fixture
            .service
            .authority
            .read()
            .map_err(|code| anyhow::anyhow!("authority read: {code:?}"))?
            .read_publication();
        // Move the fixture deadline across now in the actual live views and DB.
        // Neither the publication stamp nor the immutable cache namespace changes.
        let expired = Deadline::parse(
            (Utc::now() - chrono::Duration::seconds(1))
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
                .try_into()?,
        )?;
        let (table, id) = if expire_binding {
            ("tenancy_bindings", fixture.binding.as_str())
        } else {
            ("tenancy_credentials", credential.credential_id.as_str())
        };
        let update = Query::update()
            .table(Alias::new(table))
            .value(Alias::new("expires_at"), expired.wire.as_str())
            .and_where(Expr::col(Alias::new("id")).eq(id))
            .and_where(Expr::col(Alias::new("tenant_id")).eq(fixture.tenant.as_str()))
            .to_owned();
        ensure!(
            fixture
                .db
                .execute(fixture.db.get_database_backend().build(&update))
                .await?
                .rows_affected()
                == 1
        );
        fixture
            .service
            .authority
            .mutate_views_for_test(|facts| {
                if expire_binding {
                    if let Some(binding) = facts
                        .bindings
                        .get_mut(&(fixture.tenant.clone(), fixture.binding.clone()))
                    {
                        binding.expires = expired.clone();
                    }
                } else if let Some(credential) =
                    facts.credentials.get_mut(&credential.credential_id)
                {
                    credential.expires = expired.clone();
                }
            })
            .map_err(|code| anyhow::anyhow!("expiry fixture: {code:?}"))?;
        ensure!(fixture.service.current().map_err(failure)?.revision == before);
        ensure!(
            fixture
                .service
                .authority
                .read()
                .map_err(|code| anyhow::anyhow!("authority read: {code:?}"))?
                .read_publication()
                == publication
        );
        let expected = if expire_binding {
            ErrorCode::Forbidden
        } else {
            ErrorCode::Unauthorized
        };
        let permits = occupy_reads(&fixture.service).await?;
        ensure!(matches!(execution.credential(&target).await, Err(code) if code == expected));
        ensure!(matches!(execution.admit_send(&target), Err(code) if code == expected));
        reject_saturated_ingress(&fixture.service, &binding).await?;
        drop(permits);
        let (status, rejection) = dispatch(&fixture.service, &binding).await?;
        ensure!(
            status
                == if expire_binding {
                    StatusCode::FORBIDDEN
                } else {
                    StatusCode::UNAUTHORIZED
                }
        );
        ensure!(rejection["code"] == serde_json::to_value(expected)?);
        ensure!(
            provider.calls() == 1,
            "expired authority reached the provider"
        );
        ensure!(fixture.service.current().is_ok());
        drop(execution);
        fixture.service.shutdown().await?;
    }
    Ok(())
}

async fn healthy_neighbor(
    first: &mut Fixture,
    route: &ResourceRef,
    slot: &ResourceRef,
    url: &str,
) -> Result<(Fixture, ResourceRef)> {
    first.service.shutdown().await?;
    let tenant: TenantId = "cache-healthy-tenant".try_into()?;
    let mut route = route.clone();
    route.owner_id = tenant.as_str().try_into()?;
    let mut slot = slot.clone();
    slot.owner_id = tenant.as_str().try_into()?;
    first.service.resources.provision_bytes(&first.db, &serde_json::to_vec(&json!({
        "format":1,"installation_id":first.installation,"resources":[
            {"reference":slot,"definition":{"kind":"credential","credential":{
                "type":"api_key","data":{"value":"healthy-neighbor-secret"}}}},
            {"reference":route,"definition":{"kind":"route","selector":"mock:model-a","policy":null,
                "routing":{"providers":{"mock":{"api_base":url,"api_protocol":[{"*":"chat_completions"}],"models":[{"id":"model-a"}]}}},
                "credentials":[{"provider":"mock","account":"default","credential":slot}]}}
        ]
    }))?).await?;
    first.service = Service::start_prepared(
        first.db.clone(),
        None,
        store::initial_header(&first.db, Utc::now()).await?,
        first.service.resources.clone(),
    )
    .await?;
    result(
        first
            .service
            .execute(
                first.operator.clone(),
                Command::Tenant(
                    tenant.clone(),
                    TenantPut {
                        operation_id: "cache-healthy-tenant-put".try_into()?,
                        expected_revision: None,
                        state: TenantState::Active,
                        installation_id: first.installation.clone(),
                    },
                ),
            )
            .await
            .map_err(failure)?,
    )?;
    let binding_result = result(
        first
            .service
            .execute(
                first.operator.clone(),
                Command::Binding(
                    tenant.clone(),
                    first.binding.clone(),
                    BindingPut {
                        operation_id: "cache-healthy-binding-put".try_into()?,
                        expected_revision: None,
                        principal_id: first.principal.clone(),
                        role: TenantRole::TenantAdmin,
                        scope: GrantScope::Tenant {
                            operator_pools: vec![],
                        },
                        expires_at: expiry()?,
                        expected_management_owner: None,
                        installation_id: first.installation.clone(),
                    },
                ),
            )
            .await
            .map_err(failure)?,
    )?;
    Ok((
        Fixture {
            wrapping_key: first.wrapping_key,
            service: first.service.clone(),
            db: first.db.clone(),
            operator: first.operator.clone(),
            installation: first.installation.clone(),
            tenant,
            principal: first.principal.clone(),
            binding: first.binding.clone(),
            binding_result,
        },
        route,
    ))
}

#[tokio::test]
async fn warm_configuration_corruption_refuses_dispatch_without_another_provider_send() -> Result<()>
{
    let mut provider = Provider::start().await?;
    let (mut fixture, route, slot) = provision(&provider.url).await?;
    let (neighbor, healthy_route) =
        healthy_neighbor(&mut fixture, &route, &slot, &provider.url).await?;
    let healthy_revision = draft(&neighbor, &healthy_route, "healthy-draft", 37).await?;
    let healthy_credential = neighbor.issue("healthy-client").await?;
    let revision = draft(&fixture, &route, "cache-draft", 25).await?;
    let credential = fixture.issue("cache-user").await?;
    enable_dispatch(&fixture);
    let binding = headers(
        &fixture,
        credential.secret.as_deref().context("secret")?,
        &revision.revision_id,
    )?;
    provider.generation(&fixture.service, &binding, 25).await?;
    ensure!(provider.calls() == 1);
    ensure!(fixture.service.current().is_ok());
    corrupt_configuration(&fixture, &revision.revision_id).await?;
    let (status, rejection) = dispatch(&fixture.service, &binding).await?;
    ensure!(status == StatusCode::SERVICE_UNAVAILABLE);
    ensure!(rejection["code"] == "authority_unavailable");
    ensure!(rejection["dispatch_state"] == "not_started");
    ensure!(rejection["execution_id"].is_null());
    ensure!(
        provider.calls() == 1,
        "warm corrupt configuration reached the provider"
    );
    ensure!(
        fixture.service.current().is_ok() && fixture.service.live.load(Ordering::Acquire),
        "one corrupt configuration fenced unrelated traffic"
    );
    let healthy_headers = headers(
        &neighbor,
        healthy_credential
            .secret
            .as_deref()
            .context("healthy secret")?,
        &healthy_revision.revision_id,
    )?;
    provider
        .generation_with_secret(
            &fixture.service,
            &healthy_headers,
            37,
            "healthy-neighbor-secret",
        )
        .await?;
    ensure!(provider.calls() == 2 && fixture.service.current().is_ok());
    fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn warm_configuration_and_static_key_bytes_do_not_survive_service_restart() -> Result<()> {
    for corrupt_key in [false, true] {
        let mut provider = Provider::start().await?;
        let (mut fixture, route, slot) = provision(&provider.url).await?;
        let (mut neighbor, healthy_route) =
            healthy_neighbor(&mut fixture, &route, &slot, &provider.url).await?;
        let healthy_revision = draft(&neighbor, &healthy_route, "healthy-draft", 37).await?;
        let healthy_credential = neighbor.issue("healthy-client").await?;
        let revision = draft(&fixture, &route, "cache-draft", 25).await?;
        let credential = fixture.issue("cache-user").await?;
        let token = credential.secret.as_deref().context("secret")?;
        enable_dispatch(&fixture);
        let binding = headers(&fixture, token, &revision.revision_id)?;
        provider.generation(&fixture.service, &binding, 25).await?;
        ensure!(
            fixture
                .service
                .active_revision(&fixture.operator, &fixture.tenant)
                .await
                .map_err(failure)?
                .revision_id
                .is_none(),
            "fixture configuration must remain inactive"
        );
        let before = fixture.service.current().map_err(failure)?.revision;
        if corrupt_key {
            corrupt_credential(&fixture, &slot).await?;
            // A retained static credential remains usable by the warm service;
            // configuration authentication does not change credential caching.
            provider.generation(&fixture.service, &binding, 25).await?;
        } else {
            corrupt_configuration(&fixture, &revision.revision_id).await?;
        }
        let expected_calls = if corrupt_key { 2 } else { 1 };
        ensure!(provider.calls() == expected_calls);
        fixture.service.shutdown().await?;
        let snapshot = store::initial_header(&fixture.db, Utc::now()).await?;
        ensure!(snapshot.revision == before);
        // No activation pointer: reopen the fixture with the same installation,
        // wrapping key and authority revision, but a fresh Service-local cache.
        let reopened = Service::start_prepared(
            fixture.db.clone(),
            None,
            snapshot,
            Arc::new(crate::tenancy::resources::Resources::with_key(
                fixture.installation.clone(),
                fixture.wrapping_key,
            )?),
        )
        .await?;
        fixture.service = reopened;
        neighbor.service = fixture.service.clone();
        enable_dispatch(&fixture);
        let cold_binding = headers(&fixture, token, &revision.revision_id)?;
        let (status, rejection) = dispatch(&fixture.service, &cold_binding).await?;
        ensure!(status == StatusCode::SERVICE_UNAVAILABLE);
        ensure!(!serde_json::to_string(&rejection)?.contains(SECRET));
        ensure!(
            provider.calls() == expected_calls,
            "cold corrupt bytes reached the provider"
        );
        ensure!(fixture.service.current().is_ok() && fixture.service.live.load(Ordering::Acquire));
        let healthy_headers = headers(
            &neighbor,
            healthy_credential
                .secret
                .as_deref()
                .context("healthy secret")?,
            &healthy_revision.revision_id,
        )?;
        provider
            .generation_with_secret(
                &fixture.service,
                &healthy_headers,
                37,
                "healthy-neighbor-secret",
            )
            .await?;
        ensure!(provider.calls() == expected_calls + 1 && fixture.service.current().is_ok());
        fixture.service.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn escaped_route_keeps_the_entire_revision_pin_until_its_last_clone_drops() -> Result<()> {
    let (mut fixture, route, _) = provision("https://example.invalid/v1").await?;
    fixture.service.caches = Arc::new(Caches::with_limits(
        1,
        128 * 1024 * 1024,
        256,
        8 * 1024 * 1024,
    )?);
    // Do not advance the authority namespace between these two cache loads.
    let first = draft(&fixture, &route, "cache-first", 25).await?;
    let second = draft(&fixture, &route, "cache-second", 37).await?;
    let credential = fixture.issue("cache-user").await?;
    enable_dispatch(&fixture);
    let token = credential.secret.as_deref().context("secret")?;
    let first_headers = headers(&fixture, token, &first.revision_id)?;
    let second_headers = headers(&fixture, token, &second.revision_id)?;
    let execution = admitted(&fixture, &first_headers).await?;
    let escaped = execution.route().clone();
    let caller = execution.caller();
    drop(execution);
    tokio::time::timeout(TIMEOUT, fixture.service.admission.wait_drained()).await?;
    reject_admission(&fixture, &second_headers, ErrorCode::CapacityExceeded).await?;
    ensure!(
        fixture.service.current().is_ok(),
        "pinned-cache pressure fenced authority"
    );
    ensure!(
        !escaped
            .route_chain(MODEL, &RoutingPrefs::default(), &caller)
            .await?
            .is_empty()
    );
    let last = escaped.clone();
    drop(escaped);
    reject_admission(&fixture, &second_headers, ErrorCode::CapacityExceeded).await?;
    drop(last);
    let next = admitted(&fixture, &second_headers).await?;
    let target = selected_target(&next).await?;
    assert_static_key(&next, &target).await?;
    drop(next);
    // The old revision also remains reloadable after ordinary eviction.
    drop(admitted(&fixture, &first_headers).await?);
    ensure!(fixture.service.current().is_ok());
    fixture.service.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn identical_credential_names_remain_isolated_across_tenants_and_operator_pool_owners()
-> Result<()> {
    let mut provider = Provider::start().await?;
    let (mut first, first_route, first_slot) = provision(&provider.url).await?;
    first.service.shutdown().await?;
    let tenant: TenantId = "tenant-b".try_into()?;
    let mut second_slot = first_slot.clone();
    second_slot.owner_id = "tenant-b".try_into()?;
    let mut pool_slot = first_slot.clone();
    // The pool has even the same owner ID as tenant A: only owner_kind differs.
    pool_slot.owner_kind = OwnerKind::OperatorPool;
    let mut second_route = first_route.clone();
    second_route.owner_id = "tenant-b".try_into()?;
    let mut pool_route = second_route.clone();
    pool_route.revision_id = "r2".try_into()?;
    let route_definition = |reference: &ResourceRef, slot: &ResourceRef| {
        json!({
            "reference":reference,
            "definition":{
                "kind":"route", "selector":"mock:model-a", "policy":null,
                "routing":{"providers":{"mock":{
                    "api_base":provider.url, "api_protocol":[{"*":"chat_completions"}],
                    "models":[{"id":"model-a"}]
                }}},
                "credentials":[{"provider":"mock","account":"default","credential":slot}]
            }
        })
    };
    first
        .service
        .resources
        .provision_bytes(
            &first.db,
            &serde_json::to_vec(&json!({
                "format":1, "installation_id":first.installation,
                "resources":[
                    {"reference":second_slot,"definition":{"kind":"credential","credential":{
                        "type":"api_key","data":{"value":"tenant-b-secret"}}}},
                    {"reference":pool_slot,"definition":{"kind":"credential","credential":{
                        "type":"api_key","data":{"value":"pool-secret"}}}},
                    route_definition(&second_route, &second_slot),
                    route_definition(&pool_route, &pool_slot)
                ]
            }))?,
        )
        .await?;
    first.service = Service::start_prepared(
        first.db.clone(),
        None,
        store::load(&first.db, Utc::now()).await?,
        first.service.resources.clone(),
    )
    .await?;
    result(
        first
            .service
            .execute(
                first.operator.clone(),
                Command::Tenant(
                    tenant.clone(),
                    TenantPut {
                        operation_id: "cache-create-second-tenant".try_into()?,
                        expected_revision: None,
                        state: TenantState::Active,
                        installation_id: first.installation.clone(),
                    },
                ),
            )
            .await
            .map_err(failure)?,
    )?;
    let scope = GrantScope::Tenant {
        operator_pools: vec![pool_slot.key()],
    };
    let binding_result = result(
        first
            .service
            .execute(
                first.operator.clone(),
                Command::Binding(
                    tenant.clone(),
                    first.binding.clone(),
                    BindingPut {
                        operation_id: "cache-create-second-binding".try_into()?,
                        expected_revision: None,
                        principal_id: first.principal.clone(),
                        role: TenantRole::TenantAdmin,
                        scope: scope.clone(),
                        expires_at: expiry()?,
                        expected_management_owner: None,
                        installation_id: first.installation.clone(),
                    },
                ),
            )
            .await
            .map_err(failure)?,
    )?;
    let second = Fixture {
        wrapping_key: first.wrapping_key,
        service: first.service.clone(),
        db: first.db.clone(),
        operator: first.operator.clone(),
        installation: first.installation.clone(),
        tenant,
        principal: first.principal.clone(),
        binding: first.binding.clone(),
        binding_result,
    };
    let first_revision = draft(&first, &first_route, "cache-first-tenant", 25).await?;
    let second_revision = draft(&second, &second_route, "cache-second-tenant", 37).await?;
    let pool_revision = draft(&second, &pool_route, "cache-pool-revision", 49).await?;
    let first_key = first.issue("cache-first-user").await?;
    let mut input = second.issuance("cache-second-user").await?;
    input.scope = scope;
    let second_key = issued(
        second
            .service
            .execute(
                second.operator.clone(),
                Command::Issue(second.tenant.clone(), input),
            )
            .await
            .map_err(failure)?,
    )?;
    enable_dispatch(&first);
    let first_token = first_key.secret.as_deref().context("first secret")?;
    let second_token = second_key.secret.as_deref().context("second secret")?;
    let first_headers = headers(&first, first_token, &first_revision.revision_id)?;
    let second_headers = headers(&second, second_token, &second_revision.revision_id)?;
    let pool_headers = headers(&second, second_token, &pool_revision.revision_id)?;
    // These credentials share provider/account, resource name and revision. The
    // actual Authorization header must follow the fully qualified owner binding.
    for (binding, tokens, secret) in [
        (&first_headers, 25, SECRET),
        (&second_headers, 37, "tenant-b-secret"),
        (&pool_headers, 49, "pool-secret"),
    ] {
        provider
            .generation_with_secret(&first.service, binding, tokens, secret)
            .await?;
    }
    let prepared = [
        (admitted(&second, &pool_headers).await?, 49, "pool-secret"),
        (admitted(&first, &first_headers).await?, 25, SECRET),
        (
            admitted(&second, &second_headers).await?,
            37,
            "tenant-b-secret",
        ),
    ];
    let permits = occupy_reads(&first.service).await?;
    for (execution, tokens, secret) in prepared {
        provider
            .generation_admitted(execution, tokens, secret)
            .await?;
    }
    drop(permits);
    let foreign = headers(&first, first_token, &second_revision.revision_id)?;
    let (status, rejection) = dispatch(&first.service, &foreign).await?;
    ensure!(status == StatusCode::NOT_FOUND);
    ensure!(rejection["code"] == "not_found");
    ensure!(
        provider.calls() == 6,
        "a foreign warmed revision reached the provider"
    );
    ensure!(first.service.current().is_ok());
    first.service.shutdown().await?;
    Ok(())
}
