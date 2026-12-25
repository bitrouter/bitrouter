//! Project registry provider metadata into application login inputs.

use std::collections::BTreeMap;

use crate::gateway::catalog::types::{RegistryAuth, RegistryAuthKind, RegistryProvider};

/// CLI login inputs. The registry merge owns the runtime transport.
pub struct ProviderEntry {
    pub id: String,
    pub display_name: String,
    pub auth: AuthScheme,
}

pub enum AuthScheme {
    None,
    ApiKey,
    Oauth {
        params: BTreeMap<String, toml::Value>,
    },
    Native,
}

/// Resolve login inputs only for providers with a fixed endpoint.
pub fn entry_from_registry(p: &RegistryProvider) -> Result<ProviderEntry, LoadError> {
    let auth = match &p.auth {
        Some(auth) => map_auth(&p.name, auth)?,
        None => AuthScheme::ApiKey,
    };
    if p.api_base.is_none() {
        return Err(LoadError::Snapshot {
            message: format!("provider '{}' has no fixed api_base", p.name),
        });
    }
    Ok(ProviderEntry {
        id: p.name.clone(),
        display_name: p.display_name.clone().unwrap_or_else(|| p.name.clone()),
        auth,
    })
}

/// Project credential discovery and CLI login inputs from registry auth.
/// Required header and handler declarations remain validated, while runtime
/// transports retain the complete registry declaration. Device-code login needs
/// the client id, endpoints and scope in `params`; values TOML cannot represent
/// are omitted so login can report a missing parameter.
fn map_auth(provider: &str, auth: &RegistryAuth) -> Result<AuthScheme, LoadError> {
    let missing = |field: &str| LoadError::Snapshot {
        message: format!(
            "provider '{provider}' {:?} auth missing `{field}`",
            auth.kind
        ),
    };
    match auth.kind {
        RegistryAuthKind::None => Ok(AuthScheme::None),
        RegistryAuthKind::Bearer | RegistryAuthKind::Header => {
            if auth.kind == RegistryAuthKind::Header {
                auth.header.as_ref().ok_or_else(|| missing("header"))?;
            }
            auth.env.as_ref().ok_or_else(|| missing("env"))?;
            Ok(AuthScheme::ApiKey)
        }
        RegistryAuthKind::Oauth => {
            auth.handler.as_ref().ok_or_else(|| missing("handler"))?;
            Ok(AuthScheme::Oauth {
                params: auth
                    .params
                    .as_ref()
                    .map(|params| {
                        params
                            .iter()
                            // serde_json::Value → toml::Value via serde; drop any
                            // value TOML can't represent (e.g. JSON null) rather
                            // than fail the whole snapshot load.
                            .filter_map(|(k, v)| {
                                toml::Value::try_from(v).ok().map(|tv| (k.clone(), tv))
                            })
                            .collect()
                    })
                    .unwrap_or_default(),
            })
        }
        RegistryAuthKind::Native => {
            auth.handler.as_ref().ok_or_else(|| missing("handler"))?;
            Ok(AuthScheme::Native)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    fn reg(json: serde_json::Value) -> anyhow::Result<RegistryProvider> {
        Ok(serde_json::from_value(json)?)
    }

    #[test]
    fn entry_from_registry_maps_oauth_gateway() -> anyhow::Result<()> {
        // Device-code login needs the full set of public OAuth parameters.
        let provider = reg(serde_json::json!({
            "name": "github-copilot",
            "display_name": "GitHub Copilot",
            "api_base": "https://api.githubcopilot.com",
            "kind": "gateway",
            "billing": "subscription",
            "access": "local_oauth",
            "status": "active",
            "api_protocol": [
                { "claude-*": "anthropic" },
                { "gpt-5.5-codex": "responses" },
                { "*": "openai" }
            ],
            "auth": {
                "kind": "oauth",
                "handler": "github-copilot",
                "params": {
                    "client_id": "Ov23xxx",
                    "device_authorization_endpoint": "https://github.com/login/device/code",
                    "token_endpoint": "https://github.com/login/oauth/access_token"
                }
            },
            "models": []
        }))?;
        let entry = entry_from_registry(&provider).context("maps")?;
        assert_eq!(entry.id, "github-copilot");
        let AuthScheme::Oauth { params, .. } = &entry.auth else {
            anyhow::bail!("github-copilot must use an OAuth scheme");
        };
        assert!(params.contains_key("client_id"));
        assert!(params.contains_key("device_authorization_endpoint"));
        assert!(params.contains_key("token_endpoint"));
        Ok(())
    }

    #[test]
    fn login_requires_complete_explicit_api_key_metadata() -> anyhow::Result<()> {
        for auth in [
            serde_json::json!({"kind":"bearer"}),
            serde_json::json!({"kind":"header", "env":"EXAMPLE_KEY"}),
            serde_json::json!({"kind":"header", "header":"x-api-key"}),
        ] {
            let provider = reg(serde_json::json!({
                "name":"example", "api_base":"https://example.test/v1",
                "status":"active", "auth":auth, "models":[]
            }))?;
            assert!(entry_from_registry(&provider).is_err());
        }
        Ok(())
    }

    #[test]
    fn entry_from_registry_uses_implicit_bearer_auth() -> Result<(), Box<dyn std::error::Error>> {
        let provider: RegistryProvider = serde_json::from_value(serde_json::json!({
            "name": "example-provider",
            "api_base": "https://example.test/v1",
            "status": "active",
            "models": []
        }))?;
        let entry = entry_from_registry(&provider)?;
        assert!(matches!(entry.auth, AuthScheme::ApiKey));
        Ok(())
    }
}

/// Errors projecting a registry provider.
#[derive(Debug, thiserror::Error)]
pub enum LoadError {
    /// Required login metadata is missing from the provider declaration.
    #[error("invalid registry provider: {message}")]
    Snapshot {
        /// What was wrong with the provider.
        message: String,
    },
}
