//! Explicit opt-in to local framework resource authority.

pub mod capacity;
pub mod catalog;

use anyhow::{Result, ensure};
use bitrouter_ai::control::ControlScope;
use serde::Deserialize;
use std::{collections::BTreeMap, path::PathBuf};

fn valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name.bytes().enumerate().all(|(index, byte)| {
            byte == b'_' || byte.is_ascii_alphabetic() || (index > 0 && byte.is_ascii_digit())
        })
}

/// Local authority is independent of external login and commercial policy.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct TenancyConfig {
    /// Opt in to the tenant control service. Existing local startup stays unchanged.
    pub enabled: bool,
    /// Require an existing installation with this ID before startup writes.
    pub expected_installation_id: Option<String>,
    /// SHA256 of the wrapping-key environment value, encoded as lowercase hex.
    pub expected_wrapping_key_sha256: Option<String>,
    /// File-owned shared routes from the ordinary process configuration.
    pub catalog: Option<catalog::CatalogConfig>,
    /// Startup-only runtime budgets, independent of the stored directory size.
    pub capacity: capacity::CapacityConfig,
    /// Maximum candidates in an explicit ordered submission, from 1 through
    /// 64. This is a per-execution work budget; strict dispatch is bounded at 8.
    #[schemars(range(min = 1, max = 64))]
    pub ordered_attempt_limit: u8,
    /// Privileged JSON manifest imported before listeners open. Relative paths
    /// are relative to the server process's working directory, never a tenant.
    pub resource_import: Option<PathBuf>,
    /// Operator environment variable containing a stable base64 32-byte key.
    /// The secret itself is never part of configuration or resource reports.
    pub wrapping_key_env: Option<String>,
    /// Exact HTTP(S) origins allowed for tenant-managed routes. Empty keeps
    /// route provisioning operator-only; installation operators remain trusted.
    pub resource_origins: Vec<String>,
    /// Environment variables that operator-pool upstream credentials may name
    /// with `secret_env`, each with the upstream origins its value may reach.
    /// Core reads a value for each send and never stores or returns it.
    pub secret_env: BTreeMap<String, SecretEnvConfig>,
    /// Hostnames or IP addresses that tenancy-managed upstream requests may
    /// reach even when they resolve to private, loopback or link-local
    /// addresses (for example an on-premises inference server). Every other
    /// host outside the operator's own configured provider and account
    /// endpoints, `resource_origins` and `secret_env` origins must resolve
    /// only to public addresses.
    pub egress_private_hosts: Vec<String>,
    /// Maximum time for submission body upload and execution admission.
    #[serde(default = "default_submission_timeout")]
    pub submission_timeout_secs: u64,
    /// Optional total execution lifetime, starting after capacity admission.
    pub execution_timeout_secs: Option<u64>,
    /// Maximum idle provider read or blocked output handoff, independently of
    /// total execution lifetime. Progress renews this bound.
    #[serde(default = "default_stream_idle_timeout")]
    pub stream_idle_timeout_secs: u64,
    /// Optional progress floor of a caller-addressed streaming execution: Core
    /// ends it as an upstream stall when no native output arrives for this long
    /// after the upstream send or the previous output. Time blocked on a caller
    /// that does not read is not counted. Omitted, no floor applies.
    #[schemars(range(min = 1, max = 31536000))]
    pub progress_floor_secs: Option<u64>,
    /// Let turns of Responses WebSocket sessions also use WebSocket mode
    /// upstream, for `openai` at `api.openai.com` and for models that enable
    /// `compatibility.responses.websocket`. Off, every turn uses HTTP upstream.
    pub upstream_websocket: bool,
}

/// Where the value of one operator environment variable may be sent.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SecretEnvConfig {
    /// Exact HTTP(S) origins of the upstreams that may receive this secret,
    /// from 1 through 256. A route target elsewhere cannot use it.
    pub origins: Vec<String>,
}

