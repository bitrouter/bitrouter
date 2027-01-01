//! Protocol conversion admission and projection rules.

use std::collections::HashSet;

use crate::conversion::conversion_report::{
    ConversionDisposition, ConversionEffect, ConversionIssue, ConversionLocation, ConversionReason,
    ConversionReport, ConversionStage,
};
use crate::conversion::error::{ModelError, Result};
use crate::types::{
    ApiProtocol, ChatCompletionsCompatibility, ChatFileFormat, Content, NativeReasoning, Prompt,
    ResponseFormat, Role, Tool, ToolChoice, ToolResultContentPart, ToolResultOutput,
    provider_namespace,
};

/// Responses reasoning items whose replay to one selected target the caller
/// proved, keyed by their non-empty `encrypted_content`. Only the producing
/// upstream credential can decrypt that content, so the proof is that this
/// target uses the credential that produced it. An empty set proves nothing.
#[derive(Clone, Default)]
pub struct ReasoningReplay {
    proven: HashSet<String>,
}

impl ReasoningReplay {
    /// Record that `encrypted_content` came from the selected target's credential.
    pub fn prove(&mut self, encrypted_content: String) {
        self.proven.insert(encrypted_content);
    }

    /// Whether this retained Responses item carries proven encrypted content.
    pub fn covers(&self, native: &NativeReasoning) -> bool {
        let NativeReasoning::Responses(item) = native else {
            return false;
        };
        item.get("type").and_then(serde_json::Value::as_str) == Some("reasoning")
            && encrypted_content(item).is_some_and(|content| self.proven.contains(content))
    }
}

/// The non-empty `encrypted_content` of a Responses reasoning item.
pub fn encrypted_content(item: &serde_json::Value) -> Option<&str> {
    item.get("encrypted_content")
        .and_then(serde_json::Value::as_str)
        .filter(|content| !content.is_empty())
}

/// Gateway admission and diagnostic construction for public conversion reports.
pub trait ReportAdmission {
    fn push_equivalent(
        &mut self,
        protocol: &ApiProtocol,
        location: ConversionLocation,
        reason: ConversionReason,
    );
    fn require_admitted(&self) -> Result<()>;
    fn push_ingress(
        &mut self,
        protocol: &ApiProtocol,
        location: ConversionLocation,
        reason: ConversionReason,
        effect: ConversionEffect,
    );
    fn push_projection(
        &mut self,
        protocol: &ApiProtocol,
        location: ConversionLocation,
        reason: ConversionReason,
        effect: ConversionEffect,
    );
    fn is_output_failure(&self) -> bool;
}

impl ReportAdmission for ConversionReport {
    fn push_equivalent(
        &mut self,
        protocol: &ApiProtocol,
        location: ConversionLocation,
        reason: ConversionReason,
    ) {
        self.admitted.push(ConversionIssue {
            stage: ConversionStage::RequestProjection,
            protocol: protocol.into(),
            location,
            reason,
            effect: ConversionEffect::EquivalentRepresentation,
            disposition: ConversionDisposition::Allow,
        });
    }
    /// Reject before dispatch or encoding when any rule has refused conversion.
    fn require_admitted(&self) -> Result<()> {
        if self.issues.is_empty() {
            Ok(())
        } else {
            Err(ModelError::Incompatible {
                report: self.clone(),
            })
        }
    }

    /// Record a content-free refusal before constructing a canonical Prompt.
    fn push_ingress(
        &mut self,
        protocol: &ApiProtocol,
        location: ConversionLocation,
        reason: ConversionReason,
        effect: ConversionEffect,
    ) {
        self.issues.push(ConversionIssue {
            stage: ConversionStage::RequestIngress,
            protocol: protocol.into(),
            location,
            reason,
            effect,
            disposition: if effect == ConversionEffect::ReplayAuthority {
                ConversionDisposition::RejectReplay
            } else {
                ConversionDisposition::RejectRequest
            },
        });
    }

    fn push_projection(
        &mut self,
        protocol: &ApiProtocol,
        location: ConversionLocation,
        reason: ConversionReason,
        effect: ConversionEffect,
    ) {
        self.issues.push(ConversionIssue {
            stage: ConversionStage::RequestProjection,
            protocol: protocol.into(),
            location,
            reason,
            effect,
            disposition: if effect == ConversionEffect::ReplayAuthority {
                ConversionDisposition::RejectReplay
            } else {
                ConversionDisposition::ExcludeTarget
            },
        });
    }

    /// Whether this report concerns output from an already executed provider.
    fn is_output_failure(&self) -> bool {
        self.issues.iter().any(|issue| {
            matches!(
                issue.stage,
                ConversionStage::ResponseEncoding | ConversionStage::StreamEncoding
            )
        })
    }
}

/// This selector has wire-specific syntax on the two OpenAI APIs. Keep it
/// unchanged on its original wire and project it only between the
/// three standard generation wires.
fn foreign_tool_allowlist<'a>(
    prompt: &'a Prompt,
    target: &ApiProtocol,
) -> Option<(&'a ApiProtocol, &'a serde_json::Value)> {
    let source = prompt.params.extra_protocol.as_ref()?;
    if source == target
        || !matches!(
            source,
            ApiProtocol::ChatCompletions | ApiProtocol::Responses
        )
        || !matches!(
            target,
            ApiProtocol::ChatCompletions | ApiProtocol::Responses | ApiProtocol::Messages
        )
    {
        return None;
    }
    let selector = prompt.params.extra.get("tool_choice")?;
    (selector["type"] == "allowed_tools").then_some((source, selector))
}

pub(crate) struct FunctionToolSelection<'a> {
    names: HashSet<&'a str>,
    pub(crate) choice: ToolChoice,
}

impl FunctionToolSelection<'_> {
    pub(crate) fn includes(&self, tool: &Tool) -> bool {
        matches!(tool, Tool::Function { name, .. } if self.names.contains(name.as_str()))
    }
}

