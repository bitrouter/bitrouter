//! First-run line-based configuration and the background daemon entry point.

pub mod resources;

use std::collections::BTreeSet;

use std::path::PathBuf;
use std::sync::Arc;

use crate::cloud::account::credentials::default_credentials_path;
use crate::cloud::account::manager::CredentialManager;
use crate::commands::invocation;
use crate::gateway::providers::auth::file::snapshot::CredentialStore;
use crate::gateway::providers::hosted::PROVIDER_ID;
use anyhow::{Context, Result};
use clap::ValueEnum;
use serde::Serialize;

use crate::cloud::auth::{LoginInputs, login as cloud_login};
use crate::commands::{ProviderLoginOptions, login_provider_with_options};
use crate::output::CliReport;
use crate::output::Output;
use crate::output::human::Human;

// =====================================================================
// §5 — network-free credential probe
// =====================================================================

/// The BYOK env vars the probe checks, each paired with the provider id it
/// enables. `GEMINI_API_KEY` (Google's own name), **not** `GOOGLE_API_KEY`;
/// `OPENCODE_ZEN_API_KEY` is shared by opencode-zen and opencode-go.
const PROBE_ENV_VARS: &[(&str, &str)] = &[
    ("OPENAI_API_KEY", "openai"),
    ("ANTHROPIC_API_KEY", "anthropic"),
    ("GEMINI_API_KEY", "google"),
    ("OPENROUTER_API_KEY", "openrouter"),
    ("OPENCODE_ZEN_API_KEY", "opencode-zen"),
];

/// Purely-local signals that decide "configured vs not" without any network
/// call, registry load, or `merge_registry_into`. See [`probe`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ProbeSignals {
    /// BYOK env var **names** present in the environment (e.g. `OPENAI_API_KEY`).
    pub env_keys: Vec<String>,
    /// Whether the cloud session file (`account-credentials.json`) exists.
    pub cloud_session: bool,
    /// Provider ids with at least one stored credential (subscription session,
    /// pasted key, …) in the local credential store.
    pub subscription_providers: Vec<String>,
}

impl ProbeSignals {
    /// "Configured" = at least one of the three local signals is present.
    pub fn is_configured(&self) -> bool {
        !self.env_keys.is_empty() || self.cloud_session || !self.subscription_providers.is_empty()
    }

    /// The provider ids implied by the detected env keys (e.g. `OPENAI_API_KEY`
    /// → `openai`), used to populate the result envelope.
    fn env_provider_ids(&self) -> Vec<String> {
        self.env_keys
            .iter()
            .filter_map(|var| {
                PROBE_ENV_VARS
                    .iter()
                    .find(|(v, _)| *v == var)
                    .map(|(_, id)| (*id).to_string())
            })
            .collect()
    }

    /// Every provider id onboarding can treat as already-usable: detected env
    /// providers, an active cloud session (`bitrouter`), and store providers.
    fn already_configured(&self) -> BTreeSet<String> {
        let mut set: BTreeSet<String> = self.env_provider_ids().into_iter().collect();
        if self.cloud_session {
            set.insert(PROVIDER_ID.to_string());
        }
        for id in &self.subscription_providers {
            set.insert(id.clone());
        }
        set
    }
}

/// Run the network-free credential probe (§5). Reads, in order: the BYOK env
/// vars, the cloud credentials file's existence, and the local credential
/// store's provider list. Performs **no** network I/O and never loads the
/// registry.
pub fn probe() -> ProbeSignals {
    let env_keys = detected_env_keys(|name| std::env::var(name).ok().filter(|v| !v.is_empty()));
    // File-existence check only — never reads/validates the token, never calls
    // the network.
    let cloud_session = default_credentials_path()
        .map(|p| p.exists())
        .unwrap_or(false);
    // A local marker check: the credential store is a single on-disk JSON file;
    // `providers()` lists ids with a stored credential without any refresh or
    // network call. An unresolved/unreadable store is simply "none".
    let subscription_providers = crate::provider_credentials::load_default()
        .map(|store| store.providers().into_iter().map(String::from).collect())
        .unwrap_or_default();
    ProbeSignals {
        env_keys,
        cloud_session,
        subscription_providers,
    }
}

/// The subset of [`PROBE_ENV_VARS`] whose var is present, per the injected
/// lookup. Factored out so the detection can be unit-tested without touching
/// the process environment.
fn detected_env_keys(lookup: impl Fn(&str) -> Option<String>) -> Vec<String> {
    PROBE_ENV_VARS
        .iter()
        .filter(|(var, _)| lookup(var).is_some())
        .map(|(var, _)| (*var).to_string())
        .collect()
}

// =====================================================================
// Flags (§3.2) — every wizard prompt has a flag equivalent
// =====================================================================

/// Choose whether to start the gateway after saving configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AfterAction {
    /// Start the daemon and print a paste-in snippet for an existing tool.
    Serve,
    /// Do nothing further.
    Exit,
}

impl AfterAction {
    fn as_str(self) -> &'static str {
        match self {
            AfterAction::Serve => "serve",
            AfterAction::Exit => "exit",
        }
    }
}

/// Every wizard prompt mapped to a flag — consumed by `--yes` and scriptable
/// directly. Built from `Command::Init` in `main.rs`.
#[derive(Debug, Clone, Default)]
pub struct OnboardingFlags {
    /// Config destination (`-c/--config`, otherwise resolved config or user home).
    pub config: Option<PathBuf>,
    /// Run headlessly, emitting the JSON envelope and never blocking.
    pub yes: bool,
    /// Allow overwriting an existing `bitrouter.yaml` when scaffolding.
    pub force: bool,
    /// Clear stored onboarding credentials before running.
    pub reset: bool,
    /// (Step 1) Sign in to BitRouter Cloud via device-flow OAuth.
    pub cloud_login: bool,
    /// (Step 1) Seed the cloud credential from a `brk_` API key (headless).
    pub api_key: Option<String>,
    /// (Step 1) Log in to these upstream providers by id (repeatable).
    pub providers: Vec<String>,
    /// (Step 1) API keys paired by position with `providers` (repeatable).
    pub provider_api_keys: Vec<String>,
    /// (Step 1) Accept the auto-detected credentials without prompting.
    pub use_detected: bool,
    pub resources: resources::Options,
    /// (Step 3) What to do at the end.
    pub after: Option<AfterAction>,
}

// =====================================================================
// Result envelope (§3.3) + configured-status view (§13 Q1)
// =====================================================================

