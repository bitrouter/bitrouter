//! Server-owned agent execution and explicit local workspace grants.
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct OrchestratorConfig {
    pub enabled: bool,
    /// Private persistent state, relative to the configuration directory.
    pub state_dir: PathBuf,
    /// Maximum simultaneous model calls across a response's entire agent tree.
    pub max_concurrent_models: usize,
    /// Maximum simultaneous safe hosted tools across the entire agent tree.
    pub max_concurrent_tools: usize,
    /// Maximum model calls across the complete task, including continuations.
    pub max_model_calls: usize,
    pub max_tool_calls: usize,
    pub max_agents: usize,
    pub max_state_bytes: usize,
    /// Explicit deployment-local filesystem and command authority. Omitted disables local tools.
    pub local_tools: Option<LocalToolsConfig>,
    pub experimental: ExperimentalConfig,
    /// Host-owned execution adapters. `native` is built in and cannot be replaced.
    pub harnesses: BTreeMap<String, HarnessConfig>,
    pub agents: BTreeMap<String, AgentConfig>,
    pub teams: BTreeMap<String, TeamConfig>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ExperimentalConfig {
    pub acp: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HarnessConfig {
    Acp(AcpHarnessConfig),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AcpHarnessConfig {
    /// Explicitly accept adapter inference outside gateway token metering and routing.
    #[serde(default)]
    pub allow_unmetered_inference: bool,
    /// Exact executable grant; shell expansion and command strings are unsupported.
    pub command: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
    /// Environment is explicitly supplied by the deployment, never by a model.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub workspace: PathBuf,
    /// Gateway model ID to adapter model ID. Every requested model must match exactly.
    pub models: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentConfig {
    pub harness: String,
    /// Required for members; Root always uses the request's model.
    #[serde(default)]
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TeamConfig {
    pub root: String,
    #[serde(default)]
    pub members: Vec<String>,
    /// Permit the synthetic local caller explicitly.
    #[serde(default)]
    pub local: bool,
    /// Exact authenticated API-key/tenant-credential IDs, not bearer secrets.
    #[serde(default)]
    pub api_key_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LocalToolsConfig {
    pub workspace: PathBuf,
    #[serde(default)]
    pub allow_write: bool,
    #[serde(default)]
    pub allow_shell: bool,
    /// Exact authenticated API-key/tenant-credential IDs. Local skip-auth uses the local caller.
    #[serde(default)]
    pub api_key_ids: Vec<String>,
}

impl Default for OrchestratorConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            state_dir: PathBuf::from(".bitrouter-orchestrator"),
            max_concurrent_models: 4,
            max_concurrent_tools: 16,
            max_model_calls: 128,
            max_tool_calls: 256,
            max_agents: 32,
            max_state_bytes: 16 * 1024 * 1024,
            local_tools: None,
            experimental: ExperimentalConfig::default(),
            harnesses: BTreeMap::new(),
            agents: BTreeMap::new(),
            teams: BTreeMap::new(),
        }
    }
}

impl OrchestratorConfig {
    pub(crate) fn validate(&self) -> Result<(), String> {
        let valid_name = |name: &str| {
            !name.is_empty()
                && name.len() <= 64
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        };
        for (name, HarnessConfig::Acp(harness)) in &self.harnesses {
            if !valid_name(name)
                || name == "native"
                || !harness.command.is_absolute()
                || !harness.workspace.is_absolute()
                || harness.models.is_empty()
                || harness
                    .models
                    .iter()
                    .any(|(model, adapter)| model.trim().is_empty() || adapter.trim().is_empty())
                || harness
                    .env
                    .keys()
                    .any(|key| key.is_empty() || key.contains(['=', '\0']))
                || harness
                    .args
                    .iter()
                    .chain(harness.env.values())
                    .any(|value| value.contains('\0'))
            {
                return Err("ACP harnesses require named absolute executable/workspace grants and exact model mappings".into());
            }
        }
        for (name, agent) in &self.agents {
            if !valid_name(name)
                || agent.harness != "native" && !self.harnesses.contains_key(&agent.harness)
                || agent
                    .model
                    .as_ref()
                    .is_some_and(|model| model.trim().is_empty())
            {
                return Err("invalid orchestrator agent or unknown harness".into());
            }
        }
        for (name, team) in &self.teams {
            let members: BTreeSet<_> = team.members.iter().collect();
            if !valid_name(name)
                || !self.agents.contains_key(&team.root)
                || members.len() != team.members.len()
                || members.contains(&team.root)
                || team.api_key_ids.iter().any(String::is_empty)
                || team.members.iter().any(|name| {
                    self.agents
                        .get(name)
                        .is_none_or(|agent| agent.model.is_none())
                })
            {
                return Err("invalid orchestrator team, caller grant, or member model".into());
            }
        }
        if self.local_tools.as_ref().is_some_and(|tools| {
            !tools.workspace.is_absolute()
                || tools.api_key_ids.iter().any(String::is_empty)
                || tools.allow_shell && !tools.allow_write
        }) {
            return Err(
                "local tools require an absolute workspace and shell requires write permission"
                    .into(),
            );
        }
        if self.state_dir.as_os_str().is_empty()
            || self.max_concurrent_models == 0
            || self.max_concurrent_models > 128
            || self.max_concurrent_tools == 0
            || self.max_concurrent_tools > 256
            || self.max_model_calls == 0
            || self.max_tool_calls == 0
            || self.max_agents == 0
            || self.max_state_bytes < 4096
        {
            return Err("invalid orchestrator limits or state directory".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn teams_validate_references_models_and_exact_harness_grants() -> anyhow::Result<()> {
        let valid = "orchestrator:\n  agents:\n    lead: {harness: native}\n    reviewer: {harness: native, model: provider/review}\n  teams:\n    engineering: {root: lead, members: [reviewer], local: true}\n";
        crate::config::parse_resolved(valid)?;
        for invalid in [
            valid.replace("harness: native, model", "harness: missing, model"),
            valid.replace("model: provider/review", "model: ''"),
            valid.replace("members: [reviewer]", "members: [missing]"),
            valid.replace("members: [reviewer]", "members: [reviewer, reviewer]"),
            valid.replace("members: [reviewer]", "members: [lead]"),
            valid.replace("harness: native, model: provider/review", "harness: native"),
        ] {
            assert!(
                crate::config::parse_resolved(&invalid).is_err(),
                "accepted invalid team: {invalid}"
            );
        }
        for invalid in [
            "orchestrator: {harnesses: {native: {type: acp, command: /bin/true, workspace: /tmp, models: {provider/model: adapter}}}}",
            "orchestrator: {harnesses: {codex: {type: acp, command: relative, workspace: /tmp, models: {provider/model: adapter}}}}",
            "orchestrator: {harnesses: {codex: {type: acp, command: /bin/true, workspace: relative, models: {provider/model: adapter}}}}",
            "orchestrator: {harnesses: {codex: {type: remote, url: 'https://example.test'}}}",
            "server: {skip_auth: true, listen: '0.0.0.0:4356'}\norchestrator: {harnesses: {codex: {type: acp, command: /bin/true, workspace: /tmp, models: {provider/model: adapter}}}}",
        ] {
            assert!(
                crate::config::parse_resolved(invalid).is_err(),
                "accepted invalid harness: {invalid}"
            );
        }
        Ok(())
    }

    #[test]
    fn grants_require_explicit_local_authority() -> anyhow::Result<()> {
        for yaml in [
            "orchestrator: {max_concurrent_models: 0}",
            "orchestrator: {max_concurrent_models: 129}",
            "orchestrator: {max_concurrent_tools: 0}",
            "orchestrator: {max_concurrent_tools: 257}",
            "orchestrator: {max_state_bytes: 4}",
            "orchestrator: {local_tools: {workspace: relative}}",
            "orchestrator: {local_tools: {workspace: /tmp/project, allow_shell: true}}",
            "server: {skip_auth: true, listen: '0.0.0.0:4356'}\norchestrator: {local_tools: {workspace: /tmp/project}}",
        ] {
            assert!(
                crate::config::parse_resolved(yaml).is_err(),
                "invalid grant or bound was accepted: {yaml}"
            );
        }
        Ok(())
    }
}
