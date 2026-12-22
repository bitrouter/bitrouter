//! Public responses request contracts.

use crate::types::ReasoningEffort;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub mod audio;
pub mod video;

/// The context-management policy understood by Responses create. An omitted
/// threshold uses the deployment's target-relative default.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ResponsesContextManagement {
    Compaction {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[cfg_attr(feature = "schema", schemars(range(min = 1)))]
        compact_threshold: Option<u64>,
    },
}

/// Standalone compaction accepts a context window, not arbitrary create fields.
#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ResponsesCompactRequest {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_response_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<ResponsesReasoningConfig>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ResponsesTool>,
}

/// Full next input window. Retained input items are intentionally not narrowed
/// to the generated-output union. Replay the entire array in order.
#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ResponsesCompaction {
    pub id: String,
    #[cfg_attr(feature = "schema", schemars(extend("const" = "response.compaction")))]
    pub object: String,
    pub created_at: u64,
    pub output: Vec<serde_json::Value>,
    pub usage: ResponsesCompactionUsage,
}

#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ResponsesCompactionUsage {
    pub input_tokens: u64,
    pub input_tokens_details: ResponsesCompactionInputDetails,
    pub output_tokens: u64,
    pub output_tokens_details: ResponsesCompactionOutputDetails,
    pub total_tokens: u64,
}

#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ResponsesCompactionInputDetails {
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
}

#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ResponsesCompactionOutputDetails {
    pub reasoning_tokens: u64,
}

/// OpenAI's Responses Multi-agent beta request controls.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ResponsesMultiAgent {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(range(min = 1, max = 127)))]
    pub max_concurrent_subagents: Option<u32>,
}

/// Attribution on agent-owned output items and SSE events.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ResponsesAgent {
    pub agent_name: String,
    #[serde(flatten)]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Responses request body
/// (<https://platform.openai.com/docs/api-reference/responses/create>).
///
/// Public so clients and extensions can derive an
/// OpenAPI schema from the canonical wire shape without redeclaring it.
///
/// `input` stays `serde_json::Value` on purpose — the Responses API accepts
/// either a plain string or a heterogeneous item array (Codex multi-turn,
/// #454-3), and the deeper walk happens in `parse_input` (private). Mirrors
/// how Anthropic's `system` / `content` are typed. Native audio parts have a
/// typed builder/contract in [`audio`] and are constrained in the input schema.
#[derive(Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schema", schemars(transform = video_request_schema))]
pub struct ResponsesRequest {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub context_management: Option<Option<Vec<ResponsesContextManagement>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multi_agent: Option<ResponsesMultiAgent>,
    #[serde(default)]
    pub model: String,
    #[cfg_attr(feature = "schema", schemars(schema_with = "input_schema"))]
    pub input: serde_json::Value,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub instructions: Option<String>,
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(transform = super::omit_serialized_default))]
    #[cfg_attr(feature = "schema", schemars(schema_with = "tools_schema"))]
    pub tools: Vec<ResponsesTool>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub temperature: Option<f64>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub top_p: Option<f64>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub max_output_tokens: Option<u32>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    #[cfg_attr(feature = "schema", schemars(transform = super::omit_serialized_default))]
    pub reasoning: Option<ResponsesReasoningConfig>,
    /// Output `text` config — `format` is the structured-output constraint
    /// (`json_schema` is promoted to the canonical slot; `text` / `json_object`
    /// pass through). Sibling keys (e.g. `verbosity`) survive via `extra`.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    #[cfg_attr(feature = "schema", schemars(transform = super::omit_serialized_default))]
    pub text: Option<ResponsesText>,
    #[serde(default)]
    pub stream: bool,
    /// Whether OpenAI may retain the request and response.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub store: Option<bool>,
    /// Whether the model may issue tool calls in parallel.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub parallel_tool_calls: Option<bool>,
    /// Native explicit/implicit caching options, preserved on Responses targets.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub prompt_cache_options: Option<Option<audio::ResponsesPromptCacheOptions>>,
    /// Every other field — `tool_choice`,
    /// `max_tool_calls`, `metadata`, `include[]`, `previous_response_id`,
    /// `stream_options`, … — rides through here and is splatted
    /// back on render. Skipped from the published schema so the documented
    /// contract is the set of typed fields; pass-through behavior is
    /// preserved at runtime.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub extra: HashMap<String, serde_json::Value>,
}

