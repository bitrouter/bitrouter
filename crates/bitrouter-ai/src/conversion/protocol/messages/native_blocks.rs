//! Anthropic Messages native server tool results and block attributes, carried
//! as opaque, type-tagged data.
//!
//! A server tool result block (`code_execution_tool_result`,
//! `bash_code_execution_tool_result`, `text_editor_code_execution_tool_result`,
//! `web_fetch_tool_result`, `tool_search_tool_result`, and any later
//! `*_tool_result` a server tool introduces) becomes a [`Content::ToolResult`]
//! that stays in the assistant turn. Its `content` is the JSON result; the
//! block kind rides in `provider_metadata["anthropic"]["type"]`, so the codec
//! re-renders the native block. Results are not modeled: stdout, files and
//! fetched documents are upstream semantics.
//!
//! Fields of a `tool_use`, `server_tool_use` or `tool_result` block without a
//! canonical slot (`caller`, `toolset_name`, `status`, …) ride in
//! `provider_metadata["anthropic"]["blockExtra"]` and are restored on the same
//! wire. A toolset member result is rejected unless it echoes `toolset_name`,
//! and a programmatic call names its `caller`.
//! <https://platform.claude.com/docs/en/agents-and-tools/tool-use/server-tools>
//! <https://platform.claude.com/docs/en/agents-and-tools/tool-use/computer-use-tool>

use super::{ANTHROPIC_CACHE_CONTROL, PROVIDER_ID_ANTHROPIC, parse_cache_control};
use crate::conversion::protocol::values::render_tool_result_output;
use crate::types::{
    Content, ProviderMetadata, ToolResultOutput, provider_namespace, set_provider_metadata,
};
use serde_json::{Map, Value};

/// `provider_metadata["anthropic"]` key holding block fields without a
/// canonical slot.
const BLOCK_EXTRA: &str = "blockExtra";
/// `provider_metadata["anthropic"]` key holding a server result's block kind.
const BLOCK_TYPE: &str = "type";
/// `provider_metadata["anthropic"]` key holding the response `container`.
pub(super) const CONTAINER: &str = "container";
/// `provider_metadata["anthropic"]` key holding the matched `stop_sequence`.
pub(super) const STOP_SEQUENCE: &str = "stopSequence";
/// `provider_metadata["anthropic"]` key holding the native `stop_details`.
pub(super) const STOP_DETAILS: &str = "stopDetails";
/// `provider_metadata["anthropic"]` key holding the native `incomplete_content`.
pub(super) const INCOMPLETE_CONTENT: &str = "incompleteContent";

/// Canonical fields of a `tool_use` / `server_tool_use` block.
pub(super) const TOOL_USE_FIELDS: [&str; 5] = ["type", "id", "name", "input", "cache_control"];
/// Canonical fields of a `tool_result` block.
pub(super) const TOOL_RESULT_FIELDS: [&str; 5] = [
    "type",
    "tool_use_id",
    "content",
    "is_error",
    "cache_control",
];
/// Canonical fields of a server tool result block.
const SERVER_RESULT_FIELDS: [&str; 4] = ["type", "tool_use_id", "content", "cache_control"];

/// Whether `kind` is a server tool result block this module owns. Web search
/// results lift into citations and MCP results into dynamic results instead.
pub(super) fn is_server_result(kind: &str) -> bool {
    kind.ends_with("_tool_result")
        && !matches!(
            kind,
            "tool_result" | "mcp_tool_result" | "web_search_tool_result"
        )
}

fn residual(block: &Value, known: &[&str]) -> Map<String, Value> {
    block
        .as_object()
        .map(|fields| {
            fields
                .iter()
                .filter(|(key, _)| !known.contains(&key.as_str()))
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        })
        .unwrap_or_default()
}

