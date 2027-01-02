//! Pure request, response and streaming codecs shared by Core and embedders.
//!
//! Built-in generation codecs use canonical Prompt, GenerateResult and StreamPart
//! values from bitrouter-ai. Parsing and rendering enforce conversion checks.
//! Transport, credentials, routing and replay authorization stay with the caller.

pub mod agent_tools;
mod media;
pub mod usage;
pub mod values;

use crate::conversion::admission::ReportAdmission;

use crate::conversion::error::{ModelError, Result};
use crate::conversion::stream::{SseFrame, StreamError};
use crate::types::{
    ApiProtocol, FinishReason, GenerateResult, Prompt, ProviderMetadata, StreamPart,
    provider_namespace, set_provider_metadata,
};

/// The provider-metadata key under which a lossy finish-reason mapping stashes
/// the **raw** provider finish reason. The canonical [`FinishReason`] enum maps
/// several distinct native reasons onto one variant (Anthropic `stop_sequence`
/// and `end_turn` both → `Stop`; Chat Completions
/// `function_call` → `ToolCalls`), so re-rendering from the enum alone would
/// lose the exact native string on a same-protocol round-trip. Adapters stash
/// the raw string here under their own provider id when (and only when) the
/// mapping is lossy, and read it back on render.
pub(crate) const RAW_FINISH_REASON: &str = "rawFinishReason";

/// Record the raw provider finish-reason string under
/// `meta[provider_id]["rawFinishReason"]` **iff** re-rendering the unified
/// `finish` through `render` would not reproduce `raw` verbatim. Reasons that
/// already round-trip losslessly (e.g. Chat Completions `stop`)
/// store nothing, keeping the metadata map empty in the common case.
///
/// This is the single source of truth every adapter's `parse_response` uses to
/// avoid the documented cross-mapping loss; the matching read is
/// [`rendered_finish_reason`].
pub fn stash_raw_finish_reason(
    meta: &mut ProviderMetadata,
    provider_id: &str,
    raw: Option<&str>,
    finish: Option<&FinishReason>,
    render: impl Fn(&FinishReason) -> String,
) {
    if let (Some(raw), Some(finish)) = (raw, finish)
        && render(finish) != raw
    {
        set_provider_metadata(
            meta,
            provider_id,
            RAW_FINISH_REASON,
            serde_json::Value::String(raw.to_string()),
        );
    }
}

/// Render a result's finish reason to its native wire string, preferring a
/// stashed `rawFinishReason` (under `provider_id`) over the enum mapping so
/// a lossy parse round-trips byte-for-byte. Falls back to `render(finish)` when
/// no raw was stashed (the lossless case) and to `None` when the result carries
/// no finish reason at all.
///
/// The matching write is [`stash_raw_finish_reason`].
pub fn rendered_finish_reason(
    result: &GenerateResult,
    provider_id: &str,
    render: impl Fn(&FinishReason) -> String,
) -> Option<String> {
    let finish = result.finish_reason.as_ref()?;
    let raw = provider_namespace(&result.provider_metadata, provider_id)
        .and_then(|o| o.get(RAW_FINISH_REASON))
        .and_then(|v| v.as_str());
    Some(raw.map_or_else(|| render(finish), str::to_string))
}

/// Apply shared initial request admission before a codec can omit or replay history.
pub(crate) fn require_request_admission(prompt: &Prompt, protocol: &ApiProtocol) -> Result<()> {
    crate::conversion::admission::request_admission(prompt, protocol).require_admitted()
}

/// The input of a call that takes none.
pub(crate) const NO_ARGUMENTS: &str = "{}";

/// The argument text of a function call in a provider's answer, empty when the
/// provider sent none. Any other JSON is an error: read as absent, it would
/// leave a valid-looking call without the arguments the model chose.
pub(crate) fn call_arguments(value: Option<&serde_json::Value>) -> Result<&str> {
    match value {
        None | Some(serde_json::Value::Null) => Ok(""),
        Some(serde_json::Value::String(text)) => Ok(text),
        Some(_) => Err(ModelError::InvalidResponse {
            message: "tool call arguments are not a string".into(),
            usage: None,
        }),
    }
}

