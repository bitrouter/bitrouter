//! Device-flow sign-in and token revocation for a BitRouter Cloud
//! authorization server, and the `bitrouter cloud login` / `logout` entry
//! points built on them.
//!
//! [`device_login`] and [`revoke`] keep no state: the caller chooses the
//! authorization server, client id and scope through
//! [`crate::cloud::account::settings::Settings`] and decides what to store.

use anyhow::{Context, Result};
use std::sync::Arc;

use crate::gateway::providers::hosted::credentials::{
    CredentialKind, Credentials, StoredCredential,
};

use crate::cloud::account::manager::CredentialManager;
use crate::cloud::account::settings::{Settings, require_secure_url, resolve, resolve_from_env};
use crate::gateway::providers::hosted::{flow, metadata};

/// User-supplied flag values for `bitrouter cloud login` / `logout`.
/// The CLI passes them straight through.
#[derive(Default, Clone)]
pub(crate) struct LoginInputs {
    /// `--oauth-as <URL>`.
    pub authorization_server: Option<String>,
    /// `--client-id <ID>`.
    pub client_id: Option<String>,
    /// `--scope <SCOPE>`.
    pub scope: Option<String>,
    /// `--api-key <BRK_API_KEY>`.
    pub api_key: Option<String>,
}

impl std::fmt::Debug for LoginInputs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginInputs")
            .field("authorization_server", &self.authorization_server)
            .field("client_id", &self.client_id)
            .field("scope", &self.scope)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Build a fresh reqwest client preconfigured with the bitrouter
/// user-agent + sensible defaults. Centralised so every HTTP call from
/// this module sends a consistent UA (RFC 9110 §10.1.5).
pub(crate) fn http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(concat!("bitrouter/", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .context("building reqwest client")
}

/// Run the RFC 8628 device-authorization grant against
/// `settings.authorization_server` with `settings.client_id` and
/// `settings.scope`, and return the issued tokens without storing them.
///
/// The verification URL (and the user code, when the server returns no
/// `verification_uri_complete`) is printed to standard error. Build
/// `settings` with [`crate::cloud::account::settings::resolve`] so the
/// authorization server URL is validated and trimmed.
pub async fn device_login(settings: &Settings) -> Result<Credentials> {
    let client = http_client()?;
    let metadata = metadata::fetch(&client, &settings.authorization_server)
        .await
        .with_context(|| format!("fetching AS metadata for {}", settings.authorization_server))?;
    let params = flow::LoginParams {
        authorization_server: settings.authorization_server.clone(),
        client_id: settings.client_id.clone(),
        scope: settings.scope.clone(),
    };
    let token_set = flow::run_device_flow(&client, &metadata, &params, |device| {
        // RFC 8628 §3.2 — when the AS returns `verification_uri_complete`
        // (the URL with `user_code` already embedded as a query
        // parameter), the approval page auto-fills the code, so the
        // user only opens the link. Showing both the URL and "and
        // enter the code …" in that case is confusing — the page
        // already did. Only print the separate-code prompt when we
        // fall back to the bare `verification_uri`.
        eprintln!();
        if let Some(complete) = device.verification_uri_complete.as_deref() {
            eprintln!("  Open this URL in your browser:");
            eprintln!("    {complete}");
        } else {
            eprintln!("  Open this URL in your browser, then enter the code:");
            eprintln!("    {}", device.verification_uri);
            eprintln!("    Code: {}", device.user_code);
        }
        eprintln!();
        eprintln!(
            "  Waiting for authorization (the code expires in {}s)…",
            device.expires_in
        );
    })
    .await?;
    Ok(flow::credentials_from_token_set(token_set, &params))
}

/// Run the device-authorization grant against the configured AS and
/// persist the resulting tokens. Used by `bitrouter cloud login`.
pub(crate) async fn login(
    manager: Arc<CredentialManager>,
    inputs: LoginInputs,
) -> Result<StoredCredential> {
    if let Some(api_key) = inputs.api_key {
        if inputs.client_id.is_some() || inputs.scope.is_some() {
            anyhow::bail!("--api-key cannot be combined with --client-id or --scope");
        }
        let settings = resolve_from_env(inputs.authorization_server.as_deref(), None, None)?;
        let stored =
            login_api_key(Arc::clone(&manager), api_key, settings.authorization_server).await?;
        eprintln!();
        eprintln!(
            "  Signed in with an API key. Credentials saved to {}",
            manager.path().display()
        );
        return Ok(stored);
    }
    let settings = resolve_from_env(
        inputs.authorization_server.as_deref(),
        inputs.client_id.as_deref(),
        inputs.scope.as_deref(),
    )?;
    let credentials = device_login(&settings).await?;
    let stored = StoredCredential::from(credentials.clone());
    manager
        .save(stored.clone())
        .await
        .context("persisting credentials")?;
    eprintln!();
    eprintln!(
        "  Signed in. Credentials saved to {}",
        manager.path().display()
    );
    if let Some(sub) = credentials.subject.as_deref() {
        eprintln!("    subject: {sub}");
    }
    eprintln!("    scope:   {}", credentials.scope);
    Ok(stored)
}

fn validate_api_key(api_key: &str) -> Result<()> {
    let Some(value) = api_key.strip_prefix("brk_") else {
        anyhow::bail!("invalid BitRouter API key: expected brk_<token_id>.<secret>");
    };
    let mut parts = value.split('.');
    let token_id = parts.next().unwrap_or_default();
    let secret = parts.next().unwrap_or_default();
    let valid_part = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    };
    if !valid_part(token_id) || !valid_part(secret) || parts.next().is_some() {
        anyhow::bail!("invalid BitRouter API key: expected brk_<token_id>.<secret>");
    }
    Ok(())
}

