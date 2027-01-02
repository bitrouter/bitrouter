//! OpenAI Responses MCP items.
//!
//! `mcp_list_tools` is a [`Content::McpToolListing`]. `mcp_call` carries its
//! result inline, so it becomes a `dynamic`, provider-executed
//! [`Content::ToolCall`] followed by a `dynamic` [`Content::ToolResult`], and
//! the pair renders back as one item. `mcp_approval_request` and
//! `mcp_approval_response` are [`Content::ToolApprovalRequest`] and
//! [`Content::ToolApprovalResponse`].
//!
//! The item kind and every native field without a canonical slot ride in
//! `provider_metadata["openai"]` (`type` and `item`), so the same wire gets the
//! item back exactly. Canonical names, arguments and results stay authoritative.
//! A call BitRouter ran itself has no recorded kind and is rendered as a new
//! `mcp_call`.
//! <https://developers.openai.com/api/docs/guides/tools-connectors-mcp>

use super::native_items::NATIVE_ITEM;
use crate::conversion::error::{ModelError, Result};
use crate::conversion::protocol::values::render_tool_result_output;
use crate::conversion::protocol::{PROVIDER_ID_OPENAI, messages::mcp_blocks};
use crate::types::{
    Content, ProviderMetadata, StreamPart, ToolResultContentPart, ToolResultOutput,
    provider_namespace, set_provider_metadata,
};
use serde_json::{Map, Value, json};

const LISTING: &str = "mcp_list_tools";
const CALL: &str = "mcp_call";
const APPROVAL_REQUEST: &str = "mcp_approval_request";
const APPROVAL_RESPONSE: &str = "mcp_approval_response";

/// The tool-name prefix the AI SDK gives a remote MCP tool surfaced from an
/// `mcp_call` item (`mcp.<name>`).
/// <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/openai-responses-language-model.ts>
const TOOL_PREFIX: &str = "mcp.";
/// The discriminator the AI SDK stamps on an `mcp_call`'s lowered result body
/// (`{type:'call', serverLabel, name, arguments, output?, error?}`).
/// <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/tool/mcp.ts>
const CALL_TAG: &str = "call";
/// `provider_metadata["openai"]` key holding the MCP `server_label`.
const SERVER_LABEL: &str = "serverLabel";
/// `provider_metadata["openai"]` key holding an approval request's own item
/// `id` when it differs from the id an answer refers to.
const ITEM_ID: &str = "itemId";

/// Whether `kind` is an MCP item this module owns.
pub(super) fn is_item(kind: &str) -> bool {
    is_output_item(kind) || kind == APPROVAL_RESPONSE
}

/// Whether `kind` is an MCP item a provider can emit.
pub(super) fn is_output_item(kind: &str) -> bool {
    matches!(kind, LISTING | CALL | APPROVAL_REQUEST)
}

fn nonempty<'a>(item: &'a Value, key: &str) -> Option<&'a str> {
    item.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn null_or_string(item: &Value, key: &str) -> bool {
    item.get(key)
        .is_none_or(|value| value.is_null() || value.is_string())
}

fn set(metadata: &mut ProviderMetadata, key: &str, value: Value) {
    set_provider_metadata(metadata, PROVIDER_ID_OPENAI, key, value);
}

/// Metadata holding the item's fields outside `known`.
fn residual_metadata(item: &Value, known: &[&str]) -> ProviderMetadata {
    let residual: Map<String, Value> = item
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, _)| !known.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let mut metadata = ProviderMetadata::new();
    if !residual.is_empty() {
        set(&mut metadata, NATIVE_ITEM, Value::Object(residual));
    }
    metadata
}

/// [`residual_metadata`] that also names the native `kind`.
fn metadata(kind: &str, item: &Value, known: &[&str]) -> ProviderMetadata {
    let mut metadata = residual_metadata(item, known);
    set(&mut metadata, "type", kind.into());
    metadata
}

fn field<'a>(metadata: &'a ProviderMetadata, key: &str) -> Option<&'a Value> {
    provider_namespace(metadata, PROVIDER_ID_OPENAI).and_then(|fields| fields.get(key))
}

fn is_kind(metadata: &ProviderMetadata, kind: &str) -> bool {
    field(metadata, "type").and_then(Value::as_str) == Some(kind)
}

/// Whether a tool listing was recorded from an `mcp_list_tools` item.
pub(crate) fn is_listing(metadata: &ProviderMetadata) -> bool {
    is_kind(metadata, LISTING)
}

