//! The [`RouterToolset`] executor seam and a [`ToolsetRegistry`] that composes
//! several toolsets and resolves an intercepted tool call to its owner.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;

use super::classify::RouterCall;
use crate::gateway::caller::CallerContext;
use crate::gateway::error::Result;
use crate::gateway::extensions::plugin::PluginId;
use crate::gateway::pipeline::context::PipelineContext;
use crate::gateway::pipeline::types::RoutingTarget;
use bitrouter_ai::types::{
    ApiProtocol, Content, Prompt, ProviderMetadata, StreamPart, Tool, ToolResultOutput,
    set_provider_metadata,
};

/// An owned, cheap-to-clone snapshot of the per-request context handed to a
/// [`RouterToolset`]. Carries the [`CallerContext`], the request's
/// plugin-scoped metadata map — where a consumer stashes request-scoped state
/// such as the resolved principal or a per-request tool declaration — the
/// client's protocol and the request id, and what toolsets keep for the
/// request (see [`Self::keep_for_request`]).
///
/// Owned rather than a `&PipelineContext` because a server-tool execution can
/// outlive the borrow: the streaming stitcher moves it into a `'static` stream.
#[derive(Debug, Clone)]
pub struct ToolContext {
    caller: CallerContext,
    metadata: HashMap<PluginId, serde_json::Value>,
    client_protocol: Option<ApiProtocol>,
    request_id: String,
    kept: Arc<Kept>,
}

/// What toolsets keep for one request, by key. It is dropped with the last
/// copy of the request's [`ToolContext`].
#[derive(Default)]
struct Kept(std::sync::Mutex<HashMap<&'static str, Box<dyn Send>>>);

impl std::fmt::Debug for Kept {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Kept").finish_non_exhaustive()
    }
}

impl ToolContext {
    /// Snapshot the live pipeline context for a server-tool execution. The
    /// snapshot and its copies keep their own resources for the request (see
    /// [`Self::keep_for_request`]).
    pub fn from_pipeline(ctx: &PipelineContext) -> Self {
        Self {
            caller: ctx.caller().clone(),
            metadata: ctx.metadata().clone(),
            client_protocol: ctx.inbound_protocol(),
            request_id: ctx.request_id().to_owned(),
            kept: Arc::default(),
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

    /// The protocol the client speaks, which decides how a natively rendered
    /// call looks to it. `None` when the request did not arrive over HTTP.
    pub fn client_protocol(&self) -> Option<&ApiProtocol> {
        self.client_protocol.as_ref()
    }

    /// The gateway request id.
    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    /// Keep what `make` returns until the request ends, unless something is
    /// kept under `key` already. The request ends when every copy of this
    /// context is dropped: when the non-streaming loop returns, or when the
    /// stream the loop returned has ended or is dropped, as when its client
    /// disconnects. A toolset holds a resource for the request this way, such
    /// as a container it must not lose between two of the request's calls.
    pub fn keep_for_request<T: Send + 'static>(&self, key: &'static str, make: impl FnOnce() -> T) {
        self.kept
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entry(key)
            .or_insert_with(|| Box::new(make()));
    }
}

/// What executing one router call produced, as the upstream model sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolExecution {
    /// The result body.
    pub output: ToolResultOutput,
    /// Provider metadata on the result, such as a native result kind, so the
    /// upstream encoder replays the result in its native shape.
    pub provider_metadata: ProviderMetadata,
    /// Toolset-private data for [`RouterToolset::render_result`], such as the
    /// streams and exit status of each command. The loop never sends it
    /// upstream.
    pub detail: Option<serde_json::Value>,
}

impl ToolExecution {
    /// A result with no provider metadata, replayed as an ordinary tool result.
    pub fn plain(output: ToolResultOutput) -> Self {
        Self {
            output,
            provider_metadata: ProviderMetadata::new(),
            detail: None,
        }
    }
}

