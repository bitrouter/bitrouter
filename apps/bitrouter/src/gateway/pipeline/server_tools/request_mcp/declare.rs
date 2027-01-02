//! The MCP servers a request declares, in either API's form.

use std::collections::{HashMap, HashSet};

use bitrouter_ai::types::{ApiProtocol, Prompt, ProviderMetadata, Tool, provider_namespace};
use http::{HeaderMap, HeaderName, HeaderValue, header::AUTHORIZATION};
use serde_json::{Map, Value, json};

use super::names::server_marker;
use super::{Wire, refuse};
use crate::gateway::error::Result;
use crate::gateway::mcp::request::{CONFIGURED_SCHEME, Endpoint};

const MAX_SERVERS: usize = 32;

pub(super) struct Server {
    pub(super) label: String,
    pub(super) endpoint: Endpoint,
    pub(super) description: Option<String>,
    pub(super) policy: Policy,
    /// The tools to offer without asking the server.
    pub(super) tools: Option<Vec<ToolDefinition>>,
    /// Belongs to the last tool of the server.
    pub(super) cache_control: Option<Value>,
}

/// A tool as its server described it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ToolDefinition {
    pub(super) name: String,
    pub(super) description: Option<String>,
    pub(super) input_schema: Value,
    pub(super) read_only: bool,
}

impl ToolDefinition {
    /// Read a tool from a recorded or pinned list.
    pub(super) fn recorded(tool: &Value) -> Option<Self> {
        Some(Self {
            name: text(tool, "name")?.to_owned(),
            description: text(tool, "description").map(str::to_owned),
            input_schema: tool.get("input_schema")?.clone(),
            read_only: tool["annotations"]["read_only"] == true,
        })
    }

    pub(super) fn listed(tool: rmcp::model::Tool) -> Self {
        Self {
            name: tool.name.into_owned(),
            description: tool.description.map(|text| text.into_owned()),
            input_schema: Value::Object(Map::clone(&tool.input_schema)),
            read_only: tool
                .annotations
                .and_then(|annotations| annotations.read_only_hint)
                .unwrap_or(false),
        }
    }

    pub(super) fn record(&self, wire: Wire) -> Value {
        let mut tool = json!({"name": self.name, "input_schema": self.input_schema});
        if let Some(description) = &self.description {
            tool["description"] = description.as_str().into();
        }
        if wire == Wire::Responses {
            tool["annotations"] = json!({"read_only": self.read_only});
        }
        tool
    }
}

/// What the request lets the model do with a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Access {
    Hidden,
    /// Each call needs an approval first.
    Ask,
    Run,
}

pub(super) enum Policy {
    Responses {
        allowed: Filter,
        always: Option<Filter>,
        never: Option<Filter>,
    },
    Messages {
        default: ToolConfig,
        configs: HashMap<String, ToolConfig>,
    },
}

impl Policy {
    pub(super) fn access(&self, tool: &ToolDefinition) -> Access {
        match self {
            Self::Responses {
                allowed,
                always,
                never,
            } => {
                let matches = |filter: &Option<Filter>| {
                    filter.as_ref().is_some_and(|filter| filter.matches(tool))
                };
                if !allowed.matches(tool) {
                    Access::Hidden
                } else if matches(never) && !matches(always) {
                    Access::Run
                } else {
                    Access::Ask
                }
            }
            Self::Messages { default, configs } => {
                let config = configs.get(&tool.name);
                let enabled = config
                    .and_then(|config| config.enabled)
                    .or(default.enabled)
                    .unwrap_or(true);
                let ask = config
                    .and_then(|config| config.ask)
                    .or(default.ask)
                    .unwrap_or(false);
                match (enabled, ask) {
                    (false, _) => Access::Hidden,
                    (true, true) => Access::Ask,
                    (true, false) => Access::Run,
                }
            }
        }
    }
}

/// Matches a tool that satisfies every given condition.
#[derive(Default)]
pub(super) struct Filter {
    names: Option<HashSet<String>>,
    read_only: Option<bool>,
}