/// Paste-in wiring for `after: serve` (§13 Q2 — all three shapes, labeled).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Snippet {
    /// The daemon base URL the snippets point at.
    pub base_url: String,
    /// `ANTHROPIC_BASE_URL` + `ANTHROPIC_AUTH_TOKEN` export lines.
    pub anthropic: String,
    /// `OPENAI_BASE_URL` + `OPENAI_API_KEY` export lines.
    pub openai: String,
    /// The BRO command for a gateway-routed Codex ACP adapter.
    pub codex: String,
}

/// The standard onboarding result envelope, emitted on stdout by the wizard and
/// every `--yes` run.
#[derive(Debug, Clone, Serialize)]
pub struct OnboardingReport {
    /// Always `"onboarding"`.
    pub action: &'static str,
    /// Provider ids now usable (detected, pre-existing, or freshly set up).
    pub providers_configured: Vec<String>,
    /// Providers that would need an interactive human (OAuth device/PKCE, a
    /// claude-code session import) and were reported-and-skipped, not attempted.
    pub providers_skipped_interactive: Vec<String>,
    /// Deprecated field: always empty; selecting an agent never installs it.
    pub harnesses_installed: Vec<String>,
    /// Agent configuration selected here, without a connection claim.
    pub agents_selected: Vec<String>,
    pub resources: Vec<resources::Outcome>,
    /// Readiness evidence when the finish action ensured the daemon was running.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub daemon: Option<crate::output::reports::daemon::DaemonActionReport>,
    /// `"launch"` | `"serve"` | `"exit"`.
    pub after: String,
    /// The paste-in snippet for `after: serve`; `null` otherwise.
    pub snippet: Option<Snippet>,
    /// Present only when this invocation saved the file. Saving does not
    /// establish that an existing daemon consumed it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_activation: Option<crate::output::reports::config::ConfigActivation>,
}

impl CliReport for OnboardingReport {
    fn render(&self, h: &mut Human<'_>) -> std::io::Result<()> {
        if self.config_activation.is_some() {
            h.line("onboarding configuration saved")?;
        } else {
            h.line("onboarding configuration not saved")?;
        }
        h.field(
            "providers",
            if self.providers_configured.is_empty() {
                "(none)".to_string()
            } else {
                self.providers_configured.join(", ")
            },
        )?;
        if !self.providers_skipped_interactive.is_empty() {
            h.field("skipped", self.providers_skipped_interactive.join(", "))?;
        }
        h.field(
            "agents selected",
            if self.agents_selected.is_empty() {
                "(none)".to_string()
            } else {
                self.agents_selected.join(", ")
            },
        )?;
        h.field("after", &self.after)?;
        for resource in &self.resources {
            h.field(resource.kind, resource.status)?;
            if let Some(target) = &resource.target {
                h.field("target", target)?;
            }
            if let Some(receipt) = &resource.receipt {
                h.field(
                    "receipt",
                    serde_json::to_string(receipt).map_err(std::io::Error::other)?,
                )?;
            }
            if let Some(failure) = &resource.failure {
                h.note(failure)?;
            }
            if let Some(reason) = resource.reason {
                h.field("reason", reason)?;
            }
        }
        if let Some(daemon) = &self.daemon {
            daemon.render(h)?;
        }
        if let Some(snippet) = &self.snippet {
            h.blank()?;
            h.line(&format!("paste-in wiring ({}):", snippet.base_url))?;
            h.blank()?;
            h.line("  Anthropic / Claude Code:")?;
            for l in snippet.anthropic.lines() {
                h.line(&format!("    {l}"))?;
            }
            h.line("  OpenAI SDK:")?;
            for l in snippet.openai.lines() {
                h.line(&format!("    {l}"))?;
            }
            h.line("  Codex ACP adapter (stdio):")?;
            for l in snippet.codex.lines() {
                h.line(&format!("    {l}"))?;
            }
        }
        if self.config_activation.is_some() {
            h.note(&format!(
                "Run `{} status` to inspect whether the saved configuration is active or requires reload/restart.",
                invocation::name()
            ))
        } else {
            Ok(())
        }
    }
}

/// Compact credential summary used inside the wizard.
#[derive(Debug, Clone, Serialize)]
pub struct OnboardingStatusReport {
    /// Always `"status"`.
    pub action: &'static str,
    /// Always `true` here — this report is only built for a configured user.
    pub configured: bool,
    /// The local credential signals that made the probe report "configured".
    pub signals: Vec<String>,
    /// The one-line next-step hint.
    pub hint: String,
}

impl OnboardingStatusReport {
    fn from_signals(signals: &ProbeSignals) -> Self {
        let mut parts = Vec::new();
        if signals.cloud_session {
            parts.push("cloud session".to_string());
        }
        if !signals.subscription_providers.is_empty() {
            parts.push(format!(
                "providers: {}",
                signals.subscription_providers.join(", ")
            ));
        }
        if !signals.env_keys.is_empty() {
            parts.push(format!("env: {}", signals.env_keys.join(", ")));
        }
        Self {
            action: "status",
            configured: true,
            signals: parts,
            hint: format!(
                "run `{}` to ensure the background daemon is ready",
                invocation::name()
            ),
        }
    }
}

impl CliReport for OnboardingStatusReport {
    fn render(&self, h: &mut Human<'_>) -> std::io::Result<()> {
        h.line(&format!(
            "BitRouter is configured ({}) — {}",
            if self.signals.is_empty() {
                "credentials present".to_string()
            } else {
                self.signals.join("; ")
            },
            self.hint,
        ))
    }
}

// =====================================================================
// Entry points
// =====================================================================

/// Ensure a configured daemon is ready, or complete first-run onboarding.
pub async fn entry(output: &Output) -> Result<()> {
    if let Ok(home) = crate::paths::runtime_home() {
        crate::paths::check_gateway_home(&home)?;
    }
    crate::prompt::interruptible(entry_inner(output)).await
}

async fn entry_inner(output: &Output) -> Result<()> {
    let path = config_path(None)?;
    if let Some(home) = path.parent() {
        crate::paths::check_gateway_home(home)?;
    }
    let source = crate::daemon_locator::selected_source(None)?;
    if path.is_file() {
        return emit(output, &crate::daemon::ensure_started(&source).await?);
    }
    let signals = probe();
    // A live source-owned runtime already holds its configuration and keys.
    // Its client need not re-export a one-shot startup key or recreate YAML.
    if (source.is_default() && signals.is_configured())
        || crate::daemon_locator::locate_source(&source)
            .await?
            .is_some()
    {
        return emit(output, &crate::daemon::ensure_started(&source).await?);
    }
    if crate::prompt::terminal() {
        let manager = crate::cloud::default_manager()?;
        run_interactive(
            OnboardingFlags {
                config: Some(path),
                after: Some(AfterAction::Serve),
                ..Default::default()
            },
            &signals,
            output,
            manager,
        )
        .await
    } else {
        print_hint();
        anyhow::bail!(
            "setup needs stdin and stderr terminals; run `{} init --yes` with explicit credential flags, or provide a valid bitrouter.yaml",
            invocation::name()
        )
    }
}