/// Represent a foreign function allowlist using the definitions it permits.
/// The original declaration order is preserved by filtering at render time.
pub(crate) fn function_tool_selection<'a>(
    prompt: &'a Prompt,
    target: &ApiProtocol,
) -> Option<FunctionToolSelection<'a>> {
    let (source, selector) = foreign_tool_allowlist(prompt, target)?;
    let chat = *source == ApiProtocol::ChatCompletions;
    if selector.as_object()?.len() != if chat { 2 } else { 3 } {
        return None;
    }
    let selection = if chat {
        let selection = &selector["allowed_tools"];
        if selection.as_object()?.len() != 2 {
            return None;
        }
        selection
    } else {
        selector
    };
    let choice = match selection["mode"].as_str()? {
        "auto" => ToolChoice::Auto,
        "required" => ToolChoice::Required,
        _ => return None,
    };
    if prompt
        .tool_choice
        .as_ref()
        .is_some_and(|typed| typed != &choice)
    {
        return None;
    }
    let names = selection["tools"]
        .as_array()?
        .iter()
        .map(|entry| {
            if entry["type"] != "function" || entry.as_object()?.len() != 2 {
                return None;
            }
            if chat {
                let function = &entry["function"];
                if function.as_object()?.len() != 1 {
                    return None;
                }
                function["name"].as_str()
            } else {
                entry["name"].as_str()
            }
        })
        .collect::<Option<HashSet<_>>>()?;
    if names.is_empty()
        || names.iter().any(|name| {
            name.is_empty()
                || prompt
                    .tools
                    .iter()
                    .filter(|tool| match tool {
                        Tool::Function { name: declared, .. } => declared.as_str() == *name,
                        Tool::ProviderDefined { .. } => false,
                    })
                    .count()
                    != 1
                || prompt.tools.iter().any(|tool| {
                    matches!(tool, Tool::ProviderDefined { name: declared, .. } if declared.as_str() == *name)
                })
        })
    {
        return None;
    }
    Some(FunctionToolSelection { names, choice })
}

/// Check initial request projection losses without modifying source data or
/// resolving credentials. Passing these rules is not a replay-authority proof
/// or a certification of remaining codec or schema/model behavior.
pub fn request_admission(prompt: &Prompt, protocol: &ApiProtocol) -> ConversionReport {
    request_admission_with(prompt, protocol, &ReasoningReplay::default())
}

/// Concrete document transport, separately declared from native file grammar.
pub fn document_target_admission(
    prompt: &Prompt,
    protocol: &ApiProtocol,
    mode: crate::types::DocumentInputs,
) -> ConversionReport {
    use crate::types::{DataContent, DocumentInputs, ToolResultContentPart, ToolResultOutput};
    let mut report = ConversionReport::default();
    if mode == DocumentInputs::NativeInline {
        return report;
    }
    let refused = |media: &str, data: &DataContent| {
        !media.starts_with("image/")
            && !media.starts_with("audio/")
            && !media.starts_with("video/")
            && !matches!(data, DataContent::ProviderFile { .. })
            && (mode == DocumentInputs::UploadedOnly || media != "text/plain")
    };
    for (message, entry) in prompt.messages.iter().enumerate() {
        for (block, content) in entry.content.iter().enumerate() {
            let incompatible = match content {
                Content::File {
                    media_type, data, ..
                } => refused(media_type, data),
                Content::Document {
                    document,
                    provider_metadata,
                } => document
                    .file_projection(provider_metadata)
                    .is_none_or(|file| match file {
                        Content::File {
                            media_type, data, ..
                        } => refused(&media_type, &data),
                        _ => true,
                    }),
                Content::ToolResult {
                    output: ToolResultOutput::Content { value },
                    ..
                } => value.iter().any(|p| match p {
                    ToolResultContentPart::Media {
                        media_type, data, ..
                    } => refused(media_type, data),
                    _ => false,
                }),
                _ => false,
            };
            if incompatible {
                report.push_projection(
                    protocol,
                    ConversionLocation::MessageContent { message, block },
                    ConversionReason::InputContentUnrepresentable,
                    ConversionEffect::TaskSemantics,
                );
            }
        }
    }
    report
}

/// Selected Chat target admission. A shared wire is not positive evidence that
/// the concrete service accepts explicit prefix completion.
pub fn chat_target_admission(
    prompt: &Prompt,
    compatibility: &ChatCompletionsCompatibility,
) -> ConversionReport {
    let mut report = request_admission_for_chat(prompt, compatibility);
    if !compatibility.supports_prefix_completion {
        for (message, entry) in prompt.messages.iter().enumerate() {
            if entry.prefix == Some(true) {
                report.push_projection(
                    &ApiProtocol::ChatCompletions,
                    ConversionLocation::MessagePrefix { message },
                    ConversionReason::PrefixCompletionUnsupported,
                    ConversionEffect::TaskSemantics,
                );
            }
        }
    }
    report
}

/// [`request_admission`] for a target to which `replay` proves the listed
/// Responses reasoning items may be sent.
pub fn request_admission_with(
    prompt: &Prompt,
    protocol: &ApiProtocol,
    replay: &ReasoningReplay,
) -> ConversionReport {
    request_admission_inner(prompt, protocol, replay, ChatFileFormat::OpenaiNested)
}

/// Check Chat media against the target's declared native file grammar.
pub fn request_admission_for_chat(
    prompt: &Prompt,
    compatibility: &ChatCompletionsCompatibility,
) -> ConversionReport {
    request_admission_inner(
        prompt,
        &ApiProtocol::ChatCompletions,
        &ReasoningReplay::default(),
        compatibility.file_format,
    )
}