/// Refuse output that Chat Completions or Messages cannot say without losing
/// provider state or client work. Reasoning is neither: each renderer shows the
/// visible text it has a place for and leaves the rest out.
pub(crate) fn reject_unrepresentable_output(
    result: &GenerateResult,
    protocol: &ApiProtocol,
) -> Result<()> {
    reject_google_continuity(result, protocol)?;
    reject_citation_output(result, protocol)?;
    let details = provider_namespace(&result.provider_metadata, PROVIDER_ID_OPENAI)
        .and_then(|fields| fields.get("incompleteDetails"));
    if matches!(
        result.finish_reason,
        Some(FinishReason::Length | FinishReason::ContentFilter)
    ) && details.is_some_and(|details| {
        responses::incomplete_details_require_native_for_finish(
            details,
            result.finish_reason.as_ref(),
        )
    }) {
        return reject_response_extension(
            protocol,
            crate::conversion::conversion_report::ConversionStage::ResponseEncoding,
        );
    }
    use crate::conversion::conversion_report::{
        ConversionDisposition, ConversionEffect, ConversionIssue, ConversionLocation,
        ConversionReason, ConversionReport, ConversionStage,
    };
    ConversionReport {
        issues: result
            .content
            .iter()
            .enumerate()
            .filter(|(_, content)| match content {
                crate::types::Content::ToolCall {
                    provider_metadata, ..
                }
                | crate::types::Content::ToolResult {
                    provider_metadata, ..
                } => foreign_agent_call(provider_metadata, protocol),
                crate::types::Content::ToolAddition { .. }
                | crate::types::Content::ResponsesItem { .. } => true,
                crate::types::Content::Document { .. } => true,
                crate::types::Content::ResponsesVideo { .. } => *protocol != ApiProtocol::Responses,
                crate::types::Content::McpToolListing {
                    provider_metadata, ..
                } => foreign_listing(provider_metadata, protocol),
                crate::types::Content::ToolApprovalRequest {
                    provider_metadata, ..
                } => foreign_approval(provider_metadata, protocol),
                _ => false,
            })
            .map(|(block, content)| ConversionIssue {
                stage: ConversionStage::ResponseEncoding,
                protocol: protocol.into(),
                location: ConversionLocation::OutputContent { block },
                reason: if matches!(content, crate::types::Content::ResponsesItem { .. }) {
                    ConversionReason::ResponsesExtensionUnrepresentable
                } else if matches!(content, crate::types::Content::Document { .. }) {
                    ConversionReason::HistoryContentUnrepresentable
                } else if matches!(content, crate::types::Content::ToolApprovalRequest { .. }) {
                    ConversionReason::ApprovalUnrepresentable
                } else {
                    ConversionReason::ProviderToolHistoryUnrepresentable
                },
                effect: ConversionEffect::TaskSemantics,
                disposition: ConversionDisposition::FailOutput,
            })
            .collect(),
        ..Default::default()
    }
    .require_admitted()
}

fn reject_response_extension(
    protocol: &ApiProtocol,
    stage: crate::conversion::conversion_report::ConversionStage,
) -> Result<()> {
    use crate::conversion::conversion_report::{
        ConversionDisposition, ConversionEffect, ConversionIssue, ConversionLocation,
        ConversionReason, ConversionReport,
    };
    ConversionReport {
        issues: vec![ConversionIssue {
            stage,
            protocol: protocol.into(),
            location: ConversionLocation::ResponseExtension,
            reason: ConversionReason::ResponsesExtensionUnrepresentable,
            effect: ConversionEffect::TaskSemantics,
            disposition: ConversionDisposition::FailOutput,
        }],
        ..Default::default()
    }
    .require_admitted()
}