/// Find the onboarding destination without requiring a config to exist yet.
pub(crate) fn config_path(explicit: Option<&std::path::Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(std::path::absolute(path)?);
    }
    if let Ok(crate::paths::ConfigSource::File(path)) = crate::paths::resolve_config(None) {
        return Ok(path);
    }
    let local = std::env::current_dir()?.join("bitrouter.yaml");
    if local.is_file() {
        return Ok(local);
    }
    Ok(std::path::absolute(
        crate::paths::runtime_home()?.join("bitrouter.yaml"),
    )?)
}

/// Persist onboarding atomically; an interrupted wizard never marks itself complete.
/// Write the configured providers into the Router configuration.
/// `hosted_api_base` points the hosted provider at the hosted account chosen
/// in the wizard, when that account is not the hosted provider itself.
fn save_config(
    flags: &OnboardingFlags,
    providers: &BTreeSet<String>,
    hosted_api_base: Option<&str>,
) -> Result<PathBuf> {
    use std::io::Write;
    let path = config_path(flags.config.as_deref())?;
    if let Some(parent) = path.parent() {
        crate::paths::claim_gateway_home(parent)?;
        if !parent.exists() {
            crate::paths::ensure_home_directory(parent)?;
        }
    }
    // Serialize config publication with MCP edits and the policy/router writers.
    let _publication_lock = crate::policy_source::acquire_publication_lock(&path)?;
    let existing = path.is_file();
    let text = if existing && !flags.force {
        std::fs::read_to_string(&path)?
    } else {
        crate::commands::STARTER_CONFIG.to_string()
    };
    let mut value: serde_json::Value = serde_saphyr::from_str(&text)?;
    if value.is_null() {
        value = serde_json::json!({});
    }
    let original = value.clone();
    let root = value
        .as_object_mut()
        .context("configuration must be a YAML mapping")?;
    if !providers.is_empty() {
        let entries = root
            .entry("providers")
            .or_insert_with(|| serde_json::json!({}));
        let entries = entries
            .as_object_mut()
            .context("providers must be a YAML mapping")?;
        for provider in providers {
            let entry = entries.entry(provider.clone()).or_insert_with(|| {
                if provider == PROVIDER_ID {
                    serde_json::json!({"auto_discover": true})
                } else {
                    serde_json::json!({})
                }
            });
            if provider == PROVIDER_ID
                && let Some(api_base) = hosted_api_base
                && let Some(entry) = entry.as_object_mut()
            {
                entry.insert("api_base".to_owned(), serde_json::json!(api_base));
            }
        }
    }
    if existing && !flags.force && value == original {
        let _: crate::config::Config = serde_saphyr::from_str(&text)?;
        note(&format!(
            "using saved Router configuration in {}",
            path.display()
        ));
        return Ok(path);
    }
    let serialized = serde_saphyr::to_string(&value)?;
    // Reject invalid edits before replacing a working configuration.
    let _: crate::config::Config = serde_saphyr::from_str(&serialized)?;
    let parent = path.parent().context("configuration path has no parent")?;
    if !parent.exists() {
        crate::paths::ensure_home_directory(parent)?;
    }
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(serialized.as_bytes())?;
    temp.as_file().sync_all()?;
    temp.persist(&path)
        .with_context(|| format!("saving {}", path.display()))?;
    note(&format!("saved Router configuration in {}", path.display()));
    Ok(path)
}

/// `bitrouter init [flags]`. Runs the wizard interactively, or headlessly when
/// `--yes` is set (or no TTY is attached). `--reset` clears credentials first.
pub async fn run(flags: OnboardingFlags, output: &Output) -> Result<()> {
    crate::prompt::interruptible(run_inner(flags, output)).await
}

async fn run_inner(mut flags: OnboardingFlags, output: &Output) -> Result<()> {
    if let Ok(home) = crate::paths::runtime_home() {
        crate::paths::check_gateway_home(&home)?;
    }
    let config = config_path(flags.config.as_deref())?;
    if let Some(parent) = config.parent() {
        crate::paths::check_gateway_home(parent)?;
    }
    flags
        .resources
        .validate(!flags.yes && crate::prompt::terminal())?;
    anyhow::ensure!(
        flags.provider_api_keys.len() <= flags.providers.len(),
        "each --provider-api-key needs a paired --provider"
    );
    if let Some(home) = config.parent() {
        crate::paths::claim_gateway_home(home)?;
    }
    flags.config = Some(config);
    let manager = crate::cloud::default_manager()?;
    if flags.reset {
        reset_credentials(flags.yes, crate::prompt::terminal()).await?;
    }
    if flags.yes {
        return run_headless(flags, output, manager).await;
    }
    if crate::prompt::terminal() {
        let signals = probe();
        run_interactive(flags, &signals, output, manager).await
    } else {
        run_headless(flags, output, manager).await
    }
}

// =====================================================================
// §4 — headless runner
// =====================================================================

async fn run_headless(
    flags: OnboardingFlags,
    output: &Output,
    manager: Arc<CredentialManager>,
) -> Result<()> {
    let signals = probe();
    // Already-present credentials always count (spec §4: "consume
    // already-present credentials + flag-supplied keys").
    let mut configured = signals.already_configured();
    let mut skipped: Vec<String> = Vec::new();

    // --- Step 1: credentials (flag-driven; interactive OAuth reported-and-skipped) ---
    apply_flag_credentials(&flags, &mut configured, &mut skipped, true, manager).await?;

    // Headless runs never select a hosted account from the registry.
    let path = save_config(&flags, &configured, None)?;
    let resources = resources::run(&flags.resources, &path, false).await?;
    let incomplete = resources.iter().any(|resource| resource.status == "failed");
    let after = flags.after.unwrap_or(AfterAction::Exit);
    let report = OnboardingReport {
        action: "onboarding",
        providers_configured: configured.into_iter().collect(),
        providers_skipped_interactive: skipped,
        harnesses_installed: Vec::new(),
        daemon: None,
        agents_selected: Vec::new(),
        resources,
        after: if incomplete { "exit" } else { after.as_str() }.to_string(),
        snippet: None,
        config_activation: Some(crate::output::reports::config::ConfigActivation::SavedOnly),
    };
    if incomplete {
        return Err(resources::Incomplete { report }.into());
    }
    match after {
        AfterAction::Serve => finish_serve(&path, report, output).await,
        AfterAction::Exit => emit(output, &report),
    }
}