fn request_admission_inner(
    prompt: &Prompt,
    protocol: &ApiProtocol,
    replay: &ReasoningReplay,
    chat_file_format: ChatFileFormat,
) -> ConversionReport {
    let mut report = ConversionReport::default();
    if crate::conversion::protocol::responses::validate_hosted_video_request(prompt, protocol)
        .is_err()
    {
        report.push_projection(
            protocol,
            ConversionLocation::GenerationOptions,
            ConversionReason::InputContentUnrepresentable,
            ConversionEffect::TaskSemantics,
        );
    }
    if crate::conversion::protocol::agent_tools::validate(prompt).is_err() {
        report.push_projection(
            protocol,
            ConversionLocation::GenerationOptions,
            ConversionReason::HistoryContentUnrepresentable,
            ConversionEffect::TaskSemantics,
        );
    }
    if *protocol == ApiProtocol::Decisions {
        report.push_projection(
            protocol,
            ConversionLocation::Operation,
            ConversionReason::OperationUnsupported,
            ConversionEffect::TaskSemantics,
        );
        return report;
    }
    if native_google_options_unrepresentable(prompt, protocol) {
        report.push_projection(
            protocol,
            ConversionLocation::GenerationOptions,
            ConversionReason::HistoryCompatibilityUnknown,
            ConversionEffect::TaskSemantics,
        );
    }
    if prompt.params.chat_thinking.is_some() && *protocol != ApiProtocol::ChatCompletions {
        report.push_projection(
            protocol,
            ConversionLocation::GenerationOptions,
            ConversionReason::ChatThinkingUnrepresentable,
            ConversionEffect::TaskSemantics,
        );
    }
    if *protocol != ApiProtocol::Responses
        && crate::conversion::protocol::values::extra_value_for_protocol(
            &prompt.params,
            &ApiProtocol::Responses,
            "prompt_cache_options",
        )
        .is_some_and(|value| !value.is_null())
    {
        report.push_projection(
            protocol,
            ConversionLocation::GenerationOptions,
            ConversionReason::InputContentUnrepresentable,
            ConversionEffect::TaskSemantics,
        );
    }
    // Request-scoped MCP servers that no other wire can name. Dropping them
    // would leave the model without the tools the client asked for.
    if *protocol != ApiProtocol::Messages
        && crate::conversion::protocol::values::extra_value_for_protocol(
            &prompt.params,
            &ApiProtocol::Messages,
            "mcp_servers",
        )
        .is_some_and(|servers| {
            !servers.is_null() && servers.as_array().is_none_or(|servers| !servers.is_empty())
        })
    {
        report.push_projection(
            protocol,
            ConversionLocation::Operation,
            ConversionReason::ProviderToolDefinitionUnrepresentable,
            ConversionEffect::TaskSemantics,
        );
    }
    if *protocol != ApiProtocol::Responses
        && crate::conversion::protocol::responses::has_persistent_reasoning(prompt)
    {
        report.push_projection(
            protocol,
            ConversionLocation::GenerationOptions,
            ConversionReason::ResponsesExtensionUnrepresentable,
            ConversionEffect::TaskSemantics,
        );
    }
    let selected_tools = function_tool_selection(prompt, protocol);
    if selected_tools.is_some() {
        report.push_equivalent(
            protocol,
            ConversionLocation::ToolChoice,
            ConversionReason::FunctionToolSelection,
        );
    } else if foreign_tool_allowlist(prompt, protocol).is_some() {
        report.push_projection(
            protocol,
            ConversionLocation::ToolChoice,
            ConversionReason::ToolChoiceUnrepresentable,
            ConversionEffect::TaskSemantics,
        );
    }
    for (tool, definition) in prompt.tools.iter().enumerate() {
        if *protocol != ApiProtocol::Messages
            && matches!(definition, Tool::Function { provider_metadata, .. }
                if provider_namespace(provider_metadata, "anthropic")
                    .and_then(|fields| fields.get("toolExtra"))
                    .and_then(|fields| fields.get("defer_loading"))
                    .and_then(serde_json::Value::as_bool) == Some(true))
        {
            report.push_projection(
                protocol,
                ConversionLocation::ToolDefinition { tool },
                ConversionReason::ProviderToolDefinitionUnrepresentable,
                ConversionEffect::TaskSemantics,
            );
        }
        if selected_tools
            .as_ref()
            .is_some_and(|selection| !selection.includes(definition))
        {
            continue;
        }
        if matches!(
            definition,
            Tool::Function {
                strict: Some(false),
                ..
            }
        ) && matches!(protocol, ApiProtocol::Messages)
        {
            report.push_equivalent(
                protocol,
                ConversionLocation::ToolDefinition { tool },
                ConversionReason::FunctionStrictDisabledByDefault,
            );
        }
        let Tool::ProviderDefined { id, args, .. } = definition else {
            continue;
        };
        let family = match protocol {
            ApiProtocol::Responses => Some("openai"),
            ApiProtocol::Messages => Some("anthropic"),
            ApiProtocol::ChatCompletions | ApiProtocol::Custom(_) | ApiProtocol::Decisions => None,
        };
        let refusal = if *protocol == ApiProtocol::ChatCompletions {
            Some((
                ConversionReason::ProviderToolDefinitionUnrepresentable,
                ConversionEffect::TaskSemantics,
            ))
        } else if family.is_some_and(|family| {
            id.split_once('.')
                .is_some_and(|(owner, name)| owner == family && !name.is_empty())
        }) {
            if args.is_object() {
                None
            } else {
                Some((
                    ConversionReason::ProviderToolArgumentsUnrepresentable,
                    ConversionEffect::TaskSemantics,
                ))
            }
        } else {
            Some((
                ConversionReason::ProviderToolDefinitionCompatibilityUnknown,
                ConversionEffect::Unknown,
            ))
        };
        if let Some((reason, effect)) = refusal {
            report.push_projection(
                protocol,
                ConversionLocation::ToolDefinition { tool },
                reason,
                effect,
            );
        }
    }
    if matches!(protocol, ApiProtocol::Messages)
        && let Some(ResponseFormat::JsonSchema {
            name,
            description,
            strict,
            schema,
        }) = &prompt.response_format
    {
        let description_fits = description.as_ref().is_none_or(|description| {
            schema.as_object().is_some_and(|schema| {
                schema
                    .get("description")
                    .is_none_or(|existing| existing.as_str() == Some(description))
            })
        });
        if !description_fits {
            report.push_projection(
                protocol,
                ConversionLocation::ResponseFormat,
                ConversionReason::ResponseFormatMetadataUnrepresentable,
                ConversionEffect::TaskSemantics,
            );
        } else if name.is_some() || description.is_some() {
            report.push_equivalent(
                protocol,
                ConversionLocation::ResponseFormat,
                ConversionReason::ResponseFormatMetadataProjection,
            );
        }
        let source = prompt.params.extra_protocol.as_ref();
        let non_strict_by_default = matches!(
            source,
            Some(ApiProtocol::ChatCompletions | ApiProtocol::Responses)
        );
        if *strict == Some(false) || (strict.is_none() && non_strict_by_default) {
            report.push_projection(
                protocol,
                ConversionLocation::ResponseFormat,
                ConversionReason::ResponseFormatStrictUnrepresentable,
                ConversionEffect::TaskSemantics,
            );
        }
    }
    for (message, entry) in prompt.messages.iter().enumerate() {
        if entry.role == Role::Developer
            && !matches!(
                protocol,
                ApiProtocol::ChatCompletions | ApiProtocol::Responses
            )
        {
            report.push_projection(
                protocol,
                ConversionLocation::MessageContentValue { message },
                ConversionReason::HistoryContentUnrepresentable,
                ConversionEffect::TaskSemantics,
            );
        }
        if entry.prefix == Some(true) {
            let reason = if entry.role != Role::Assistant || message + 1 != prompt.messages.len() {
                Some(ConversionReason::PrefixCompletionInvalidPosition)
            } else if *protocol != ApiProtocol::ChatCompletions {
                Some(ConversionReason::PrefixCompletionUnsupported)
            } else {
                None
            };
            if let Some(reason) = reason {
                report.push_projection(
                    protocol,
                    ConversionLocation::MessagePrefix { message },
                    reason,
                    ConversionEffect::TaskSemantics,
                );
            }
        }
        let mut chat_call_seen = false;
        let mut chat_non_reasoning_seen = false;
        let mut chat_reasoning_seen = false;
        for (block, content) in entry.content.iter().enumerate() {
            let location = ConversionLocation::MessageContent { message, block };
            let citations =
                crate::conversion::protocol::messages::citations::validate_content(content);
            if citations.is_err()
                || citations.is_ok_and(|present| present) && *protocol != ApiProtocol::Messages
            {
                report.push_projection(
                    protocol,
                    location,
                    ConversionReason::DocumentCitationUnrepresentable,
                    ConversionEffect::TaskSemantics,
                );
                continue;
            }
            let projected;
            let content = if let Content::Document {
                document,
                provider_metadata,
            } = content
            {
                if document.has_local_urls()
                    || document.file_ids().any(|id| id.starts_with("file_br_"))
                    || !document.validate()
                    || (*protocol != ApiProtocol::Messages
                        && document.file_projection(provider_metadata).is_none())
                    || (*protocol == ApiProtocol::Messages
                        && matches!(entry.role, Role::System | Role::Developer | Role::Tool))
                {
                    report.push_projection(
                        protocol,
                        location,
                        ConversionReason::InputContentUnrepresentable,
                        ConversionEffect::TaskSemantics,
                    );
                    continue;
                }
                projected = document
                    .file_projection(provider_metadata)
                    .unwrap_or_else(|| Content::File {
                        media_type: "application/pdf".into(),
                        data: crate::types::DataContent::Base64 {
                            data: String::new(),
                        },
                        filename: document.title.clone(),
                        provider_metadata: provider_metadata.clone(),
                    });
                &projected
            } else {
                content
            };
            if crate::protocol::responses::audio::is_input_audio(content)
                && (*protocol != ApiProtocol::Responses
                    || entry.role != Role::User
                    || crate::conversion::protocol::responses::input_audio_part(content).is_none())
            {
                report.push_projection(
                    protocol,
                    location,
                    ConversionReason::InputContentUnrepresentable,
                    ConversionEffect::TaskSemantics,
                );
            }
            if matches!(content, Content::Text { provider_metadata, .. } | Content::File { provider_metadata, .. }
                if provider_namespace(provider_metadata, "openai").is_some_and(|fields|
                    fields.contains_key("promptCacheBreakpoint")))
                && *protocol != ApiProtocol::Responses
            {
                report.push_projection(
                    protocol,
                    location,
                    ConversionReason::InputContentUnrepresentable,
                    ConversionEffect::TaskSemantics,
                );
            }
            if let Content::ResponsesItem { item } = content {
                if *protocol != ApiProtocol::Responses
                    || entry.role != Role::Assistant
                    || crate::conversion::protocol::responses::validate_extension(item, false)
                        .is_err()
                {
                    report.push_projection(
                        protocol,
                        location,
                        ConversionReason::ResponsesExtensionUnrepresentable,
                        ConversionEffect::TaskSemantics,
                    );
                }
                continue;
            }
            if matches!(&prompt.params.extra_protocol, Some(ApiProtocol::Custom(name)) if name == "generate_content")
                && !matches!(protocol, ApiProtocol::Custom(name) if name == "generate_content")
                && matches!(
                    content,
                    Content::File {
                        data: crate::types::DataContent::Url { .. },
                        ..
                    }
                )
            {
                report.push_projection(
                    protocol,
                    location,
                    ConversionReason::NativeContinuityUnrepresentable,
                    ConversionEffect::ReplayAuthority,
                );
                continue;
            }

            if let Content::Text {
                provider_metadata, ..
            } = content
                && provider_metadata
                    .get("openai")
                    .and_then(|value| value.get("messagePhase"))
                    .is_some()
                && (*protocol != ApiProtocol::Responses || entry.role != Role::Assistant)
            {
                report.push_projection(
                    protocol,
                    location,
                    ConversionReason::HistoryContentUnrepresentable,
                    ConversionEffect::TaskSemantics,
                );
                continue;
            }
            if let Content::Reasoning {
                native: Some(native),
                ..
            } = content
            {
                if *protocol == ApiProtocol::Messages
                    && entry.role == Role::Assistant
                    && matches!(native, NativeReasoning::Messages(_))
                    && crate::conversion::protocol::messages::validate_native_reasoning(content)
                        .is_ok()
                {
                    continue;
                }
                if *protocol == ApiProtocol::Responses
                    && entry.role == Role::Assistant
                    && (replay.covers(native)
                        || crate::conversion::protocol::responses::can_replay_inline(content))
                {
                    continue;
                }
                let (reason, effect) = match protocol {
                    ApiProtocol::Responses => (
                        ConversionReason::NativeReasoningAuthorityUnproven,
                        ConversionEffect::ReplayAuthority,
                    ),
                    ApiProtocol::Custom(_) => (
                        ConversionReason::NativeReasoningCompatibilityUnknown,
                        ConversionEffect::Unknown,
                    ),
                    ApiProtocol::ChatCompletions
                    | ApiProtocol::Messages
                    | ApiProtocol::Decisions => (
                        ConversionReason::NativeReasoningUnrepresentable,
                        ConversionEffect::TaskSemantics,
                    ),
                };
                report.push_projection(protocol, location, reason, effect);
                continue;
            }
            let continuity = match content {
                Content::Text {
                    provider_metadata, ..
                }
                | Content::File {
                    provider_metadata, ..
                }
                | Content::Reasoning {
                    provider_metadata, ..
                }
                | Content::ToolResult {
                    provider_metadata, ..
                }
                | Content::ToolCall {
                    provider_metadata, ..
                } => {
                    let anthropic =
                        provider_namespace(provider_metadata, "anthropic").is_some_and(|fields| {
                            fields.contains_key("signature")
                                || fields
                                    .get("redactedThinking")
                                    .and_then(serde_json::Value::as_bool)
                                    == Some(true)
                        });
                    let google = provider_namespace(provider_metadata, "google")
                        .is_some_and(|fields| fields.contains_key("thoughtSignature"));
                    let native =
                        matches!(protocol, ApiProtocol::Custom(name) if name == "generate_content");
                    let source_native = matches!(&prompt.params.extra_protocol, Some(ApiProtocol::Custom(name)) if name == "generate_content");
                    let unbound =
                        provider_namespace(provider_metadata, "google").is_some_and(|fields| {
                            fields
                                .get("unboundResult")
                                .and_then(serde_json::Value::as_bool)
                                == Some(true)
                        });
                    (anthropic && *protocol != ApiProtocol::Messages)
                        || (unbound && !native)
                        || (google
                            && !native
                            && !(!source_native
                                && *protocol == ApiProtocol::ChatCompletions
                                && matches!(content, Content::ToolCall { .. })))
                }
                _ => false,
            };
            if continuity {
                report.push_projection(
                    protocol,
                    location,
                    ConversionReason::NativeContinuityUnrepresentable,
                    ConversionEffect::ReplayAuthority,
                );
                continue;
            }
            let refusal = history_refusal(prompt, entry.role, content, protocol);
            if let Some((reason, effect)) = refusal {
                report.push_projection(protocol, location, reason, effect);
                continue;
            }
            if matches!(
                protocol,
                ApiProtocol::ChatCompletions | ApiProtocol::Responses | ApiProtocol::Messages
            ) && matches!(
                content,
                Content::ToolResult {
                    output: ToolResultOutput::Json { .. } | ToolResultOutput::ErrorJson { .. },
                    dynamic: false,
                    ..
                }
            ) {
                report.push_equivalent(
                    protocol,
                    location,
                    ConversionReason::ToolResultJsonEncoding,
                );
            }
            if *protocol == ApiProtocol::ChatCompletions {
                let order_refusal = match content {
                    Content::Reasoning { .. } if chat_reasoning_seen => {
                        Some(ConversionReason::ContentBoundaryUnclassified)
                    }
                    Content::Reasoning { .. } if chat_non_reasoning_seen => {
                        Some(ConversionReason::ContentOrderUnclassified)
                    }
                    Content::Text { .. } | Content::File { .. } if chat_call_seen => {
                        Some(ConversionReason::ContentOrderUnclassified)
                    }
                    _ => None,
                };
                if let Some(reason) = order_refusal {
                    report.push_projection(protocol, location, reason, ConversionEffect::Unknown);
                }
                if matches!(content, Content::Reasoning { .. }) {
                    chat_reasoning_seen = true;
                } else {
                    chat_non_reasoning_seen = true;
                    if matches!(content, Content::ToolCall { .. }) {
                        chat_call_seen = true;
                    }
                }
            }
            if let Content::File {
                media_type,
                data,
                provider_metadata,
                ..
            } = content
                && (file_payload_unrepresentable(protocol, media_type, data, chat_file_format)
                    || media_type.starts_with("image/") && entry.role == Role::Assistant
                    || media_type.starts_with("image/")
                        && matches!(entry.role, Role::System | Role::Developer)
                        && (*protocol == ApiProtocol::Messages
                            || *protocol == ApiProtocol::ChatCompletions
                                && chat_file_format != ChatFileFormat::DeepseekFlat)
                    || matches!(entry.role, Role::System | Role::Developer)
                        && !media_type.starts_with("image/")
                        && matches!(data, crate::types::DataContent::ProviderFile { .. })
                        && !(*protocol == ApiProtocol::ChatCompletions
                            && chat_file_format == ChatFileFormat::DeepseekFlat)
                    || file_detail_unrepresentable(protocol, media_type, data, provider_metadata))
            {
                report.push_projection(
                    protocol,
                    location,
                    ConversionReason::InputContentUnrepresentable,
                    ConversionEffect::TaskSemantics,
                );
            }
            if let Content::File {
                media_type,
                filename: Some(_),
                ..
            } = content
            {
                let retains_name = match protocol {
                    ApiProtocol::ChatCompletions => {
                        chat_file_format == ChatFileFormat::DeepseekFlat
                            || !media_type.starts_with("image/")
                                && !media_type.starts_with("audio/")
                    }
                    ApiProtocol::Responses => !media_type.starts_with("image/"),
                    // A Messages document carries the filename as its `title`.
                    ApiProtocol::Messages => {
                        !media_type.starts_with("image/") && !media_type.starts_with("audio/")
                    }
                    _ => false,
                };
                if !retains_name {
                    report.push_projection(
                        protocol,
                        location,
                        ConversionReason::FileNameOmissionUnclassified,
                        ConversionEffect::Unknown,
                    );
                }
            }
            if let Content::ToolResult {
                output: ToolResultOutput::Content { value },
                ..
            } = content
            {
                for (part, value) in value.iter().enumerate() {
                    let refused = match protocol {
                        ApiProtocol::Decisions => true,
                        ApiProtocol::Responses => {
                            matches!(value, ToolResultContentPart::ToolReference { .. })
                        }
                        ApiProtocol::ChatCompletions => match value {
                            ToolResultContentPart::ToolReference { .. } => true,
                            ToolResultContentPart::FileId { .. } => {
                                chat_file_format != ChatFileFormat::DeepseekFlat
                            }
                            ToolResultContentPart::Media {
                                media_type, data, ..
                            } => {
                                (chat_file_format != ChatFileFormat::DeepseekFlat
                                    && matches!(
                                        data,
                                        crate::types::DataContent::ProviderFile { .. }
                                    ))
                                    || file_payload_unrepresentable(
                                        protocol,
                                        media_type,
                                        data,
                                        chat_file_format,
                                    )
                            }
                            ToolResultContentPart::Text { .. } => false,
                        },
                        ApiProtocol::Messages => match value {
                            ToolResultContentPart::ToolReference { .. } => false,
                            ToolResultContentPart::Text { .. } => false,
                            ToolResultContentPart::Media {
                                media_type,
                                filename,
                                provider_metadata,
                                ..
                            } => {
                                !media_type.starts_with("image/")
                                    || filename.is_some()
                                    || provider_namespace(provider_metadata, "openai")
                                        .and_then(|fields| fields.get("detail"))
                                        .is_some()
                            }
                            ToolResultContentPart::FileId { media_type, .. } => !media_type
                                .as_ref()
                                .is_some_and(|media_type| media_type.starts_with("image/")),
                        },
                        ApiProtocol::Custom(_) => {
                            !matches!(value, ToolResultContentPart::Text { .. })
                        }
                    };
                    let refused = refused
                        || matches!(value, ToolResultContentPart::Media {media_type,data,provider_metadata,..} if file_detail_unrepresentable(protocol,media_type,data,provider_metadata))
                        || matches!(value, ToolResultContentPart::Media { provider_metadata, .. }
                            if provider_namespace(provider_metadata, "openai").is_some_and(|fields|
                                fields.get("inputKind").and_then(serde_json::Value::as_str) == Some("input_audio")))
                        || matches!(value, ToolResultContentPart::Media {filename:Some(_),..} if *protocol != ApiProtocol::ChatCompletions || chat_file_format != ChatFileFormat::DeepseekFlat);
                    if refused {
                        let (reason, effect) = if matches!(protocol, ApiProtocol::Custom(_)) {
                            (
                                ConversionReason::HistoryCompatibilityUnknown,
                                ConversionEffect::Unknown,
                            )
                        } else {
                            (
                                ConversionReason::ToolResultPartUnrepresentable,
                                ConversionEffect::TaskSemantics,
                            )
                        };
                        report.push_projection(
                            protocol,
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
        }
    }
    report
}

/// Whether the target protocol has no wire form for a message-content file
/// payload:
/// - Chat Completions has no URL document (see [`chat_file_lacks_url_form`]).
/// - Messages URL documents are PDFs, and plain text must be UTF-8 to ride a
///   `text` source.
/// - Only Responses accepts a URL file of unknown type.
///
/// <https://platform.claude.com/docs/en/build-with-claude/pdf-support>
fn file_payload_unrepresentable(
    protocol: &ApiProtocol,
    media_type: &str,
    data: &crate::types::DataContent,
    chat_file_format: ChatFileFormat,
) -> bool {
    use crate::types::DataContent;
    if matches!(data,DataContent::ProviderFile {id} if id.starts_with("file_br_"))
        || matches!(data,DataContent::Url {url} if url.starts_with("bitrouter-file:"))
    {
        return true;
    }
    match (protocol, data) {
        (ApiProtocol::Responses, _) => false,
        // Chat images and audio have no `file_id` form.
        (ApiProtocol::ChatCompletions, DataContent::ProviderFile { .. }) => {
            chat_file_format != ChatFileFormat::DeepseekFlat
                && (media_type.starts_with("image/") || media_type.starts_with("audio/"))
        }
        (ApiProtocol::ChatCompletions, _) => {
            chat_file_lacks_url_form(media_type, data)
                || (!media_type.starts_with("image/")
                    && !media_type.starts_with("audio/")
                    && media_type != "application/pdf")
        }
        (ApiProtocol::Messages, DataContent::ProviderFile { .. }) => false,
        (ApiProtocol::Messages, DataContent::Url { .. }) => {
            !media_type.starts_with("image/") && media_type != "application/pdf"
        }
        (ApiProtocol::Messages, DataContent::Base64 { data }) => {
            media_type == "text/plain"
                && crate::conversion::protocol::values::text_from_base64(data).is_none()
        }
        (_, DataContent::Url { .. }) => media_type == "application/octet-stream",
        (_, DataContent::Base64 { .. }) => false,
        (_, DataContent::ProviderFile { .. }) => true,
    }
}

/// Chat Completions `file` parts carry inline `file_data` or a `file_id`, never
/// a URL, so a URL document has no Chat rendering. Images and audio keep their
/// own part types.
/// <https://developers.openai.com/api/docs/guides/file-inputs?api-mode=chat>
fn chat_file_lacks_url_form(media_type: &str, data: &crate::types::DataContent) -> bool {
    matches!(data, crate::types::DataContent::Url { .. })
        && !media_type.starts_with("image/")
        && !media_type.starts_with("audio/")
}

fn history_refusal(
    prompt: &Prompt,
    role: Role,
    content: &Content,
    protocol: &ApiProtocol,
) -> Option<(ConversionReason, ConversionEffect)> {
    use ConversionEffect::{ReplayAuthority, TaskSemantics, Unknown};
    use ConversionReason as Reason;
    if *protocol == ApiProtocol::Responses
        && matches!(content, Content::ToolCall { provider_metadata, .. } | Content::ToolResult { provider_metadata, .. }
            if crate::conversion::protocol::responses::server_search_metadata(provider_metadata)
                || crate::conversion::protocol::responses_native_tool(provider_metadata))
    {
        // Native items replay as themselves on their own wire, hosted calls
        // included.
        return None;
    }
    if matches!(content, Content::ToolAddition { .. }) {
        return if *protocol == ApiProtocol::Messages && role == Role::System {
            None
        } else {
            Some((Reason::HistoryContentUnrepresentable, TaskSemantics))
        };
    }
    let special_client = match content {
        Content::ToolCall {
            provider_metadata, ..
        }
        | Content::ToolResult {
            provider_metadata, ..
        } => crate::conversion::protocol::responses_native_tool(provider_metadata),
        _ => false,
    };
    if special_client && *protocol != ApiProtocol::Responses {
        return Some((Reason::HistoryContentUnrepresentable, TaskSemantics));
    }
    if let Content::ToolCall {
        provider_metadata, ..
    }
    | Content::ToolResult {
        provider_metadata, ..
    } = content
        && crate::conversion::protocol::messages::native_blocks::messages_native(provider_metadata)
    {
        if *protocol != ApiProtocol::Messages {
            return Some((Reason::HistoryContentUnrepresentable, TaskSemantics));
        }
        // A server tool result belongs to the assistant turn of its call.
        if crate::conversion::protocol::messages::native_blocks::server_result_kind(
            provider_metadata,
        )
        .is_some()
        {
            return (role == Role::Tool)
                .then_some((Reason::HistoryContentUnrepresentable, TaskSemantics));
        }
    }
    if let Content::ToolCall { arguments, .. } = content
        && matches!(protocol, ApiProtocol::Messages)
        && serde_json::from_str::<serde_json::Value>(arguments).is_err()
    {
        return Some((Reason::ToolArgumentsUnrepresentable, TaskSemantics));
    }
    // Source/citation omission is not classified as harmless by these rules.
    if matches!(content, Content::Source { .. }) {
        return Some((Reason::HistorySourceOmissionUnclassified, Unknown));
    }
    // A tool listing and an approval request belong to the assistant turn of the
    // wire that made them.
    if let Content::McpToolListing {
        provider_metadata, ..
    } = content
    {
        return if matches!(protocol, ApiProtocol::Custom(_)) {
            Some((Reason::HistoryCompatibilityUnknown, Unknown))
        } else if role != Role::Assistant
            || crate::conversion::protocol::foreign_listing(provider_metadata, protocol)
        {
            Some((Reason::ProviderToolHistoryUnrepresentable, TaskSemantics))
        } else {
            None
        };
    }
    if let Content::ToolApprovalRequest {
        provider_metadata, ..
    } = content
    {
        return if matches!(protocol, ApiProtocol::Custom(_)) {
            Some((Reason::HistoryCompatibilityUnknown, Unknown))
        } else if role != Role::Assistant
            || crate::conversion::protocol::foreign_approval(provider_metadata, protocol)
        {
            Some((Reason::ApprovalUnrepresentable, TaskSemantics))
        } else {
            None
        };
    }
    if matches!(content, Content::ToolApprovalResponse { .. }) {
        return match protocol {
            ApiProtocol::Responses => None,
            ApiProtocol::Custom(_) => Some((Reason::HistoryCompatibilityUnknown, Unknown)),
            _ => Some((Reason::ApprovalUnrepresentable, TaskSemantics)),
        };
    }
    if role == Role::Tool
        && matches!(
            protocol,
            ApiProtocol::ChatCompletions | ApiProtocol::Messages
        )
        && !matches!(content, Content::ToolResult { .. })
    {
        return Some((Reason::HistoryContentUnrepresentable, TaskSemantics));
    }
    match content {
        Content::Reasoning {
            text,
            provider_metadata,
            ..
        } => match protocol {
            ApiProtocol::Responses => Some((Reason::HistoryContentUnrepresentable, TaskSemantics)),
            ApiProtocol::Messages
                if crate::conversion::protocol::messages::render_reasoning_block(
                    text,
                    provider_metadata,
                )
                .is_none() =>
            {
                Some((Reason::ReasoningContinuityMissing, ReplayAuthority))
            }
            ApiProtocol::Custom(_) => Some((Reason::HistoryCompatibilityUnknown, Unknown)),
            _ => None,
        },
        Content::ToolCall {
            provider_executed,
            dynamic,
            provider_metadata,
            ..
        } if *provider_executed || *dynamic => match protocol {
            ApiProtocol::Messages
                if !*dynamic
                    || (*provider_executed
                        && crate::conversion::protocol::messages::mcp_blocks::server_name(
                            provider_metadata,
                        )
                        .is_some()) =>
            {
                None
            }
            ApiProtocol::Custom(_) => Some((Reason::HistoryCompatibilityUnknown, Unknown)),
            _ => Some((Reason::ProviderToolHistoryUnrepresentable, TaskSemantics)),
        },
        Content::ToolResult {
            dynamic,
            output,
            provider_metadata,
            ..
        } => {
            if *dynamic {
                return match protocol {
                    ApiProtocol::Messages
                        if role != Role::Tool
                            && matches!(
                                output,
                                ToolResultOutput::Json { .. } | ToolResultOutput::ErrorJson { .. }
                            ) =>
                    {
                        None
                    }
                    ApiProtocol::Custom(_) => Some((Reason::HistoryCompatibilityUnknown, Unknown)),
                    _ => Some((Reason::ProviderToolHistoryUnrepresentable, TaskSemantics)),
                };
            }
            if role != Role::Tool
                && matches!(
                    protocol,
                    ApiProtocol::ChatCompletions | ApiProtocol::Messages
                )
            {
                return Some((Reason::HistoryContentUnrepresentable, TaskSemantics));
            }
            if *protocol == ApiProtocol::Responses
                && matches!(output, ToolResultOutput::ExecutionDenied { .. })
                && let Some(fields) = provider_namespace(provider_metadata, "openai")
                && fields.contains_key("approvalId")
            {
                let id = fields.get("approvalId").and_then(serde_json::Value::as_str);
                let paired = id.is_some_and(|id| prompt.messages.iter().flat_map(|entry| &entry.content).any(|part| matches!(part, Content::ToolApprovalResponse { approval_id, approved: false, .. } if approval_id == id)));
                if !paired {
                    return Some((Reason::ApprovalDenialUnpaired, ReplayAuthority));
                }
                if matches!(
                    output,
                    ToolResultOutput::ExecutionDenied { reason: Some(_) }
                ) {
                    return Some((Reason::DenialReasonUnrepresentable, TaskSemantics));
                }
                return None;
            }
            if matches!(output, ToolResultOutput::ExecutionDenied { .. })
                || (output.is_error() && *protocol != ApiProtocol::Messages)
            {
                return Some(if matches!(protocol, ApiProtocol::Custom(_)) {
                    (Reason::HistoryCompatibilityUnknown, Unknown)
                } else {
                    (Reason::ToolResultStatusUnrepresentable, TaskSemantics)
                });
            }
            let changes_shape = match protocol {
                ApiProtocol::Decisions => true,
                // These wire slots carry canonical JSON as its JSON encoding;
                // serialization preserves the complete value. Status is checked
                // independently above, not waived by that representation.
                ApiProtocol::ChatCompletions
                | ApiProtocol::Responses
                | ApiProtocol::Messages
                | ApiProtocol::Custom(_) => false,
            };
            if changes_shape {
                return Some((Reason::ToolResultShapeProjectionUnclassified, Unknown));
            }
            None
        }
        _ => None,
    }
}

fn native_google_options_unrepresentable(prompt: &Prompt, target: &ApiProtocol) -> bool {
    if matches!(target, ApiProtocol::Custom(name) if name == "generate_content") {
        return false;
    }
    let native_source = matches!(&prompt.params.extra_protocol, Some(ApiProtocol::Custom(name)) if name == "generate_content");
    let significant = |value: &serde_json::Value| !value.is_null();
    let native_extra = native_source
        && prompt.params.extra.iter().any(|(key, value)| {
            if key == "__google_top_level__" {
                value
                    .as_object()
                    .is_none_or(|fields| fields.values().any(significant))
            } else {
                significant(value)
            }
        });
    let native_default = ["cachedContent", "__google_top_level__"].iter().any(|key| {
        prompt
            .params
            .supplemental_extra
            .get(*key)
            .is_some_and(|value| {
                if *key == "__google_top_level__" {
                    value
                        .as_object()
                        .is_none_or(|fields| fields.values().any(significant))
                } else {
                    significant(value)
                }
            })
    });
    let params = &prompt.params;
    // These native controls have typed slots, but each destination must also
    // have an actual renderer for them. Provenance filtering alone is not a
    // semantic permission to discard a control.
    let typed_loss = native_source
        && match target {
            ApiProtocol::ChatCompletions => {
                params.top_k.is_some()
                    || params.response_modalities.iter().any(|modality| {
                        !matches!(
                            modality,
                            crate::types::Modality::Text | crate::types::Modality::Audio
                        )
                    })
            }
            ApiProtocol::Messages => {
                params.seed.is_some()
                    || params.presence_penalty.is_some()
                    || params.frequency_penalty.is_some()
                    || !params.response_modalities.is_empty()
            }
            ApiProtocol::Responses => {
                params.top_k.is_some()
                    || params.seed.is_some()
                    || !params.stop.is_empty()
                    || params.presence_penalty.is_some()
                    || params.frequency_penalty.is_some()
                    || !params.response_modalities.is_empty()
            }
            _ => false,
        };
    native_extra || native_default || typed_loss
}

fn file_detail_unrepresentable(
    protocol: &ApiProtocol,
    media_type: &str,
    data: &crate::types::DataContent,
    metadata: &crate::types::ProviderMetadata,
) -> bool {
    provider_namespace(metadata, "openai").is_some_and(|fields| fields.get("detail").is_some())
        && match protocol {
            ApiProtocol::Responses => {
                !media_type.starts_with("image/")
                    && media_type != "application/pdf"
                    && !matches!(data, crate::types::DataContent::ProviderFile { .. })
            }
            ApiProtocol::ChatCompletions => !media_type.starts_with("image/"),
            _ => true,
        }
}
