//! Local startup configuration and credential-based provider activation.

use crate::config::{Config, RegistryConfig};
use crate::gateway::catalog::RegistryData;
use crate::gateway::catalog::types::RegistryAccess;
use crate::gateway::providers::auth::credentials::Credential;
use crate::gateway::providers::auth::file::snapshot::CredentialStore;
use crate::gateway::providers::auth::store::DEFAULT_ACCOUNT;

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

/// `providers login` is an explicit opt-in: add the provider without requiring a
/// `providers` entry. A custom registry could redirect a saved key to another
/// host, so it only enables providers that the operator declares.
pub(crate) fn enable_logged_in_providers(
    config: &mut Config,
    data: &RegistryData,
    store: &CredentialStore,
) {
    if config.registry.source() != RegistryConfig::default().source() {
        return;
    }
    for provider in &data.providers {
        if !provider.is_active() || !provider.is_public() {
            continue;
        }
        let logged_in = match provider.access() {
            RegistryAccess::ApiKey => {
                stored_api_key(store, &provider.name, DEFAULT_ACCOUNT).is_some()
            }
            _ => store.get_any(&provider.name, DEFAULT_ACCOUNT).is_some(),
        };
        if logged_in {
            config.providers.entry(provider.name.clone()).or_default();
        }
    }
}

/// Supply saved API keys to configured providers that declare none. Accounts
/// select their key by label. Providers with their own auth applier read the
/// store at request time instead.
pub(crate) fn use_stored_api_keys(config: &mut Config, store: &CredentialStore) {
    for (id, provider) in &mut config.providers {
        if provider.api_base.executions().is_some() // A remote Core has its own authority.
            || matches!(
                id.as_str(),
                "anthropic" | "claude-code" | "github-copilot" | "openai-codex" | "supergrok"
            )
        {
            continue;
        }
        if provider.accounts.is_empty() {
            if provider.api_key.is_empty()
                && let Some(key) = stored_api_key(store, id, DEFAULT_ACCOUNT)
            {
                provider.api_key = key;
            }
            continue;
        }
        for account in &mut provider.accounts {
            if account.api_key.is_empty()
                && let Some(key) = stored_api_key(store, id, &account.label)
            {
                account.api_key = key;
            }
        }
    }
}

fn stored_api_key(store: &CredentialStore, id: &str, label: &str) -> Option<String> {
    if id == crate::gateway::providers::hosted::PROVIDER_ID
        || crate::gateway::providers::retired::provider_message(id).is_some()
    {
        return None;
    }
    match store.get_any(id, label) {
        Some(Credential::ApiKey { value }) if !value.is_empty() => Some(value.clone()),
        _ => None,
    }
}

/// A saved provider credential can activate a registry provider even when
/// its environment variable is absent. The auth applier reads it at request time.
/// An inactive provider that already has a key was disabled by the operator.
pub fn activate_stored_credential_providers(config: &mut Config, store: &CredentialStore) {
    for (id, provider) in config.providers.iter_mut() {
        if provider.api_base.executions().is_some() {
            continue; // A remote Core has its own authority and endpoints.
        }
        if crate::gateway::providers::retired::provider_message(id).is_some() {
            continue;
        }
        if !provider.active
            && provider.api_key.is_empty()
            && provider.accounts.is_empty()
            && !store.labels(id).is_empty()
        {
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

    fn logged_in_store(dir: &std::path::Path) -> anyhow::Result<CredentialStore> {
        let mut store = CredentialStore::load(dir.join("oauth-tokens.json"))?;
        for (id, label, key) in [
            ("openai", DEFAULT_ACCOUNT, "stored-openai"),
            ("anthropic", DEFAULT_ACCOUNT, "stored-anthropic"),
            ("groq", "work", "stored-groq-work"),
            ("bitrouter", DEFAULT_ACCOUNT, "stored-hosted"),
            ("not-in-registry", DEFAULT_ACCOUNT, "stored-unknown"),
        ] {
            store.set(id, label, Credential::api_key(key))?;
        }
        Ok(store)
    }

    fn catalog() -> anyhow::Result<RegistryData> {
        crate::gateway::catalog::bundled::supplement(&RegistryConfig::default(), None)?
            .context("bundled registry")
    }

    #[test]
    fn login_enables_a_registry_provider_and_supplies_its_key() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = logged_in_store(dir.path())?;
        with_env("OPENAI_API_KEY", Some("ambient-openai"), || {
            let data = catalog()?;
            let mut config = zero_config();
            enable_logged_in_providers(&mut config, &data, &store);
            use_stored_api_keys(&mut config, &store);
            crate::providers::registry::apply::apply_registry(&mut config, &data);
            activate_stored_credential_providers(&mut config, &store);

            let openai = &config.providers["openai"];
            assert!(openai.active && !openai.models.is_empty());
            assert_eq!(openai.api_key, "stored-openai", "login beats ambient env");
            // Its auth applier reads the store for every request.
            assert!(config.providers["anthropic"].active);
            assert!(config.providers["anthropic"].api_key.is_empty());
            // A named account needs an `accounts` entry that selects it.
            for id in ["groq", "bitrouter", "not-in-registry"] {
                assert!(!config.providers.contains_key(id), "{id}");
            }
            Ok(())
        })
    }

    #[test]
    fn login_does_not_override_an_operator_disabled_provider() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = logged_in_store(dir.path())?;
        let data = catalog()?;
        let mut config = zero_config();
        config.providers.insert(
            "openai".into(),
            ProviderConfig {
                active: false,
                ..Default::default()
            },
        );
        enable_logged_in_providers(&mut config, &data, &store);
        use_stored_api_keys(&mut config, &store);
        crate::providers::registry::apply::apply_registry(&mut config, &data);
        activate_stored_credential_providers(&mut config, &store);
        assert!(!config.providers["openai"].active);
        Ok(())
    }

    #[test]
    fn custom_registry_cannot_enable_a_logged_in_provider() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = logged_in_store(dir.path())?;
        let mut config = zero_config();
        config.registry.url = Some("https://registry.example/registry.json".into());
        enable_logged_in_providers(&mut config, &catalog()?, &store);
        assert!(config.providers.is_empty());
        Ok(())
    }

    #[test]
    fn stored_keys_fill_only_undeclared_credentials() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = logged_in_store(dir.path())?;
        let mut config: Config = registry_json::from_value(registry_json::json!({"providers": {
            "openai": {"api_key": "declared"},
            "groq": {"accounts": [{"label": "work"}, {"label": "other", "api_key": "declared"}]},
            "bitrouter": {"api_base": "https://local.example/v1"}
        }}))?;
        use_stored_api_keys(&mut config, &store);
        assert_eq!(config.providers["openai"].api_key, "declared");
        assert!(config.providers["bitrouter"].api_key.is_empty());
        let keys: Vec<_> = config.providers["groq"]
            .accounts
            .iter()
            .map(|account| account.api_key.as_str())
            .collect();
        assert_eq!(keys, ["stored-groq-work", "declared"]);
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