/// Refuse Messages-native tool content (server calls and results, toolset or
/// programmatic block fields) in a result rendered for a Responses client,
/// whose own native items the shared refusal would reject.
pub(crate) fn reject_messages_native_output(result: &GenerateResult) -> Result<()> {
    reject_citation_output(result, &ApiProtocol::Responses)?;
    use crate::conversion::conversion_report::{
        ConversionDisposition, ConversionEffect, ConversionIssue, ConversionLocation,
        ConversionReason, ConversionReport, ConversionStage,
    };
    ConversionReport {
        issues: result
            .content
            .iter()
            .enumerate()
            .filter(|(_, content)| match content {
                crate::types::Content::ToolCall {
                    provider_metadata, ..
                }
                | crate::types::Content::ToolResult {
                    provider_metadata, ..
                } => messages::native_blocks::messages_native(provider_metadata),
                crate::types::Content::McpToolListing {
                    provider_metadata, ..
                } => foreign_listing(provider_metadata, &ApiProtocol::Responses),
                crate::types::Content::ToolApprovalRequest {
                    provider_metadata, ..
                } => foreign_approval(provider_metadata, &ApiProtocol::Responses),
                _ => false,
            })
            .map(|(block, content)| ConversionIssue {
                stage: ConversionStage::ResponseEncoding,
                protocol: (&ApiProtocol::Responses).into(),
                location: ConversionLocation::OutputContent { block },
                reason: if matches!(content, crate::types::Content::ToolApprovalRequest { .. }) {
                    ConversionReason::ApprovalUnrepresentable
                } else {
                    ConversionReason::ProviderToolHistoryUnrepresentable
                },
                effect: ConversionEffect::TaskSemantics,
                disposition: ConversionDisposition::FailOutput,
            })
            .collect(),
        ..Default::default()
    }
    .require_admitted()
}

/// The stream form of [`reject_messages_native_output`].
pub(crate) fn reject_messages_native_part(part: &StreamPart) -> Result<()> {
    reject_citation_part(part, &ApiProtocol::Responses)?;
    reject_foreign_mcp_part(part, &ApiProtocol::Responses)?;
    use crate::conversion::conversion_report::{
        ConversionDisposition, ConversionEffect, ConversionIssue, ConversionLocation,
        ConversionReason, ConversionReport, ConversionStage,
    };
    if !matches!(part, StreamPart::ToolCallDelta { provider_metadata, .. }
        | StreamPart::ServerToolCall { provider_metadata, .. }
        | StreamPart::ServerToolResult { provider_metadata, .. }
        if messages::native_blocks::messages_native(provider_metadata))
    {
        return Ok(());
    }
    ConversionReport {
        issues: vec![ConversionIssue {
            stage: ConversionStage::StreamEncoding,
            protocol: (&ApiProtocol::Responses).into(),
            location: ConversionLocation::StreamToolCall,
            reason: ConversionReason::ProviderToolHistoryUnrepresentable,
            effect: ConversionEffect::TaskSemantics,
            disposition: ConversionDisposition::FailOutput,
        }],
        ..Default::default()
    }
    .require_admitted()
}

/// Whether an MCP tool listing came from another wire than `protocol`.
pub(crate) fn foreign_listing(metadata: &ProviderMetadata, protocol: &ApiProtocol) -> bool {
    match protocol {
        ApiProtocol::Responses => !responses::mcp::is_listing(metadata),
        ApiProtocol::Messages => !messages::mcp_blocks::is_listing(metadata),
        _ => true,
    }
}

/// Whether `protocol` cannot ask a client to approve this MCP call.
pub(crate) fn foreign_approval(metadata: &ProviderMetadata, protocol: &ApiProtocol) -> bool {
    *protocol != ApiProtocol::Responses || !responses::mcp::is_approval_request(metadata)
}

fn reject_foreign_mcp_part(part: &StreamPart, protocol: &ApiProtocol) -> Result<()> {
    use crate::conversion::conversion_report::{
        ConversionDisposition, ConversionEffect, ConversionIssue, ConversionLocation,
        ConversionReason, ConversionReport, ConversionStage,
    };
    let reason = match part {
        StreamPart::McpToolListing {
            provider_metadata, ..
        } if foreign_listing(provider_metadata, protocol) => {
            ConversionReason::ProviderToolHistoryUnrepresentable
        }
        StreamPart::ToolApprovalRequest {
            provider_metadata, ..
        } if foreign_approval(provider_metadata, protocol) => {
            ConversionReason::ApprovalUnrepresentable
        }
        _ => return Ok(()),
    };
    ConversionReport {
        issues: vec![ConversionIssue {
            stage: ConversionStage::StreamEncoding,
            protocol: protocol.into(),
            location: ConversionLocation::StreamToolCall,
            reason,
            effect: ConversionEffect::TaskSemantics,
            disposition: ConversionDisposition::FailOutput,
        }],
        ..Default::default()
    }
    .require_admitted()
}

