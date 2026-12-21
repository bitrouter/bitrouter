//! Chat Completions adapter.
//!
//! Official reference: <https://platform.openai.com/docs/api-reference/chat>
//! Streaming format: <https://platform.openai.com/docs/api-reference/chat-streaming>
//!
//! Chat Completions is treated as the canonical "hub" shape — it maps most
//! directly onto the internal representation.

use crate::conversion::admission::ReportAdmission;
use crate::conversion::protocol::values::{
    data_from_url, data_to_url, extras_for_protocol, parse_untyped_tool_result,
    render_tool_result_output, synthesize_source_id,
};
use crate::protocol::chat_completions::{ChatRequest, ChatResponseFormat};
use std::collections::HashMap;

use crate::conversion::error::{ModelError, Result};
use crate::conversion::protocol::{
    InboundAdapter, OutboundAdapter, PROVIDER_ID_OPENAI, SseEvent, StreamDecoder, StreamEncoder,
    describe_deser_error, rendered_finish_reason, stash_raw_finish_reason,
};
use crate::conversion::stream::{SseFrame, StreamError};
use crate::types::{
    ApiProtocol, ChatCompletionsCompatibility, ChatFileFormat, ChatTokenLimitField, Content,
    DataContent, FinishReason, GenerateResult, GenerationParams, Message, Modality, Prompt,
    ProviderMetadata, ResponseFormat, Role, Source, StreamPart, Tool, ToolCallBoundary, ToolChoice,
    ToolResultContentPart, ToolResultOutput, Usage, UsageOrigin, provider_namespace,
    set_provider_metadata,
};

/// The Chat Completions inbound + outbound protocol adapter.
pub struct ChatCompletionsAdapter;

// ===== wire request types =====

fn parse_google_chat_metadata(extra: Option<&serde_json::Value>) -> Result<ProviderMetadata> {
    let mut metadata = ProviderMetadata::new();
    let Some(google) = extra.and_then(|extra| extra.get("google")) else {
        if extra.is_some_and(|extra| extra.get("bitrouter").is_some()) {
            return Err(ModelError::invalid_request(
                "Google replay proof has no matching signature",
            ));
        }
        return Ok(metadata);
    };
    let fields = google.as_object().ok_or_else(|| {
        ModelError::invalid_request("Google Chat continuity metadata must be an object")
    })?;
    if fields.keys().any(|key| key != "thought_signature") {
        return Err(ModelError::invalid_request(
            "unclassified Google Chat continuity metadata",
        ));
    }
    if let Some(value) = fields.get("thought_signature") {
        let signature = value
            .as_str()
            .filter(|signature| !signature.is_empty())
            .ok_or_else(|| {
                ModelError::invalid_request(
                    "Google Chat thought signature must be a nonempty string",
                )
            })?;
        set_provider_metadata(
            &mut metadata,
            "google",
            "thoughtSignature",
            signature.into(),
        );
    }
    if let Some(binding) = extra.and_then(|extra| extra.get("bitrouter")) {
        let fields = binding
            .as_object()
            .filter(|fields| fields.keys().all(|key| key == "google_replay_proof"))
            .ok_or_else(|| {
                ModelError::invalid_request("unclassified BitRouter Chat continuity metadata")
            })?;
        if let Some(value) = fields.get("google_replay_proof") {
            let proof = value
                .as_str()
                .filter(|proof| !proof.is_empty())
                .ok_or_else(|| {
                    ModelError::invalid_request("Google replay proof must be a nonempty string")
                })?;
            if !metadata.contains_key("google") {
                return Err(ModelError::invalid_request(
                    "Google replay proof has no matching signature",
                ));
            }
            set_provider_metadata(&mut metadata, "google", "replayProof", proof.into());
        }
    }
    Ok(metadata)
}

fn google_chat_extra_content(metadata: &ProviderMetadata) -> Result<Option<serde_json::Value>> {
    let Some(value) =
        provider_namespace(metadata, "google").and_then(|google| google.get("thoughtSignature"))
    else {
        return Ok(None);
    };
    let signature = value
        .as_str()
        .filter(|signature| !signature.is_empty())
        .ok_or_else(|| {
            ModelError::invalid_request("Google Chat thought signature must be a nonempty string")
        })?;
    let mut extra = serde_json::json!({"google":{"thought_signature":signature}});
    if let Some(proof) =
        provider_namespace(metadata, "google").and_then(|google| google.get("replayProof"))
    {
        let proof = proof
            .as_str()
            .filter(|proof| !proof.is_empty())
            .ok_or_else(|| {
                ModelError::invalid_request("Google replay proof must be a nonempty string")
            })?;
        if let Some(object) = extra.as_object_mut() {
            object.insert(
                "bitrouter".into(),
                serde_json::json!({"google_replay_proof":proof}),
            );
        }
    }
    Ok(Some(extra))
}

fn render_chat_tool_call(content: &Content) -> Option<Result<serde_json::Value>> {
    let Content::ToolCall {
        id,
        name,
        arguments,
        provider_metadata,
        ..
    } = content
    else {
        return None;
    };
    Some(google_chat_extra_content(provider_metadata).map(|extra| {
        let mut call = serde_json::json!({
            "id":id, "type":"function", "function":{"name":name,"arguments":arguments}
        });
        if let (Some(object), Some(extra)) = (call.as_object_mut(), extra) {
            object.insert("extra_content".into(), extra);
        }
        call
    }))
}

// ===== role mapping (total — v0 #454-4) =====

/// Map an OpenAI role string to a canonical [`Role`]. Total mapping: an unknown
/// role is a hard error, never a silent downgrade to `User`.
fn parse_role(role: &str) -> Result<Role> {
    match role {
        "system" => Ok(Role::System),
        "developer" => Ok(Role::Developer),
        "user" => Ok(Role::User),
        "assistant" => Ok(Role::Assistant),
        "tool" | "function" => Ok(Role::Tool),
        other => Err(ModelError::invalid_request(format!(
            "unknown message role '{other}' (expected system/developer/user/assistant/tool)"
        ))),
    }
}

fn role_str(role: Role) -> &'static str {
    match role {
        Role::System => "system",
        Role::Developer => "developer",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    }
}

// OpenAI-compatible upstreams use these aliases for reasoning on both complete
// messages and streamed deltas. Prefer the first nonempty string without
// trimming it: whitespace can be a meaningful streamed fragment.
fn reasoning_text(value: &serde_json::Value) -> Option<&str> {
    ["reasoning_content", "reasoning", "thinking"]
        .into_iter()
        .find_map(|key| {
            value
                .get(key)
                .and_then(|r| r.as_str())
                .filter(|s| !s.is_empty())
        })
}