/// Normalize one exact HTTP(S) origin: no userinfo, path, query, fragment or
/// wildcard. A trailing slash is accepted.
pub(crate) fn exact_origin(origin: &str) -> Result<String> {
    let url = url::Url::parse(origin)?;
    ensure!(
        matches!(url.scheme(), "http" | "https")
            && url.host_str().is_some()
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
            && matches!(url.path(), "" | "/")
            && !origin.bytes().any(|byte| byte.is_ascii_whitespace())
            && origin.split_once("://").is_some_and(|(_, authority)| {
                !authority.contains(['@', '\\'])
                    && authority
                        .split_once('/')
                        .is_none_or(|(_, path)| path.is_empty())
            }),
        "tenancy origin must be an exact HTTP(S) origin"
    );
    Ok(url.origin().ascii_serialization())
}

const fn default_submission_timeout() -> u64 {
    60
}
const fn default_stream_idle_timeout() -> u64 {
    120
}

impl Default for TenancyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            expected_installation_id: None,
            expected_wrapping_key_sha256: None,
            catalog: None,
            capacity: capacity::CapacityConfig::default(),
            ordered_attempt_limit: 8,
            resource_import: None,
            wrapping_key_env: None,
            resource_origins: Vec::new(),
            secret_env: BTreeMap::new(),
            egress_private_hosts: Vec::new(),
            submission_timeout_secs: default_submission_timeout(),
            execution_timeout_secs: None,
            stream_idle_timeout_secs: default_stream_idle_timeout(),
            progress_floor_secs: None,
            upstream_websocket: false,
        }
    }
}

impl TenancyConfig {
    /// Validate the supported owning-process profile before opening any store.
    ///
    /// # Errors
    /// Rejects anonymous ingress, missing operator authority, shared mode,
    /// unsupported storage configurations and local ownership platforms.
    pub fn validate(&self, config: &super::Config) -> Result<()> {
        self.capacity.validate()?;
        self.validate_lifetime()?;
        if let Some(catalog) = &self.catalog {
            ensure!(self.enabled, "configured catalog requires tenancy.enabled");
            ensure!(
                self.wrapping_key_env.is_some(),
                "configured catalog requires wrapping_key_env"
            );
            catalog.validate()?;
        }
        ensure!(
            self.resource_origins.len() <= 256,
            "too many tenancy resource origins"
        );
        ensure!(
            self.enabled || self.resource_origins.is_empty(),
            "tenancy resource origins require tenancy.enabled"
        );
        ensure!(
            self.egress_private_hosts.len() <= 256,
            "too many tenancy egress private hosts"
        );
        ensure!(
            self.enabled || self.egress_private_hosts.is_empty(),
            "tenancy egress private hosts require tenancy.enabled"
        );
        for host in &self.egress_private_hosts {
            let bare = host.trim_start_matches('[').trim_end_matches(']');
            let is_ip = bare.parse::<std::net::IpAddr>().is_ok();
            let is_name = !bare.is_empty()
                && bare.len() <= 253
                && !bare.contains(['/', ':', '@', ' ', '\\'])
                && url::Host::parse(bare).is_ok();
            ensure!(
                is_ip || is_name,
                "tenancy egress private host must be a bare hostname or IP address"
            );
        }
        let mut origins = std::collections::BTreeSet::new();
        for origin in &self.resource_origins {
            ensure!(
                origins.insert(exact_origin(origin)?),
                "duplicate tenancy resource origin"
            );
        }
        self.validate_secret_env(config)?;
        ensure!(
            self.enabled || (self.resource_import.is_none() && self.wrapping_key_env.is_none()),
            "tenancy resource provisioning requires tenancy.enabled"
        );
        ensure!(
            self.resource_import.is_none() || self.wrapping_key_env.is_some(),
            "tenancy resource import requires wrapping_key_env"
        );
        if let Some(path) = &self.resource_import {
            ensure!(
                !path.as_os_str().is_empty(),
                "tenancy resource import path is empty"
            );
        }
        if let Some(name) = &self.wrapping_key_env {
            ensure!(
                valid_env_name(name),
                "invalid tenancy wrapping key environment name"
            );
        }
        ensure!(
            self.enabled
                || (self.expected_installation_id.is_none()
                    && self.expected_wrapping_key_sha256.is_none()),
            "tenancy identity binding requires tenancy.enabled"
        );
        if !self.enabled {
            return Ok(());
        }
        ensure!(
            !config.server.skip_auth,
            "tenancy requires server.skip_auth=false"
        );
        ensure!(
            config.control.enabled
                && config
                    .control
                    .credentials
                    .iter()
                    .any(|credential| credential.scopes.contains(&ControlScope::Tenancy)),
            "tenancy requires an enabled control listener and explicit control:tenancy authority"
        );
        for credential in &config.control.credentials {
            if credential.scopes.contains(&ControlScope::Tenancy) {
                bitrouter_ai::tenancy::identity::PrincipalId::for_control_credential(
                    &credential.id,
                )?;
            }
        }
        crate::db::validate_backend_availability(&config.database.url)?;
        match url::Url::parse(&config.database.url)
            .ok()
            .as_ref()
            .map(url::Url::scheme)
        {
            Some("postgres" | "postgresql") => {}
            _ => {
                ensure!(cfg!(unix), "SQLite tenancy requires a Unix host");
                crate::tenancy::ownership::path(&config.database.url)?;
            }
        }
        if let Some(id) = &self.expected_installation_id {
            let _: bitrouter_ai::tenancy::identity::InstallationId = id.clone().try_into()?;
        }
        if let Some(hash) = &self.expected_wrapping_key_sha256 {
            ensure!(
                self.wrapping_key_env.is_some()
                    && hash.len() == 64
                    && hash
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "invalid expected wrapping key digest"
            );
        }
        Ok(())
    }