/// Apply the flag-supplied credentials shared by both the headless runner and
/// the interactive wizard's step-1 pre-pass. `headless` controls the parts a
/// machine can't do: a bare `--cloud-login` (device flow) and a `--provider`
/// with no key are reported-and-skipped headlessly, but drive the real
/// interactive flows when a human is present.
async fn apply_flag_credentials(
    flags: &OnboardingFlags,
    configured: &mut BTreeSet<String>,
    skipped: &mut Vec<String>,
    headless: bool,
    manager: Arc<CredentialManager>,
) -> Result<()> {
    let cloud = PROVIDER_ID;
    // Cloud: a brk_ key is non-interactive; a bare --cloud-login needs the
    // device flow (headless skips, interactive runs it).
    if let Some(key) = flags.api_key.as_deref() {
        seed_cloud_api_key(key, None, Arc::clone(&manager)).await?;
        configured.insert(cloud.to_string());
    } else if flags.cloud_login {
        if headless {
            skipped.push(cloud.to_string());
        } else {
            match seed_cloud_interactive(None, Arc::clone(&manager)).await {
                Ok(()) => {
                    configured.insert(cloud.to_string());
                }
                Err(e) if crate::prompt::cancelled(&e) => return Err(e),
                Err(e) => note(&format!("cloud sign-in did not complete: {e:#}")),
            }
        }
    }

    // Per-provider: a paired key seeds it non-interactively; without one it
    // needs an interactive OAuth/PKCE/session flow (headless skips; interactive
    // runs the provider's login menu).
    for (i, provider) in flags.providers.iter().enumerate() {
        match flags.provider_api_keys.get(i) {
            Some(key) => match seed_provider_api_key(provider, key).await {
                Ok(()) => {
                    configured.insert(provider.clone());
                }
                Err(e) => {
                    if crate::prompt::cancelled(&e) {
                        return Err(e);
                    }
                    note(&format!("provider '{provider}' not configured: {e:#}"));
                    skipped.push(provider.clone());
                }
            },
            None if headless => skipped.push(provider.clone()),
            None => match login_provider_with_options(
                provider,
                crate::gateway::providers::auth::store::DEFAULT_ACCOUNT,
                ProviderLoginOptions::default(),
            )
            .await
            {
                Ok(_) => {
                    configured.insert(provider.clone());
                }
                Err(e) => {
                    if crate::prompt::cancelled(&e) {
                        return Err(e);
                    }
                    note(&format!(
                        "provider '{provider}' login did not complete: {e:#}"
                    ));
                    skipped.push(provider.clone());
                }
            },
        }
    }
    Ok(())
}

/// Seed the cloud credential from a `brk_` key. Calls the Cloud login flow
/// directly (not `cloud::cli::run`) so onboarding emits a single result
/// envelope on stdout — `login` writes only progress to stderr and persists
/// the credential to the store.
async fn seed_cloud_api_key(
    key: &str,
    authorization_server: Option<&str>,
    manager: Arc<CredentialManager>,
) -> Result<()> {
    cloud_login(
        manager,
        LoginInputs {
            authorization_server: authorization_server.map(str::to_owned),
            client_id: None,
            scope: None,
            api_key: Some(key.to_string()),
        },
    )
    .await
    .map(|_| ())
    .context("seeding the cloud credential from --api-key")
}

/// Seed one upstream provider non-interactively from a pasted key, via the
/// same `providers login --api-key` path.
async fn seed_provider_api_key(provider: &str, key: &str) -> Result<()> {
    login_provider_with_options(
        provider,
        crate::gateway::providers::auth::store::DEFAULT_ACCOUNT,
        ProviderLoginOptions {
            import_existing: false,
            no_browser: true,
            api_key: Some(key.to_string()),
        },
    )
    .await
    .map(|_| ())
}

// =====================================================================
// Interactive wizard
// =====================================================================

async fn run_interactive(
    flags: OnboardingFlags,
    signals: &ProbeSignals,
    output: &Output,
    manager: Arc<CredentialManager>,
) -> Result<()> {
    eprintln!();
    eprintln!("Welcome to BitRouter — let's get you to first value.");
    eprintln!();

    if signals.is_configured() {
        note(&format!(
            "Detected: {}",
            OnboardingStatusReport::from_signals(signals)
                .signals
                .join("; ")
        ));
    }
    // --- Step 1: credentials ---
    let mut configured = signals.already_configured();
    let mut skipped: Vec<String> = Vec::new();
    // Apply any flag-supplied credentials first (so `bro init --api-key …`
    // / `--provider …` seed before we prompt), then either accept the detected
    // set (`--use-detected`) or open the interactive credential menu.
    apply_flag_credentials(
        &flags,
        &mut configured,
        &mut skipped,
        false,
        Arc::clone(&manager),
    )
    .await?;
    let seeded_from_flags =
        flags.api_key.is_some() || flags.cloud_login || !flags.providers.is_empty();
    let mut hosted_api_base = None;
    if flags.use_detected && signals.is_configured() {
        eprintln!("Step 1/3 — Credentials");
        note("using the detected credential(s)");
    } else if !seeded_from_flags {
        hosted_api_base =
            interactive_credentials(&flags, &mut configured, &mut skipped, manager).await?;
    }

    // Persist Router progress before optional operations; never rewrite it
    // after the MCP publisher has committed its source-owned transaction.
    let path = save_config(&flags, &configured, hosted_api_base.as_deref())?;
    let resources = resources::run(&flags.resources, &path, true).await?;

    // --- Step 3: finish ---
    let after = interactive_after(&flags).await?;

    let report = OnboardingReport {
        action: "onboarding",
        providers_configured: configured.into_iter().collect(),
        providers_skipped_interactive: skipped,
        harnesses_installed: Vec::new(),
        agents_selected: Vec::new(),
        resources,
        daemon: None,
        after: after.as_str().to_string(),
        snippet: None,
        config_activation: Some(crate::output::reports::config::ConfigActivation::SavedOnly),
    };
    match after {
        AfterAction::Serve => finish_serve(&path, report, output).await,
        AfterAction::Exit => emit(output, &report),
    }
}