/// Record the block's fields outside `known` on `metadata`.
pub(super) fn keep_extra(metadata: &mut ProviderMetadata, block: &Value, known: &[&str]) {
    if block["type"] == "server_tool_use" {
        // A provider-executed Anthropic call; no other wire can carry it.
        set_provider_metadata(
            metadata,
            PROVIDER_ID_ANTHROPIC,
            BLOCK_TYPE,
            "server_tool_use".into(),
        );
    }
    let extra = residual(block, known);
    if !extra.is_empty() {
        set_provider_metadata(
            metadata,
            PROVIDER_ID_ANTHROPIC,
            BLOCK_EXTRA,
            Value::Object(extra),
        );
    }
}

/// Restore recorded block fields onto a rendered block. Canonical fields the
/// renderer already wrote win.
pub(super) fn apply_extra(block: &mut Value, metadata: &ProviderMetadata) {
    let Some(Value::Object(extra)) = provider_namespace(metadata, PROVIDER_ID_ANTHROPIC)
        .and_then(|fields| fields.get(BLOCK_EXTRA))
    else {
        return;
    };
    if let Some(fields) = block.as_object_mut() {
        for (key, value) in extra {
            fields.entry(key.clone()).or_insert_with(|| value.clone());
        }
    }
}

/// Lift a server tool result block. Its `tool_use_id` must be a nonempty
/// string and its `content` present.
pub(super) fn parse_server_result(block: &Value) -> Option<Content> {
    let kind = block["type"]
        .as_str()
        .filter(|kind| is_server_result(kind))?;
    let call_id = block["tool_use_id"]
        .as_str()
        .filter(|id| !id.is_empty())?
        .to_owned();
    let value = block.get("content")?.clone();
    let mut metadata = parse_cache_control(block);
    set_provider_metadata(
        &mut metadata,
        PROVIDER_ID_ANTHROPIC,
        BLOCK_TYPE,
        kind.into(),
    );
    keep_extra(&mut metadata, block, &SERVER_RESULT_FIELDS);
    Some(Content::ToolResult {
        call_id,
        tool_name: None,
        output: ToolResultOutput::Json { value },
        dynamic: false,
        provider_metadata: metadata,
    })
}

/// The server result block kind recorded on canonical content, if any.
pub(crate) fn server_result_kind(metadata: &ProviderMetadata) -> Option<&str> {
    provider_namespace(metadata, PROVIDER_ID_ANTHROPIC)
        .and_then(|fields| fields.get(BLOCK_TYPE))
        .and_then(Value::as_str)
        .filter(|kind| is_server_result(kind))
}

/// Re-render a server tool result recorded from a native block.
pub(super) fn render_server_result(
    call_id: &str,
    output: &ToolResultOutput,
    metadata: &ProviderMetadata,
) -> Option<Value> {
    let kind = server_result_kind(metadata)?;
    let content = match output {
        ToolResultOutput::Json { value } | ToolResultOutput::ErrorJson { value } => value.clone(),
        other => Value::String(render_tool_result_output(other)),
    };
    let mut block = serde_json::json!({
        "type": kind,
        "tool_use_id": call_id,
        "content": content,
    });
    if let Some(cache_control) = provider_namespace(metadata, PROVIDER_ID_ANTHROPIC)
        .and_then(|fields| fields.get(ANTHROPIC_CACHE_CONTROL))
    {
        block["cache_control"] = cache_control.clone();
    }
    apply_extra(&mut block, metadata);
    Some(block)
}

/// Whether canonical tool content carries Messages-only native semantics that
/// another wire cannot represent: a server tool result, or block fields such
/// as `toolset_name` or a programmatic `caller`. A direct `caller` is the
/// default on every wire.
pub(crate) fn messages_native(metadata: &ProviderMetadata) -> bool {
    let fields = provider_namespace(metadata, PROVIDER_ID_ANTHROPIC);
    server_result_kind(metadata).is_some()
        || fields.and_then(|fields| fields.get(BLOCK_TYPE)) == Some(&Value::from("server_tool_use"))
        || fields
            .and_then(|fields| fields.get(BLOCK_EXTRA))
            .and_then(Value::as_object)
            .is_some_and(|extra| {
                extra
                    .iter()
                    .any(|(key, value)| key != "caller" || value["type"] != "direct")
            })
}
