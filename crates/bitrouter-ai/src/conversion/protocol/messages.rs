//! Messages adapter.
//!
//! Official reference: <https://docs.anthropic.com/en/api/messages>
//! Streaming: <https://docs.anthropic.com/en/docs/build-with-claude/streaming>
//!
//! Notable v0 regressions guarded here:
//! - #227 → #228: `system` accepts a string **or** an array of content blocks.
//! - #364: `tool_result.content` accepts a string **or** an array; `thinking`
//!   blocks round-trip.
//! - #416: mixed text + tool_use blocks keep their order and never 502.
//! - #422: inbound `ping` events are ignored, not treated as errors.

pub mod citations;
pub(crate) mod native_blocks;

use crate::conversion::admission::ReportAdmission;
use crate::conversion::protocol::values::{
    extra_value_for_protocol, extras_for_protocol, render_tool_result_output, synthesize_source_id,
    text_from_base64,
};
use crate::protocol::messages::{
    MessagesOutputConfig, MessagesOutputFormat, MessagesRequest, MessagesTool,
};
use serde::Deserialize as _;
use std::collections::{HashMap, HashSet, VecDeque};

use crate::conversion::error::{ModelError, Result};
use crate::conversion::protocol::{
    InboundAdapter, NO_ARGUMENTS, OutboundAdapter, PROVIDER_ID_ANTHROPIC, RAW_FINISH_REASON,
    SseEvent, StreamDecoder, StreamEncoder, describe_deser_error, provider_defined_native,
    rendered_finish_reason, stash_raw_finish_reason,
};
use crate::conversion::stream::{SseFrame, StreamError};
use crate::types::{
    ApiProtocol, CacheCreation, Content, DataContent, FinishReason, GenerateResult,
    GenerationParams, Message, MessagesResumptionMark, NativeReasoning, Prompt, ProviderMetadata,
    ResponseFormat, Role, Source, StopDetails, StreamPart, Tool, ToolCallBoundary, ToolChoice,
    ToolResultContentPart, ToolResultOutput, Usage, UsageOrigin, provider_namespace,
    set_provider_metadata,
};

/// The metadata key, within the `anthropic` namespace, under which a block /
/// tool / message / system `cache_control` object rides. Matches the Vercel AI
/// SDK's `providerOptions.anthropic.cacheControl` naming.
/// <https://docs.anthropic.com/en/docs/build-with-claude/prompt-caching>
const ANTHROPIC_CACHE_CONTROL: &str = "cacheControl";
/// Original native system blocks, including every cache boundary. Reused only
/// while their text still matches the canonical system instruction.
const ANTHROPIC_SYSTEM_BLOCKS: &str = "systemBlocks";
/// The metadata key, within the `anthropic` namespace, under which a **client
/// function tool's** unmodelled wire fields ride as a JSON object.
///
/// A [`Tool::Function`] models only `{name, description, input_schema}`, but the
/// Messages wire keeps adding optional tool properties — `defer_loading` (tool
/// search), `input_examples`, and whatever ships next. Without this slot the
/// typeless-tool parse drops every one of them, which silently disables the
/// feature they turn on: a request carrying a `tool_search_tool_*` entry plus
/// `defer_loading: true` tools reaches the upstream with the search tool intact
/// and nothing deferred, so every definition loads into the prefix anyway.
///
/// [`Tool::ProviderDefined`] needs no equivalent — its `args` already round-trip
/// the whole residual object.
/// <https://platform.claude.com/docs/en/agents-and-tools/tool-use/tool-search-tool>
const ANTHROPIC_TOOL_EXTRA: &str = "toolExtra";
/// The metadata key carrying an Anthropic thinking block's `signature` — the
/// opaque token that lets a thinking block be replayed on a follow-up turn.
/// <https://docs.anthropic.com/en/docs/build-with-claude/extended-thinking>
const ANTHROPIC_SIGNATURE: &str = "signature";
/// The metadata key marking a `redacted_thinking` block, whose encrypted body
/// rides under [`ANTHROPIC_REDACTED_DATA`]. A bare boolean `true`.
const ANTHROPIC_REDACTED: &str = "redactedThinking";
/// The metadata key carrying a `redacted_thinking` block's encrypted `data`
/// payload, so the block round-trips byte-for-byte.
const ANTHROPIC_REDACTED_DATA: &str = "redactedData";
/// The metadata key carrying the originating `server_tool_use` `tool_use_id`
/// that a `web_search_tool_result` block paired with, so the render path can
/// restore the exact pairing id instead of reusing one by position.
/// <https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-search-tool>
const ANTHROPIC_TOOL_USE_ID: &str = "toolUseId";
/// The metadata key tagging a [`Content::ToolCall`] / [`Content::ToolResult`] as
/// an Anthropic **MCP** block. Set to the marker [`ANTHROPIC_MCP_TOOL_USE`] so
/// the render path re-emits `mcp_tool_use` / `mcp_tool_result` rather than a
/// plain `tool_use` / `tool_result`, mirroring the AI SDK's
/// `providerOptions.anthropic.type === 'mcp-tool-use'` gate.
/// <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/anthropic/src/convert-to-anthropic-messages-prompt.ts>
const ANTHROPIC_MCP_TYPE: &str = "type";
/// The [`ANTHROPIC_MCP_TYPE`] marker value identifying an MCP tool-use block.
const ANTHROPIC_MCP_TOOL_USE: &str = "mcp-tool-use";
/// The metadata key carrying an MCP tool call's remote **server identifier**
/// (`mcp_tool_use.server_name`). Required by the wire — Anthropic rejects an
/// `mcp_tool_use` block without it — so it is preserved under the `anthropic`
/// namespace and restored on render.
/// <https://platform.claude.com/docs/en/agents-and-tools/mcp-connector>
const ANTHROPIC_MCP_SERVER_NAME: &str = "serverName";

/// Messages representation selected explicitly by the embedding owner.
/// This controls unsigned thinking syntax, never credential replay authority.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MessagesDialect {
    /// Anthropic requires a genuine continuity signature.
    #[default]
    Anthropic,
    /// DeepSeek represents full-history thinking as unsigned plain text.
    Deepseek,
}

/// Check that retained native thinking still matches the hook-visible text.
/// This lane cannot contain signatures or encrypted reasoning.
pub fn validate_native_reasoning(content: &Content) -> Result<()> {
    let Content::Reasoning {
        text,
        native: Some(NativeReasoning::Messages(block)),
        ..
    } = content
    else {
        return Ok(());
    };
    if block["type"] != "thinking"
        || block["thinking"].as_str() != Some(text.as_str())
        || !block.as_object().is_some_and(|fields| {
            fields
                .keys()
                .all(|key| matches!(key.as_str(), "type" | "thinking" | "signature"))
        })
        || block
            .get("signature")
            .is_some_and(|value| !value.is_null() && value != "")
    {
        return Err(ModelError::invalid_request(
            "invalid native Messages thinking projection",
        ));
    }
    if let Content::Reasoning {
        provider_metadata, ..
    } = content
        && (provider_namespace(provider_metadata, PROVIDER_ID_ANTHROPIC).is_some_and(|fields| {
            fields.contains_key(ANTHROPIC_SIGNATURE)
                || fields.contains_key(ANTHROPIC_REDACTED_DATA)
                || fields
                    .get(ANTHROPIC_REDACTED)
                    .and_then(serde_json::Value::as_bool)
                    == Some(true)
        }) || provider_namespace(provider_metadata, "openai")
            .is_some_and(|fields| fields.contains_key("reasoningItem")))
    {
        return Err(ModelError::invalid_request(
            "conflicting native Messages continuity",
        ));
    }
    Ok(())
}

/// Lift an Anthropic block/tool's `cache_control` object into a fresh
/// [`ProviderMetadata`] under `anthropic.cacheControl`. Anthropic's prompt
/// caching marks a cache breakpoint with `"cache_control":{"type":"ephemeral"}`
/// on a content block, a tool, or the system prompt; the object is preserved
/// verbatim so a same-protocol round-trip reproduces it exactly and a
/// cross-protocol route carries it (namespaced, ignored by other providers).
/// Returns an empty map when the value carries no `cache_control`.
/// <https://docs.anthropic.com/en/docs/build-with-claude/prompt-caching>
fn parse_cache_control(value: &serde_json::Value) -> ProviderMetadata {
    let mut meta = ProviderMetadata::new();
    if let Some(cc) = value.get("cache_control").filter(|v| !v.is_null()) {
        set_provider_metadata(
            &mut meta,
            PROVIDER_ID_ANTHROPIC,
            ANTHROPIC_CACHE_CONTROL,
            cc.clone(),
        );
    }
    meta
}

/// A tool block's `cache_control` breakpoint and its fields outside `known`.
fn tool_block_metadata(block: &serde_json::Value, known: &[&str]) -> ProviderMetadata {
    let mut metadata = parse_cache_control(block);
    native_blocks::keep_extra(&mut metadata, block, known);
    metadata
}

/// The Anthropic `cache_control` object carried in `provider_metadata`, if any —
/// the inverse of [`parse_cache_control`]. Used by the render paths to splat
/// `cache_control` back onto the block/tool/system it belongs to.
fn cache_control_value(meta: &ProviderMetadata) -> Option<serde_json::Value> {
    provider_namespace(meta, PROVIDER_ID_ANTHROPIC)
        .and_then(|o| o.get(ANTHROPIC_CACHE_CONTROL))
        .cloned()
}

/// Splat the Anthropic `cache_control` object from `meta` onto an existing block
/// / tool / system JSON object (a no-op when there is none). Mutates in place so
/// the render sites can build the block first and stamp caching last.
fn apply_cache_control(target: &mut serde_json::Value, meta: &ProviderMetadata) {
    if let Some(cc) = cache_control_value(meta)
        && let Some(obj) = target.as_object_mut()
    {
        obj.insert("cache_control".to_string(), cc);
    }
}

/// Stash a client function tool's residual wire fields under
/// `anthropic.toolExtra` so [`apply_tool_extra`] can restore them on render. A
/// no-op when `extra` is empty, so tools that carry nothing extra produce
/// byte-identical metadata to before.
fn set_tool_extra(meta: &mut ProviderMetadata, extra: serde_json::Map<String, serde_json::Value>) {
    if extra.is_empty() {
        return;
    }
    set_provider_metadata(
        meta,
        PROVIDER_ID_ANTHROPIC,
        ANTHROPIC_TOOL_EXTRA,
        serde_json::Value::Object(extra),
    );
}

/// Splat a client function tool's residual wire fields from `meta` back onto a
/// rendered tool object — the inverse of [`set_tool_extra`]. Existing keys win,
/// so the typed `{name, description, input_schema}` this adapter just wrote can
/// never be overwritten by a stale residual field.
fn apply_tool_extra(target: &mut serde_json::Value, meta: &ProviderMetadata) {
    let Some(extra) = provider_namespace(meta, PROVIDER_ID_ANTHROPIC)
        .and_then(|o| o.get(ANTHROPIC_TOOL_EXTRA))
        .and_then(|v| v.as_object())
    else {
        return;
    };
    if let Some(obj) = target.as_object_mut() {
        for (key, value) in extra {
            if !obj.contains_key(key) {
                obj.insert(key.clone(), value.clone());
            }
        }
    }
}

/// Lift an Anthropic `thinking` / `redacted_thinking` block's continuity fields
/// into a [`ProviderMetadata`] under the `anthropic` namespace, alongside any
/// block-level `cache_control`. A `thinking` block carries a `signature`; a
/// `redacted_thinking` block carries an encrypted `data` payload and is marked
/// with a `redactedThinking: true` flag so the render path re-emits the correct
/// block type. Without this the signature is lost and Anthropic rejects a
/// follow-up turn that replays the (now-unsigned) thinking block.
/// <https://docs.anthropic.com/en/docs/build-with-claude/extended-thinking>
fn parse_reasoning_metadata(block: &serde_json::Value, block_type: &str) -> ProviderMetadata {
    let mut meta = parse_cache_control(block);
    if block_type == "redacted_thinking" {
        set_provider_metadata(
            &mut meta,
            PROVIDER_ID_ANTHROPIC,
            ANTHROPIC_REDACTED,
            serde_json::Value::Bool(true),
        );
        if let Some(data) = block.get("data") {
            set_provider_metadata(
                &mut meta,
                PROVIDER_ID_ANTHROPIC,
                ANTHROPIC_REDACTED_DATA,
                data.clone(),
            );
        }
    } else if let Some(sig) = block
        .get("signature")
        .filter(|v| v.as_str().is_some_and(|s| !s.is_empty()))
    {
        set_provider_metadata(
            &mut meta,
            PROVIDER_ID_ANTHROPIC,
            ANTHROPIC_SIGNATURE,
            sig.clone(),
        );
    }
    meta
}

fn is_replayable_reasoning_block(block: &serde_json::Value, block_type: &str) -> bool {
    match block_type {
        "thinking" => block
            .get("signature")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty()),
        "redacted_thinking" => block
            .get("data")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty()),
        _ => false,
    }
}