fn foreign_agent_call(metadata: &ProviderMetadata, protocol: &ApiProtocol) -> bool {
    (*protocol != ApiProtocol::Responses && responses_native_tool(metadata))
        || (*protocol != ApiProtocol::Messages
            && messages::native_blocks::messages_native(metadata))
}

/// Whether canonical tool content records a Responses-only native item, or a
/// call or output bound to a program through its `caller`. Other wires refuse
/// it rather than degrading it to an ordinary function call or result.
pub(crate) fn responses_native_tool(metadata: &ProviderMetadata) -> bool {
    provider_namespace(metadata, PROVIDER_ID_OPENAI).is_some_and(|fields| {
        fields
            .get("type")
            .and_then(serde_json::Value::as_str)
            .is_some_and(responses_native_tool_kind)
            || fields
                .get("caller")
                .is_some_and(|caller| caller["type"] != "direct")
    })
}

/// Responses-only native tool item kinds recorded in
/// `provider_metadata["openai"]["type"]`. Other wires refuse them rather than
/// degrading them to an ordinary function call or result.
fn responses_native_tool_kind(kind: &str) -> bool {
    matches!(
        kind,
        "tool_search_call"
            | "tool_search_output"
            | "custom_tool_call"
            | "custom_tool_call_output"
            | "shell_call"
            | "shell_call_output"
            | "local_shell_call_output"
            | "computer_call"
            | "computer_call_output"
            | "apply_patch_call"
            | "apply_patch_call_output"
            | "program"
            | "program_output"
            | "web_search_call"
            | "file_search_call"
            | "image_generation_call"
            | "code_interpreter_call"
            | "mcp_call"
    )
}

/// The stream form of [`reject_unrepresentable_output`].
pub(crate) fn reject_unrepresentable_part(part: &StreamPart, protocol: &ApiProtocol) -> Result<()> {
    reject_google_continuity_part(part, protocol)?;
    reject_citation_part(part, protocol)?;
    reject_foreign_mcp_part(part, protocol)?;
    if matches!(part, StreamPart::ResponsesItem { .. })
        || matches!(part, StreamPart::ResponseCompleted { status, finish_reason, incomplete_details: Some(details), .. }
            if status == "incomplete" && responses::incomplete_details_require_native_for_finish(details,finish_reason.as_ref()))
    {
        return reject_response_extension(
            protocol,
            crate::conversion::conversion_report::ConversionStage::StreamEncoding,
        );
    }
    use crate::conversion::conversion_report::{
        ConversionDisposition, ConversionEffect, ConversionIssue, ConversionLocation,
        ConversionReason, ConversionReport, ConversionStage,
    };
    if (*protocol != ApiProtocol::Responses && matches!(part, StreamPart::ResponsesVideo { .. }))
        || matches!(part, StreamPart::ToolCallDelta { provider_metadata, .. }
        | StreamPart::ServerToolCall { provider_metadata, .. }
        | StreamPart::ServerToolResult { provider_metadata, .. }
        if foreign_agent_call(provider_metadata, protocol))
    {
        return ConversionReport {
            issues: vec![ConversionIssue {
                stage: ConversionStage::StreamEncoding,
                protocol: protocol.into(),
                location: ConversionLocation::StreamToolCall,
                reason: ConversionReason::ProviderToolHistoryUnrepresentable,
                effect: ConversionEffect::TaskSemantics,
                disposition: ConversionDisposition::FailOutput,
            }],
            ..Default::default()
        }
        .require_admitted();
    }
    // Unsigned thinking is Messages output, but only in a dialect that says so.
    if *protocol == ApiProtocol::Messages
        && matches!(
            part,
            StreamPart::ReasoningEnd {
                native: Some(crate::types::NativeReasoning::Messages(_)),
                ..
            }
        )
    {
        return ConversionReport {
            issues: vec![ConversionIssue {
                stage: ConversionStage::StreamEncoding,
                protocol: protocol.into(),
                location: ConversionLocation::StreamReasoning,
                reason: ConversionReason::NativeReasoningUnrepresentable,
                effect: ConversionEffect::TaskSemantics,
                disposition: ConversionDisposition::FailOutput,
            }],
            ..Default::default()
        }
        .require_admitted();
    }
    Ok(())
}

