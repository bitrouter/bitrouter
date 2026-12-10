//! Operator-pool upstream credentials whose key Core reads from its own
//! environment: Control writes, route binding, deployment and Executions sends.
use super::*;
use bitrouter_ai::control::{
    Version,
    credentials::{CredentialPut, CredentialSource},
    deployment::DeploymentPut,
    resources::ResourceWrite,
};
use bitrouter_ai::executions::{FailureClass, Outcome, Submission};
use bitrouter_ai::tenancy::{
    authority::{BindingPut, GrantScope, TenantRole},
    identity::{OwnerId, ResourceId},
    ordered::GenerationProtocol,
};
use bitrouter_sdk::control::{ControlClient, ResourceOwner};
use bitrouter_sdk::gateway::GatewayClient;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio_util::task::AbortOnDropHandle;

/// Set only in the child process of the sending test.
const PRESENT: &str = "BITROUTER_TEST_SECRET_ENV_PROVIDER_KEY";
const KEY: &str = "env-only-provider-key";
/// Set to an empty and a non-UTF-8 value in the same child.
const EMPTY: &str = "BITROUTER_TEST_SECRET_ENV_EMPTY";
const NON_UTF8: &str = "BITROUTER_TEST_SECRET_ENV_NON_UTF8";
/// Allowlisted, but never set in any test process.
const ABSENT: &str = "BITROUTER_TEST_SECRET_ENV_NEVER_SET";
const CHILD: &str =
    "tenancy::tests::resources::secret_env::pool_route_sends_the_environment_key_child";
const LIMIT: Duration = Duration::from_secs(60);

/// Loopback upstream counting every send and the sends that carried `KEY`.
struct Upstream {
    origin: String,
    sends: Arc<AtomicUsize>,
    keyed: Arc<AtomicUsize>,
    _server: AbortOnDropHandle<std::io::Result<()>>,
}

impl Upstream {
    async fn start() -> Result<Self> {
        use axum::response::IntoResponse as _;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let sends = Arc::new(AtomicUsize::new(0));
        let keyed = Arc::new(AtomicUsize::new(0));
        let (all, authenticated) = (sends.clone(), keyed.clone());
        let router = axum::Router::new().route(
            "/v1/chat/completions",
            axum::routing::post(move |headers: axum::http::HeaderMap| {
                all.fetch_add(1, Ordering::SeqCst);
                let carried = headers
                    .get(axum::http::header::AUTHORIZATION)
                    .is_some_and(|value| value == format!("Bearer {KEY}").as_str());
                if carried {
                    authenticated.fetch_add(1, Ordering::SeqCst);
                }
                async move {
                    if !carried {
                        return axum::http::StatusCode::UNAUTHORIZED.into_response();
                    }
                    axum::Json(serde_json::json!({
                        "id": "chatcmpl-env", "object": "chat.completion", "created": 0,
                        "model": "model-a",
                        "choices": [{"index": 0, "finish_reason": "stop",
                            "message": {"role": "assistant", "content": "from env"}}],
                        "usage": {"prompt_tokens": 4, "completion_tokens": 2, "total_tokens": 6}
                    }))
                    .into_response()
                }
            }),
        );
        let server =
            AbortOnDropHandle::new(tokio::spawn(
                async move { axum::serve(listener, router).await },
            ));
        Ok(Self {
            origin,
            sends,
            keyed,
            _server: server,
        })
    }
}

/// An owned installation with a Control listener, allowing `names` to reach
/// `origin`. Dropping it stops the listener.
struct Harness {
    fixture: Fixture,
    control: ControlClient,
    http: reqwest::Client,
    endpoint: String,
    token: String,
    pool: OwnerId,
    _home: tempfile::TempDir,
    _control: AbortOnDropHandle<Result<()>>,
}

/// Allow each of `names` to reach `origin` only.
fn allowlist(names: &[&str], origin: &str) -> crate::config::tenancy::TenancyConfig {
    crate::config::tenancy::TenancyConfig {
        secret_env: names
            .iter()
            .map(|name| {
                (
                    (*name).to_owned(),
                    crate::config::tenancy::SecretEnvConfig {
                        origins: vec![origin.to_owned()],
                    },
                )
            })
            .collect(),
        ..Default::default()
    }
}