/// One item of a call as the client sees it when its toolset renders calls
/// natively (see [`RouterToolset::render_call`]): a hosted call or its result,
/// carrying the client protocol's native metadata.
#[derive(Debug, Clone, PartialEq)]
pub enum RenderedItem {
    /// A hosted call.
    Call {
        /// Call id, unique within the response.
        id: String,
        /// Tool name.
        name: String,
        /// JSON-encoded input.
        arguments: String,
        /// The client protocol's native identity and fields.
        provider_metadata: ProviderMetadata,
    },
    /// A hosted call's result.
    Result {
        /// The rendered call this answers.
        call_id: String,
        /// Tool name, when the protocol carries one.
        tool_name: Option<String>,
        /// The result body.
        output: ToolResultOutput,
        /// The client protocol's native identity and fields.
        provider_metadata: ProviderMetadata,
    },
}

impl RenderedItem {
    /// The item as response content.
    pub fn into_content(self) -> Content {
        match self {
            Self::Call {
                id,
                name,
                arguments,
                provider_metadata,
            } => Content::ToolCall {
                id,
                name,
                arguments,
                provider_executed: true,
                dynamic: false,
                provider_metadata,
            },
            Self::Result {
                call_id,
                tool_name,
                output,
                provider_metadata,
            } => Content::ToolResult {
                call_id,
                tool_name,
                output,
                dynamic: false,
                provider_metadata,
            },
        }
    }

    /// The item as a stream part.
    pub fn into_part(self) -> StreamPart {
        match self {
            Self::Call {
                id,
                name,
                arguments,
                provider_metadata,
            } => StreamPart::ServerToolCall {
                id,
                name,
                arguments,
                server_name: None,
                dynamic: false,
                provider_metadata,
            },
            Self::Result {
                call_id,
                tool_name,
                output,
                provider_metadata,
            } => StreamPart::ServerToolResult {
                call_id,
                tool_name,
                output,
                dynamic: false,
                provider_metadata,
            },
        }
    }
}

/// Bounds a toolset sets for its own calls. `None` uses the loop's bound.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolLimits {
    /// How long one call may run.
    pub tool_timeout: Option<Duration>,
    /// Wall-clock time after which the loop starts no further round of this
    /// set's calls.
    pub total_budget: Option<Duration>,
}

/// A set of tools that BitRouter advertises to the model and executes itself.
///
/// Provider/transport-agnostic: an implementation may be backed by MCP, an
/// in-process registry, or anything else. Tool names are provider-namespaced
/// (prefixed) by the implementation so they cannot collide with the caller's
/// own tools.
#[async_trait]
pub trait RouterToolset: Send + Sync {
    /// Tools to advertise on this request, as canonical IR tools. `ctx`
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

    /// Whether this set executes a call to `name` carrying `provider_metadata`.
    /// By default a native-typed call (see [`native_call`]) belongs to the
    /// client, and the set executes the other calls it owns by name.
    fn owns_call(&self, name: &str, provider_metadata: &ProviderMetadata) -> bool {
        !native_call(provider_metadata) && self.owns(name)
    }

    /// Execute `call`. By default [`Self::call_tool`] with a plain result.
    async fn execute(&self, call: &RouterCall, ctx: &ToolContext) -> Result<ToolExecution> {
        self.call_tool(&call.name, &call.arguments, ctx)
            .await
            .map(ToolExecution::plain)
    }

    /// The result of a call the loop could not run: `output` says why
    /// (an error, a timeout or a denial). By default a plain result.
    fn failed(&self, _call: &RouterCall, output: ToolResultOutput) -> ToolExecution {
        ToolExecution::plain(output)
    }

    /// How the client sees `call`, when this set renders natively; `None`
    /// shows the default router item. A set that returns `Some` must also
    /// implement [`Self::render_result`].
    fn render_call(&self, _call: &RouterCall, _ctx: &ToolContext) -> Option<Vec<RenderedItem>> {
        None
    }