// Keep heterogeneous inputs open while constraining the supported audio lane.
#[cfg(feature = "schema")]
fn input_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let audio = generator.subschema_for::<audio::ResponsesInputAudio>();
    let video = generator.subschema_for::<video::ResponsesVideoReplay>();
    schemars::json_schema!({
        "anyOf": [
            {"type":"string"},
            {"type":"array","items":{
                "allOf":[{
                    "if":{"type":"object","properties":{"type":{"pattern":"^video_"}},"required":["type"]},
                    "then":video.clone()
                },{
                    "not":{"type":"object","required":["type"],
                        "properties":{"type":{"enum":["input_audio","input_video_reference"]}}}
                }],
                "if":{"type":"object","properties":{"content":{"type":"array"}},"required":["content"]},
                "then":{
                    "properties":{"content":{"items":{
                        "if":{"type":"object","properties":{"type":{"const":"input_audio"}},"required":["type"]},
                        "then":audio,
                        "allOf":[{
                            "if":{"type":"object","properties":{"type":{"const":"input_video_reference"}},"required":["type"]},
                            "then":video
                        }]
                    }}},
                    "if":{"properties":{"content":{"contains":{
                        "type":"object","properties":{"type":{"enum":["input_audio","input_video_reference"]}},"required":["type"]
                    }}}},
                    "then":{"properties":{"role":{"const":"user"}},"required":["role"]}
                }
            }}
        ]
    })
}

#[cfg(feature = "schema")]
fn video_request_schema(schema: &mut schemars::Schema) {
    schema.insert("allOf".into(),serde_json::json!([{
        "if":{"anyOf":[
            {"required":["tools"],"properties":{"tools":{"type":"array","contains":{
                "type":"object","required":["type"],"properties":{"type":{"const":"video_read"}}
            }}}},
            {"required":["input"],"properties":{"input":{"type":"array","contains":{"anyOf":[
                {"type":"object","required":["type"],"properties":{"type":{"enum":["video_metadata_call","video_metadata_call_output","video_read_call","video_read_call_output"]}}},
                {"type":"object","required":["content"],"properties":{"content":{"type":"array","contains":{
                    "type":"object","required":["type"],"properties":{"type":{"const":"input_video_reference"}}
                }}}}
            ]}}}}
        ]},
        "then":{"required":["tools"],"properties":{
            "tools":{"contains":{"type":"object","required":["type"],"properties":{"type":{"const":"video_read"}}},
                "minContains":1,"maxContains":1,"items":{"type":"object","required":["type","execution"],
                    "properties":{"type":{"enum":["video_read","tool_search"]},"execution":{"enum":["server","client"]}}}},
            "background":{"enum":[false,null]},
            "context_management":{"type":"null"},"conversation":{"type":"null"},
            "multi_agent":{"not":{"type":"object","required":["enabled"],"properties":{"enabled":{"const":true}}}}
        }}
    },{
        "if":{"required":["tools"],"properties":{"tools":{"contains":{
            "required":["type","execution"],"properties":{"type":{"const":"video_read"},"execution":{"const":"client"}}
        }}}},
        "then":{"properties":{"tools":{"items":{"properties":{"type":{"const":"video_read"},"execution":{"const":"client"}}}}}}
    }]));
}

#[cfg(feature = "schema")]
fn tools_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let generic = generator.subschema_for::<ResponsesTool>();
    let video = generator.subschema_for::<video::ResponsesVideoReadTool>();
    schemars::json_schema!({"type":"array","items":{"allOf":[generic,{
        "if":{"properties":{"type":{"const":"video_read"}},"required":["type"]},
        "then":video
    }]}})
}

/// Responses `text` config. `format` constrains output shape; sibling keys
/// (e.g. `verbosity`) pass through via `extra`.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ResponsesText {
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub format: Option<ResponsesTextFormat>,
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Responses `text.format`
/// (<https://platform.openai.com/docs/api-reference/responses/create>) — a
/// closed union over OpenAI's three output modes.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponsesTextFormat {
    /// Free-form text — the default.
    Text,
    /// Legacy JSON mode.
    JsonObject,
    /// JSON constrained to a schema.
    JsonSchema {
        /// Schema name (OpenAI requires it).
        name: String,
        /// Optional schema description — extra LLM guidance OpenAI passes to the
        /// model. Promoted to the canonical `response_format` description.
        /// <https://platform.openai.com/docs/api-reference/responses/create>
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        /// Strict-mode flag.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        strict: Option<bool>,
        /// The JSON Schema.
        schema: serde_json::Value,
    },
}