/// Providers offered by the registry: hosted accounts first, recommended
/// ones before the rest, then every other public active provider, each group
/// in display-name order.
fn provider_choices(
    data: &crate::gateway::catalog::RegistryData,
) -> Vec<&crate::gateway::catalog::types::RegistryProvider> {
    let mut providers: Vec<_> = data
        .providers
        .iter()
        .filter(|provider| provider.is_active() && provider.is_public())
        .collect();
    providers.sort_by_key(|provider| {
        let group = match &provider.hosted_account {
            Some(account) if account.recommended => 0,
            Some(_) => 1,
            None => 2,
        };
        (
            group,
            provider
                .display_name
                .as_deref()
                .unwrap_or(&provider.name)
                .to_lowercase(),
            provider.name.clone(),
        )
    });
    providers
}

/// Load the registry with the settings of the Router configuration at
/// `config` (or the resolved default), ignoring a configuration that `force`
/// is about to replace.
async fn registry_data(
    config: Option<&std::path::Path>,
    force: bool,
) -> Result<Option<crate::gateway::catalog::RegistryData>> {
    let path = config_path(config)?;
    let registry = if path.is_file() && !force {
        serde_saphyr::from_str::<crate::config::Config>(&std::fs::read_to_string(path)?)?.registry
    } else {
        crate::config::RegistryConfig::default()
    };
    Ok(crate::gateway::catalog::bundled::load(&registry).await)
}

/// Ask which registry-listed hosted account `cloud login` signs in to, in
/// the same order and with the same labels as the `init` menu. Returns `None`
/// for the default authorization server, when no hosted account is listed,
/// or without a terminal.
pub(crate) async fn choose_hosted_account() -> Result<Option<String>> {
    use crate::prompt::Item;

    if !crate::prompt::terminal() {
        return Ok(None);
    }
    let data = registry_data(None, false).await?;
    let accounts: Vec<_> = data
        .as_ref()
        .map(provider_choices)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|provider| {
            provider
                .hosted_account
                .as_ref()
                .map(|account| (provider_label(provider), account))
        })
        .collect();
    if accounts.is_empty() {
        return Ok(None);
    }
    let mut items: Vec<_> = accounts
        .iter()
        .map(|(label, account)| Item::new(label, &account.authorization_server))
        .collect();
    items.push(Item::new(
        "Default authorization server",
        crate::cloud::account::settings::DEFAULT_AS,
    ));
    let selected = crate::prompt::select(
        "Sign in",
        "Choose the hosted account to sign in to",
        items,
        0,
    )
    .await?;
    Ok(accounts
        .get(selected)
        .map(|(_, account)| account.authorization_server.clone()))
}

/// The menu label for a provider: its display name, and for a hosted account
/// the operator and whether the registry recommends it.
fn provider_label(provider: &crate::gateway::catalog::types::RegistryProvider) -> String {
    let name = provider.display_name.as_deref().unwrap_or(&provider.name);
    match &provider.hosted_account {
        Some(account) if account.recommended => {
            format!("{name} — operated by {} · recommended", account.operator)
        }
        Some(account) => format!("{name} — operated by {}", account.operator),
        None => name.to_owned(),
    }
}

/// The interactive provider menu. Returns the API base the hosted provider
/// must use when the user signed in to a hosted account other than the
/// hosted provider itself.
async fn interactive_credentials(
    flags: &OnboardingFlags,
    configured: &mut BTreeSet<String>,
    skipped: &mut Vec<String>,
    manager: Arc<CredentialManager>,
) -> Result<Option<String>> {
    use crate::prompt::Item;

    note("loading providers from the registry…");
    let data = registry_data(flags.config.as_deref(), flags.force).await?;
    let providers = data.as_ref().map(provider_choices).unwrap_or_default();
    for provider in &providers {
        if provider
            .env_credential_var()
            .is_some_and(|var| crate::client::local_gateway::nonempty_env(&var).is_some())
        {
            configured.insert(provider.name.clone());
        }
    }
    let mut help = if providers.is_empty() {
        "Registry unavailable or disabled. Continue to optional resources.".to_string()
    } else {
        "Choose a provider to sign in, or Continue to skip.".to_string()
    };
    let mut selected = if configured.is_empty() {
        0
    } else {
        providers.len()
    };
    let mut hosted_api_base = None;
    loop {
        let mut items: Vec<_> = providers
            .iter()
            .map(|provider| {
                let status = if configured.contains(&provider.name) {
                    " · configured"
                } else {
                    ""
                };
                Item::new(
                    &provider.name,
                    format!("{}{status}", provider_label(provider)),
                )
            })
            .collect();
        items.push(Item::new(
            "Continue to optional resources",
            if configured.is_empty() {
                "skip provider login for now".to_string()
            } else {
                format!("use {} configured provider(s)", configured.len())
            },
        ));
        selected = crate::prompt::select("Step 1/3 — Providers", &help, items, selected).await?;
        let Some(provider) = providers.get(selected) else {
            return Ok(hosted_api_base);
        };
        let id = &provider.name;
        let account = provider.hosted_account.as_ref();
        let result = if account.is_some() || id == PROVIDER_ID {
            let authorization_server = account.map(|account| account.authorization_server.as_str());
            let method = crate::prompt::select(
                &format!(
                    "Log in to {}",
                    provider.display_name.as_deref().unwrap_or(id)
                ),
                "Choose an authentication method",
                vec![
                    Item::new("Browser sign-in", "device-code OAuth"),
                    Item::new("API key", "paste a static credential"),
                ],
                0,
            )
            .await?;
            if method == 0 {
                seed_cloud_interactive(authorization_server, Arc::clone(&manager)).await
            } else {
                let key = crate::commands::read_api_key(id).await?;
                seed_cloud_api_key(&key, authorization_server, Arc::clone(&manager)).await
            }
        } else {
            crate::commands::login_registry_provider(provider)
                .await
                .map(|_| ())
        };
        match result {
            Ok(()) if account.is_some() || id == PROVIDER_ID => {
                // A hosted account's credential belongs to the hosted provider,
                // which then targets that account's API.
                hosted_api_base = provider.api_base.clone().filter(|_| id != PROVIDER_ID);
                if let Some(account) = account {
                    print_hosted_account_links(account);
                }
                configured.insert(PROVIDER_ID.to_owned());
                skipped.retain(|skipped_id| skipped_id != id);
                help = format!("{id} configured. Add another provider, or Continue.");
                selected = providers.len();
            }
            Ok(()) => {
                configured.insert(id.clone());
                skipped.retain(|skipped_id| skipped_id != id);
                help = format!("{id} configured. Add another provider, or Continue.");
                selected = providers.len();
            }
            Err(error) => {
                if crate::prompt::cancelled(&error) {
                    return Err(error);
                }
                note(&format!(
                    "provider '{id}' login did not complete: {error:#}"
                ));
                help = format!("{id}: {error}. Select to retry, or choose another provider.");
                if !skipped.contains(id) {
                    skipped.push(id.clone());
                }
            }
        }
    }
}

