//! The upstream side of emulated hosted sandbox tools.
//!
//! See `specs/behavior/gateway/hosted-sandbox-tools.md`. When the request
//! carries a [`SandboxPlan`], [`SandboxToolset`] advertises the portable union
//! of the dialect tools as function tools. The loop thus strips the client's
//! hosted `shell` declaration and owns the dialect names. Each fallback
//! candidate then gets the dialect its model was trained on (see
//! [`RouterToolset::adapt_for_target`]). A request whose earlier turns called
//! sandbox tools keeps only targets of the same dialect, so the history stays
//! replayable without storing which target served it.
//!
//! Each call leases the request's container while it runs, and the request
//! holds it from the start of its loop until it ends, so the container is
//! not evicted between calls (see [`super::registry`]). Each call records
//! each operation it runs there in the audit trail ([`super::audit`]) and
//! returns its result in the dialect of the call (see [`super::results`]).
//! The client sees each call as hosted items of its protocol
//! ([`super::rendering`]): Messages blocks with the container in the
//! response, or a Responses `shell_call` naming its container. Its replayed
//! history is inverted for each candidate ([`super::history`]).

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use super::audit::Audit;
use super::calls::{CallKind, CallLimits, SandboxCall, ShellAction};
use super::history;
use super::registry::{ClientProtocol, ContainerRegistry, Lease, RegistryError, unix_now};
use super::rendering;
use super::results;
use super::selection::{SandboxPlan, container_not_found, hosted_declaration};
use crate::config::server_tools::sandbox::SandboxSettings;
use crate::gateway::caller::CallerContext;
use crate::gateway::error::{BitrouterError, Result};
use crate::gateway::pipeline::server_tools::classify::RouterCall;
use crate::gateway::pipeline::server_tools::toolset::{
    RenderedItem, RouterToolset, ToolContext, ToolExecution, ToolLimits, native_call,
};
use crate::gateway::pipeline::types::RoutingTarget;
use bitrouter_ai::conversion::protocol::values::extra_value_for_protocol;
use bitrouter_ai::types::{
    ApiProtocol, Content, Prompt, ProviderMetadata, Tool, ToolChoice, ToolResultOutput,
};

/// Wall-clock time from the start of the request after which, once a round
/// of sandbox calls has run, the loop starts no further round of any router
/// tool.
const ROUND_BUDGET: Duration = Duration::from_secs(30 * 60);

/// How long a request's hold on its container lasts at most: the round
/// budget, after which the request starts no further sandbox call, and a
/// minute for the hold starting before the loop's clock. A hold that
/// outlives its request lapses then.
const HOLD_LIMIT: Duration = Duration::from_secs(ROUND_BUDGET.as_secs() + 60);

/// The key under which a request keeps its hold on its container.
const HOLD_KEY: &str = "bitrouter:sandbox-container-hold";

pub(super) const SHELL_TOOL: &str = "shell";
pub(super) const APPLY_PATCH_TOOL: &str = "apply_patch";
pub(super) const BASH_TOOL: &str = "bash";
pub(super) const EDITOR_TOOL: &str = "str_replace_based_edit_tool";

/// Every tool name an upstream dialect injects.
pub(super) const DIALECT_TOOLS: [&str; 4] = [SHELL_TOOL, APPLY_PATCH_TOOL, BASH_TOOL, EDITOR_TOOL];

/// The tools one upstream target receives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dialect {
    /// Native `shell` with a local environment and native `apply_patch`.
    OpenAiNative,
    /// Function `shell` with the native `action` schema.
    FunctionShell,
    /// Native `bash_20250124` and `text_editor_20250728`.
    AnthropicNative,
    /// Function `bash` and `str_replace_based_edit_tool`.
    FunctionBash,
}

/// The shape a dialect's calls leave in history. Native Anthropic and
/// function `bash` calls are alike: plain calls by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum History {
    /// Native `shell_call` and `apply_patch_call` items.
    OpenAiNative,
    /// Function `shell` and `apply_patch` calls.
    FunctionShell,
    /// `bash` and `str_replace_based_edit_tool` calls.
    Bash,
}