/// One element of [`ResponsesRequest`]'s `tools` array.
///
/// Responses uses one flat array for both kinds of tool:
/// - a **function** tool — `{type:"function", name, description?, parameters, strict?}`;
/// - a **provider-defined** server tool — `{type:"web_search_preview"|…, …config}`
///   (`code_interpreter`, `file_search`, `image_generation`, `computer_use_preview`).
///
/// `kind` (`type`) discriminates the two; for a server tool the configuration
/// keys ride in `extra` so they are preserved verbatim into the canonical
/// `Tool::ProviderDefined.args`.
/// <https://platform.openai.com/docs/api-reference/responses/create#responses-create-tools>
#[derive(Debug, Default, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ResponsesTool {
    #[serde(default, rename = "type")]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub kind: Option<String>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub name: Option<String>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub description: Option<String>,
    /// Null is the DTO's absent-schema sentinel, not a native tool parameter.
    /// Omitting it keeps provider tools (including video_read) valid on the wire.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub parameters: serde_json::Value,
    /// OpenAI strict-mode flag (V3 `strict`) on a function tool. Captured so it
    /// is not lost across the canonical boundary.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub strict: Option<bool>,
    /// Server-tool configuration keys (e.g. `search_context_size`,
    /// `container`, `vector_store_ids`) for a provider-defined tool. Preserved
    /// verbatim. Skipped from the published schema — the documented contract is
    /// the typed function-tool shape.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub extra: HashMap<String, serde_json::Value>,
}

/// `reasoning` knob on [`ResponsesRequest`]. `effort` is promoted to the
/// canonical slot; sibling fields such as `summary` round-trip via `extra`.
#[derive(Debug, Default, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ResponsesReasoningConfig {
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub effort: Option<ReasoningEffort>,
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub extra: HashMap<String, serde_json::Value>,
}

// https://platform.openai.com/docs/api-reference/responses/object
// https://platform.openai.com/docs/api-reference/responses-streaming

/// A complete or lifecycle response object; failed responses may omit output.
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ResponsesResponse {
    pub id: String,
    pub object: String,
    pub model: String,
    pub status: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub created_at: Option<Option<u64>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub output: Option<Option<Vec<ResponsesOutputItem>>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub usage: Option<Option<ResponsesUsage>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub error: Option<Option<crate::gateway::GatewayErrorValue>>,
    /// Additional wire fields, retained without provider interpretation.
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

/// A response output item, retaining native reasoning and tool extensions.
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ResponsesOutputItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<ResponsesAgent>,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub id: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub role: Option<Option<String>>,
    /// Missing, explicit null and a status string are distinct native replay data.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub status: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub content: Option<Option<Vec<ResponsesContent>>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub summary: Option<Option<Vec<ResponsesContent>>>,
    /// Missing, explicit null and an opaque string retain their original wire shape.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub encrypted_content: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub call_id: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub name: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub arguments: Option<Option<String>>,
    /// Additional wire fields, retained without provider interpretation.
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

/// A content or reasoning-summary part.
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ResponsesContent {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub text: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub annotations: Option<Option<Vec<serde_json::Value>>>,
    /// Additional wire fields, retained without provider interpretation.
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

/// Responses wire usage, independent of canonical accounting types.
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ResponsesUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub input_tokens_details: Option<Option<ResponsesInputTokenDetails>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub output_tokens_details: Option<Option<ResponsesOutputTokenDetails>>,
    /// Additional wire fields, retained without provider interpretation.
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

/// Optional Responses prompt accounting details.
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ResponsesInputTokenDetails {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub cached_tokens: Option<Option<u64>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub cache_write_tokens: Option<Option<u64>>,
    /// Additional wire fields, retained without provider interpretation.
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

/// Optional Responses completion accounting details.
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ResponsesOutputTokenDetails {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub reasoning_tokens: Option<Option<u64>>,
    /// Additional wire fields, retained without provider interpretation.
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

/// A Responses SSE data object with extensible event-specific fields.
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ResponsesEvent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<ResponsesAgent>,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub sequence_number: Option<Option<u64>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub response: Option<Option<ResponsesResponse>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub item: Option<Option<ResponsesOutputItem>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub part: Option<Option<ResponsesContent>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub output_index: Option<Option<u64>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub content_index: Option<Option<u64>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub item_id: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub delta: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub text: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub arguments: Option<Option<String>>,
    /// Additional wire fields, retained without provider interpretation.
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

redacted_contract_debug!(
    ResponsesCompactRequest,
    ResponsesCompaction,
    ResponsesCompactionUsage,
    ResponsesCompactionInputDetails,
    ResponsesCompactionOutputDetails,
    ResponsesRequest,
    ResponsesResponse,
    ResponsesOutputItem,
    ResponsesContent,
    ResponsesUsage,
    ResponsesInputTokenDetails,
    ResponsesOutputTokenDetails,
    ResponsesEvent
);
