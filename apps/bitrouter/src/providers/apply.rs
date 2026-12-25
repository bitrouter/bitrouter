//! Local startup configuration and credential-based provider activation.

use crate::config::Config;
use crate::gateway::providers::auth::file::snapshot::CredentialStore;

/// With no configuration file, bind only to loopback. The registry merge
/// selects providers using their own credentials during assembly.
pub fn zero_config() -> Config {
    let mut config = Config::default();
    config.server.listen = "127.0.0.1:4356".to_string();
    config.server.skip_auth = true;
    config.inherit_defaults = true;
    config
}

/// List provider credential variables from the supplied catalog without I/O.
pub fn zero_config_env_var_providers(
    catalog: Option<&crate::gateway::catalog::RegistryData>,
) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(data) = catalog {
        for p in &data.providers {
            if !p.is_public() {
                continue;
            }
            if let Some(var) = p.env_credential_var()
                && !out.iter().any(|(_, v)| v == &var)
            {
                out.push((p.name.clone(), var));
            }
        }
    }
    out
}

/// A saved provider credential can activate a registry provider even when
/// its environment variable is absent. The auth applier reads it at request time.
pub fn activate_stored_credential_providers(config: &mut Config, store: &CredentialStore) {
    for (id, provider) in config.providers.iter_mut() {
        if provider.api_base.executions().is_some() {
            continue; // A remote Core has its own authority and endpoints.
        }
        if crate::gateway::providers::retired::provider_message(id).is_some() {
            continue;
        }
        if !provider.active && !store.labels(id).is_empty() {
            provider.active = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ProviderConfig;
    use crate::providers::test_env::with_env;
    use anyhow::Context;

    #[test]
    fn stored_credential_reactivates_keyless_provider() -> anyhow::Result<()> {
        use crate::gateway::providers::auth::credentials::Credential;
        use crate::gateway::providers::auth::file::snapshot::CredentialStore;
        use crate::gateway::providers::auth::store::DEFAULT_ACCOUNT;
        let dir = std::env::temp_dir().join(format!("br-activate-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).context("required fixture value")?;
        let mut store = CredentialStore::load(dir.join("oauth-tokens.json"))
            .context("required fixture value")?;
        // A "use your Claude Code session" login persists this marker.
        store
            .set("anthropic", DEFAULT_ACCOUNT, Credential::ClaudeCodeCli)
            .context("required fixture value")?;

        let mut config = Config::default();
        config.providers.insert(
            "anthropic".to_string(),
            ProviderConfig {
                active: false, // as the merge would leave a keyless Bearer provider
                ..ProviderConfig::default()
            },
        );
        config.providers.insert(
            "openai".to_string(),
            ProviderConfig {
                active: false,
                ..ProviderConfig::default()
            },
        );

        activate_stored_credential_providers(&mut config, &store);
        assert!(
            config.providers["anthropic"].active,
            "a stored credential must re-activate the provider for routing"
        );
        assert!(
            !config.providers["openai"].active,
            "a provider with no stored credential stays inactive"
        );
        Ok(())
    }

    #[test]
    fn gateway_client_key_does_not_enable_an_upstream() -> anyhow::Result<()> {
        with_env("BITROUTER_API_KEY", Some("fixture-client-key"), || {
            let cfg = zero_config();
            assert!(cfg.server.skip_auth);
            assert!(cfg.inherit_defaults);
            assert_eq!(cfg.server.listen, "127.0.0.1:4356");
            assert!(cfg.providers.is_empty());
            assert!(zero_config_env_var_providers(None).is_empty());
            Ok(())
        })
    }

    #[test]
    fn stored_retired_credentials_do_not_reactivate_providers() -> anyhow::Result<()> {
        use crate::gateway::providers::auth::credentials::Credential;
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("credentials.json");
        let mut store = CredentialStore::load(&path)?;
        let mut config = Config::default();
        for id in ["google-ai", "vertex"] {
            store.set(
                id,
                "saved",
                Credential::ApiKey {
                    value: "fixture-private".into(),
                },
            )?;
            config.providers.insert(
                id.into(),
                crate::config::ProviderConfig {
                    active: false,
                    ..Default::default()
                },
            );
        }
        let original = std::fs::read(&path)?;
        activate_stored_credential_providers(&mut config, &store);
        assert!(config.providers.values().all(|provider| !provider.active));
        assert_eq!(std::fs::read(&path)?, original);
        Ok(())
    }
}