    fn validate_secret_env(&self, config: &super::Config) -> Result<()> {
        ensure!(
            self.enabled || self.secret_env.is_empty(),
            "tenancy secret_env requires tenancy.enabled"
        );
        ensure!(
            self.secret_env.len() <= 256,
            "too many tenancy secret_env names"
        );
        for (name, allowed) in &self.secret_env {
            ensure!(valid_env_name(name), "invalid tenancy secret_env name");
            // Process authority secrets never become provider credentials,
            // under any spelling a case-insensitive environment would match.
            ensure!(
                !self
                    .wrapping_key_env
                    .as_deref()
                    .is_some_and(|wrapping| wrapping.eq_ignore_ascii_case(name))
                    && !config
                        .control
                        .credentials
                        .iter()
                        .any(|credential| credential.token_env.eq_ignore_ascii_case(name)),
                "tenancy secret_env names a process authority secret"
            );
            ensure!(
                (1..=256).contains(&allowed.origins.len()),
                "tenancy secret_env requires 1 to 256 origins"
            );
            let mut origins = std::collections::BTreeSet::new();
            for origin in &allowed.origins {
                ensure!(
                    origins.insert(exact_origin(origin)?),
                    "duplicate tenancy secret_env origin"
                );
            }
        }
        Ok(())
    }

    pub(crate) async fn verify_binding(&self, db: &sea_orm::DatabaseConnection) -> Result<()> {
        use anyhow::Context;
        use sea_orm::{
            ConnectionTrait,
            sea_query::{Alias, Expr, Query},
        };
        use sea_orm_migration::SchemaManager;
        if let Some(expected) = &self.expected_wrapping_key_sha256 {
            use sha2::Digest;
            let name = self
                .wrapping_key_env
                .as_deref()
                .context("wrapping key environment missing")?;
            let key = std::env::var(name)
                .map_err(|_| anyhow::anyhow!("wrapping key environment unavailable"))?;
            ensure!(
                hex::encode(sha2::Sha256::digest(key.as_bytes())) == *expected,
                "tenancy wrapping key identity mismatch"
            );
        }
        if let Some(expected) = &self.expected_installation_id {
            ensure!(
                SchemaManager::new(db)
                    .has_table("tenancy_installation")
                    .await?,
                "expected tenancy installation is missing"
            );
            let query = Query::select()
                .column(Alias::new("installation_id"))
                .from(Alias::new("tenancy_installation"))
                .and_where(Expr::col(Alias::new("singleton")).eq(1_i32))
                .limit(2)
                .to_owned();
            let rows = db
                .query_all(db.get_database_backend().build(&query))
                .await?;
            ensure!(
                rows.len() == 1 && rows[0].try_get::<String>("", "installation_id")? == *expected,
                "tenancy installation identity mismatch"
            );
        }
        Ok(())
    }