impl Filter {
    fn matches(&self, tool: &ToolDefinition) -> bool {
        self.names
            .as_ref()
            .is_none_or(|names| names.contains(&tool.name))
            && self
                .read_only
                .is_none_or(|read_only| read_only == tool.read_only)
    }

    fn parse(value: &Value) -> Option<Self> {
        let fields = value.as_object()?;
        let mut filter = Self::default();
        for (field, value) in fields.iter().filter(|(_, value)| !value.is_null()) {
            match field.as_str() {
                "tool_names" => filter.names = Some(names(value)?),
                "read_only" => filter.read_only = Some(value.as_bool()?),
                _ => return None,
            }
        }
        Some(filter)
    }

    /// An approval filter without conditions names no tool.
    fn parse_approval(value: Option<&Value>) -> Option<Option<Self>> {
        let Some(value) = value.filter(|value| !value.is_null()) else {
            return Some(None);
        };
        let filter = Self::parse(value)?;
        Some((filter.names.is_some() || filter.read_only.is_some()).then_some(filter))
    }
}

#[derive(Default)]
pub(super) struct ToolConfig {
    enabled: Option<bool>,
    ask: Option<bool>,
}

impl ToolConfig {
    fn parse(value: &Value, server: &str) -> Result<Self> {
        let invalid = || {
            refuse(format!(
                "the tool configuration of MCP server '{server}' is not valid"
            ))
        };
        let mut config = Self::default();
        for (field, value) in value.as_object().ok_or_else(invalid)? {
            match field.as_str() {
                _ if value.is_null() => {}
                "enabled" => config.enabled = Some(value.as_bool().ok_or_else(invalid)?),
                "defer_loading" if value == false => {}
                "defer_loading" => return Err(deferred(server)),
                "permission_policy" => {
                    config.ask = Some(match value["type"].as_str() {
                        Some("always_ask") => true,
                        Some("always_allow") => false,
                        _ => return Err(invalid()),
                    });
                }
                _ => {
                    return Err(refuse(format!(
                        "'{field}' is not supported in the tool configuration of MCP server '{server}'"
                    )));
                }
            }
        }
        Ok(config)
    }
}

fn deferred(server: &str) -> crate::gateway::error::BitrouterError {
    refuse(format!(
        "'defer_loading' is not supported for MCP server '{server}'"
    ))
}

fn text<'a>(value: &'a Value, field: &str) -> Option<&'a str> {
    value[field].as_str().filter(|text| !text.is_empty())
}

fn names(value: &Value) -> Option<HashSet<String>> {
    value
        .as_array()?
        .iter()
        .map(|name| name.as_str().map(str::to_owned))
        .collect()
}

/// Take the declared servers out of the prompt. A marker tool without any
/// server detail keeps the place of each, and keeps routing to models that can
/// use tools.
pub(super) fn take(prompt: &mut Prompt, wire: Wire) -> Result<Vec<Server>> {
    let mut urls = match wire {
        Wire::Responses => Vec::new(),
        Wire::Messages { .. } => take_urls(prompt)?,
    };
    let mut servers: Vec<Server> = Vec::new();
    for tool in &mut prompt.tools {
        let Tool::ProviderDefined {
            id,
            args,
            provider_metadata,
            ..
        } = tool
        else {
            continue;
        };
        let server = match (id.as_str(), wire) {
            ("openai.mcp", Wire::Responses) => responses_server(args)?,
            ("anthropic.mcp_toolset", Wire::Messages { .. }) => {
                messages_server(args, provider_metadata, &mut urls)?
            }
            _ => continue,
        };
        if servers.iter().any(|other| other.label == server.label) {
            return Err(refuse(format!(
                "MCP server '{}' is declared more than once",
                server.label
            )));
        }
        *tool = Tool::Function {
            name: server_marker(&server.label),
            description: None,
            parameters: json!({"type": "object", "properties": {}}),
            strict: None,
            provider_metadata: ProviderMetadata::new(),
        };
        servers.push(server);
    }
    if let Some((name, _)) = urls.first() {
        return Err(refuse(format!(
            "MCP server '{name}' has no mcp_toolset in tools"
        )));
    }
    if servers.len() > MAX_SERVERS {
        return Err(refuse(format!(
            "a request can declare at most {MAX_SERVERS} MCP servers"
        )));
    }
    Ok(servers)
}

