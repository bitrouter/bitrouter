//! Executor selection for hosted sandbox tools, decided before routing.
//!
//! See `specs/behavior/gateway/hosted-sandbox-tools.md`. With a sandbox
//! configured, [`SandboxSelectionHook`] looks at each request that declares an
//! in-scope hosted tool: Responses `shell` with a container environment, or
//! Messages `code_execution_20260120` or later. A gateway container id pins
//! emulation and any other container id pins delegation, which is the existing
//! same-protocol passthrough. Without a reference, a Responses request
//! continues in the container of its context when one resolves (the one its
//! last replayed `shell_call` names, else the one the response it continues
//! used), and otherwise the sandbox emulates in a new container, whose id is
//! minted here. An emulated request is checked for the refusals, a
//! referenced container is looked up, and the [`SandboxPlan`] is stashed in
//! the request metadata for [`super::toolset::SandboxToolset`]. A request
//! that replays gateway-rendered items must be emulated, and its
//! history must invert (see [`super::history`]). Without a sandbox the hook is
//! not installed and every request delegates.

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::history;
use super::registry::{ClientProtocol, ContainerRegistry};
use super::toolset::DIALECT_TOOLS;
use crate::config::server_tools::sandbox::{SandboxNetwork, SandboxSettings};
use crate::continuation::ContinuationRequestPlan;
use crate::gateway::caller::CallerContext;
use crate::gateway::error::{BitrouterError, Result};
use crate::gateway::extensions::plugin::PluginId;
use crate::gateway::pipeline::context::PipelineContext;
use crate::gateway::pipeline::hooks::{HookDecision, PreRequestHook};
use crate::gateway::pipeline::server_tools::loop_controller::tool_tail;
use crate::gateway::pipeline::server_tools::toolset::ToolContext;
use bitrouter_ai::conversion::protocol::values::extra_value_for_protocol;
use bitrouter_ai::types::{ApiProtocol, Prompt, Tool, provider_namespace};

/// Canonical id prefix of Anthropic's `code_execution` tool versions.
const CODE_EXECUTION_PREFIX: &str = "anthropic.code_execution_";
/// The first `code_execution` version the gateway emulates.
const FIRST_CODE_EXECUTION: &str = "20260120";

/// Plugin id under which the [`SandboxPlan`] of an emulated request is
/// stashed on the request context.
pub fn sandbox_plan_plugin_id() -> &'static PluginId {
    static ID: OnceLock<PluginId> = OnceLock::new();
    ID.get_or_init(|| PluginId::new("bitrouter:sandbox-plan"))
}

/// How the gateway emulates a request's hosted sandbox tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxPlan {
    /// The client protocol of the hosted tool, which its container serves.
    pub protocol: ClientProtocol,
    /// The gateway container the request uses.
    pub container_id: String,
    /// Whether the gateway minted `container_id` for this request, so the
    /// first sandbox call creates the container. Otherwise the client
    /// referenced an existing container.
    pub minted: bool,
}

impl SandboxPlan {
    /// The plan of this request, when the gateway emulates its hosted tool.
    pub fn from_context(ctx: &ToolContext) -> Option<Self> {
        ctx.get_metadata(sandbox_plan_plugin_id())
            .and_then(|value| serde_json::from_value(value.clone()).ok())
    }

    /// The plan the selection hook stashed on the request `ctx`, if the
    /// request is emulated.
    pub fn of_request(ctx: &PipelineContext) -> Option<Self> {
        ctx.metadata()
            .get(sandbox_plan_plugin_id())
            .and_then(|value| serde_json::from_value(value.clone()).ok())
    }
}

/// The client protocol of an in-scope hosted sandbox declaration.
fn hosted_protocol(tool: &Tool) -> Option<ClientProtocol> {
    let Tool::ProviderDefined { id, args, .. } = tool else {
        return None;
    };
    if id == "openai.shell" {
        return matches!(
            args["environment"]["type"].as_str(),
            Some("container_auto" | "container_reference")
        )
        .then_some(ClientProtocol::Responses);
    }
    let version = id.strip_prefix(CODE_EXECUTION_PREFIX)?;
    (version.len() == FIRST_CODE_EXECUTION.len()
        && version.bytes().all(|byte| byte.is_ascii_digit())
        && version >= FIRST_CODE_EXECUTION)
        .then_some(ClientProtocol::Messages)
}

/// Whether an emulated request drops `tool` before dispatch: a `shell` with a
/// container environment, or any `code_execution` version.
pub(super) fn hosted_declaration(tool: &Tool) -> bool {
    hosted_protocol(tool).is_some()
        || matches!(tool, Tool::ProviderDefined { id, .. } if id.starts_with(CODE_EXECUTION_PREFIX))
}

/// Whether a request field is set: neither absent, null nor an empty list.
fn present(value: &Value) -> bool {
    !value.is_null() && value.as_array().is_none_or(|items| !items.is_empty())
}

