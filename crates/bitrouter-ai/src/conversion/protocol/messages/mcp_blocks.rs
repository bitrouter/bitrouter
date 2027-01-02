//! Anthropic Messages MCP connector blocks.
//!
//! `mcp_tool_use` is a `dynamic`, provider-executed [`Content::ToolCall`] and
//! `mcp_tool_result` the `dynamic` [`Content::ToolResult`] that answers it in
//! the same assistant turn. `mcp_tool_listing` is a
//! [`Content::McpToolListing`], which a client sends back unchanged.
//!
//! `mcp_tool_confirmation` is BitRouter's own block. It answers an
//! `mcp_tool_use` that waits for approval and becomes a
//! [`Content::ToolApprovalResponse`]. Anthropic has no such block, so no codec
//! renders it.
//!
//! The server name and block kind ride in `provider_metadata["anthropic"]`, and
//! fields without a canonical slot in its `blockExtra`, as for other blocks.
//! <https://platform.claude.com/docs/en/agents-and-tools/mcp-connector>

use super::{PROVIDER_ID_ANTHROPIC, apply_cache_control, native_blocks, tool_block_metadata};
use crate::conversion::protocol::values::render_tool_result_output;
use crate::types::{
    Content, ProviderMetadata, ToolResultContentPart, ToolResultOutput, provider_namespace,
    set_provider_metadata,
};
use serde_json::{Value, json};

const TOOL_USE: &str = "mcp_tool_use";
const TOOL_RESULT: &str = "mcp_tool_result";
const LISTING: &str = "mcp_tool_listing";
const CONFIRMATION: &str = "mcp_tool_confirmation";

/// `provider_metadata["anthropic"]` key naming what a part was. The AI SDK
/// marks an MCP call with `"mcp-tool-use"`; results and listings use their wire
/// kind.
/// <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/anthropic/src/convert-to-anthropic-messages-prompt.ts>
const TYPE: &str = "type";
const TOOL_USE_MARKER: &str = "mcp-tool-use";
/// `provider_metadata["anthropic"]` key naming the remote MCP server.
const SERVER_NAME: &str = "serverName";

/// Whether `kind` is an MCP block this module owns.
pub(super) fn is_block(kind: &str) -> bool {
    matches!(kind, TOOL_USE | TOOL_RESULT | LISTING | CONFIRMATION)
}

fn nonempty<'a>(block: &'a Value, key: &str) -> Option<&'a str> {
    block
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn field<'a>(metadata: &'a ProviderMetadata, key: &str) -> Option<&'a str> {
    provider_namespace(metadata, PROVIDER_ID_ANTHROPIC)
        .and_then(|fields| fields.get(key))
        .and_then(Value::as_str)
}

/// The server of a call marked as an `mcp_tool_use`. `None` means the call is
/// an ordinary one or came from another wire.
pub(crate) fn server_name(metadata: &ProviderMetadata) -> Option<&str> {
    (field(metadata, TYPE) == Some(TOOL_USE_MARKER))
        .then(|| field(metadata, SERVER_NAME))
        .flatten()
}

/// Whether a tool listing was recorded from an `mcp_tool_listing` block.
pub(crate) fn is_listing(metadata: &ProviderMetadata) -> bool {
    field(metadata, TYPE) == Some(LISTING)
}