impl Dialect {
    /// The dialect `target` was trained on, as its compatibility flags
    /// declare.
    fn for_target(target: &RoutingTarget) -> Self {
        match target.api_protocol {
            ApiProtocol::Responses if target.compatibility.responses.client_shell => {
                Self::OpenAiNative
            }
            ApiProtocol::Responses => Self::FunctionShell,
            ApiProtocol::Messages if target.compatibility.messages.client_bash_editor => {
                Self::AnthropicNative
            }
            _ => Self::FunctionBash,
        }
    }

    fn history(self) -> History {
        match self {
            Self::OpenAiNative => History::OpenAiNative,
            Self::FunctionShell => History::FunctionShell,
            Self::AnthropicNative | Self::FunctionBash => History::Bash,
        }
    }

    /// How this dialect forces the tool that serves a forced `choice` of the
    /// hosted tool.
    fn forced(self, choice: HostedChoice) -> Forced {
        match (self, choice) {
            (Self::OpenAiNative, HostedChoice::Command) => Forced::Native(SHELL_TOOL),
            (Self::OpenAiNative, HostedChoice::Patch) => Forced::Native(APPLY_PATCH_TOOL),
            (Self::FunctionShell, _) => Forced::Named(SHELL_TOOL),
            (Self::AnthropicNative | Self::FunctionBash, HostedChoice::Command) => {
                Forced::Named(BASH_TOOL)
            }
            (Self::AnthropicNative | Self::FunctionBash, HostedChoice::Patch) => {
                Forced::Named(EDITOR_TOOL)
            }
        }
    }

    fn tools(self) -> Vec<Tool> {
        match self {
            Self::OpenAiNative => vec![
                native(
                    "openai.shell",
                    SHELL_TOOL,
                    json!({"environment": {"type": "local"}}),
                ),
                native("openai.apply_patch", APPLY_PATCH_TOOL, json!({})),
            ],
            Self::FunctionShell => vec![shell_function()],
            Self::AnthropicNative => vec![
                native("anthropic.bash_20250124", BASH_TOOL, json!({})),
                native("anthropic.text_editor_20250728", EDITOR_TOOL, json!({})),
            ],
            Self::FunctionBash => vec![bash_function(), editor_function()],
        }
    }
}

/// The hosted tool a forced `tool_choice` names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HostedChoice {
    /// Messages `code_execution`, or Responses `shell`.
    Command,
    /// Responses `apply_patch`.
    Patch,
}