/// Whether reasoning is a `redacted_thinking` block, whose canonical text is
/// its encrypted payload rather than anything a caller can read.
pub(crate) fn redacted(meta: &ProviderMetadata) -> bool {
    provider_namespace(meta, PROVIDER_ID_ANTHROPIC)
        .and_then(|o| o.get(ANTHROPIC_REDACTED))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// Render a canonical reasoning part back into its Anthropic block, inverting
/// [`parse_reasoning_metadata`]. A `redactedThinking` flag re-emits a
/// `redacted_thinking` block whose `data` is the preserved encrypted payload
/// (falling back to `text` when absent); a signed Anthropic reasoning block
/// re-emits as `thinking`. Unsigned reasoning is intentionally dropped on this
/// wire because Claude Code replays `thinking` blocks into follow-up requests,
/// and Anthropic rejects blocks without a valid Anthropic signature.
///
/// A `cache_control` breakpoint is intentionally **not** re-applied here:
/// Anthropic rejects `cache_control` on `thinking` / `redacted_thinking` blocks
/// (they are cached implicitly when they appear in a prior assistant turn), so
/// the Vercel reference validates them with `canCache: false` and never emits
/// the field. Any `cacheControl` that rode in `provider_metadata` is therefore
/// dropped on render rather than producing a request the API would reject.
/// <https://docs.anthropic.com/en/docs/build-with-claude/extended-thinking>
/// <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/anthropic/src/convert-to-anthropic-messages-prompt.ts>
pub(crate) fn render_reasoning_block(
    text: &str,
    meta: &ProviderMetadata,
) -> Option<serde_json::Value> {
    let ns = provider_namespace(meta, PROVIDER_ID_ANTHROPIC);
    if redacted(meta) {
        // Prefer the preserved encrypted payload; the canonical `text` mirrors
        // it on parse, so it is the correct fallback if metadata was stripped.
        let data = ns
            .and_then(|o| o.get(ANTHROPIC_REDACTED_DATA))
            .cloned()
            .unwrap_or_else(|| serde_json::Value::String(text.to_string()));
        Some(serde_json::json!({ "type": "redacted_thinking", "data": data }))
    } else if let Some(sig) = ns.and_then(|o| o.get(ANTHROPIC_SIGNATURE)) {
        let mut obj = serde_json::json!({ "type": "thinking", "thinking": text });
        obj["signature"] = sig.clone();
        Some(obj)
    } else {
        None
    }
}

/// Build the `provider_metadata` for an Anthropic `mcp_tool_use` block: the MCP
/// marker (`type: "mcp-tool-use"`) plus the remote `server_name`, alongside any
/// block-level `cache_control`. The pair lets the render path reproduce the exact
/// `mcp_tool_use` block — and any non-Anthropic wire ignores the namespace.
/// <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/anthropic/src/anthropic-messages-language-model.ts>
fn parse_mcp_tool_use_metadata(block: &serde_json::Value) -> ProviderMetadata {
    let mut meta = parse_cache_control(block);
    set_provider_metadata(
        &mut meta,
        PROVIDER_ID_ANTHROPIC,
        ANTHROPIC_MCP_TYPE,
        serde_json::Value::String(ANTHROPIC_MCP_TOOL_USE.to_string()),
    );
    if let Some(server) = block.get("server_name") {
        set_provider_metadata(
            &mut meta,
            PROVIDER_ID_ANTHROPIC,
            ANTHROPIC_MCP_SERVER_NAME,
            server.clone(),
        );
    }
    meta
}

/// The MCP `server_name` carried in `provider_metadata` (set by
/// [`parse_mcp_tool_use_metadata`]), if this part was tagged as an Anthropic MCP
/// tool-use. `None` means the part is not a renderable `mcp_tool_use` — either it
/// is an ordinary call, or it is a `dynamic` MCP call that arrived on a *different*
/// wire (e.g. an OpenAI `mcp_call`) and so has no Anthropic server name; such a
/// call degrades to a plain `tool_use` block, dropping the foreign server id.
pub(crate) fn mcp_server_name(meta: &ProviderMetadata) -> Option<String> {
    let ns = provider_namespace(meta, PROVIDER_ID_ANTHROPIC)?;
    let is_mcp = ns
        .get(ANTHROPIC_MCP_TYPE)
        .and_then(|v| v.as_str())
        .is_some_and(|t| t == ANTHROPIC_MCP_TOOL_USE);
    if !is_mcp {
        return None;
    }
    ns.get(ANTHROPIC_MCP_SERVER_NAME)
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// Parse an Anthropic `mcp_tool_result` block's body into a [`ToolResultOutput`].
/// The wire `content` is the raw MCP result (a string or a `[{type:"text",
/// text}]` array); it is kept as a structured JSON value — `Json`, or `ErrorJson`
/// when `is_error` is set — so a same-protocol render re-emits the exact
/// `content`. (The AI SDK reference carries `result: part.content` and its render
/// only re-accepts a `json` / `error-json` body, which this mirrors.) A missing
/// `content` defaults to JSON `null`, the faithful empty value.
/// <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/anthropic/src/convert-to-anthropic-messages-prompt.ts>
fn parse_mcp_tool_result_output(block: &serde_json::Value) -> ToolResultOutput {
    let value = block
        .get("content")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let is_error = block
        .get("is_error")
        .and_then(|e| e.as_bool())
        .unwrap_or(false);
    if is_error {
        ToolResultOutput::ErrorJson { value }
    } else {
        ToolResultOutput::Json { value }
    }
}

/// The Messages inbound + outbound protocol adapter.
pub struct MessagesAdapter;

// ===== wire request types =====

/// Parse one Anthropic `tools` entry into a canonical [`Tool`]. A versioned
/// `type` marks a provider-defined server tool (namespaced `anthropic.<type>`,
/// config keys preserved verbatim as `args`); typeless and `custom` entries
/// are client function tools (`{name, description?, input_schema}`). An entry with neither a
/// `type` nor a `name` is dropped — there is nothing to forward.
fn parse_messages_tool(mut t: MessagesTool) -> Option<Tool> {
    // `cache_control` on a tool is a prompt-caching breakpoint, not a config
    // key — lift it out of `extra` (for both tool kinds) into the canonical
    // metadata slot so it round-trips and is not re-rendered as opaque `args`.
    // <https://docs.anthropic.com/en/docs/build-with-claude/prompt-caching>
    let mut provider_metadata = ProviderMetadata::new();
    if let Some(cc) = t.extra.shift_remove("cache_control") {
        set_provider_metadata(
            &mut provider_metadata,
            PROVIDER_ID_ANTHROPIC,
            ANTHROPIC_CACHE_CONTROL,
            cc,
        );
    }
    let explicitly_custom = t.kind.as_deref() == Some("custom");
    if let Some(kind) = t.kind.filter(|kind| kind != "custom") {
        // A versioned provider tool: `{type:"web_search_20250305", name:"web_search", …config}`.
        return Some(Tool::ProviderDefined {
            id: format!("{PROVIDER_ID_ANTHROPIC}.{kind}"),
            name: t.name.unwrap_or_else(|| kind.clone()),
            args: serde_json::Value::Object(t.extra),
            provider_metadata,
        });
    }
    // Client function tool. `extra` holds every wire field this adapter does
    // not model — `defer_loading`, `input_examples`, … — which the canonical
    // `Tool::Function` has no slot for. Preserve them under the `anthropic`
    // namespace so a same-protocol round-trip is lossless; dropping them
    // silently disables the upstream feature they enable.
    let name = t.name?;
    if explicitly_custom {
        t.extra.insert("type".into(), "custom".into());
    }
    set_tool_extra(&mut provider_metadata, t.extra);
    Some(Tool::Function {
        name,
        description: t.description,
        parameters: t.input_schema,
        // The native strict option is retained in provider metadata.
        strict: None,
        provider_metadata,
    })
}

/// Read the original Messages function-tool enforcement flag.
pub(super) fn native_function_tool_strict(meta: &ProviderMetadata) -> Option<bool> {
    provider_namespace(meta, PROVIDER_ID_ANTHROPIC)?
        .get(ANTHROPIC_TOOL_EXTRA)?
        .get("strict")?
        .as_bool()
}

/// Render one canonical [`Tool`] into an Anthropic `tools` entry.
///
/// A [`Tool::Function`] becomes `{name, description?, input_schema}` plus any
/// residual wire fields carried under [`ANTHROPIC_TOOL_EXTRA`] (`defer_loading`,
/// `input_examples`, …). Canonical strict enforcement uses the native flag.
/// Explicit opt-out uses the Messages default for non-strict tool use.
/// A [`Tool::ProviderDefined`] uses [`provider_defined_native`] after admission
/// has selected its native family; foreign translation is refused before this
/// serializer. Native schema/model validation remains a separate requirement.
/// <https://docs.claude.com/en/docs/agents-and-tools/tool-use/overview>
fn render_messages_tool(tool: &Tool) -> serde_json::Value {
    match tool {
        Tool::Function {
            name,
            description,
            parameters,
            strict,
            provider_metadata,
        } => {
            let mut obj = serde_json::json!({
                "name": name,
                "description": description,
                "input_schema": parameters,
            });
            // Restore the unmodelled wire fields (`defer_loading`, …) this
            // adapter lifted on parse, then the `cache_control` breakpoint.
            apply_tool_extra(&mut obj, provider_metadata);
            if let Some(strict) = strict
                && let Some(tool) = obj.as_object_mut()
            {
                if *strict {
                    tool.insert("strict".to_owned(), true.into());
                } else {
                    tool.remove("strict");
                }
            }
            apply_cache_control(&mut obj, provider_metadata);
            obj
        }
        Tool::ProviderDefined {
            id,
            name,
            args,
            provider_metadata,
        } => {
            let mut obj = provider_defined_native(id, name, args);
            apply_cache_control(&mut obj, provider_metadata);
            obj
        }
    }
}

/// Collapse Anthropic's `system` (string or content-block array) into plain text.
fn parse_system(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Keep every native system block for same-wire rendering. The legacy final
/// breakpoint remains available to callers constructing canonical prompts.
fn parse_system_metadata(value: &serde_json::Value) -> ProviderMetadata {
    match value {
        serde_json::Value::Array(blocks) => {
            let mut metadata = blocks
                .iter()
                .rev()
                .map(parse_cache_control)
                .find(|m| !m.is_empty())
                .unwrap_or_default();
            let blocks = blocks
                .iter()
                .cloned()
                .map(|mut block| {
                    if block
                        .get("type")
                        .and_then(serde_json::Value::as_str)
                        .is_none()
                        && let Some(fields) = block.as_object_mut()
                    {
                        fields.insert("type".into(), "text".into());
                    }
                    block
                })
                .collect::<Vec<_>>();
            set_provider_metadata(
                &mut metadata,
                PROVIDER_ID_ANTHROPIC,
                ANTHROPIC_SYSTEM_BLOCKS,
                blocks.into(),
            );
            metadata
        }
        // A plain-string system has no place to carry `cache_control`.
        _ => ProviderMetadata::new(),
    }
}

/// Parse an Anthropic image/document `source` object into a canonical
/// `(media_type, DataContent)`. A `base64` source carries an explicit
/// `media_type`; a `url` source carries none, so the caller's fallback (derived
/// from the block kind) is used. Other source kinds yield `None`: `text` and
/// `file` have their own parsers, and `content` has no canonical form.
/// <https://docs.anthropic.com/en/docs/build-with-claude/vision>
/// <https://platform.claude.com/docs/en/build-with-claude/pdf-support>
fn parse_anthropic_source(
    source: Option<&serde_json::Value>,
    media_type_fallback: &str,
) -> Option<(String, DataContent)> {
    let source = source?;
    let field = |key: &str| source.get(key).and_then(|v| v.as_str()).map(str::to_string);
    let data = match source.get("type").and_then(|t| t.as_str()) {
        Some("base64") => DataContent::Base64 {
            data: field("data")?,
        },
        Some("url") => DataContent::Url { url: field("url")? },
        _ => return None,
    };
    let media_type = field("media_type").unwrap_or_else(|| media_type_fallback.to_string());
    Some((media_type, data))
}

/// Parse a Files API `source` into a provider file reference. The source names
/// no media type: an image is `image/*`, a document of unknown type.
/// <https://platform.claude.com/docs/en/build-with-claude/files>
fn parse_anthropic_file_source(
    source: Option<&serde_json::Value>,
    document: bool,
) -> Option<(String, DataContent)> {
    let source = source?;
    if source.get("type").and_then(|t| t.as_str()) != Some("file") {
        return None;
    }
    let id = source.get("file_id").and_then(|f| f.as_str())?;
    let media_type = if document {
        "application/octet-stream"
    } else {
        "image/*"
    };
    Some((
        media_type.to_string(),
        DataContent::ProviderFile { id: id.to_string() },
    ))
}

/// Parse a document's plain-text `source` into an inline `text/plain` file.
/// Canonical inline payloads are base64, so the text is encoded here and
/// decoded again when a Messages target renders it.
/// <https://platform.claude.com/docs/en/build-with-claude/citations>
fn parse_anthropic_text_source(
    source: Option<&serde_json::Value>,
) -> Option<(String, DataContent)> {
    use base64::Engine;
    let source = source?;
    if source.get("type").and_then(|t| t.as_str()) != Some("text") {
        return None;
    }
    let text = source.get("data").and_then(|d| d.as_str())?;
    Some((
        "text/plain".to_string(),
        DataContent::Base64 {
            data: base64::engine::general_purpose::STANDARD.encode(text),
        },
    ))
}

/// Parse the `content` of an Anthropic `tool_result` block into a canonical
/// [`ToolResultOutput`], honoring the block's `is_error` flag.
///
/// `is_error` selects the error variants: a string error → [`ToolResultOutput::ErrorText`],
/// a structured error → [`ToolResultOutput::ErrorJson`]. Without the flag, a
/// string → [`ToolResultOutput::Text`], a block array →
/// [`ToolResultOutput::Content`] (including text-only arrays in source order),
/// and any other JSON value →
/// [`ToolResultOutput::Json`].
/// <https://docs.anthropic.com/en/docs/build-with-claude/tool-use#tool-result>
fn parse_tool_result_output(
    content: Option<&serde_json::Value>,
    is_error: bool,
) -> ToolResultOutput {
    let Some(value) = content else {
        // An absent body still carries the error flag faithfully.
        return if is_error {
            ToolResultOutput::ErrorText {
                value: String::new(),
            }
        } else {
            ToolResultOutput::Text {
                value: String::new(),
            }
        };
    };
    if is_error {
        return match value {
            serde_json::Value::String(s) => ToolResultOutput::ErrorText { value: s.clone() },
            serde_json::Value::Array(_) => ToolResultOutput::ErrorText {
                value: tool_result_text(value),
            },
            other => ToolResultOutput::ErrorJson {
                value: other.clone(),
            },
        };
    }
    match value {
        serde_json::Value::String(s) => ToolResultOutput::Text { value: s.clone() },
        serde_json::Value::Array(blocks) => ToolResultOutput::Content {
            value: parse_tool_result_blocks(blocks),
        },
        other => ToolResultOutput::Json {
            value: other.clone(),
        },
    }
}

/// Parse an Anthropic `tool_result` content-block array into ordered
/// [`ToolResultContentPart`]s. `text` blocks become text parts; `image` blocks
/// become media parts. Unknown block kinds are skipped (forward compatibility).
/// <https://docs.anthropic.com/en/docs/build-with-claude/tool-use#tool-result>
fn parse_tool_result_blocks(blocks: &[serde_json::Value]) -> Vec<ToolResultContentPart> {
    blocks
        .iter()
        .filter_map(|b| match b.get("type").and_then(|t| t.as_str()) {
            Some("tool_reference") => {
                b.get("tool_name")
                    .and_then(serde_json::Value::as_str)
                    .map(|name| ToolResultContentPart::ToolReference {
                        tool_name: name.to_owned(),
                    })
            }
            Some("text") => Some(ToolResultContentPart::Text {
                text: b
                    .get("text")
                    .and_then(|t| t.as_str())
                    .unwrap_or_default()
                    .to_string(),
            }),
            Some("image") => parse_anthropic_source(b.get("source"), "image/")
                .or_else(|| parse_anthropic_file_source(b.get("source"), false))
                .map(|(media_type, data)| ToolResultContentPart::Media {
                    media_type,
                    data,
                    filename: None,
                    provider_metadata: ProviderMetadata::new(),
                }),
            _ => None,
        })
        .collect()
}

/// Flatten the text of an Anthropic `tool_result` content value (string, or a
/// block array). Request admission refuses multiple error parts before this
/// string-only error representation can concatenate their boundaries.
/// <https://docs.anthropic.com/en/docs/build-with-claude/tool-use#tool-result>
fn tool_result_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join(""),
        other => other.to_string(),
    }
}

/// Parse one Anthropic message's content (string or block array) into ordered
/// canonical [`Content`]. Block order is preserved (#416).
fn parse_content(value: &serde_json::Value) -> Result<Vec<Content>> {
    parse_content_with(value, MessagesDialect::Anthropic)
}

fn parse_content_with(value: &serde_json::Value, dialect: MessagesDialect) -> Result<Vec<Content>> {
    match value {
        serde_json::Value::String(s) => Ok(vec![Content::Text {
            text: s.clone(),
            provider_metadata: ProviderMetadata::new(),
        }]),
        serde_json::Value::Array(blocks) => {
            let mut out = Vec::with_capacity(blocks.len());
            for block in blocks {
                let block_type = block.get("type").and_then(|t| t.as_str()).ok_or_else(|| {
                    ModelError::invalid_request("anthropic content block missing 'type'")
                })?;
                match block_type {
                    "tool_addition" => {
                        let tool = &block["tool"];
                        if tool["type"] != "tool_reference" {
                            return Err(ModelError::invalid_request(
                                "tool_addition requires a named tool_reference",
                            ));
                        }
                        let name = tool["name"]
                            .as_str()
                            .filter(|name| !name.is_empty())
                            .ok_or_else(|| {
                                ModelError::invalid_request(
                                    "tool_addition requires a nonempty tool name",
                                )
                            })?;
                        out.push(Content::ToolAddition {
                            tool_name: name.to_owned(),
                        });
                    }
                    "text" => out.push(Content::Text {
                        text: block
                            .get("text")
                            .and_then(|t| t.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        // Preserve a block-level `cache_control` breakpoint.
                        provider_metadata: citations::parse(block, parse_cache_control(block))?,
                    }),
                    // both `thinking` and `redacted_thinking` map to Reasoning.
                    // The `signature` (thinking) and encrypted `data`
                    // (redacted_thinking) are continuity tokens with no canonical
                    // field — carry them in `provider_metadata` so a thinking
                    // block can be replayed on a follow-up turn.
                    // <https://docs.anthropic.com/en/docs/build-with-claude/extended-thinking>
                    "thinking" | "redacted_thinking" => {
                        // Unsigned thinking cannot be replayed to Anthropic on a
                        // later turn. This shows up when a non-Anthropic weak
                        // model streams reasoning through a Claude-compatible
                        // harness and the harness sends it back in context; keep
                        // only blocks with real continuity tokens.
                        let unsigned = dialect == MessagesDialect::Deepseek
                            && block_type == "thinking"
                            && block
                                .get("signature")
                                .is_none_or(|value| value.is_null() || value == "");
                        if is_replayable_reasoning_block(block, block_type) || unsigned {
                            out.push(Content::Reasoning {
                                text: block
                                    .get("thinking")
                                    .or_else(|| block.get("data"))
                                    .and_then(|t| t.as_str())
                                    .unwrap_or_default()
                                    .to_string(),
                                provider_metadata: parse_reasoning_metadata(block, block_type),
                                native: unsigned.then(|| NativeReasoning::Messages(block.clone())),
                            });
                        }
                    }
                    // A client `tool_use` block, or a provider-executed
                    // `server_tool_use` block (web search, code execution, …).
                    // They share the same `{id, name, input}` shape and differ
                    // only by the block `type`; the latter sets
                    // `provider_executed` so it is not re-sent as a client call.
                    // <https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-search-tool>
                    "tool_use" | "server_tool_use" => out.push(Content::ToolCall {
                        id: block
                            .get("id")
                            .and_then(|i| i.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        name: block
                            .get("name")
                            .and_then(|n| n.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        arguments: block
                            .get("input")
                            .map(|i| i.to_string())
                            .unwrap_or_else(|| "{}".to_string()),
                        provider_executed: block_type == "server_tool_use",
                        // Neither block is a runtime MCP (`dynamic`) tool call.
                        dynamic: false,
                        // Preserve a block-level `cache_control` breakpoint.
                        provider_metadata: tool_block_metadata(
                            block,
                            &native_blocks::TOOL_USE_FIELDS,
                        ),
                    }),
                    // Anthropic `mcp_tool_use` block `{id, name, input, server_name}`
                    // — a provider-executed remote MCP tool call (the beta MCP
                    // connector). It maps to a `dynamic`, provider-executed
                    // `ToolCall`; the load-bearing `server_name` has no core field
                    // and rides in `provider_metadata["anthropic"]` (with the
                    // `type: "mcp-tool-use"` marker) so the render reproduces the
                    // exact block. Mirrors the AI SDK reference mapping.
                    // <https://platform.claude.com/docs/en/agents-and-tools/mcp-connector>
                    // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/anthropic/src/anthropic-messages-language-model.ts>
                    "mcp_tool_use" => out.push(Content::ToolCall {
                        id: block
                            .get("id")
                            .and_then(|i| i.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        name: block
                            .get("name")
                            .and_then(|n| n.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        arguments: block
                            .get("input")
                            .map(|i| i.to_string())
                            .unwrap_or_else(|| "{}".to_string()),
                        provider_executed: true,
                        dynamic: true,
                        provider_metadata: parse_mcp_tool_use_metadata(block),
                    }),
                    // Anthropic `tool_result` block `{tool_use_id, content, is_error}`:
                    // `content` is a string or a block array (text / image); the
                    // optional `is_error` flag promotes the output to an error
                    // variant. The wire carries no tool name → `tool_name: None`.
                    // <https://docs.anthropic.com/en/docs/build-with-claude/tool-use#tool-result>
                    "tool_result" => out.push(Content::ToolResult {
                        call_id: block
                            .get("tool_use_id")
                            .and_then(|i| i.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        tool_name: None,
                        output: parse_tool_result_output(
                            block.get("content"),
                            block
                                .get("is_error")
                                .and_then(|e| e.as_bool())
                                .unwrap_or(false),
                        ),
                        // An ordinary `tool_result` is not an MCP inline result.
                        dynamic: false,
                        // Preserve a block-level `cache_control` breakpoint.
                        provider_metadata: tool_block_metadata(
                            block,
                            &native_blocks::TOOL_RESULT_FIELDS,
                        ),
                    }),
                    // Anthropic `mcp_tool_result` block `{tool_use_id, content,
                    // is_error}` — the inline result of an `mcp_tool_use` call. It
                    // maps to a `dynamic` `ToolResult` whose body is the raw MCP
                    // `content` (a JSON value), kept as `Json` / `ErrorJson` so the
                    // render re-emits it verbatim; the AI SDK reference likewise
                    // carries `result: part.content` and only accepts a JSON body
                    // back. The `cache_control` breakpoint is preserved.
                    // <https://platform.claude.com/docs/en/agents-and-tools/mcp-connector>
                    // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/anthropic/src/anthropic-messages-language-model.ts>
                    "mcp_tool_result" => out.push(Content::ToolResult {
                        call_id: block
                            .get("tool_use_id")
                            .and_then(|i| i.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        tool_name: None,
                        output: parse_mcp_tool_result_output(block),
                        dynamic: true,
                        provider_metadata: citations::parse(block, parse_cache_control(block))?,
                    }),
                    // image/* and documents (PDF, …) -> a canonical File part.
                    // <https://docs.anthropic.com/en/docs/build-with-claude/vision>
                    "image" | "document" => {
                        if block_type == "document"
                            && (block.get("context").is_some()
                                || block.get("citations").is_some()
                                || block["source"]["type"] == "content")
                        {
                            if let Some(document) = crate::document::Document::from_wire(block) {
                                out.push(Content::Document {
                                    document: Box::new(document),
                                    provider_metadata: citations::parse(
                                        block,
                                        parse_cache_control(block),
                                    )?,
                                });
                            }
                            continue;
                        }
                        // A `url` source carries no media type. Image URLs keep a
                        // prefix for modality detection; URL documents are PDFs.
                        // <https://platform.claude.com/docs/en/build-with-claude/pdf-support>
                        let fallback = if block_type == "image" {
                            "image/"
                        } else {
                            "application/pdf"
                        };
                        let document = block_type == "document";
                        // An unrepresentable source yields no part; request
                        // ingress admission refuses it before conversion.
                        let parsed = parse_anthropic_source(block.get("source"), fallback)
                            .or_else(|| {
                                document
                                    .then(|| parse_anthropic_text_source(block.get("source")))
                                    .flatten()
                            })
                            .or_else(|| parse_anthropic_file_source(block.get("source"), document));
                        if let Some((media_type, data)) = parsed {
                            out.push(Content::File {
                                media_type,
                                data,
                                // A document `title` is the canonical filename.
                                filename: document
                                    .then(|| block.get("title").and_then(|t| t.as_str()))
                                    .flatten()
                                    .map(str::to_string),
                                // Preserve a block-level `cache_control` breakpoint.
                                provider_metadata: citations::parse(
                                    block,
                                    parse_cache_control(block),
                                )?,
                            });
                        }
                    }
                    // A server tool result replayed in the assistant turn. One
                    // without a call id or content yields no part, which request
                    // ingress admission refuses.
                    kind if native_blocks::is_server_result(kind) => {
                        out.extend(native_blocks::parse_server_result(block));
                    }
                    // Shared output parsing remains forward compatible. Request
                    // ingress admission refuses this omission before conversion.
                    _ => {
                        tracing::debug!("skipping unknown anthropic block");
                    }
                }
            }
            Ok(out)
        }
        _ => Err(ModelError::invalid_request(
            "anthropic message 'content' must be a string or an array",
        )),
    }
}

fn parse_role(role: &str) -> Result<Role> {
    match role {
        "user" => Ok(Role::User),
        "assistant" => Ok(Role::Assistant),
        // Mid-conversation system messages: Opus 4.8 accepts `role: "system"`
        // entries at non-first positions in `messages` (GA, no beta header), so
        // operator instructions can change mid-session without invalidating the
        // prompt cache. Map them to the canonical System role and let the
        // upstream model decide whether it supports them.
        // <https://platform.claude.com/docs/en/build-with-claude/mid-conversation-system-messages>
        "system" => Ok(Role::System),
        // Tool results ride inside a user-role message; any other role is a
        // hard error (#454-4).
        other => Err(ModelError::invalid_request(format!(
            "unknown anthropic message role '{other}' (expected user/assistant/system)"
        ))),
    }
}

/// Map a native Messages stop reason, preserving unknown reasons verbatim.
pub fn stop_reason_to_finish(s: &str) -> Option<FinishReason> {
    match s {
        "end_turn" | "stop_sequence" => Some(FinishReason::Stop),
        "max_tokens" => Some(FinishReason::Length),
        "tool_use" => Some(FinishReason::ToolCalls),
        "refusal" => Some(FinishReason::ContentFilter),
        // Unknown but provider-supplied — keep verbatim so observability can
        // see it. Anthropic also documents `pause_turn`.
        other => Some(FinishReason::Other(other.to_string())),
    }
}

/// Map Anthropic's `error.type` to an HTTP status code so a mid-stream 4xx
/// upstream error doesn't blanket-convert to 502 (which masks
/// `invalid_request_error` / `rate_limit_error` / `authentication_error`).
/// Ref: <https://docs.anthropic.com/en/api/errors>.
fn messages_error_status(err_type: &str) -> u16 {
    match err_type {
        "invalid_request_error" => 400,
        "authentication_error" => 401,
        "permission_error" => 403,
        "not_found_error" => 404,
        "rate_limit_error" => 429,
        "overloaded_error" => 529,
        "api_error" | "" => 502,
        _ => 502,
    }
}

fn finish_to_stop_reason(r: &FinishReason) -> String {
    match r {
        FinishReason::Stop => "end_turn".to_string(),
        FinishReason::Length => "max_tokens".to_string(),
        FinishReason::ToolCalls => "tool_use".to_string(),
        FinishReason::ContentFilter => "refusal".to_string(),
        FinishReason::Other(s) => s.clone(),
        // Messages has no native "error" finish — pick `end_turn` so the
        // wire envelope is well-formed; outbound encoders emit a separate
        // error frame ahead of this when the canonical IR carries an error.
        FinishReason::Error(_) => "end_turn".to_string(),
    }
}

/// Parse Anthropic's `stop_details` object (present on refusals) into the
/// canonical [`StopDetails`]. Returns `None` when absent or when it carries
/// neither a category nor an explanation.
/// <https://platform.claude.com/docs/en/build-with-claude/handling-stop-reasons#refusal-categories>
fn parse_stop_details(value: &serde_json::Value) -> Option<StopDetails> {
    let category = value
        .get("category")
        .and_then(|c| c.as_str())
        .map(str::to_string);
    let explanation = value
        .get("explanation")
        .and_then(|e| e.as_str())
        .map(str::to_string);
    if category.is_none() && explanation.is_none() {
        return None;
    }
    Some(StopDetails {
        category,
        explanation,
    })
}

/// Render a canonical [`StopDetails`] back into Anthropic's `stop_details`
/// object. It accompanies a refusal, so `type` is fixed to `"refusal"`.
/// <https://platform.claude.com/docs/en/build-with-claude/handling-stop-reasons#refusal-categories>
fn render_stop_details(details: &StopDetails) -> serde_json::Value {
    let mut obj = serde_json::Map::new();
    obj.insert("type".into(), "refusal".into());
    if let Some(category) = &details.category {
        obj.insert("category".into(), category.clone().into());
    }
    if let Some(explanation) = &details.explanation {
        obj.insert("explanation".into(), explanation.clone().into());
    }
    serde_json::Value::Object(obj)
}

/// Keep the native stop fields a canonical finish cannot carry: a raw
/// `stop_reason` the enum would rewrite, the matched `stop_sequence` and the
/// whole `stop_details` object. `source` is a complete Messages body or a
/// `message_delta.delta`; both use the same member names.
fn stash_native_stop(
    meta: &mut ProviderMetadata,
    source: &serde_json::Value,
    finish: Option<&FinishReason>,
) {
    stash_raw_finish_reason(
        meta,
        PROVIDER_ID_ANTHROPIC,
        source.get("stop_reason").and_then(|s| s.as_str()),
        finish,
        finish_to_stop_reason,
    );
    if let Some(sequence) = source.get("stop_sequence").filter(|s| s.is_string()) {
        set_provider_metadata(
            meta,
            PROVIDER_ID_ANTHROPIC,
            native_blocks::STOP_SEQUENCE,
            sequence.clone(),
        );
    }
    if let Some(details) = source.get("stop_details").filter(|d| d.is_object()) {
        set_provider_metadata(
            meta,
            PROVIDER_ID_ANTHROPIC,
            native_blocks::STOP_DETAILS,
            details.clone(),
        );
    }
}

/// The matched stop sequence, when it belongs to the `stop_reason` rendered.
/// A router tool loop spans several upstream turns, so an earlier turn's native
/// fields must not describe a later stop.
fn native_stop_sequence(
    fields: Option<&serde_json::Map<String, serde_json::Value>>,
    stop_reason: &str,
) -> Option<serde_json::Value> {
    fields
        .filter(|_| stop_reason == "stop_sequence")
        .and_then(|fields| fields.get(native_blocks::STOP_SEQUENCE))
        .cloned()
}

/// The verbatim native `stop_details`, when its `type` names the `stop_reason`
/// rendered.
fn native_stop_details(
    fields: Option<&serde_json::Map<String, serde_json::Value>>,
    stop_reason: &str,
) -> Option<serde_json::Value> {
    fields
        .and_then(|fields| fields.get(native_blocks::STOP_DETAILS))
        .filter(|details| details["type"] == stop_reason)
        .cloned()
}

/// Detect content that is omitted or flattened on request ingestion. Output
/// parsing retains its separate contract; in particular these rules do not
/// reinterpret provider SSE control events as request content.
fn ingress_admission(
    body: &serde_json::Value,
    dialect: MessagesDialect,
) -> crate::conversion::conversion_report::ConversionReport {
    use crate::conversion::conversion_report::{
        ConversionEffect, ConversionLocation, ConversionReason, ConversionReport,
    };
    let mut report = ConversionReport::default();
    if let Some(blocks) = body.get("system").and_then(serde_json::Value::as_array) {
        for (block, value) in blocks.iter().enumerate() {
            let kind = value.get("type").and_then(serde_json::Value::as_str);
            let reason = if matches!(kind, Some("text") | None)
                && value
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .is_some()
            {
                // The existing system mapper also accepts an implicit text block.
                None
            } else {
                match parse_content(&serde_json::Value::Array(vec![value.clone()])) {
                    Ok(content) if !content.is_empty() => Some((
                        ConversionReason::InputContentUnrepresentable,
                        ConversionEffect::TaskSemantics,
                    )),
                    _ => Some((
                        ConversionReason::UnclassifiedInputContent,
                        ConversionEffect::Unknown,
                    )),
                }
            };
            if let Some((reason, effect)) = reason {
                report.push_ingress(
                    &ApiProtocol::Messages,
                    ConversionLocation::SystemContent { block },
                    reason,
                    effect,
                );
            }
        }
    }
    if body
        .get("system")
        .is_some_and(|value| !value.is_null() && !value.is_string() && !value.is_array())
    {
        report.push_ingress(
            &ApiProtocol::Messages,
            ConversionLocation::SystemContentValue,
            ConversionReason::UnclassifiedInputContent,
            ConversionEffect::Unknown,
        );
    }
    let Some(messages) = body.get("messages").and_then(serde_json::Value::as_array) else {
        return report;
    };
    for (message, item) in messages.iter().enumerate() {
        let Some(content) = item.get("content") else {
            continue;
        };
        if let Some(blocks) = content.as_array() {
            let mut non_tool_seen = false;
            for (block, value) in blocks.iter().enumerate() {
                let kind = value.get("type").and_then(serde_json::Value::as_str);
                if kind == Some("image")
                    && (item["role"] == "assistant"
                        || !value.get("source").is_some_and(super::media::image_source))
                {
                    report.push_ingress(
                        &ApiProtocol::Messages,
                        ConversionLocation::MessageContent { message, block },
                        ConversionReason::InputContentUnrepresentable,
                        ConversionEffect::TaskSemantics,
                    );
                }
                if kind == Some("document")
                    && !value
                        .get("source")
                        .is_some_and(super::media::document_source)
                {
                    report.push_ingress(
                        &ApiProtocol::Messages,
                        ConversionLocation::MessageContent { message, block },
                        ConversionReason::InputContentUnrepresentable,
                        ConversionEffect::TaskSemantics,
                    );
                }
                if kind == Some("tool_result") && non_tool_seen {
                    report.push_ingress(
                        &ApiProtocol::Messages,
                        ConversionLocation::MessageContent { message, block },
                        ConversionReason::ContentOrderUnclassified,
                        ConversionEffect::Unknown,
                    );
                }
                if kind != Some("tool_result") {
                    non_tool_seen = true;
                }
                // `title` maps to the canonical filename; `context` and
                // `citations` have no canonical form.
                if kind == Some("document") && crate::document::Document::from_wire(value).is_none()
                {
                    report.push_ingress(
                        &ApiProtocol::Messages,
                        ConversionLocation::MessageContent { message, block },
                        ConversionReason::InputAttributeUnclassified,
                        ConversionEffect::Unknown,
                    );
                }
                if matches!(kind, Some("thinking" | "redacted_thinking"))
                    && !kind.is_some_and(|kind| is_replayable_reasoning_block(value, kind))
                    && !(dialect == MessagesDialect::Deepseek
                        && kind == Some("thinking")
                        && value
                            .get("thinking")
                            .is_some_and(serde_json::Value::is_string)
                        && value
                            .get("signature")
                            .is_none_or(|value| value.is_null() || value == ""))
                {
                    report.push_ingress(
                        &ApiProtocol::Messages,
                        ConversionLocation::MessageContent { message, block },
                        ConversionReason::ReasoningContinuityMissing,
                        ConversionEffect::ReplayAuthority,
                    );
                    continue;
                }
                match parse_content_with(&serde_json::Value::Array(vec![value.clone()]), dialect) {
                    Ok(parts) if !parts.is_empty() => {}
                    _ => {
                        report.push_ingress(
                            &ApiProtocol::Messages,
                            ConversionLocation::MessageContent { message, block },
                            ConversionReason::UnclassifiedInputContent,
                            ConversionEffect::Unknown,
                        );
                        continue;
                    }
                }
                if kind != Some("tool_result") {
                    continue;
                }
                let Some(nested) = value.get("content").and_then(serde_json::Value::as_array)
                else {
                    continue;
                };
                let is_error = value
                    .get("is_error")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                if is_error
                    && nested.len() > 1
                    && nested.iter().all(|part| {
                        part.get("type").and_then(serde_json::Value::as_str) == Some("text")
                    })
                {
                    report.push_ingress(
                        &ApiProtocol::Messages,
                        ConversionLocation::ToolResultContent {
                            message,
                            block,
                            part: 1,
                        },
                        ConversionReason::ContentBoundaryUnclassified,
                        ConversionEffect::Unknown,
                    );
                }
                for (part, result) in nested.iter().enumerate() {
                    if result
                        .get("cache_control")
                        .is_some_and(|value| !value.is_null())
                    {
                        report.push_ingress(
                            &ApiProtocol::Messages,
                            ConversionLocation::ToolResultContent {
                                message,
                                block,
                                part,
                            },
                            ConversionReason::InputAttributeUnclassified,
                            ConversionEffect::Unknown,
                        );
                    }
                    let refused = match result.get("type").and_then(serde_json::Value::as_str) {
                        Some("text") => None,
                        Some("image")
                            if !result.get("source").is_some_and(super::media::image_source) =>
                        {
                            Some((
                                ConversionReason::UnclassifiedInputContent,
                                ConversionEffect::Unknown,
                            ))
                        }
                        Some("tool_reference")
                            if !is_error
                                && result["tool_name"]
                                    .as_str()
                                    .is_some_and(|name| !name.is_empty()) =>
                        {
                            None
                        }
                        Some("image") if !is_error => None,
                        Some("image") => Some((
                            ConversionReason::InputContentUnrepresentable,
                            ConversionEffect::TaskSemantics,
                        )),
                        _ => Some((
                            ConversionReason::UnclassifiedInputContent,
                            ConversionEffect::Unknown,
                        )),
                    };
                    if let Some((reason, effect)) = refused {
                        report.push_ingress(
                            &ApiProtocol::Messages,
                            ConversionLocation::ToolResultContent {
                                message,
                                block,
                                part,
                            },
                            reason,
                            effect,
                        );
                    }
                }
            }
        } else if !content.is_string() {
            report.push_ingress(
                &ApiProtocol::Messages,
                ConversionLocation::MessageContentValue { message },
                ConversionReason::UnclassifiedInputContent,
                ConversionEffect::Unknown,
            );
        }
    }
    report
}

impl InboundAdapter for MessagesDialect {
    fn parse_request(&self, body: serde_json::Value) -> Result<Prompt> {
        let req = MessagesRequest::deserialize(&body)
            .map_err(|e| describe_deser_error("MessagesRequest", &e, &body))?;
        ingress_admission(&body, *self).require_admitted()?;

        let system = req
            .system
            .as_ref()
            .map(parse_system)
            .filter(|system| !system.is_empty());
        // Lift any system-block `cache_control` breakpoint into the parallel
        // metadata slot so the highest-value prompt-cache point (the system
        // prefix) survives — a bare `system: Option<String>` would flatten it.
        let system_provider_metadata = req
            .system
            .as_ref()
            .map(parse_system_metadata)
            .unwrap_or_default();

        let mut messages = Vec::with_capacity(req.messages.len());
        for m in &req.messages {
            let role = parse_role(&m.role)?;
            // A user-role message may carry client `tool_result` blocks — split
            // those into a canonical Tool-role message so the IR stays clean. A
            // `dynamic` MCP result (an `mcp_tool_result`), however, is part of the
            // assistant turn — it pairs with its `mcp_tool_use` call — so it is
            // kept in place (NOT partitioned out), and re-renders as an
            // `mcp_tool_result` block rather than a request-side `tool_result`.
            // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/anthropic/src/convert-to-anthropic-messages-prompt.ts>
            let parsed = parse_content_with(&m.content, *self)?;
            let (tool_results, rest): (Vec<_>, Vec<_>) = parsed.into_iter().partition(|c| {
                // Server tool results stay in the assistant turn, like MCP
                // results, after the server call they answer.
                matches!(c, Content::ToolResult { dynamic: false, provider_metadata, .. }
                        if native_blocks::server_result_kind(provider_metadata).is_none())
            });
            if !tool_results.is_empty() {
                messages.push(Message {
                    prefix: None,
                    role: Role::Tool,
                    content: tool_results,
                });
            }
            if !rest.is_empty() {
                messages.push(Message {
                    prefix: None,
                    role,
                    content: rest,
                });
            }
        }

        // Anthropic mixes client (function) tools and provider-defined (server)
        // tools in one array. A versioned `type` (`web_search_20250305`,
        // `code_execution_20250522`, `computer_20250124`, `bash_20250124`,
        // `text_editor_20250124`, …) marks a server tool — namespaced
        // `anthropic.<type>`, with its config keys preserved verbatim as `args`.
        // Typeless and `custom` entries are client function tools.
        // <https://docs.claude.com/en/docs/agents-and-tools/tool-use/overview>
        let tools = req
            .tools
            .into_iter()
            .filter_map(parse_messages_tool)
            .collect();

        // Messages' GA structured outputs are typed under `output_config`
        // (`format` = json_schema → canonical; `effort` → canonical reasoning
        // effort so it round-trips across protocols, mirroring Chat Completions'
        // `reasoning_effort` and Responses' `reasoning.effort`). Unknown
        // `output_config` siblings and the deprecated flat `output_format` alias
        // (vercel/ai#12298) still ride through `extra`.
        let mut extra = req.extra;
        let mut reasoning_effort = None;
        let mut response_format = None;
        if let Some(oc) = req.output_config {
            let MessagesOutputConfig {
                format,
                effort,
                extra: oc_extra,
            } = oc;
            reasoning_effort = effort;
            if let Some(MessagesOutputFormat::JsonSchema { schema }) = format {
                // Anthropic's GA format carries no name / description / strict.
                response_format = Some(ResponseFormat::JsonSchema {
                    name: None,
                    description: None,
                    strict: None,
                    schema,
                });
            }
            // Preserve unknown `output_config` siblings for render passthrough.
            if !oc_extra.is_empty() {
                extra.insert(
                    "output_config".to_string(),
                    serde_json::Value::Object(oc_extra),
                );
            }
        }
        // Deprecated flat `output_format` alias — only when `output_config` did
        // not already supply a structured-output format.
        if response_format.is_none()
            && let Some(rf) = parse_legacy_output_format(&extra)
        {
            extra.remove("output_format");
            response_format = Some(rf);
        }

        // Promote a known-shape `tool_choice` into the canonical slot so it
        // translates across protocols (the v0 #547 bug: Anthropic's object form
        // reaching an OpenAI upstream verbatim). Unmapped shapes stay in `extra`.
        // Anthropic nests parallel-tool control inside the object as
        // `disable_parallel_tool_use`; promote its inverse into the canonical
        // parallel-tool slot so it can translate across protocols.
        let (tool_choice, parallel_tool_calls) = parse_messages_tool_choice(&mut extra);

        let prompt = Prompt {
            model: req.model,
            system,
            system_provider_metadata,
            messages,
            tools,
            params: GenerationParams {
                temperature: req.temperature,
                top_p: req.top_p,
                max_tokens: req.max_tokens,
                chat_token_limit_field: None,
                chat_thinking: None,
                reasoning_effort,
                reasoning_effort_source: Default::default(),
                response_modalities: Vec::new(),
                top_k: req.top_k,
                // Anthropic carries no seed or penalties on its wire.
                seed: None,
                stop: req.stop_sequences.unwrap_or_default(),
                presence_penalty: None,
                frequency_penalty: None,
                store: None,
                parallel_tool_calls,
                chat_stream_options: None,
                extra_protocol: Some(ApiProtocol::Messages),
                supplemental_extra: std::collections::HashMap::new(),
                extra,
            },
            response_format,
            tool_choice,
            stream: req.stream,
        };
        crate::conversion::protocol::agent_tools::validate(&prompt)?;
        Ok(prompt)
    }

    fn render_response(
        &self,
        result: &GenerateResult,
        prompt: &Prompt,
        request_id: &str,
    ) -> Result<serde_json::Value> {
        self.validate_result_native(result)?;
        crate::conversion::protocol::reject_unrepresentable_output(result, &ApiProtocol::Messages)?;
        // Content blocks keep their canonical order (#416).
        let mut content: Vec<serde_json::Value> = result
            .content
            .iter()
            .filter_map(|content| {
                let mut block = render_content_block_with(content, *self)?;
                if let Content::Text {
                    provider_metadata, ..
                } = content
                    && let Ok(Some(values)) = citations::text(provider_metadata)
                {
                    block["citations"] = values.clone();
                }
                Some(block)
            })
            .collect();
        // Re-attach web-search citations as a valid `server_tool_use` ↔
        // `web_search_tool_result` pair (the faithful Anthropic citation
        // location — see `render_web_search_result_blocks`). Appended after the
        // answer blocks, matching the wire order (the result follows the text it
        // cites). When the originating provider-executed call is already present
        // among the answer blocks, only the result block is appended and it
        // reuses that call's id; otherwise a synthetic call block is prepended.
        content.extend(render_web_search_result_blocks(result));
        // Prefer the stashed raw `stop_reason` (e.g. `stop_sequence`) over the
        // unified-enum mapping so a same-protocol round-trip is byte-faithful.
        let stop_reason =
            rendered_finish_reason(result, PROVIDER_ID_ANTHROPIC, finish_to_stop_reason)
                .map_or(serde_json::Value::Null, serde_json::Value::String);
        let native = provider_namespace(&result.provider_metadata, PROVIDER_ID_ANTHROPIC);
        let reason = stop_reason.as_str().unwrap_or_default();
        let stop_sequence = native_stop_sequence(native, reason);
        // A client sees the `stop_details` the upstream produced, or the
        // canonical refusal detail when no native object was kept.
        // <https://platform.claude.com/docs/en/build-with-claude/refusals-and-fallback/reference/responses>
        let stop_details = native_stop_details(native, reason)
            .or_else(|| result.stop_details.as_ref().map(render_stop_details));
        let mut body = serde_json::Map::new();
        body.insert("id".into(), request_id.into());
        body.insert("type".into(), "message".into());
        body.insert("role".into(), "assistant".into());
        body.insert("model".into(), prompt.model.clone().into());
        body.insert("content".into(), serde_json::Value::Array(content));
        body.insert("stop_reason".into(), stop_reason);
        body.insert(
            "stop_sequence".into(),
            stop_sequence.unwrap_or(serde_json::Value::Null),
        );
        body.insert(
            "stop_details".into(),
            stop_details.unwrap_or(serde_json::Value::Null),
        );
        let usage = result.usage.as_ref().ok_or_else(unavailable_usage_output)?;
        body.insert("usage".into(), render_usage(usage));
        if let Some(container) = native.and_then(|fields| fields.get(native_blocks::CONTAINER)) {
            body.insert("container".into(), container.clone());
        }
        // Shown to the user only: a client resumes with the token alone.
        // <https://platform.claude.com/docs/en/build-with-claude/resumption-responses#response-fields>
        if let Some(incomplete) =
            native.and_then(|fields| fields.get(native_blocks::INCOMPLETE_CONTENT))
        {
            body.insert("incomplete_content".into(), incomplete.clone());
        }
        Ok(serde_json::Value::Object(body))
    }

    fn stream_encoder(&self, request_id: &str, model: &str) -> Box<dyn StreamEncoder> {
        Box::new(MessagesStreamEncoder {
            dialect: *self,
            request_id: request_id.to_string(),
            model: model.to_string(),
            started: false,
            block_open: false,
            block_kind: None,
            block_index: 0,
            text_id: None,
            pending_sources: Vec::new(),
            pending_reasoning: None,
            pending_usage: None,
            usage_unavailable: false,
            tool_tail: DeferredToolTail::default(),
            pending_native: serde_json::Map::new(),
            replayed: None,
            incomplete: false,
        })
    }
}

impl OutboundAdapter for MessagesDialect {
    fn protocol(&self) -> ApiProtocol {
        ApiProtocol::Messages
    }

    fn render_request(&self, prompt: &Prompt) -> Result<serde_json::Value> {
        crate::conversion::protocol::require_request_admission(prompt, &ApiProtocol::Messages)?;
        if *self == Self::Deepseek
            && crate::conversion::protocol::agent_tools::messages_loading(prompt)
        {
            crate::conversion::protocol::agent_tools::validate_messages(prompt)?;
        }
        for content in prompt.messages.iter().flat_map(|message| &message.content) {
            validate_native_reasoning(content)?;
            if *self == Self::Anthropic
                && matches!(
                    content,
                    Content::Reasoning {
                        native: Some(NativeReasoning::Messages(_)),
                        ..
                    }
                )
            {
                return Err(ModelError::invalid_request(
                    "unsigned thinking requires an explicitly selected Messages dialect",
                ));
            }
        }
        let selection =
            crate::conversion::admission::function_tool_selection(prompt, &ApiProtocol::Messages);
        if prompt.params.store == Some(true) {
            return Err(ModelError::invalid_request(
                "store: true cannot be honored by a Messages upstream",
            ));
        }
        let mut messages = Vec::new();
        for m in &prompt.messages {
            messages.push(render_message_with(m, *self));
        }
        let mut req = serde_json::Map::new();
        req.insert("model".into(), prompt.model.clone().into());
        let original_blocks =
            provider_namespace(&prompt.system_provider_metadata, PROVIDER_ID_ANTHROPIC)
                .and_then(|metadata| metadata.get(ANTHROPIC_SYSTEM_BLOCKS))
                .filter(|blocks| {
                    blocks.as_array().is_some_and(|blocks| {
                        blocks
                            .iter()
                            .all(|block| block["type"] == "text" && block["text"].is_string())
                    })
                })
                .filter(|blocks| {
                    parse_system(blocks) == prompt.system.as_deref().unwrap_or_default()
                });
        if let Some(blocks) = original_blocks {
            req.insert("system".into(), blocks.clone());
        } else if let Some(system) = &prompt.system {
            // When a system-prompt `cache_control` breakpoint round-tripped,
            // re-render `system` as a cached `[{type:"text", text,
            // cache_control}]` block (the Anthropic array form) rather than a
            // bare string, so the highest-value cache point is preserved. With no
            // breakpoint, the plain-string form is kept.
            // <https://docs.anthropic.com/en/docs/build-with-claude/prompt-caching>
            match cache_control_value(&prompt.system_provider_metadata) {
                Some(cc) => {
                    req.insert(
                        "system".into(),
                        serde_json::json!([{
                            "type": "text",
                            "text": system,
                            "cache_control": cc,
                        }]),
                    );
                }
                None => {
                    req.insert("system".into(), system.clone().into());
                }
            }
        }
        req.insert("messages".into(), messages.into());
        if !prompt.tools.is_empty() {
            req.insert(
                "tools".into(),
                prompt
                    .tools
                    .iter()
                    .filter(|tool| {
                        selection
                            .as_ref()
                            .is_none_or(|selection| selection.includes(tool))
                    })
                    .map(render_messages_tool)
                    .collect::<Vec<_>>()
                    .into(),
            );
        }
        // Messages requires max_tokens; default to a sane ceiling if unset.
        req.insert(
            "max_tokens".into(),
            prompt.params.max_tokens.unwrap_or(4096).into(),
        );
        if let Some(t) = prompt.params.temperature {
            req.insert("temperature".into(), t.into());
        }
        if let Some(p) = prompt.params.top_p {
            req.insert("top_p".into(), p.into());
        }
        // Anthropic groups structured-outputs (`format`) and the reasoning
        // `effort` knob under one `output_config` object. Seed it from any
        // pass-through `output_config` so unknown siblings the inbound adapter
        // left in `extra` survive, then layer the canonical `response_format`
        // and `reasoning_effort` on top so cross-protocol routing carries both
        // (e.g. a Chat Completions client's `reasoning_effort` reaches an
        // Anthropic upstream as `output_config.effort`). Shared admission
        // requires unsupported schema attributes to be absent before rendering
        // the native format slot.
        // <https://platform.claude.com/docs/en/build-with-claude/effort>
        let mut output_config =
            extra_value_for_protocol(&prompt.params, &ApiProtocol::Messages, "output_config")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
        if let Some(rf) = &prompt.response_format {
            output_config.insert("format".into(), render_messages_response_format(rf));
        }
        if let Some(effort) = &prompt.params.reasoning_effort {
            output_config.insert("effort".into(), effort.as_str().into());
        }
        if !output_config.is_empty() {
            req.insert(
                "output_config".into(),
                serde_json::Value::Object(output_config),
            );
        }
        // the extras splat so it wins over any leftover `tool_choice`. Anthropic
        // nests parallel-tool control inside the object, so fold the
        // protocol-neutral top-level `parallel_tool_calls` (the shape every other
        // protocol uses) back into `disable_parallel_tool_use` here.
        let parallel_tool_calls = prompt.params.parallel_tool_calls;
        let tool_choice = selection
            .as_ref()
            .map(|selection| &selection.choice)
            .or(prompt.tool_choice.as_ref());
        if tool_choice.is_some() || parallel_tool_calls.is_some() {
            let mut tc = match tool_choice {
                Some(tc) => render_messages_tool_choice(tc),
                // `disable_parallel_tool_use` only exists on a tool_choice object;
                // default to `auto` (Anthropic's own default) to carry it.
                None => serde_json::json!({ "type": "auto" }),
            };
            if let Some(parallel) = parallel_tool_calls
                && let Some(obj) = tc.as_object_mut()
            {
                obj.insert("disable_parallel_tool_use".into(), (!parallel).into());
            }
            req.insert("tool_choice".into(), tc);
        }
        // Render the typed sampling slots Anthropic carries: `top_k` and
        // `stop_sequences`. Seed and presence/frequency penalties have no
        // Messages wire field, so they are intentionally not rendered here.
        // <https://docs.anthropic.com/en/api/messages>
        if let Some(top_k) = prompt.params.top_k {
            req.insert("top_k".into(), top_k.into());
        }
        if !prompt.params.stop.is_empty() {
            req.insert("stop_sequences".into(), prompt.params.stop.clone().into());
        }
        // Splat Anthropic-specific extras (metadata, thinking, …) only for a
        // native round trip. Typed fields win over same-named extras.
        for (k, v) in extras_for_protocol(&prompt.params, &ApiProtocol::Messages) {
            req.entry(k.clone()).or_insert_with(|| v.clone());
        }
        req.insert("stream".into(), prompt.stream.into());
        Ok(serde_json::Value::Object(req))
    }

    fn parse_response(&self, body: serde_json::Value) -> Result<GenerateResult> {
        let content_blocks = body
            .get("content")
            .and_then(|c| c.as_array())
            .ok_or_else(|| ModelError::invalid_request("anthropic response missing 'content'"))?;
        let mut content = Vec::with_capacity(content_blocks.len());
        // Running citation counter so synthesized source ids stay unique across
        // every text block / web_search_tool_result block in the reply.
        let mut source_index = 0usize;
        for block in content_blocks {
            match block.get("type").and_then(|t| t.as_str()) {
                Some("text") => {
                    content.push(Content::Text {
                        text: block
                            .get("text")
                            .and_then(|t| t.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        provider_metadata: citations::parse(block, parse_cache_control(block))?,
                    });
                    // A text block may carry inline web-search citations; lift
                    // them into `Content::Source` parts right after the text.
                    if !citations::present(&citations::parse(block, ProviderMetadata::new())?) {
                        content.extend(parse_messages_block_sources(block, &mut source_index));
                    }
                }
                Some(thinking @ ("thinking" | "redacted_thinking")) => {
                    content.push(Content::Reasoning {
                        text: block
                            .get("thinking")
                            .or_else(|| block.get("data"))
                            .and_then(|t| t.as_str())
                            .unwrap_or_default()
                            .to_string(),
                        // Carry the thinking `signature` / redacted `data` so the
                        // reasoning block can be replayed on a follow-up turn.
                        provider_metadata: parse_reasoning_metadata(block, thinking),
                        native: (thinking == "thinking"
                            && !is_replayable_reasoning_block(block, thinking))
                        .then(|| NativeReasoning::Messages(block.clone())),
                    });
                }
                // A client `tool_use` block, or a provider-executed
                // `server_tool_use` block. Anthropic runs server tools (e.g.
                // `web_search`) itself and emits a `server_tool_use` block with
                // an `srvtoolu_…` id followed by a `*_tool_result` block; mark
                // it `provider_executed` so a follow-up turn does not re-issue it
                // as a client call. The paired result block is consumed
                // separately and is not a tool *call*.
                // <https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-search-tool>
                Some(kind @ ("tool_use" | "server_tool_use")) => content.push(Content::ToolCall {
                    id: block
                        .get("id")
                        .and_then(|i| i.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    name: block
                        .get("name")
                        .and_then(|n| n.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    arguments: block
                        .get("input")
                        .map(|i| i.to_string())
                        .unwrap_or_else(|| "{}".to_string()),
                    provider_executed: kind == "server_tool_use",
                    // Neither block is a runtime MCP (`dynamic`) tool call.
                    dynamic: false,
                    provider_metadata: tool_block_metadata(block, &native_blocks::TOOL_USE_FIELDS),
                }),
                // An `mcp_tool_use` block — a provider-executed remote MCP tool
                // call on the response side; same mapping as the request parse
                // above (`dynamic`, provider-executed, server identity in
                // `provider_metadata["anthropic"]`).
                // <https://platform.claude.com/docs/en/agents-and-tools/mcp-connector>
                Some("mcp_tool_use") => content.push(Content::ToolCall {
                    id: block
                        .get("id")
                        .and_then(|i| i.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    name: block
                        .get("name")
                        .and_then(|n| n.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    arguments: block
                        .get("input")
                        .map(|i| i.to_string())
                        .unwrap_or_else(|| "{}".to_string()),
                    provider_executed: true,
                    dynamic: true,
                    provider_metadata: parse_mcp_tool_use_metadata(block),
                }),
                // An `mcp_tool_result` block — the inline result of an
                // `mcp_tool_use` call, emitted in the assistant turn right after
                // the call. Mapped to a `dynamic` `ToolResult` carrying the raw MCP
                // `content`, paired by `tool_use_id`.
                // <https://platform.claude.com/docs/en/agents-and-tools/mcp-connector>
                Some("mcp_tool_result") => content.push(Content::ToolResult {
                    call_id: block
                        .get("tool_use_id")
                        .and_then(|i| i.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    tool_name: None,
                    output: parse_mcp_tool_result_output(block),
                    dynamic: true,
                    provider_metadata: citations::parse(block, parse_cache_control(block))?,
                }),
                // A `web_search_tool_result` block carries the raw search hits
                // (`content[]` of `web_search_result`). Lift each into a
                // `Content::Source`; the paired `server_tool_use` call block was
                // already captured above as a provider-executed tool call.
                // <https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-search-tool>
                Some("web_search_tool_result") => {
                    content.extend(parse_messages_block_sources(block, &mut source_index));
                }
                // Other server tool results (code execution, web fetch, tool
                // search, …) keep their native block.
                Some(kind) if native_blocks::is_server_result(kind) => {
                    content.push(native_blocks::parse_server_result(block).ok_or_else(|| {
                        ModelError::InvalidResponse {
                            message: "invalid Messages server tool result block".into(),
                            usage: None,
                        }
                    })?);
                }
                _ => {}
            }
        }
        let finish_reason = body
            .get("stop_reason")
            .and_then(|s| s.as_str())
            .and_then(stop_reason_to_finish);
        let usage = checked_usage(body.get("usage"))?;
        // Messages: top-level `id` (`msg_...`).
        // <https://docs.anthropic.com/en/api/messages>
        let response_id = body
            .get("id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        // On a refusal, Opus 4.7+ returns a `stop_details` object with the
        // policy `category` and an `explanation`, both nullable. Surface them
        // so callers can route refusal classes; the whole native object is
        // kept in the provider metadata below.
        // <https://platform.claude.com/docs/en/build-with-claude/handling-stop-reasons#refusal-categories>
        let stop_details = body.get("stop_details").and_then(parse_stop_details);
        // Anthropic's Messages response carries no result-level metadata field
        // without a dedicated canonical slot (unlike OpenAI's
        // `system_fingerprint` or Gemini's `modelVersion`); the per-block
        // signature / cache_control above are where its provider metadata lives.
        // The native stop fields are kept so a same-protocol render restores
        // them exactly.
        let mut provider_metadata = ProviderMetadata::new();
        stash_native_stop(&mut provider_metadata, &body, finish_reason.as_ref());
        // The code-execution `container` (`{id, expires_at, skills}`): a client
        // resumes a `pause_turn` or reuses its files by passing `container.id`.
        // <https://platform.claude.com/docs/en/agents-and-tools/tool-use/code-execution-tool>
        if let Some(container) = body.get("container").filter(|value| !value.is_null()) {
            set_provider_metadata(
                &mut provider_metadata,
                PROVIDER_ID_ANTHROPIC,
                native_blocks::CONTAINER,
                container.clone(),
            );
        }
        if let Some(incomplete) = body.get("incomplete_content").filter(|v| v.is_array()) {
            set_provider_metadata(
                &mut provider_metadata,
                PROVIDER_ID_ANTHROPIC,
                native_blocks::INCOMPLETE_CONTENT,
                incomplete.clone(),
            );
        }
        Ok(GenerateResult {
            content,
            usage,
            finish_reason,
            response_id,
            stop_details,
            provider_metadata,
        })
    }

    fn stream_decoder(&self) -> Box<dyn StreamDecoder> {
        Box::new(MessagesStreamDecoder::default())
    }

    fn supports_response_format(&self) -> bool {
        true
    }
}

impl MessagesDialect {
    fn validate_result_native(&self, result: &GenerateResult) -> Result<()> {
        for content in &result.content {
            validate_native_reasoning(content)?;
            if *self != Self::Deepseek
                && matches!(
                    content,
                    Content::Reasoning {
                        native: Some(NativeReasoning::Messages(_)),
                        ..
                    }
                )
            {
                return Err(ModelError::invalid_request(
                    "unsigned thinking requires an explicitly selected Messages dialect",
                ));
            }
        }
        Ok(())
    }
}

impl InboundAdapter for MessagesAdapter {
    fn parse_request(&self, body: serde_json::Value) -> Result<Prompt> {
        MessagesDialect::Anthropic.parse_request(body)
    }
    fn render_response(
        &self,
        result: &GenerateResult,
        prompt: &Prompt,
        request_id: &str,
    ) -> Result<serde_json::Value> {
        MessagesDialect::Anthropic.render_response(result, prompt, request_id)
    }
    fn stream_encoder(&self, request_id: &str, model: &str) -> Box<dyn StreamEncoder> {
        MessagesDialect::Anthropic.stream_encoder(request_id, model)
    }
}

impl OutboundAdapter for MessagesAdapter {
    fn protocol(&self) -> ApiProtocol {
        ApiProtocol::Messages
    }
    fn render_request(&self, prompt: &Prompt) -> Result<serde_json::Value> {
        MessagesDialect::Anthropic.render_request(prompt)
    }
    fn parse_response(&self, body: serde_json::Value) -> Result<GenerateResult> {
        MessagesDialect::Anthropic.parse_response(body)
    }
    fn stream_decoder(&self) -> Box<dyn StreamDecoder> {
        MessagesDialect::Anthropic.stream_decoder()
    }
    fn supports_response_format(&self) -> bool {
        true
    }
}

/// Lift Anthropic's deprecated flat `output_format: { type: "json_schema", schema }`
/// into the canonical [`ResponseFormat`]. Kept as a graceful alias for
/// clients still emitting the pre-GA shape (vercel/ai#12298).
fn parse_legacy_output_format(
    extra: &std::collections::HashMap<String, serde_json::Value>,
) -> Option<ResponseFormat> {
    json_schema_from(extra.get("output_format")?)
}

fn json_schema_from(format: &serde_json::Value) -> Option<ResponseFormat> {
    if format.get("type")?.as_str()? != "json_schema" {
        return None;
    }
    Some(ResponseFormat::JsonSchema {
        name: None,
        description: None,
        strict: None,
        schema: format.get("schema")?.clone(),
    })
}

/// Render a canonical [`ResponseFormat`] into Anthropic's
/// `{ type: "json_schema", schema }` body that sits under `output_config.format`.
fn render_messages_response_format(rf: &ResponseFormat) -> serde_json::Value {
    let ResponseFormat::JsonSchema {
        schema,
        description,
        ..
    } = rf;
    let mut schema = schema.clone();
    if let Some(description) = description
        && let Some(schema) = schema.as_object_mut()
    {
        schema
            .entry("description")
            .or_insert_with(|| description.clone().into());
    }
    serde_json::json!({ "type": "json_schema", "schema": schema })
}

/// Promote an Anthropic `tool_choice` into the canonical [`ToolChoice`], removing
/// it from `extra` when it maps to a known shape. Unmapped shapes are left
/// untouched so they pass through opaquely. Anthropic nests parallel-tool control
/// inside the object as `disable_parallel_tool_use`; return its inverse for the
/// canonical parallel-tool slot so it survives translation rather than being
/// dropped with the consumed object.
/// <https://docs.anthropic.com/en/api/messages> → `tool_choice`.
fn parse_messages_tool_choice(
    extra: &mut std::collections::HashMap<String, serde_json::Value>,
) -> (Option<ToolChoice>, Option<bool>) {
    let (parsed, disable_parallel) = {
        let Some(obj) = extra.get("tool_choice").and_then(|v| v.as_object()) else {
            return (None, None);
        };
        let parsed = match obj.get("type").and_then(|t| t.as_str()) {
            Some("auto") => Some(ToolChoice::Auto),
            Some("any") => Some(ToolChoice::Required),
            Some("none") => Some(ToolChoice::None),
            Some("tool") => obj
                .get("name")
                .and_then(|n| n.as_str())
                .map(|name| ToolChoice::Tool {
                    name: name.to_string(),
                }),
            _ => None,
        };
        let disable_parallel = obj
            .get("disable_parallel_tool_use")
            .and_then(|v| v.as_bool());
        (parsed, disable_parallel)
    };
    if parsed.is_some() {
        extra.remove("tool_choice");
    }
    let parallel_tool_calls = parsed
        .as_ref()
        .and(disable_parallel.map(|disable| !disable));
    (parsed, parallel_tool_calls)
}

/// Render the canonical [`ToolChoice`] into Anthropic's native `tool_choice`
/// object: `{type:"auto"|"any"|"none"}` or `{type:"tool", name}`.
fn render_messages_tool_choice(tc: &ToolChoice) -> serde_json::Value {
    match tc {
        ToolChoice::Auto => serde_json::json!({ "type": "auto" }),
        ToolChoice::Required => serde_json::json!({ "type": "any" }),
        ToolChoice::None => serde_json::json!({ "type": "none" }),
        ToolChoice::Tool { name } => serde_json::json!({ "type": "tool", "name": name }),
    }
}

/// Lift Anthropic web-search citations out of a response `content` block into
/// canonical [`Content::Source`] (URL) parts, with `next_index` tracking the
/// running citation count so synthesized ids stay unique across blocks.
///
/// Two block shapes carry web-search citations:
/// - a `text` block whose `citations[]` array holds
///   `{type:"web_search_result_location", url, title, cited_text, encrypted_index}`
///   entries (an inline citation linked to a span of the answer text), and
/// - a `web_search_tool_result` block whose `content[]` array holds
///   `{type:"web_search_result", url, title, page_age, ...}` entries (the raw
///   search hits).
///
/// Both map to `Source::Url{url, title}`. The wire carries no citation id, so
/// one is synthesized from the url + running index. The inline `cited_text` and
/// the `encrypted_index`/`page_age` provider fields have no slot on the
/// canonical `Source` and are dropped — see [`Source`] (the text-to-source
/// linkage loss is inherent to the V3 parity target).
/// <https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-search-tool>
fn parse_messages_block_sources(block: &serde_json::Value, next_index: &mut usize) -> Vec<Content> {
    let entries = match block.get("type").and_then(|t| t.as_str()) {
        Some("text") => block.get("citations").and_then(|c| c.as_array()),
        Some("web_search_tool_result") => block.get("content").and_then(|c| c.as_array()),
        _ => None,
    };
    let Some(entries) = entries else {
        return Vec::new();
    };
    // A `web_search_tool_result` block carries the originating `server_tool_use`
    // id that paired it on the wire; preserve it so the render path restores the
    // EXACT pairing id rather than reusing one by position.
    // <https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-search-tool>
    let tool_use_id = block
        .get("tool_use_id")
        .and_then(|i| i.as_str())
        .filter(|s| !s.is_empty());
    let mut out = Vec::new();
    for entry in entries {
        // A text block's `citations[]` may also carry non-web citation kinds
        // (`page_location` / `char_location` for document citations); only the
        // URL web-search kind has a faithful `Source::Url` form today.
        let kind = entry.get("type").and_then(|t| t.as_str());
        if !matches!(
            kind,
            Some("web_search_result_location") | Some("web_search_result")
        ) {
            continue;
        }
        let Some(url) = entry.get("url").and_then(|u| u.as_str()) else {
            continue;
        };
        let title = entry
            .get("title")
            .and_then(|t| t.as_str())
            .map(str::to_string);
        let mut provider_metadata = ProviderMetadata::new();
        if let Some(id) = tool_use_id {
            set_provider_metadata(
                &mut provider_metadata,
                PROVIDER_ID_ANTHROPIC,
                ANTHROPIC_TOOL_USE_ID,
                serde_json::Value::String(id.to_string()),
            );
        }
        out.push(Content::Source {
            source: Source::Url {
                id: synthesize_source_id(url, *next_index),
                url: url.to_string(),
                title,
            },
            provider_metadata,
        });
        *next_index += 1;
    }
    out
}

/// Synthetic `server_tool_use` id used to pair a synthesized web-search
/// call with its `web_search_tool_result` when the canonical content has no
/// originating provider-executed call to borrow a real id from (cross-protocol,
/// e.g. a Gemini grounding response rendered to an Anthropic client). It is
/// opaque to clients and only correlates the two blocks on the wire.
const SYNTHETIC_WEB_SEARCH_ID: &str = "srvtoolu_citations";

/// Anthropic's server `web_search` tool name, used on a synthesized
/// `server_tool_use` block so the emitted pair is a valid web-search call.
/// <https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-search-tool>
const ANTHROPIC_WEB_SEARCH_TOOL: &str = "web_search";

/// True when a canonical [`Content::ToolCall`] is a provider-executed web-search
/// call — the originating block of a `web_search_tool_result`. Anthropic's
/// server web search emits a `server_tool_use{name:"web_search"}` block paired
/// with its result by a shared `tool_use_id`; on parse that block becomes a
/// `ToolCall{provider_executed:true, name:"web_search"}`, so the render path
/// recognizes it here to reuse its real id when re-pairing.
/// <https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-search-tool>
fn is_web_search_call(c: &Content) -> bool {
    matches!(
        c,
        Content::ToolCall {
            provider_executed: true,
            name,
            ..
        } if name == ANTHROPIC_WEB_SEARCH_TOOL
    )
}

/// Render canonical [`Content::Source`] parts into a valid Anthropic
/// `server_tool_use` ↔ `web_search_tool_result` pair. The result block's
/// `content[]` carries one `web_search_result` entry per URL source.
///
/// A `web_search_tool_result` block is the faithful render location among the
/// two Anthropic citation shapes: it natively holds an array of `{url, title}`
/// results with **no** required text linkage, so it reproduces url+title+id
/// losslessly. The alternative — `citations[]` on a `text` block — would demand
/// a `cited_text` span and char offsets the canonical `Source` cannot
/// reconstruct, fabricating the very text-linkage data the parity target drops.
/// [`Source::Document`] citations have no `web_search_result` form and are
/// skipped here. Returns an empty Vec when the result carries no URL sources.
///
/// **Pairing strategy.** On the Anthropic wire a `web_search_tool_result` is
/// invalid on its own: it must pair with a `server_tool_use` block sharing one
/// `tool_use_id`, or a client echoing the assistant turn into a follow-up
/// triggers `invalid_request_error`. The `tool_use_id` is resolved in priority
/// order:
/// 1. **Real call present** — the upstream `server_tool_use` parsed to a
///    `ToolCall{provider_executed:true, name:"web_search"}` and is re-rendered as
///    a real `server_tool_use` by [`render_content_block_with`]. Reuse its id as
///    `tool_use_id` (real pairing; no second `server_tool_use` is emitted).
/// 2. **Exact id preserved** — no originating call survived (e.g. a cross-protocol
///    route, or a result that carried only the citations), but the `Source`'s
///    `provider_metadata["anthropic"]["toolUseId"]` preserved the *exact*
///    originating id from parse. Synthesize a `server_tool_use` carrying that
///    exact id, so the pair reproduces the original `tool_use_id` byte-for-byte.
/// 3. **Fallback** — no id at all (a genuinely foreign source, e.g. Gemini
///    grounding): synthesize a `server_tool_use` with a stable placeholder id so
///    the emitted pair is at least valid.
///
/// [`Source::Document`] citations have no `web_search_result` form and are
/// skipped here.
/// <https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-search-tool>
fn render_web_search_result_blocks(result: &GenerateResult) -> Vec<serde_json::Value> {
    let results: Vec<serde_json::Value> = result
        .content
        .iter()
        .filter_map(|c| match c {
            Content::Source {
                source: Source::Url { url, title, .. },
                ..
            } => {
                let mut entry = serde_json::Map::new();
                entry.insert("type".into(), "web_search_result".into());
                entry.insert("url".into(), url.clone().into());
                if let Some(title) = title {
                    entry.insert("title".into(), title.clone().into());
                }
                Some(serde_json::Value::Object(entry))
            }
            _ => None,
        })
        .collect();
    if results.is_empty() {
        return Vec::new();
    }
    // (1) Borrow the id of the originating provider-executed `web_search` call.
    // All URL sources collapse into one result block, and Anthropic emits one
    // web-search call per result block, so the last such call in the content is
    // the originator. That call is already re-rendered as a real
    // `server_tool_use` by `render_content_block`, so reusing its id keeps the
    // pair correlated without emitting a duplicate (or orphaning the real call).
    let call_id = result.content.iter().rev().find_map(|c| match c {
        Content::ToolCall { id, .. } if is_web_search_call(c) => Some(id.clone()),
        _ => None,
    });
    if let Some(id) = call_id {
        return vec![serde_json::json!({
            "type": "web_search_tool_result",
            "tool_use_id": id,
            "content": results,
        })];
    }
    // (2) No surviving call — fall back to the EXACT originating `tool_use_id`
    // preserved on a `Source`'s provider metadata, if any, so the pair restores
    // the original id rather than the placeholder. (3) Otherwise the placeholder.
    let preserved_id = result.content.iter().find_map(|c| match c {
        Content::Source {
            provider_metadata, ..
        } => provider_namespace(provider_metadata, PROVIDER_ID_ANTHROPIC)
            .and_then(|o| o.get(ANTHROPIC_TOOL_USE_ID))
            .and_then(|v| v.as_str())
            .map(str::to_string),
        _ => None,
    });
    let tool_use_id = preserved_id.unwrap_or_else(|| SYNTHETIC_WEB_SEARCH_ID.to_string());
    vec![
        serde_json::json!({
            "type": "server_tool_use",
            "id": tool_use_id,
            "name": ANTHROPIC_WEB_SEARCH_TOOL,
            "input": {},
        }),
        serde_json::json!({
            "type": "web_search_tool_result",
            "tool_use_id": tool_use_id,
            "content": results,
        }),
    ]
}

fn render_content_block_with(c: &Content, dialect: MessagesDialect) -> Option<serde_json::Value> {
    match c {
        Content::Document {
            document,
            provider_metadata,
        } => {
            let mut block = serde_json::to_value(document).ok()?;
            block
                .as_object_mut()?
                .insert("type".into(), "document".into());
            apply_cache_control(&mut block, provider_metadata);
            Some(block)
        }
        Content::ToolAddition { tool_name } => Some(serde_json::json!({
            "type": "tool_addition",
            "tool": {"type": "tool_reference", "name": tool_name},
        })),
        Content::Text {
            text,
            provider_metadata,
        } => {
            let mut block = serde_json::json!({ "type": "text", "text": text });
            if let Ok(Some(values)) = citations::text(provider_metadata) {
                let mut values = values.clone();
                for value in values.as_array_mut().into_iter().flatten() {
                    if let Some(fields) = value.as_object_mut() {
                        fields.remove("file_id");
                    }
                }
                block["citations"] = values;
            }
            apply_cache_control(&mut block, provider_metadata);
            Some(block)
        }
        Content::Reasoning {
            text,
            provider_metadata,
            ..
        } => render_reasoning_block(text, provider_metadata).or_else(|| {
            (dialect == MessagesDialect::Deepseek)
                .then(|| serde_json::json!({"type":"thinking", "thinking":text}))
        }),
        Content::ToolCall {
            id,
            name,
            arguments,
            provider_executed,
            dynamic,
            provider_metadata,
        } => {
            // A `dynamic` provider-executed MCP call that carries an Anthropic
            // `server_name` (the `mcp-tool-use` metadata marker) reproduces its
            // native `mcp_tool_use` block, restoring the load-bearing server id.
            // The AI SDK gates the same way on `providerOptions.anthropic.type ===
            // 'mcp-tool-use'` and warns/drops when the server name is missing; here
            // a dynamic call WITHOUT an Anthropic server name (e.g. one routed in
            // from an OpenAI `mcp_call`) simply degrades to a plain `tool_use`,
            // dropping the foreign server identity.
            // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/anthropic/src/convert-to-anthropic-messages-prompt.ts>
            if *dynamic
                && *provider_executed
                && let Some(server_name) = mcp_server_name(provider_metadata)
            {
                let mut block = serde_json::json!({
                    "type": "mcp_tool_use",
                    "id": id,
                    "name": name,
                    "input": mcp_tool_input(arguments),
                    "server_name": server_name,
                });
                apply_cache_control(&mut block, provider_metadata);
                return Some(block);
            }
            // Reproduce the server-tool block shape on the same wire: a
            // provider-executed call (e.g. web search) renders as
            // `server_tool_use`, a client call as `tool_use`. Both carry the
            // identical `{id, name, input}` payload — only the block type
            // differs.
            // <https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-search-tool>
            let block_type = if *provider_executed {
                "server_tool_use"
            } else {
                "tool_use"
            };
            let input: serde_json::Value =
                serde_json::from_str(arguments).unwrap_or(serde_json::json!({}));
            let mut block = serde_json::json!({
                "type": block_type, "id": id, "name": name, "input": input,
            });
            apply_cache_control(&mut block, provider_metadata);
            native_blocks::apply_extra(&mut block, provider_metadata);
            Some(block)
        }
        // A server tool result re-emits its native block in the assistant turn.
        Content::ToolResult {
            call_id,
            output,
            dynamic: false,
            provider_metadata,
            ..
        } if native_blocks::server_result_kind(provider_metadata).is_some() => {
            native_blocks::render_server_result(call_id, output, provider_metadata)
        }
        // A `dynamic` MCP tool result is part of the assistant turn — it follows
        // its `mcp_tool_use` call as an `mcp_tool_result` block (rather than a
        // request-side `tool_result`). A parsed block kept its raw MCP `content`
        // as JSON, which goes back unchanged. Any other output is the result of a
        // tool that ran elsewhere and renders as in the stream; dropping it would
        // leave the call without its result.
        Content::ToolResult {
            call_id,
            output,
            dynamic,
            provider_metadata,
            ..
        } if *dynamic => {
            let (value, is_error) = match output {
                ToolResultOutput::Json { value } => (value.clone(), false),
                ToolResultOutput::ErrorJson { value } => (value.clone(), true),
                other => server_tool_result_content(other),
            };
            let mut block = serde_json::json!({
                "type": "mcp_tool_result",
                "tool_use_id": call_id,
                "is_error": is_error,
                "content": value,
            });
            apply_cache_control(&mut block, provider_metadata);
            Some(block)
        }
        // Ordinary tool results are request-side only; not part of an assistant
        // reply (they ride a Tool-role message rendered by `render_message`).
        Content::ToolResult { .. } => None,
        // image/* -> an `image` block, everything else -> a `document` block.
        // Source is `{type:base64,media_type,data}` or `{type:url,url}`.
        // <https://docs.anthropic.com/en/docs/build-with-claude/vision>
        Content::File {
            media_type,
            data,
            filename,
            provider_metadata,
        } => {
            let source = match data {
                // Base64 sources carry only PDF, so plain text rides a `text`
                // source. Admission refuses plain text that is not UTF-8.
                // <https://platform.claude.com/docs/en/build-with-claude/citations>
                DataContent::Base64 { data } if media_type == "text/plain" => {
                    match text_from_base64(data) {
                        Some(text) => serde_json::json!({
                            "type": "text", "media_type": media_type, "data": text
                        }),
                        None => serde_json::json!({
                            "type": "base64", "media_type": media_type, "data": data
                        }),
                    }
                }
                DataContent::Base64 { data } => serde_json::json!({
                    "type": "base64", "media_type": media_type, "data": data
                }),
                // Anthropic's `url` source carries no media_type, so an
                // `image/png` + Url loses its subtype on a round-trip — the kind
                // (image vs document) is recovered from the block type on parse,
                // so modality detection still survives.
                DataContent::Url { url } => serde_json::json!({ "type": "url", "url": url }),
                // A Files API upload; the client sends the Files API beta
                // header, which the gateway forwards.
                // <https://platform.claude.com/docs/en/build-with-claude/files>
                DataContent::ProviderFile { id } => {
                    serde_json::json!({ "type": "file", "file_id": id })
                }
            };
            let block_type = if media_type.starts_with("image/") {
                "image"
            } else {
                "document"
            };
            let mut block = serde_json::json!({ "type": block_type, "source": source });
            // A document carries the filename as its `title`; admission
            // refuses a named image.
            if block_type == "document"
                && let (Some(filename), Some(fields)) = (filename, block.as_object_mut())
            {
                fields.insert("title".to_string(), filename.clone().into());
            }
            apply_cache_control(&mut block, provider_metadata);
            Some(block)
        }
        // Citations are not a per-block render: they are collected across the
        // whole reply and re-attached as a `server_tool_use` ↔
        // `web_search_tool_result` pair by `render_response` (see
        // `render_web_search_result_blocks`). Skip here.
        // Native video is refused by request/output admission before this
        // private block renderer can run; it has no Messages approximation.
        Content::ResponsesVideo { .. } | Content::Source { .. } => None,
        // The Anthropic Messages wire has no tool-approval handshake: it carries
        // no `mcp_approval_request` / `mcp_approval_response` block. The AI SDK's
        // Anthropic converter likewise drops a `tool-approval-response` part
        // (`continue`), so both approval parts are skipped here. A denied
        // execution still degrades to a plain `tool_result` string on the
        // request side (`render_tool_result_content` via `render_tool_result_output`).
        // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/anthropic/src/convert-to-anthropic-messages-prompt.ts>
        Content::ResponsesItem { .. }
        | Content::ToolApprovalRequest { .. }
        | Content::ToolApprovalResponse { .. } => None,
    }
}

/// Render one canonical [`ToolResultOutput`] into an Anthropic `tool_result`
/// block body: `(content, is_error)`. A multimodal [`ToolResultOutput::Content`]
/// becomes a block array (`text` + `image` blocks); every other variant becomes
/// a string. The error variants set `is_error: true`; `ErrorJson` is stringified
/// because the Anthropic wire's error body is a string, not structured JSON.
/// <https://docs.anthropic.com/en/docs/build-with-claude/tool-use#tool-result>
fn render_tool_result_content(output: &ToolResultOutput) -> (serde_json::Value, bool) {
    let is_error = output.is_error();
    let content = match output {
        ToolResultOutput::Content { value } => {
            let blocks: Vec<serde_json::Value> = value
                .iter()
                .filter_map(|p| match p {
                    ToolResultContentPart::ToolReference { tool_name } => {
                        Some(serde_json::json!({"type":"tool_reference","tool_name":tool_name}))
                    }
                    ToolResultContentPart::Text { text } => {
                        Some(serde_json::json!({ "type": "text", "text": text }))
                    }
                    // Anthropic `tool_result` content accepts only `text` and
                    // `image` blocks — there is no `document`/audio block inside a
                    // tool result. Emit an `image` block only for `image/*` media;
                    // skip any other media type rather than mislabeling, say, a
                    // PDF or audio clip as an image (which the API would reject or
                    // misinterpret).
                    // <https://docs.anthropic.com/en/docs/build-with-claude/tool-use#tool-result>
                    ToolResultContentPart::Media {
                        media_type, data, ..
                    } if media_type.starts_with("image/") => {
                        let source = match data {
                            DataContent::Base64 { data } => serde_json::json!({
                                "type": "base64", "media_type": media_type, "data": data
                            }),
                            DataContent::Url { url } => {
                                serde_json::json!({ "type": "url", "url": url })
                            }
                            DataContent::ProviderFile { id } => {
                                serde_json::json!({"type":"file","file_id":id})
                            }
                        };
                        Some(serde_json::json!({ "type": "image", "source": source }))
                    }
                    // Non-image media and provider file references have no
                    // tool_result block on the Anthropic wire; drop them.
                    ToolResultContentPart::FileId {
                        media_type: Some(media_type),
                        id,
                    } if media_type.starts_with("image/") => Some(
                        serde_json::json!({"type":"image","source":{"type":"file","file_id":id}}),
                    ),
                    ToolResultContentPart::Media { .. } | ToolResultContentPart::FileId { .. } => {
                        None
                    }
                })
                .collect();
            serde_json::Value::Array(blocks)
        }
        other => serde_json::Value::String(render_tool_result_output(other)),
    };
    (content, is_error)
}

fn render_message_with(m: &Message, dialect: MessagesDialect) -> serde_json::Value {
    // Canonical Tool-role messages become Anthropic user messages carrying
    // tool_result blocks.
    // <https://docs.anthropic.com/en/docs/build-with-claude/tool-use#tool-result>
    if m.role == Role::Tool {
        let blocks: Vec<serde_json::Value> = m
            .content
            .iter()
            .filter_map(|c| match c {
                Content::ToolResult {
                    call_id,
                    output,
                    provider_metadata,
                    ..
                } => {
                    let (content, is_error) = render_tool_result_content(output);
                    let mut block = serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": call_id,
                        "content": content,
                    });
                    // Only emit `is_error` when set — Anthropic treats its absence
                    // as `false`, so omitting it keeps non-error results clean.
                    if is_error {
                        block["is_error"] = serde_json::Value::Bool(true);
                    }
                    // Restore a `tool_result`-level `cache_control` breakpoint.
                    apply_cache_control(&mut block, provider_metadata);
                    native_blocks::apply_extra(&mut block, provider_metadata);
                    Some(block)
                }
                _ => None,
            })
            .collect();
        return serde_json::json!({ "role": "user", "content": blocks });
    }

    let role = match m.role {
        Role::Assistant => "assistant",
        // Mid-conversation system messages render as `role: "system"` entries so
        // the request is serialized faithfully; the upstream model (Opus 4.8+)
        // decides whether to honor them. Top-level system still rides the
        // out-of-band `system` field set in `render_request`.
        // <https://platform.claude.com/docs/en/build-with-claude/mid-conversation-system-messages>
        Role::System | Role::Developer => "system",
        Role::User => "user",
        Role::Tool => unreachable!("handled above"),
    };
    let blocks: Vec<serde_json::Value> = m
        .content
        .iter()
        .filter_map(|content| render_content_block_with(content, dialect))
        .collect();
    // No message-level `cache_control` is emitted: Anthropic rejects
    // `cache_control` as a sibling of `role`/`content`. A turn-level cache
    // breakpoint belongs on a content block, and the Vercel reference folds a
    // message's `cacheControl` onto its last content block rather than the
    // message object — so the per-block render above already covers caching.
    // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/anthropic/src/convert-to-anthropic-messages-prompt.ts>
    serde_json::json!({ "role": role, "content": blocks })
}

fn checked_fields(value: &serde_json::Value) -> Result<[Option<u64>; 7]> {
    use super::usage::{MAX_TOKENS, invalid, optional_number};
    if value.is_null() {
        return Ok([None; 7]);
    }
    if !value.is_object() {
        return Err(invalid());
    }
    if value
        .get("server_tool_use")
        .is_some_and(|value| !value.is_null() && !value.is_object())
    {
        return Err(invalid());
    }
    let counter = |name| {
        optional_number(value.get(name).filter(|value| !value.is_null())).ok_or_else(invalid)
    };
    let input = counter("input_tokens")?;
    let output = counter("output_tokens")?;
    let read = counter("cache_read_input_tokens")?;
    let write = counter("cache_creation_input_tokens")?;
    // Only the provider knows which cache entries were actually written.
    // https://platform.claude.com/docs/en/build-with-claude/prompt-caching#mixing-different-ttls
    let (short, long) = match value.get("cache_creation").filter(|v| !v.is_null()) {
        None => (None, None),
        Some(split) => {
            let count = |key: &str| {
                split
                    .get(key)
                    .and_then(super::usage::number)
                    .ok_or_else(invalid)
            };
            (
                Some(count("ephemeral_5m_input_tokens")?),
                Some(count("ephemeral_1h_input_tokens")?),
            )
        }
    };
    let search = optional_number(
        value
            .get("server_tool_use")
            .and_then(|s| s.get("web_search_requests"))
            .filter(|value| !value.is_null()),
    )
    .ok_or_else(invalid)?;
    // A delta can supply a split for an earlier aggregate. Check only the
    // lower bound and same-frame constraints here. The merged snapshot below
    // still requires an explicit aggregate and an exact partition.
    let split_total = short.zip(long).map(|(short, long)| short + long);
    if write
        .zip(split_total)
        .is_some_and(|(total, split)| total != split)
    {
        return Err(invalid());
    }
    let minimum_input = input
        .unwrap_or(0)
        .checked_add(read.unwrap_or(0))
        .and_then(|input| input.checked_add(write.or(split_total).unwrap_or(0)))
        .filter(|input| *input <= MAX_TOKENS)
        .ok_or_else(invalid)?;
    minimum_input
        .checked_add(output.unwrap_or(0))
        .filter(|total| *total <= MAX_TOKENS)
        .ok_or_else(invalid)?;
    Ok([input, output, read, write, search, short, long])
}

/// Check original delta evidence before cumulative snapshot merging.
pub fn delta_usage_consistent(value: &serde_json::Value) -> bool {
    checked_fields(value).is_ok()
}

fn usage_from_fields(values: [Option<u64>; 7], raw: serde_json::Value) -> Result<Option<Usage>> {
    use super::usage::{MAX_TOKENS, invalid};
    let [input, output, read, write, search, short, long] = values;
    // Validate after merging cumulative stream fields. An output-only delta
    // preserves the start's partition, an updated aggregate must still agree.
    let cache_creation = match (short, long) {
        (None, None) => None,
        (Some(ephemeral_5m_input_tokens), Some(ephemeral_1h_input_tokens)) => {
            let split = CacheCreation {
                ephemeral_5m_input_tokens,
                ephemeral_1h_input_tokens,
            };
            if !split.matches_total(write.ok_or_else(invalid)?) {
                return Err(invalid());
            }
            Some(split)
        }
        _ => return Err(invalid()),
    };
    let (Some(input), Some(output)) = (input, output) else {
        return Ok(None);
    };
    // Cache fields are Anthropic-specific; absent on providers that don't
    // implement prompt caching. Refs:
    // - <https://docs.anthropic.com/en/api/messages> → `usage` object
    // - <https://docs.anthropic.com/en/docs/build-with-claude/prompt-caching>
    //   → "Tracking cache performance"
    //
    // Wire vs SDK contract: Anthropic's `input_tokens` is the *uncached*
    // portion of the prompt (tokens after the last cache breakpoint) and
    // is reported **alongside** (not inclusive of) `cache_read_input_tokens`
    // / `cache_creation_input_tokens`. The prompt-caching guide documents
    // the relationship explicitly:
    //
    //     total_input_tokens
    //         = cache_read_input_tokens
    //         + cache_creation_input_tokens
    //         + input_tokens
    //
    // The canonical [`Usage::cache_read_tokens`] / [`Usage::cache_write_tokens`]
    // are documented as subsets of [`Usage::prompt_tokens`] — matching how
    // Chat Completions / Responses and Generate Content report cached prompt tokens.
    //
    // Without folding the cache buckets back into `prompt_tokens` here,
    // downstream billing layers that derive `no_cache = prompt_tokens -
    // cache_read - cache_write` would saturate to 0 on a cache-heavy
    // request and silently undercharge the uncached portion. Fold them
    // (saturating against `u64::MAX` so a malicious upstream can't
    // overflow the sum) so the canonical IR matches its own contract.
    let cache_read = read.unwrap_or(0);
    let cache_write = write.unwrap_or(0);
    // Anthropic reports provider-executed server-tool counts under
    // `usage.server_tool_use`. Web search is the only count today.
    // <https://docs.anthropic.com/en/api/messages> → `usage` object.
    let web_search_count = search.unwrap_or(0);
    let input = input
        .checked_add(cache_read)
        .ok_or_else(invalid)?
        .checked_add(cache_write)
        .filter(|input| *input <= MAX_TOKENS)
        .ok_or_else(invalid)?;
    input
        .checked_add(output)
        .filter(|total| *total <= MAX_TOKENS)
        .ok_or_else(invalid)?;
    Ok(Some(Usage {
        prompt_tokens: input,
        completion_tokens: output,
        reasoning_tokens: 0,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        cache_creation,
        web_search_count,
        origin: UsageOrigin::ProviderReported,
        raw: Some(Box::new(raw)),
    }))
}

pub(crate) fn checked_usage(value: Option<&serde_json::Value>) -> Result<Option<Usage>> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    usage_from_fields(checked_fields(value)?, value.clone())
}

#[cfg(test)]
fn parse_usage(value: &serde_json::Value) -> Option<Usage> {
    checked_usage(Some(value)).ok().flatten()
}

#[cfg(test)]
#[test]
fn parse_usage_retains_provider_payload_and_origin() {
    use crate::types::UsageOrigin;

    let raw = serde_json::json!({
        "input_tokens": 10,
        "output_tokens": 2,
        "cache_read_input_tokens": 7,
        "cache_creation_input_tokens": 3,
        "provider_extension": "retained"
    });

    let usage = parse_usage(&raw).expect("usage present");
    assert_eq!(usage.origin, UsageOrigin::ProviderReported);
    assert_eq!(usage.raw.as_deref(), Some(&raw));
}

// ===== streaming =====

/// Messages SSE decoder. Explicit state machine over the
/// `message_start` / `content_block_start` / `content_block_delta` /
/// `content_block_stop` / `message_delta` / `message_stop` / `ping` / `error`
/// event set.
#[derive(Default)]
struct MessagesStreamDecoder {
    citation_count: usize,
    block_thinking: HashMap<usize, String>,
    /// Open `server_tool_use` blocks, by wire index, accumulating their input.
    server_calls: HashMap<usize, ServerCall>,
    /// Open native client-tool blocks, by their wire index.
    block_tool_ids: HashMap<usize, String>,
    seen_tool_ids: HashSet<String>,
    /// Client tool calls that have received no input so far.
    tools_without_input: HashSet<String>,
    last_block_index: Option<usize>,
    last_tool_stop: Option<String>,
    tool_terminal: Option<ToolMessageEnd>,
    /// per content-block index → its canonical kind, so `content_block_stop`
    /// can emit the matching [`StreamPart::TextEnd`] / [`StreamPart::ReasoningEnd`]
    /// for the block that just closed. Tool indices stay recorded after close
    /// so a later start cannot replace their association.
    block_kinds: HashMap<usize, BlockKind>,
    /// per content-block index → the thinking block's `signature`, accumulated
    /// from its terminal `signature_delta` so `content_block_stop` can attach it
    /// to the emitted [`StreamPart::ReasoningEnd`] (reasoning continuity — without
    /// it a replayed thinking block is unsigned and Anthropic rejects it).
    block_signatures: HashMap<usize, String>,
    /// The last `replayed` value reported on a content delta.
    replayed: Option<bool>,
    /// Exact provider usage object from `message_start`, retained separately
    /// so the final raw evidence can include both lifecycle fragments.
    initial_usage_raw: Option<Box<serde_json::Value>>,
    usage: Usage,
    usage_available: bool,
    usage_failed: bool,
    usage_snapshots: super::usage::Snapshots,
}

/// A streamed `server_tool_use` block: its input arrives as `input_json_delta`
/// fragments and the whole call is emitted when the block closes.
struct ServerCall {
    id: String,
    name: String,
    input: String,
    provider_metadata: ProviderMetadata,
}

/// Carry a Messages `container` as response-level stream metadata.
fn container_part(container: &serde_json::Value) -> StreamPart {
    let mut provider_metadata = ProviderMetadata::new();
    set_provider_metadata(
        &mut provider_metadata,
        PROVIDER_ID_ANTHROPIC,
        native_blocks::CONTAINER,
        container.clone(),
    );
    StreamPart::ResponseMetadata { provider_metadata }
}

enum ToolMessageEnd {
    Open,
    Reason(FinishReason),
    Stopped(FinishReason),
}

#[derive(Clone, Copy, PartialEq)]
enum BlockKind {
    Text,
    Thinking,
    ToolUse,
    ServerToolUse,
    /// A whole server tool result, emitted on its start frame.
    ServerToolResult,
}

impl MessagesStreamDecoder {
    fn reported_usage(&self) -> Option<Usage> {
        self.usage_available.then(|| self.usage.clone())
    }

    fn observe_usage(&mut self, value: &serde_json::Value, start: bool) -> Result<()> {
        let result = (|| {
            let fields = checked_fields(value)?;
            self.usage_snapshots.observe(fields, false)?;
            let raw = if start {
                self.initial_usage_raw = Some(Box::new(value.clone()));
                value.clone()
            } else {
                let mut raw = serde_json::Map::new();
                if let Some(initial) = self.initial_usage_raw.as_deref() {
                    raw.insert("message_start".into(), initial.clone());
                }
                raw.insert("message_delta".into(), value.clone());
                serde_json::Value::Object(raw)
            };
            self.usage_available = false;
            if let Some(usage) = usage_from_fields(self.usage_snapshots.values, raw)? {
                self.usage = usage;
                self.usage_available = true;
            }
            Ok(())
        })();
        if result.is_err() {
            self.usage_failed = true;
            self.usage_available = false;
            self.tool_terminal = None;
        }
        result
    }
}

impl StreamDecoder for MessagesStreamDecoder {
    fn presentation_tail(&self) -> Vec<StreamPart> {
        let Some(ToolMessageEnd::Stopped(reason)) = &self.tool_terminal else {
            return Vec::new();
        };
        let mut parts = Vec::new();
        if let Some(id) = &self.last_tool_stop {
            parts.extend(self.tool_end(id, messages_tools_complete(reason)));
        }
        parts.push(StreamPart::Finish {
            reason: reason.clone(),
        });
        parts
    }

    fn decode(&mut self, event: &SseEvent) -> Result<Vec<StreamPart>> {
        if self.usage_failed {
            return Err(super::usage::invalid());
        }
        let event_name = event.event.as_deref().unwrap_or_default();
        // ping / unknown events are intentionally ignored — never errors (#422).
        if event_name == "ping" || event.data.trim().is_empty() {
            return Ok(Vec::new());
        }
        if matches!(self.tool_terminal, Some(ToolMessageEnd::Stopped(_))) && event_name != "error" {
            return Err(invalid_tool_stream(
                "Messages stream continued after message_stop",
            ));
        }
        if matches!(self.tool_terminal, Some(ToolMessageEnd::Reason(_)))
            && matches!(
                event_name,
                "content_block_start" | "content_block_delta" | "content_block_stop"
            )
        {
            return Err(invalid_tool_stream(
                "Messages content continued after its stop reason",
            ));
        }
        let tool_frame = self.tool_terminal.is_some()
            && matches!(
                event_name,
                "content_block_start"
                    | "content_block_delta"
                    | "content_block_stop"
                    | "message_delta"
                    | "message_stop"
            );
        let json: serde_json::Value =
            match serde_json::from_str::<serde_json::Value>(event.data.trim()) {
                Ok(v) if !tool_frame || v["type"].as_str() == Some(event_name) => v,
                _ if tool_frame => {
                    return Err(invalid_tool_stream("invalid Messages tool stream event"));
                }
                Ok(v) => v,
                Err(_) => return Ok(Vec::new()),
            };

        let mut parts = Vec::new();
        match event_name {
            "message_start" => {
                // `message_start` fires exactly once and carries the message
                // id (`msg_...`); surface it for observability. Spec:
                // <https://docs.anthropic.com/en/api/messages-streaming>
                if let Some(id) = json
                    .get("message")
                    .and_then(|m| m.get("id"))
                    .and_then(|i| i.as_str())
                    .filter(|s| !s.is_empty())
                {
                    parts.push(StreamPart::ResponseStarted {
                        id: id.to_string(),
                        source_protocol: ApiProtocol::Messages,
                    });
                }
                // Messages emits the prompt-cache stats on the start frame,
                // so capture them now and propagate via the terminal Usage
                // part.
                if let Some(usage) = json.get("message").and_then(|m| m.get("usage")) {
                    self.observe_usage(usage, true)?;
                    if let Some(usage) = self.reported_usage() {
                        parts.push(StreamPart::Usage { usage });
                    }
                }
                if let Some(container) = json["message"]
                    .get("container")
                    .filter(|container| !container.is_null())
                {
                    parts.push(container_part(container));
                }
            }
            "content_block_start" => {
                let wire_index = messages_block_index(&json);
                let index = wire_index.unwrap_or(0);
                let block = json.get("content_block");
                self.last_block_index = Some(index);
                if let Some(id) = self.last_tool_stop.take() {
                    parts.extend(self.tool_end(&id, true));
                }
                if self.block_kinds.get(&index) == Some(&BlockKind::ToolUse) {
                    return Err(invalid_tool_stream("Messages tool block index was reused"));
                }
                // A streamed `web_search_tool_result` block carries its full
                // `content[]` result array up-front on the start frame (it is
                // not chunked), so lift each hit into a whole `StreamPart::Source`
                // here. Inline citations retain their text-block linkage through
                // the separately validated citations_delta path.
                // <https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-search-tool>
                if let Some(block) = block
                    && block.get("type").and_then(|t| t.as_str()) == Some("web_search_tool_result")
                {
                    let mut idx = 0usize;
                    for content in parse_messages_block_sources(block, &mut idx) {
                        if let Content::Source {
                            source,
                            provider_metadata,
                        } = content
                        {
                            parts.push(StreamPart::Source {
                                source,
                                provider_metadata,
                            });
                        }
                    }
                    return Ok(parts);
                }
                // Provider-executed arguments never become client call deltas:
                // a `server_tool_use` is emitted whole when its block closes and
                // a server tool result whole on its start frame. Web search calls
                // and results still surface as sources. Streamed native MCP calls
                // and results have no complete canonical projection.
                // <https://platform.claude.com/docs/en/agents-and-tools/mcp-connector>
                let kind = match block.and_then(|b| b.get("type")).and_then(|t| t.as_str()) {
                    Some("thinking") | Some("redacted_thinking") => BlockKind::Thinking,
                    Some("tool_use") => BlockKind::ToolUse,
                    Some("server_tool_use" | "mcp_tool_use") => BlockKind::ServerToolUse,
                    Some(kind) if native_blocks::is_server_result(kind) => {
                        BlockKind::ServerToolResult
                    }
                    _ => BlockKind::Text,
                };
                if kind == BlockKind::ToolUse
                    && (json["type"].as_str() != Some(event_name)
                        || wire_index.is_none()
                        || self.block_kinds.contains_key(&index))
                {
                    return Err(invalid_tool_stream(
                        "invalid Messages tool block start or reused index",
                    ));
                }
                self.block_kinds.insert(index, kind);
                match kind {
                    // Text / thinking blocks carry an explicit lifecycle on this
                    // wire; surface the open as a canonical start marker so a
                    // framing client encoder reopens a fresh block (the
                    // merged-block fix). The block id is Anthropic's numeric
                    // index rendered as a string.
                    BlockKind::Text => parts.push(StreamPart::TextStart {
                        id: index.to_string(),
                    }),
                    BlockKind::Thinking => {
                        parts.push(StreamPart::ReasoningStart {
                            id: index.to_string(),
                            source_protocol: Some(ApiProtocol::Messages),
                        });
                        if let Some(block) = block.filter(|block| block["type"] == "thinking") {
                            let text = block["thinking"].as_str().unwrap_or_default();
                            self.block_thinking.insert(index, text.to_owned());
                            if !text.is_empty() {
                                parts.push(StreamPart::ReasoningDelta {
                                    text: text.to_owned(),
                                    source_kind: None,
                                });
                            }
                        }
                    }
                    BlockKind::ServerToolResult => {
                        let result = block
                            .and_then(native_blocks::parse_server_result)
                            .and_then(|content| match content {
                                Content::ToolResult {
                                    call_id,
                                    tool_name,
                                    output,
                                    provider_metadata,
                                    ..
                                } => Some(StreamPart::ServerToolResult {
                                    call_id,
                                    tool_name,
                                    output,
                                    dynamic: false,
                                    provider_metadata,
                                }),
                                _ => None,
                            })
                            .ok_or_else(|| {
                                invalid_tool_stream("invalid Messages server tool result block")
                            })?;
                        parts.push(result);
                    }
                    BlockKind::ServerToolUse => {
                        if let Some(block) = block.filter(|block| {
                            block["type"] == "server_tool_use" && block["name"] != "web_search"
                        }) {
                            let required = |key: &str| {
                                block[key]
                                    .as_str()
                                    .filter(|value| !value.is_empty())
                                    .map(str::to_owned)
                                    .ok_or_else(|| {
                                        invalid_tool_stream(
                                            "Messages server tool block has no identity",
                                        )
                                    })
                            };
                            let input = match block.get("input") {
                                Some(serde_json::Value::Object(input)) if !input.is_empty() => {
                                    serde_json::Value::Object(input.clone()).to_string()
                                }
                                _ => String::new(),
                            };
                            self.server_calls.insert(
                                index,
                                ServerCall {
                                    id: required("id")?,
                                    name: required("name")?,
                                    input,
                                    provider_metadata: tool_block_metadata(
                                        block,
                                        &native_blocks::TOOL_USE_FIELDS,
                                    ),
                                },
                            );
                        }
                    }
                    BlockKind::ToolUse => {
                        let tool_id = block
                            .and_then(|b| b.get("id"))
                            .and_then(|id| id.as_str())
                            .filter(|id| !id.is_empty())
                            .ok_or_else(|| {
                                invalid_tool_stream("Messages tool block has no call ID")
                            })?;
                        let name = block
                            .and_then(|b| b.get("name"))
                            .and_then(|n| n.as_str())
                            .filter(|name| !name.is_empty())
                            .ok_or_else(|| {
                                invalid_tool_stream("Messages tool block has no name")
                            })?;
                        let arguments = match block.and_then(|b| b.get("input")) {
                            None => String::new(),
                            Some(serde_json::Value::Object(input)) if input.is_empty() => {
                                String::new()
                            }
                            Some(input @ serde_json::Value::Object(_)) => input.to_string(),
                            Some(_) => {
                                return Err(invalid_tool_stream(
                                    "Messages tool input is not an object",
                                ));
                            }
                        };
                        if !self.seen_tool_ids.insert(tool_id.to_owned()) {
                            return Err(invalid_tool_stream("duplicate Messages tool call ID"));
                        }
                        self.block_tool_ids.insert(index, tool_id.to_owned());
                        if arguments.is_empty() {
                            self.tools_without_input.insert(tool_id.to_owned());
                        }
                        if self.tool_terminal.is_none() {
                            self.tool_terminal = Some(ToolMessageEnd::Open);
                            if let Some(usage) = self.reported_usage() {
                                parts.push(StreamPart::Usage { usage });
                            }
                        }
                        parts.push(StreamPart::ToolCallDelta {
                            id: tool_id.to_owned(),
                            name: Some(name.to_owned()),
                            arguments,
                            provider_metadata: block
                                .map(|block| {
                                    tool_block_metadata(block, &native_blocks::TOOL_USE_FIELDS)
                                })
                                .unwrap_or_default(),
                        });
                    }
                }
            }
            "content_block_delta" => {
                let index = json.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                let delta = json.get("delta");
                if let Some(replayed) = json.get("replayed").and_then(|r| r.as_bool())
                    && self.replayed.replace(replayed) != Some(replayed)
                {
                    parts.push(StreamPart::MessagesResumption {
                        mark: MessagesResumptionMark::Replayed { replayed },
                    });
                }
                match delta.and_then(|d| d.get("type")).and_then(|t| t.as_str()) {
                    Some("citations_delta") => {
                        let index = messages_block_index(&json)
                            .ok_or_else(|| invalid_tool_stream("citation missing block index"))?;
                        if !matches!(self.block_kinds.get(&index), Some(BlockKind::Text)) {
                            return Err(invalid_tool_stream("citation has no open text block"));
                        }
                        let citation = delta
                            .and_then(|delta| delta.get("citation"))
                            .ok_or_else(|| invalid_tool_stream("citation missing location"))?;
                        parts.push(citations::part(index, citation, self.citation_count)?);
                        self.citation_count += 1;
                    }
                    Some("text_delta") => {
                        if let Some(text) =
                            delta.and_then(|d| d.get("text")).and_then(|t| t.as_str())
                        {
                            parts.push(StreamPart::TextDelta {
                                text: text.to_string(),
                            });
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(text) = delta
                            .and_then(|d| d.get("thinking"))
                            .and_then(|t| t.as_str())
                        {
                            if let Some(accumulated) = self.block_thinking.get_mut(&index) {
                                accumulated.push_str(text);
                            }
                            parts.push(StreamPart::ReasoningDelta {
                                text: text.to_string(),
                                source_kind: None,
                            });
                        }
                    }
                    Some("input_json_delta") => {
                        let wire_index = messages_block_index(&json);
                        if wire_index.and_then(|index| self.block_kinds.get(&index))
                            == Some(&BlockKind::ServerToolUse)
                        {
                            if let Some(call) =
                                wire_index.and_then(|index| self.server_calls.get_mut(&index))
                                && let Some(fragment) = delta
                                    .and_then(|d| d.get("partial_json"))
                                    .and_then(|v| v.as_str())
                            {
                                call.input.push_str(fragment);
                            }
                            return Ok(parts);
                        }
                        let id = wire_index
                            .and_then(|index| self.block_tool_ids.get(&index))
                            .ok_or_else(|| {
                                invalid_tool_stream("Messages tool delta has no open block")
                            })?;
                        let arguments = delta
                            .and_then(|d| d.get("partial_json"))
                            .and_then(|v| v.as_str())
                            .ok_or_else(|| {
                                invalid_tool_stream("Messages tool delta has no arguments")
                            })?;
                        if !arguments.is_empty() {
                            self.tools_without_input.remove(id);
                        }
                        parts.push(StreamPart::ToolCallDelta {
                            id: id.clone(),
                            name: None,
                            arguments: arguments.to_owned(),
                            provider_metadata: Default::default(),
                        });
                    }
                    Some("signature_delta") => {
                        // The thinking block's continuity signature, emitted just
                        // before its `content_block_stop`. Stash it per-index so
                        // the `ReasoningEnd` for this block can carry it; it does
                        // not map to a delta part of its own.
                        if let Some(sig) = delta
                            .and_then(|d| d.get("signature"))
                            .and_then(|s| s.as_str())
                        {
                            self.block_signatures.insert(index, sig.to_string());
                        }
                    }
                    // any other delta type: ignore, do not error
                    _ => {}
                }
            }
            "content_block_stop" => {
                // A final tool block can be cut off by the turn's stop
                // reason. Earlier block stops are independent boundaries.
                let index = json.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                // The turn paused inside this block. A resuming request replays
                // it, so its partial form is display output and never a
                // finished reasoning block or tool call.
                let incomplete = json["incomplete"] == true;
                let kind = self.block_kinds.get(&index).copied();
                if incomplete && matches!(kind, Some(BlockKind::Text | BlockKind::Thinking)) {
                    parts.push(StreamPart::MessagesResumption {
                        mark: MessagesResumptionMark::Incomplete,
                    });
                }
                match kind {
                    Some(BlockKind::Text) => parts.push(StreamPart::TextEnd {
                        id: index.to_string(),
                    }),
                    Some(BlockKind::Thinking) => {
                        let signature = self.block_signatures.remove(&index);
                        let text = self.block_thinking.remove(&index);
                        let native = text
                            .filter(|_| {
                                !incomplete && signature.as_ref().is_none_or(String::is_empty)
                            })
                            .map(|text| {
                                NativeReasoning::Messages(
                                    serde_json::json!({"type":"thinking","thinking":text}),
                                )
                            });
                        parts.push(StreamPart::ReasoningEnd {
                            id: index.to_string(),
                            signature,
                            native,
                        });
                    }
                    Some(BlockKind::ToolUse) => {
                        let id = messages_block_index(&json)
                            .and_then(|index| self.block_tool_ids.remove(&index))
                            .ok_or_else(|| {
                                invalid_tool_stream("Messages tool block stop has no open block")
                            })?;
                        if incomplete {
                            parts.extend(self.tool_end(&id, false));
                        } else if self.last_block_index == Some(index) {
                            self.last_tool_stop = Some(id);
                        } else {
                            parts.extend(self.tool_end(&id, true));
                        }
                    }
                    Some(BlockKind::ServerToolUse) => {
                        if let Some(call) = self.server_calls.remove(&index).filter(|_| !incomplete)
                        {
                            parts.push(StreamPart::ServerToolCall {
                                id: call.id,
                                name: call.name,
                                arguments: if call.input.is_empty() {
                                    "{}".into()
                                } else {
                                    call.input
                                },
                                server_name: None,
                                dynamic: false,
                                provider_metadata: call.provider_metadata,
                            });
                        }
                    }
                    _ => {}
                }
            }
            "message_delta" => {
                if let Some(container) = json["delta"]
                    .get("container")
                    .filter(|container| !container.is_null())
                {
                    parts.push(container_part(container));
                }
                let reason = json["delta"]
                    .get("stop_reason")
                    .and_then(|s| s.as_str())
                    .and_then(stop_reason_to_finish);
                let mut provider_metadata = ProviderMetadata::new();
                stash_native_stop(&mut provider_metadata, &json["delta"], reason.as_ref());
                if !provider_metadata.is_empty() {
                    parts.push(StreamPart::ResponseMetadata { provider_metadata });
                }
                // `message_delta.usage` carries the cumulative final counts
                // (<https://docs.anthropic.com/en/api/messages-streaming>).
                // Messages emits its wire-level `input_tokens` (the
                // *uncached* portion, per
                // <https://docs.anthropic.com/en/docs/build-with-claude/prompt-caching>)
                // alongside the cache buckets; the canonical
                // [`Usage::prompt_tokens`] is inclusive of those buckets
                // (matches `parse_usage` above). Back out the prior exclusive
                // input from the inclusive total so a delta that only
                // refreshes a subset of fields still recomputes
                // `prompt_tokens` consistently.
                if let Some(u) = json.get("usage") {
                    self.observe_usage(u, false)?;
                    let final_delta = json
                        .get("delta")
                        .and_then(|delta| delta.get("stop_reason"))
                        .is_some_and(|value| !value.is_null());
                    let final_output = u
                        .get("output_tokens")
                        .and_then(super::usage::number)
                        .is_some();
                    if (!final_delta || final_output)
                        && let Some(usage) = self.reported_usage()
                    {
                        parts.push(StreamPart::Usage { usage });
                    }
                }
                if let Some(reason) = reason {
                    let final_output = json
                        .get("usage")
                        .and_then(|usage| usage.get("output_tokens"))
                        .and_then(super::usage::number)
                        .is_some();
                    if self.usage_snapshots.reported() && (!final_output || !self.usage_available) {
                        self.usage_available = false;
                        parts.push(StreamPart::UsageUnavailable);
                    }
                    match self.tool_terminal {
                        None => {
                            self.tool_terminal = Some(ToolMessageEnd::Reason(reason));
                        }
                        Some(ToolMessageEnd::Open) if self.block_tool_ids.is_empty() => {
                            self.tool_terminal = Some(ToolMessageEnd::Reason(reason));
                        }
                        _ => {
                            return Err(invalid_tool_stream(
                                "Messages stream has a premature or repeated stop reason",
                            ));
                        }
                    }
                }
            }
            "message_stop" => match self.tool_terminal.take() {
                Some(ToolMessageEnd::Reason(reason)) => {
                    self.tool_terminal = Some(ToolMessageEnd::Stopped(reason));
                }
                _ => {
                    return Err(invalid_tool_stream(
                        "Messages stream stopped without its stop reason",
                    ));
                }
            },
            "error" => {
                // A later error revokes any held completion, including one
                // observed before EOF after message_stop.
                self.tool_terminal = None;
                // Mid-stream error — derive the HTTP status from Anthropic's
                // `error.type` so 4xx upstream errors pass through to the
                // caller (instead of always 502'ing and triggering fallback
                // retries). Spec: <https://docs.anthropic.com/en/api/errors>.
                let error_obj = json.get("error");
                let err_type = error_obj
                    .and_then(|e| e.get("type"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("");
                let msg = error_obj
                    .and_then(|e| e.get("message"))
                    .and_then(|m| m.as_str())
                    .unwrap_or("anthropic stream error");
                return Err(ModelError::Provider {
                    status: messages_error_status(err_type),
                    message: msg.to_string(),
                });
            }
            // genuinely unknown event name — forward-compatible: ignore
            _ => {}
        }
        Ok(parts)
    }

    fn finish(&mut self) -> Result<Vec<StreamPart>> {
        if self.usage_failed {
            return Err(super::usage::invalid());
        }
        let parts = self.presentation_tail();
        self.tool_terminal = None;
        self.last_tool_stop = None;
        if parts.is_empty() {
            Err(invalid_tool_stream(
                "Messages stream ended without message_stop",
            ))
        } else {
            Ok(parts)
        }
    }
}

impl MessagesStreamDecoder {
    /// Close a client tool call. A finished one that received no input takes
    /// none, which only the block's own empty `input` said so far.
    fn tool_end(&self, id: &str, complete: bool) -> impl Iterator<Item = StreamPart> {
        (complete && self.tools_without_input.contains(id))
            .then(|| StreamPart::ToolCallDelta {
                id: id.to_owned(),
                name: None,
                arguments: NO_ARGUMENTS.into(),
                provider_metadata: Default::default(),
            })
            .into_iter()
            .chain([StreamPart::ToolCallEnd {
                id: id.to_owned(),
                boundary: ToolCallBoundary::MessagesBlock { complete },
            }])
    }
}

fn messages_tools_complete(reason: &FinishReason) -> bool {
    matches!(reason, FinishReason::Stop | FinishReason::ToolCalls)
}

fn messages_block_index(value: &serde_json::Value) -> Option<usize> {
    value
        .get("index")
        .and_then(serde_json::Value::as_u64)
        .and_then(|index| usize::try_from(index).ok())
}

/// Messages SSE encoder. Emits the full event envelope: `message_start`,
/// per-block `content_block_start` / `_delta` / `_stop`, `message_delta`,
/// `message_stop`.
///
/// Block transitions: Anthropic's `content_block_*` events are typed. The
/// encoder tracks the **kind** of the currently open emitted block and closes it
/// before opening a new block of a different kind. Same-kind consecutive deltas
/// reuse the open block. Reasoning is buffered separately until an Anthropic
/// signature proves it is safe to emit as a sealed `thinking` block.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EncoderBlockKind {
    Text,
    ToolUse,
}

/// The `input` of an `mcp_tool_use` block, which the wire defines as an object.
/// A model can write something else, for example `null` for a tool without
/// parameters. Such arguments become an empty object.
fn mcp_tool_input(arguments: &str) -> serde_json::Map<String, serde_json::Value> {
    serde_json::from_str(arguments).unwrap_or_default()
}

/// Map a router tool-result output to an Anthropic `mcp_tool_result`
/// `content` value (an array of content blocks) plus the `is_error` flag.
fn server_tool_result_content(output: &ToolResultOutput) -> (serde_json::Value, bool) {
    match output {
        ToolResultOutput::Text { value } => (
            serde_json::json!([{ "type": "text", "text": value }]),
            false,
        ),
        ToolResultOutput::ErrorText { value } => {
            (serde_json::json!([{ "type": "text", "text": value }]), true)
        }
        // `mcp_tool_result.content` must be a string or an array of content
        // blocks — a non-text MCP result (a raw JSON body) is wrapped in a text
        // block rather than passed through as a bare object.
        ToolResultOutput::Json { value } => (
            serde_json::json!([{ "type": "text", "text": value.to_string() }]),
            false,
        ),
        ToolResultOutput::ErrorJson { value } => (
            serde_json::json!([{ "type": "text", "text": value.to_string() }]),
            true,
        ),
        ToolResultOutput::Content { value } => {
            let parts: Vec<serde_json::Value> = value
                .iter()
                .filter_map(|p| match p {
                    ToolResultContentPart::Text { text } => {
                        Some(serde_json::json!({ "type": "text", "text": text }))
                    }
                    _ => None,
                })
                .collect();
            (serde_json::Value::Array(parts), false)
        }
        ToolResultOutput::ExecutionDenied { reason } => (
            serde_json::json!([{
                "type": "text",
                "text": format!("execution denied: {}", reason.as_deref().unwrap_or("")),
            }]),
            true,
        ),
    }
}

struct MessagesStreamEncoder {
    dialect: MessagesDialect,
    request_id: String,
    model: String,
    started: bool,
    block_open: bool,
    /// The kind of the currently open block, used to detect transitions.
    /// Meaningful only when `block_open == true`.
    block_kind: Option<EncoderBlockKind>,
    block_index: usize,
    text_id: Option<String>,
    /// `web_search_result` entries buffered from streamed `StreamPart::Source`
    /// parts, flushed as one collapsed `server_tool_use` ↔
    /// `web_search_tool_result` pair (see `flush_pending_sources`). Buffered
    /// rather than emitted per-source so the streamed wire matches the
    /// non-streaming render (one block) and stays a valid pair.
    pending_sources: Vec<serde_json::Value>,
    /// Reasoning text is buffered until its terminal signature arrives. Claude
    /// Code replays `thinking` blocks into follow-up requests, and Anthropic
    /// rejects any block that is not signed by Anthropic. Non-Anthropic
    /// reasoning has no valid signature, so it must not be exposed as a
    /// `thinking` block on this wire.
    ///
    /// Each run of deltas keeps the `replayed` value it arrived with.
    pending_reasoning: Option<Vec<(Option<bool>, String)>>,
    pending_usage: Option<Usage>,
    usage_unavailable: bool,
    tool_tail: DeferredToolTail,
    /// Native response fields of a Messages upstream (the code-execution
    /// `container` and the stop fields), emitted on the terminal
    /// `message_delta` where Anthropic reports them.
    pending_native: serde_json::Map<String, serde_json::Value>,
    /// The `replayed` value of the text and thinking deltas being encoded.
    replayed: Option<bool>,
    /// The next block end closes a block the turn paused in.
    incomplete: bool,
}

/// Messages emits serial content blocks. Release the ready prefix in source
/// order and hold only the suffix behind the earliest unresolved call.
#[derive(Default)]
struct DeferredToolTail {
    parts: VecDeque<StreamPart>,
    calls: HashMap<String, DeferredToolCall>,
    bytes: usize,
}

struct DeferredToolCall {
    /// Taken when its block has been emitted or discarded.
    arguments: Option<String>,
    complete: Option<bool>,
}

const MAX_DEFERRED_TOOL_PARTS: usize = 16_384;

impl DeferredToolTail {
    fn push(&mut self, part: &StreamPart) -> Result<()> {
        // Bound retained data and per-part overhead.
        let bytes = serde_json::to_vec(part)
            .map_err(|_| invalid_tool_stream("cannot measure Messages tool stream"))?
            .len();
        self.bytes = self.bytes.saturating_add(bytes);
        if self.bytes > crate::conversion::wire::DEFAULT_JSON_LIMIT
            || self.parts.len() >= MAX_DEFERRED_TOOL_PARTS
        {
            return Err(invalid_tool_stream(
                "Messages tool stream exceeds its buffer limit",
            ));
        }
        let mut queued = part.clone();
        if let StreamPart::ToolCallDelta {
            id,
            name,
            arguments,
            ..
        } = &mut queued
        {
            if name.as_deref().is_some_and(|name| !name.is_empty()) {
                if id.is_empty() || self.calls.contains_key(id) {
                    return Err(invalid_tool_stream(
                        "Messages tool call has a missing or duplicate ID",
                    ));
                }
                self.calls.insert(
                    id.clone(),
                    DeferredToolCall {
                        arguments: Some(std::mem::take(arguments)),
                        complete: None,
                    },
                );
            } else {
                let Some(call) = self
                    .calls
                    .get_mut(id)
                    .filter(|call| call.complete.is_none())
                else {
                    return Err(invalid_tool_stream(
                        "Messages tool arguments have no open call",
                    ));
                };
                let Some(accumulated) = call.arguments.as_mut() else {
                    return Err(invalid_tool_stream(
                        "Messages tool arguments followed block completion",
                    ));
                };
                accumulated.push_str(arguments);
                return Ok(());
            }
        }
        self.parts.push_back(queued);
        Ok(())
    }

    fn end(&mut self, id: &str, boundary: &ToolCallBoundary) -> Result<()> {
        let complete = match boundary {
            ToolCallBoundary::Arguments => return Ok(()),
            ToolCallBoundary::ResponsesItem {
                status,
                terminal_only,
            } => {
                if *terminal_only
                    && self
                        .calls
                        .get(id)
                        .is_some_and(|call| call.complete.is_some())
                {
                    return Ok(());
                }
                if status.is_none() && *terminal_only {
                    // A terminal snapshot may omit its optional item status.
                    // The enclosing response still decides this pending call.
                    if !self.calls.contains_key(id) {
                        return Err(invalid_tool_stream("Messages tool end has no open call"));
                    }
                    return Ok(());
                }
                status.as_deref().is_none_or(|status| status == "completed")
            }
            ToolCallBoundary::MessagesBlock { complete } | ToolCallBoundary::Turn { complete } => {
                *complete
            }
        };
        let call = self
            .calls
            .get_mut(id)
            .filter(|call| call.complete.is_none())
            .ok_or_else(|| invalid_tool_stream("Messages tool end has no open call"))?;
        call.complete = Some(complete);
        Ok(())
    }

    fn pop_ready(&mut self, terminal: Option<bool>) -> Result<Option<StreamPart>> {
        while let Some(part) = self.parts.front_mut() {
            if let StreamPart::ToolCallDelta { id, arguments, .. } = part {
                let call = self.calls.get_mut(id).ok_or_else(|| {
                    invalid_tool_stream("Messages tool block has no buffered call")
                })?;
                let Some(complete) = call.complete.or(terminal) else {
                    return Ok(None);
                };
                let accumulated = call
                    .arguments
                    .take()
                    .ok_or_else(|| invalid_tool_stream("Messages tool block already consumed"))?;
                if !complete {
                    self.parts.pop_front();
                    continue;
                }
                if !accumulated.is_empty()
                    && serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(
                        &accumulated,
                    )
                    .is_err()
                {
                    return Err(invalid_tool_stream(
                        "Messages tool arguments are not a JSON object",
                    ));
                }
                *arguments = accumulated;
            }
            return Ok(self.parts.pop_front());
        }
        self.bytes = 0;
        Ok(None)
    }
}

fn invalid_tool_stream(message: &str) -> ModelError {
    ModelError::InvalidResponse {
        message: message.into(),
        usage: None,
    }
}

impl MessagesStreamEncoder {
    fn ev(name: &str, data: serde_json::Value) -> SseFrame {
        SseFrame::Event {
            event: Some(name.to_string()),
            data: data.to_string(),
        }
    }

    fn ensure_started(&mut self, frames: &mut Vec<SseFrame>) {
        if !self.started {
            self.started = true;
            frames.push(Self::ev(
                "message_start",
                serde_json::json!({
                    "type": "message_start",
                    "message": {
                        "id": self.request_id,
                        "type": "message",
                        "role": "assistant",
                        "model": self.model,
                        "content": [],
                        "stop_reason": null,
                        "stop_sequence": null,
                        "usage": { "input_tokens": 0, "output_tokens": 0 },
                    }
                }),
            ));
        }
    }

    /// A delta of the open block, with the `replayed` value it arrived with.
    fn delta(&self, replayed: Option<bool>, delta: serde_json::Value) -> SseFrame {
        let mut data = serde_json::json!({
            "type": "content_block_delta",
            "index": self.block_index,
            "delta": delta,
        });
        if let Some(replayed) = replayed {
            data["replayed"] = replayed.into();
        }
        Self::ev("content_block_delta", data)
    }

    /// The stop of the current block, marked when the turn paused inside it.
    fn block_stop(&mut self) -> SseFrame {
        let mut data = serde_json::json!({
            "type": "content_block_stop",
            "index": self.block_index,
        });
        if std::mem::take(&mut self.incomplete) {
            data["incomplete"] = true.into();
        }
        Self::ev("content_block_stop", data)
    }

    fn close_block(&mut self, frames: &mut Vec<SseFrame>) {
        if self.block_open {
            frames.push(self.block_stop());
            self.block_open = false;
            self.block_kind = None;
            self.text_id = None;
            self.block_index += 1;
        }
    }

    /// Flush any buffered streamed citations as one collapsed
    /// `server_tool_use` ↔ `web_search_tool_result` pair. `StreamPart` carries
    /// no provider-executed flag, so the stream never reconstructs the
    /// originating call — the pair is always synthesized (both blocks sharing
    /// one synthetic `tool_use_id`) so a client echoing the turn into a
    /// follow-up request does not see an orphan result block
    /// (`invalid_request_error`). Each block opens and closes as a whole
    /// `content_block`, mirroring the non-streaming render
    /// (`render_web_search_result_blocks`).
    /// <https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-search-tool>
    fn flush_pending_sources(&mut self, frames: &mut Vec<SseFrame>) {
        if self.pending_sources.is_empty() {
            return;
        }
        let results = std::mem::take(&mut self.pending_sources);
        self.close_block(frames);
        // Synthesized originating call, so the result block is a valid pair.
        frames.push(Self::ev(
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start",
                "index": self.block_index,
                "content_block": {
                    "type": "server_tool_use",
                    "id": SYNTHETIC_WEB_SEARCH_ID,
                    "name": ANTHROPIC_WEB_SEARCH_TOOL,
                    "input": {},
                },
            }),
        ));
        frames.push(Self::ev(
            "content_block_stop",
            serde_json::json!({ "type": "content_block_stop", "index": self.block_index }),
        ));
        self.block_index += 1;
        frames.push(Self::ev(
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start",
                "index": self.block_index,
                "content_block": {
                    "type": "web_search_tool_result",
                    "tool_use_id": SYNTHETIC_WEB_SEARCH_ID,
                    "content": results,
                },
            }),
        ));
        frames.push(Self::ev(
            "content_block_stop",
            serde_json::json!({ "type": "content_block_stop", "index": self.block_index }),
        ));
        self.block_index += 1;
    }

    fn begin_reasoning_buffer(&mut self, frames: &mut Vec<SseFrame>) {
        self.close_block(frames);
        self.pending_reasoning = Some(Vec::new());
    }

    fn push_reasoning_delta(&mut self, frames: &mut Vec<SseFrame>, text: &str) {
        if self.pending_reasoning.is_none() {
            self.begin_reasoning_buffer(frames);
        }
        if let Some(runs) = &mut self.pending_reasoning {
            match runs.last_mut() {
                Some((replayed, run)) if *replayed == self.replayed => run.push_str(text),
                _ => runs.push((self.replayed, text.to_owned())),
            }
        }
    }

    fn flush_reasoning_buffer(&mut self, frames: &mut Vec<SseFrame>, signature: Option<&str>) {
        let Some(runs) = self.pending_reasoning.take() else {
            return;
        };
        // A client never sends a block marked incomplete back, so an unsigned
        // one is safe to show.
        if signature.is_none() && self.dialect != MessagesDialect::Deepseek && !self.incomplete {
            return;
        }
        frames.push(Self::ev(
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start",
                "index": self.block_index,
                "content_block": { "type": "thinking", "thinking": "" },
            }),
        ));
        for (replayed, text) in runs.into_iter().filter(|(_, text)| !text.is_empty()) {
            frames.push(self.delta(
                replayed,
                serde_json::json!({ "type": "thinking_delta", "thinking": text }),
            ));
        }
        if let Some(signature) = signature {
            frames.push(self.delta(
                self.replayed,
                serde_json::json!({ "type": "signature_delta", "signature": signature }),
            ));
        }
        frames.push(self.block_stop());
        self.block_index += 1;
    }

    /// If a block of a different kind is currently open, close it; then ensure
    /// a block of `wanted` is open. Returns whether a *new* block was opened
    /// this call so the caller can append the right `content_block_start`.
    fn ensure_block_open(&mut self, frames: &mut Vec<SseFrame>, wanted: EncoderBlockKind) -> bool {
        if self.block_open && self.block_kind != Some(wanted) {
            self.close_block(frames);
        }
        if !self.block_open {
            self.block_kind = Some(wanted);
            self.block_open = true;
            true
        } else {
            false
        }
    }

    /// Force-open a *fresh* text block, emitting its
    /// `content_block_start`. Unlike [`Self::ensure_block_open`] this always
    /// closes any currently-open block first, so an explicit canonical
    /// [`StreamPart::TextStart`] starts a new content block at the next index
    /// even when one of the same kind was already open — this is the
    /// merged-block fix on this wire.
    /// <https://docs.anthropic.com/en/api/messages-streaming>
    fn open_fresh_block(&mut self, frames: &mut Vec<SseFrame>, kind: EncoderBlockKind) {
        self.close_block(frames);
        self.block_kind = Some(kind);
        self.block_open = true;
        let content_block = match kind {
            EncoderBlockKind::Text => serde_json::json!({ "type": "text", "text": "" }),
            // Tool blocks frame themselves via the `name`-bearing `ToolCallDelta`
            // arm, never through a start marker; keep the payload self-consistent
            // if a future caller routes one here.
            EncoderBlockKind::ToolUse => {
                serde_json::json!({ "type": "tool_use", "id": "", "name": "", "input": {} })
            }
        };
        frames.push(Self::ev(
            "content_block_start",
            serde_json::json!({
                "type": "content_block_start",
                "index": self.block_index,
                "content_block": content_block,
            }),
        ));
    }

    /// Emit the terminal `message_delta` + `message_stop` frames. Shared by the
    /// `Finish` and `ResponseCompleted` encode arms. Anthropic's
    /// `message_delta.usage` carries `output_tokens`, `input_tokens`, and the
    /// two cache fields when present
    /// (<https://docs.anthropic.com/en/api/messages-streaming>).
    fn emit_terminal(
        &mut self,
        frames: &mut Vec<SseFrame>,
        stop_reason: &str,
        usage: Option<Usage>,
    ) {
        // Collapse all buffered citations into one pair just before the
        // terminal frames, matching the non-streaming render's tail placement.
        if self.dialect == MessagesDialect::Deepseek {
            self.flush_reasoning_buffer(frames, None);
        } else {
            self.pending_reasoning = None;
        }
        self.flush_pending_sources(frames);
        self.close_block(frames);
        let native = std::mem::take(&mut self.pending_native);
        let mut delta = serde_json::json!({
            "stop_reason": stop_reason,
            "stop_sequence": native_stop_sequence(Some(&native), stop_reason),
        });
        if let Some(details) = native_stop_details(Some(&native), stop_reason) {
            delta["stop_details"] = details;
        }
        if let Some(container) = native.get(native_blocks::CONTAINER) {
            delta["container"] = container.clone();
        }
        frames.push(Self::ev(
            "message_delta",
            serde_json::json!({
                "type": "message_delta",
                "delta": delta,
                "usage": usage.as_ref().map(render_usage),
            }),
        ));
        frames.push(Self::ev(
            "message_stop",
            serde_json::json!({ "type": "message_stop" }),
        ));
    }
}

/// Build an Anthropic-shaped `usage` object that always emits
/// `input_tokens` / `output_tokens` and adds the cache fields when non-zero.
///
/// Wire format note: Anthropic reports `input_tokens` as the *uncached*
/// portion of the prompt — the cache buckets are reported alongside, not
/// included in `input_tokens`. The prompt-caching guide documents the
/// relationship as `total = cache_read + cache_creation + input_tokens`
/// (<https://docs.anthropic.com/en/docs/build-with-claude/prompt-caching>
/// → "Tracking cache performance"). The canonical [`Usage::prompt_tokens`]
/// is the **inclusive** total (matches Chat Completions / Generate Content semantics; see
/// `parse_usage`), so we subtract the cache buckets back out here to
/// reconstruct the wire format. Saturating-sub guards against a caller
/// constructing a `Usage` whose cache totals exceed `prompt_tokens` —
/// shouldn't happen in practice, but a malformed canonical IR shouldn't
/// underflow the wire payload either.
fn unavailable_usage_output() -> ModelError {
    ModelError::InvalidResponse {
        message: "Messages output requires qualified final usage counters".into(),
        usage: None,
    }
}

fn render_usage(u: &Usage) -> serde_json::Value {
    let mut map = serde_json::Map::new();
    let excl_input = u
        .prompt_tokens
        .saturating_sub(u.cache_read_tokens)
        .saturating_sub(u.cache_write_tokens);
    map.insert("input_tokens".into(), excl_input.into());
    map.insert("output_tokens".into(), u.completion_tokens.into());
    if u.cache_read_tokens > 0 {
        map.insert("cache_read_input_tokens".into(), u.cache_read_tokens.into());
    }
    if let Some(split) = u.cache_creation {
        map.insert("cache_creation".into(), serde_json::json!(split));
    }
    if u.cache_write_tokens > 0 || u.cache_creation.is_some() {
        map.insert(
            "cache_creation_input_tokens".into(),
            u.cache_write_tokens.into(),
        );
    }
    serde_json::Value::Object(map)
}

impl MessagesStreamEncoder {
    fn encode_part(&mut self, part: &StreamPart, frames: &mut Vec<SseFrame>) -> Result<()> {
        self.ensure_started(frames);
        match part {
            StreamPart::ResponsesOutputItemStart { .. } => {}
            // The public encode boundary rejects semantic video, not framing.
            StreamPart::ResponsesVideo { .. } => {}
            // encode() rejects native Responses items before entering this path.
            StreamPart::ResponsesItem { .. } => {}
            StreamPart::ResponseMetadata { provider_metadata } => {
                if let Some(fields) = provider_namespace(provider_metadata, PROVIDER_ID_ANTHROPIC) {
                    self.pending_native.extend(fields.clone());
                }
            }
            StreamPart::MessagesResumption { mark } => match mark {
                MessagesResumptionMark::Replayed { replayed } => self.replayed = Some(*replayed),
                MessagesResumptionMark::Incomplete => self.incomplete = true,
            },
            StreamPart::File { .. } => {
                // Anthropic Messages streaming has no file-output content block;
                // a generated file is surfaced only on the non-streaming path.
            }
            StreamPart::TextStart { id } => {
                self.pending_reasoning = None;
                // Explicit block boundary from a block-framed upstream — open a
                // *fresh* text content block so two distinct upstream text blocks
                // re-encode as two `content_block_start`s, not one merged block.
                self.open_fresh_block(frames, EncoderBlockKind::Text);
                self.text_id = Some(id.clone());
            }
            StreamPart::ReasoningStart { .. } => {
                self.begin_reasoning_buffer(frames);
            }
            StreamPart::TextEnd { .. } => {
                self.pending_reasoning = None;
                // Close the block the matching start opened; `close_block` is a
                // no-op if nothing is open, so a stray end is harmless.
                self.close_block(frames);
            }
            StreamPart::ReasoningEnd { signature, .. } => {
                // Only signed Anthropic thinking may be emitted on the Messages
                // wire. Unsigned reasoning from non-Anthropic upstreams would be
                // replayed by Claude Code as an invalid `thinking` block on the
                // next turn.
                // <https://docs.anthropic.com/en/docs/build-with-claude/extended-thinking>
                self.flush_reasoning_buffer(frames, signature.as_deref());
            }
            StreamPart::TextDelta { text } => {
                self.pending_reasoning = None;
                if self.ensure_block_open(frames, EncoderBlockKind::Text) {
                    frames.push(Self::ev(
                        "content_block_start",
                        serde_json::json!({
                            "type": "content_block_start",
                            "index": self.block_index,
                            "content_block": { "type": "text", "text": "" },
                        }),
                    ));
                }
                frames.push(self.delta(
                    self.replayed,
                    serde_json::json!({ "type": "text_delta", "text": text }),
                ));
            }
            StreamPart::ReasoningDelta { text, .. } => {
                self.push_reasoning_delta(frames, text);
            }
            StreamPart::ToolCallDelta {
                id,
                name,
                arguments,
                provider_metadata,
            } => {
                self.pending_reasoning = None;
                if let Some(name) = name.as_deref().filter(|n| !n.is_empty()) {
                    // A new tool call always opens its own block, even if a
                    // tool_use block was already open (consecutive tool calls
                    // are distinct blocks). Force-close, then open. Only a
                    // *non-empty* name opens a block: some upstreams re-send
                    // `name:""` on every argument-continuation delta, and
                    // treating `Some("")` as a new call would fragment one tool
                    // call into one empty-named `tool_use` block per delta.
                    self.close_block(frames);
                    self.ensure_block_open(frames, EncoderBlockKind::ToolUse);
                    let mut content_block = serde_json::json!({
                        "type": "tool_use", "id": id, "name": name, "input": {},
                    });
                    native_blocks::apply_extra(&mut content_block, provider_metadata);
                    frames.push(Self::ev(
                        "content_block_start",
                        serde_json::json!({
                            "type": "content_block_start",
                            "index": self.block_index,
                            "content_block": content_block,
                        }),
                    ));
                }
                if !arguments.is_empty() {
                    frames.push(Self::ev(
                        "content_block_delta",
                        serde_json::json!({
                            "type": "content_block_delta",
                            "index": self.block_index,
                            "delta": { "type": "input_json_delta", "partial_json": arguments },
                        }),
                    ));
                }
            }
            // A router-executed tool call rendered as a whole server-tool block:
            // a named MCP server -> `mcp_tool_use` (carrying `server_name`), else
            // the generic `server_tool_use`. Either marks the call
            // provider-executed, so the client never re-runs it. Opened and
            // closed as one block, mirroring `flush_pending_sources`.
            //
            // A `server_tool_use` opens with an empty input and streams its
            // arguments as an `input_json_delta`, as Anthropic frames it. An
            // `mcp_tool_use` has its whole input in the opening block: the stable
            // `MessageStream` of Anthropic's TypeScript SDK (1.24.0) collects input
            // deltas of `tool_use` and `server_tool_use` blocks only, so its final
            // message, which the client sends back, would have an empty input.
            // <https://github.com/anthropics/anthropic-sdk-typescript/blob/main/src/lib/MessageStream.ts>
            StreamPart::ServerToolCall {
                id,
                name,
                arguments,
                server_name,
                dynamic,
                provider_metadata,
            } => {
                self.close_block(frames);
                let (content_block, input_delta) = match server_name {
                    Some(server) if *dynamic => {
                        let block = serde_json::json!({
                            "type": "mcp_tool_use", "id": id, "name": name,
                            "server_name": server, "input": mcp_tool_input(arguments),
                        });
                        (block, "")
                    }
                    _ => {
                        let mut block = serde_json::json!({
                            "type": "server_tool_use", "id": id, "name": name, "input": {},
                        });
                        native_blocks::apply_extra(&mut block, provider_metadata);
                        (block, arguments.as_str())
                    }
                };
                frames.push(Self::ev(
                    "content_block_start",
                    serde_json::json!({
                        "type": "content_block_start",
                        "index": self.block_index,
                        "content_block": content_block,
                    }),
                ));
                if !input_delta.is_empty() {
                    frames.push(Self::ev(
                        "content_block_delta",
                        serde_json::json!({
                            "type": "content_block_delta",
                            "index": self.block_index,
                            "delta": { "type": "input_json_delta", "partial_json": input_delta },
                        }),
                    ));
                }
                frames.push(Self::ev(
                    "content_block_stop",
                    serde_json::json!({ "type": "content_block_stop", "index": self.block_index }),
                ));
                self.block_index += 1;
            }
            // The matching result, rendered as a whole block: a native server tool
            // result as itself, any other as `mcp_tool_result`.
            StreamPart::ServerToolResult {
                call_id,
                output,
                provider_metadata,
                ..
            } => {
                self.close_block(frames);
                let content_block =
                    native_blocks::render_server_result(call_id, output, provider_metadata)
                        .unwrap_or_else(|| {
                            let (content, is_error) = server_tool_result_content(output);
                            serde_json::json!({
                                "type": "mcp_tool_result",
                                "tool_use_id": call_id,
                                "is_error": is_error,
                                "content": content,
                            })
                        });
                frames.push(Self::ev(
                    "content_block_start",
                    serde_json::json!({
                        "type": "content_block_start",
                        "index": self.block_index,
                        "content_block": content_block,
                    }),
                ));
                frames.push(Self::ev(
                    "content_block_stop",
                    serde_json::json!({ "type": "content_block_stop", "index": self.block_index }),
                ));
                self.block_index += 1;
            }
            StreamPart::Source {
                source,
                provider_metadata,
            } => {
                if let Some((id, citation)) = citations::delta(provider_metadata)? {
                    if !self.block_open
                        || self.block_kind != Some(EncoderBlockKind::Text)
                        || self.text_id.as_deref() != Some(id)
                    {
                        return Err(invalid_tool_stream("citation has no matching text block"));
                    }
                    frames.push(self.delta(
                        self.replayed,
                        serde_json::json!({ "type": "citations_delta", "citation": citation }),
                    ));
                    return Ok(());
                }
                self.pending_reasoning = None;
                // Buffer a streamed citation as a `web_search_result` entry; all
                // entries flush together as one collapsed `server_tool_use` ↔
                // `web_search_tool_result` pair at terminal
                // (`flush_pending_sources`), matching the non-streaming render's
                // single-block shape. Only a URL source has a `web_search_result`
                // form; a document citation is dropped here (no such block on
                // this wire).
                // <https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-search-tool>
                if let Source::Url { url, title, .. } = source {
                    let mut entry = serde_json::Map::new();
                    entry.insert("type".into(), "web_search_result".into());
                    entry.insert("url".into(), url.clone().into());
                    if let Some(title) = title {
                        entry.insert("title".into(), title.clone().into());
                    }
                    self.pending_sources.push(serde_json::Value::Object(entry));
                }
            }
            StreamPart::ToolCallEnd { .. } => {}
            StreamPart::Usage { usage } => {
                if !self.usage_unavailable {
                    self.pending_usage = Some(usage.clone());
                }
            }
            StreamPart::UsageUnavailable => {
                self.usage_unavailable = true;
                self.pending_usage = None;
            }
            StreamPart::ResponseStarted { .. } => {
                // Observability-only metadata (upstream response id); the
                // Messages-protocol client gets its id from the
                // `message_start` event `ensure_started` emits.
            }
            StreamPart::Finish { reason } => {
                let usage = self.pending_usage.take();
                // Prefer the raw reason of this same finish (`stop_sequence`)
                // over the enum mapping, as the complete response does.
                let stop_reason = self
                    .pending_native
                    .get(RAW_FINISH_REASON)
                    .and_then(|raw| raw.as_str())
                    .filter(|raw| stop_reason_to_finish(raw).as_ref() == Some(reason))
                    .map_or_else(|| finish_to_stop_reason(reason), str::to_string);
                self.emit_terminal(frames, &stop_reason, usage);
            }
            StreamPart::ResponseCompleted {
                status,
                usage,
                finish_reason,
                ..
            } => {
                // Inbound was Responses; map its status onto Messages'
                // `stop_reason` and carry the usage if present.
                let stop_reason = if status == "incomplete" {
                    "max_tokens"
                } else {
                    "end_turn"
                };
                let usage = if self.usage_unavailable {
                    None
                } else {
                    usage.clone().or_else(|| self.pending_usage.take())
                };
                let reason = finish_reason.as_ref().map(finish_to_stop_reason);
                self.emit_terminal(frames, reason.as_deref().unwrap_or(stop_reason), usage);
            }
        }
        Ok(())
    }
}

impl StreamEncoder for MessagesStreamEncoder {
    fn encode(&mut self, part: &StreamPart) -> Result<Vec<SseFrame>> {
        let successful_terminal = matches!(part,StreamPart::Finish {reason}
            if !matches!(reason,FinishReason::Error(_)))
            || matches!(part,StreamPart::ResponseCompleted {status,..} if matches!(status.as_str(),"completed"|"incomplete"));
        if successful_terminal {
            let available = match part {
                StreamPart::ResponseCompleted { usage, .. } => {
                    usage.as_ref().or(self.pending_usage.as_ref())
                }
                _ => self.pending_usage.as_ref(),
            };
            if self.usage_unavailable || available.is_none() {
                return Err(unavailable_usage_output());
            }
        }
        if let StreamPart::ReasoningEnd {
            native: Some(NativeReasoning::Messages(_)),
            ..
        } = part
            && self.dialect == MessagesDialect::Deepseek
        {
            if let StreamPart::ReasoningEnd {
                native: Some(native),
                ..
            } = part
            {
                let content = Content::Reasoning {
                    text: self
                        .pending_reasoning
                        .iter()
                        .flatten()
                        .map(|(_, text)| text.as_str())
                        .collect(),
                    provider_metadata: Default::default(),
                    native: Some(native.clone()),
                };
                validate_native_reasoning(&content)?;
            }
        } else {
            crate::conversion::protocol::reject_unrepresentable_part(part, &ApiProtocol::Messages)?;
        }
        let mut frames = Vec::new();
        let terminal = match part {
            StreamPart::Finish {
                reason: FinishReason::Error(_),
            } => {
                return Err(invalid_tool_stream("Messages upstream stream failed"));
            }
            StreamPart::Finish { reason } => Some(messages_tools_complete(reason)),
            StreamPart::ResponseCompleted { status, .. } => match status.as_str() {
                "completed" => Some(true),
                "incomplete" => Some(false),
                _ => return Err(invalid_tool_stream("Messages upstream response failed")),
            },
            StreamPart::ToolCallEnd { id, boundary } => {
                self.tool_tail.end(id, boundary)?;
                None
            }
            StreamPart::Usage { .. }
            | StreamPart::UsageUnavailable
            | StreamPart::ResponseMetadata { .. } => {
                self.encode_part(part, &mut frames)?;
                return Ok(frames);
            }
            _ if !self.tool_tail.parts.is_empty()
                || matches!(part, StreamPart::ToolCallDelta { .. }) =>
            {
                self.tool_tail.push(part)?;
                self.ensure_started(&mut frames);
                None
            }
            _ => {
                self.encode_part(part, &mut frames)?;
                return Ok(frames);
            }
        };

        while let Some(buffered) = self.tool_tail.pop_ready(terminal)? {
            self.encode_part(&buffered, &mut frames)?;
            if matches!(buffered, StreamPart::ToolCallDelta { .. }) {
                self.close_block(&mut frames);
            }
        }
        if terminal.is_some() {
            self.encode_part(part, &mut frames)?;
        }
        Ok(frames)
    }

    fn encode_error(&mut self, message: &str) -> Vec<SseFrame> {
        // Messages surfaces a mid-stream error as a named `error` event.
        let mut frames = Vec::new();
        if self.dialect == MessagesDialect::Deepseek {
            self.flush_reasoning_buffer(&mut frames, None);
        }
        frames.push(Self::ev(
            "error",
            serde_json::json!({
                "type": "error",
                "error": { "type": "api_error", "message": message },
            }),
        ));
        frames
    }

    fn encode_stream_error(&mut self, error: &StreamError) -> Vec<SseFrame> {
        let mut frames = Vec::new();
        if self.dialect == MessagesDialect::Deepseek {
            self.flush_reasoning_buffer(&mut frames, None);
        }
        frames.push(Self::ev(
            "error",
            serde_json::json!({
                "type": "error",
                "error": {
                    "type": error.error_type,
                    "message": error.message,
                    "code": error.code,
                },
            }),
        ));
        frames
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MessagesAdapter, OutboundAdapter, SseEvent, StreamPart, checked_usage, render_usage,
    };
    use anyhow::Context;
    use serde_json::json;

    #[test]
    fn cache_write_ttls_round_trip_and_merge_cumulative_snapshots() -> anyhow::Result<()> {
        let detail = json!({"ephemeral_5m_input_tokens":148,"ephemeral_1h_input_tokens":100});
        let usage = json!({
            "input_tokens":10,"output_tokens":1,"cache_read_input_tokens":20,
            "cache_creation_input_tokens":248,"cache_creation":detail
        });
        let expected = checked_usage(Some(&usage))?.context("missing Messages usage")?;
        assert_eq!(expected.prompt_tokens, 278);
        assert_eq!(render_usage(&expected), usage);
        let mut decoder = MessagesAdapter.stream_decoder();
        let event = |name: &str, data: serde_json::Value| SseEvent {
            event: Some(name.into()),
            data: data.to_string(),
        };
        let mut start = usage.clone();
        start["cache_creation"] = json!(null);
        decoder.decode(&event(
            "message_start",
            json!({"type":"message_start","message":{"usage":start}}),
        ))?;
        for counters in [
            json!({"cache_creation":detail,"output_tokens":1}),
            json!({"output_tokens":1}),
            usage.clone(),
        ] {
            let parts = decoder.decode(&event(
                "message_delta",
                json!({"type":"message_delta","usage":counters}),
            ))?;
            assert!(
                parts
                    .iter()
                    .any(|part| matches!(part, StreamPart::Usage { usage }
                if usage.normalized_buckets() == expected.normalized_buckets()))
            );
        }
        // A growing aggregate cannot hide a decreasing one-hour subset.
        let bad = json!({"type":"message_delta","usage":{
            "cache_creation_input_tokens":249,
            "cache_creation":{"ephemeral_5m_input_tokens":150,"ephemeral_1h_input_tokens":99}
        }});
        assert!(decoder.decode(&event("message_delta", bad)).is_err());
        assert!(decoder.presentation_tail().is_empty());
        Ok(())
    }

    #[test]
    fn cache_write_ttls_reject_malformed_or_inconsistent_partitions() -> anyhow::Result<()> {
        let mut usage =
            json!({"input_tokens":10,"output_tokens":1,"cache_creation_input_tokens":248});
        assert!(
            checked_usage(Some(&usage))?
                .context("missing legacy usage")?
                .cache_creation
                .is_none()
        );
        usage["cache_creation"] = json!(null);
        assert!(
            checked_usage(Some(&usage))?
                .context("missing nullable usage")?
                .cache_creation
                .is_none()
        );
        for detail in [
            json!(false),
            json!({"ephemeral_5m_input_tokens":248}),
            json!({"ephemeral_5m_input_tokens":148,"ephemeral_1h_input_tokens":null}),
            json!({"ephemeral_5m_input_tokens":148,"ephemeral_1h_input_tokens":-1}),
            json!({"ephemeral_5m_input_tokens":148,"ephemeral_1h_input_tokens":99}),
            json!({"ephemeral_5m_input_tokens":148,"ephemeral_1h_input_tokens":101}),
        ] {
            usage["cache_creation"] = detail;
            assert!(checked_usage(Some(&usage)).is_err());
        }
        Ok(())
    }

    #[test]
    fn parse_usage_extracts_web_search_requests() {
        let v = serde_json::json!({
            "input_tokens": 100,
            "output_tokens": 20,
            "server_tool_use": { "web_search_requests": 3 }
        });
        let u = super::parse_usage(&v).expect("usage present");
        assert_eq!(u.web_search_count, 3);
        assert_eq!(u.prompt_tokens, 100);
    }

    #[test]
    fn parse_usage_web_search_defaults_zero() {
        let v = serde_json::json!({ "input_tokens": 10, "output_tokens": 2 });
        assert_eq!(super::parse_usage(&v).unwrap().web_search_count, 0);
    }
}
