//! Semantic checks for chronological, client-executed tool discovery.

use std::collections::{HashMap, HashSet};

use crate::types::{
    Content, Prompt, Role, Tool, ToolResultContentPart, ToolResultOutput, provider_namespace,
};

use crate::conversion::error::{ModelError, Result};

pub fn messages_loading(prompt: &Prompt) -> bool {
    prompt.tools.iter().any(deferred) || messages_loading_history(prompt)
}

/// Explicit loading records need semantic validation on every source dialect.
/// Legacy declarations alone retain the strict Messages codec's passthrough.
pub fn messages_loading_history(prompt: &Prompt) -> bool {
    prompt.messages.iter().flat_map(|message| &message.content).any(|content| {
            matches!(content, Content::ToolAddition { .. })
                || matches!(content, Content::ToolResult { output: ToolResultOutput::Content { value }, .. }
                    if value.iter().any(|part| matches!(part, ToolResultContentPart::ToolReference { .. })))
        })
}

pub fn responses_loading(prompt: &Prompt) -> bool {
    prompt.tools.iter().any(|tool| {
        matches!(tool, Tool::ProviderDefined { id, args, .. }
            if id == "openai.tool_search" && args["execution"] == "client")
    }) || prompt
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .any(|content| {
            !server_search(content)
                && matches!(
                    kind(content),
                    Some("tool_search_call" | "tool_search_output")
                )
        })
}

fn server_search(content: &Content) -> bool {
    match content {
        Content::ToolCall {
            provider_metadata, ..
        }
        | Content::ToolResult {
            provider_metadata, ..
        } => super::responses::server_search_metadata(provider_metadata),
        _ => false,
    }
}

pub fn deferred(tool: &Tool) -> bool {
    matches!(tool, Tool::Function { provider_metadata, .. }
        if provider_namespace(provider_metadata, "anthropic")
            .and_then(|fields| fields.get("toolExtra"))
            .and_then(|fields| fields.get("defer_loading"))
            .and_then(serde_json::Value::as_bool) == Some(true))
}

pub fn kind(content: &Content) -> Option<&str> {
    let metadata = match content {
        Content::ToolCall {
            provider_metadata, ..
        }
        | Content::ToolResult {
            provider_metadata, ..
        } => provider_metadata,
        _ => return None,
    };
    provider_namespace(metadata, "openai")?
        .get("type")?
        .as_str()
}

fn invalid() -> ModelError {
    ModelError::invalid_request("invalid chronological client tool loading history")
}

/// Loading records are semantic content, not opaque native replay snapshots.
/// Validate against hook-visible names, declarations, calls and result bodies.
pub fn validate(prompt: &Prompt) -> Result<()> {
    if messages_loading_history(prompt) {
        validate_messages(prompt)?;
    }
    if responses_loading(prompt) {
        validate_responses(prompt)?;
    }
    Ok(())
}

pub(crate) fn validate_messages(prompt: &Prompt) -> Result<()> {
    let mut declared = HashMap::new();
    let mut loaded = HashSet::new();
    for tool in &prompt.tools {
        match tool {
            Tool::Function { name, .. } => {
                if declared.insert(name.as_str(), deferred(tool)).is_some() {
                    return Err(invalid());
                }
                if !deferred(tool) {
                    loaded.insert(name.as_str());
                }
            }
            Tool::ProviderDefined { id, .. }
                if id.contains("deepseek_web_search") || id.contains("deepseek_read_url") =>
            {
                return Err(invalid());
            }
            _ => {}
        }
    }
    if loaded.is_empty() {
        return Err(invalid());
    }
    let mut pending = HashSet::new();
    let mut seen = HashSet::new();
    for message in &prompt.messages {
        if !pending.is_empty() && message.role != Role::Tool {
            return Err(invalid());
        }
        for content in &message.content {
            match content {
                Content::ToolAddition { tool_name } => {
                    if message.role != Role::System || !declared.contains_key(tool_name.as_str()) {
                        return Err(invalid());
                    }
                    loaded.insert(tool_name);
                }
                Content::ToolCall {
                    id,
                    name,
                    provider_executed: false,
                    ..
                } => {
                    if message.role != Role::Assistant
                        || !loaded.contains(name.as_str())
                        || !seen.insert(id.as_str())
                    {
                        return Err(invalid());
                    }
                    pending.insert(id.as_str());
                }
                Content::ToolResult {
                    call_id, output, ..
                } => {
                    if message.role != Role::Tool || !pending.remove(call_id.as_str()) {
                        return Err(invalid());
                    }
                    if let ToolResultOutput::Content { value } = output {
                        for part in value {
                            if let ToolResultContentPart::ToolReference { tool_name } = part {
                                if !declared.contains_key(tool_name.as_str()) {
                                    return Err(invalid());
                                }
                                loaded.insert(tool_name);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    if pending.is_empty() {
        Ok(())
    } else {
        Err(invalid())
    }
}

fn validate_responses(prompt: &Prompt) -> Result<()> {
    let mut loaded = HashSet::new();
    let mut search_declared = false;
    for tool in &prompt.tools {
        match tool {
            Tool::Function { name, .. } => {
                loaded.insert(name.as_str());
            }
            Tool::ProviderDefined { id, name, .. } if id == "openai.custom" => {
                loaded.insert(name.as_str());
            }
            Tool::ProviderDefined { id, args, .. }
                if id == "openai.tool_search" && args["execution"] == "client" =>
            {
                if search_declared {
                    return Err(invalid());
                }
                search_declared = true;
            }
            Tool::ProviderDefined { id, .. }
                if id.contains("deepseek_web_search") || id.contains("deepseek_read_url") =>
            {
                return Err(invalid());
            }
            _ => {}
        }
    }
    let mut pending = HashMap::new();
    let mut seen = HashSet::new();
    for message in &prompt.messages {
        for content in &message.content {
            if server_search(content) {
                continue;
            }
            match content {
                Content::ToolCall {
                    id,
                    name,
                    provider_executed: false,
                    arguments,
                    ..
                } => {
                    let search = kind(content) == Some("tool_search_call");
                    if message.role != Role::Assistant
                        || !seen.insert(id.as_str())
                        || (search
                            && (!search_declared
                                || !serde_json::from_str::<serde_json::Value>(arguments)
                                    .is_ok_and(|value| value.is_object())))
                        || (!search && !loaded.contains(name.as_str()))
                    {
                        return Err(invalid());
                    }
                    pending.insert(id.as_str(), search);
                }
                Content::ToolResult {
                    call_id, output, ..
                } => {
                    let Some(search) = pending.remove(call_id.as_str()) else {
                        return Err(invalid());
                    };
                    if search != (kind(content) == Some("tool_search_output")) {
                        return Err(invalid());
                    }
                    if search {
                        let ToolResultOutput::Json { value } = output else {
                            return Err(invalid());
                        };
                        let Some(tools) = value.as_array() else {
                            return Err(invalid());
                        };
                        for tool in tools {
                            let Some(name) = tool["name"].as_str().filter(|name| !name.is_empty())
                            else {
                                return Err(invalid());
                            };
                            super::responses::discovered_function(tool).map_err(|_| invalid())?;
                            loaded.insert(name);
                        }
                    }
                }
                Content::Reasoning { .. } => {}
                _ if !pending.is_empty() => return Err(invalid()),
                _ => {}
            }
        }
    }
    if pending.is_empty() {
        Ok(())
    } else {
        Err(invalid())
    }
}