    /// How the client sees the result of a call [`Self::render_call`]
    /// rendered, including results from [`Self::failed`].
    fn render_result(
        &self,
        _call: &RouterCall,
        _execution: &ToolExecution,
        _ctx: &ToolContext,
    ) -> Vec<RenderedItem> {
        Vec::new()
    }

    /// Response-level provider metadata this set adds to the client response
    /// when the loop finishes, such as the container its calls ran in. The
    /// default adds nothing.
    async fn response_metadata(&self, _ctx: &ToolContext) -> ProviderMetadata {
        ProviderMetadata::new()
    }

    /// Bounds for this set's calls.
    fn limits(&self) -> ToolLimits {
        ToolLimits::default()
    }

    /// Whether `call` must run alone: after every earlier call of its turn
    /// has finished and before any later one starts. Other calls of a turn
    /// run concurrently.
    fn exclusive(&self, _call: &RouterCall) -> bool {
        false
    }

    /// Adapt one fallback candidate's copy of a loop turn's prompt to
    /// `target`, such as replacing the injected tools with the target's own
    /// dialect. `false` means `target` cannot serve the request, and the
    /// candidate is excluded like an admission refusal. The default keeps the
    /// prompt and every target.
    fn adapt_for_target(
        &self,
        _prompt: &mut Prompt,
        _target: &RoutingTarget,
        _ctx: &ToolContext,
    ) -> Result<bool> {
        Ok(true)
    }

    /// The tools whose calls [`Self::adapt_for_target`] restores from items
    /// the client replayed, which are router calls whether or not this turn
    /// advertises the tools: a request with `tool_choice: none` advertises
    /// none. The default restores none.
    fn replayed_tools(&self, _ctx: &ToolContext) -> &'static [&'static str] {
        &[]
    }

    /// The MCP server backing this set, when applicable. Lets the loop label a
    /// router tool call with its server so a framing encoder can reproduce the
    /// native `mcp_tool_use` block. Default `None` (e.g. an in-process set).
    fn server_name(&self) -> Option<&str> {
        None
    }
}

/// Whether provider metadata marks a call as native-typed: a call the client
/// executes in its own shape, which the router must hand back rather than run
/// by name. That is an OpenAI typed item (such as `custom_tool_call` or
/// `shell_call`), a namespaced call or a call made by a program, and an
/// Anthropic typed block or a block with extra fields other than a direct
/// caller. Annotations such as a Gemini thought signature or a cache
/// breakpoint do not make a call native.
pub fn native_call(provider_metadata: &ProviderMetadata) -> bool {
    let fields = |provider: &str| {
        provider_metadata
            .get(provider)
            .and_then(serde_json::Value::as_object)
    };
    let openai = fields("openai").is_some_and(|fields| {
        ["type", "namespace", "caller"]
            .iter()
            .any(|key| fields.contains_key(*key))
    });
    let anthropic = fields("anthropic").is_some_and(|fields| {
        fields.contains_key("type")
            || fields
                .get("blockExtra")
                .and_then(serde_json::Value::as_object)
                .is_some_and(|extra| {
                    extra
                        .iter()
                        .any(|(key, value)| key != "caller" || value["type"] != "direct")
                })
    });
    openai || anthropic
}