fn refused(reason: impl std::fmt::Display) -> Result<()> {
    Err(BitrouterError::bad_request(format!(
        "hosted sandbox tool refused: {reason}"
    )))
}

/// The error for a container id that does not resolve, whichever way it
/// misses: unknown, foreign, of the other protocol or destroyed.
pub(super) fn container_not_found(id: &str) -> BitrouterError {
    BitrouterError::NotFound(format!("container {id}"))
}

/// Refuse replayed gateway-rendered items that cannot reach the upstream:
/// in a request that does not emulate the hosted tool, or in history that
/// cannot be inverted.
fn check_history(prompt: &Prompt, plan: Option<&SandboxPlan>) -> Result<()> {
    if !history::replays_rendered(prompt) {
        return Ok(());
    }
    let Some(plan) = plan else {
        return refused(
            "the history replays gateway-rendered sandbox items, but the request does not \
             declare the hosted sandbox tool with a gateway container",
        );
    };
    history::check(prompt, plan.protocol)
}

/// Whether `id` has the shape of a gateway container id of either protocol.
/// A reference of the other protocol's shape still pins emulation, and is
/// then not found.
fn gateway_id(id: &str) -> bool {
    [ClientProtocol::Responses, ClientProtocol::Messages]
        .into_iter()
        .any(|protocol| protocol.is_gateway_id(id))
}

/// Selects the executor of in-scope hosted sandbox tools when a sandbox is
/// configured. Installed only with a sandbox.
pub struct SandboxSelectionHook {
    network: SandboxNetwork,
    allow_network_mismatch: bool,
    registry: Arc<ContainerRegistry>,
}

impl SandboxSelectionHook {
    /// A hook for the configured sandbox, whose containers `registry` holds.
    pub fn new(settings: &SandboxSettings, registry: Arc<ContainerRegistry>) -> Self {
        Self {
            network: settings.network,
            allow_network_mismatch: settings.allow_network_mismatch,
            registry,
        }
    }

    /// Refuse a referenced container that does not resolve for `caller`
    /// before routing, with the same not-found error for every miss.
    async fn check_reference(&self, plan: &SandboxPlan, caller: &CallerContext) -> Result<()> {
        if plan.minted {
            return Ok(());
        }
        match self
            .registry
            .expiry(&plan.container_id, caller, plan.protocol)
            .await
        {
            Ok(Some(_)) => Ok(()),
            Ok(None) => Err(container_not_found(&plan.container_id)),
            Err(error) => Err(BitrouterError::internal(error)),
        }
    }

    /// The container a `container_auto` request continues in: the one the
    /// last replayed `shell_call` of `prompt` names, else the one the request
    /// of the `continued` response used. `None` when there is none or it
    /// does not resolve for `caller`, and the request gets a new container.
    async fn context_container(
        &self,
        prompt: &Prompt,
        continued: Option<&str>,
        caller: &CallerContext,
    ) -> Result<Option<String>> {
        let Some(id) = history::replayed_container(prompt).or(continued) else {
            return Ok(None);
        };
        match self
            .registry
            .expiry(id, caller, ClientProtocol::Responses)
            .await
        {
            Ok(found) => Ok(found.map(|_| id.to_owned())),
            Err(error) => Err(BitrouterError::internal(error)),
        }
    }

    /// The plan for `prompt`: `None` delegates (no in-scope declaration, or a
    /// container id the gateway did not issue), and an error refuses.
    fn select(&self, prompt: &Prompt) -> Result<Option<SandboxPlan>> {
        let Some((declaration, protocol)) = prompt
            .tools
            .iter()
            .find_map(|tool| hosted_protocol(tool).map(|protocol| (tool, protocol)))
        else {
            return Ok(None);
        };
        // Only a `shell` declaration has an environment.
        let environment = match declaration {
            Tool::ProviderDefined { args, .. } => args.get("environment"),
            Tool::Function { .. } => None,
        };
        let container =
            extra_value_for_protocol(&prompt.params, &ApiProtocol::Messages, "container")
                .filter(|_| protocol == ClientProtocol::Messages);
        let reference = match protocol {
            ClientProtocol::Responses => environment
                .filter(|environment| environment["type"] == "container_reference")
                .map(|environment| environment["container_id"].as_str().unwrap_or_default()),
            ClientProtocol::Messages => {
                container.and_then(|container| container.as_str().or(container["id"].as_str()))
            }
        };
        if reference.is_some_and(|id| !gateway_id(id)) {
            return Ok(None);
        }
        self.refuse(prompt, environment, container)?;
        // A new container's id is minted now, so every call and the client
        // see one id; the container is created when the first call runs.
        Ok(Some(match reference {
            Some(id) => SandboxPlan {
                protocol,
                container_id: id.to_owned(),
                minted: false,
            },
            None => SandboxPlan {
                protocol,
                container_id: protocol.mint_id(),
                minted: true,
            },
        }))
    }