fn responses_server(args: &Value) -> Result<Server> {
    let label = text(args, "server_label")
        .ok_or_else(|| refuse("an MCP tool needs a server_label"))?
        .to_owned();
    let invalid = |field: &str| refuse(format!("'{field}' of MCP server '{label}' is not valid"));
    let mut url = None;
    let mut authorization = None;
    let mut headers = HeaderMap::new();
    let mut description = None;
    let mut allowed = Filter::default();
    let (mut always, mut never) = (None, None);
    for (field, value) in args.as_object().into_iter().flatten() {
        match field.as_str() {
            "server_label" => {}
            _ if value.is_null() => {}
            "server_url" => url = value.as_str(),
            "authorization" => {
                authorization = Some(value.as_str().ok_or_else(|| invalid(field))?);
            }
            "headers" => {
                for (name, value) in value.as_object().ok_or_else(|| invalid(field))? {
                    let (Ok(name), Some(Ok(mut value))) = (
                        HeaderName::try_from(name),
                        value.as_str().map(HeaderValue::from_str),
                    ) else {
                        return Err(invalid(field));
                    };
                    value.set_sensitive(true);
                    headers.insert(name, value);
                }
            }
            "server_description" => description = value.as_str().map(str::to_owned),
            "allowed_tools" => {
                allowed = match value {
                    Value::Array(_) => names(value).map(|names| Filter {
                        names: Some(names),
                        read_only: None,
                    }),
                    value => Filter::parse(value),
                }
                .ok_or_else(|| invalid(field))?;
            }
            "require_approval" => match value {
                Value::String(rule) if rule == "always" => {}
                Value::String(rule) if rule == "never" => never = Some(Filter::default()),
                Value::Object(rules)
                    if rules
                        .keys()
                        .all(|rule| matches!(rule.as_str(), "always" | "never")) =>
                {
                    always = Filter::parse_approval(rules.get("always"))
                        .ok_or_else(|| invalid(field))?;
                    never =
                        Filter::parse_approval(rules.get("never")).ok_or_else(|| invalid(field))?;
                }
                _ => return Err(invalid(field)),
            },
            "defer_loading" if value == false => {}
            "defer_loading" => return Err(deferred(&label)),
            "connector_id" | "tunnel_id" => {
                return Err(refuse(format!(
                    "'{field}' is not supported for MCP server '{label}'; use server_url"
                )));
            }
            _ => {
                return Err(refuse(format!(
                    "'{field}' is not supported for MCP server '{label}'"
                )));
            }
        }
    }
    let url = url.ok_or_else(|| invalid("server_url"))?;
    if let Some(token) = authorization {
        if headers.contains_key(AUTHORIZATION) {
            return Err(refuse(format!(
                "MCP server '{label}' has both 'authorization' and an Authorization header"
            )));
        }
        headers.insert(
            AUTHORIZATION,
            bearer(token).ok_or_else(|| invalid("authorization"))?,
        );
    }
    Ok(Server {
        endpoint: endpoint(url, headers, &label)?,
        label,
        description,
        policy: Policy::Responses {
            allowed,
            always,
            never,
        },
        tools: None,
        cache_control: None,
    })
}

