//! Public chat completions request contracts.

use crate::types::{ChatStreamOptions, ChatThinking, ReasoningEffort};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Chat Completions request body
/// (<https://platform.openai.com/docs/api-reference/chat/create>).
///
/// Public so clients and extensions can derive an
/// OpenAPI schema from the canonical wire shape without redeclaring it.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(transform = super::omit_serialized_default))]
    pub tools: Vec<ChatTool>,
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
    pub max_tokens: Option<u32>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub max_completion_tokens: Option<u32>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[serde(deserialize_with = "deserialize_chat_effort")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    #[cfg_attr(feature = "schema", schemars(transform = chat_effort_alias))]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Native Chat thinking toggle, independent of reasoning effort.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub thinking: Option<ChatThinking>,
    /// Output-format constraint. The `json_schema` variant is the
    /// structured-output contract; `json_object` is the legacy JSON mode and
    /// `text` is the default. Promoted to the canonical `response_format` slot
    /// at parse time (`json_object` / `text` pass through opaquely).
    /// <https://platform.openai.com/docs/guides/structured-outputs>
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub response_format: Option<ChatResponseFormat>,
    /// Deterministic-sampling seed. Promoted to the canonical `seed` slot so it
    /// translates across protocols (e.g. to a Gemini upstream's
    /// `generationConfig.seed`) instead of no-op'ing as a top-level key on a
    /// nested-config wire.
    /// <https://platform.openai.com/docs/api-reference/chat/create#chat-create-seed>
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub seed: Option<i64>,
    /// Stop sequences — a single string or an array of up to four. Promoted to
    /// the canonical `stop` slot.
    /// <https://platform.openai.com/docs/api-reference/chat/create#chat-create-stop>
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub stop: Option<serde_json::Value>,
    /// Presence penalty. Promoted to the canonical `presence_penalty` slot.
    /// <https://platform.openai.com/docs/api-reference/chat/create#chat-create-presence_penalty>
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub presence_penalty: Option<f64>,
    /// Frequency penalty. Promoted to the canonical `frequency_penalty` slot.
    /// <https://platform.openai.com/docs/api-reference/chat/create#chat-create-frequency_penalty>
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub frequency_penalty: Option<f64>,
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
    /// Streaming response controls.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub stream_options: Option<ChatStreamOptions>,
    /// Every other field — `tool_choice`, `n`, `logit_bias`, `logprobs`,
    /// `top_logprobs`, `user`, … —
    /// survives parse/render via `extra`. v0 passed these through; v1 must too.
    /// Skipped from the published schema so the documented contract is the set
    /// of typed fields; pass-through behavior is preserved at runtime.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub extra: HashMap<String, serde_json::Value>,
}

/// Chat Completions `response_format`
/// (<https://platform.openai.com/docs/guides/structured-outputs>) — a closed
/// union over OpenAI's three output modes.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChatResponseFormat {
    /// Free-form text — the default.
    Text,
    /// Legacy JSON mode: valid JSON with no schema.
    JsonObject,
    /// JSON constrained to a schema.
    JsonSchema {
        /// The schema spec.
        json_schema: ChatJsonSchema,
    },
}

/// The `json_schema` payload of [`ChatResponseFormat::JsonSchema`].
#[derive(Debug, Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ChatJsonSchema {
    /// Schema name (OpenAI requires it).
    pub name: String,
    /// Optional schema description — extra LLM guidance OpenAI passes through to
    /// the model. Promoted to the canonical `response_format` description.
    /// <https://platform.openai.com/docs/guides/structured-outputs>
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Strict-mode flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
    /// The JSON Schema.
    pub schema: serde_json::Value,
    /// Unmodelled wire fields retained for service validation and round trips.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub extra: HashMap<String, serde_json::Value>,
}