/// How a target is forced to call one tool.
enum Forced {
    /// The portable choice of a tool by name.
    Named(&'static str),
    /// A Responses selector of a native tool by its type.
    Native(&'static str),
}

/// The hosted tool a forced choice of `prompt` names: the Messages
/// `code_execution` declaration by its name, or a Responses selector by
/// type, which the codec leaves among the request's extras.
fn hosted_choice(prompt: &Prompt) -> Option<HostedChoice> {
    if let Some(ToolChoice::Tool { name }) = &prompt.tool_choice {
        return prompt
            .tools
            .iter()
            .any(|tool| hosted_declaration(tool) && tool.name() == name)
            .then_some(HostedChoice::Command);
    }
    match extra_value_for_protocol(&prompt.params, &ApiProtocol::Responses, "tool_choice")?
        .get("type")?
        .as_str()?
    {
        SHELL_TOOL => Some(HostedChoice::Command),
        APPLY_PATCH_TOOL => Some(HostedChoice::Patch),
        _ => None,
    }
}

/// Force the tool of `dialect` that serves a forced choice of the hosted
/// tool, or `auto` once a sandbox call of the request has run: the round met
/// the choice, as the loop decides for its own tools.
fn adapt_tool_choice(prompt: &mut Prompt, dialect: Dialect, ran: bool) {
    let Some(choice) = hosted_choice(prompt) else {
        return;
    };
    if prompt.params.extra_protocol == Some(ApiProtocol::Responses) {
        prompt.params.extra.remove("tool_choice");
    }
    prompt.params.supplemental_extra.remove("tool_choice");
    if ran {
        prompt.tool_choice = Some(ToolChoice::Auto);
        return;
    }
    match dialect.forced(choice) {
        Forced::Named(name) => {
            prompt.tool_choice = Some(ToolChoice::Tool {
                name: name.to_owned(),
            });
        }
        // Only Responses targets get the native dialect, so the selector
        // goes to a Responses upstream whatever the client spoke.
        Forced::Native(kind) => {
            prompt.tool_choice = None;
            prompt
                .params
                .supplemental_extra
                .insert("tool_choice".to_owned(), json!({ "type": kind }));
        }
    }
}

fn native(id: &str, name: &str, args: Value) -> Tool {
    Tool::ProviderDefined {
        id: id.to_owned(),
        name: name.to_owned(),
        args,
        provider_metadata: ProviderMetadata::new(),
    }
}

fn function(name: &str, description: &str, parameters: Value) -> Tool {
    Tool::Function {
        name: name.to_owned(),
        description: Some(description.to_owned()),
        parameters,
        strict: None,
        provider_metadata: ProviderMetadata::new(),
    }
}

/// OpenAI's `shell` call `action`, with every field required and the limits
/// nullable, as the native tool sends them.
fn shell_function() -> Tool {
    function(
        SHELL_TOOL,
        "Run shell commands in the sandbox. The commands of one call run \
         concurrently, each in a fresh shell; files persist between calls.",
        json!({
            "type": "object",
            "properties": {
                "commands": {
                    "type": "array",
                    "items": {"type": "string"},
                    "description": "The commands to run."
                },
                "timeout_ms": {
                    "type": ["integer", "null"],
                    "description": "Timeout for each command in milliseconds, or null for the default."
                },
                "max_output_length": {
                    "type": ["integer", "null"],
                    "description": "Characters kept of each output stream, or null for the default."
                }
            },
            "required": ["commands", "timeout_ms", "max_output_length"],
            "additionalProperties": false
        }),
    )
}

fn apply_patch_function() -> Tool {
    function(
        APPLY_PATCH_TOOL,
        "Apply a patch in the V4A diff format to files in the sandbox.",
        json!({
            "type": "object",
            "properties": {
                "input": {"type": "string", "description": "The patch."}
            },
            "required": ["input"],
            "additionalProperties": false
        }),
    )
}

/// Anthropic's `bash` input.
fn bash_function() -> Tool {
    function(
        BASH_TOOL,
        "Run a command in a persistent bash session in the sandbox. The working \
         directory, environment and background jobs persist between calls.",
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "The command to run."},
                "restart": {
                    "type": "boolean",
                    "description": "Restart the session instead of running a command."
                }
            }
        }),
    )
}

/// Anthropic's `str_replace_based_edit_tool` input.
fn editor_function() -> Tool {
    function(
        EDITOR_TOOL,
        "View, create and edit files in the sandbox.",
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "enum": ["view", "create", "str_replace", "insert"],
                    "description": "The command to run."
                },
                "path": {"type": "string", "description": "The file or directory."},
                "file_text": {"type": "string", "description": "For create: the file's contents."},
                "old_str": {
                    "type": "string",
                    "description": "For str_replace: text that occurs exactly once in the file."
                },
                "new_str": {"type": "string", "description": "For str_replace: the replacement."},
                "insert_line": {
                    "type": "integer",
                    "description": "For insert: the line to insert after; 0 inserts at the start."
                },
                "insert_text": {"type": "string", "description": "For insert: the text to insert."},
                "view_range": {
                    "type": "array",
                    "items": {"type": "integer"},
                    "description": "For view: the first and last line, 1-based; -1 ends at the end of the file."
                }
            },
            "required": ["command", "path"]
        }),
    )
}

/// Whether `tool` is one of the portable function tools the set advertises.
/// The selection hook refuses client tools with these names.
fn portable(tool: &Tool) -> bool {
    matches!(tool, Tool::Function { name, .. } if DIALECT_TOOLS.contains(&name.as_str()))
}

/// The `type` of an OpenAI native item.
pub(super) fn openai_type(provider_metadata: &ProviderMetadata) -> Option<&str> {
    provider_metadata.get("openai")?.get("type")?.as_str()
}

/// The dialect history of an upstream sandbox call, if `content` is one.
/// A `shell_call` that names a container ran in a hosted container, not in an
/// upstream dialect, and pins nothing; nor does a gateway-rendered call the
/// client replays, which is inverted for any dialect.
fn call_history(content: &Content) -> Option<History> {
    if history::rendered(content).is_some() {
        return None;
    }
    let Content::ToolCall {
        name,
        provider_executed: false,
        provider_metadata,
        ..
    } = content
    else {
        return None;
    };
    match (name.as_str(), openai_type(provider_metadata)) {
        (SHELL_TOOL, Some("shell_call")) => provider_metadata
            .get("openai")
            .and_then(|fields| fields["item"]["environment"]["type"].as_str())
            .is_none_or(|kind| kind == "local")
            .then_some(History::OpenAiNative),
        (APPLY_PATCH_TOOL, Some("apply_patch_call")) => Some(History::OpenAiNative),
        _ if native_call(provider_metadata) => None,
        (SHELL_TOOL | APPLY_PATCH_TOOL, _) => Some(History::FunctionShell),
        (BASH_TOOL | EDITOR_TOOL, _) => Some(History::Bash),
        _ => None,
    }
}