pub(crate) async fn login_api_key(
    manager: Arc<CredentialManager>,
    api_key: String,
    base_url: String,
) -> Result<StoredCredential> {
    validate_api_key(&api_key)?;
    require_secure_url(&base_url)?;
    let parsed = reqwest::Url::parse(&base_url).context("parsing BitRouter Cloud base URL")?;
    if parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        anyhow::bail!(
            "BitRouter Cloud base URL must be an origin URL without credentials, query, or fragment"
        );
    }
    let base_url = parsed.as_str().trim_end_matches('/').to_owned();
    let stored = StoredCredential::api_key(api_key, base_url);
    manager
        .save(stored.clone())
        .await
        .context("persisting credentials")?;
    Ok(stored)
}

/// Revoke the stored tokens (best-effort) and clear the local file.
/// Used by `bitrouter cloud logout`.
pub(crate) async fn logout(manager: Arc<CredentialManager>, inputs: LoginInputs) -> Result<()> {
    let prior = match manager
        .current()
        .await
        .context("opening credentials store")?
    {
        Some(p) => p,
        None => {
            eprintln!("  No stored credentials; nothing to do.");
            return Ok(());
        }
    };
    if prior.kind() == CredentialKind::ApiKey {
        manager.clear().await.context("removing credentials file")?;
        eprintln!("  Signed out. Credentials file removed.");
        return Ok(());
    }
    let prior = prior
        .oauth()
        .context("stored OAuth credential is missing its token payload")?
        .clone();
    // The credential's issuer is the source of truth for revocation. Logout
    // deliberately ignores ambient OAuth settings so a changed shell cannot
    // redirect stored tokens to another origin. The CLI's explicit issuer and
    // client overrides remain available for intentional recovery workflows.
    let authorization_server = match inputs
        .authorization_server
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        Some(value) => value,
        None => &prior.authorization_server,
    };
    let client_id = match inputs
        .client_id
        .as_deref()
        .filter(|value| !value.is_empty())
    {
        Some(value) => value,
        None => &prior.client_id,
    };
    let settings = resolve(
        Some(authorization_server),
        Some(client_id),
        Some(&prior.scope),
        None,
        None,
        None,
    )?;
    // Revocation is best-effort for logout — if the AS is unreachable or
    // refuses, we still delete the local file (so logout is never blocked
    // by network).
    if let Err(error) = revoke_at(&http_client()?, &settings, &prior).await {
        tracing::debug!(error = %error, "token revocation failed during logout (ignored)");
    }
    manager.clear().await.context("removing credentials file")?;
    eprintln!("  Signed out. Credentials file removed.");
    Ok(())
}

/// Read `portal_url`, where account holders manage billing and keys, from
/// the RFC 8414 metadata of `authorization_server`. `None` when the server
/// advertises none, or a URL that is neither `https://` nor loopback.
pub async fn portal_url(authorization_server: &str) -> Result<Option<String>> {
    let authorization_server = authorization_server.trim_end_matches('/');
    let metadata = metadata::fetch(&http_client()?, authorization_server)
        .await
        .with_context(|| format!("fetching AS metadata for {authorization_server}"))?;
    Ok(metadata.portal_url)
}