/// One element of [`ChatRequest`]'s `messages` array — a chat turn carrying
/// role + optional content + optional tool calls / tool-call reply id.
#[derive(Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ChatMessage {
    pub role: String,
    /// Explicit prefix completion; `true` is valid only on the final assistant
    /// message. Never inferred from the role or from nonempty content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub prefix: Option<bool>,
    /// `content` may be a plain string or an array of content parts, or absent
    /// (an assistant turn that is purely `tool_calls`).
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub content: Option<serde_json::Value>,
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(transform = super::omit_serialized_default))]
    pub tool_calls: Vec<ChatToolCall>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub tool_call_id: Option<String>,
    /// Reasoning content — **not** in OpenAI's Chat Completions spec; this is
    /// a vendor extension used by DeepSeek
    /// (<https://api-docs.deepseek.com/api/create-chat-completion>), Moonshot
    /// (Kimi), Qwen, and other OpenAI-compatible providers that expose the
    /// model's chain-of-thought on the Chat envelope. v0 #454-1: it must
    /// not be dropped. `parse_response` additionally accepts `reasoning`
    /// (some OpenRouter passthroughs) and `thinking` (Aliyun) as aliases.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub reasoning_content: Option<String>,
    /// Unmodelled wire fields retained for service validation and round trips.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub extra: HashMap<String, serde_json::Value>,
}

/// One assistant tool-call entry on a [`ChatMessage`].
#[derive(Clone, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ChatToolCall {
    pub id: String,
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(transform = super::omit_serialized_default))]
    pub function: ChatFunctionCall,
    /// Provider continuity extensions attached to this specific call.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub extra_content: Option<serde_json::Value>,
    /// Unmodelled wire fields retained for service validation and round trips.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub extra: HashMap<String, serde_json::Value>,
}

/// The `function` payload of a [`ChatToolCall`]: name + raw JSON argument string.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ChatFunctionCall {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub arguments: String,
    /// Unmodelled wire fields retained for service validation and round trips.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub extra: HashMap<String, serde_json::Value>,
}

/// One element of [`ChatRequest`]'s `tools` array — a `{ function: { … } }` envelope.
#[derive(Debug, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ChatTool {
    #[serde(default)]
    #[cfg_attr(feature = "schema", schemars(transform = super::omit_serialized_default))]
    pub function: ChatToolFunction,
    /// Unmodelled wire fields retained for service validation and round trips.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub extra: HashMap<String, serde_json::Value>,
}

/// The `function` payload of a [`ChatTool`]: name + description + JSON-Schema
/// parameters + optional `strict` flag.
/// <https://platform.openai.com/docs/guides/function-calling#strict-mode>
#[derive(Debug, Default, Deserialize, Serialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ChatToolFunction {
    pub name: String,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub description: Option<String>,
    #[serde(default)]
    pub parameters: serde_json::Value,
    /// OpenAI strict-mode flag (V3 `strict`). Captured so it is not lost across
    /// the canonical boundary.
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "schema", schemars(!skip_serializing_if))]
    pub strict: Option<bool>,
    /// Unmodelled wire fields retained for service validation and round trips.
    #[serde(flatten)]
    #[cfg_attr(feature = "schema", schemars(skip))]
    pub extra: HashMap<String, serde_json::Value>,
}

impl std::fmt::Debug for ChatToolCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatToolCall")
            .field("id", &self.id)
            .field("function", &self.function)
            .field("extra_content", &"<redacted>")
            .finish()
    }
}

impl std::fmt::Debug for ChatMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChatMessage")
            .field("role", &self.role)
            .field("prefix", &self.prefix)
            .field("content", &self.content)
            .field("tool_calls", &self.tool_calls)
            .field("tool_call_id", &self.tool_call_id)
            .field("reasoning_content", &self.reasoning_content)
            .field("extra", &"<redacted>")
            .finish()
    }
}