/// Whether an approval request names the server, tool and arguments that an
/// `mcp_approval_request` needs.
pub(crate) fn is_approval_request(metadata: &ProviderMetadata) -> bool {
    [SERVER_LABEL, "name", "arguments"]
        .iter()
        .all(|key| field(metadata, key).is_some_and(Value::is_string))
}

/// The arguments of the tool call an approval request is about.
pub fn approval_arguments(metadata: &ProviderMetadata) -> Option<&str> {
    field(metadata, "arguments").and_then(Value::as_str)
}

/// Whether `content` was recorded from a Responses MCP output item.
pub(super) fn is_recorded(content: &Content) -> bool {
    match content {
        Content::McpToolListing {
            provider_metadata, ..
        } => is_listing(provider_metadata),
        Content::ToolApprovalRequest {
            provider_metadata, ..
        } => is_approval_request(provider_metadata),
        Content::ToolCall {
            provider_metadata, ..
        }
        | Content::ToolResult {
            provider_metadata, ..
        } => is_kind(provider_metadata, CALL),
        _ => false,
    }
}

fn residual(metadata: &ProviderMetadata) -> Map<String, Value> {
    field(metadata, NATIVE_ITEM)
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// Lift an MCP item into canonical content. `None` means the item lacks an
/// identity or a field its kind requires.
pub fn parse(item: &Value) -> Option<Vec<Content>> {
    match item["type"].as_str()? {
        LISTING => parse_listing(item).map(|content| vec![content]),
        CALL => parse_call(item),
        APPROVAL_REQUEST => parse_approval_request(item).map(|content| vec![content]),
        APPROVAL_RESPONSE => parse_approval_response(item),
        _ => None,
    }
}

fn parse_listing(item: &Value) -> Option<Content> {
    nonempty(item, "id")?;
    let tools = item["tools"].as_array()?;
    if !tools
        .iter()
        .all(|tool| nonempty(tool, "name").is_some() && tool.get("input_schema").is_some())
        || !null_or_string(item, "error")
    {
        return None;
    }
    Some(Content::McpToolListing {
        server_name: nonempty(item, "server_label")?.to_owned(),
        tools: tools.clone(),
        provider_metadata: metadata(LISTING, item, &["type", "server_label", "tools"]),
    })
}

fn parse_call(item: &Value) -> Option<Vec<Content>> {
    let id = nonempty(item, "id")?;
    let name = nonempty(item, "name")?;
    let label = nonempty(item, "server_label")?;
    let arguments = item["arguments"].as_str()?;
    if !null_or_string(item, "output") {
        return None;
    }
    let mut known = vec!["type", "id", "name", "server_label", "arguments"];
    let mut body = json!({
        "type": CALL_TAG,
        SERVER_LABEL: label,
        "name": name,
        "arguments": arguments,
    });
    // A null outcome field stays with the native fields and is restored as null.
    for key in ["output", "error"] {
        if let Some(value) = item.get(key).filter(|value| !value.is_null()) {
            body[key] = value.clone();
            known.push(key);
        }
    }
    let mut call_metadata = metadata(CALL, item, &known);
    set(&mut call_metadata, SERVER_LABEL, label.into());
    let tool_name = format!("{TOOL_PREFIX}{name}");
    Some(vec![
        Content::ToolCall {
            id: id.to_owned(),
            name: tool_name.clone(),
            arguments: arguments.to_owned(),
            provider_executed: true,
            dynamic: true,
            provider_metadata: call_metadata,
        },
        Content::ToolResult {
            call_id: id.to_owned(),
            tool_name: Some(tool_name),
            output: ToolResultOutput::Json { value: body },
            dynamic: true,
            provider_metadata: metadata(CALL, &Value::Null, &[]),
        },
    ])
}

/// An answer refers to `approval_request_id` when the item has one, and to its
/// `id` otherwise, as in the AI SDK. The item names no separate tool call, so
/// the canonical `tool_call_id` is derived from the approval id.
fn parse_approval_request(item: &Value) -> Option<Content> {
    let item_id = nonempty(item, "id");
    let approval_id = nonempty(item, "approval_request_id").or(item_id)?;
    let label = nonempty(item, "server_label")?;
    let name = nonempty(item, "name")?;
    let arguments = item["arguments"].as_str()?;
    let mut metadata = residual_metadata(
        item,
        &[
            "type",
            "id",
            "approval_request_id",
            "server_label",
            "name",
            "arguments",
        ],
    );
    set(&mut metadata, SERVER_LABEL, label.into());
    set(&mut metadata, "name", name.into());
    set(&mut metadata, "arguments", arguments.into());
    if let Some(id) = item_id.filter(|id| *id != approval_id) {
        set(&mut metadata, ITEM_ID, id.into());
    }
    Some(Content::ToolApprovalRequest {
        approval_id: approval_id.to_owned(),
        tool_call_id: format!("approval:{approval_id}"),
        provider_metadata: metadata,
    })
}

/// A denial also yields an `ExecutionDenied` result that names its approval, so
/// rendering knows the approval item already conveyed it.
/// <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/convert-to-openai-responses-input.ts>
fn parse_approval_response(item: &Value) -> Option<Vec<Content>> {
    let approval_id = nonempty(item, "approval_request_id")?;
    let approved = item["approve"].as_bool()?;
    if !null_or_string(item, "reason") {
        return None;
    }
    let mut content = vec![Content::ToolApprovalResponse {
        approval_id: approval_id.to_owned(),
        approved,
        reason: item["reason"].as_str().map(str::to_owned),
        provider_metadata: residual_metadata(
            item,
            &["type", "approval_request_id", "approve", "reason"],
        ),
    }];
    if !approved {
        let mut metadata = ProviderMetadata::new();
        set(&mut metadata, "approvalId", approval_id.into());
        content.push(Content::ToolResult {
            call_id: approval_id.to_owned(),
            tool_name: None,
            output: ToolResultOutput::ExecutionDenied { reason: None },
            dynamic: false,
            provider_metadata: metadata,
        });
    }
    Some(content)
}

/// Stream parts for a completed MCP output item.
pub(super) fn stream_parts(item: &Value) -> Option<Vec<StreamPart>> {
    let content = parse(item)?;
    Some(
        content
            .into_iter()
            .filter_map(|content| match content {
                Content::McpToolListing {
                    server_name,
                    tools,
                    provider_metadata,
                } => Some(StreamPart::McpToolListing {
                    server_name,
                    tools,
                    provider_metadata,
                }),
                Content::ToolApprovalRequest {
                    approval_id,
                    tool_call_id,
                    provider_metadata,
                } => Some(StreamPart::ToolApprovalRequest {
                    approval_id,
                    tool_call_id,
                    provider_metadata,
                }),
                Content::ToolCall {
                    id,
                    name,
                    arguments,
                    dynamic,
                    provider_metadata,
                    ..
                } => Some(StreamPart::ServerToolCall {
                    id,
                    name,
                    arguments,
                    server_name: nonempty(item, "server_label").map(str::to_owned),
                    dynamic,
                    provider_metadata,
                }),
                Content::ToolResult {
                    call_id,
                    tool_name,
                    output,
                    dynamic,
                    provider_metadata,
                } => Some(StreamPart::ServerToolResult {
                    call_id,
                    tool_name,
                    output,
                    dynamic,
                    provider_metadata,
                }),
                _ => None,
            })
            .collect(),
    )
}

/// The content a streamed MCP part stands for, the inverse of
/// [`stream_parts`]. `None` means it was not recorded from a Responses item.
pub(super) fn recorded_content(part: &StreamPart) -> Option<Content> {
    let content = match part {
        StreamPart::McpToolListing {
            server_name,
            tools,
            provider_metadata,
        } => Content::McpToolListing {
            server_name: server_name.clone(),
            tools: tools.clone(),
            provider_metadata: provider_metadata.clone(),
        },
        StreamPart::ToolApprovalRequest {
            approval_id,
            tool_call_id,
            provider_metadata,
        } => Content::ToolApprovalRequest {
            approval_id: approval_id.clone(),
            tool_call_id: tool_call_id.clone(),
            provider_metadata: provider_metadata.clone(),
        },
        StreamPart::ServerToolCall {
            id,
            name,
            arguments,
            dynamic,
            provider_metadata,
            ..
        } => Content::ToolCall {
            id: id.clone(),
            name: name.clone(),
            arguments: arguments.clone(),
            provider_executed: true,
            dynamic: *dynamic,
            provider_metadata: provider_metadata.clone(),
        },
        StreamPart::ServerToolResult {
            call_id,
            tool_name,
            output,
            dynamic,
            provider_metadata,
        } => Content::ToolResult {
            call_id: call_id.clone(),
            tool_name: tool_name.clone(),
            output: output.clone(),
            dynamic: *dynamic,
            provider_metadata: provider_metadata.clone(),
        },
        _ => return None,
    };
    is_recorded(&content).then_some(content)
}

/// What canonical MCP content becomes on the Responses wire.
pub(super) enum Rendered {
    Item(Value),
    /// A result that its call's item already carries.
    WithCall,
}

/// Render canonical MCP content. `turn` is the message or result that holds
/// `content`, where a call finds its result. `None` means the content has no
/// MCP item form.
pub(super) fn render(content: &Content, turn: &[Content]) -> Result<Option<Rendered>> {
    Ok(match content {
        Content::McpToolListing {
            server_name,
            tools,
            provider_metadata,
        } => Some(Rendered::Item(render_listing(
            server_name,
            tools,
            provider_metadata,
        )?)),
        Content::ToolApprovalRequest {
            approval_id,
            provider_metadata,
            ..
        } => Some(Rendered::Item(render_approval_request(
            approval_id,
            provider_metadata,
        )?)),
        Content::ToolApprovalResponse {
            approval_id,
            approved,
            reason,
            provider_metadata,
        } => {
            let mut item = residual(provider_metadata);
            item.insert("type".into(), APPROVAL_RESPONSE.into());
            item.insert("approval_request_id".into(), approval_id.as_str().into());
            item.insert("approve".into(), (*approved).into());
            if let Some(reason) = reason {
                item.insert("reason".into(), reason.as_str().into());
            }
            Some(Rendered::Item(Value::Object(item)))
        }
        Content::ToolCall {
            id,
            name,
            arguments,
            provider_executed: true,
            dynamic: true,
            provider_metadata,
        } => {
            let result = turn.iter().find_map(|part| match part {
                Content::ToolResult {
                    call_id,
                    output,
                    dynamic: true,
                    ..
                } if call_id == id => Some(output),
                _ => None,
            });
            let call = Call {
                id: id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
                server: server(provider_metadata).map(str::to_owned),
                metadata: provider_metadata.clone(),
            };
            // Without a result or a server there is no valid `mcp_call`.
            (result.is_some() || call.server.is_some())
                .then(|| Rendered::Item(call.item(id, result)))
        }
        Content::ToolResult {
            call_id,
            dynamic: true,
            ..
        } => {
            if !turn.iter().any(
                |part| matches!(part, Content::ToolCall { id, dynamic: true, .. } if id == call_id),
            ) {
                return Err(ModelError::invalid_request("MCP result has no call"));
            }
            Some(Rendered::WithCall)
        }
        _ => None,
    })
}

/// The item of canonical MCP content, the inverse of [`parse`]. `turn` is the
/// message that holds `content`. `None` means the content is not an MCP item,
/// or a result that the item of its call carries.
pub fn item(content: &Content, turn: &[Content]) -> Option<Value> {
    match render(content, turn) {
        Ok(Some(Rendered::Item(item))) => Some(item),
        _ => None,
    }
}

pub(super) fn render_listing(
    server_name: &str,
    tools: &[Value],
    metadata: &ProviderMetadata,
) -> Result<Value> {
    if !is_listing(metadata) {
        return Err(ModelError::invalid_request(
            "MCP tool listing did not come from Responses",
        ));
    }
    let mut item = residual(metadata);
    item.insert("type".into(), LISTING.into());
    item.insert("server_label".into(), server_name.into());
    item.insert("tools".into(), tools.into());
    Ok(Value::Object(item))
}

pub(super) fn render_approval_request(
    approval_id: &str,
    metadata: &ProviderMetadata,
) -> Result<Value> {
    if !is_approval_request(metadata) {
        return Err(ModelError::invalid_request(
            "MCP approval request did not come from Responses",
        ));
    }
    let mut item = residual(metadata);
    item.insert("type".into(), APPROVAL_REQUEST.into());
    match field(metadata, ITEM_ID) {
        Some(id) => {
            item.insert("id".into(), id.clone());
            item.insert("approval_request_id".into(), approval_id.into());
        }
        None => {
            item.insert("id".into(), approval_id.into());
        }
    }
    for (key, wire) in [
        (SERVER_LABEL, "server_label"),
        ("name", "name"),
        ("arguments", "arguments"),
    ] {
        if let Some(value) = field(metadata, key) {
            item.insert(wire.into(), value.clone());
        }
    }
    Ok(Value::Object(item))
}

/// The MCP server recorded on a call, whichever wire it came from.
fn server(metadata: &ProviderMetadata) -> Option<&str> {
    field(metadata, SERVER_LABEL)
        .and_then(Value::as_str)
        .or_else(|| mcp_blocks::server_name(metadata))
}

/// The text of a result BitRouter or another wire produced. MCP text content
/// joins by line; any other value keeps its JSON form.
fn output_text(output: &ToolResultOutput) -> String {
    let texts: Option<Vec<&str>> = match output {
        ToolResultOutput::Content { value } => Some(
            value
                .iter()
                .filter_map(|part| match part {
                    ToolResultContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect(),
        ),
        ToolResultOutput::Json { value } | ToolResultOutput::ErrorJson { value } => match value {
            Value::Null => Some(Vec::new()),
            Value::String(text) => Some(vec![text]),
            Value::Array(blocks) => blocks
                .iter()
                .map(|block| (block["type"] == "text").then(|| block["text"].as_str())?)
                .collect(),
            _ => None,
        },
        _ => None,
    };
    texts.map_or_else(
        || render_tool_result_output(output),
        |texts| texts.join("\n"),
    )
}

/// One MCP call, whether it is complete content or streamed ahead of its
/// result.
pub(super) struct Call {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) arguments: String,
    pub(super) server: Option<String>,
    pub(super) metadata: ProviderMetadata,
}

impl Call {
    /// Whether the call was recorded from an `mcp_call` item.
    fn is_native(&self) -> bool {
        is_kind(&self.metadata, CALL)
    }

    /// The item for a streamed call. A call from another source gets an item id
    /// of its own.
    pub(super) fn stream_item(&self, result: Option<&ToolResultOutput>) -> Value {
        if self.is_native() {
            self.item(&self.id, result)
        } else {
            self.item(&format!("mcp_{}", uuid::Uuid::new_v4()), result)
        }
    }

    /// The `mcp_call` item. Without a result the call is `incomplete`.
    fn item(&self, id: &str, result: Option<&ToolResultOutput>) -> Value {
        let native = self.is_native();
        let mut item = residual(&self.metadata);
        let name = match self.name.strip_prefix(TOOL_PREFIX) {
            Some(name) if native => name,
            _ => &self.name,
        };
        item.insert("type".into(), CALL.into());
        item.insert("id".into(), id.into());
        item.insert("name".into(), name.into());
        item.insert("arguments".into(), self.arguments.as_str().into());
        if let Some(server) = &self.server {
            item.insert("server_label".into(), server.as_str().into());
        }
        match result {
            Some(ToolResultOutput::Json { value }) if native && value["type"] == CALL_TAG => {
                for key in ["output", "error"] {
                    if let Some(value) = value.get(key) {
                        item.insert(key.into(), value.clone());
                    }
                }
            }
            Some(output) => {
                let text = output_text(output);
                let failed =
                    output.is_error() || matches!(output, ToolResultOutput::ExecutionDenied { .. });
                let (key, other, value, status) = if failed {
                    let error = json!({
                        "type": "mcp_tool_execution_error",
                        "content": [{"type": "text", "text": text}],
                    });
                    ("error", "output", error, "failed")
                } else {
                    ("output", "error", text.into(), "completed")
                };
                item.insert(key.into(), value);
                item.insert(other.into(), Value::Null);
                item.insert("status".into(), status.into());
            }
            None => {
                item.insert("output".into(), Value::Null);
                item.insert("status".into(), "incomplete".into());
            }
        }
        Value::Object(item)
    }
}

/// The events that stream a complete MCP output item, in order and without
/// their `output_index`. `None` means the item is not an MCP item.
/// <https://developers.openai.com/api/reference/resources/responses/streaming-events>
pub(super) fn stream_events(item: &Value) -> Option<Vec<(&'static str, Value)>> {
    let step = || json!({"item_id": item["id"]});
    let failed = item["status"] == "failed" || item.get("error").is_some_and(|e| !e.is_null());
    let mut opening = item.clone();
    let mut events = Vec::new();
    match item["type"].as_str()? {
        APPROVAL_REQUEST => {}
        LISTING => {
            opening["tools"] = json!([]);
            events.push(("response.mcp_list_tools.in_progress", step()));
            events.push(if failed {
                ("response.mcp_list_tools.failed", step())
            } else {
                ("response.mcp_list_tools.completed", step())
            });
        }
        CALL => {
            opening["arguments"] = "".into();
            opening["output"] = Value::Null;
            opening["error"] = Value::Null;
            opening["status"] = "in_progress".into();
            events.push(("response.mcp_call.in_progress", step()));
            if item["arguments"] != "" {
                let mut delta = step();
                delta["delta"] = item["arguments"].clone();
                events.push(("response.mcp_call_arguments.delta", delta));
            }
            let mut done = step();
            done["arguments"] = item["arguments"].clone();
            events.push(("response.mcp_call_arguments.done", done));
            if failed {
                events.push(("response.mcp_call.failed", step()));
            } else if item["status"] != "incomplete" {
                events.push(("response.mcp_call.completed", step()));
            }
        }
        _ => return None,
    }
    events.insert(0, ("response.output_item.added", json!({"item": opening})));
    events.push(("response.output_item.done", json!({"item": item})));
    Some(events)
}
