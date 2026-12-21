//! The [`RouterToolset`] executor seam and a [`ToolsetRegistry`] that composes
//! several toolsets and resolves an intercepted tool call to its owner.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use async_trait::async_trait;

use crate::gateway::caller::CallerContext;
use crate::gateway::error::Result;
use crate::gateway::extensions::plugin::PluginId;
use crate::gateway::pipeline::context::PipelineContext;
use bitrouter_ai::types::{Tool, ToolResultOutput};

/// An owned, cheap-to-clone snapshot of the per-request context handed to a
/// [`RouterToolset`]. Carries the [`CallerContext`] and the request's
/// plugin-scoped metadata map — where a consumer stashes request-scoped state
/// such as the resolved principal or a per-request tool declaration.
///
/// Owned rather than a `&PipelineContext` because a server-tool execution can
/// outlive the borrow: the streaming stitcher moves it into a `'static` stream.
#[derive(Clone)]
pub struct ToolContext {
    caller: CallerContext,
    scheduler: Arc<crate::orchestrator::scheduler::Scheduler>,
    metadata: HashMap<PluginId, serde_json::Value>,
}

impl ToolContext {
    pub(crate) fn for_prompt(
        caller: CallerContext,
        prompt: &bitrouter_ai::types::Prompt,
    ) -> Result<Self> {
        let declarations = super::declarations::ServerToolDeclarations::from_prompt(prompt);
        let value = serde_json::to_value(declarations).map_err(|_| {
            crate::gateway::error::BitrouterError::internal("invalid server tool declarations")
        })?;
        Ok(Self {
            caller,
            scheduler: Arc::new(crate::orchestrator::scheduler::Scheduler::new(
                &Default::default(),
            )),
            metadata: HashMap::from([(
                super::declarations::declarations_plugin_id().clone(),
                value,
            )]),
        })
    }

    /// Snapshot the live pipeline context for a server-tool execution.
    pub fn from_pipeline(ctx: &PipelineContext) -> Self {
        Self {
            caller: ctx.caller().clone(),
            scheduler: Arc::new(crate::orchestrator::scheduler::Scheduler::new(
                &Default::default(),
            )),
            metadata: ctx.metadata().clone(),
        }
    }

    pub(crate) fn with_scheduler(
        mut self,
        scheduler: Arc<crate::orchestrator::scheduler::Scheduler>,
    ) -> Self {
        self.scheduler = scheduler;
        self
    }

    pub(crate) fn scheduler(&self) -> &Arc<crate::orchestrator::scheduler::Scheduler> {
        &self.scheduler
    }

    /// The authenticated caller.
    pub fn caller(&self) -> &CallerContext {
        &self.caller
    }

    /// Read a plugin's request-scoped metadata blob (e.g. a resolved principal,
    /// or a per-request tool declaration stashed by a pre-request hook).
    pub fn get_metadata(&self, plugin_id: &PluginId) -> Option<&serde_json::Value> {
        self.metadata.get(plugin_id)
    }
}

/// A set of tools that BitRouter advertises to the model and executes itself.
///
/// Provider/transport-agnostic: an implementation may be backed by MCP, an
/// in-process registry, or anything else. Tool names are provider-namespaced
/// (prefixed) by the implementation so they cannot collide with the caller's
/// own tools.
#[async_trait]
pub trait RouterToolset: Send + Sync {
    /// Unknown remote tools and effects serialize unless their owner explicitly declares a read.
    fn effect(&self, _name: &str) -> crate::orchestrator::scheduler::Effect {
        crate::orchestrator::scheduler::Effect::Exclusive
    }
    /// A stateful orchestrator supplies its budgeted, journaled model driver.
    async fn call_tool_with_runner(
        &self,
        name: &str,
        arguments: &str,
        ctx: &ToolContext,
        _runner: &dyn super::nested::NestedRunner,
    ) -> Result<ToolResultOutput> {
        self.call_tool(name, arguments, ctx).await
    }