/// Point the user at the hosted account's own portal and client, when the
/// registry names them.
fn print_hosted_account_links(account: &crate::gateway::catalog::types::RegistryHostedAccount) {
    if let Some(url) = &account.portal_url {
        note(&format!(
            "manage your {} account at {url}",
            account.operator
        ));
    }
    if let Some(url) = &account.client_download_url {
        note(&format!(
            "{}'s own client is available at {url}",
            account.operator
        ));
    }
}

/// The cloud device-flow sign-in. Calls the Cloud login flow directly (not
/// `cloud::cli::run`) so onboarding emits a single result envelope on stdout;
/// `login` drives the device-flow prompts on stderr and persists the token.
async fn seed_cloud_interactive(
    authorization_server: Option<&str>,
    manager: Arc<CredentialManager>,
) -> Result<()> {
    cloud_login(
        manager,
        LoginInputs {
            authorization_server: authorization_server.map(str::to_owned),
            client_id: None,
            scope: None,
            api_key: None,
        },
    )
    .await
    .map(|_| ())
    .context("BitRouter Cloud sign-in")
}

async fn interactive_after(flags: &OnboardingFlags) -> Result<AfterAction> {
    use crate::prompt::Item;
    if let Some(after) = flags.after {
        eprintln!("\nStep 3/3 — Finish ({})", after.as_str());
        return Ok(after);
    }
    let actions = [AfterAction::Serve, AfterAction::Exit];
    let items = vec![
        Item::new(
            "Start the daemon",
            "wait for readiness, then return to shell",
        ),
        Item::new("Save and exit", "start bitrouter when ready"),
    ];
    let selected = crate::prompt::select(
        "Step 3/3 — Finish",
        "Save your setup and choose what happens next",
        items,
        0,
    )
    .await?;
    actions
        .get(selected)
        .copied()
        .context("no finish action selected")
}

// =====================================================================
// Finish exits (a) launch / (b) serve+snippet
// =====================================================================

async fn finish_serve(
    path: &std::path::Path,
    mut report: OnboardingReport,
    output: &Output,
) -> Result<()> {
    let source = crate::paths::resolve_config(Some(path))?;
    let daemon = crate::daemon::ensure_started(&source).await?;
    if let Some(listen) = &daemon.listen {
        report.snippet = Some(build_snippet(listen));
    }
    report.daemon = Some(daemon);
    emit(output, &report)
}

/// Shell templates reference the caller's key without copying it into reports.
/// The local skip-auth fallback is a placeholder for the gateway credential.
fn build_snippet(listen: &str) -> Snippet {
    let base_url = crate::client::local_gateway::derive_base_url(listen);
    let token = "${BITROUTER_API_KEY:-bitrouter-local}";
    let v1 = {
        let trimmed = base_url.trim_end_matches('/');
        if trimmed.ends_with("/v1") {
            trimmed.to_string()
        } else {
            format!("{trimmed}/v1")
        }
    };
    let anthropic =
        format!("export ANTHROPIC_BASE_URL={base_url}\nexport ANTHROPIC_AUTH_TOKEN={token}");
    let openai = format!("export OPENAI_BASE_URL={v1}\nexport OPENAI_API_KEY={token}");
    let codex = format!("BITROUTER_API_KEY={token} bro --endpoint {base_url} acp serve codex");
    Snippet {
        base_url,
        anthropic,
        openai,
        codex,
    }
}

// =====================================================================
// --reset (§13 Q3)
// =====================================================================

/// Clears the cloud session (always) and — after a confirm, unless `--yes` —
/// the stored provider credentials.
async fn reset_credentials(assume_yes: bool, interactive: bool) -> Result<()> {
    let cloud_path = default_credentials_path().ok();
    let mut store = crate::provider_credentials::load_default().ok();

    let provider_ids: Vec<String> = store
        .as_ref()
        .map(|s| s.providers().into_iter().map(String::from).collect())
        .unwrap_or_default();

    // Cloud session is cleared unconditionally; provider credentials only after
    // an explicit confirm (or under --yes).
    let remove_providers = if provider_ids.is_empty() {
        false
    } else if assume_yes {
        true
    } else if interactive {
        prompt_yes_no(
            &format!(
                "  --reset: also remove {} stored provider credential(s) ({})?",
                provider_ids.len(),
                provider_ids.join(", ")
            ),
            false,
        )
        .await?
    } else {
        false
    };

    let outcome = reset_with(cloud_path.as_deref(), store.as_mut(), remove_providers)?;
    if outcome.cloud_cleared {
        note("cleared the cloud session");
    }
    if outcome.providers_removed > 0 {
        note(&format!(
            "removed {} provider credential(s)",
            outcome.providers_removed
        ));
    } else if !provider_ids.is_empty() && !remove_providers {
        note("kept provider credentials");
    }
    Ok(())
}

/// Outcome of [`reset_with`].
#[derive(Debug, Default, PartialEq, Eq)]
struct ResetOutcome {
    cloud_cleared: bool,
    providers_removed: usize,
}

/// The testable core of [`reset_credentials`]: delete the cloud credentials
/// file if present, and (when asked) remove every provider credential from the
/// store. Purely local — no network.
fn reset_with(
    cloud_path: Option<&std::path::Path>,
    store: Option<&mut CredentialStore>,
    remove_providers: bool,
) -> Result<ResetOutcome> {
    let mut outcome = ResetOutcome::default();
    if let Some(path) = cloud_path
        && path.exists()
    {
        std::fs::remove_file(path)
            .with_context(|| format!("removing cloud credentials {}", path.display()))?;
        outcome.cloud_cleared = true;
    }
    if remove_providers && let Some(store) = store {
        let ids: Vec<String> = store.providers().into_iter().map(String::from).collect();
        for id in ids {
            outcome.providers_removed += store
                .remove_all_for(&id)
                .with_context(|| format!("removing credentials for {id}"))?;
        }
    }
    Ok(outcome)
}

// =====================================================================
// Small helpers
// =====================================================================

/// A dim, indented note to stderr (diagnostics never touch stdout).
fn note(msg: &str) {
    let p = crate::style::Palette::for_stderr();
    eprintln!("  {dim}{msg}{reset}", dim = p.dim, reset = p.reset);
}