fn has_google_continuity(metadata: &ProviderMetadata) -> bool {
    provider_namespace(metadata, "google")
        .is_some_and(|fields| fields.contains_key("thoughtSignature"))
}

pub(crate) fn reject_google_continuity(
    result: &GenerateResult,
    protocol: &ApiProtocol,
) -> Result<()> {
    use crate::conversion::conversion_report::{
        ConversionDisposition, ConversionEffect, ConversionIssue, ConversionLocation,
        ConversionReason, ConversionReport, ConversionStage,
    };
    ConversionReport {
        issues: result
            .content
            .iter()
            .enumerate()
            .filter_map(|(block, content)| {
                let metadata = match content {
                    crate::types::Content::ToolCall {
                        provider_metadata, ..
                    } if *protocol != ApiProtocol::ChatCompletions => provider_metadata,
                    crate::types::Content::Text {
                        provider_metadata, ..
                    }
                    | crate::types::Content::File {
                        provider_metadata, ..
                    }
                    | crate::types::Content::Reasoning {
                        provider_metadata, ..
                    } => provider_metadata,
                    _ => return None,
                };
                has_google_continuity(metadata).then(|| ConversionIssue {
                    stage: ConversionStage::ResponseEncoding,
                    protocol: protocol.into(),
                    location: ConversionLocation::OutputContent { block },
                    reason: ConversionReason::NativeContinuityUnrepresentable,
                    effect: ConversionEffect::ReplayAuthority,
                    disposition: ConversionDisposition::FailOutput,
                })
            })
            .collect(),
        ..Default::default()
    }
    .require_admitted()
}

pub(crate) fn reject_google_continuity_part(
    part: &StreamPart,
    protocol: &ApiProtocol,
) -> Result<()> {
    use crate::conversion::conversion_report::{
        ConversionDisposition, ConversionEffect, ConversionIssue, ConversionLocation,
        ConversionReason, ConversionReport, ConversionStage,
    };
    if matches!(part, StreamPart::ToolCallDelta { provider_metadata, .. } if *protocol != ApiProtocol::ChatCompletions && has_google_continuity(provider_metadata))
    {
        return ConversionReport {
            issues: vec![ConversionIssue {
                stage: ConversionStage::StreamEncoding,
                protocol: protocol.into(),
                location: ConversionLocation::StreamToolCall,
                reason: ConversionReason::NativeContinuityUnrepresentable,
                effect: ConversionEffect::ReplayAuthority,
                disposition: ConversionDisposition::FailOutput,
            }],
            ..Default::default()
        }
        .require_admitted();
    }
    Ok(())
}

pub mod chat_completions;
pub mod messages;
pub mod responses;

/// Provider-id prefix for OpenAI tools (Responses wire): `openai.<tool>`.
pub(crate) const PROVIDER_ID_OPENAI: &str = "openai";
/// Provider-id prefix for Anthropic tools (Messages wire): `anthropic.<tool>`.
pub(crate) const PROVIDER_ID_ANTHROPIC: &str = "anthropic";

/// Split a provider-namespaced tool id (`<provider-id>.<tool-name>`, e.g.
/// `openai.web_search_preview`) into `(provider_id, tool_name)`. If the id has
/// no `.` separator the whole string is treated as the tool name with an empty
/// provider id, so a malformed id never panics — the caller renders it verbatim.
pub(crate) fn split_provider_id(id: &str) -> (&str, &str) {
    match id.split_once('.') {
        Some((provider, tool)) => (provider, tool),
        None => ("", id),
    }
}