impl Harness {
    async fn start(names: &[&str], origin: &str) -> Result<Self> {
        let config = allowlist(names, origin);
        let home = tempfile::tempdir()?;
        let fixture = owned_fixture(home.path(), &config).await?;
        let token = "o".repeat(32);
        let server = control_server(home.path(), &fixture.service, &token, &"d".repeat(32)).await?;
        let endpoint = format!("http://{}", server.listen());
        let control = ControlClient::new(&endpoint, &token)?;
        let serving = AbortOnDropHandle::new(tokio::spawn(
            server.serve_with_shutdown(std::future::pending()),
        ));
        Ok(Self {
            fixture,
            control,
            http: reqwest::Client::new(),
            endpoint,
            token,
            pool: "platform".try_into()?,
            _home: home,
            _control: serving,
        })
    }

    fn put(
        &self,
        token: &str,
        owner: &str,
        id: &str,
        body: serde_json::Value,
    ) -> reqwest::RequestBuilder {
        self.http
            .put(format!(
                "{}/v1beta/control/{owner}/upstream-credentials/{id}",
                self.endpoint
            ))
            .bearer_auth(token)
            .header(
                "bitrouter-installation-id",
                self.fixture.installation.as_str(),
            )
            .json(&body)
    }

    fn credential_write(&self, operation: &str, source: CredentialSource) -> Result<CredentialPut> {
        Ok(CredentialPut {
            spec_version: Version::Beta2,
            installation_id: self.fixture.installation.clone(),
            operation_id: operation.try_into()?,
            expected_revision: None,
            source,
        })
    }

    /// Create a pool credential naming `name`; its exact revision reference.
    async fn env_credential(&self, id: &str, name: &str) -> Result<ResourceRef> {
        let id: ResourceId = id.try_into()?;
        let written = self
            .control
            .put_managed_upstream_credential(
                ResourceOwner::Pool(&self.pool),
                &id,
                &self.credential_write(
                    &format!("create-{id}"),
                    CredentialSource::SecretEnv(name.into()),
                )?,
            )
            .await?;
        Ok(ResourceRef {
            owner_kind: OwnerKind::OperatorPool,
            owner_id: self.pool.clone(),
            resource_kind: ResourceKind::Credential,
            resource_id: id,
            revision_id: written.resource_revision.context("credential revision")?,
        })
    }

    fn route(
        &self,
        operation: &str,
        api_base: &str,
        credential: ResourceRef,
    ) -> Result<ResourceWrite> {
        Ok(ResourceWrite {
            operation_id: operation.try_into()?,
            installation_id: self.fixture.installation.clone(),
            expected_revision: None,
            definition: Definition::Route {
                routing: serde_json::json!({"providers": {"provider": {
                    "api_base": api_base,
                    "api_protocol": [{"*": "chat_completions"}],
                    "models": [{"id": "model-a"}]
                }}}),
                selector: "provider:model-a".into(),
                policy: None,
                credentials: vec![bitrouter_ai::tenancy::resources::CredentialBinding {
                    provider: "provider".into(),
                    account: "default".into(),
                    credential,
                }],
            },
        })
    }

