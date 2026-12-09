//! Wiremock-backed coverage for the application-owned management client.

use std::sync::Arc;

use crate::gateway::providers::hosted::credentials::{Credentials, StoredCredential};
use anyhow::Context;

use crate::cloud::account::manager::CredentialManager;
use chrono::{Duration, Utc};
use serde_json::json;
use wiremock::matchers::{body_json, body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;

fn oauth_credential(base_url: &str, expires_in: Duration) -> StoredCredential {
    StoredCredential::from(Credentials {
        access_token: "oauth-access".to_owned(),
        refresh_token: Some("oauth-refresh".to_owned()),
        expires_at: Utc::now() + expires_in,
        refresh_token_expires_at: None,
        token_type: "Bearer".to_owned(),
        scope: "keys:read keys:write".to_owned(),
        client_id: "bitrouter-cli".to_owned(),
        authorization_server: base_url.to_owned(),
        namespace_id: Some("ns-1".to_owned()),
        subject: Some("user-1".to_owned()),
    })
}

async fn client_with(
    credential: StoredCredential,
) -> anyhow::Result<(tempfile::TempDir, Arc<CredentialManager>, ManagementClient)> {
    let directory = tempfile::tempdir()?;
    let manager = Arc::new(CredentialManager::with_client(
        directory.path().join("account-credentials.json"),
        reqwest::Client::new(),
    ));
    manager.save(credential).await?;
    let client = ManagementClient::from_manager(Arc::clone(&manager)).await?;
    Ok((directory, manager, client))
}

#[tokio::test]
async fn api_key_uses_me_namespace_and_decodes_response() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/namespaces/me/keys"))
        .and(header("authorization", "Bearer brk_stored.secret"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": [{
                "id": "key-1",
                "display_name": "ci",
                "key_prefix": "brk_ci",
                "scopes": ["keys:read"],
                "expires_at": null,
                "last_used_at": null,
                "revoked_at": null,
                "created_at": "2026-05-25T00:00:00Z"
            }]
        })))
        .mount(&server)
        .await;
    let (_directory, _manager, client) = client_with(StoredCredential::api_key(
        "brk_stored.secret".to_owned(),
        server.uri(),
    ))
    .await?;

    let response = client.list_keys().await?;

    let key = response.data.first().context("missing decoded API key")?;
    assert_eq!(key.display_name, "ci");
    assert_eq!(key.scopes, ["keys:read"]);
    Ok(())
}

#[tokio::test]
async fn mint_key_posts_body_and_returns_one_time_secret() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/namespaces/ns-1/keys"))
        .and(header("authorization", "Bearer oauth-access"))
        .and(body_string_contains("\"display_name\":\"ci\""))
        .and(body_string_contains("\"scopes\":[\"policy:read\"]"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "token": "brk_ci.secret",
            "id": "key-42",
            "key_prefix": "brk_ci",
            "display_name": "ci",
            "scopes": ["policy:read"],
            "expires_at": null
        })))
        .mount(&server)
        .await;
    let (_directory, _manager, client) =
        client_with(oauth_credential(&server.uri(), Duration::hours(1))).await?;

    let response = client
        .mint_key(&keys::MintApiKeyRequest {
            display_name: "ci".to_owned(),
            scopes: vec!["policy:read".to_owned()],
            expires_at: None,
        })
        .await?;

    assert_eq!(response.id, "key-42");
    assert_eq!(response.token, "brk_ci.secret");
    Ok(())
}

#[tokio::test]
async fn fresh_oauth_bearer_skips_discovery() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/namespaces/ns-1/keys"))
        .and(header("authorization", "Bearer oauth-access"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [] })))
        .mount(&server)
        .await;
    let (_directory, _manager, client) =
        client_with(oauth_credential(&server.uri(), Duration::hours(1))).await?;

    client.list_keys().await?;

    let requests = match server.received_requests().await {
        Some(requests) => requests,
        None => anyhow::bail!("wiremock did not record requests"),
    };
    assert!(
        requests
            .iter()
            .all(|request| request.url.path() != "/.well-known/oauth-authorization-server")
    );
    Ok(())
}