    /// Tools to advertise on this request, as canonical IR function tools. `ctx`
    /// exposes the caller and the request's metadata, so an implementation may
    /// advertise tools conditionally on the request.
    async fn list_tools(&self, ctx: &ToolContext) -> Result<Vec<Tool>>;

    /// Execute one model-issued call this set owns. `arguments` is the raw
    /// JSON string carried on the model's `Content::ToolCall`; `ctx` carries the
    /// caller and request metadata.
    async fn call_tool(
        &self,
        name: &str,
        arguments: &str,
        ctx: &ToolContext,
    ) -> Result<ToolResultOutput>;

    /// Whether this set owns `name`.
    fn owns(&self, name: &str) -> bool;

    /// The MCP server backing this set, when applicable. Lets the loop label a
    /// router tool call with its server so a framing encoder can reproduce the
    /// native `mcp_tool_use` block. Default `None` (e.g. an in-process set).
    fn server_name(&self) -> Option<&str> {
        None
    }
}

/// Composes several [`RouterToolset`]s: aggregates their advertised tools and
/// routes an intercepted call to the owning set.
pub struct ToolsetRegistry {
    sets: Vec<Arc<dyn RouterToolset>>,
}

impl ToolsetRegistry {
    /// Build a registry over `sets`.
    pub fn new(sets: Vec<Arc<dyn RouterToolset>>) -> Self {
        Self { sets }
    }

    /// Every set's advertised tools, paired with the set of router-owned tool
    /// names (used by the loop to classify which calls it must execute).
    pub async fn list_all(&self, ctx: &ToolContext) -> Result<(Vec<Tool>, BTreeSet<String>)> {
        let mut tools = Vec::new();
        let mut owned = BTreeSet::new();
        for set in &self.sets {
            for tool in set.list_tools(ctx).await? {
                owned.insert(tool.name().to_string());
                tools.push(tool);
            }
        }
        Ok((tools, owned))
    }

    /// The set that owns `name`, if any.
    pub fn resolve(&self, name: &str) -> Option<&Arc<dyn RouterToolset>> {
        self.sets.iter().find(|set| set.owns(name))
    }
}

#[cfg(test)]
mod fixtures {
    use super::*;

    impl ToolContext {
        /// Build a server-tool fixture context from explicit caller and metadata.
        pub fn new(caller: CallerContext, metadata: HashMap<PluginId, serde_json::Value>) -> Self {
            Self {
                caller,
                metadata,
                scheduler: Arc::new(crate::orchestrator::scheduler::Scheduler::new(
                    &Default::default(),
                )),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitrouter_ai::types::ProviderMetadata;

    struct MockToolset {
        tools: Vec<Tool>,
    }

    #[async_trait]
    impl RouterToolset for MockToolset {
        async fn list_tools(&self, _ctx: &ToolContext) -> Result<Vec<Tool>> {
            Ok(self.tools.clone())
        }
        async fn call_tool(
            &self,
            name: &str,
            _arguments: &str,
            _ctx: &ToolContext,
        ) -> Result<ToolResultOutput> {
            Ok(ToolResultOutput::Text {
                value: format!("ran {name}"),
            })
        }
        fn owns(&self, name: &str) -> bool {
            self.tools.iter().any(|t| t.name() == name)
        }
    }

    fn func(name: &str) -> Tool {
        Tool::Function {
            name: name.to_string(),
            description: None,
            parameters: serde_json::json!({}),
            strict: None,
            provider_metadata: ProviderMetadata::new(),
        }
    }

    #[tokio::test]
    async fn registry_lists_tools_and_resolves_owner() {
        let mock = Arc::new(MockToolset {
            tools: vec![func("search"), func("fetch")],
        });
        let reg = ToolsetRegistry::new(vec![mock]);
        let ctx = ToolContext::new(CallerContext::local(), Default::default());
        let (tools, owned) = reg.list_all(&ctx).await.unwrap();
        assert_eq!(tools.len(), 2);
        assert!(owned.contains("search"));
        assert!(owned.contains("fetch"));
        assert!(reg.resolve("search").is_some());
        assert!(reg.resolve("missing").is_none());
    }
}