/// The entries of `mcp_servers`, which name where each server is.
fn take_urls(prompt: &mut Prompt) -> Result<Vec<(String, Endpoint)>> {
    if prompt.params.extra_protocol != Some(ApiProtocol::Messages) {
        return Ok(Vec::new());
    }
    let servers = match prompt.params.extra.remove("mcp_servers") {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(servers)) => servers,
        Some(_) => return Err(refuse("'mcp_servers' must be an array")),
    };
    let mut urls: Vec<(String, Endpoint)> = Vec::with_capacity(servers.len());
    for server in servers {
        let name = text(&server, "name")
            .ok_or_else(|| refuse("an entry of 'mcp_servers' needs a name"))?
            .to_owned();
        let invalid =
            |field: &str| refuse(format!("'{field}' of MCP server '{name}' is not valid"));
        let mut headers = HeaderMap::new();
        for (field, value) in server.as_object().into_iter().flatten() {
            match field.as_str() {
                "name" | "url" => {}
                "type" if value == "url" => {}
                _ if value.is_null() && field != "type" => {}
                "authorization_token" => {
                    let token = value.as_str().and_then(bearer);
                    headers.insert(AUTHORIZATION, token.ok_or_else(|| invalid(field))?);
                }
                "tool_configuration" => {
                    return Err(refuse(format!(
                        "'tool_configuration' of MCP server '{name}' is deprecated; use an mcp_toolset in tools"
                    )));
                }
                _ => return Err(invalid(field)),
            }
        }
        if urls.iter().any(|(other, _)| *other == name) {
            return Err(refuse(format!(
                "MCP server '{name}' is declared more than once"
            )));
        }
        let url = server["url"].as_str().ok_or_else(|| invalid("url"))?;
        let endpoint = endpoint(url, headers, &name)?;
        urls.push((name, endpoint));
    }
    Ok(urls)
}

fn messages_server(
    args: &Value,
    metadata: &ProviderMetadata,
    urls: &mut Vec<(String, Endpoint)>,
) -> Result<Server> {
    let label = text(args, "mcp_server_name")
        .ok_or_else(|| refuse("an mcp_toolset needs an mcp_server_name"))?
        .to_owned();
    let mut default = ToolConfig::default();
    let mut configs = HashMap::new();
    let mut tools = None;
    for (field, value) in args.as_object().into_iter().flatten() {
        let invalid = || refuse(format!("'{field}' of MCP server '{label}' is not valid"));
        match field.as_str() {
            "mcp_server_name" => {}
            _ if value.is_null() => {}
            "default_config" => default = ToolConfig::parse(value, &label)?,
            "configs" => {
                for (tool, config) in value.as_object().ok_or_else(invalid)? {
                    configs.insert(tool.clone(), ToolConfig::parse(config, &label)?);
                }
            }
            "tools" => {
                let pinned = value.as_array().ok_or_else(invalid)?;
                let pinned: Option<Vec<_>> = pinned.iter().map(ToolDefinition::recorded).collect();
                tools = Some(pinned.ok_or_else(invalid)?);
            }
            _ => {
                return Err(refuse(format!(
                    "'{field}' is not supported in the mcp_toolset of MCP server '{label}'"
                )));
            }
        }
    }
    let position = urls
        .iter()
        .position(|(name, _)| *name == label)
        .ok_or_else(|| {
            refuse(format!(
                "the mcp_toolset for '{label}' needs exactly one entry in 'mcp_servers'"
            ))
        })?;
    let (_, endpoint) = urls.remove(position);
    Ok(Server {
        label,
        endpoint,
        description: None,
        policy: Policy::Messages { default, configs },
        tools,
        cache_control: provider_namespace(metadata, "anthropic")
            .and_then(|fields| fields.get("cacheControl"))
            .cloned(),
    })
}

fn bearer(token: &str) -> Option<HeaderValue> {
    let mut value = HeaderValue::from_str(&format!("Bearer {token}")).ok()?;
    value.set_sensitive(true);
    Some(value)
}

fn endpoint(url: &str, headers: HeaderMap, label: &str) -> Result<Endpoint> {
    if let Some(name) = url.strip_prefix(CONFIGURED_SCHEME) {
        if !headers.is_empty() {
            return Err(refuse(format!(
                "MCP server '{label}' is configured here and takes no credentials"
            )));
        }
        return Ok(Endpoint::Configured(name.to_owned()));
    }
    let url = url::Url::parse(url)
        .ok()
        .filter(|url| {
            matches!(url.scheme(), "https" | "http")
                && url.username().is_empty()
                && url.password().is_none()
        })
        .ok_or_else(|| refuse(format!("the URL of MCP server '{label}' is not valid")))?;
    Ok(Endpoint::Remote { url, headers })
}
