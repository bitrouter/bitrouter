//! Deployment settings remain readable without the server-tool runtime.

use serde::Deserialize;

pub mod web_fetch;
pub mod web_search;

/// The OSS `server_tools` config section. Names the MCP servers whose tools
/// BitRouter attaches to LLM requests and executes inside the loop, with an
/// optional override of each agent's hosted-tool round limit.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct ServerToolsConfig {
    /// MCP server names (keys of `mcp_servers`) whose tools are injected into
    /// LLM requests and executed by the loop.
    pub mcp_servers: Vec<String>,
    /// Optional override of the loop's maximum tool-execution rounds.
    pub max_iterations: Option<u32>,
    /// Built-in `web_search` server tool (BYOK). When set, the
    /// `bitrouter:web_search` tool is enabled, served by the configured search
    /// backends. Advertised per-request only when the caller declares it.
    pub web_search: Option<web_search::WebSearchSettings>,
    /// Built-in `web_fetch` server tool (BYOK). When set, the
    /// `bitrouter:web_fetch` tool is enabled, served by the configured fetch
    /// backends. Advertised per-request only when the caller declares it.
    pub web_fetch: Option<web_fetch::WebFetchSettings>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_tools_config_accepts_web_fetch() -> Result<(), serde_json::Error> {
        let s: ServerToolsConfig = serde_json::from_value(serde_json::json!({
            "web_fetch": { "backends": [{ "kind": "exa" }] }
        }))?;
        assert!(s.web_fetch.is_some());
        Ok(())
    }

    #[test]
    fn removed_server_tool_settings_are_rejected() {
        for key in ["advisor", "subagent", "fusion"] {
            for value in [serde_json::Value::Null, serde_json::Value::Bool(false)] {
                let result =
                    serde_json::from_value::<ServerToolsConfig>(serde_json::json!({key: value}));
                assert!(result.is_err(), "removed setting {key} must fail");
                if let Err(error) = result {
                    assert!(error.to_string().contains(key));
                }
            }
        }
    }
}