// DeepSeek documents `ultra` as an alias for `max` on Chat. Keep this local
// to the Chat DTO rather than broadening other protocols' effort contracts.
fn deserialize_chat_effort<'de, D>(deserializer: D) -> Result<Option<ReasoningEffort>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<String>::deserialize(deserializer)?;
    value
        .map(|value| {
            if value == "ultra" {
                Ok(ReasoningEffort::Max)
            } else {
                serde_json::from_value(serde_json::Value::String(value))
                    .map_err(serde::de::Error::custom)
            }
        })
        .transpose()
}

#[cfg(feature = "schema")]
fn chat_effort_alias(schema: &mut schemars::Schema) {
    let canonical = std::mem::replace(schema, schemars::json_schema!({}));
    schema.insert(
        "anyOf".into(),
        serde_json::json!([canonical, {"type":"string","const":"ultra"}]),
    );
}

// Service response shapes follow the Chat Completions wire contract.
// https://platform.openai.com/docs/api-reference/chat/object

/// A complete gateway Chat Completions response.
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ChatResponse {
    pub id: String,
    pub object: String,
    pub model: String,
    pub choices: Vec<ChatChoice>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub usage: Option<Option<ChatUsage>>,
    /// Additional wire fields, retained without provider interpretation.
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

/// One complete choice, retaining raw finish reasons.
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ChatChoice {
    pub index: u64,
    pub message: ChatOutputMessage,
    pub finish_reason: Option<String>,
    /// Additional wire fields, retained without provider interpretation.
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

/// Assistant output; media parts and extension data retain their wire shape.
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ChatOutputMessage {
    pub role: String,
    pub content: serde_json::Value,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub tool_calls: Option<Option<Vec<ChatToolCall>>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub reasoning_content: Option<Option<String>>,
    /// Additional wire fields, retained without provider interpretation.
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

/// Chat token counts; no canonical accounting conversion is performed.
#[derive(Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ChatUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub prompt_tokens_details: Option<Option<ChatPromptTokenDetails>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub completion_tokens_details: Option<Option<ChatCompletionTokenDetails>>,
    /// Additional wire fields, retained without provider interpretation.
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

/// Optional detailed prompt token counts.
#[derive(Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ChatPromptTokenDetails {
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

/// Optional detailed completion token counts.
#[derive(Clone, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ChatCompletionTokenDetails {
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

/// One gateway Chat Completions SSE data object, including usage-only chunks.
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ChatChunk {
    pub id: String,
    pub object: String,
    pub model: String,
    pub choices: Vec<ChatChunkChoice>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub usage: Option<Option<ChatUsage>>,
    /// Additional wire fields, retained without provider interpretation.
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

/// One choice delta; a finish reason does not replace the terminal SSE sentinel.
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ChatChunkChoice {
    pub index: u64,
    pub delta: ChatDelta,
    pub finish_reason: Option<String>,
    /// Additional wire fields, retained without provider interpretation.
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

/// A partial assistant message; fields retain their original wire meaning.
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ChatDelta {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub role: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub content: Option<Option<serde_json::Value>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub reasoning_content: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub tool_calls: Option<Option<Vec<ChatToolCallDelta>>>,
    /// Additional wire fields, retained without provider interpretation.
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

/// An indexed tool-call delta, without client-side argument assembly.
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ChatToolCallDelta {
    pub index: u64,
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
    #[serde(rename = "type")]
    pub kind: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "super::present_nullable"
    )]
    pub function: Option<Option<ChatFunctionDelta>>,
    /// Additional wire fields, retained without provider interpretation.
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

/// Partial function name or JSON arguments.
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ChatFunctionDelta {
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

redacted_contract_debug!(
    ChatResponse,
    ChatChoice,
    ChatOutputMessage,
    ChatUsage,
    ChatPromptTokenDetails,
    ChatCompletionTokenDetails,
    ChatChunk,
    ChatChunkChoice,
    ChatDelta,
    ChatToolCallDelta,
    ChatFunctionDelta
);