#[tokio::test]
async fn refresh_preserves_namespace_and_persists_rotation() -> anyhow::Result<()> {
    for namespace in [None, Some("ns-1"), Some("ns-other")] {
        let server = MockServer::start().await;
        let uri = server.uri();
        Mock::given(method("GET"))
            .and(path("/.well-known/oauth-authorization-server"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issuer": uri,
                "device_authorization_endpoint": format!("{uri}/oauth/device"),
                "token_endpoint": format!("{uri}/oauth/token")
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "rotated-access",
                "token_type": "Bearer",
                "expires_in": 3600,
                "refresh_token": "rotated-refresh",
                "scope": "keys:read",
                "namespace_id": namespace
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/namespaces/ns-1/keys"))
            .and(header("authorization", "Bearer rotated-access"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [] })))
            .mount(&server)
            .await;
        let (_directory, manager, client) =
            client_with(oauth_credential(&server.uri(), Duration::seconds(10))).await?;

        let result = client.list_keys().await;
        if namespace == Some("ns-other") {
            assert!(matches!(result, Err(Error::Auth(_))));
            assert!(matches!(client.list_keys().await, Err(Error::Auth(_))));
            let requests = server
                .received_requests()
                .await
                .context("missing recorded requests")?;
            assert!(
                requests
                    .iter()
                    .all(|request| !request.url.path().starts_with("/v1/namespaces/"))
            );
            assert_eq!(
                requests
                    .iter()
                    .filter(|request| request.url.path() == "/oauth/token")
                    .count(),
                1
            );
        } else {
            result?;
        }
        let current = manager
            .current()
            .await?
            .context("credential disappeared after refresh")?;
        let oauth = current.oauth().context("OAuth credential changed kind")?;

        assert_eq!(
            oauth.refresh_token.as_deref(),
            Some(if namespace == Some("ns-other") {
                "oauth-refresh"
            } else {
                "rotated-refresh"
            })
        );
        assert_eq!(oauth.namespace_id.as_deref(), Some("ns-1"));
    }
    Ok(())
}

#[tokio::test]
async fn manager_constructor_and_namespace_errors_stay_typed() -> anyhow::Result<()> {
    let directory = tempfile::tempdir()?;
    let empty = Arc::new(CredentialManager::with_client(
        directory.path().join("empty.json"),
        reqwest::Client::new(),
    ));
    let missing = match ManagementClient::from_manager(empty).await {
        Ok(_) => anyhow::bail!("empty manager unexpectedly built a client"),
        Err(error) => error,
    };
    assert!(matches!(missing, Error::NotSignedIn));

    let server = MockServer::start().await;
    let mut credential = oauth_credential(&server.uri(), Duration::hours(1));
    match &mut credential {
        StoredCredential::Oauth { credential } => credential.namespace_id = None,
        StoredCredential::ApiKey { .. } => anyhow::bail!("test OAuth credential changed kind"),
    }
    let (_directory, _manager, client) = client_with(credential).await?;
    let no_namespace = match client.list_keys().await {
        Ok(_) => anyhow::bail!("namespace-free OAuth request unexpectedly succeeded"),
        Err(error) => error,
    };
    assert!(matches!(no_namespace, Error::NoNamespace));
    Ok(())
}

#[tokio::test]
async fn management_http_errors_keep_wire_taxonomy() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("DELETE"))
        .and(path("/v1/namespaces/ns-1/keys/key-x"))
        .respond_with(ResponseTemplate::new(403).set_body_json(json!({
            "error": "forbidden",
            "error_description": "missing required scope: keys:write"
        })))
        .mount(&server)
        .await;
    let (_directory, _manager, client) =
        client_with(oauth_credential(&server.uri(), Duration::hours(1))).await?;

    let error = match client.revoke_key("key-x").await {
        Ok(_) => anyhow::bail!("forbidden request unexpectedly succeeded"),
        Err(error) => error,
    };

    match error {
        Error::Forbidden {
            message,
            missing_scope: Some(scope),
        } => {
            assert_eq!(scope, "keys:write");
            assert!(message.contains("keys:write"));
        }
        other => anyhow::bail!("expected typed forbidden response, got {other:?}"),
    }
    Ok(())
}

