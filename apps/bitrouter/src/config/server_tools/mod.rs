//! Deployment settings remain readable without the server-tool runtime.

use serde::de::Error;
use serde::{Deserialize, Deserializer};

pub mod fusion;
pub mod web_fetch;
pub mod web_search;

/// The OSS `server_tools` config section: tools that BitRouter executes inside
/// an LLM request. A request declares the ones it wants, MCP servers included.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct ServerToolsConfig {
    /// Hostnames or IP addresses of MCP servers that a request may declare even
    /// when they resolve to private, loopback or link-local addresses. Plain
    /// `http://` URLs are accepted for these hosts only. Every other declared
    /// server must use HTTPS and resolve only to public addresses.
    pub mcp_private_hosts: Vec<String>,
    /// No longer a setting: a server name here is an error that says what
    /// replaces it.
    #[serde(rename = "mcp_servers", deserialize_with = "refuse_mcp_servers")]
    #[schemars(skip)]
    pub removed_mcp_servers: (),
    /// Optional override of the loop's maximum tool-execution rounds.
    pub max_iterations: Option<u32>,
    /// Enable the `advisor` server tool (consult a stronger model mid-task).
    /// Advertised per-request only when the caller declares `bitrouter:advisor`.
    pub advisor: bool,
    /// Enable the `subagent` server tool (delegate a task to a worker model).
    /// Advertised per-request only when the caller declares `bitrouter:subagent`.
    pub subagent: bool,
    /// Multi-model deliberation (Fusion). When set, the `bitrouter:fusion`
    /// server tool and the `bitrouter/fusion` model alias are enabled.
    pub fusion: Option<fusion::FusionSettings>,
    /// Built-in `web_search` server tool (BYOK). When set, the
    /// `bitrouter:web_search` tool is enabled, served by the configured search
    /// backends. Advertised per-request only when the caller declares it.
    pub web_search: Option<web_search::WebSearchSettings>,
    /// Built-in `web_fetch` server tool (BYOK). When set, the
    /// `bitrouter:web_fetch` tool is enabled, served by the configured fetch
    /// backends. Advertised per-request only when the caller declares it.
    pub web_fetch: Option<web_fetch::WebFetchSettings>,
}

/// Without this, servers that an operator relies on would vanish silently.
fn refuse_mcp_servers<'de, D: Deserializer<'de>>(deserializer: D) -> Result<(), D::Error> {
    match Vec::<String>::deserialize(deserializer)?.first() {
        None => Ok(()),
        Some(name) => Err(D::Error::custom(format!(
            "server_tools.mcp_servers was removed: a request now declares its MCP servers. \
             Remove the setting, and send a Responses tool {{\"type\": \"mcp\", \
             \"server_label\": \"{name}\", \"server_url\": \"bitrouter:{name}\"}} or a Messages \
             mcp_servers entry with the url \"bitrouter:{name}\""
        ))),
    }
}

/// A host that an operator exempts from a check of public addresses.
pub(crate) fn is_bare_host(host: &str) -> bool {
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    bare.parse::<std::net::IpAddr>().is_ok()
        || (!bare.is_empty()
            && bare.len() <= 253
            && !bare.contains(['/', ':', '@', ' ', '\\'])
            && url::Host::parse(bare).is_ok())
}

impl ServerToolsConfig {
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        if self.mcp_private_hosts.len() > 256 {
            return Err("too many server_tools.mcp_private_hosts");
        }
        if !self.mcp_private_hosts.iter().all(|host| is_bare_host(host)) {
            return Err(
                "each of server_tools.mcp_private_hosts must be a bare hostname or IP address",
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_servers_are_no_longer_attached_to_every_request() -> anyhow::Result<()> {
        let parse = |tools: &str| crate::config::parse_resolved(&format!("server_tools: {tools}"));
        let error = parse("{mcp_servers: [docs]}")
            .err()
            .map(|error| error.to_string());
        anyhow::ensure!(
            error
                .as_deref()
                .is_some_and(|error| error.contains("\"bitrouter:docs\"")),
            "{error:?}"
        );
        parse("{mcp_servers: []}")?;
        let config = parse("{mcp_private_hosts: [mcp.lan, 127.0.0.1]}")?;
        anyhow::ensure!(config.server_tools.mcp_private_hosts == ["mcp.lan", "127.0.0.1"]);
        anyhow::ensure!(parse("{mcp_private_hosts: ['http://mcp.lan']}").is_err());
        Ok(())
    }

    #[test]
    fn server_tools_config_accepts_web_fetch() {
        let s: ServerToolsConfig = serde_json::from_value(serde_json::json!({
            "web_fetch": { "backends": [{ "kind": "exa" }] }
        }))
        .unwrap();
        assert!(s.web_fetch.is_some());
    }
}
