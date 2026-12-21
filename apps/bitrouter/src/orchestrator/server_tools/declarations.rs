//! Request-scoped declarations for hosted web search and fetch.
//!
//! Explicit `bitrouter:` or `bitrouter.` names select server execution. Native
//! provider tools remain provider-hosted and client functions remain client-run.

use std::sync::OnceLock;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use super::toolset::ToolContext;
use crate::gateway::error::Result;
use crate::gateway::extensions::plugin::PluginId;
use crate::gateway::pipeline::context::PipelineContext;
use crate::gateway::pipeline::hooks::{HookDecision, PreRequestHook};
use bitrouter_ai::types::{Prompt, ProviderMetadata, Tool};

/// Hosted web-search function name.
pub const WEB_SEARCH_TOOL: &str = "web_search";
/// Hosted web-fetch function name.
pub const WEB_FETCH_TOOL: &str = "web_fetch";

/// Request metadata key for parsed web-tool declarations.
pub fn declarations_plugin_id() -> &'static PluginId {
    static ID: OnceLock<PluginId> = OnceLock::new();
    ID.get_or_init(|| PluginId::new("bitrouter:server-tool-declarations"))
}

/// Request-specific hosted search overrides.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WebSearchDeclaration {
    /// Configured search backend name; absent selects the deployment default.
    pub backend: Option<String>,
    /// Maximum search results for this request.
    pub max_results: Option<u32>,
}

/// Request-specific hosted fetch overrides.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct WebFetchDeclaration {
    /// Configured fetch backend name; absent selects the deployment default.
    pub backend: Option<String>,
    /// Maximum returned content tokens for this request.
    pub max_content_tokens: Option<u32>,
}

/// Hosted web tools selected by the request.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ServerToolDeclarations {
    /// Search declaration, if supplied.
    pub web_search: Option<WebSearchDeclaration>,
    /// Fetch declaration, if supplied.
    pub web_fetch: Option<WebFetchDeclaration>,
}

impl ServerToolDeclarations {
    /// Parse explicit BitRouter web-tool declarations without claiming native tools.
    pub fn from_prompt(prompt: &Prompt) -> Self {
        let mut declarations = Self::default();
        for tool in &prompt.tools {
            let Tool::ProviderDefined { name, args, .. } = tool else {
                continue;
            };
            match name
                .strip_prefix("bitrouter:")
                .or_else(|| name.strip_prefix("bitrouter."))
            {
                Some(WEB_SEARCH_TOOL) => {
                    declarations.web_search = Some(WebSearchDeclaration {
                        backend: str_field(args, "backend"),
                        max_results: u32_field(args, "max_results"),
                    });
                }
                Some(WEB_FETCH_TOOL) => {
                    declarations.web_fetch = Some(WebFetchDeclaration {
                        backend: str_field(args, "backend"),
                        max_content_tokens: u32_field(args, "max_content_tokens"),
                    });
                }
                _ => {}
            }
        }
        declarations
    }

    /// Read declarations captured on the authenticated tool context.
    pub fn from_context(ctx: &ToolContext) -> Option<Self> {
        ctx.get_metadata(declarations_plugin_id())
            .and_then(|value| serde_json::from_value(value.clone()).ok())
    }

    /// Whether neither hosted web tool was declared.
    pub fn is_empty(&self) -> bool {
        self.web_search.is_none() && self.web_fetch.is_none()
    }
}

fn field<'a>(args: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    args.get(key).or_else(|| {
        args.get("parameters")
            .and_then(|parameters| parameters.get(key))
    })
}