/// Lift an MCP block into canonical content. `None` means the block lacks an
/// identity or a field its kind requires.
pub fn parse(block: &Value) -> Option<Content> {
    let metadata = |marker: &str, known: &[&str]| {
        let mut metadata = tool_block_metadata(block, known);
        set_provider_metadata(&mut metadata, PROVIDER_ID_ANTHROPIC, TYPE, marker.into());
        metadata
    };
    Some(match block["type"].as_str()? {
        TOOL_USE => {
            let server = nonempty(block, "server_name")?;
            let arguments = match block.get("input") {
                None => "{}".into(),
                Some(input @ Value::Object(_)) => input.to_string(),
                Some(_) => return None,
            };
            let mut metadata = metadata(
                TOOL_USE_MARKER,
                &[
                    "type",
                    "id",
                    "name",
                    "server_name",
                    "input",
                    "cache_control",
                ],
            );
            set_provider_metadata(
                &mut metadata,
                PROVIDER_ID_ANTHROPIC,
                SERVER_NAME,
                server.into(),
            );
            Content::ToolCall {
                id: nonempty(block, "id")?.to_owned(),
                name: nonempty(block, "name")?.to_owned(),
                arguments,
                provider_executed: true,
                dynamic: true,
                provider_metadata: metadata,
            }
        }
        TOOL_RESULT => {
            let value = block.get("content").cloned().unwrap_or(Value::Null);
            if !matches!(value, Value::Null | Value::String(_) | Value::Array(_)) {
                return None;
            }
            Content::ToolResult {
                call_id: nonempty(block, "tool_use_id")?.to_owned(),
                tool_name: None,
                output: if block["is_error"] == true {
                    ToolResultOutput::ErrorJson { value }
                } else {
                    ToolResultOutput::Json { value }
                },
                dynamic: true,
                provider_metadata: metadata(TOOL_RESULT, &native_blocks::TOOL_RESULT_FIELDS),
            }
        }
        LISTING => {
            let tools = block["tools"].as_array()?;
            if !tools.iter().all(|tool| nonempty(tool, "name").is_some()) {
                return None;
            }
            Content::McpToolListing {
                server_name: nonempty(block, "mcp_server_name")?.to_owned(),
                tools: tools.clone(),
                provider_metadata: metadata(
                    LISTING,
                    &["type", "mcp_server_name", "tools", "cache_control"],
                ),
            }
        }
        CONFIRMATION => {
            let approved = match block["result"].as_str()? {
                "allow" => true,
                "deny" => false,
                _ => return None,
            };
            let reason = match block.get("deny_message") {
                None | Some(Value::Null) => None,
                Some(Value::String(reason)) if !approved => Some(reason.clone()),
                Some(_) => return None,
            };
            Content::ToolApprovalResponse {
                approval_id: nonempty(block, "tool_use_id")?.to_owned(),
                approved,
                reason,
                provider_metadata: ProviderMetadata::new(),
            }
        }
        _ => return None,
    })
}

/// The block of canonical MCP content, the inverse of [`parse`]. `None` means
/// the content is not an MCP block.
pub fn block(content: &Content) -> Option<Value> {
    match content {
        Content::ToolCall {
            id,
            name,
            arguments,
            dynamic: true,
            provider_metadata,
            ..
        } => Some(render_use(
            id,
            name,
            server_name(provider_metadata)?,
            serde_json::from_str(arguments).ok()?,
            provider_metadata,
        )),
        Content::ToolResult {
            call_id,
            output,
            dynamic: true,
            provider_metadata,
            ..
        } => Some(render_result(call_id, output, provider_metadata)),
        Content::McpToolListing {
            server_name,
            tools,
            provider_metadata,
        } => render_listing(server_name, tools, provider_metadata),
        _ => None,
    }
}

fn finish(mut block: Value, metadata: &ProviderMetadata) -> Value {
    apply_cache_control(&mut block, metadata);
    native_blocks::apply_extra(&mut block, metadata);
    block
}

/// Render an MCP call as an `mcp_tool_use` block.
pub(super) fn render_use(
    id: &str,
    name: &str,
    server: &str,
    input: Value,
    metadata: &ProviderMetadata,
) -> Value {
    finish(
        json!({
            "type": TOOL_USE,
            "id": id,
            "name": name,
            "input": input,
            "server_name": server,
        }),
        metadata,
    )
}

/// Render an MCP result as an `mcp_tool_result` block. Content recorded from
/// the wire returns as it was. A result BitRouter produced becomes text, since
/// the block holds a string or content blocks and not a bare JSON value.
pub(super) fn render_result(
    call_id: &str,
    output: &ToolResultOutput,
    metadata: &ProviderMetadata,
) -> Value {
    let text = |text: &str| json!({"type": "text", "text": text});
    let content = match output {
        ToolResultOutput::Json { value } | ToolResultOutput::ErrorJson { value } => {
            if field(metadata, TYPE) == Some(TOOL_RESULT) {
                value.clone()
            } else {
                json!([text(&value.to_string())])
            }
        }
        ToolResultOutput::Content { value } => value
            .iter()
            .filter_map(|part| match part {
                ToolResultContentPart::Text { text: value } => Some(text(value)),
                _ => None,
            })
            .collect(),
        other => json!([text(&render_tool_result_output(other))]),
    };
    let failed = output.is_error() || matches!(output, ToolResultOutput::ExecutionDenied { .. });
    let mut block = json!({
        "type": TOOL_RESULT,
        "tool_use_id": call_id,
        "is_error": failed,
    });
    if !content.is_null() {
        block["content"] = content;
    }
    finish(block, metadata)
}

/// Render a tool listing as an `mcp_tool_listing` block. `None` means the
/// listing came from another wire.
pub(super) fn render_listing(
    server: &str,
    tools: &[Value],
    metadata: &ProviderMetadata,
) -> Option<Value> {
    is_listing(metadata).then(|| {
        finish(
            json!({"type": LISTING, "mcp_server_name": server, "tools": tools}),
            metadata,
        )
    })
}