/// Revoke an OAuth token pair at the authorization server and with the
/// client id that issued it (RFC 7009): the refresh token first, which
/// usually invalidates the access token too, then the access token.
///
/// Both revocations are attempted. Returns an error when the server's
/// metadata cannot be read or a revocation request cannot be sent; a
/// non-success response is ignored, as RFC 7009 §2.2 allows. Succeeds
/// without a call when the server advertises no `revocation_endpoint`.
pub async fn revoke(credentials: &Credentials) -> Result<()> {
    let settings = resolve(
        Some(&credentials.authorization_server),
        Some(&credentials.client_id),
        Some(&credentials.scope),
        None,
        None,
        None,
    )?;
    revoke_at(&http_client()?, &settings, credentials).await
}

async fn revoke_at(
    client: &reqwest::Client,
    settings: &Settings,
    credentials: &Credentials,
) -> Result<()> {
    let metadata = metadata::fetch(client, &settings.authorization_server)
        .await
        .with_context(|| format!("fetching AS metadata for {}", settings.authorization_server))?;
    let Some(endpoint) = metadata.revocation_endpoint.as_deref() else {
        // RFC 7009 is optional; nothing to call.
        return Ok(());
    };
    let mut failure = None;
    if let Some(refresh_token) = credentials.refresh_token.as_deref()
        && let Err(error) = flow::revoke(
            client,
            endpoint,
            &settings.client_id,
            refresh_token,
            "refresh_token",
        )
        .await
    {
        failure = Some(anyhow::Error::new(error).context("revoking the refresh token"));
    }
    if let Err(error) = flow::revoke(
        client,
        endpoint,
        &settings.client_id,
        &credentials.access_token,
        "access_token",
    )
    .await
    {
        failure.get_or_insert(anyhow::Error::new(error).context("revoking the access token"));
    }
    match failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use chrono::Utc;
    use serde_json::json;
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    const LOGOUT_CHILD_PATH: &str = "BITROUTER_TEST_LOGOUT_CREDENTIAL_PATH";
    const LOGOUT_OVERRIDE_AS: &str = "BITROUTER_TEST_LOGOUT_OVERRIDE_AS";
    const LOGOUT_OVERRIDE_CLIENT: &str = "BITROUTER_TEST_LOGOUT_OVERRIDE_CLIENT";

    fn test_manager() -> anyhow::Result<(tempfile::TempDir, Arc<CredentialManager>)> {
        let directory = tempfile::tempdir()?;
        let manager = CredentialManager::with_client(
            directory.path().join("account-credentials.json"),
            reqwest::Client::new(),
        );
        Ok((directory, Arc::new(manager)))
    }

    async fn logout_server() -> MockServer {
        let server = MockServer::start().await;
        let uri = server.uri();
        Mock::given(method("GET"))
            .and(path("/.well-known/oauth-authorization-server"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issuer": uri,
                "device_authorization_endpoint": format!("{uri}/oauth/device"),
                "token_endpoint": format!("{uri}/oauth/token"),
                "revocation_endpoint": format!("{uri}/oauth/revoke"),
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/revoke"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        server
    }

    fn oauth_credential(authorization_server: String, client_id: &str) -> StoredCredential {
        StoredCredential::from(Credentials {
            access_token: "stored-access".to_owned(),
            refresh_token: Some("stored-refresh".to_owned()),
            expires_at: Utc::now() + chrono::Duration::hours(1),
            refresh_token_expires_at: None,
            token_type: "Bearer".to_owned(),
            scope: "stored:scope".to_owned(),
            client_id: client_id.to_owned(),
            authorization_server,
            namespace_id: Some("ns-test".to_owned()),
            subject: Some("user-test".to_owned()),
        })
    }

    async fn received_requests(server: &MockServer) -> anyhow::Result<Vec<wiremock::Request>> {
        server
            .received_requests()
            .await
            .context("wiremock did not retain received requests")
    }

    async fn run_logout_child(
        manager: &CredentialManager,
        ambient_server: &str,
        override_server: Option<&str>,
        override_client: Option<&str>,
    ) -> anyhow::Result<()> {
        let executable = std::env::current_exe().context("resolving current test executable")?;
        let mut command = tokio::process::Command::new(executable);
        command
            .arg("--exact")
            .arg("cloud::auth::tests::logout_child_process")
            .arg("--nocapture")
            .env(LOGOUT_CHILD_PATH, manager.path())
            .env("BITROUTER_OAUTH_AS", ambient_server)
            .env("BITROUTER_OAUTH_CLIENT_ID", "ambient-client")
            .env("BITROUTER_OAUTH_SCOPE", "ambient:scope");
        match override_server {
            Some(value) => {
                command.env(LOGOUT_OVERRIDE_AS, value);
            }
            None => {
                command.env_remove(LOGOUT_OVERRIDE_AS);
            }
        }
        match override_client {
            Some(value) => {
                command.env(LOGOUT_OVERRIDE_CLIENT, value);
            }
            None => {
                command.env_remove(LOGOUT_OVERRIDE_CLIENT);
            }
        }
        let output = command
            .output()
            .await
            .context("running isolated logout test process")?;
        if !output.status.success() {
            anyhow::bail!(
                "logout child failed: stdout={} stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn logout_child_process() -> anyhow::Result<()> {
        let path = match std::env::var_os(LOGOUT_CHILD_PATH) {
            Some(path) => PathBuf::from(path),
            None => return Ok(()),
        };
        let manager = Arc::new(CredentialManager::with_client(path, reqwest::Client::new()));
        logout(
            manager,
            LoginInputs {
                authorization_server: std::env::var(LOGOUT_OVERRIDE_AS).ok(),
                client_id: std::env::var(LOGOUT_OVERRIDE_CLIENT).ok(),
                scope: None,
                api_key: None,
            },
        )
        .await
    }

    #[tokio::test]
    async fn device_login_uses_caller_settings_and_revoke_uses_issuer() -> anyhow::Result<()> {
        let server = logout_server().await;
        Mock::given(method("POST"))
            .and(path("/oauth/device"))
            .and(body_string_contains("client_id=downstream-cli"))
            .and(body_string_contains(
                "scope=inference%3Ainvoke+keys%3Awrite",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "device_code": "device",
                "user_code": "user",
                "verification_uri": "https://approve.invalid/device",
                "expires_in": 10,
                "interval": 1
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(body_string_contains("client_id=downstream-cli"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "issued-access",
                "refresh_token": "issued-refresh",
                "expires_in": 3600,
                "token_type": "Bearer",
                "scope": "inference:invoke keys:write",
                "namespace_id": "ns-issued"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let settings = resolve(
            Some(&server.uri()),
            Some("downstream-cli"),
            Some("inference:invoke keys:write"),
            None,
            None,
            None,
        )?;

        let credentials = device_login(&settings).await?;

        assert_eq!(credentials.access_token, "issued-access");
        assert_eq!(credentials.namespace_id.as_deref(), Some("ns-issued"));
        assert_eq!(credentials.client_id, "downstream-cli");
        assert_eq!(credentials.authorization_server, server.uri());

        revoke(&credentials).await?;

        let revoked = received_requests(&server)
            .await?
            .into_iter()
            .filter(|request| request.url.path() == "/oauth/revoke")
            .map(|request| String::from_utf8_lossy(&request.body).into_owned())
            .collect::<Vec<_>>();
        assert_eq!(revoked.len(), 2);
        assert!(revoked[0].contains("token=issued-refresh"));
        assert!(revoked[1].contains("token=issued-access"));
        assert!(
            revoked
                .iter()
                .all(|body| body.contains("client_id=downstream-cli"))
        );
        server.verify().await;
        Ok(())
    }

    #[tokio::test]
    async fn portal_url_is_read_from_metadata_and_must_be_secure() -> anyhow::Result<()> {
        for (advertised, expected) in [
            (
                Some("https://console.example.test/billing"),
                Some("https://console.example.test/billing"),
            ),
            (Some("http://console.example.test/billing"), None),
            (None, None),
        ] {
            let server = MockServer::start().await;
            let uri = server.uri();
            let mut metadata = json!({
                "issuer": uri,
                "device_authorization_endpoint": format!("{uri}/oauth/device"),
                "token_endpoint": format!("{uri}/oauth/token"),
            });
            if let Some(url) = advertised {
                metadata["portal_url"] = json!(url);
            }
            Mock::given(method("GET"))
                .and(path("/.well-known/oauth-authorization-server"))
                .respond_with(ResponseTemplate::new(200).set_body_json(metadata))
                .mount(&server)
                .await;
            assert_eq!(
                portal_url(&format!("{uri}/")).await?.as_deref(),
                expected,
                "{advertised:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn validates_brk_api_key_shape() {
        assert!(validate_api_key("brk_AAAAAAAAAAAAAAAA.secret").is_ok());
        assert!(validate_api_key("sk-not-bitrouter").is_err());
        assert!(validate_api_key("brk_missing-dot").is_err());
        assert!(validate_api_key("brk_.secret").is_err());
        assert!(validate_api_key("brk_token.").is_err());
        assert!(validate_api_key("brk_token.secret.extra").is_err());
        assert!(validate_api_key("brk_token.sec ret").is_err());
    }

    #[tokio::test]
    async fn api_key_login_persists_without_discovery() -> anyhow::Result<()> {
        let (_directory, manager) = test_manager()?;
        let credential = login_api_key(
            Arc::clone(&manager),
            "brk_AAAAAAAAAAAAAAAA.secret".to_owned(),
            "https://api.bitrouter.ai".to_owned(),
        )
        .await?;

        assert_eq!(credential.kind(), CredentialKind::ApiKey);
        assert_eq!(credential.base_url(), "https://api.bitrouter.ai");
        let current = manager
            .current()
            .await?
            .context("credential disappeared after API-key login")?;
        assert_eq!(current.kind(), CredentialKind::ApiKey);
        Ok(())
    }

    #[tokio::test]
    async fn api_key_login_rejects_invalid_base_url() -> anyhow::Result<()> {
        for base_url in ["https://", "https://api.bitrouter.ai/#fragment"] {
            let (_directory, manager) = test_manager()?;
            let result = login_api_key(
                Arc::clone(&manager),
                "brk_AAAAAAAAAAAAAAAA.secret".to_owned(),
                base_url.to_owned(),
            )
            .await;
            assert!(result.is_err(), "{base_url} must be rejected");
            assert!(!manager.path().exists());
        }
        Ok(())
    }

    #[tokio::test]
    async fn api_key_logout_is_local_only() -> anyhow::Result<()> {
        let (_directory, manager) = test_manager()?;
        login_api_key(
            Arc::clone(&manager),
            "brk_AAAAAAAAAAAAAAAA.secret".to_owned(),
            "https://unreachable.invalid".to_owned(),
        )
        .await?;

        logout(Arc::clone(&manager), LoginInputs::default()).await?;

        assert!(manager.current().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn oauth_logout_revokes_at_recorded_origin_despite_ambient_settings() -> anyhow::Result<()>
    {
        let recorded = logout_server().await;
        let ambient = logout_server().await;
        let (_directory, manager) = test_manager()?;
        manager
            .save(oauth_credential(recorded.uri(), "stored-client"))
            .await?;

        run_logout_child(&manager, &ambient.uri(), None, None).await?;

        let recorded_requests = received_requests(&recorded).await?;
        let ambient_requests = received_requests(&ambient).await?;
        assert_eq!(recorded_requests.len(), 3);
        assert!(ambient_requests.is_empty());
        let revoke_bodies = recorded_requests
            .iter()
            .filter(|request| request.url.path() == "/oauth/revoke")
            .map(|request| String::from_utf8_lossy(&request.body))
            .collect::<Vec<_>>();
        assert_eq!(revoke_bodies.len(), 2);
        assert!(
            revoke_bodies
                .iter()
                .all(|body| body.contains("client_id=stored-client"))
        );
        assert!(manager.current().await?.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn oauth_logout_honors_explicit_origin_and_client_override() -> anyhow::Result<()> {
        let recorded = logout_server().await;
        let override_server = logout_server().await;
        let ambient = logout_server().await;
        let (_directory, manager) = test_manager()?;
        manager
            .save(oauth_credential(recorded.uri(), "stored-client"))
            .await?;

        run_logout_child(
            &manager,
            &ambient.uri(),
            Some(&override_server.uri()),
            Some("override-client"),
        )
        .await?;

        let recorded_requests = received_requests(&recorded).await?;
        let override_requests = received_requests(&override_server).await?;
        let ambient_requests = received_requests(&ambient).await?;
        assert!(recorded_requests.is_empty());
        assert_eq!(override_requests.len(), 3);
        assert!(ambient_requests.is_empty());
        let revoke_bodies = override_requests
            .iter()
            .filter(|request| request.url.path() == "/oauth/revoke")
            .map(|request| String::from_utf8_lossy(&request.body))
            .collect::<Vec<_>>();
        assert_eq!(revoke_bodies.len(), 2);
        assert!(
            revoke_bodies
                .iter()
                .all(|body| body.contains("client_id=override-client"))
        );
        Ok(())
    }
}
