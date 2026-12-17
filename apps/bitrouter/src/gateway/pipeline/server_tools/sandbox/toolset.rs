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

use async_trait::async_trait;
use serde_json::{Value, json};

use super::selection::{SandboxPlan, hosted_declaration};
use crate::gateway::error::{BitrouterError, Result};
use crate::gateway::pipeline::server_tools::toolset::{RouterToolset, ToolContext, native_call};
use crate::gateway::pipeline::types::RoutingTarget;
use bitrouter_ai::types::{ApiProtocol, Content, Prompt, ProviderMetadata, Tool, ToolResultOutput};

const SHELL_TOOL: &str = "shell";
const APPLY_PATCH_TOOL: &str = "apply_patch";
const BASH_TOOL: &str = "bash";
const EDITOR_TOOL: &str = "str_replace_based_edit_tool";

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
enum History {
    OpenAiNative,
    FunctionShell,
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
fn openai_type(provider_metadata: &ProviderMetadata) -> Option<&str> {
    provider_metadata.get("openai")?.get("type")?.as_str()
}

/// The dialect history of an upstream sandbox call, if `content` is one.
/// A `shell_call` that names a container ran in a hosted container, not in an
/// upstream dialect, and pins nothing.
fn call_history(content: &Content) -> Option<History> {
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

/// Serves emulated hosted sandbox tools to the upstream model.
pub struct SandboxToolset;

#[async_trait]
impl RouterToolset for SandboxToolset {
    async fn list_tools(&self, ctx: &ToolContext) -> Result<Vec<Tool>> {
        Ok(match SandboxPlan::from_context(ctx) {
            Some(_) => vec![
                shell_function(),
                apply_patch_function(),
                bash_function(),
                editor_function(),
            ],
            None => Vec::new(),
        })
    }

    async fn call_tool(
        &self,
        name: &str,
        _arguments: &str,
        _ctx: &ToolContext,
    ) -> Result<ToolResultOutput> {
        Err(BitrouterError::internal(format!(
            "sandbox execution of `{name}` is not wired yet"
        )))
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
    /// sandbox calls in the history used another dialect.
    fn adapt_for_target(
        &self,
        prompt: &mut Prompt,
        target: &RoutingTarget,
        ctx: &ToolContext,
    ) -> Result<bool> {
        if SandboxPlan::from_context(ctx).is_none() {
            return Ok(true);
        }
        let dialect = Dialect::for_target(target);
        if prompt
            .messages
            .iter()
            .flat_map(|message| &message.content)
            .filter_map(call_history)
            .any(|history| history != dialect.history())
        {
            return Ok(false);
        }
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
