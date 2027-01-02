//! The [`RouterToolset`] executor seam and a [`ToolsetRegistry`] that composes
//! several toolsets and resolves an intercepted tool call to its owner.

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::task::TaskTracker;
use tracing::Instrument;

use crate::gateway::caller::CallerContext;
use crate::gateway::error::Result;
use crate::gateway::extensions::plugin::PluginId;
use crate::gateway::pipeline::context::PipelineContext;
use crate::gateway::pipeline::owned_tasks::OwnedTasks;
use crate::gateway::pipeline::tasks::with_telemetry_context;
use bitrouter_ai::types::{Tool, ToolResultOutput};

/// Runs work that must end properly even if nobody waits for it any more, such
/// as a nested completion that still has to settle.
#[derive(Clone)]
pub(crate) struct HostTasks {
    owned: Option<Arc<OwnedTasks>>,
    detached: TaskTracker,
}

impl HostTasks {
    pub(crate) fn new(owned: Option<Arc<OwnedTasks>>, detached: TaskTracker) -> Self {
        Self { owned, detached }
    }

    /// The work runs to its end even when this future is dropped. `None`: it
    /// panicked or was aborted.
    ///
    /// Shutdown waits for the work without a limit of its own, so the work must
    /// end by itself.
    pub(crate) async fn run<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Option<T> {
        let (sender, receiver) = tokio::sync::oneshot::channel();
        // A spawned task does not inherit the current span.
        let work = async move {
            let _ = sender.send(work.await);
        }
        .instrument(tracing::Span::current());
        match &self.owned {
            Some(owned) => owned.spawn_execution(work),
            None => {
                self.detached.spawn(with_telemetry_context(work));
            }
        }
        receiver.await.ok()
    }
}

impl std::fmt::Debug for HostTasks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostTasks").finish_non_exhaustive()
    }
}

/// An owned, cheap-to-clone snapshot of the per-request context handed to a
/// [`RouterToolset`]. Carries the [`CallerContext`] and the request's
/// plugin-scoped metadata map — where a consumer stashes request-scoped state
/// such as the resolved principal or a per-request tool declaration.
///
/// Owned rather than a `&PipelineContext` because a server-tool execution can
/// outlive the borrow: the streaming stitcher moves it into a `'static` stream.
#[derive(Debug, Clone)]
pub struct ToolContext {
    caller: CallerContext,
    metadata: HashMap<PluginId, serde_json::Value>,
    tasks: HostTasks,
}

impl ToolContext {
    /// Snapshot the live pipeline context for a server-tool execution.
    pub(crate) fn from_pipeline(ctx: &PipelineContext, tasks: HostTasks) -> Self {
        Self {
            caller: ctx.caller().clone(),
            metadata: ctx.metadata().clone(),
            tasks,
        }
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

    /// Where a call starts work that outlives it.
    pub(crate) fn tasks(&self) -> &HostTasks {
        &self.tasks
    }
}

/// Read the arguments of a model-issued call. A model may send nothing for a
/// tool that needs nothing. Everything else that is not a JSON object is an
/// error the model can correct.
pub(super) fn parse_arguments(arguments: &str) -> std::result::Result<serde_json::Value, String> {
    if arguments.trim().is_empty() {
        return Ok(serde_json::json!({}));
    }
    serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(arguments)
        .map(serde_json::Value::Object)
        .map_err(|error| format!("the arguments are not a JSON object: {error}"))
}

/// A set of tools that BitRouter advertises to the model and executes itself.
///
/// Provider/transport-agnostic: an implementation may be backed by MCP, an
/// in-process registry, or anything else. Tool names are provider-namespaced
/// (prefixed) by the implementation so they cannot collide with the caller's
/// own tools.
#[async_trait]
pub trait RouterToolset: Send + Sync {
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
                tasks: HostTasks::new(None, TaskTracker::new()),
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

    #[test]
    fn arguments_are_empty_or_a_json_object() {
        assert_eq!(parse_arguments(""), Ok(serde_json::json!({})));
        assert_eq!(
            parse_arguments(r#"{"q":"rust"}"#),
            Ok(serde_json::json!({ "q": "rust" }))
        );
        for broken in [r#"{"q":"#, r#"["rust"]"#, "null"] {
            assert!(
                parse_arguments(broken)
                    .is_err_and(|error| error.starts_with("the arguments are not a JSON object: ")),
                "{broken} was accepted"
            );
        }
    }

    /// Start work, drop the future that waits for it, then let the work end.
    async fn abandon(tasks: &HostTasks) -> tokio::sync::oneshot::Receiver<()> {
        let (finish, gate) = tokio::sync::oneshot::channel::<()>();
        let (finished, done) = tokio::sync::oneshot::channel();
        let mut waiting = Box::pin(tasks.run(async move {
            let _ = gate.await;
            let _ = finished.send(());
        }));
        assert!(futures::poll!(waiting.as_mut()).is_pending());
        drop(waiting);
        finish.send(()).unwrap();
        done
    }

    #[tokio::test]
    async fn work_goes_on_when_nobody_waits_for_it() {
        let tracker = TaskTracker::new();
        let done = abandon(&HostTasks::new(None, tracker.clone())).await;
        tracker.close();
        tracker.wait().await;
        done.await.unwrap();

        let owner = Arc::new(OwnedTasks::default());
        let tracker = TaskTracker::new();
        let done = abandon(&HostTasks::new(Some(owner.clone()), tracker.clone())).await;
        assert!(tracker.is_empty(), "the owned lifecycle keeps the work");
        owner.close_sources();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
        assert!(matches!(
            owner.drain_until(deadline).await,
            Ok(crate::gateway::pipeline::owned_tasks::Drain::Joined(summary))
                if summary.joined == 1 && summary.is_clean()
        ));
        done.await.unwrap();
    }

    #[tokio::test]
    async fn work_that_panics_has_no_result() {
        let tasks = HostTasks::new(None, TaskTracker::new());
        assert_eq!(tasks.run(async { 7 }).await, Some(7));
        assert_eq!(tasks.run(async { panic!("broken tool") }).await, None::<()>);
    }
}