/// Send the results of sandbox calls without their error status, as the
/// same text. Only Messages carries the status of a tool result: Chat
/// Completions and Responses send the text alone, and GenerateContent cannot
/// send an error result at all. Results of other tools keep their status.
fn clear_error_status(prompt: &mut Prompt) {
    let calls: HashSet<String> = prompt
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .filter(|content| call_history(content).is_some())
        .filter_map(|content| match content {
            Content::ToolCall { id, .. } => Some(id.clone()),
            _ => None,
        })
        .collect();
    for content in prompt
        .messages
        .iter_mut()
        .flat_map(|message| &mut message.content)
    {
        if let Content::ToolResult {
            call_id, output, ..
        } = content
            && calls.contains(call_id.as_str())
            && let ToolResultOutput::ErrorText { value } = output
        {
            *output = ToolResultOutput::Text {
                value: std::mem::take(value),
            };
        }
    }
}

/// Serves emulated hosted sandbox tools to the upstream model and runs their
/// calls in the request's container.
pub struct SandboxToolset {
    registry: Arc<ContainerRegistry>,
    limits: CallLimits,
    audit: Audit,
}

impl SandboxToolset {
    /// A toolset whose containers come from `registry`, with the command
    /// limits of `settings`, auditing every operation in `audit`.
    pub fn new(registry: Arc<ContainerRegistry>, settings: &SandboxSettings, audit: Audit) -> Self {
        Self {
            registry,
            limits: CallLimits::new(settings),
            audit,
        }
    }

    /// Lease the plan's container for one call: create it on the first call
    /// when the gateway minted its id, otherwise look up the client's
    /// reference. Every miss is the same not-found error. A new container
    /// beyond a configured limit fails the call with the limit's message,
    /// which the loop returns to the model as the call's result.
    async fn lease(&self, plan: &SandboxPlan, caller: &CallerContext) -> Result<Lease> {
        let now = unix_now();
        let lease = if plan.minted {
            self.registry
                .acquire_or_create(&plan.container_id, caller, plan.protocol, now)
                .await
        } else {
            self.registry
                .acquire(&plan.container_id, caller, plan.protocol, now)
                .await
        };
        lease.map_err(|error| match error {
            RegistryError::NotFound => container_not_found(&plan.container_id),
            RegistryError::Limit(message) => BitrouterError::Forbidden(message),
            error => BitrouterError::internal(error),
        })
    }

    /// Hold the plan's container for the request until the request ends
    /// (see [`ContainerRegistry::hold`] and [`ToolContext::keep_for_request`]),
    /// whether the request created the container or referenced it. Taken
    /// once per request.
    fn hold(&self, plan: &SandboxPlan, ctx: &ToolContext) {
        ctx.keep_for_request(HOLD_KEY, || {
            let until =
                unix_now().saturating_add(i64::try_from(HOLD_LIMIT.as_secs()).unwrap_or(i64::MAX));
            self.registry.hold(&plan.container_id, until)
        });
    }
}

/// The plan of a request whose client speaks the protocol of its hosted
/// tool, the protocol its calls are rendered in. A request that did not
/// arrive from such a client keeps the default router items.
fn rendered_plan(ctx: &ToolContext) -> Option<SandboxPlan> {
    SandboxPlan::from_context(ctx)
        .filter(|plan| ctx.client_protocol() == Some(&plan.protocol.api_protocol()))
}

/// The text of a result, such as one the loop made for a call it could not
/// run.
pub(super) fn result_text(output: &ToolResultOutput) -> String {
    match output {
        ToolResultOutput::Text { value } | ToolResultOutput::ErrorText { value } => value.clone(),
        ToolResultOutput::ExecutionDenied { reason } => reason
            .clone()
            .unwrap_or_else(|| "Tool call execution denied.".to_owned()),
        ToolResultOutput::Json { value } | ToolResultOutput::ErrorJson { value } => {
            value.to_string()
        }
        ToolResultOutput::Content { .. } => serde_json::to_string(output).unwrap_or_default(),
    }
}