/// Reconstruct a provider-defined tool's **source-native** wire object from its
/// canonical `(id, name, args)`, as the originating provider serializes it.
///
/// The request serializers share this source-native reconstruction. Admission
/// runs first: Chat's declaration omission is refused, and foreign native-family
/// forwarding requires a classified translation rather than a verbatim guess.
/// This helper does not validate every native attribute or backend capability.
///
/// Native shapes (one comment-linked doc per provider lives at each adapter's
/// tool render site):
/// - OpenAI / Responses — a flat object `{type:<tool>, …args}`.
/// - Anthropic / Messages — `{type:<tool>, name, …args}` (versioned `type` + a
///   stable `name`).
///
/// `args` must be a JSON object; a non-object `args` (only reachable from a
/// hand-built canonical value) is treated as empty so this never panics.
pub(crate) fn provider_defined_native(
    id: &str,
    name: &str,
    args: &serde_json::Value,
) -> serde_json::Value {
    let (provider, tool) = split_provider_id(id);
    let arg_fields = args.as_object().cloned().unwrap_or_default();
    match provider {
        PROVIDER_ID_ANTHROPIC => {
            // Anthropic server tools: `{type:"web_search_20250305", name:"web_search", …args}`.
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), tool.into());
            obj.insert("name".into(), name.into());
            obj.extend(arg_fields);
            serde_json::Value::Object(obj)
        }
        PROVIDER_ID_OPENAI => {
            // Most Responses server tools are identified by `type` alone, but
            // Codex namespace tools carry a distinct, required `name`. The
            // canonical parser defaults an absent name to `type`, so inequality
            // tells us the source supplied meaningful name information.
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), tool.into());
            if name != tool {
                obj.insert("name".into(), name.into());
            }
            obj.extend(arg_fields);
            serde_json::Value::Object(obj)
        }
        // Any other provider id — a flat `{type, …args}` object, which is the
        // most faithful generic verbatim form available here.
        _ => {
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), tool.into());
            obj.extend(arg_fields);
            serde_json::Value::Object(obj)
        }
    }
}

/// A parsed Server-Sent-Events event from an upstream stream.
#[derive(Debug, Clone, Default)]
pub struct SseEvent {
    /// The `event:` field, if the provider sets one (Anthropic does, OpenAI
    /// Chat does not).
    pub event: Option<String>,
    /// The `data:` payload — the raw (usually JSON) string.
    pub data: String,
}

/// **Inbound** conversion: parse a request body that arrived from a client
/// and render the canonical result back. Used by the HTTP server to terminate
/// one inbound wire protocol.
///
/// Stateless. The three built-in adapters are zero-sized.
pub trait InboundAdapter: Send + Sync {
    /// Parse a client request body into a canonical [`Prompt`]. Built-in adapters
    /// refuse their classified ingress omissions before returning a partial Prompt;
    /// incompatibility carries a content-free request-ingress conversion report.
    fn parse_request(&self, body: serde_json::Value) -> Result<Prompt>;

    /// Render a canonical [`GenerateResult`] into this protocol's response
    /// body. `prompt` and `request_id` supply envelope fields the protocol
    /// requires (model echo, response id, …).
    fn render_response(
        &self,
        result: &GenerateResult,
        prompt: &Prompt,
        request_id: &str,
    ) -> Result<serde_json::Value>;

    /// A fresh stateful encoder turning canonical [`StreamPart`]s into this
    /// protocol's SSE frames.
    fn stream_encoder(&self, request_id: &str, model: &str) -> Box<dyn StreamEncoder>;
}

/// **Outbound** conversion: render a canonical request into an upstream
/// provider's wire format and parse its response back. Used by the executor
/// when calling an upstream provider.
///
/// Stateless. The caller supplies transport and selected-target policy.
pub trait OutboundAdapter: Send + Sync {
    /// The wire protocol this adapter speaks.
    fn protocol(&self) -> ApiProtocol;

    /// Render a canonical [`Prompt`] into this protocol's upstream request body.
    fn render_request(&self, prompt: &Prompt) -> Result<serde_json::Value>;

    /// Content-free admission shared by direct calls and router preflight.
    /// Custom adapters can add rules for effects their request renderer detects.
    fn admission(&self, prompt: &Prompt) -> crate::conversion::conversion_report::ConversionReport {
        use crate::conversion::conversion_report::{
            ConversionDisposition, ConversionEffect, ConversionIssue, ConversionLocation,
            ConversionReason, ConversionStage,
        };
        let mut report = crate::conversion::admission::request_admission(prompt, &self.protocol());
        if prompt.response_format.is_some() && !self.supports_response_format() {
            report.issues.push(ConversionIssue {
                stage: ConversionStage::RequestProjection,
                protocol: (&self.protocol()).into(),
                location: ConversionLocation::ResponseFormat,
                reason: ConversionReason::ResponseFormatUnsupported,
                effect: ConversionEffect::TaskSemantics,
                disposition: ConversionDisposition::ExcludeTarget,
            });
        }
        report
    }