/// Extract plain text from an OpenAI `content` value (string, or an array of
/// `{type:"text", text:"..."}` parts). Non-text parts are ignored for now.
fn content_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(parts) => parts
            .iter()
            .filter_map(|p| {
                if p.get("type").and_then(|t| t.as_str()) == Some("text") {
                    p.get("text").and_then(|t| t.as_str())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

/// Parse an OpenAI `tool` message `content` value into a canonical
/// [`ToolResultOutput`]. A string → [`ToolResultOutput::Text`]. A content-part
/// array → [`ToolResultOutput::Content`] (text/media parts in source order),
/// including text-only arrays so their part boundaries survive. Any
/// other JSON value → [`ToolResultOutput::Json`].
/// <https://platform.openai.com/docs/api-reference/chat/create#chat-create-messages>
fn parse_tool_result_output(value: &serde_json::Value) -> ToolResultOutput {
    match value {
        serde_json::Value::String(s) => ToolResultOutput::Text { value: s.clone() },
        serde_json::Value::Array(parts) => ToolResultOutput::Content {
            value: parts
                .iter()
                .filter_map(parse_chat_part)
                .filter_map(content_to_tool_result_part)
                .collect(),
        },
        other => parse_untyped_tool_result(other),
    }
}

/// Map a canonical text/file [`Content`] into a [`ToolResultContentPart`].
/// Only text and media parts have a tool-result-content representation; any
/// other content kind yields `None`.
fn content_to_tool_result_part(c: Content) -> Option<ToolResultContentPart> {
    match c {
        Content::Text { text, .. } => Some(ToolResultContentPart::Text { text }),
        Content::File {
            media_type,
            data,
            filename,
            provider_metadata,
        } => Some(ToolResultContentPart::Media {
            media_type,
            data,
            filename,
            provider_metadata,
        }),
        _ => None,
    }
}

/// Parse an OpenAI `content` value (string, or array of content parts) into
/// ordered canonical content. Text + media parts are preserved in order; other
/// part shapes are skipped by this low-level mapper; request ingress admission
/// refuses those omissions before constructing a Prompt.
fn parse_chat_content(value: &serde_json::Value) -> Vec<Content> {
    match value {
        serde_json::Value::String(s) if !s.is_empty() => vec![Content::Text {
            text: s.clone(),
            provider_metadata: ProviderMetadata::new(),
        }],
        serde_json::Value::Array(parts) => parts.iter().filter_map(parse_chat_part).collect(),
        _ => Vec::new(),
    }
}

/// Parse one OpenAI content part into canonical content.
/// One and only one Chat file envelope and payload. Even equal nested and flat
/// envelopes are ambiguous, so neither the parser nor target chooses one.
fn chat_file_payload(part: &serde_json::Value) -> Option<&serde_json::Value> {
    let flat = ["file_id", "file_data", "filename"]
        .iter()
        .any(|key| part.get(*key).is_some());
    let file = match (part.get("file"), flat) {
        (Some(file), false) if file.is_object() => file,
        (None, true) => part,
        _ => return None,
    };
    if ["file_id", "file_data"]
        .iter()
        .filter(|key| file.get(**key).is_some())
        .count()
        != 1
        || file.get("filename").is_some_and(|name| !name.is_string())
    {
        return None;
    }
    if let Some(id) = file.get("file_id") {
        id.as_str().filter(|id| !id.is_empty())?;
    }
    if let Some(data) = file.get("file_data") {
        let data = data.as_str()?;
        if !data.starts_with("data:") || !data.contains(";base64,") {
            return None;
        }
    }
    Some(file)
}

fn parse_chat_part(part: &serde_json::Value) -> Option<Content> {
    match part.get("type").and_then(|t| t.as_str())? {
        "text" => {
            let text = part.get("text").and_then(|t| t.as_str())?.to_string();
            Some(Content::Text {
                text,
                provider_metadata: ProviderMetadata::new(),
            })
        }
        // <https://platform.openai.com/docs/guides/vision>
        "image_url" => {
            let image_url = part.get("image_url")?;
            let url = image_url.get("url").and_then(|u| u.as_str())?;
            if !super::media::image_url(url)
                || !super::media::detail(image_url.get("detail"))
                || part.get("file_id").is_some()
                || part.get("file_data").is_some()
            {
                return None;
            }
            let (media_type, data) = data_from_url(url);
            // The OpenAI image `detail` hint (`auto` | `low` | `high`) is
            // provider metadata, not a payload field — preserve it under the
            // `openai` namespace so it survives a round-trip (and is ignored,
            // not leaked, on a non-OpenAI upstream).
            // <https://platform.openai.com/docs/guides/vision>
            let mut provider_metadata = ProviderMetadata::new();
            if let Some(detail) = image_url.get("detail") {
                set_provider_metadata(
                    &mut provider_metadata,
                    PROVIDER_ID_OPENAI,
                    "detail",
                    detail.clone(),
                );
            }
            Some(Content::File {
                media_type: media_type.unwrap_or_else(|| "image/*".to_string()),
                data,
                filename: None,
                provider_metadata,
            })
        }
        // <https://platform.openai.com/docs/guides/audio>
        "input_audio" => {
            let audio = part.get("input_audio")?;
            let format = audio
                .get("format")
                .and_then(|f| f.as_str())
                .unwrap_or("mp3");
            let data = if let Some(d) = audio.get("data").and_then(|d| d.as_str()) {
                DataContent::Base64 {
                    data: d.to_string(),
                }
            } else {
                DataContent::Url {
                    url: audio.get("url").and_then(|u| u.as_str())?.to_string(),
                }
            };
            Some(Content::File {
                media_type: format!("audio/{format}"),
                data,
                filename: None,
                provider_metadata: ProviderMetadata::new(),
            })
        }
        "file" => {
            let file = chat_file_payload(part)?;
            // Inline `file_data`, or a provider `file_id`, which carries no
            // media type.
            // <https://developers.openai.com/api/docs/guides/file-inputs?api-mode=chat>
            let (media_type, data) = match file.get("file_data").and_then(|d| d.as_str()) {
                Some(file_data) => data_from_url(file_data),
                None => (
                    None,
                    DataContent::ProviderFile {
                        id: file.get("file_id").and_then(|d| d.as_str())?.to_string(),
                    },
                ),
            };
            let mut provider_metadata = ProviderMetadata::new();
            set_provider_metadata(
                &mut provider_metadata,
                PROVIDER_ID_OPENAI,
                "filePart",
                true.into(),
            );
            Some(Content::File {
                media_type: media_type.unwrap_or_else(|| "application/octet-stream".to_string()),
                data,
                filename: file
                    .get("filename")
                    .and_then(|f| f.as_str())
                    .map(str::to_string),
                provider_metadata,
            })
        }
        _ => None,
    }
}

/// Parse an OpenAI Chat `message.annotations[]` array into canonical
/// [`Content::Source`] parts. Only `url_citation` entries
/// (`{type:"url_citation", url_citation:{url, title?}}`) are mapped — the only
/// annotation kind Chat Completions emits for web search. The citation id is
/// synthesized from the url + index (the wire carries none); the `start_index`/
/// `end_index` text offsets are dropped (no canonical slot). Mirrors the AI SDK
/// OpenAI chat mapping.
/// <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/chat/openai-chat-language-model.ts>
fn parse_chat_annotations(annotations: Option<&serde_json::Value>) -> Vec<Content> {
    let Some(arr) = annotations.and_then(|a| a.as_array()) else {
        return Vec::new();
    };
    arr.iter()
        .enumerate()
        .filter_map(|(i, ann)| {
            if ann.get("type").and_then(|t| t.as_str()) != Some("url_citation") {
                return None;
            }
            let cite = ann.get("url_citation")?;
            let url = cite.get("url").and_then(|u| u.as_str())?.to_string();
            let title = cite
                .get("title")
                .and_then(|t| t.as_str())
                .map(str::to_string);
            Some(Content::Source {
                source: Source::Url {
                    id: synthesize_source_id(&url, i),
                    url,
                    title,
                },
                provider_metadata: ProviderMetadata::new(),
            })
        })
        .collect()
}

/// Render canonical [`Content::Source`] parts back into OpenAI Chat
/// `message.annotations[]` `url_citation` entries. Only [`Source::Url`] has a
/// Chat representation; a [`Source::Document`] citation (which only OpenAI
/// Responses / Anthropic documents produce) has no `url_citation` shape on this
/// wire and is dropped — documented cross-protocol loss. Returns an empty Vec
/// when the result carries no URL sources.
/// <https://platform.openai.com/docs/api-reference/chat/object> (`annotations`)
fn render_chat_annotations(result: &GenerateResult) -> Vec<serde_json::Value> {
    result
        .content
        .iter()
        .filter_map(|c| match c {
            Content::Source {
                source: Source::Url { url, title, .. },
                ..
            } => {
                let mut cite = serde_json::Map::new();
                cite.insert("url".into(), url.clone().into());
                if let Some(title) = title {
                    cite.insert("title".into(), title.clone().into());
                }
                Some(serde_json::json!({
                    "type": "url_citation",
                    "url_citation": serde_json::Value::Object(cite),
                }))
            }
            // Document citations have no `url_citation` form on the Chat wire.
            Content::Source {
                source: Source::Document { .. },
                ..
            } => None,
            _ => None,
        })
        .collect()
}

/// Detect blocks the existing input mapper would skip or flatten before IR exists.
fn ingress_admission(
    body: &serde_json::Value,
) -> crate::conversion::conversion_report::ConversionReport {
    use crate::conversion::conversion_report::{
        ConversionEffect, ConversionLocation, ConversionReason, ConversionReport,
    };
    let mut report = ConversionReport::default();
    let Some(messages) = body.get("messages").and_then(serde_json::Value::as_array) else {
        return report;
    };
    for (message, item) in messages.iter().enumerate() {
        if item.get("prefix") == Some(&serde_json::Value::Bool(true))
            && (item.get("role").and_then(serde_json::Value::as_str) != Some("assistant")
                || message + 1 != messages.len())
        {
            report.push_ingress(
                &ApiProtocol::ChatCompletions,
                ConversionLocation::MessagePrefix { message },
                ConversionReason::PrefixCompletionInvalidPosition,
                ConversionEffect::TaskSemantics,
            );
        }
        if item
            .get("extra_content")
            .and_then(|extra| extra.get("google"))
            .is_some()
        {
            report.push_ingress(
                &ApiProtocol::ChatCompletions,
                ConversionLocation::MessageContentValue { message },
                ConversionReason::InputAttributeUnclassified,
                ConversionEffect::ReplayAuthority,
            );
        }
        let Some(content) = item.get("content").filter(|value| !value.is_null()) else {
            continue;
        };
        let role = item.get("role").and_then(serde_json::Value::as_str);
        let system = matches!(role, Some("system" | "developer"));
        if let Some(parts) = content.as_array() {
            for (block, part) in parts.iter().enumerate() {
                // Empty ordinary text carries no payload; its omission is equivalent.
                let empty_text = part.get("type").and_then(serde_json::Value::as_str)
                    == Some("text")
                    && part.get("text").and_then(serde_json::Value::as_str) == Some("");
                let parsed = parse_chat_part(part);
                let refused = if parsed.is_none() && !empty_text {
                    Some((
                        ConversionReason::UnclassifiedInputContent,
                        ConversionEffect::Unknown,
                    ))
                } else if (system
                    && !parsed.as_ref().is_some_and(|content| {
                        matches!(content, Content::Text { .. })
                            || matches!(content, Content::File { media_type, .. } if media_type.starts_with("image/"))
                            || matches!(content, Content::File { data: DataContent::ProviderFile { .. }, .. })
                    })
                    && !empty_text)
                    || (role == Some("assistant")
                        && matches!(parsed.as_ref(), Some(Content::File { media_type, .. }) if media_type.starts_with("image/")))
                {
                    Some((
                        ConversionReason::InputContentUnrepresentable,
                        ConversionEffect::TaskSemantics,
                    ))
                } else {
                    None
                };
                if let Some((reason, effect)) = refused {
                    report.push_ingress(
                        &ApiProtocol::ChatCompletions,
                        ConversionLocation::MessageContent { message, block },
                        reason,
                        effect,
                    );
                }
            }
        } else if !content.is_string() && !matches!(role, Some("tool" | "function")) {
            // Tool JSON is retained verbatim; other message slots currently erase it.
            report.push_ingress(
                &ApiProtocol::ChatCompletions,
                ConversionLocation::MessageContentValue { message },
                ConversionReason::UnclassifiedInputContent,
                ConversionEffect::Unknown,
            );
        }
    }
    report
}

impl InboundAdapter for ChatCompletionsAdapter {
    fn parse_request(&self, body: serde_json::Value) -> Result<Prompt> {
        let req: ChatRequest = serde_json::from_value(body.clone())
            .map_err(|e| describe_deser_error("ChatRequest", &e, &body))?;
        ingress_admission(&body).require_admitted()?;

        let mut system: Option<String> = None;
        let mut messages = Vec::new();
        let structured_system = req.messages.iter().any(|message| {
            matches!(message.role.as_str(), "system" | "developer")
                && message.content.as_ref().is_some_and(|value| {
                    parse_chat_content(value)
                        .iter()
                        .any(|part| matches!(part, Content::File { .. }))
                })
        });

        for m in req.messages {
            let role = parse_role(&m.role)?;
            // Only a leading system prefix can move into the top-level slot.
            // Hoisting a later system turn across developer/user/history turns
            // changes which instructions were in force at that position.
            if messages.is_empty()
                && role == Role::System
                && m.prefix.is_none()
                && !structured_system
                && m.reasoning_content.is_none()
                && m.tool_calls.is_empty()
            {
                let text = m.content.as_ref().map(content_text).unwrap_or_default();
                system = Some(match system {
                    Some(prev) => format!("{prev}\n{text}"),
                    None => text,
                });
                continue;
            }

            let mut content = Vec::new();
            // reasoning first so its position before text is preserved (#454-1)
            if let Some(reasoning) = m.reasoning_content
                && !reasoning.is_empty()
            {
                content.push(Content::Reasoning {
                    text: reasoning,
                    provider_metadata: ProviderMetadata::new(),
                    native: None,
                });
            }
            if role == Role::Tool {
                // OpenAI tool messages carry `{role:"tool", tool_call_id, content}`;
                // `content` is a string or a content-part array, with no tool
                // name and no error flag on the wire. A string → Text, a part
                // array carrying media → Content, any other structured value →
                // Json.
                // <https://platform.openai.com/docs/api-reference/chat/create#chat-create-messages>
                let output = m
                    .content
                    .as_ref()
                    .map(parse_tool_result_output)
                    .unwrap_or_else(|| ToolResultOutput::Text {
                        value: String::new(),
                    });
                let call_id = m.tool_call_id.ok_or_else(|| {
                    ModelError::invalid_request("tool message missing 'tool_call_id'")
                })?;
                content.push(Content::ToolResult {
                    call_id,
                    tool_name: None,
                    output,
                    // Chat Completions has no MCP tool-result wire.
                    dynamic: false,
                    provider_metadata: ProviderMetadata::new(),
                });
            } else {
                if let Some(value) = &m.content {
                    content.extend(parse_chat_content(value));
                }
                for tc in m.tool_calls {
                    let provider_metadata = parse_google_chat_metadata(tc.extra_content.as_ref())?;
                    content.push(Content::ToolCall {
                        id: tc.id,
                        name: tc.function.name,
                        arguments: tc.function.arguments,
                        // Chat Completions `tool_calls` are always client tools —
                        // there is no server-tool slot on this wire.
                        provider_executed: false,
                        // …and no provider-executed MCP (`dynamic`) call envelope.
                        dynamic: false,
                        provider_metadata,
                    });
                }
            }
            messages.push(Message {
                role,
                content,
                prefix: m.prefix,
            });
        }

        // Chat functions remain client-executed. Explicit BitRouter web-tool
        // extensions select server execution before rendering a native request.
        let tools = req
            .tools
            .into_iter()
            .map(|mut t| {
                if let Some(kind) = t.extra.get("type").and_then(serde_json::Value::as_str)
                    && matches!(
                        kind,
                        "bitrouter:web_search"
                            | "bitrouter.web_search"
                            | "bitrouter:web_fetch"
                            | "bitrouter.web_fetch"
                    )
                {
                    let name = kind.to_owned();
                    let id = name.replace(':', ".");
                    t.extra.remove("type");
                    t.extra.remove("name");
                    return Tool::ProviderDefined {
                        id,
                        name,
                        args: serde_json::Value::Object(t.extra.into_iter().collect()),
                        provider_metadata: ProviderMetadata::new(),
                    };
                }
                Tool::Function {
                    name: t.function.name,
                    description: t.function.description,
                    parameters: t.function.parameters,
                    strict: t.function.strict,
                    // Chat Completions has no per-tool `cache_control`; no provider
                    // metadata to lift here.
                    provider_metadata: ProviderMetadata::new(),
                }
            })
            .collect();

        // `response_format` is a typed field. Promote `json_schema` into the
        // canonical slot so cross-protocol routing can translate it; `json_object`
        // / `text` carry no schema, so re-attach them to `extra` to pass through
        // opaquely on render (v0 parity).
        let mut extra = req.extra;
        // Terminus 2 adds `session_id` to the Chat Completions body as harness
        // identity. The workflow-state layer reads it from the raw request
        // before protocol parsing; it is not a model parameter and upstreams
        // such as OpenAI Responses reject it.
        extra.remove("session_id");
        let response_format = match req.response_format {
            Some(ChatResponseFormat::JsonSchema { json_schema }) => {
                Some(ResponseFormat::JsonSchema {
                    name: Some(json_schema.name),
                    description: json_schema.description,
                    strict: json_schema.strict,
                    schema: json_schema.schema,
                })
            }
            Some(other) => {
                if let Ok(value) = serde_json::to_value(&other) {
                    extra.insert("response_format".to_string(), value);
                }
                None
            }
            None => None,
        };

        // Output modalities (OpenAI `modalities`, e.g. ["text","audio"]). Promote
        // to the typed slot so capability detection sees them; remove from extra
        // so they are not double-rendered.
        let response_modalities = extra
            .remove("modalities")
            .and_then(|v| serde_json::from_value::<Vec<Modality>>(v).ok())
            .unwrap_or_default();

        // Promote a known-shape `tool_choice` into the canonical slot so it can
        // translate across protocols (the v0 #547 bug: Anthropic's object form
        // reaching an OpenAI upstream). Unmapped shapes stay in `extra`.
        let tool_choice = parse_chat_tool_choice(&mut extra);

        let (max_tokens, chat_token_limit_field) = match (req.max_tokens, req.max_completion_tokens)
        {
            (Some(legacy), Some(current)) if legacy != current => {
                return Err(ModelError::invalid_request(
                    "max_tokens and max_completion_tokens must match when both are provided",
                ));
            }
            (Some(value), Some(_)) => (Some(value), Some(ChatTokenLimitField::MaxCompletionTokens)),
            (Some(value), None) => (Some(value), Some(ChatTokenLimitField::MaxTokens)),
            (None, Some(value)) => (Some(value), Some(ChatTokenLimitField::MaxCompletionTokens)),
            (None, None) => (None, None),
        };

        Ok(Prompt {
            model: req.model,
            system,
            // Chat Completions has no system-level `cache_control` on its wire.
            system_provider_metadata: ProviderMetadata::new(),
            messages,
            tools,
            params: GenerationParams {
                temperature: req.temperature,
                top_p: req.top_p,
                max_tokens,
                chat_token_limit_field,
                reasoning_effort: req.reasoning_effort,
                reasoning_effort_source: Default::default(),
                chat_thinking: req.thinking,
                response_modalities,
                // Chat Completions carries no top-k.
                top_k: None,
                seed: req.seed,
                stop: parse_chat_stop(req.stop),
                presence_penalty: req.presence_penalty,
                frequency_penalty: req.frequency_penalty,
                store: req.store,
                parallel_tool_calls: req.parallel_tool_calls,
                chat_stream_options: req.stream_options,
                extra_protocol: Some(ApiProtocol::ChatCompletions),
                supplemental_extra: HashMap::new(),
                // Every remaining Chat Completions field without a typed slot —
                // n, logit_bias, … — rides in `extra` and is splatted back on
                // render.
                extra,
            },
            response_format,
            tool_choice,
            stream: req.stream,
        })
    }

    fn render_response(
        &self,
        result: &GenerateResult,
        prompt: &Prompt,
        request_id: &str,
    ) -> Result<serde_json::Value> {
        crate::conversion::protocol::reject_unrepresentable_native_reasoning(
            result,
            &ApiProtocol::ChatCompletions,
        )?;
        let mut message = serde_json::Map::new();
        message.insert("role".into(), "assistant".into());

        // `content` is a plain string for text-only replies; when the reply
        // carries a generated file (e.g. an image), emit a parts array — the same
        // shape OpenAI uses for input media. Non-standard for a chat *response*,
        // but it preserves the data rather than dropping it.
        if result
            .content
            .iter()
            .any(|c| matches!(c, Content::File { .. }))
        {
            let parts: Vec<serde_json::Value> = result
                .content
                .iter()
                .filter_map(render_input_part)
                .collect();
            message.insert("content".into(), parts.into());
        } else {
            let text: String = result
                .content
                .iter()
                .filter_map(|c| match c {
                    Content::Text { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            // `content` is always present (possibly an empty string) — never null.
            message.insert("content".into(), text.into());
        }

        let reasoning: String = result
            .content
            .iter()
            .filter_map(|c| match c {
                Content::Reasoning { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        if !reasoning.is_empty() {
            message.insert("reasoning_content".into(), reasoning.into());
        }

        // Chat Completions has no provider-executed server-tool slot, so a
        // `provider_executed` call degrades to a plain `tool_calls` entry here
        // (the flag is dropped) — `..` ignores it deliberately.
        let tool_calls = result
            .content
            .iter()
            .filter_map(render_chat_tool_call)
            .collect::<Result<Vec<_>>>()?;
        if !tool_calls.is_empty() {
            message.insert("tool_calls".into(), tool_calls.into());
        }

        // Re-attach web-search citations as `message.annotations[]`
        // `url_citation` entries — the same location `parse_response` lifts them
        // from. Collected from the result's `Content::Source` parts rather than
        // rendered per-part (citations are response annotations, not content).
        // <https://platform.openai.com/docs/api-reference/chat/object> (`annotations`)
        let annotations = render_chat_annotations(result);
        if !annotations.is_empty() {
            message.insert("annotations".into(), annotations.into());
        }

        let mut response = serde_json::Map::new();
        response.insert("id".into(), request_id.into());
        response.insert("object".into(), "chat.completion".into());
        response.insert("model".into(), prompt.model.clone().into());
        response.insert(
            "choices".into(),
            serde_json::json!([{
                "index": 0,
                "message": serde_json::Value::Object(message),
                // Prefer the stashed raw finish reason (e.g. `function_call`)
                // over the unified-enum mapping so a same-protocol round-trip
                // reproduces the exact native value.
                "finish_reason": rendered_finish_reason(result, PROVIDER_ID_OPENAI, finish_reason_str),
            }]),
        );
        if let Some(usage) = &result.usage {
            response.insert("usage".into(), render_usage(usage));
        }
        // Restore the OpenAI `system_fingerprint` from result-level provider
        // metadata when present (only ever set by this protocol's
        // `parse_response`), so a same-protocol round-trip reproduces it.
        // <https://platform.openai.com/docs/api-reference/chat/object>
        if let Some(fp) = provider_namespace(&result.provider_metadata, PROVIDER_ID_OPENAI)
            .and_then(|o| o.get("systemFingerprint"))
        {
            response.insert("system_fingerprint".into(), fp.clone());
        }
        Ok(serde_json::Value::Object(response))
    }

    fn stream_encoder(&self, request_id: &str, model: &str) -> Box<dyn StreamEncoder> {
        Box::new(ChatStreamEncoder {
            request_id: request_id.to_string(),
            model: model.to_string(),
            role_sent: false,
            tool_calls: Vec::new(),
            pending_usage: None,
            usage_unavailable: false,
        })
    }
}

impl ChatCompletionsAdapter {
    /// Render using the selected target's explicit file grammar. Model capability
    /// and account affinity remain with the caller, not this transport-free codec.
    pub fn render_request_with_compatibility(
        &self,
        prompt: &Prompt,
        compatibility: &ChatCompletionsCompatibility,
    ) -> Result<serde_json::Value> {
        crate::conversion::admission::chat_target_admission(prompt, compatibility)
            .require_admitted()?;
        self.render_native_request(prompt, compatibility)
    }

    fn render_native_request(
        &self,
        prompt: &Prompt,
        compatibility: &ChatCompletionsCompatibility,
    ) -> Result<serde_json::Value> {
        crate::conversion::admission::request_admission_for_chat(prompt, compatibility)
            .require_admitted()?;
        let selection = crate::conversion::admission::function_tool_selection(
            prompt,
            &ApiProtocol::ChatCompletions,
        );
        let mut messages = Vec::new();
        if let Some(system) = &prompt.system {
            messages.push(serde_json::json!({ "role": "system", "content": system }));
        }
        for m in &prompt.messages {
            messages.extend(render_message_for_format(m, compatibility.file_format)?);
        }

        let mut req = serde_json::Map::new();
        req.insert("model".into(), prompt.model.clone().into());
        req.insert("messages".into(), messages.into());
        // Drop tools with no Chat Completions wire form (provider-defined /
        // server tools); only emit `tools` if at least one function tool remains,
        // so a request that carried only server tools doesn't send `tools: []`.
        let tools: Vec<_> = prompt
            .tools
            .iter()
            .filter(|tool| {
                selection
                    .as_ref()
                    .is_none_or(|selection| selection.includes(tool))
            })
            .filter_map(|tool| render_chat_tool(tool, prompt.params.extra_protocol.as_ref()))
            .collect();
        if !tools.is_empty() {
            req.insert("tools".into(), tools.into());
        }
        // Absent params are omitted entirely, never serialised as null (#454-5).
        if let Some(t) = prompt.params.temperature {
            req.insert("temperature".into(), t.into());
        }
        if let Some(p) = prompt.params.top_p {
            req.insert("top_p".into(), p.into());
        }
        if let Some(mt) = prompt.params.max_tokens {
            let field = match prompt.params.chat_token_limit_field {
                Some(ChatTokenLimitField::MaxCompletionTokens) => "max_completion_tokens",
                Some(ChatTokenLimitField::MaxTokens) | None => "max_tokens",
            };
            req.insert(field.into(), mt.into());
        }
        if let Some(re) = &prompt.params.reasoning_effort {
            req.insert("reasoning_effort".into(), re.as_str().into());
        }
        if let Some(thinking) = &prompt.params.chat_thinking {
            req.insert(
                "thinking".into(),
                serde_json::to_value(thinking).map_err(|error| {
                    ModelError::invalid_request(format!("invalid Chat thinking: {error}"))
                })?,
            );
        }
        // Render the canonical response_format into Chat Completions' native shape.
        // Inserted before the extras splat so it wins over any legacy
        // `response_format` left in extras (typed slot wins, matching how
        // other params are handled).
        if let Some(rf) = &prompt.response_format {
            req.insert(
                "response_format".into(),
                render_chat_response_format(rf, prompt.params.extra_protocol.as_ref()),
            );
        }
        // Output modalities -> OpenAI `modalities`.
        if !prompt.params.response_modalities.is_empty()
            && let Ok(value) = serde_json::to_value(&prompt.params.response_modalities)
        {
            req.insert("modalities".into(), value);
        }
        // Render the canonical tool_choice into Chat Completions' native shape.
        // Inserted before the extras splat so it wins over any leftover
        // `tool_choice` (matching how response_format is handled).
        if let Some(tc) = selection
            .as_ref()
            .map(|selection| &selection.choice)
            .or(prompt.tool_choice.as_ref())
        {
            req.insert("tool_choice".into(), render_chat_tool_choice(tc));
        }
        // Render the typed sampling slots into their Chat Completions wire names.
        // Chat Completions carries no top-k, so `top_k` is intentionally not
        // rendered here (it reaches Anthropic/Gemini upstreams instead). `stop`
        // renders as an array, which the API accepts for any count.
        // <https://platform.openai.com/docs/api-reference/chat/create>
        if let Some(seed) = prompt.params.seed {
            req.insert("seed".into(), seed.into());
        }
        if !prompt.params.stop.is_empty() {
            req.insert("stop".into(), prompt.params.stop.clone().into());
        }
        if let Some(pp) = prompt.params.presence_penalty {
            req.insert("presence_penalty".into(), pp.into());
        }
        if let Some(fp) = prompt.params.frequency_penalty {
            req.insert("frequency_penalty".into(), fp.into());
        }
        if let Some(store) = prompt.params.store {
            req.insert("store".into(), store.into());
        }
        if let Some(parallel) = prompt.params.parallel_tool_calls {
            req.insert("parallel_tool_calls".into(), parallel.into());
        }
        if let Some(options) = &prompt.params.chat_stream_options
            && let Ok(value) = serde_json::to_value(options)
        {
            req.insert("stream_options".into(), value);
        }
        // Splat the extras back into the outbound request — this is how
        // remaining Chat-specific untyped fields (`n`, `logit_bias`, …)
        // survive a native round trip. A different inbound wire's leftovers
        // are never replayed onto this protocol. Typed fields above win.
        for (k, v) in extras_for_protocol(&prompt.params, &ApiProtocol::ChatCompletions) {
            if matches!(k.as_str(), "max_tokens" | "max_completion_tokens") {
                continue;
            }
            req.entry(k.clone()).or_insert_with(|| v.clone());
        }
        req.insert("stream".into(), prompt.stream.into());
        // For streaming Chat Completions, force `stream_options.include_usage`
        // on so the trailing usage chunk arrives. Without this, OpenAI and
        // most OpenAI-compatible upstreams omit the usage frame, and the
        // pipeline's settlement layer sees zero tokens. The official ref:
        // <https://platform.openai.com/docs/api-reference/chat-streaming#chat-streaming-stream_options>.
        // Caller-supplied entries under `stream_options` are preserved.
        if prompt.stream {
            let entry = req
                .entry("stream_options".to_string())
                .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
            if !entry.is_object() {
                *entry = serde_json::Value::Object(serde_json::Map::new());
            }
            if let Some(map) = entry.as_object_mut() {
                map.insert("include_usage".to_string(), serde_json::Value::Bool(true));
            }
        }
        Ok(serde_json::Value::Object(req))
    }
}

impl OutboundAdapter for ChatCompletionsAdapter {
    fn protocol(&self) -> ApiProtocol {
        ApiProtocol::ChatCompletions
    }

    fn render_request(&self, prompt: &Prompt) -> Result<serde_json::Value> {
        self.render_native_request(prompt, &ChatCompletionsCompatibility::default())
    }

    fn parse_response(&self, body: serde_json::Value) -> Result<GenerateResult> {
        let choice = body
            .get("choices")
            .and_then(|c| c.as_array())
            .and_then(|c| c.first())
            .ok_or_else(|| ModelError::invalid_request("chat response missing 'choices[0]'"))?;
        let message = choice
            .get("message")
            .ok_or_else(|| ModelError::invalid_request("chat choice missing 'message'"))?;

        if message
            .get("extra_content")
            .and_then(|extra| extra.get("google"))
            .is_some()
        {
            return Err(ModelError::invalid_request(
                "message-level Google continuity is not supported",
            ));
        }

        let mut content = Vec::new();
        if let Some(reasoning) = reasoning_text(message) {
            content.push(Content::Reasoning {
                text: reasoning.to_string(),
                provider_metadata: ProviderMetadata::new(),
                native: None,
            });
        }
        if let Some(text) = message
            .get("content")
            .filter(|c| !c.is_null())
            .map(content_text)
            .filter(|s| !s.is_empty())
        {
            content.push(Content::Text {
                text,
                provider_metadata: ProviderMetadata::new(),
            });
        }
        // Chat Completions' `message.refusal` (when non-empty) is the model's
        // declined-response text. Carry it through so the caller sees the
        // refusal rather than an empty assistant message. Spec:
        // <https://platform.openai.com/docs/api-reference/chat/object>.
        let mut refusal_seen = false;
        if let Some(refusal) = message
            .get("refusal")
            .and_then(|r| r.as_str())
            .filter(|s| !s.is_empty())
        {
            content.push(Content::Text {
                text: refusal.to_string(),
                provider_metadata: ProviderMetadata::new(),
            });
            refusal_seen = true;
        }
        if let Some(tool_calls) = message.get("tool_calls").and_then(|t| t.as_array()) {
            for tc in tool_calls {
                content.push(Content::ToolCall {
                    id: tc
                        .get("id")
                        .and_then(|i| i.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    name: tc
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .and_then(|n| n.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    arguments: tc
                        .get("function")
                        .and_then(|f| f.get("arguments"))
                        .and_then(|a| a.as_str())
                        .unwrap_or_default()
                        .to_string(),
                    // The Chat Completions response wire has no server-tool item;
                    // every `tool_calls` entry is a client tool call.
                    provider_executed: false,
                    // …and no provider-executed MCP (`dynamic`) call envelope.
                    dynamic: false,
                    provider_metadata: parse_google_chat_metadata(tc.get("extra_content"))?,
                });
            }
        }
        // Web-search citations ride `message.annotations[]` as `url_citation`
        // entries `{type:"url_citation", url_citation:{url, title, ...}}`. Lift
        // each into a canonical `Content::Source` (URL) so it is not dropped.
        // The wire carries no citation id, so synthesize a stable one from the
        // url + index. `start_index`/`end_index` (the text offsets) have no slot
        // on the canonical `Source` and are dropped — see [`Source`].
        // <https://platform.openai.com/docs/api-reference/chat/object> (`annotations`)
        content.extend(parse_chat_annotations(message.get("annotations")));

        let raw_finish = choice
            .get("finish_reason")
            .and_then(|f| f.as_str())
            .map(str::to_string);
        let finish_reason = raw_finish
            .as_deref()
            .and_then(|raw| complete_choice_finish(raw, refusal_seen));
        let usage = checked_usage(body.get("usage"))?;
        // Chat Completions: top-level `id` (`chatcmpl-...`).
        // <https://platform.openai.com/docs/api-reference/chat/object>
        let response_id = body
            .get("id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        // OpenAI's `system_fingerprint` identifies the backend config the
        // response was produced with — it has no dedicated canonical field, so
        // carry it at result level under the `openai` namespace.
        // <https://platform.openai.com/docs/api-reference/chat/object>
        let mut provider_metadata = ProviderMetadata::new();
        if let Some(fp) = body.get("system_fingerprint").filter(|v| !v.is_null()) {
            set_provider_metadata(
                &mut provider_metadata,
                PROVIDER_ID_OPENAI,
                "systemFingerprint",
                fp.clone(),
            );
        }
        // Preserve the raw `finish_reason` when the unified enum would not
        // re-render it verbatim — e.g. `function_call` (→ `tool_calls`) or an
        // Anthropic-flavoured `end_turn` / `max_tokens` accepted here. A refusal
        // override also diverges from the wire string. Stash it under the
        // `openai` namespace so `render_response` reproduces the exact native
        // value on a same-protocol hop.
        stash_raw_finish_reason(
            &mut provider_metadata,
            PROVIDER_ID_OPENAI,
            raw_finish.as_deref(),
            finish_reason.as_ref(),
            finish_reason_str,
        );

        Ok(GenerateResult {
            content,
            usage,
            finish_reason,
            response_id,
            stop_details: None,
            provider_metadata,
        })
    }

    fn stream_decoder(&self) -> Box<dyn StreamDecoder> {
        Box::new(ChatStreamDecoder::default())
    }

    fn supports_response_format(&self) -> bool {
        true
    }
}

/// Render one canonical [`Tool`] into a Chat Completions `tools` entry.
///
/// A [`Tool::Function`] becomes `{type:"function", function:{name, description,
/// parameters, strict?}}`; the `strict` flag is emitted when set (previously it
/// was always dropped). Returns `Some(_)`.
/// <https://platform.openai.com/docs/api-reference/chat/create#chat-create-tools>
///
/// Chat Completions has **no** provider-defined ("server") tool envelope on the
/// wire — its `tools` array accepts only `{type:"function", …}`. A
/// [`Tool::ProviderDefined`] therefore has no valid Chat Completions
/// representation: emitting its source-native shape (e.g. `{type:"web_search"}`,
/// or a Codex `{type:"namespace"}` group) is a structurally-invalid `tools`
/// entry that a strict upstream (DeepSeek, Kimi, OpenAI itself) rejects — which
/// fails the **entire request** with an opaque error rather than ignoring one
/// tool. Such a server tool could not be executed on a Chat Completions upstream
/// anyway, so it is dropped (returns `None`), keeping the request — and its
/// function tools — valid. This is wire-structural, not capability gating: a
/// tool the target wire cannot express is omitted, never a function tool the
/// model might support.
fn render_chat_tool(tool: &Tool, source: Option<&ApiProtocol>) -> Option<serde_json::Value> {
    match tool {
        Tool::Function {
            name,
            description,
            parameters,
            strict,
            provider_metadata,
        } => {
            let mut function = serde_json::Map::new();
            function.insert("name".into(), name.clone().into());
            // `description` rides through as JSON null when absent for parity with
            // the prior render; callers tolerate it.
            function.insert(
                "description".into(),
                description
                    .clone()
                    .map_or(serde_json::Value::Null, serde_json::Value::String),
            );
            function.insert("parameters".into(), parameters.clone());
            let strict = strict.or_else(|| {
                if source == Some(&ApiProtocol::Messages) {
                    super::messages::native_function_tool_strict(provider_metadata)
                } else {
                    None
                }
            });
            if let Some(strict) = strict {
                function.insert("strict".into(), strict.into());
            }
            Some(serde_json::json!({ "type": "function", "function": function }))
        }
        Tool::ProviderDefined { .. } => None,
    }
}

/// Render a canonical [`ResponseFormat`] into Chat Completions' native
/// `{ type: "json_schema", json_schema: { name, description?, strict?, schema } }`.
/// OpenAI requires `name`; supply a stable default when the caller didn't set
/// one. `description` is emitted only when the canonical slot carries it (the
/// OpenAI family is the only wire that transmits a schema description).
/// <https://platform.openai.com/docs/guides/structured-outputs>
fn render_chat_response_format(
    rf: &ResponseFormat,
    source: Option<&ApiProtocol>,
) -> serde_json::Value {
    let ResponseFormat::JsonSchema {
        name,
        description,
        strict,
        schema,
    } = rf;
    let mut js = serde_json::Map::new();
    js.insert(
        "name".into(),
        name.clone()
            .unwrap_or_else(|| "response".to_string())
            .into(),
    );
    if let Some(description) = description {
        js.insert("description".into(), description.clone().into());
    }
    // A Messages JSON output schema already implies strict enforcement.
    if let Some(strict) =
        strict.or_else(|| (source == Some(&ApiProtocol::Messages)).then_some(true))
    {
        js.insert("strict".into(), strict.into());
    }
    js.insert("schema".into(), schema.clone());
    serde_json::json!({ "type": "json_schema", "json_schema": serde_json::Value::Object(js) })
}

/// Normalize a Chat Completions `stop` value into the canonical stop-sequence
/// list. The wire accepts either a single string or an array of strings;
/// non-string array members and any other JSON shape are ignored (the canonical
/// slot is string-only, matching Anthropic's `stop_sequences` and Gemini's
/// `stopSequences`). `None`/empty yields an empty list, which renders nothing.
/// <https://platform.openai.com/docs/api-reference/chat/create#chat-create-stop>
fn parse_chat_stop(value: Option<serde_json::Value>) -> Vec<String> {
    match value {
        Some(serde_json::Value::String(s)) => vec![s],
        Some(serde_json::Value::Array(items)) => items
            .into_iter()
            .filter_map(|v| match v {
                serde_json::Value::String(s) => Some(s),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// Promote a Chat Completions `tool_choice` into the canonical [`ToolChoice`],
/// removing it from `extra` when it maps to a known shape. Unmapped shapes
/// (e.g. `{ "type": "allowed_tools", … }`) are left untouched so they pass
/// through opaquely.
/// <https://platform.openai.com/docs/api-reference/chat/create#chat-create-tool_choice>
fn parse_chat_tool_choice(extra: &mut HashMap<String, serde_json::Value>) -> Option<ToolChoice> {
    let parsed = match extra.get("tool_choice")? {
        serde_json::Value::String(s) => match s.as_str() {
            "auto" => Some(ToolChoice::Auto),
            "required" => Some(ToolChoice::Required),
            "none" => Some(ToolChoice::None),
            _ => None,
        },
        serde_json::Value::Object(o)
            if o.get("type").and_then(|t| t.as_str()) == Some("function") =>
        {
            o.get("function")
                .and_then(|f| f.get("name"))
                .and_then(|n| n.as_str())
                .map(|name| ToolChoice::Tool {
                    name: name.to_string(),
                })
        }
        _ => None,
    };
    if parsed.is_some() {
        extra.remove("tool_choice");
    }
    parsed
}

/// Render the canonical [`ToolChoice`] into Chat Completions' native shape: the
/// bare strings `auto` / `required` / `none`, or a `{ type: "function",
/// function: { name } }` object to force one tool.
fn render_chat_tool_choice(tc: &ToolChoice) -> serde_json::Value {
    match tc {
        ToolChoice::Auto => serde_json::json!("auto"),
        ToolChoice::Required => serde_json::json!("required"),
        ToolChoice::None => serde_json::json!("none"),
        ToolChoice::Tool { name } => serde_json::json!({
            "type": "function",
            "function": { "name": name },
        }),
    }
}

/// Render one canonical content part into an OpenAI content-array element
/// (text + media). Reasoning / tool calls ride sibling fields, not the content
/// array, so they yield `None` here.
fn render_input_part(c: &Content) -> Option<serde_json::Value> {
    render_input_part_for_format(c, ChatFileFormat::OpenaiNested)
}

fn render_input_part_for_format(c: &Content, format: ChatFileFormat) -> Option<serde_json::Value> {
    match c {
        Content::Text { text, .. } => Some(serde_json::json!({ "type": "text", "text": text })),
        Content::File {
            media_type,
            data,
            filename,
            provider_metadata,
        } => Some(
            if format == ChatFileFormat::DeepseekFlat
                && (matches!(data, DataContent::ProviderFile { .. })
                    || filename.is_some()
                    || !media_type.starts_with("image/") && !media_type.starts_with("audio/")
                    || provider_namespace(provider_metadata, PROVIDER_ID_OPENAI)
                        .and_then(|fields| fields.get("filePart"))
                        .and_then(serde_json::Value::as_bool)
                        == Some(true))
            {
                let mut file = match data {
                    DataContent::ProviderFile { id } => {
                        serde_json::json!({"type":"file","file_id":id})
                    }
                    DataContent::Base64 { .. } => {
                        serde_json::json!({"type":"file","file_data":data_to_url(data,media_type)?})
                    }
                    DataContent::Url { .. } => return None,
                };
                if let Some(filename) = filename {
                    file["filename"] = filename.clone().into();
                }
                file
            } else if media_type.starts_with("image/") {
                // <https://platform.openai.com/docs/guides/vision>
                // Chat images have no `file_id` form; admission refuses a
                // provider file reference here.
                let mut image_url = serde_json::Map::new();
                image_url.insert("url".into(), data_to_url(data, media_type)?.into());
                // Restore the OpenAI `detail` hint from the `openai` namespace when
                // it round-tripped through `provider_metadata` (set by this
                // protocol's `parse_chat_part`).
                // <https://platform.openai.com/docs/guides/vision>
                if let Some(detail) = provider_namespace(provider_metadata, PROVIDER_ID_OPENAI)
                    .and_then(|o| o.get("detail"))
                {
                    image_url.insert("detail".into(), detail.clone());
                }
                serde_json::json!({
                    "type": "image_url",
                    "image_url": serde_json::Value::Object(image_url),
                })
            } else if let Some(format) = media_type.strip_prefix("audio/") {
                // <https://platform.openai.com/docs/guides/audio>
                let audio = match data {
                    DataContent::Base64 { data } => {
                        serde_json::json!({ "data": data, "format": format })
                    }
                    DataContent::Url { url } => serde_json::json!({ "url": url, "format": format }),
                    // Chat audio has no `file_id` form; admission refuses it.
                    DataContent::ProviderFile { .. } => return None,
                };
                serde_json::json!({ "type": "input_audio", "input_audio": audio })
            } else {
                // Documents (PDF, …) — OpenAI `file` part: inline `file_data` or a
                // provider `file_id`.
                // <https://developers.openai.com/api/docs/guides/file-inputs?api-mode=chat>
                let mut file = match data {
                    DataContent::ProviderFile { id } => serde_json::json!({ "file_id": id }),
                    DataContent::Base64 { .. } | DataContent::Url { .. } => {
                        serde_json::json!({ "file_data": data_to_url(data, media_type)? })
                    }
                };
                if let Some(name) = filename {
                    file["filename"] = serde_json::Value::String(name.clone());
                }
                serde_json::json!({ "type": "file", "file": file })
            },
        ),
        _ => None,
    }
}

/// Render a [`ToolResultOutput`] into the value of an OpenAI tool message's
/// `content` field. A multimodal [`ToolResultOutput::Content`] becomes a
/// content-part array (reusing [`render_input_part`]); every other variant
/// collapses to a plain string (the error variants lose their flag, which the
/// OpenAI tool wire cannot represent).
/// <https://platform.openai.com/docs/api-reference/chat/create#chat-create-messages>
fn render_tool_result_content(
    output: &ToolResultOutput,
    format: ChatFileFormat,
) -> serde_json::Value {
    match output {
        ToolResultOutput::Content { value } => {
            let parts: Vec<serde_json::Value> = value
                .iter()
                .filter_map(tool_result_part_to_content)
                .filter_map(|c| render_input_part_for_format(&c, format))
                .collect();
            parts.into()
        }
        other => render_tool_result_output(other).into(),
    }
}

/// Lift a [`ToolResultContentPart`] into a canonical [`Content`] so the shared
/// [`render_input_part`] media renderer can be reused for tool-result content.
/// Returns `None` for a provider file reference: the OpenAI Chat Completions
/// `content` parts (`text` / `image_url` / `input_audio` / `file{file_data}`)
/// have no bare-`file_id` form, so a [`ToolResultContentPart::FileId`] has no
/// faithful representation here and is dropped rather than fabricated.
/// <https://platform.openai.com/docs/api-reference/chat/create#chat-create-messages>
fn tool_result_part_to_content(part: &ToolResultContentPart) -> Option<Content> {
    match part {
        ToolResultContentPart::Text { text } => Some(Content::Text {
            text: text.clone(),
            provider_metadata: ProviderMetadata::new(),
        }),
        ToolResultContentPart::Media {
            media_type,
            data,
            filename,
            provider_metadata,
        } => Some(Content::File {
            media_type: media_type.clone(),
            data: data.clone(),
            filename: filename.clone(),
            provider_metadata: provider_metadata.clone(),
        }),
        ToolResultContentPart::FileId { media_type, id } => Some(Content::File {
            media_type: media_type
                .clone()
                .unwrap_or_else(|| "application/octet-stream".into()),
            data: DataContent::ProviderFile { id: id.clone() },
            filename: None,
            provider_metadata: ProviderMetadata::new(),
        }),
        ToolResultContentPart::ToolReference { .. } => None,
    }
}

fn render_message_for_format(
    m: &Message,
    format: ChatFileFormat,
) -> Result<Vec<serde_json::Value>> {
    if m.role == Role::Tool {
        // OpenAI tool messages carry `{tool_call_id, content}`. `content` is a
        // string, or a content-part array when the result is multimodal. The
        // wire has no error flag and no tool-name field, so an error output
        // degrades to its text/JSON string and `tool_name` is dropped.
        // <https://platform.openai.com/docs/api-reference/chat/create#chat-create-messages>
        if m.content.is_empty() {
            return Err(ModelError::invalid_request("tool message has no results"));
        }
        return m
            .content
            .iter()
            .map(|content| match content {
                Content::ToolResult {
                    call_id, output, ..
                } => {
                    let mut message = serde_json::json!({
                        "role": "tool",
                        "tool_call_id": call_id,
                        "content": render_tool_result_content(output, format),
                    });
                    if let Some(prefix) = m.prefix {
                        message["prefix"] = prefix.into();
                    }
                    Ok(message)
                }
                _ => Err(ModelError::invalid_request(
                    "Chat tool messages can only contain tool results",
                )),
            })
            .collect();
    }

    let mut obj = serde_json::Map::new();
    obj.insert("role".into(), role_str(m.role).into());
    if let Some(prefix) = m.prefix {
        obj.insert("prefix".into(), prefix.into());
    }

    // A single text block keeps its string form. Media and multiple text blocks
    // use an ordered parts array, preserving the original text boundaries.
    if m.content.iter().any(|c| matches!(c, Content::File { .. }))
        || m.content
            .iter()
            .filter(|c| matches!(c, Content::Text { .. }))
            .count()
            > 1
    {
        let parts: Vec<serde_json::Value> = m
            .content
            .iter()
            .filter_map(|content| render_input_part_for_format(content, format))
            .collect();
        obj.insert("content".into(), parts.into());
    } else {
        let text: String = m
            .content
            .iter()
            .filter_map(|c| match c {
                Content::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        obj.insert("content".into(), text.into());
    }

    let reasoning: String = m
        .content
        .iter()
        .filter_map(|c| match c {
            Content::Reasoning { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    if !reasoning.is_empty() {
        obj.insert("reasoning_content".into(), reasoning.into());
    }

    // Chat Completions has no provider-executed server-tool slot, so a
    // `provider_executed` call degrades to a plain `tool_calls` entry here (the
    // flag is dropped) — `..` ignores it deliberately.
    let tool_calls = m
        .content
        .iter()
        .filter_map(render_chat_tool_call)
        .collect::<Result<Vec<_>>>()?;
    if !tool_calls.is_empty() {
        obj.insert("tool_calls".into(), tool_calls.into());
    }
    Ok(vec![serde_json::Value::Object(obj)])
}

/// The finish of one complete (non-streaming) choice. A nonempty `refusal`
/// signals content-filter whatever `finish_reason` claims, so the caller can
/// surface it, except an explicit error terminal, which is never a success.
/// The receipt reads the same choice through this function, so the attempt
/// outcome and its recorded finish always agree.
pub fn complete_choice_finish(raw: &str, refusal: bool) -> Option<FinishReason> {
    parse_finish_reason(raw).map(|finish| match finish {
        FinishReason::Error(_) => finish,
        _ if refusal => FinishReason::ContentFilter,
        _ => finish,
    })
}

pub(crate) fn parse_finish_reason(s: &str) -> Option<FinishReason> {
    match s {
        "stop" | "end_turn" => Some(FinishReason::Stop),
        "length" | "max_tokens" => Some(FinishReason::Length),
        "tool_calls" | "function_call" => Some(FinishReason::ToolCalls),
        "content_filter" => Some(FinishReason::ContentFilter),
        // OpenAI-compatible gateways report an upstream failure inside an
        // HTTP 200 body this way; it is an error terminal, not a success.
        "error" => Some(FinishReason::Error(
            "chat completions finish_reason error".to_string(),
        )),
        other => Some(FinishReason::Other(other.to_string())),
    }
}

fn finish_reason_str(r: &FinishReason) -> String {
    match r {
        FinishReason::Stop => "stop".to_string(),
        FinishReason::Length => "length".to_string(),
        FinishReason::ToolCalls => "tool_calls".to_string(),
        FinishReason::ContentFilter => "content_filter".to_string(),
        FinishReason::Other(s) => s.clone(),
        FinishReason::Error(_) => "error".to_string(),
    }
}

/// Parse independently verifiable Chat usage, including on malformed content events.
pub fn parse_usage(value: &serde_json::Value) -> Option<Usage> {
    checked_usage(Some(value)).ok().flatten()
}

fn complete_usage(value: &serde_json::Value) -> Option<Usage> {
    use crate::conversion::protocol::usage::{MAX_TOKENS, chat_input, optional_number};
    let input = chat_input(value)?;
    let prompt_tokens = input.input?;
    let completion_tokens = optional_number(value.get("completion_tokens"))??;
    let output_details = value.get("completion_tokens_details");
    if output_details.is_some_and(|details| !details.is_object()) {
        return None;
    }
    let reasoning_tokens =
        optional_number(output_details.and_then(|details| details.get("reasoning_tokens")))?
            .unwrap_or(0);
    let cache_write = optional_number(
        value
            .get("prompt_tokens_details")
            .and_then(|details| details.get("cache_write_tokens")),
    )?
    .unwrap_or(0);
    let total = prompt_tokens
        .checked_add(completion_tokens)
        .filter(|n| *n <= MAX_TOKENS)?;
    if optional_number(value.get("total_tokens"))?.is_some_and(|reported| reported != total) {
        return None;
    }
    let usage = Usage {
        prompt_tokens,
        completion_tokens,
        reasoning_tokens,
        cache_read_tokens: input.cache_read.unwrap_or(0),
        cache_write_tokens: cache_write,
        web_search_count: 0,
        origin: UsageOrigin::ProviderReported,
        raw: Some(Box::new(value.clone())),
    };
    usage.normalized_buckets().ok()?;
    Some(usage)
}

/// Reject malformed reported counters without treating legitimate partial
/// observations as zero. In particular, a bad later snapshot must not leave an
/// earlier valid usage object looking like the successful final observation.
pub(crate) fn checked_usage(value: Option<&serde_json::Value>) -> Result<Option<Usage>> {
    use crate::conversion::protocol::usage::{MAX_TOKENS, chat_input, optional_number};
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let invalid = crate::conversion::protocol::usage::invalid;
    let input = chat_input(value).ok_or_else(invalid)?;
    let output = optional_number(value.get("completion_tokens")).ok_or_else(invalid)?;
    let total = optional_number(value.get("total_tokens")).ok_or_else(invalid)?;
    let detail = |container, field| {
        let Some(details) = value.get(container) else {
            return Ok(None);
        };
        if !details.is_object() {
            return Err(invalid());
        }
        optional_number(details.get(field)).ok_or_else(invalid)
    };
    let write = detail("prompt_tokens_details", "cache_write_tokens")?;
    let reasoning = detail("completion_tokens_details", "reasoning_tokens")?;
    let cached = input
        .cache_read
        .unwrap_or(0)
        .checked_add(write.unwrap_or(0))
        .filter(|cached| *cached <= MAX_TOKENS)
        .ok_or_else(invalid)?;
    if input.input.is_some_and(|input| cached > input)
        || matches!((output,reasoning),(Some(output),Some(reasoning)) if reasoning > output)
        || total.is_some_and(|total| {
            input.input.is_some_and(|input| input > total)
                || output.is_some_and(|output| output > total)
        })
        || matches!((input.input,output),(Some(input),Some(output)) if input.checked_add(output).is_none_or(|sum|sum > MAX_TOKENS))
        || matches!((input.input,output,total),(Some(input),Some(output),Some(total)) if input.checked_add(output)!=Some(total))
    {
        return Err(invalid());
    }
    if input.input.is_none() || output.is_none() {
        return Ok(None);
    }
    complete_usage(value).map(Some).ok_or_else(invalid)
}

#[cfg(test)]
#[test]
fn parse_usage_retains_provider_payload_and_origin() {
    use crate::types::UsageOrigin;

    let raw = serde_json::json!({
        "prompt_tokens": 12,
        "completion_tokens": 4,
        "prompt_tokens_details": { "cached_tokens": 5 },
        "provider_extension": { "billing_tier": "priority" }
    });

    let usage = parse_usage(&raw).expect("usage present");
    assert_eq!(usage.origin, UsageOrigin::ProviderReported);
    assert_eq!(usage.raw.as_deref(), Some(&raw));
}

fn render_usage(usage: &Usage) -> serde_json::Value {
    let mut obj = serde_json::json!({
        "prompt_tokens": usage.prompt_tokens,
        "completion_tokens": usage.completion_tokens,
        "total_tokens": usage.total(),
    });
    if usage.reasoning_tokens > 0 {
        obj["completion_tokens_details"] =
            serde_json::json!({ "reasoning_tokens": usage.reasoning_tokens });
    }
    if usage.cache_read_tokens > 0 || usage.cache_write_tokens > 0 {
        let mut details = serde_json::Map::new();
        if usage.cache_read_tokens > 0 {
            details.insert("cached_tokens".to_string(), usage.cache_read_tokens.into());
        }
        if usage.cache_write_tokens > 0 {
            details.insert(
                "cache_write_tokens".to_string(),
                usage.cache_write_tokens.into(),
            );
        }
        obj["prompt_tokens_details"] = serde_json::Value::Object(details);
    }
    // Restore only qualified source-native counters, never arbitrary raw usage
    // keys. A transformed or cross-wire Usage cannot borrow stale DeepSeek facts.
    if let Some(raw) = usage.raw.as_deref()
        && let Some(input) = crate::conversion::protocol::usage::chat_input(raw)
        && input.input == Some(usage.prompt_tokens)
        && input.cache_read.unwrap_or(0) == usage.cache_read_tokens
    {
        for name in ["prompt_cache_hit_tokens", "prompt_cache_miss_tokens"] {
            if let Some(value) = raw.get(name) {
                obj[name] = value.clone();
            }
        }
        if input.cache_read == Some(0) {
            obj["prompt_tokens_details"]["cached_tokens"] = 0.into();
        }
    }
    obj
}

// ===== streaming =====

/// Decodes Chat Completions `data:` SSE chunks into canonical stream parts. Explicit
/// state machine — unknown chunk shapes are ignored, never panicked on.
#[derive(Default)]
struct ChatStreamDecoder {
    /// Remembers the tool-call id per `index` (only the first chunk of a call
    /// carries `id`) so the canonical `ToolCallDelta.id` is stable across the
    /// continuation chunks.
    tool_ids: Vec<String>,
    tool_names: Vec<Option<String>>,
    done: bool,
    /// Chat providers commonly emit `finish_reason`, then a usage-only chunk,
    /// then `[DONE]`. Hold the terminal until the sentinel/EOF so the trailing
    /// authoritative usage remains reachable by the pipeline.
    pending_finish: Option<FinishReason>,
    /// Whether the one-shot [`StreamPart::ResponseStarted`] has been emitted.
    /// Every chunk repeats the top-level `id`; we surface it only once.
    response_started_emitted: bool,
    usage_snapshots: crate::conversion::protocol::usage::Snapshots,
    final_usage_available: bool,
}

impl ChatStreamDecoder {
    fn finish_turn(&mut self) -> Vec<StreamPart> {
        let Some(reason) = self.pending_finish.take() else {
            return Vec::new();
        };
        let complete = matches!(reason, FinishReason::Stop | FinishReason::ToolCalls);
        let mut parts = Vec::new();
        if self.usage_snapshots.reported()
            && !(self.final_usage_available && self.usage_snapshots.final_available())
        {
            parts.push(StreamPart::UsageUnavailable);
        }
        parts.extend(
            self.tool_ids
                .iter()
                .zip(&self.tool_names)
                .filter(|(id, name)| !id.is_empty() && name.is_some())
                .map(|(id, _)| StreamPart::ToolCallEnd {
                    id: id.clone(),
                    boundary: ToolCallBoundary::Turn { complete },
                }),
        );
        parts.push(StreamPart::Finish { reason });
        parts
    }
}

impl StreamDecoder for ChatStreamDecoder {
    fn pending_terminal(&self) -> Option<StreamPart> {
        self.pending_finish
            .clone()
            .map(|reason| StreamPart::Finish { reason })
    }

    fn decode(&mut self, event: &SseEvent) -> Result<Vec<StreamPart>> {
        let data = event.data.trim();
        let named_error = event.event.as_deref() == Some("error");
        if self.done {
            return if !named_error && (data.is_empty() || data == "[DONE]") {
                Ok(Vec::new())
            } else {
                Err(ModelError::InvalidResponse {
                    message: "Chat stream continued after its terminal".into(),
                    usage: None,
                })
            };
        }
        if data.is_empty() && !named_error {
            return Ok(Vec::new());
        }
        if data == "[DONE]" && !named_error {
            self.done = true;
            return Ok(self.finish_turn());
        }
        let chunk: serde_json::Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(_) if named_error => {
                return Err(ModelError::Provider {
                    status: 502,
                    message: "chat completions stream error".to_string(),
                });
            }
            // A non-JSON keepalive / comment line — ignore, do not error.
            Err(_) => return Ok(Vec::new()),
        };

        let mut usage = match checked_usage(chunk.get("usage")) {
            Ok(usage) => usage,
            Err(error) => {
                self.pending_finish = None;
                self.done = true;
                return Err(error);
            }
        };
        let mut snapshot_complete = None;
        if let Some(raw) = chunk.get("usage").filter(|value| !value.is_null()) {
            let input = crate::conversion::protocol::usage::chat_input(raw)
                .ok_or_else(crate::conversion::protocol::usage::invalid)?;
            let number = |value| {
                crate::conversion::protocol::usage::optional_number(value)
                    .ok_or_else(crate::conversion::protocol::usage::invalid)
            };
            let values = [
                input.input,
                number(raw.get("completion_tokens"))?,
                input.cache_read,
                number(
                    raw.get("prompt_tokens_details")
                        .and_then(|value| value.get("cache_write_tokens")),
                )?,
                number(
                    raw.get("completion_tokens_details")
                        .and_then(|value| value.get("reasoning_tokens")),
                )?,
                input.miss_bound(),
                number(raw.get("total_tokens"))?,
            ];
            // Chat snapshots do not have Messages' documented partial-merge
            // contract. A final snapshot must cover formerly reported billable
            // dimensions, not turn their absence into zero or reuse old totals.
            let complete = usage.is_some()
                && self.usage_snapshots.values[..5]
                    .iter()
                    .zip(&values[..5])
                    .all(|(previous, current)| previous.is_none() || current.is_some());
            if let Err(error) = self.usage_snapshots.observe_chat(values, complete) {
                self.pending_finish = None;
                self.done = true;
                return Err(error);
            }
            if values.iter().any(Option::is_some) {
                snapshot_complete = Some(complete);
            }
        }
        // Error events can report independently paid usage too. Validate those
        // same counters before their provider verdict; invalid usage must not
        // bypass monotonicity and retain an older canonical settlement.
        let error = chunk.get("error").filter(|value| !value.is_null());
        if error.is_some() || named_error {
            let status = error
                .and_then(|value| value.get("status").or_else(|| value.get("statusCode")))
                .or_else(|| chunk.get("status").or_else(|| chunk.get("statusCode")))
                .and_then(serde_json::Value::as_u64)
                .filter(|status| (400..=599).contains(status))
                .map_or(502, |status| status as u16);
            self.pending_finish = None;
            self.done = true;
            return Err(ModelError::Provider {
                status,
                message: "chat completions stream error".to_string(),
            });
        }
        let projected = (|| {
            let mut parts = Vec::new();
            // Surface the upstream response id once, before any deltas. Every
            // chunk repeats the top-level `id` (`chatcmpl-...`); we emit it a
            // single time for observability. Not in the Chat Completions object's
            // delta — purely the envelope id.
            // <https://platform.openai.com/docs/api-reference/chat/streaming>
            if !self.response_started_emitted
                && let Some(id) = chunk
                    .get("id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
            {
                self.response_started_emitted = true;
                parts.push(StreamPart::ResponseStarted {
                    id: id.to_string(),
                    source_protocol: ApiProtocol::ChatCompletions,
                });
            }
            if let Some(choice) = chunk
                .get("choices")
                .and_then(|c| c.as_array())
                .and_then(|c| c.first())
            {
                if let Some(delta) = choice.get("delta") {
                    if delta
                        .get("extra_content")
                        .and_then(|extra| extra.get("google"))
                        .is_some()
                    {
                        return Err(ModelError::invalid_request(
                            "message-level Google continuity is not supported",
                        ));
                    }
                    if let Some(text) = delta.get("content").and_then(|c| c.as_str())
                        && !text.is_empty()
                    {
                        parts.push(StreamPart::TextDelta {
                            text: text.to_string(),
                        });
                    }
                    if let Some(reasoning) = reasoning_text(delta) {
                        parts.push(StreamPart::ReasoningDelta {
                            text: reasoning.to_string(),
                            source_kind: None,
                        });
                    }
                    if let Some(tool_calls) = delta.get("tool_calls").and_then(|t| t.as_array()) {
                        for tc in tool_calls {
                            let idx =
                                tc.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                            let id = tc.get("id").and_then(|i| i.as_str());
                            let name = tc
                                .get("function")
                                .and_then(|f| f.get("name"))
                                .and_then(|n| n.as_str())
                                // Some OpenAI-compatible upstreams (e.g. Kimi / DeepSeek
                                // serving stacks that emit `functions.<name>:<idx>` tool
                                // ids) re-send `"name":""` on every argument-continuation
                                // chunk. An empty string is not a name announcement, so
                                // normalize it to `None` — otherwise a downstream encoder
                                // reads it as the start of a *new* tool call.
                                .filter(|n| !n.is_empty());
                            let args = tc
                                .get("function")
                                .and_then(|f| f.get("arguments"))
                                .and_then(|a| a.as_str())
                                .unwrap_or("");
                            while self.tool_ids.len() <= idx {
                                self.tool_ids.push(String::new());
                                self.tool_names.push(None);
                            }
                            if let Some(id) = id.filter(|id| !id.is_empty()) {
                                if (!self.tool_ids[idx].is_empty() && self.tool_ids[idx] != id)
                                    || self
                                        .tool_ids
                                        .iter()
                                        .enumerate()
                                        .any(|(other, known)| other != idx && known == id)
                                {
                                    return Err(ModelError::InvalidResponse {
                                        message: "Chat tool call identity changed or was reused"
                                            .into(),
                                        usage: None,
                                    });
                                }
                                self.tool_ids[idx] = id.to_owned();
                            }
                            let name = match (name, &self.tool_names[idx]) {
                                (Some(name), Some(known)) if known != name => {
                                    return Err(ModelError::InvalidResponse {
                                        message: "Chat tool name changed within one call".into(),
                                        usage: None,
                                    });
                                }
                                (Some(name), None) => {
                                    self.tool_names[idx] = Some(name.to_owned());
                                    Some(name.to_owned())
                                }
                                _ => None,
                            };
                            parts.push(StreamPart::ToolCallDelta {
                                id: self.tool_ids[idx].clone(),
                                name,
                                arguments: args.to_string(),
                                provider_metadata: parse_google_chat_metadata(
                                    tc.get("extra_content"),
                                )?,
                            });
                        }
                    }
                    // Streamed web-search citations arrive on `delta.annotations`
                    // (same `url_citation` shape as the non-streaming response).
                    // Each becomes one whole `StreamPart::Source`; the id is
                    // synthesized from the url + this chunk's annotation index.
                    // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/chat/openai-chat-language-model.ts>
                    for content in parse_chat_annotations(delta.get("annotations")) {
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
                }
                if let Some(reason) = choice
                    .get("finish_reason")
                    .and_then(|f| f.as_str())
                    .and_then(parse_finish_reason)
                {
                    self.pending_finish = Some(reason);
                    self.final_usage_available = snapshot_complete.unwrap_or(false);
                }
            }
            if let Some(usage) = usage.take() {
                // A snapshot can accompany content, finish, or a usage-only chunk.
                parts.push(StreamPart::Usage { usage });
            }
            if self.pending_finish.is_some()
                && let Some(complete) = snapshot_complete
            {
                self.final_usage_available = complete;
            }
            Ok(parts)
        })();
        projected.map_err(|error| {
            self.pending_finish = None;
            self.done = true;
            match error {
                ModelError::InvalidUsage { .. }
                | ModelError::Provider { .. }
                | ModelError::PolicyViolation { .. } => error,
                ModelError::InvalidResponse {
                    message,
                    usage: reported,
                } => ModelError::InvalidResponse {
                    message,
                    usage: reported.or_else(|| usage.take().map(Box::new)),
                },
                other => ModelError::InvalidResponse {
                    message: other.to_string(),
                    usage: usage.take().map(Box::new),
                },
            }
        })
    }

    fn finish(&mut self) -> Result<Vec<StreamPart>> {
        if self.done {
            return Ok(Vec::new());
        }
        self.done = true;
        Ok(self.finish_turn())
    }
}

/// Per tool-call streaming state for the Chat Completions encoder. The slot's
/// position in [`ChatStreamEncoder::tool_calls`] is its `tool_calls[].index`,
/// assigned in first-seen order so parallel tool calls stay distinct and stable.
struct ChatToolCallState {
    /// Upstream tool-call id, the key used to group continuation deltas.
    id: String,
    /// Whether the opening chunk (the one carrying `function.name`) was emitted.
    opened: bool,
    /// Argument fragments seen before the name arrived, replayed on the opening
    /// chunk so nothing is lost while the call is held back.
    pending_args: String,
    /// Continuity that arrived before the opening name, or on a later delta.
    extra_content: Option<serde_json::Value>,
}

/// Encodes canonical stream parts into Chat Completions `data:` SSE chunks.
struct ChatStreamEncoder {
    request_id: String,
    model: String,
    role_sent: bool,
    /// Per tool-call state, keyed by id and ordered by first sight.
    tool_calls: Vec<ChatToolCallState>,
    pending_usage: Option<Usage>,
    usage_unavailable: bool,
}

impl ChatStreamEncoder {
    /// Index (= `tool_calls[].index`) for a tool-call id, creating its state on
    /// first sight.
    fn tool_call_index(&mut self, id: &str) -> usize {
        if let Some(pos) = self.tool_calls.iter().position(|s| s.id == id) {
            pos
        } else {
            self.tool_calls.push(ChatToolCallState {
                id: id.to_string(),
                opened: false,
                pending_args: String::new(),
                extra_content: None,
            });
            self.tool_calls.len() - 1
        }
    }
}

impl ChatStreamEncoder {
    fn chunk(&self, delta: serde_json::Value, finish: Option<&str>) -> SseFrame {
        let data = serde_json::json!({
            "id": self.request_id,
            "object": "chat.completion.chunk",
            "model": self.model,
            "choices": [{
                "index": 0,
                "delta": delta,
                "finish_reason": finish,
            }],
        });
        SseFrame::Event {
            event: None,
            data: data.to_string(),
        }
    }

    fn usage_chunk(&self, usage: &Usage) -> SseFrame {
        SseFrame::Event {
            event: None,
            data: serde_json::json!({
                "id": self.request_id,
                "object": "chat.completion.chunk",
                "model": self.model,
                "choices": [],
                "usage": render_usage(usage),
            })
            .to_string(),
        }
    }
}

impl ChatStreamEncoder {
    /// Build a fresh `delta` map, injecting the one-shot `role: assistant`
    /// marker on the first call. Only the arms that actually emit a chunk
    /// call this, so a no-op part (`Usage` / `ResponseStarted`) never
    /// consumes the role marker — it must ride the first real content chunk.
    fn open_delta(&mut self) -> serde_json::Map<String, serde_json::Value> {
        let mut delta = serde_json::Map::new();
        if !self.role_sent {
            delta.insert("role".into(), "assistant".into());
            self.role_sent = true;
        }
        delta
    }
}

impl StreamEncoder for ChatStreamEncoder {
    fn encode(&mut self, part: &StreamPart) -> Result<Vec<SseFrame>> {
        crate::conversion::protocol::reject_unrepresentable_native_reasoning_part(
            part,
            &ApiProtocol::ChatCompletions,
        )?;
        let mut frames = Vec::new();
        match part {
            StreamPart::ResponsesOutputItemStart { .. } => {}
            StreamPart::ResponsesVideo { .. } => {
                return Err(ModelError::invalid_request(
                    "native video has no Chat stream projection",
                ));
            }
            // Shared output admission above rejects native Responses items.
            StreamPart::ResponsesItem { .. } => {}
            StreamPart::TextDelta { text } => {
                let mut delta = self.open_delta();
                delta.insert("content".into(), text.clone().into());
                frames.push(self.chunk(serde_json::Value::Object(delta), None));
            }
            StreamPart::ReasoningDelta { text, .. } => {
                let mut delta = self.open_delta();
                delta.insert("reasoning_content".into(), text.clone().into());
                frames.push(self.chunk(serde_json::Value::Object(delta), None));
            }
            StreamPart::ToolCallEnd { .. } => {}
            StreamPart::ToolCallDelta {
                id,
                name,
                arguments,
                provider_metadata,
            } => {
                let index = self.tool_call_index(id);
                let name = name.as_deref().filter(|n| !n.is_empty());

                // The Vercel AI SDK (`@ai-sdk/openai-compatible`) and other
                // strict clients reject the FIRST streamed `tool_calls` chunk for
                // a given index unless its `function.name` is a string. Some
                // OpenAI-compatible upstreams (e.g. DeepSeek / Kimi) send that
                // first delta with only `id` + partial `arguments` and deliver
                // `name` in a later delta, so hold the call's opening chunk back
                // — buffering argument fragments — until the name arrives, then
                // emit one named opening chunk. Like the Generate Content encoder
                // buffers a tool call until complete, and consistent with the
                // Responses / Messages encoders only opening a call on a
                // non-empty name (both added in #552).
                // <https://github.com/anomalyco/opencode/issues/24137>
                let mut opening_name: Option<String> = None;
                let mut out_args: Option<String> = None;
                let extra = google_chat_extra_content(provider_metadata)?;
                let mut out_extra = None;
                if let Some(state) = self.tool_calls.get_mut(index) {
                    if let Some(extra) = &extra {
                        if state
                            .extra_content
                            .as_ref()
                            .is_some_and(|saved| saved != extra)
                        {
                            return Err(ModelError::invalid_request(
                                "tool delta changed Google continuity metadata",
                            ));
                        }
                        state.extra_content = Some(extra.clone());
                    }
                    if state.opened {
                        if !arguments.is_empty() {
                            out_args = Some(arguments.clone());
                        }
                        out_extra = extra;
                    } else if let Some(name) = name {
                        let mut args = std::mem::take(&mut state.pending_args);
                        args.push_str(arguments);
                        state.opened = true;
                        opening_name = Some(name.to_string());
                        out_args = Some(args);
                        out_extra = state.extra_content.clone();
                    } else {
                        state.pending_args.push_str(arguments);
                    }
                }

                if opening_name.is_some() || out_args.is_some() || out_extra.is_some() {
                    let mut function = serde_json::Map::new();
                    if let Some(name) = opening_name {
                        function.insert("name".into(), name.into());
                    }
                    function.insert("arguments".into(), out_args.unwrap_or_default().into());
                    let mut call = serde_json::json!({
                        "index": index, "id": id, "type":"function",
                        "function":serde_json::Value::Object(function),
                    });
                    if let (Some(object), Some(extra)) = (call.as_object_mut(), out_extra) {
                        object.insert("extra_content".into(), extra);
                    }
                    let mut delta = self.open_delta();
                    delta.insert("tool_calls".into(), serde_json::json!([call]));
                    frames.push(self.chunk(serde_json::Value::Object(delta), None));
                }
            }
            StreamPart::Usage { usage } => {
                if !self.usage_unavailable {
                    self.pending_usage = Some(usage.clone());
                }
            }
            StreamPart::UsageUnavailable => {
                self.usage_unavailable = true;
                self.pending_usage = None;
            }
            StreamPart::File { .. } => {
                // Chat Completions streaming has no native file-output frame
                // (image generation is a separate API), so a generated file is
                // surfaced only on the non-streaming path. Documented limitation.
            }
            StreamPart::ServerToolCall { .. } | StreamPart::ServerToolResult { .. } => {
                // Chat Completions has no server-tool / MCP wire form (cf. the
                // provider-defined-tool drop on this wire), and emitting a
                // `tool_calls` delta would make the client try to execute a tool
                // BitRouter already ran. Router-executed tool activity is
                // therefore dropped here; the model's narration and final answer
                // still stream. Documented limitation.
            }
            StreamPart::TextStart { .. }
            | StreamPart::TextEnd { .. }
            | StreamPart::ReasoningStart { .. }
            | StreamPart::ReasoningEnd { .. } => {
                // Coarse wire: Chat Completions frames no content blocks (deltas
                // are a flat run on one `choices[0].delta`), so block-lifecycle
                // markers have no native frame and re-encode to nothing.
            }
            StreamPart::Source { source, .. } => {
                // Re-attach a streamed citation as a `delta.annotations[]`
                // `url_citation` chunk — the location the decoder reads. Only a
                // URL source has a Chat representation; a document citation is
                // dropped here (no `url_citation` form on this wire).
                // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/chat/openai-chat-language-model.ts>
                if let Source::Url { url, title, .. } = source {
                    let mut cite = serde_json::Map::new();
                    cite.insert("url".into(), url.clone().into());
                    if let Some(title) = title {
                        cite.insert("title".into(), title.clone().into());
                    }
                    let mut delta = self.open_delta();
                    delta.insert(
                        "annotations".into(),
                        serde_json::json!([{
                            "type": "url_citation",
                            "url_citation": serde_json::Value::Object(cite),
                        }]),
                    );
                    frames.push(self.chunk(serde_json::Value::Object(delta), None));
                }
            }
            StreamPart::ResponseStarted { .. } => {
                // Observability-only metadata (upstream response id); not
                // forwarded to the client. Crucially this arm does NOT call
                // `open_delta`, so the role marker still rides the first real
                // content chunk even when `ResponseStarted` arrives first.
            }
            // Response-level provider data of another wire has no Chat field.
            StreamPart::ResponseMetadata { .. } => {}
            StreamPart::Finish { reason } => {
                let delta = self.open_delta();
                let reason_str = finish_reason_str(reason);
                frames.push(self.chunk(serde_json::Value::Object(delta), Some(&reason_str)));
                if let Some(usage) = self.pending_usage.take() {
                    frames.push(self.usage_chunk(&usage));
                }
            }
            StreamPart::ResponseCompleted {
                status,
                usage,
                finish_reason,
                ..
            } => {
                // Inbound was Responses; Chat has no response-completed
                // concept — terminate with a finish chunk derived from status.
                let reason = if status == "incomplete" {
                    FinishReason::Length
                } else {
                    FinishReason::Stop
                };
                let delta = self.open_delta();
                let reason_str = finish_reason_str(finish_reason.as_ref().unwrap_or(&reason));
                frames.push(self.chunk(serde_json::Value::Object(delta), Some(&reason_str)));
                let usage = if self.usage_unavailable {
                    None
                } else {
                    usage.clone().or_else(|| self.pending_usage.take())
                };
                if let Some(usage) = usage {
                    frames.push(self.usage_chunk(&usage));
                }
            }
        }
        Ok(frames)
    }

    fn encode_error(&mut self, message: &str) -> Vec<SseFrame> {
        // Chat Completions surfaces a mid-stream error as a chunk carrying an `error`
        // object, followed by the `[DONE]` sentinel.
        vec![
            SseFrame::Event {
                event: None,
                data: serde_json::json!({
                    "error": { "message": message, "type": "upstream_error" }
                })
                .to_string(),
            },
            SseFrame::Event {
                event: None,
                data: "[DONE]".to_string(),
            },
        ]
    }

    fn encode_stream_error(&mut self, error: &StreamError) -> Vec<SseFrame> {
        vec![
            SseFrame::Event {
                event: None,
                data: serde_json::json!({
                    "error": {
                        "message": error.message,
                        "type": error.error_type,
                        "code": error.code,
                    }
                })
                .to_string(),
            },
            SseFrame::Event {
                event: None,
                data: "[DONE]".to_string(),
            },
        ]
    }

    fn finish(&mut self) -> Result<Vec<SseFrame>> {
        // Chat Completions terminates the stream with a literal `[DONE]` sentinel.
        Ok(vec![SseFrame::Event {
            event: None,
            data: "[DONE]".to_string(),
        }])
    }
}

#[cfg(test)]
mod reasoning_alias_tests {
    use super::*;
    use serde_json::{Value, json};

    fn encode_parts(
        encoder: &mut dyn StreamEncoder,
        parts: &[StreamPart],
    ) -> std::result::Result<Vec<Value>, Box<dyn std::error::Error>> {
        let mut chunks = Vec::new();
        for part in parts {
            for frame in encoder.encode(part)? {
                let SseFrame::Event { event: None, data } = frame else {
                    return Err("expected an unnamed Chat data event".into());
                };
                chunks.push(serde_json::from_str(&data)?);
            }
        }
        Ok(chunks)
    }

    #[test]
    fn response_and_stream_reasoning_alias_precedence_match()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let cases = [
            (json!({"reasoning_content": "first"}), Some("first")),
            (json!({"reasoning": "second"}), Some("second")),
            (json!({"thinking": "third"}), Some("third")),
            (
                json!({"reasoning_content": "first", "reasoning": "second", "thinking": "third"}),
                Some("first"),
            ),
            (
                json!({"reasoning_content": "", "reasoning": "second", "thinking": "third"}),
                Some("second"),
            ),
            (
                json!({"reasoning_content": null, "reasoning": "second", "thinking": "third"}),
                Some("second"),
            ),
            (
                json!({"reasoning_content": "", "reasoning": null, "thinking": "third"}),
                Some("third"),
            ),
            (
                json!({"reasoning_content": null, "reasoning": "", "thinking": "third"}),
                Some("third"),
            ),
            (
                json!({"reasoning_content": 7, "reasoning": false, "thinking": "third"}),
                Some("third"),
            ),
            (
                json!({"reasoning_content": " \n", "reasoning": "second"}),
                Some(" \n"),
            ),
            (
                json!({"reasoning_content": "", "reasoning": null, "thinking": ""}),
                None,
            ),
            (
                json!({"reasoning_content": [], "reasoning": {}, "thinking": 7}),
                None,
            ),
            (json!({}), None),
        ];
        for (message, expected) in cases {
            let result = ChatCompletionsAdapter.parse_response(json!({
                "choices": [{"message": message, "finish_reason": "stop"}]
            }))?;
            let reasoning: Vec<_> = result
                .content
                .iter()
                .filter_map(|content| match content {
                    Content::Reasoning { text, .. } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(reasoning, expected.into_iter().collect::<Vec<_>>());
            assert_eq!(result.content.len(), usize::from(expected.is_some()));

            let mut decoder = ChatCompletionsAdapter.stream_decoder();
            let parts = decoder.decode(&SseEvent {
                event: None,
                data: json!({"choices": [{"delta": message}]}).to_string(),
            })?;
            let reasoning: Vec<_> = parts
                .iter()
                .filter_map(|part| match part {
                    StreamPart::ReasoningDelta {
                        text,
                        source_kind: None,
                    } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(reasoning, expected.into_iter().collect::<Vec<_>>());
            assert_eq!(parts.len(), usize::from(expected.is_some()));
            let mut encoder = ChatCompletionsAdapter.stream_encoder("alias-case", "fixture/model");
            let chunks = encode_parts(encoder.as_mut(), &parts)?;
            assert_eq!(chunks.len(), usize::from(expected.is_some()));
            for chunk in chunks {
                assert_eq!(
                    chunk["choices"][0]["delta"],
                    json!({
                        "role": "assistant", "reasoning_content": expected
                    })
                );
            }
        }
        Ok(())
    }

    #[test]
    fn stream_reasoning_alias_fragments_preserve_usage_and_finish()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        for alias in ["reasoning_content", "reasoning", "thinking"] {
            for sentinel in [true, false] {
                let mut decoder = ChatCompletionsAdapter.stream_decoder();
                let mut encoder =
                    ChatCompletionsAdapter.stream_encoder("alias-turn", "fixture/model");
                let mut chunks = Vec::new();
                for text in ["思考", "🧠", "e", "\u{301}"] {
                    let parts = decoder.decode(&SseEvent {
                        event: None,
                        data: json!({"choices": [{"delta": {(alias): text}}]}).to_string(),
                    })?;
                    assert!(matches!(parts.as_slice(), [StreamPart::ReasoningDelta {
                        text: actual, source_kind: None
                    }] if actual == text));
                    chunks.extend(encode_parts(encoder.as_mut(), &parts)?);
                }
                let parts = decoder.decode(&SseEvent {
                    event: None,
                    data: json!({"choices": [{
                        "delta": {(alias): "。", "content": "答案"}, "finish_reason": "stop"
                    }]})
                    .to_string(),
                })?;
                assert!(matches!(parts.as_slice(), [
                    StreamPart::TextDelta { text }, StreamPart::ReasoningDelta { text: reasoning, source_kind: None }
                ] if text == "答案" && reasoning == "。"));
                chunks.extend(encode_parts(encoder.as_mut(), &parts)?);
                let raw_usage = json!({
                    "prompt_tokens": 12, "completion_tokens": 9, "total_tokens": 21,
                    "completion_tokens_details": {"reasoning_tokens": 7}
                });
                let parts = decoder.decode(&SseEvent {
                    event: None,
                    data: json!({"choices": [], "usage": raw_usage}).to_string(),
                })?;
                assert!(matches!(parts.as_slice(), [StreamPart::Usage { usage }]
                    if usage.prompt_tokens == 12 && usage.completion_tokens == 9
                        && usage.reasoning_tokens == 7 && usage.origin == UsageOrigin::ProviderReported
                        && usage.raw.as_deref() == Some(&raw_usage)));
                assert!(encode_parts(encoder.as_mut(), &parts)?.is_empty());
                let terminal = if sentinel {
                    decoder.decode(&SseEvent {
                        event: None,
                        data: "[DONE]".into(),
                    })?
                } else {
                    decoder.finish()?
                };
                assert!(matches!(
                    terminal.as_slice(),
                    [StreamPart::Finish {
                        reason: FinishReason::Stop
                    }]
                ));
                chunks.extend(encode_parts(encoder.as_mut(), &terminal)?);
                assert!(decoder.finish()?.is_empty());
                let fragments: Vec<_> = chunks
                    .iter()
                    .filter_map(|chunk| chunk["choices"][0]["delta"]["reasoning_content"].as_str())
                    .collect();
                assert_eq!(fragments, ["思考", "🧠", "e", "\u{301}", "。"]);
                assert_eq!(fragments.concat(), "思考🧠e\u{301}。");
                let answers: Vec<_> = chunks
                    .iter()
                    .filter_map(|chunk| chunk["choices"][0]["delta"]["content"].as_str())
                    .collect();
                assert_eq!(answers, ["答案"]);
                assert_eq!(chunks.len(), 8);
                assert_eq!(chunks[6]["choices"][0]["finish_reason"], "stop");
                assert_eq!(chunks[7]["choices"], json!([]));
                assert_eq!(chunks[7]["usage"], raw_usage);
                assert!(chunks.iter().all(|chunk| {
                    chunk["choices"][0]["delta"].get("reasoning").is_none()
                        && chunk["choices"][0]["delta"].get("thinking").is_none()
                }));
                assert_eq!(
                    encoder.finish()?,
                    vec![SseFrame::Event {
                        event: None,
                        data: "[DONE]".into()
                    }]
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod trailing_usage_tests {
    use super::*;

    #[test]
    fn decoder_keeps_trailing_usage_reachable_before_finish() -> Result<()> {
        let mut decoder = ChatStreamDecoder::default();
        let finish = decoder.decode(&SseEvent {
            event: None,
            data: serde_json::json!({
                "id": "chatcmpl-audit",
                "choices": [{"delta": {}, "finish_reason": "stop"}]
            })
            .to_string(),
        })?;
        assert!(
            finish
                .iter()
                .all(|part| !matches!(part, StreamPart::Finish { .. }))
        );

        let usage = decoder.decode(&SseEvent {
            event: None,
            data: serde_json::json!({
                "id": "chatcmpl-audit",
                "choices": [],
                "usage": {"prompt_tokens": 12, "completion_tokens": 7}
            })
            .to_string(),
        })?;
        assert!(matches!(
            usage.as_slice(),
            [StreamPart::Usage { usage }]
                if usage.prompt_tokens == 12 && usage.completion_tokens == 7
        ));

        let terminal = decoder.decode(&SseEvent {
            event: None,
            data: "[DONE]".to_owned(),
        })?;
        assert!(matches!(
            terminal.as_slice(),
            [StreamPart::Finish {
                reason: FinishReason::Stop
            }]
        ));
        Ok(())
    }
}

#[cfg(test)]
mod stream_error_tests {
    use super::*;

    #[test]
    fn top_level_error_frame_is_not_ignored() {
        let mut decoder = ChatStreamDecoder::default();
        let error = decoder.decode(&SseEvent {
            event: None,
            data: serde_json::json!({
                "error": {"message": "upstream failed", "status": 503}
            })
            .to_string(),
        });
        assert!(matches!(
            error,
            Err(ModelError::Provider { status: 503, .. })
        ));
    }

    #[test]
    fn named_error_frame_preserves_byok_auth_status() {
        let mut decoder = ChatStreamDecoder::default();
        let error = decoder.decode(&SseEvent {
            event: Some("error".to_string()),
            data: serde_json::json!({"statusCode": 401, "message": "invalid key"}).to_string(),
        });
        assert!(matches!(
            error,
            Err(ModelError::Provider { status: 401, .. })
        ));
    }

    #[test]
    fn named_error_frame_with_plain_text_is_not_ignored() {
        let mut decoder = ChatStreamDecoder::default();
        let error = decoder.decode(&SseEvent {
            event: Some("error".to_string()),
            data: "upstream connection failed".to_string(),
        });
        assert!(matches!(
            error,
            Err(ModelError::Provider { status: 502, .. })
        ));
    }
}

#[cfg(test)]
mod hosted_web_tool_tests {
    use super::*;
    use crate::conversion::protocol::messages::MessagesAdapter;
    use crate::conversion::protocol::responses::ResponsesAdapter;
    use serde_json::json;

    #[test]
    fn explicit_bitrouter_web_tools_keep_server_ownership_on_all_wires() -> Result<()> {
        for kind in [
            "bitrouter:web_search",
            "bitrouter.web_search",
            "bitrouter:web_fetch",
            "bitrouter.web_fetch",
        ] {
            let declaration = json!({"type":kind,"name":"custom_display_name","backend":"fixture"});
            let requests: [(&dyn InboundAdapter, serde_json::Value); 3] = [
                (
                    &ChatCompletionsAdapter,
                    json!({"model":"fixture/model","messages":[],"tools":[declaration.clone()]}),
                ),
                (
                    &MessagesAdapter,
                    json!({"model":"fixture/model","max_tokens":64,"messages":[],"tools":[declaration.clone()]}),
                ),
                (
                    &ResponsesAdapter,
                    json!({"model":"fixture/model","input":"test","tools":[declaration]}),
                ),
            ];
            for (adapter, body) in requests {
                let prompt = adapter.parse_request(body)?;
                let Some(Tool::ProviderDefined { name, args, .. }) = prompt.tools.first() else {
                    return Err(ModelError::invalid_request(
                        "hosted web tool parsed as a client function",
                    ));
                };
                assert_eq!(name, kind);
                assert_eq!(args["backend"], "fixture");
            }
        }
        Ok(())
    }

    #[test]
    fn a_client_web_search_function_remains_client_executed() -> Result<()> {
        let prompt = ChatCompletionsAdapter.parse_request(json!({
            "model":"fixture/model", "messages":[],
            "tools":[{"type":"function","function":{"name":"web_search","parameters":{"type":"object"}}}]
        }))?;
        assert!(
            matches!(prompt.tools.first(), Some(Tool::Function { name, .. }) if name == "web_search")
        );
        Ok(())
    }
}