/// Merge `from` into `into` field by field within each provider namespace,
/// as a stream's response metadata parts are collected. A field of `from`
/// wins.
pub fn merge_metadata(into: &mut ProviderMetadata, from: ProviderMetadata) {
    for (namespace, fields) in from {
        match fields {
            serde_json::Value::Object(fields) => {
                for (key, value) in fields {
                    set_provider_metadata(into, &namespace, &key, value);
                }
            }
            other => {
                into.insert(namespace, other);
            }
        }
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

    /// The set that executes a call to `name` carrying `provider_metadata`.
    pub fn resolve_call(
        &self,
        name: &str,
        provider_metadata: &ProviderMetadata,
    ) -> Option<&Arc<dyn RouterToolset>> {
        self.sets
            .iter()
            .find(|set| set.owns_call(name, provider_metadata))
    }

    /// Every set's response metadata, merged per provider namespace.
    pub async fn response_metadata(&self, ctx: &ToolContext) -> ProviderMetadata {
        let mut merged = ProviderMetadata::new();
        for set in &self.sets {
            merge_metadata(&mut merged, set.response_metadata(ctx).await);
        }
        merged
    }

    /// Let every set adapt a candidate's prompt to `target`; `false` when any
    /// set excludes the target.
    pub fn adapt_for_target(
        &self,
        prompt: &mut Prompt,
        target: &RoutingTarget,
        ctx: &ToolContext,
    ) -> Result<bool> {
        for set in &self.sets {
            if !set.adapt_for_target(prompt, target, ctx)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Every set's [`RouterToolset::replayed_tools`].
    pub fn replayed_tools(&self, ctx: &ToolContext) -> HashSet<&'static str> {
        self.sets
            .iter()
            .flat_map(|set| set.replayed_tools(ctx))
            .copied()
            .collect()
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
                client_protocol: None,
                request_id: "test-request".to_owned(),
                kept: Arc::default(),
            }
        }

        /// The fixture context for a client speaking `protocol`.
        pub fn for_client(mut self, protocol: ApiProtocol) -> Self {
            self.client_protocol = Some(protocol);
            self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    async fn registry_lists_tools_and_resolves_owner() -> Result<()> {
        let mock = Arc::new(MockToolset {
            tools: vec![func("search"), func("fetch")],
        });
        let reg = ToolsetRegistry::new(vec![mock]);
        let ctx = ToolContext::new(CallerContext::local(), Default::default());
        let (tools, owned) = reg.list_all(&ctx).await?;
        assert_eq!(tools.len(), 2);
        assert!(owned.contains("search"));
        assert!(owned.contains("fetch"));
        assert!(
            reg.resolve_call("search", &ProviderMetadata::new())
                .is_some()
        );
        assert!(
            reg.resolve_call("missing", &ProviderMetadata::new())
                .is_none()
        );
        Ok(())
    }

    fn metadata(provider: &str, fields: serde_json::Value) -> ProviderMetadata {
        ProviderMetadata::from([(provider.to_owned(), fields)])
    }

    #[test]
    fn native_typed_calls_belong_to_the_client_and_annotated_ones_to_the_router() {
        let set = MockToolset {
            tools: vec![func("search")],
        };
        for annotated in [
            ProviderMetadata::new(),
            metadata("google", serde_json::json!({"thoughtSignature": "sig"})),
            metadata(
                "anthropic",
                serde_json::json!({"cacheControl": {"type": "ephemeral"}}),
            ),
            metadata(
                "anthropic",
                serde_json::json!({"blockExtra": {"caller": {"type": "direct"}}}),
            ),
        ] {
            assert!(set.owns_call("search", &annotated), "{annotated:?}");
        }
        for native in [
            metadata("openai", serde_json::json!({"type": "custom_tool_call"})),
            metadata(
                "openai",
                serde_json::json!({"type": "shell_call", "item": {}}),
            ),
            metadata("openai", serde_json::json!({"namespace": "acp"})),
            metadata("openai", serde_json::json!({"caller": {"type": "program"}})),
            metadata("anthropic", serde_json::json!({"type": "server_tool_use"})),
            metadata(
                "anthropic",
                serde_json::json!({"blockExtra": {"caller": {"type": "code_execution_20260120"}}}),
            ),
            metadata(
                "anthropic",
                serde_json::json!({"blockExtra": {"toolset_name": "files"}}),
            ),
        ] {
            assert!(!set.owns_call("search", &native), "{native:?}");
        }
    }
}