    /// Project a provider response object into canonical [`GenerateResult`].
    /// This low-level operation does not validate Core's complete-body terminal
    /// contract. Use [`Self::parse_successful_response`] for complete provider
    /// bodies before rendering them for a client.
    fn parse_response(&self, body: serde_json::Value) -> Result<GenerateResult>;

    /// Decode a successful complete body with Core's terminal/ID validation,
    /// response-error classification and malformed Chat usage retention.
    /// HTTP status policy and delivery remain with the caller.
    ///
    /// # Errors
    /// Rejects invalid JSON, invalid Responses terminals/IDs and invalid output.
    fn parse_successful_response(&self, text: &str) -> Result<GenerateResult> {
        crate::conversion::response::parse_successful_body(&self.protocol(), text, |body| {
            self.parse_response(body)
        })
    }

    /// A fresh stateful decoder turning this protocol's SSE events into
    /// canonical [`StreamPart`]s.
    fn stream_decoder(&self) -> Box<dyn StreamDecoder>;

    /// Whether this protocol can honour
    /// [`Prompt::response_format`](crate::types::Prompt::response_format).
    /// Default is `false` so callers can reject unsupported requests
    /// rather than silently dropping the schema. The three built-in adapters
    /// override this to `true`.
    fn supports_response_format(&self) -> bool {
        false
    }
}

/// Stateful decoder: upstream SSE events → canonical stream parts. Streaming
/// protocols are explicit state machines.
pub trait StreamDecoder: Send {
    /// Feed one SSE event; emit zero or more canonical parts.
    fn decode(&mut self, event: &SseEvent) -> Result<Vec<StreamPart>>;

    /// Validated provider termination held back for trailing usage. Observing
    /// this fact does not authorize delivery or flush/consume decoder state.
    fn pending_terminal(&self) -> Option<StreamPart> {
        None
    }

    /// Canonical parts held for EOF after a validated native terminal, in order.
    /// Observing the tail leaves the decoder intact for late provider faults.
    fn presentation_tail(&self) -> Vec<StreamPart> {
        self.pending_terminal().into_iter().collect()
    }

    /// Called once at stream end; flush any buffered state.
    fn finish(&mut self) -> Result<Vec<StreamPart>> {
        Ok(Vec::new())
    }
}

/// Stateful encoder: canonical stream parts → client SSE frames.
pub trait StreamEncoder: Send {
    /// Encode one canonical part into zero or more complete SSE events.
    /// Each event is an independent bounded delivery unit. Multiple snapshots
    /// from one part need not fit in a single event-sized byte budget.
    fn encode(&mut self, part: &StreamPart) -> Result<Vec<SseFrame>>;

    /// Encode a mid-stream error into a **protocol-shaped terminal error
    /// frame** the client will actually recognise. The default emits an SSE
    /// comment (ignorable); each protocol adapter overrides this to emit its
    /// real error event (Anthropic `error`, OpenAI error chunk, Responses
    /// `response.failed`). After this the stream stops.
    fn encode_error(&mut self, message: &str) -> Vec<SseFrame> {
        vec![SseFrame::Comment(format!("error: {message}"))]
    }

    /// Encode the caller-selected public error after streaming has started.
    /// The caller owns safe message selection and status policy. Custom
    /// encoders inherit the string-based frame until they opt into codes.
    fn encode_stream_error(&mut self, error: &StreamError) -> Vec<SseFrame> {
        self.encode_error(&error.message)
    }

    /// Called once at clean stream end; emit any trailing frames (e.g. the
    /// Chat Completions `[DONE]` sentinel — note Responses must **not** emit it, #454-2).
    fn finish(&mut self) -> Result<Vec<SseFrame>> {
        Ok(Vec::new())
    }
}

