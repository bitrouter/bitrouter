//! MCP servers that a client declares in one request.
//!
//! Responses has the `mcp` tool, and Messages has `mcp_servers` with an
//! `mcp_toolset`. BitRouter is the MCP client in both: it lists the tools,
//! offers them to the model as ordinary functions, calls them, and reports
//! what happened in the API's own items. A model provider never gets a server
//! URL or a credential.
//!
//! [`RequestMcp::prepare`] takes the declarations and the MCP history out of
//! a prompt before anything else reads it. [`run`] then drives the turns.
//! See `specs/behavior/gateway/request-mcp.md`.

mod declare;
mod history;
mod names;
pub(crate) mod run;
mod wire;

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bitrouter_ai::types::{ApiProtocol, Prompt, ProviderMetadata, Tool, ToolChoice};
use http::HeaderMap;
use serde_json::json;

use self::declare::Server;
use self::history::History;
use self::names::{server_marker, tool_name};
use self::wire::Wire;
use crate::config::mcp::McpTransport;
use crate::gateway::betas;
use crate::gateway::error::{BitrouterError, Result};
use crate::gateway::mcp::request::{Connections, Connector};

/// <https://platform.claude.com/docs/en/agents-and-tools/mcp-connector>
const BETA_PREFIX: &str = "mcp-client-";
const BETA_BASIC: &str = "mcp-client-2025-11-20";
const BETA_LISTINGS: &str = "mcp-client-2026-09-15";
const BETA_IMAGES: &str = "mcp-client-2026-11-21";

const TOOL_TIMEOUT: Duration = Duration::from_secs(60);
const TOTAL_TIMEOUT: Duration = Duration::from_secs(600);

/// How a pipeline serves declared MCP servers.
pub(crate) struct RequestMcp {
    connector: Arc<Connector>,
    max_rounds: u32,
}

/// What one request said about MCP.
pub(crate) struct Session {
    wire: Wire,
    servers: Vec<Server>,
    history: History,
    connections: Connections,
    max_rounds: u32,
    /// The client's limit on calls in one response.
    max_calls: Option<u64>,
    called: Arc<Called>,
}

/// Whether a request has called a tool. SDKs repeat a request that failed with
/// a 429 or 5xx status, and that would call the tool again.
#[derive(Default)]
pub(crate) struct Called(AtomicBool);