#[async_trait]
impl RouterToolset for SandboxToolset {
    /// The portable tools, when the request has a plan. The loop lists the
    /// tools when it starts, so the request holds its container from then.
    async fn list_tools(&self, ctx: &ToolContext) -> Result<Vec<Tool>> {
        Ok(match SandboxPlan::from_context(ctx) {
            Some(plan) => {
                self.hold(&plan, ctx);
                vec![
                    shell_function(),
                    apply_patch_function(),
                    bash_function(),
                    editor_function(),
                ]
            }
            None => Vec::new(),
        })
    }

    /// Sandbox calls need their call id and native kind, so they run only
    /// through [`Self::execute`].
    async fn call_tool(
        &self,
        name: &str,
        _arguments: &str,
        _ctx: &ToolContext,
    ) -> Result<ToolResultOutput> {
        Err(BitrouterError::internal(format!(
            "sandbox call `{name}` must run through `execute`"
        )))
    }

    /// Run `call` in the request's container. The call leases the container
    /// while it runs, so a container is created by the first call and
    /// suspended whenever no call runs; the request holds it meanwhile, so
    /// it is not evicted. An input the call cannot run with fails before any
    /// container is leased.
    async fn execute(&self, call: &RouterCall, ctx: &ToolContext) -> Result<ToolExecution> {
        // The loop's limit for the call runs from about now.
        let deadline = self.limits.deadline(tokio::time::Instant::now());
        let plan = SandboxPlan::from_context(ctx)
            .ok_or_else(|| BitrouterError::internal("a sandbox call ran without a sandbox plan"))?;
        self.hold(&plan, ctx);
        let kind = CallKind::of(call).ok_or_else(|| {
            BitrouterError::internal(format!("`{}` is not a sandbox call", call.name))
        })?;
        let request = SandboxCall::parse(kind, &call.arguments).map_err(|error| {
            BitrouterError::bad_request(format!("invalid `{}` input: {error}", call.name))
        })?;
        if let SandboxCall::Edit(Err(error)) = &request {
            return Ok(results::editor_error(error));
        }
        let lease = self.lease(&plan, ctx.caller()).await?;
        let cwd = plan.protocol.working_directory();
        let audit = self
            .audit
            .call(ctx.request_id(), &plan.container_id, &call.id, cwd);
        // If this future is dropped mid-call, the call's commands are
        // dropped before the lease, so their kills are tracked by the time
        // the lease's release waits for them.
        let result = request
            .run(
                lease.sandbox(),
                &call.id,
                cwd,
                &self.limits,
                deadline,
                &audit,
            )
            .await;
        if let Err(error) = lease.release(unix_now()).await {
            tracing::warn!(%error, "failed to release a sandbox container lease");
        }
        result.map_err(BitrouterError::internal)
    }

    /// A native call keeps a well-formed native result, so the upstream
    /// history stays valid: a `shell_call_output` with the reason on stderr,
    /// or a `failed` `apply_patch_call_output`.
    fn failed(&self, call: &RouterCall, output: ToolResultOutput) -> ToolExecution {
        let message = result_text(&output);
        match CallKind::of(call) {
            Some(CallKind::NativeShell) => results::failed_native_shell(
                &message,
                ShellAction::max_output_length_of(&call.arguments),
            ),
            Some(CallKind::NativeApplyPatch) => results::failed_native_apply_patch(&message),
            _ => results::failed(&message),
        }
    }

    /// A Messages client sees hosted `server_tool_use` blocks, a Responses
    /// client one hosted `shell_call` in the request's container.
    fn render_call(&self, call: &RouterCall, ctx: &ToolContext) -> Option<Vec<RenderedItem>> {
        let plan = rendered_plan(ctx)?;
        match plan.protocol {
            ClientProtocol::Messages => rendering::messages_calls(call),
            ClientProtocol::Responses => {
                rendering::responses::calls(call, &plan.container_id, ctx.request_id())
            }
        }
    }