/// Look up the [`InboundAdapter`] for a built-in protocol. Custom protocols
/// have no generation adapter. Decisions uses its typed codec separately.
pub fn inbound_adapter_for(protocol: &ApiProtocol) -> Option<Box<dyn InboundAdapter>> {
    match protocol {
        ApiProtocol::ChatCompletions => Some(Box::new(chat_completions::ChatCompletionsAdapter)),
        ApiProtocol::Messages => Some(Box::new(messages::MessagesAdapter)),
        ApiProtocol::Responses => Some(Box::new(responses::ResponsesAdapter)),
        ApiProtocol::Custom(_) | ApiProtocol::Decisions => None,
    }
}

/// Wrap a serde error with the target type name and a truncated body preview —
/// v0 #367 → #391: deserialisation failures must be diagnosable, not opaque.
pub(crate) fn describe_deser_error(
    type_name: &str,
    err: &serde_json::Error,
    body: &serde_json::Value,
) -> crate::conversion::error::ModelError {
    let preview = {
        let s = body.to_string();
        // Take up to 240 chars (not bytes) — slicing at a byte index would
        // panic if the cut fell inside a multi-byte UTF-8 sequence (the body
        // is attacker-controlled JSON, see regression for non-ASCII inputs).
        const PREVIEW_CHARS: usize = 240;
        let truncated: String = s.chars().take(PREVIEW_CHARS).collect();
        if truncated.chars().count() < s.chars().count() {
            format!("{truncated}…")
        } else {
            truncated
        }
    };
    crate::conversion::error::ModelError::invalid_request(format!(
        "failed to deserialize {type_name}: {err} (at line {}, column {}); body preview: {preview}",
        err.line(),
        err.column(),
    ))
}

/// Look up the outbound codec for a built-in generation protocol.
/// Custom protocols and Decisions have no generation codec here.
pub fn outbound_adapter_for(protocol: &ApiProtocol) -> Option<Box<dyn OutboundAdapter>> {
    match protocol {
        ApiProtocol::ChatCompletions => Some(Box::new(chat_completions::ChatCompletionsAdapter)),
        ApiProtocol::Messages => Some(Box::new(messages::MessagesAdapter)),
        ApiProtocol::Responses => Some(Box::new(responses::ResponsesAdapter)),
        ApiProtocol::Custom(_) | ApiProtocol::Decisions => None,
    }
}

fn reject_citations(
    metadata: &ProviderMetadata,
    protocol: &ApiProtocol,
    stream: bool,
) -> Result<()> {
    if !messages::citations::present(metadata) {
        return Ok(());
    }
    if *protocol == ApiProtocol::Messages {
        return Ok(());
    }
    use crate::conversion::conversion_report::{
        ConversionDisposition, ConversionEffect, ConversionIssue, ConversionLocation,
        ConversionReason, ConversionReport, ConversionStage,
    };
    ConversionReport {
        issues: vec![ConversionIssue {
            stage: if stream {
                ConversionStage::StreamEncoding
            } else {
                ConversionStage::ResponseEncoding
            },
            protocol: protocol.into(),
            location: ConversionLocation::ResponseExtension,
            reason: ConversionReason::DocumentCitationUnrepresentable,
            effect: ConversionEffect::TaskSemantics,
            disposition: ConversionDisposition::FailOutput,
        }],
        ..Default::default()
    }
    .require_admitted()
}

fn reject_citation_output(result: &GenerateResult, protocol: &ApiProtocol) -> Result<()> {
    for content in &result.content {
        if messages::citations::validate_content(content)?
            && let crate::types::Content::Text {
                provider_metadata, ..
            } = content
        {
            reject_citations(provider_metadata, protocol, false)?;
        }
    }
    Ok(())
}

fn reject_citation_part(part: &StreamPart, protocol: &ApiProtocol) -> Result<()> {
    if let StreamPart::Source {
        provider_metadata, ..
    } = part
    {
        messages::citations::delta(provider_metadata)?;
        reject_citations(provider_metadata, protocol, true)?;
    } else if let StreamPart::ResponseMetadata { provider_metadata }
    | StreamPart::ToolCallDelta {
        provider_metadata, ..
    }
    | StreamPart::ServerToolCall {
        provider_metadata, ..
    }
    | StreamPart::ServerToolResult {
        provider_metadata, ..
    } = part
        && messages::citations::present(provider_metadata)
    {
        return Err(crate::conversion::error::ModelError::invalid_request(
            "misplaced native citation",
        ));
    }
    Ok(())
}