impl Called {
    pub(crate) fn get(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

impl Session {
    /// What an access policy calls the server that `tool` stands for. Clients
    /// choose the label of a server, so a policy cannot rely on that.
    pub(crate) fn policy_name(&self, tool: &str) -> Option<String> {
        self.servers
            .iter()
            .find(|server| server_marker(&server.label) == tool)
            .map(|server| server.endpoint.to_string())
    }
}

impl RequestMcp {
    pub(crate) fn new(
        version: rmcp::model::ProtocolVersion,
        configured: HashMap<String, McpTransport>,
        private_hosts: &[String],
        max_rounds: u32,
    ) -> Self {
        Self {
            connector: Arc::new(Connector::new(version, configured, private_hosts)),
            max_rounds,
        }
    }

    /// Take everything about MCP out of a request. Nothing is contacted yet.
    pub(crate) fn prepare(
        &self,
        prompt: &mut Prompt,
        inbound: Option<&ApiProtocol>,
        headers: &mut HeaderMap,
        called: Arc<Called>,
    ) -> Result<Option<Session>> {
        let wire = match inbound {
            Some(ApiProtocol::Responses) => Wire::Responses,
            Some(ApiProtocol::Messages) => messages_wire(headers)?,
            _ => return Ok(None),
        };
        let servers = declare::take(prompt, wire)?;
        let history = history::rewrite(prompt, wire, &servers)?;
        if servers.is_empty() && history.is_empty() {
            return Ok(None);
        }
        let mut max_calls = None;
        if wire == Wire::Responses && !servers.is_empty() {
            refuse_detached(prompt)?;
            max_calls = take_max_calls(prompt)?;
            take_choice(prompt, &servers)?;
        }
        declare_used(prompt, &history);
        Ok(Some(Session {
            connections: Connections::new(Arc::clone(&self.connector), servers.len()),
            wire,
            servers,
            history,
            max_rounds: self.max_rounds,
            max_calls,
            called,
        }))
    }
}

fn refuse(message: impl Into<String>) -> BitrouterError {
    BitrouterError::bad_request(message.into())
}

/// The gateway is the MCP client, so these betas are for it alone.
fn messages_wire(headers: &mut HeaderMap) -> Result<Wire> {
    let betas = betas::take(headers, |beta| beta.starts_with(BETA_PREFIX));
    let betas: BTreeSet<String> = betas.into_iter().collect();
    if let Some(unknown) = betas
        .iter()
        .find(|beta| ![BETA_BASIC, BETA_LISTINGS, BETA_IMAGES].contains(&beta.as_str()))
    {
        return Err(refuse(format!(
            "the beta {unknown} is not supported; use {BETA_IMAGES}"
        )));
    }
    let images = betas.contains(BETA_IMAGES);
    if images && betas.len() > 1 {
        return Err(refuse(format!(
            "{BETA_IMAGES} cannot be combined with another mcp-client beta"
        )));
    }
    Ok(Wire::Messages {
        listings: images || betas.contains(BETA_LISTINGS),
        images,
    })
}

/// The gateway waits for each tool, so the response cannot outlive the
/// request or belong to a provider's conversation.
fn refuse_detached(prompt: &Prompt) -> Result<()> {
    let set = |field: &str| {
        prompt
            .params
            .extra
            .get(field)
            .is_some_and(|value| !value.is_null() && value != false)
    };
    match ["background", "conversation"]
        .into_iter()
        .find(|field| set(field))
    {
        Some(field) => Err(refuse(format!("'{field}' is not supported with MCP tools"))),
        None => Ok(()),
    }
}

/// The limit stays for the provider when the request also has its tools.
fn take_max_calls(prompt: &mut Prompt) -> Result<Option<u64>> {
    const FIELD: &str = "max_tool_calls";
    let Some(value) = prompt
        .params
        .extra
        .get(FIELD)
        .filter(|value| !value.is_null())
    else {
        return Ok(None);
    };
    let limit = value
        .as_u64()
        .ok_or_else(|| refuse("'max_tool_calls' must be a whole number"))?;
    if !prompt
        .tools
        .iter()
        .any(|tool| matches!(tool, Tool::ProviderDefined { .. }))
    {
        prompt.params.extra.remove(FIELD);
    }
    Ok(Some(limit))
}

/// A `tool_choice` that names an MCP server has a form only Responses has.
fn take_choice(prompt: &mut Prompt, servers: &[Server]) -> Result<()> {
    const FIELD: &str = "tool_choice";
    let Some(choice) = prompt.params.extra.get(FIELD) else {
        return Ok(());
    };
    if choice["type"] == "allowed_tools"
        && choice["tools"]
            .as_array()
            .is_some_and(|tools| tools.iter().any(|tool| tool["type"] == "mcp"))
    {
        return Err(refuse(
            "a tool_choice of type 'allowed_tools' cannot name an MCP server; use its allowed_tools",
        ));
    }
    if choice["type"] != "mcp" {
        return Ok(());
    }
    let label = choice["server_label"].as_str().unwrap_or_default();
    if !servers.iter().any(|server| server.label == label) {
        return Err(refuse(format!(
            "tool_choice names an MCP server that is not declared: '{label}'"
        )));
    }
    prompt.tool_choice = Some(match choice["name"].as_str() {
        Some(tool) => ToolChoice::Tool {
            name: tool_name(label, tool),
        },
        // No other API can require one of some tools.
        None if prompt.tools.len() > 1 => {
            return Err(refuse(
                "a tool_choice of type 'mcp' needs a name when the request has other tools",
            ));
        }
        None => ToolChoice::Required,
    });
    prompt.params.extra.remove(FIELD);
    Ok(())
}

/// Some APIs refuse calls in a conversation that declares no tools. An MCP
/// client has no reason to declare those of an earlier request.
fn declare_used(prompt: &mut Prompt, history: &History) {
    if !prompt.tools.is_empty() || history.names.is_empty() {
        return;
    }
    let recorded: HashMap<String, &declare::ToolDefinition> = history
        .listings
        .iter()
        .flat_map(|(server, tools)| {
            tools
                .iter()
                .map(|tool| (tool_name(server, &tool.name), tool))
        })
        .collect();
    prompt.tools = history
        .names
        .iter()
        .map(|name| match recorded.get(name) {
            Some(tool) => function(name.clone(), tool, None),
            None => Tool::Function {
                name: name.clone(),
                description: None,
                parameters: json!({"type": "object", "properties": {}}),
                strict: Some(false),
                provider_metadata: ProviderMetadata::new(),
            },
        })
        .collect();
    prompt.tool_choice = Some(ToolChoice::None);
}

/// The function that stands for an MCP tool. Its schema comes from the
/// server, which need not follow the rules of strict functions.
fn function(name: String, tool: &declare::ToolDefinition, server: Option<&str>) -> Tool {
    let description = match (server, &tool.description) {
        (Some(server), Some(tool)) => Some(format!("{server}\n\n{tool}")),
        (server, tool) => server.map(str::to_owned).or_else(|| tool.clone()),
    };
    Tool::Function {
        name,
        description,
        parameters: tool.input_schema.clone(),
        strict: Some(false),
        provider_metadata: ProviderMetadata::new(),
    }
}