    pub(crate) fn validate_lifetime(&self) -> Result<()> {
        ensure!(
            (1..=64).contains(&self.ordered_attempt_limit),
            "tenancy.ordered_attempt_limit must be between 1 and 64"
        );
        for (name, seconds) in [
            (
                "submission_timeout_secs",
                Some(self.submission_timeout_secs),
            ),
            ("execution_timeout_secs", self.execution_timeout_secs),
            (
                "stream_idle_timeout_secs",
                Some(self.stream_idle_timeout_secs),
            ),
            ("progress_floor_secs", self.progress_floor_secs),
        ] {
            if let Some(seconds) = seconds {
                // One year is below the runtime timer range on supported hosts.
                ensure!(
                    (1..=31_536_000).contains(&seconds),
                    "tenancy.{name} must be between 1 and 31536000 seconds"
                );
                ensure!(
                    std::time::Instant::now()
                        .checked_add(std::time::Duration::from_secs(seconds + 30))
                        .is_some(),
                    "tenancy.{name} exceeds the host clock range"
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn unsupported_route_learner_registration_is_rejected_before_startup() {
        assert!(
            crate::config::parse("tenancy:\n  learning_registrations: registrations.json\n")
                .is_err()
        );
    }

    #[test]
    fn retired_native_settings_are_rejected() {
        for name in ["ordered_native_controls", "private_adapter"] {
            let input = serde_json::json!({(name): null});
            assert!(serde_json::from_value::<super::TenancyConfig>(input).is_err());
        }
    }

    #[test]
    fn ordered_attempt_budget_defaults_to_eight_and_is_bounded() -> anyhow::Result<()> {
        let mut config = super::TenancyConfig::default();
        assert_eq!(config.ordered_attempt_limit, 8);
        for limit in [1, 8, 9, 64] {
            config.ordered_attempt_limit = limit;
            config.validate_lifetime()?;
        }
        for limit in [0, 65, u8::MAX] {
            config.ordered_attempt_limit = limit;
            assert!(config.validate_lifetime().is_err());
        }
        for value in [
            serde_json::json!(null),
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!(256),
            serde_json::json!("8"),
        ] {
            assert!(
                serde_json::from_value::<super::TenancyConfig>(
                    serde_json::json!({"ordered_attempt_limit":value})
                )
                .is_err()
            );
        }
        Ok(())
    }
    #[test]
    fn lifetime_defaults_and_invalid_bounds() -> anyhow::Result<()> {
        let defaults: super::TenancyConfig = serde_saphyr::from_str("{}")?;
        assert_eq!(defaults, super::TenancyConfig::default());
        assert_eq!(defaults.submission_timeout_secs, 60);
        assert_eq!(defaults.execution_timeout_secs, None);
        assert_eq!(defaults.stream_idle_timeout_secs, 120);
        assert_eq!(defaults.progress_floor_secs, None);
        let enabled: super::TenancyConfig = serde_saphyr::from_str("progress_floor_secs: 300")?;
        assert_eq!(enabled.progress_floor_secs, Some(300));
        enabled.validate_lifetime()?;
        assert!(defaults.resource_origins.is_empty());
        for field in [
            "submission_timeout_secs",
            "execution_timeout_secs",
            "stream_idle_timeout_secs",
            "progress_floor_secs",
        ] {
            for invalid in ["0", "31536001", "18446744073709551615"] {
                let settings: super::TenancyConfig =
                    serde_saphyr::from_str(&format!("{field}: {invalid}"))?;
                assert!(settings.validate_lifetime().is_err(), "{field}: {invalid}");
            }
            for invalid in ["-1", "18446744073709551616"] {
                assert!(
                    serde_saphyr::from_str::<super::TenancyConfig>(&format!("{field}: {invalid}"))
                        .is_err()
                );
            }
            for valid in [1, 180, 31_536_000] {
                let settings: super::TenancyConfig =
                    serde_saphyr::from_str(&format!("{field}: {valid}"))?;
                settings.validate_lifetime()?;
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn egress_private_hosts_are_bare_hosts_and_require_opt_in() -> anyhow::Result<()> {
        let config = crate::config::parse_resolved(
            "tenancy: {enabled: true}\nserver: {skip_auth: false}\ncontrol:\n  enabled: true\n  credentials:\n    - id: tenancy-operator\n      token_env: TEST_TENANCY_OPERATOR\n      scopes: [control:tenancy]\n",
        )?;
        let mut settings = config.tenancy.clone();
        assert!(settings.egress_private_hosts.is_empty());
        for host in [
            "vllm.lan",
            "inference.internal",
            "10.0.0.5",
            "::1",
            "[fd00::1]",
        ] {
            settings.egress_private_hosts = vec![host.into()];
            settings.validate(&config)?;
        }
        for host in [
            "",
            "https://vllm.lan",
            "vllm.lan:8000",
            "user@vllm.lan",
            "vllm.lan/v1",
            "bad host",
            "back\\slash",
        ] {
            settings.egress_private_hosts = vec![host.into()];
            assert!(settings.validate(&config).is_err(), "{host}");
        }
        settings.egress_private_hosts = (0..257).map(|i| format!("h{i}.lan")).collect();
        assert!(settings.validate(&config).is_err());
        settings.egress_private_hosts = vec!["vllm.lan".into()];
        settings.enabled = false;
        assert!(settings.validate(&config).is_err());
        Ok(())
    }

    #[test]
    fn resource_origins_are_bounded_exact_origins_and_require_opt_in() -> anyhow::Result<()> {
        let config = crate::config::parse_resolved(
            "tenancy: {enabled: true}\nserver: {skip_auth: false}\ncontrol:\n  enabled: true\n  credentials:\n    - id: tenancy-operator\n      token_env: TEST_TENANCY_OPERATOR\n      scopes: [control:tenancy]\n",
        )?;
        let mut settings = config.tenancy.clone();
        for origin in [
            "https://example.com",
            "http://127.0.0.1:8000/",
            "https://[::1]:8443",
            "HTTPS://EXAMPLE.COM:443/",
        ] {
            settings.resource_origins = vec![origin.into()];
            settings.validate(&config)?;
        }
        for origin in [
            "ftp://example.com",
            "https://user@example.com",
            "https://@example.com",
            "https://example.com?",
            "https://example.com#",
            "https://example.com/v1",
            "https://example.com/a/..",
            " https://example.com",
            "https://exa\tmple.com",
            "https:example.com",
            "https://example.com\\",
        ] {
            settings.resource_origins = vec![origin.into()];
            assert!(settings.validate(&config).is_err(), "{origin}");
        }
        settings.resource_origins = vec![
            "https://example.com".into(),
            "https://EXAMPLE.COM:443/".into(),
        ];
        assert!(settings.validate(&config).is_err());
        settings.resource_origins = (0..256)
            .map(|index| format!("https://host-{index}.example"))
            .collect();
        settings.validate(&config)?;
        settings
            .resource_origins
            .push("https://extra.example".into());
        assert!(settings.validate(&config).is_err());
        settings.resource_origins = vec!["https://example.com".into()];
        settings.enabled = false;
        assert!(settings.validate(&config).is_err());
        Ok(())
    }

    #[test]
    fn secret_env_names_exact_origins_and_never_an_authority_secret() -> anyhow::Result<()> {
        let config = crate::config::parse_resolved(
            "tenancy:\n  enabled: true\n  wrapping_key_env: TENANCY_WRAP_KEY\n  secret_env:\n    ANTHROPIC_API_KEY: {origins: ['https://api.anthropic.com']}\nserver: {skip_auth: false}\ncontrol:\n  enabled: true\n  credentials:\n    - id: tenancy-operator\n      token_env: TEST_TENANCY_OPERATOR\n      scopes: [control:tenancy]\n",
        )?;
        assert_eq!(
            config.tenancy.secret_env["ANTHROPIC_API_KEY"].origins,
            ["https://api.anthropic.com"]
        );
        let allowed = |name: &str, origins: &[&str]| {
            let mut settings = config.tenancy.clone();
            settings.secret_env = [(
                name.to_owned(),
                super::SecretEnvConfig {
                    origins: origins.iter().map(|origin| (*origin).to_owned()).collect(),
                },
            )]
            .into();
            settings.validate(&config).is_ok()
        };
        assert!(allowed("_PROVIDER_KEY", &["http://127.0.0.1:8000/"]));
        for (name, origins) in [
            ("1_LEADING_DIGIT", &["https://api.example.com"][..]),
            ("HAS-DASH", &["https://api.example.com"]),
            ("TENANCY_WRAP_KEY", &["https://api.example.com"]),
            ("tenancy_wrap_key", &["https://api.example.com"]),
            ("TEST_TENANCY_OPERATOR", &["https://api.example.com"]),
            ("Test_Tenancy_Operator", &["https://api.example.com"]),
            ("NO_ORIGIN", &[]),
            ("PATH_ORIGIN", &["https://api.example.com/v1"]),
            (
                "TWICE",
                &["https://api.example.com", "HTTPS://API.EXAMPLE.COM:443/"],
            ),
        ] {
            assert!(!allowed(name, origins), "{name}");
        }
        let mut disabled = config.tenancy.clone();
        disabled.enabled = false;
        disabled.wrapping_key_env = None;
        assert!(disabled.validate(&config).is_err());
        Ok(())
    }

    #[test]
    fn provisioning_settings_require_explicit_authority_and_a_key_name() -> anyhow::Result<()> {
        for source in [
            "resource_import: manifest.json",
            "wrapping_key_env: WRAP_KEY",
            "enabled: true\nresource_import: manifest.json",
            "enabled: true\nwrapping_key_env: '9BAD'",
            "enabled: true\nwrapping_key_env: ''",
        ] {
            let settings: super::TenancyConfig = serde_saphyr::from_str(source)?;
            assert!(
                settings
                    .validate(&crate::config::Config::default())
                    .is_err()
            );
        }
        let settings: super::TenancyConfig = serde_saphyr::from_str(
            "enabled: true\nresource_import: manifest.json\nwrapping_key_env: TENANCY_WRAP_KEY",
        )?;
        assert_eq!(settings.resource_import, Some("manifest.json".into()));
        assert_eq!(
            settings.wrapping_key_env.as_deref(),
            Some("TENANCY_WRAP_KEY")
        );
        Ok(())
    }

    #[test]
    fn parsing_rejects_unsafe_owner_profiles_before_opening_a_store() {
        for document in [
            "tenancy: {enabled: true}",
            "tenancy: {enabled: true}\nserver: {skip_auth: false}",
            "tenancy: {enabled: true}\nserver: {skip_auth: false}\ncontrol: {enabled: true}",
        ] {
            assert!(crate::config::parse_resolved(document).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn parsing_accepts_explicit_local_owner_without_read_or_reload_grants() -> anyhow::Result<()> {
        let document = "tenancy: {enabled: true}\nserver: {skip_auth: false}\ncontrol:\n  enabled: true\n  credentials:\n    - id: tenancy-operator\n      token_env: TEST_TENANCY_OPERATOR\n      scopes: [control:tenancy]\n";
        let config = crate::config::parse_resolved(document)?;
        assert!(config.tenancy.enabled);
        assert_eq!(
            config.control.credentials[0].scopes,
            [bitrouter_ai::control::ControlScope::Tenancy]
        );
        let oversized_second = format!(
            "{document}    - id: {}\n      token_env: SECOND_TENANCY_OPERATOR\n      scopes: [control:tenancy]\n",
            "x".repeat(120)
        );
        assert!(crate::config::parse_resolved(&oversized_second).is_err());
        for suffix in [
            "database: {url: 'sqlite::memory:'}\n",
            "database: {url: 'sqlite://a%2fb.db'}\n",
        ] {
            assert!(crate::config::parse_resolved(&format!("{document}{suffix}")).is_err());
        }
        Ok(())
    }
}