    /// The refusals of an emulated request that need no container lookup.
    fn refuse(
        &self,
        prompt: &Prompt,
        environment: Option<&Value>,
        container: Option<&Value>,
    ) -> Result<()> {
        if let Some(environment) = environment {
            let policy = &environment["network_policy"];
            if !policy.is_null() && policy["type"] != "disabled" {
                return refused("an allowlist `network_policy` is not supported");
            }
            if present(&policy["domain_secrets"]) {
                return refused("`domain_secrets` are not supported");
            }
            for field in ["domain_secrets", "skills", "file_ids", "memory_limit"] {
                if present(&environment[field]) {
                    return refused(format!(
                        "the shell environment's `{field}` is not supported"
                    ));
                }
            }
        }
        if container.is_some_and(|container| present(&container["skills"])) {
            return refused("container `skills` are not supported");
        }
        // Every emulated request expects no network: `code_execution` has
        // none, and a `shell` with an allowlist was refused above.
        if self.network == SandboxNetwork::Open && !self.allow_network_mismatch {
            return refused(
                "the request expects no network, but the sandbox declares `network: open`; \
                 set `server_tools.sandbox.allow_network_mismatch` to serve it anyway",
            );
        }
        if prompt.tools.iter().any(|tool| {
            matches!(tool, Tool::ProviderDefined { id, .. } if tool_tail(id) == "code_interpreter")
        }) {
            return refused("`code_interpreter` cannot run beside an emulated sandbox");
        }
        let responses =
            |key| extra_value_for_protocol(&prompt.params, &ApiProtocol::Responses, key);
        if responses("background").is_some_and(|value| !value.is_null() && *value != false) {
            return refused("`background` mode is not supported");
        }
        if responses("multi_agent").and_then(|value| value.get("enabled"))
            == Some(&Value::Bool(true))
        {
            return refused("`multi_agent` is not supported");
        }
        // The tool loop sends each upstream turn with the whole history so
        // far, which a stored conversation would append again.
        if responses("conversation").is_some_and(|value| !value.is_null()) {
            return refused(
                "`conversation` is not supported; replay the history or use \
                 `previous_response_id`",
            );
        }
        if prompt.tools.iter().any(programmatic) {
            return refused("programmatic tool calling is not supported");
        }
        if let Some(tool) = prompt.tools.iter().find(|tool| collides(tool)) {
            return refused(format!(
                "the client tool `{}` collides with a tool the gateway injects",
                tool.name()
            ));
        }
        Ok(())
    }
}

/// A Messages client function that code execution may call.
fn programmatic(tool: &Tool) -> bool {
    let Tool::Function {
        provider_metadata, ..
    } = tool
    else {
        return false;
    };
    provider_namespace(provider_metadata, "anthropic")
        .and_then(|fields| fields.get("toolExtra"))
        .and_then(|extra| extra.get("allowed_callers"))
        .and_then(Value::as_array)
        .is_some_and(|callers| callers.iter().any(|caller| caller != "direct"))
}

/// A client tool named like an injected dialect tool. A provider-defined
/// declaration matches by its tail name, as the loop strips such
/// declarations of advertised tools.
fn collides(tool: &Tool) -> bool {
    let name = match tool {
        Tool::Function { name, .. } => name.as_str(),
        Tool::ProviderDefined { name, .. } => tool_tail(name),
    };
    hosted_protocol(tool).is_none() && DIALECT_TOOLS.contains(&name)
}

#[async_trait]
impl PreRequestHook for SandboxSelectionHook {
    async fn revalidate_context(&self, ctx: &PipelineContext) -> Result<HookDecision> {
        // History removal changes neither the declarations nor the parameters
        // the plan depends on, and a reused container stays a valid
        // reference, but the remaining history must still invert.
        check_history(
            ctx.require_generation_prompt()?,
            SandboxPlan::of_request(ctx).as_ref(),
        )?;
        Ok(HookDecision::Allow)
    }

    async fn check(&self, ctx: &mut PipelineContext) -> Result<HookDecision> {
        let prompt = ctx.require_generation_prompt()?;
        let plan = self.select(prompt)?;
        check_history(prompt, plan.as_ref())?;
        if let Some(mut plan) = plan {
            if plan.minted && plan.protocol == ClientProtocol::Responses {
                let continued = ctx
                    .extension::<ContinuationRequestPlan>()
                    .and_then(|continued| continued.sandbox_container().map(str::to_owned));
                if let Some(id) = self
                    .context_container(prompt, continued.as_deref(), ctx.caller())
                    .await?
                {
                    plan.container_id = id;
                    plan.minted = false;
                }
            }
            self.check_reference(&plan, ctx.caller()).await?;
            let value = serde_json::to_value(&plan).map_err(BitrouterError::internal)?;
            ctx.set_metadata(sandbox_plan_plugin_id(), value);
        }
        Ok(HookDecision::Allow)
    }
}

#[cfg(test)]
mod tests;