    fn render_result(
        &self,
        call: &RouterCall,
        execution: &ToolExecution,
        ctx: &ToolContext,
    ) -> Vec<RenderedItem> {
        match rendered_plan(ctx).map(|plan| plan.protocol) {
            Some(ClientProtocol::Messages) => rendering::messages_results(call, execution),
            Some(ClientProtocol::Responses) => {
                rendering::responses::results(call, execution, ctx.request_id())
            }
            None => Vec::new(),
        }
    }

    /// The Messages `container`, once it exists: its id and when it expires.
    /// A minted id that no call created reports nothing. Responses has no
    /// such field: each `shell_call` names its container.
    async fn response_metadata(&self, ctx: &ToolContext) -> ProviderMetadata {
        let Some(plan) =
            rendered_plan(ctx).filter(|plan| plan.protocol == ClientProtocol::Messages)
        else {
            return ProviderMetadata::new();
        };
        let expiry = match self
            .registry
            .expiry(&plan.container_id, ctx.caller(), plan.protocol)
            .await
        {
            Ok(expiry) => expiry,
            Err(error) => {
                tracing::warn!(%error, "failed to read a sandbox container's expiry");
                None
            }
        };
        let Some(expires_at) = expiry.and_then(|seconds| {
            chrono::DateTime::from_timestamp(seconds, 0)
                .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        }) else {
            return ProviderMetadata::new();
        };
        ProviderMetadata::from([(
            "anthropic".to_owned(),
            json!({"container": {"id": plan.container_id, "expires_at": expires_at}}),
        )])
    }

    /// Commands enforce their own timeouts, so a call may run a little
    /// longer than the longest command timeout: to wait for a command slot,
    /// and to kill a command and read its output. Its commands stop before
    /// this limit (see [`CallLimits::deadline`]).
    fn limits(&self) -> ToolLimits {
        ToolLimits {
            tool_timeout: Some(self.limits.call_timeout()),
            total_budget: Some(ROUND_BUDGET),
        }
    }

    /// Edits and patches run in item order relative to the commands around
    /// them.
    fn exclusive(&self, call: &RouterCall) -> bool {
        CallKind::of(call).is_some_and(CallKind::exclusive)
    }

    fn owns(&self, name: &str) -> bool {
        DIALECT_TOOLS.contains(&name)
    }

    /// The dialect calls: function calls by name, and OpenAI's native
    /// `shell_call` and `apply_patch_call`.
    fn owns_call(&self, name: &str, provider_metadata: &ProviderMetadata) -> bool {
        match openai_type(provider_metadata) {
            Some("shell_call") => name == SHELL_TOOL,
            Some("apply_patch_call") => name == APPLY_PATCH_TOOL,
            _ => !native_call(provider_metadata) && self.owns(name),
        }
    }

    /// Give `target` its dialect in place of the portable tools, and drop the
    /// hosted declarations and the Messages `container`. `false` when earlier
    /// sandbox calls of this request used another dialect. Rendered items the
    /// client replays become upstream calls and results in the target's
    /// dialect, and a forced choice of the hosted tool names the dialect's
    /// tool until a sandbox call has run.
    fn adapt_for_target(
        &self,
        prompt: &mut Prompt,
        target: &RoutingTarget,
        ctx: &ToolContext,
    ) -> Result<bool> {
        let Some(plan) = SandboxPlan::from_context(ctx) else {
            return Ok(true);
        };
        let dialect = Dialect::for_target(target);
        // The sandbox calls the upstream made in this request; replayed
        // calls are still rendered here.
        let histories: Vec<History> = prompt
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(call_history)
            .collect();
        if histories
            .iter()
            .any(|history| *history != dialect.history())
        {
            return Ok(false);
        }
        history::invert(prompt, plan.protocol, dialect.history())?;
        if target.api_protocol != ApiProtocol::Messages {
            clear_error_status(prompt);
        }
        adapt_tool_choice(prompt, dialect, !histories.is_empty());
        // A request with `tool_choice: none` was not given the portable
        // tools, and gets no dialect either.
        let injected = prompt.tools.iter().any(portable);
        prompt
            .tools
            .retain(|tool| !portable(tool) && !hosted_declaration(tool));
        if injected {
            prompt.tools.extend(dialect.tools());
        }
        if prompt.params.extra_protocol == Some(ApiProtocol::Messages) {
            prompt.params.extra.remove("container");
        }
        prompt.params.supplemental_extra.remove("container");
        Ok(true)
    }
}

#[cfg(test)]
mod tests;
