//! Server-owned agent execution and explicit local workspace grants.
use std::path::PathBuf;

use serde::Deserialize;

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
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, schemars::JsonSchema)]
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
        }
    }
}

impl OrchestratorConfig {
    pub(crate) fn validate(&self) -> Result<(), String> {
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