#[tokio::test]
async fn static_bearer_targets_its_namespace_or_me() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    for (namespace, segment) in [(None, "me"), (Some("ns-9"), "ns-9")] {
        Mock::given(method("GET"))
            .and(path(format!("/v1/namespaces/{segment}/keys")))
            .and(header("authorization", "Bearer brk_static.secret"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [] })))
            .expect(1)
            .mount(&server)
            .await;
        let client = ManagementClient::with_bearer(
            &format!("{}/", server.uri()),
            "brk_static.secret",
            namespace.map(str::to_owned),
        )?;
        assert_eq!(client.base_url(), server.uri());
        assert!(client.list_keys().await?.data.is_empty());
    }
    server.verify().await;
    Ok(())
}

#[test]
fn static_bearer_refuses_insecure_origins() {
    for base_url in ["http://api.example.test", "http://localhost.example.test"] {
        assert!(matches!(
            ManagementClient::with_bearer(base_url, "brk_static.secret", None),
            Err(Error::Auth(_))
        ));
    }
}

fn static_client(server: &MockServer) -> anyhow::Result<ManagementClient> {
    Ok(ManagementClient::with_bearer(
        &server.uri(),
        "brk_static.secret",
        Some("ns-1".to_owned()),
    )?)
}

#[tokio::test]
async fn sealed_secret_opens_with_the_matching_secret_key() -> anyhow::Result<()> {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;

    let secret_key = crypto_box::SecretKey::generate(&mut crypto_box::aead::OsRng);
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/byok/encryption-pubkey"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "kek_id": "x25519:0011223344556677",
            "public_key": BASE64.encode(secret_key.public_key().as_bytes()),
        })))
        .expect(1)
        .mount(&server)
        .await;
    let pubkey = static_client(&server)?.byok_encryption_pubkey().await?;

    let sealed = pubkey.seal("  sk-test-0123456789abcdef \n")?;

    assert_eq!(sealed.kek_id, "x25519:0011223344556677");
    assert_eq!(sealed.key_prefix, "sk-t…cdef");
    let ciphertext = BASE64.decode(&sealed.ciphertext_b64)?;
    let opened = secret_key
        .unseal(&ciphertext)
        .map_err(|_| anyhow::anyhow!("sealed box did not open"))?;
    assert_eq!(opened, b"sk-test-0123456789abcdef");
    assert_eq!(pubkey.seal("short")?.key_prefix, "•••••");
    assert!(matches!(pubkey.seal("  "), Err(Error::Sealing { .. })));
    let truncated = byok::EncryptionPubkey {
        kek_id: pubkey.kek_id.clone(),
        public_key: BASE64.encode([7_u8; 16]),
    };
    assert!(matches!(
        truncated.seal("sk-test"),
        Err(Error::Sealing { .. })
    ));
    server.verify().await;
    Ok(())
}

fn sealed() -> byok::SealedSecret {
    byok::SealedSecret {
        ciphertext_b64: "Y2lwaGVy".to_owned(),
        kek_id: "x25519:0011223344556677".to_owned(),
        key_prefix: "sk-t…cdef".to_owned(),
    }
}