    /// Bind `credential` in a pool route to `origin`, grant the tenant both
    /// pool resources, publish the tenant deployment and run `check` with a
    /// tenant Executions client and a singleton submission of it.
    async fn deploy(
        self,
        credential: ResourceRef,
        origin: &str,
        check: impl AsyncFnOnce(&GatewayClient, &Submission) -> Result<()>,
    ) -> Result<()> {
        let route_id: ResourceId = "env-route".try_into()?;
        let route = self
            .control
            .put_managed_resource(
                ResourceOwner::Pool(&self.pool),
                &route_id,
                &self.route("put-env-route", &format!("{origin}/v1"), credential.clone())?,
            )
            .await?;
        let route = ResourceRef {
            owner_kind: OwnerKind::OperatorPool,
            owner_id: self.pool.clone(),
            resource_kind: ResourceKind::Route,
            resource_id: route_id.clone(),
            revision_id: route.resource_revision.context("route revision")?,
        };
        let scope = GrantScope::Tenant {
            operator_pools: vec![route.key(), credential.key()],
        };
        let Caller::Installation(operator) = &self.fixture.operator else {
            anyhow::bail!("installation operator")
        };
        self.control
            .put_binding(
                &self.fixture.tenant,
                &self.fixture.binding,
                &BindingPut {
                    operation_id: "grant-env-route".try_into()?,
                    expected_revision: self.fixture.binding_result.resource_revision.clone(),
                    principal_id: self.fixture.principal.clone(),
                    role: TenantRole::TenantAdmin,
                    scope: scope.clone(),
                    expires_at: expiry()?,
                    expected_management_owner: Some(operator.clone()),
                    installation_id: self.fixture.installation.clone(),
                },
            )
            .await?;
        let mut issue = self.fixture.issuance("env-executor").await?;
        issue.scope = scope;
        let tenant_token = self
            .control
            .issue_credential(&self.fixture.tenant, &issue)
            .await?
            .secret
            .context("tenant token")?;
        let mut configuration = self.fixture.configuration_input("publish-env-route")?;
        configuration.document.routes = vec![route];
        let published = self
            .control
            .publish_deployment(
                &self.fixture.tenant,
                &route_id,
                &DeploymentPut {
                    configuration,
                    protocol: GenerationProtocol::ChatCompletions,
                },
            )
            .await?;
        let [target] = published.deployment_refs.as_slice() else {
            anyhow::bail!("expected one published target");
        };
        ensure!(
            published
                .candidates
                .as_ref()
                .is_some_and(|candidates| candidates
                    .iter()
                    .all(|candidate| candidate.credential == credential)),
            "deployment candidates pin the environment credential revision"
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let gateway = format!("http://{}", listener.local_addr()?);
        let inference = crate::tenancy::http::inference_router(
            axum::Router::new(),
            self.fixture.service.clone(),
        );
        self.fixture
            .service
            .dispatch_test_ready
            .store(true, Ordering::Release);
        let _inference = AbortOnDropHandle::new(tokio::spawn(async move {
            axum::serve(listener, inference).await
        }));
        let client = GatewayClient::new(&gateway, Some(&tenant_token))?;
        let submission: Submission = serde_json::from_value(serde_json::json!({
            "spec_version": "executions/1.0.0-beta.3",
            "routing": {"targets": [target]},
            "input": {"protocol": "chat_completions", "body": {
                "model": route_id,
                "messages": [{"role": "user", "content": "hello"}],
                "stream": false
            }}
        }))?;
        check(&client, &submission).await?;
        self.fixture.service.shutdown().await?;
        Ok(())
    }
}

/// The sending half runs only in a child process that holds the variable,
/// so the parallel test runner's own environment is never changed.
#[tokio::test]
async fn pool_route_sends_the_environment_key() -> Result<()> {
    let output = tokio::time::timeout(
        LIMIT,
        tokio::process::Command::new(std::env::current_exe()?)
            .args(["--exact", CHILD, "--ignored", "--nocapture"])
            .env(PRESENT, KEY)
            .env(EMPTY, "")
            .env(
                NON_UTF8,
                <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(b"\xff"),
            )
            .env_remove(ABSENT)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("bounded environment credential child timed out")??;
    ensure!(
        output.status.success(),
        "environment credential child failed:\n{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    ensure!(
        String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "child selector matched no test"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "child of pool_route_sends_the_environment_key, which sets its environment"]
async fn pool_route_sends_the_environment_key_child() -> Result<()> {
    ensure!(std::env::var(PRESENT).as_deref() == Ok(KEY));
    let upstream = Upstream::start().await?;
    // Only a present, non-empty UTF-8 value for an allowed origin is ever sent.
    let api_base = format!("{}/v1", upstream.origin);
    let resources =
        crate::tenancy::resources::Resources::with_key("installation".try_into()?, rand::random())?
            .with_secret_env(&allowlist(&[PRESENT, EMPTY, NON_UTF8], &upstream.origin))?;
    ensure!(resources.environment_secret(PRESENT, &api_base).as_deref() == Ok(KEY));
    for (name, api_base) in [
        (EMPTY, api_base.as_str()),
        (NON_UTF8, api_base.as_str()),
        (PRESENT, "http://localhost:9/v1"),
    ] {
        ensure!(
            resources.environment_secret(name, api_base) == Err(ErrorCode::CapabilityMismatch),
            "{name} at {api_base}"
        );
    }
    let harness = Harness::start(&[PRESENT], &upstream.origin).await?;
    let id: ResourceId = "provider-key".try_into()?;
    let write = harness.credential_write(
        "create-provider-key",
        CredentialSource::SecretEnv(PRESENT.into()),
    )?;
    let response = harness
        .put(
            &harness.token,
            "pools/platform",
            id.as_str(),
            serde_json::to_value(&write)?,
        )
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let credential = ResourceRef {
        owner_kind: OwnerKind::OperatorPool,
        owner_id: harness.pool.clone(),
        resource_kind: ResourceKind::Credential,
        resource_id: id.clone(),
        revision_id: harness
            .control
            .managed_resource_head(
                &harness.fixture.installation,
                ResourceOwner::Pool(&harness.pool),
                bitrouter_sdk::control::ResourceCollection::UpstreamCredentials,
                &id,
            )
            .await?
            .reference
            .revision_id,
    };
    // Neither the value nor the variable name leaves Core through a Control read.
    let head = harness
        .http
        .get(format!(
            "{}/v1beta/control/pools/platform/upstream-credentials/{id}/revisions/{}",
            harness.endpoint, credential.revision_id
        ))
        .bearer_auth(&harness.token)
        .header(
            "bitrouter-installation-id",
            harness.fixture.installation.as_str(),
        )
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    let recovered = harness
        .http
        .get(format!(
            "{}/v1beta/control/operations/create-provider-key",
            harness.endpoint
        ))
        .bearer_auth(&harness.token)
        .header(
            "bitrouter-installation-id",
            harness.fixture.installation.as_str(),
        )
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    for body in [&response, &head, &recovered] {
        ensure!(!body.contains(KEY) && !body.contains(PRESENT), "{body}");
    }
    let origin = upstream.origin.clone();
    harness
        .deploy(credential, &origin, async |client, submission| {
            let receipt = super::pinned_attribution::run(client, "env-send", submission).await?;
            ensure!(receipt.state == Outcome::Succeeded, "{receipt:?}");
            ensure!(
                upstream.sends.load(Ordering::SeqCst) == 1
                    && upstream.keyed.load(Ordering::SeqCst) == 1,
                "the upstream received the environment key exactly once"
            );
            Ok(())
        })
        .await
}

#[tokio::test]
async fn missing_environment_key_fails_as_platform_fault_without_a_send() -> Result<()> {
    ensure!(std::env::var_os(ABSENT).is_none());
    let upstream = Upstream::start().await?;
    let harness = Harness::start(&[ABSENT], &upstream.origin).await?;
    let credential = harness.env_credential("absent-key", ABSENT).await?;
    let origin = upstream.origin.clone();
    harness
        .deploy(credential, &origin, async |client, submission| {
            // The send is refused after admission; the receipt carries the cause.
            let _ = client.put_execution("env-missing", submission, None).await;
            let deadline = tokio::time::Instant::now() + LIMIT;
            let receipt = loop {
                let view = client.get_execution("env-missing").await?;
                if view.ended_at.is_some() {
                    break view.receipt.context("terminal receipt")?;
                }
                ensure!(tokio::time::Instant::now() < deadline, "not settled");
                tokio::time::sleep(Duration::from_millis(20)).await;
            };
            ensure!(receipt.state == Outcome::Failed, "{receipt:?}");
            let failure = receipt.failure.as_ref().context("failure evidence")?;
            ensure!(
                failure.class == FailureClass::PlatformFault && failure.attempt_id.is_none(),
                "{failure:?}"
            );
            ensure!(
                upstream.sends.load(Ordering::SeqCst) == 0,
                "no upstream send"
            );
            Ok(())
        })
        .await
}

#[tokio::test]
async fn control_refuses_environment_credentials_outside_operator_policy() -> Result<()> {
    let upstream = Upstream::start().await?;
    let harness = Harness::start(&[ABSENT], &upstream.origin).await?;
    let tenant_token = harness
        .fixture
        .issue("tenant-writer")
        .await?
        .secret
        .context("tenant token")?;
    let status = async |token: &str,
                        owner: &str,
                        id: &str,
                        body: serde_json::Value|
           -> Result<(u16, String)> {
        let response = harness.put(token, owner, id, body).send().await?;
        let status = response.status().as_u16();
        let error: bitrouter_ai::control::error::ErrorEnvelope = response.json().await?;
        Ok((status, error.error.code))
    };
    let write = |operation: &str, source| -> Result<serde_json::Value> {
        Ok(serde_json::to_value(
            harness.credential_write(operation, source)?,
        )?)
    };
    let operator = harness.token.clone();
    let tenant = format!("tenants/{}", harness.fixture.tenant);
    // A tenant can never name a variable of the Core process, even an
    // allowlisted one, whether it or the installation operator writes.
    for (token, operation) in [
        (&tenant_token, "tenant-writes"),
        (&operator, "operator-writes"),
    ] {
        let body = write(operation, CredentialSource::SecretEnv(ABSENT.into()))?;
        ensure!(
            status(token, &tenant, "tenant-env", body).await? == (400, "invalid_request".into()),
            "{operation}"
        );
    }
    // A pool credential names only variables the operator listed.
    let unlisted = write(
        "unlisted",
        CredentialSource::SecretEnv("BITROUTER_TEST_SECRET_ENV_UNLISTED".into()),
    )?;
    ensure!(
        status(&operator, "pools/platform", "unlisted", unlisted).await?
            == (403, "forbidden".into())
    );
    // Exactly one well-formed source.
    let mut both = write("both", CredentialSource::Secret("stored".into()))?;
    both["secret_env"] = serde_json::json!(ABSENT);
    let mut neither = write("neither", CredentialSource::Secret("stored".into()))?;
    neither.as_object_mut().context("object")?.remove("secret");
    let mut null = write("null", CredentialSource::Secret("stored".into()))?;
    null.as_object_mut().context("object")?.remove("secret");
    null["secret_env"] = serde_json::Value::Null;
    for body in [
        both,
        neither,
        null,
        write(
            "leading-digit",
            CredentialSource::SecretEnv("1_LEADING_DIGIT".into()),
        )?,
    ] {
        ensure!(
            status(&operator, "pools/platform", "malformed", body).await?
                == (400, "invalid_request".into())
        );
    }
    // An allowlisted key reaches only its own origins, whichever route owner
    // the operator writes for.
    let credential = harness.env_credential("absent-key", ABSENT).await?;
    let listed = format!("{}/v1", upstream.origin);
    let elsewhere = format!("{}/v1", upstream.origin.replace("127.0.0.1", "localhost"));
    let forbidden = |written: &std::result::Result<_, bitrouter_sdk::error::Error>| {
        matches!(written, Err(bitrouter_sdk::error::Error::Control(failure))
            if failure.status == 403
                && failure.body.as_ref().is_some_and(|body| body.error.code == "forbidden"))
    };
    let refused = harness
        .control
        .put_managed_resource(
            ResourceOwner::Pool(&harness.pool),
            &"elsewhere".try_into()?,
            &harness.route("put-elsewhere", &elsewhere, credential.clone())?,
        )
        .await;
    ensure!(forbidden(&refused), "{refused:?}");
    let tenant_route = ResourceOwner::Tenant(&harness.fixture.tenant);
    harness
        .control
        .put_managed_resource(
            tenant_route,
            &"tenant-listed".try_into()?,
            &harness.route("tenant-listed", &listed, credential.clone())?,
        )
        .await?;
    let refused = harness
        .control
        .put_managed_resource(
            tenant_route,
            &"tenant-elsewhere".try_into()?,
            &harness.route("tenant-elsewhere", &elsewhere, credential.clone())?,
        )
        .await;
    ensure!(forbidden(&refused), "{refused:?}");
    // A tenant never binds an operator-pool key in a route it writes itself.
    let refused = ControlClient::new(&harness.endpoint, &tenant_token)?
        .put_managed_resource(
            tenant_route,
            &"tenant-own".try_into()?,
            &harness.route("tenant-own", &listed, credential)?,
        )
        .await;
    ensure!(forbidden(&refused), "{refused:?}");
    harness.fixture.service.shutdown().await?;
    Ok(())
}