fn str_field(args: &serde_json::Value, key: &str) -> Option<String> {
    field(args, key)
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

fn u32_field(args: &serde_json::Value, key: &str) -> Option<u32> {
    field(args, key)
        .and_then(serde_json::Value::as_u64)
        .map(|number| number.min(u32::MAX as u64) as u32)
}

/// Capture declarations for hosted web-tool execution.
pub struct ServerToolDeclarationsHook;

#[async_trait]
impl PreRequestHook for ServerToolDeclarationsHook {
    async fn revalidate_context(&self, _ctx: &PipelineContext) -> Result<HookDecision> {
        Ok(HookDecision::Allow)
    }

    async fn check(&self, ctx: &mut PipelineContext) -> Result<HookDecision> {
        let declarations = ServerToolDeclarations::from_prompt(ctx.require_generation_prompt()?);
        if !declarations.is_empty()
            && let Ok(value) = serde_json::to_value(&declarations)
        {
            ctx.set_metadata(declarations_plugin_id(), value);
        }
        Ok(HookDecision::Allow)
    }
}

/// Convert provider-native search settings to canonical provider tool definitions.
pub fn forwarded_tools(specs: &[serde_json::Value]) -> Vec<Tool> {
    specs
        .iter()
        .filter_map(|spec| {
            let object = spec.as_object()?;
            let kind = object.get("type")?.as_str()?;
            let id = kind.replacen(':', ".", 1);
            let name = object
                .get("name")
                .and_then(serde_json::Value::as_str)
                .or_else(|| id.rsplit('.').next())?
                .to_owned();
            let mut args = object.clone();
            args.remove("type");
            args.remove("name");
            Some(Tool::ProviderDefined {
                id,
                name,
                args: serde_json::Value::Object(args),
                provider_metadata: ProviderMetadata::new(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::caller::CallerContext;
    use crate::gateway::pipeline::types::PipelineRequest;
    use bitrouter_ai::types::GenerationParams;

    fn prompt_with(name: &str, args: serde_json::Value) -> Prompt {
        Prompt {
            model: "fixture/model".to_owned(),
            system: None,
            system_provider_metadata: ProviderMetadata::new(),
            messages: Vec::new(),
            tools: vec![Tool::ProviderDefined {
                id: name.replace(':', "."),
                name: name.to_owned(),
                args,
                provider_metadata: ProviderMetadata::new(),
            }],
            params: GenerationParams::default(),
            response_format: None,
            tool_choice: None,
            stream: false,
        }
    }

    #[test]
    fn explicit_namespaces_select_hosted_web_tools() -> anyhow::Result<()> {
        for name in ["bitrouter:web_search", "bitrouter.web_search"] {
            let declarations = ServerToolDeclarations::from_prompt(&prompt_with(
                name,
                serde_json::json!({"parameters":{"backend":"exa","max_results":3}}),
            ));
            let search = declarations
                .web_search
                .ok_or_else(|| anyhow::anyhow!("search declaration missing"))?;
            assert_eq!(search.backend.as_deref(), Some("exa"));
            assert_eq!(search.max_results, Some(3));
        }
        let declarations = ServerToolDeclarations::from_prompt(&prompt_with(
            "bitrouter:web_fetch",
            serde_json::json!({"backend":"jina","max_content_tokens":99}),
        ));
        let fetch = declarations
            .web_fetch
            .ok_or_else(|| anyhow::anyhow!("fetch declaration missing"))?;
        assert_eq!(fetch.backend.as_deref(), Some("jina"));
        assert_eq!(fetch.max_content_tokens, Some(99));
        Ok(())
    }

    #[test]
    fn native_and_foreign_web_tools_stay_provider_hosted() {
        for name in [
            "web_search",
            "web_fetch",
            "openai:web_search",
            "anthropic.web_search",
        ] {
            assert!(
                ServerToolDeclarations::from_prompt(&prompt_with(name, serde_json::json!({})))
                    .is_empty()
            );
        }
    }

    #[test]
    fn forwards_native_search_configuration() -> anyhow::Result<()> {
        let tools = forwarded_tools(&[serde_json::json!({
            "type":"anthropic:web_search_20250305", "name":"web_search", "max_uses":3
        })]);
        let Some(Tool::ProviderDefined { id, name, args, .. }) = tools.first() else {
            anyhow::bail!("native search definition missing");
        };
        assert_eq!(id, "anthropic.web_search_20250305");
        assert_eq!(name, "web_search");
        assert_eq!(args["max_uses"], 3);
        assert!(args.get("type").is_none() && args.get("name").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn hook_captures_explicit_hosted_declarations() -> anyhow::Result<()> {
        let prompt = prompt_with("bitrouter:web_search", serde_json::json!({}));
        let mut ctx = PipelineContext::new(PipelineRequest::new(
            "fixture/model",
            CallerContext::local(),
            prompt,
        ));
        assert!(matches!(
            ServerToolDeclarationsHook.check(&mut ctx).await?,
            HookDecision::Allow
        ));
        assert!(ctx.get_metadata(declarations_plugin_id()).is_some());
        Ok(())
    }
}