#[tokio::test]
async fn byok_connections_round_trip_revisions() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let id = "6f1c2e4a-0000-4000-8000-000000000001";
    Mock::given(method("GET"))
        .and(path("/v1/byok/connections"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [{
            "id": id, "provider_name": "azure", "label": "prod", "revision": "rev-1",
            "key_prefix": "sk-t…cdef", "api_base": null, "config": {"deployment": "gpt"},
            "is_default": true, "created_at": "2026-12-01T00:00:00Z",
            "updated_at": "2026-12-02T00:00:00Z",
            "verification": {"supported": true, "available": true,
                "credential_revision": "c1", "config_revision": "k1", "last_check": null}
        }]})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/v1/byok/connections/azure/{id}")))
        .and(body_json(json!({
            "expected_revision": null, "label": "prod",
            "ciphertext_b64": "Y2lwaGVy", "kek_id": "x25519:0011223344556677",
            "key_prefix": "sk-t…cdef", "config": {"deployment": "gpt"}, "make_default": true
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "provider_name": "azure", "kek_id": "x25519:0011223344556677", "key_prefix": "sk-t…cdef"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/v1/byok/connections/azure/{id}/activate")))
        .and(body_json(json!({ "revision": "rev-1" })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "provider_name": "azure", "kek_id": "x25519:0011223344556677", "key_prefix": "sk-t…cdef"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("/v1/byok/connections/azure/{id}/verify")))
        .and(body_json(
            json!({ "credential_revision": "c1", "config_revision": "k1" }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "check_id": "chk-1", "credential_revision": "c1", "config_revision": "k1",
            "checked_at": "2026-12-03T00:00:00Z", "outcome": "valid", "upstream_status": 200
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path(format!("/v1/byok/connections/azure/{id}")))
        .and(body_json(json!({ "revision": "rev-1" })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "deleted": true })))
        .expect(1)
        .mount(&server)
        .await;
    let client = static_client(&server)?;

    let listed = client.list_byok_connections().await?;
    let connection = listed.data.first().context("missing connection")?;
    assert!(connection.is_default);
    assert_eq!(
        connection.verification.as_ref().map(|v| v.supported),
        Some(true)
    );
    let mut config = serde_json::Map::new();
    config.insert("deployment".to_owned(), json!("gpt"));
    client
        .save_byok_connection(
            "azure",
            id,
            &connections::SaveConnectionRequest {
                expected_revision: None,
                label: "prod".to_owned(),
                secret: sealed(),
                api_base: None,
                config: Some(config),
                make_default: true,
            },
        )
        .await?;
    let revision = connections::RevisionRequest {
        revision: "rev-1".to_owned(),
    };
    client
        .activate_byok_connection("azure", id, &revision)
        .await?;
    let check = client
        .verify_byok_connection(
            "azure",
            id,
            &connections::VerifyConnectionRequest {
                credential_revision: "c1".to_owned(),
                config_revision: "k1".to_owned(),
            },
        )
        .await?;
    assert_eq!(check.outcome, "valid");
    assert!(
        client
            .delete_byok_connection("azure", id, &revision)
            .await?
            .deleted
    );
    server.verify().await;
    Ok(())
}

#[tokio::test]
async fn custom_providers_discover_save_and_delete() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/v1/custom-providers"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "data": [{
            "slug": "lab", "display_name": "Lab", "protocol": "messages",
            "api_base": "https://lab.example.test/v1", "auth": {"kind": "x_api_key"},
            "key_prefix": "sk-t…cdef", "models": [{"id": "lab-1"}], "revision": "rev-2",
            "created_at": "2026-12-01T00:00:00Z", "updated_at": "2026-12-01T00:00:00Z"
        }]})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/custom-providers/discover"))
        .and(body_json(json!({
            "api_base": "https://lab.example.test/v1", "protocol": "chat_completions",
            "auth": {"kind": "bearer"}, "ciphertext_b64": "Y2lwaGVy",
            "kek_id": "x25519:0011223344556677"
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "models": ["lab-1"] })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/v1/custom-providers/lab"))
        .and(body_json(json!({
            "expected_revision": "rev-2", "display_name": "Lab", "protocol": "chat_completions",
            "api_base": "https://lab.example.test/v1", "auth": {"kind": "bearer"},
            "ciphertext_b64": "Y2lwaGVy", "kek_id": "x25519:0011223344556677",
            "key_prefix": "sk-t…cdef", "models": [{"id": "lab-1"}]
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "slug": "lab", "key_prefix": "sk-t…cdef"
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/v1/custom-providers/lab"))
        .and(body_json(json!({ "revision": "rev-2" })))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    let client = static_client(&server)?;
    use custom_providers::{CustomProviderAuth, CustomProviderProtocol};

    let listed = client.list_custom_providers().await?;
    let provider = listed.data.first().context("missing custom provider")?;
    assert_eq!(provider.protocol, CustomProviderProtocol::Messages);
    assert_eq!(provider.auth, CustomProviderAuth::XApiKey);
    let secret = sealed();
    let discovered = client
        .discover_custom_provider(&custom_providers::DiscoverCustomProviderRequest {
            api_base: "https://lab.example.test/v1".to_owned(),
            protocol: CustomProviderProtocol::ChatCompletions,
            auth: CustomProviderAuth::Bearer,
            ciphertext_b64: secret.ciphertext_b64.clone(),
            kek_id: secret.kek_id.clone(),
        })
        .await?;
    assert_eq!(discovered.models, ["lab-1"]);
    let saved = client
        .save_custom_provider(
            "lab",
            &custom_providers::SaveCustomProviderRequest {
                expected_revision: Some("rev-2".to_owned()),
                display_name: "Lab".to_owned(),
                protocol: CustomProviderProtocol::ChatCompletions,
                api_base: "https://lab.example.test/v1".to_owned(),
                auth: CustomProviderAuth::Bearer,
                secret,
                models: vec![custom_providers::CustomProviderModel {
                    id: "lab-1".to_owned(),
                }],
            },
        )
        .await?;
    assert_eq!(saved.slug, "lab");
    client
        .delete_custom_provider(
            "lab",
            &custom_providers::DeleteCustomProviderRequest {
                revision: "rev-2".to_owned(),
            },
        )
        .await?;
    server.verify().await;
    Ok(())
}

#[tokio::test]
async fn routing_presets_are_namespace_scoped() -> anyhow::Result<()> {
    let server = MockServer::start().await;
    let envelope = json!({
        "id": "rp-1", "name": "auto", "model": "openai/gpt-5",
        "params": {"temperature": 0.2}, "routing": {"only": ["openai"], "sort": "price"},
        "system_prompt": null, "disabled_at": null
    });
    Mock::given(method("POST"))
        .and(path("/v1/namespaces/ns-1/routing-presets"))
        .and(body_json(json!({
            "name": "auto", "model": "openai/gpt-5", "params": {"temperature": 0.2},
            "routing": {"only": ["openai"], "sort": "price"}
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(envelope.clone()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/v1/namespaces/ns-1/routing-presets"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({ "data": [envelope.clone()] })),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/v1/namespaces/ns-1/routing-presets/rp-1"))
        .and(body_json(
            json!({ "system_prompt": "be brief", "routing": {} }),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(envelope.clone()))
        .expect(1)
        .mount(&server)
        .await;
    for action in ["disable", "enable"] {
        Mock::given(method("POST"))
            .and(path(format!(
                "/v1/namespaces/ns-1/routing-presets/rp-1/{action}"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(envelope.clone()))
            .expect(1)
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/v1/namespaces/ns-1/routing-presets/rp-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(envelope.clone()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/v1/namespaces/ns-1/routing-presets/rp-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "deleted": true })))
        .expect(1)
        .mount(&server)
        .await;
    let client = static_client(&server)?;
    let mut params = serde_json::Map::new();
    params.insert("temperature".to_owned(), json!(0.2));

    let created = client
        .create_routing_preset(&routing_presets::CreateRoutingPresetRequest {
            name: "auto".to_owned(),
            model: Some("openai/gpt-5".to_owned()),
            params,
            routing: Some(routing_presets::RoutingConfig {
                only: vec!["openai".to_owned()],
                sort: Some("price".to_owned()),
                ..Default::default()
            }),
            system_prompt: None,
        })
        .await?;
    assert_eq!(created.routing.only, ["openai"]);
    assert_eq!(client.list_routing_presets().await?.data.len(), 1);
    client
        .update_routing_preset(
            "rp-1",
            &routing_presets::UpdateRoutingPresetRequest {
                system_prompt: Some("be brief".to_owned()),
                ..Default::default()
            },
        )
        .await?;
    client.disable_routing_preset("rp-1").await?;
    client.enable_routing_preset("rp-1").await?;
    assert_eq!(client.get_routing_preset("rp-1").await?.name, "auto");
    assert!(client.delete_routing_preset("rp-1").await?.deleted);
    server.verify().await;
    Ok(())
}