/// Emit a report to stdout, mapping `Output::emit`'s `io::Result` into the
/// `anyhow::Result` this module threads.
fn emit(output: &Output, report: &dyn CliReport) -> Result<()> {
    Output::emit(output, report).map_err(anyhow::Error::from)
}

/// Cancellation propagates before reset mutates any credentials.
async fn prompt_yes_no(prompt: &str, default_yes: bool) -> Result<bool> {
    crate::prompt::confirm(prompt, default_yes).await
}

/// The multi-line onboarding hint (unconfigured, non-TTY). Mirrors the recovery
/// chain of the former `print_onboarding_hint`.
fn print_hint() {
    let p = crate::style::Palette::for_stderr();
    eprintln!(
        "{cyan}{bold}info:{reset} setup is not complete. Run `{cli}` in a terminal or `{cli} init --yes`:",
        cyan = p.cyan,
        bold = p.bold,
        reset = p.reset,
        cli = invocation::name(),
    );
    eprintln!();
    eprintln!(
        "  {cli} init                 # guided setup wizard (interactive)",
        cli = invocation::name()
    );
    eprintln!(
        "  {cli} cloud login          # one BitRouter Cloud account, every model",
        cli = invocation::name()
    );
    eprintln!(
        "  {cli} providers login claude-code   # a subscription you already pay for",
        cli = invocation::name()
    );
    eprintln!("  export OPENAI_API_KEY=…        # or any BYOK provider key, then re-run");
    eprintln!();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_menu_contains_every_public_active_entry_in_display_order() -> Result<()> {
        let data: crate::gateway::catalog::RegistryData =
            serde_json::from_value(serde_json::json!({
                "providers": [
                    {"name": "zulu", "display_name": "Zulu", "status": "active"},
                    {"name": "bitrouter", "display_name": "BitRouter Cloud", "status": "active"},
                    {"name": "alpha", "display_name": "Alpha", "status": "active"},
                    {"name": "private", "status": "active", "access": "private"},
                    {"name": "preview", "status": "staging"},
                    {"name": "retired", "status": "withdrawn"}
                ], "canonical": []
            }))?;
        let ids: Vec<_> = provider_choices(&data)
            .iter()
            .map(|provider| provider.name.as_str())
            .collect();
        assert_eq!(ids, ["alpha", "bitrouter", "zulu"]);
        Ok(())
    }

    #[test]
    fn hosted_accounts_lead_the_menu_recommended_first_with_operator_labels() -> Result<()> {
        let account = |recommended: bool| {
            serde_json::json!({
                "authorization_server": "https://accounts.example.test",
                "operator": "Example Operator",
                "recommended": recommended
            })
        };
        let data: crate::gateway::catalog::RegistryData =
            serde_json::from_value(serde_json::json!({
                "providers": [
                    {"name": "alpha", "display_name": "Alpha", "status": "active"},
                    {"name": "beta-host", "display_name": "Beta Host", "status": "active",
                     "hosted_account": account(false)},
                    {"name": "zeta-host", "display_name": "Zeta Host", "status": "active",
                     "hosted_account": account(true)},
                    {"name": "gone-host", "status": "withdrawn", "hosted_account": account(true)}
                ], "canonical": []
            }))?;
        let choices = provider_choices(&data);
        let ids: Vec<_> = choices
            .iter()
            .map(|provider| provider.name.as_str())
            .collect();
        assert_eq!(ids, ["zeta-host", "beta-host", "alpha"]);
        let labels: Vec<_> = choices
            .iter()
            .map(|provider| provider_label(provider))
            .collect();
        assert_eq!(
            labels,
            [
                "Zeta Host — operated by Example Operator · recommended",
                "Beta Host — operated by Example Operator",
                "Alpha",
            ]
        );
        Ok(())
    }

    #[test]
    fn hosted_account_choice_points_the_hosted_provider_at_its_api() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let config = directory.path().join("bitrouter.yaml");
        let flags = OnboardingFlags {
            config: Some(config.clone()),
            ..OnboardingFlags::default()
        };
        let providers = BTreeSet::from([PROVIDER_ID.to_owned(), "openai".to_owned()]);
        save_config(&flags, &providers, Some("https://api.example.test/v1"))?;
        let saved: serde_json::Value = serde_saphyr::from_str(&std::fs::read_to_string(&config)?)?;
        assert_eq!(
            saved["providers"][PROVIDER_ID],
            serde_json::json!({"auto_discover": true, "api_base": "https://api.example.test/v1"})
        );
        assert_eq!(saved["providers"]["openai"], serde_json::json!({}));
        Ok(())
    }

    #[test]
    fn detected_env_keys_reports_present_vars_only() {
        // Only OPENAI + GEMINI "present" in the injected lookup.
        let present = |name: &str| {
            matches!(name, "OPENAI_API_KEY" | "GEMINI_API_KEY").then(|| "x".to_string())
        };
        let keys = detected_env_keys(present);
        assert_eq!(keys, vec!["OPENAI_API_KEY", "GEMINI_API_KEY"]);
    }

    #[test]
    fn detected_env_keys_ignores_empty_values() {
        // The probe's real lookup filters empties; here nothing is present.
        let keys = detected_env_keys(|_| None);
        assert!(keys.is_empty());
    }

    #[test]
    fn probe_uses_gemini_not_google_key() {
        // GOOGLE_API_KEY must NOT be a probe signal (Google's own SDKs use
        // GEMINI_API_KEY); guard against a regression to the wrong var.
        assert!(PROBE_ENV_VARS.iter().any(|(v, _)| *v == "GEMINI_API_KEY"));
        assert!(!PROBE_ENV_VARS.iter().any(|(v, _)| *v == "GOOGLE_API_KEY"));
    }

    #[test]
    fn is_configured_is_false_when_no_signal_present() {
        assert!(!ProbeSignals::default().is_configured());
    }

    #[test]
    fn is_configured_true_for_each_signal_independently() {
        // env key alone
        assert!(
            ProbeSignals {
                env_keys: vec!["OPENAI_API_KEY".to_string()],
                ..Default::default()
            }
            .is_configured()
        );
        // cloud session file alone
        assert!(
            ProbeSignals {
                cloud_session: true,
                ..Default::default()
            }
            .is_configured()
        );
        // a stored subscription/provider credential alone
        assert!(
            ProbeSignals {
                subscription_providers: vec!["claude-code".to_string()],
                ..Default::default()
            }
            .is_configured()
        );
    }

    #[test]
    fn already_configured_maps_env_cloud_and_store() {
        let signals = ProbeSignals {
            env_keys: vec!["OPENAI_API_KEY".to_string(), "GEMINI_API_KEY".to_string()],
            cloud_session: true,
            subscription_providers: vec!["claude-code".to_string()],
        };
        let set = signals.already_configured();
        assert!(set.contains("openai"));
        assert!(set.contains("google")); // GEMINI_API_KEY → google
        assert!(set.contains("bitrouter")); // cloud session
        assert!(set.contains("claude-code"));
    }

    #[test]
    fn envelope_shape_includes_saved_only_activation_and_inspect_cue() -> Result<()> {
        let report = OnboardingReport {
            action: "onboarding",
            providers_configured: vec!["bitrouter".to_string(), "openai".to_string()],
            providers_skipped_interactive: vec!["github-copilot".to_string()],
            harnesses_installed: Vec::new(),
            agents_selected: vec!["claude".to_string()],
            resources: Vec::new(),
            daemon: None,
            after: "launch".to_string(),
            snippet: None,
            config_activation: Some(crate::output::reports::config::ConfigActivation::SavedOnly),
        };
        let v = serde_json::to_value(&report)?;
        assert_eq!(v["action"], "onboarding");
        assert_eq!(
            v["providers_configured"],
            serde_json::json!(["bitrouter", "openai"])
        );
        assert_eq!(
            v["providers_skipped_interactive"],
            serde_json::json!(["github-copilot"])
        );
        assert_eq!(v["agents_selected"], serde_json::json!(["claude"]));
        assert_eq!(v["after"], "launch");
        assert_eq!(v["config_activation"], "saved_only");
        // `snippet` is present-but-null when there is nothing to paste.
        assert!(v.get("snippet").is_some());
        assert!(v["snippet"].is_null());
        assert!(
            v.get("optimization").is_none(),
            "onboarding must not expose the removed optimization workflow"
        );
        let human =
            String::from_utf8(Output::new(crate::output::Format::Human).render_to_vec(&report))?;
        assert!(human.contains("onboarding configuration saved"), "{human}");
        assert!(human.contains("status"), "{human}");
        assert!(
            human.contains("active or requires reload/restart"),
            "{human}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn headless_init_writes_no_removed_optimization_artifacts() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let config = directory.path().join("bitrouter.yaml");
        run_headless(
            OnboardingFlags {
                config: Some(config.clone()),
                yes: true,
                after: Some(AfterAction::Exit),
                ..OnboardingFlags::default()
            },
            &Output::new(crate::output::Format::Json),
            Arc::new(CredentialManager::with_client(
                directory.path().join("account-credentials.json"),
                reqwest::Client::new(),
            )),
        )
        .await?;

        assert!(config.is_file(), "normal starter config was not written");
        for removed in [
            "bitrouter.optimize.yaml",
            "bitrouter.optimize.lock.yaml",
            "bitrouter.eval.md",
        ] {
            assert!(
                !directory.path().join(removed).exists(),
                "removed onboarding artifact {removed} was written"
            );
        }
        Ok(())
    }

    #[test]
    fn snippet_uses_placeholder_when_no_bitrouter_key() {
        // With no BITROUTER_API_KEY exported, the local `skip_auth` placeholder
        // is templated into all three shapes.
        // (This test process does not set BITROUTER_API_KEY.)
        if crate::client::local_gateway::nonempty_env(
            crate::client::local_gateway::BITROUTER_API_KEY_ENV,
        )
        .is_some()
        {
            return; // environment is non-hermetic; skip rather than false-fail
        }
        let snippet = build_snippet("127.0.0.1:4356");
        assert_eq!(snippet.base_url, "http://127.0.0.1:4356");
        assert!(
            snippet
                .anthropic
                .contains("ANTHROPIC_BASE_URL=http://127.0.0.1:4356")
        );
        assert!(snippet.anthropic.contains(&format!(
            "ANTHROPIC_AUTH_TOKEN=${{BITROUTER_API_KEY:-{}}}",
            crate::client::local_gateway::PLACEHOLDER_API_KEY
        )));
        // OpenAI shape carries the /v1 suffix.
        assert!(
            snippet
                .openai
                .contains("OPENAI_BASE_URL=http://127.0.0.1:4356/v1")
        );
        assert_eq!(
            snippet.codex,
            "BITROUTER_API_KEY=${BITROUTER_API_KEY:-bitrouter-local} bro --endpoint http://127.0.0.1:4356 acp serve codex"
        );
    }

    #[test]
    fn reset_clears_cloud_session_and_optionally_providers() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let cloud = dir.join("account-credentials.json");
        std::fs::write(&cloud, "{}").unwrap();
        let mut store = CredentialStore::load(dir.join("oauth-tokens.json")).unwrap();
        store
            .set(
                "claude-code",
                "default",
                crate::gateway::providers::auth::credentials::Credential::ClaudeCodeCli,
            )
            .unwrap();
        store
            .set(
                "openai",
                "default",
                crate::gateway::providers::auth::credentials::Credential::api_key("sk-x"),
            )
            .unwrap();

        // remove_providers = false: cloud cleared, provider creds kept (Q3).
        let outcome = reset_with(Some(&cloud), Some(&mut store), false).unwrap();
        assert!(outcome.cloud_cleared);
        assert_eq!(outcome.providers_removed, 0);
        assert!(!cloud.exists());
        assert_eq!(store.providers().len(), 2, "provider creds must survive");

        // remove_providers = true: every provider credential is dropped.
        let outcome = reset_with(None, Some(&mut store), true).unwrap();
        assert!(!outcome.cloud_cleared); // no cloud file this call
        assert_eq!(outcome.providers_removed, 2);
        assert!(store.providers().is_empty());
        Ok(())
    }

    #[test]
    fn reset_is_a_noop_when_nothing_stored() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let missing_cloud = dir.join("account-credentials.json");
        let mut store = CredentialStore::load(dir.join("oauth-tokens.json")).unwrap();
        let outcome = reset_with(Some(&missing_cloud), Some(&mut store), true).unwrap();
        assert_eq!(outcome, ResetOutcome::default());
        Ok(())
    }

    #[test]
    fn status_report_lists_signals_and_hint() -> Result<()> {
        let signals = ProbeSignals {
            env_keys: vec!["OPENAI_API_KEY".to_string()],
            cloud_session: true,
            subscription_providers: vec![],
        };
        let report = OnboardingStatusReport::from_signals(&signals);
        assert!(report.configured);
        assert!(report.hint.contains("background daemon"));
        let v = serde_json::to_value(&report)?;
        assert_eq!(v["action"], "status");
        assert_eq!(v["configured"], true);
        Ok(())
    }
}
