//! Responses adapter.
//!
//! Official reference: <https://platform.openai.com/docs/api-reference/responses>
//! Streaming events: <https://platform.openai.com/docs/api-reference/responses-streaming>
//!
//! Responses is its own first-class `ApiProtocol` variant in v1 (v0 only had a
//! conditional branch off Chat Completions). Notable v0 regressions guarded:
//! - #454-3: `input` accepts a plain string **or** an array of items of
//!   several shapes (Codex multi-turn) — parsed leniently, never 400.
//! - #454-2: the streaming envelope is complete, every event carries a
//!   `sequence_number`, `response.completed` carries the full `response`
//!   object, and there is **no** `[DONE]` sentinel.
//! - #432: `response.incomplete` is not mis-flagged as an error. Legacy-only
//!   streams retain unknown-event tolerance; extension-bearing streams require
//!   attributable, representable content rather than silently skipping it.
//! - #434: function-call stream items map `item_id` back to `call_id`, and
//!   argument deltas are not duplicated.

mod extensions;
mod native_items;
mod shell;

use crate::conversion::admission::{ReasoningReplay, ReportAdmission};
use crate::conversion::protocol::values::{
    data_from_url, data_to_url, extra_value_for_protocol, extras_for_protocol,
    media_type_from_path, parse_untyped_tool_result, render_tool_result_output, sorted_object,
    synthesize_source_id,
};
use crate::protocol::responses::{
    ResponsesReasoningConfig, ResponsesRequest, ResponsesText, ResponsesTextFormat, ResponsesTool,
};
use serde::Deserialize as _;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine;
use sha2::{Digest, Sha256};

use crate::conversion::error::{ModelError, Result};
use crate::conversion::protocol::{
    InboundAdapter, NO_ARGUMENTS, OutboundAdapter, PROVIDER_ID_OPENAI, SseEvent, StreamDecoder,
    StreamEncoder, call_arguments, describe_deser_error, provider_defined_native,
};
use crate::conversion::stream::{SseFrame, StreamError};
use crate::types::{
    ApiProtocol, Content, DataContent, FinishReason, GenerateResult, GenerationParams, Message,
    NativeReasoning, Prompt, ProviderMetadata, ReasoningTextKind, ResponseFormat,
    ResponseOutputCommitment, Role, Source, StreamPart, Tool, ToolCallBoundary, ToolChoice,
    ToolResultContentPart, ToolResultOutput, Usage, provider_namespace, set_provider_metadata,
};

const GATEWAY_CONTINUATION_PREFIX: &str = "brc_";
const MAX_GATEWAY_REQUEST_ID_BYTES: usize = 128;
const ASSISTANT_TURN_COMMITMENT_DOMAIN: &[u8] = b"bitrouter.assistant-turn.v1";
const ASSISTANT_TURN_FIELD_DOMAIN: &[u8] = b"bitrouter.assistant-turn.field.v1";
const CAUSAL_PREFIX_ROOT_DOMAIN: &[u8] = b"bitrouter.causal-prefix.root.v1";
const CAUSAL_PREFIX_STEP_DOMAIN: &[u8] = b"bitrouter.causal-prefix.step.v1";
const MAX_STREAMING_COMMITMENT_TOOL_CALLS: usize = 64;

pub(crate) fn validate_extension(item: &serde_json::Value, output: bool) -> Result<()> {
    extensions::validate(item, output)
}

/// Whether native incomplete details cannot faithfully project to an ordinary
/// finish on another wire. Null and unextended token-limit/content-filter
/// reasons are portable; other reasons or fields require Responses.
pub fn incomplete_details_require_native(details: &serde_json::Value) -> bool {
    extensions::foreign_details(details)
}

/// Apply the native-detail portability rule only while its source classification
/// still agrees with the post-hook canonical finish.
pub fn incomplete_details_require_native_for_finish(
    details: &serde_json::Value,
    finish: Option<&FinishReason>,
) -> bool {
    extensions::details_match_finish(details, finish) && incomplete_details_require_native(details)
}

/// Whether Responses-owned settings explicitly carry persistent reasoning.
/// Presence is sufficient; provider-specific validity and clock requirements
/// are separate from codec projection and shared-credential admission.
pub fn has_persistent_reasoning(prompt: &Prompt) -> bool {
    extra_value_for_protocol(&prompt.params, &ApiProtocol::Responses, "reasoning")
        .and_then(|reasoning| reasoning.get("experimental"))
        .and_then(|experimental| experimental.get("persistent"))
        .is_some()
}

/// Fixed-size, protocol-neutral commitment to one canonical assistant turn.
/// Provider metadata and stream fragmentation are intentionally excluded.
#[derive(Clone, PartialEq, Eq)]
pub struct AssistantTurnCommitment {
    encoded: String,
    digest: [u8; 32],
}

impl AssistantTurnCommitment {
    /// Parse the bounded canonical storage representation.
    pub fn parse(value: &str) -> Option<Self> {
        Some(Self {
            encoded: value.to_owned(),
            digest: decode_digest(value)?,
        })
    }

    /// Borrow the bounded canonical storage representation.
    pub fn as_str(&self) -> &str {
        &self.encoded
    }

    fn from_digest(digest: [u8; 32]) -> Self {
        Self {
            encoded: format!("sha256:{}", encode_digest(digest)),
            digest,
        }
    }
}

impl std::fmt::Debug for AssistantTurnCommitment {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("AssistantTurnCommitment(<redacted>)")
    }
}

/// Fixed-size rolling commitment to one complete causal message prefix.
/// The encrypted continuation row supplies owner and gateway identity binding.
#[derive(Clone, PartialEq, Eq)]
pub struct CausalPrefixCommitment {
    encoded: String,
    digest: [u8; 32],
}

impl CausalPrefixCommitment {
    /// Parse the bounded canonical storage representation.
    pub fn parse(value: &str) -> Option<Self> {
        Some(Self {
            encoded: value.to_owned(),
            digest: decode_digest(value)?,
        })
    }

    /// Borrow the bounded canonical storage representation.
    pub fn as_str(&self) -> &str {
        &self.encoded
    }

    fn from_digest(digest: [u8; 32]) -> Self {
        Self {
            encoded: format!("sha256:{}", encode_digest(digest)),
            digest,
        }
    }
}

impl std::fmt::Debug for CausalPrefixCommitment {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CausalPrefixCommitment(<redacted>)")
    }
}

#[derive(Clone, PartialEq, Eq)]
struct FieldDigest {
    len: u64,
    digest: [u8; 32],
}

impl FieldDigest {
    fn from_bytes(value: &[u8]) -> Option<Self> {
        let mut hasher = Sha256::new();
        hasher.update(ASSISTANT_TURN_FIELD_DOMAIN);
        hasher.update(value);
        Some(Self {
            len: u64::try_from(value.len()).ok()?,
            digest: hasher.finalize().into(),
        })
    }
}

struct FieldAccumulator {
    hasher: Sha256,
    len: u64,
}

impl Default for FieldAccumulator {
    fn default() -> Self {
        let mut hasher = Sha256::new();
        hasher.update(ASSISTANT_TURN_FIELD_DOMAIN);
        Self { hasher, len: 0 }
    }
}

impl FieldAccumulator {
    fn update(&mut self, value: &[u8]) -> bool {
        let Ok(len) = u64::try_from(value.len()) else {
            return false;
        };
        let Some(total) = self.len.checked_add(len) else {
            return false;
        };
        self.hasher.update(value);
        self.len = total;
        true
    }

    fn finish(self) -> FieldDigest {
        FieldDigest {
            len: self.len,
            digest: self.hasher.finalize().into(),
        }
    }
}

struct TurnAccumulator {
    hasher: Sha256,
    part_count: u64,
    meaningful: bool,
    valid: bool,
}

impl Default for TurnAccumulator {
    fn default() -> Self {
        let mut hasher = Sha256::new();
        hasher.update(ASSISTANT_TURN_COMMITMENT_DOMAIN);
        Self {
            hasher,
            part_count: 0,
            meaningful: false,
            valid: true,
        }
    }
}

impl TurnAccumulator {
    fn add_part(&mut self, tag: u8, fields: &[FieldDigest], meaningful: bool) {
        if !self.valid {
            return;
        }
        let Some(part_count) = self.part_count.checked_add(1) else {
            self.valid = false;
            return;
        };
        self.hasher.update([tag]);
        self.hasher.update((fields.len() as u64).to_be_bytes());
        for field in fields {
            self.hasher.update(field.len.to_be_bytes());
            self.hasher.update(field.digest);
        }
        self.part_count = part_count;
        self.meaningful |= meaningful;
    }

    fn invalidate(&mut self) {
        self.valid = false;
    }

    fn finish(mut self) -> Option<AssistantTurnCommitment> {
        if !self.valid || !self.meaningful || self.part_count == 0 {
            return None;
        }
        self.hasher.update(self.part_count.to_be_bytes());
        Some(AssistantTurnCommitment::from_digest(
            self.hasher.finalize().into(),
        ))
    }
}

fn encode_digest(digest: [u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut encoded = String::with_capacity(64);
    for byte in digest {
        encoded.push(char::from(HEX[usize::from(byte >> 4)]));
        encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    encoded
}

fn decode_digest(value: &str) -> Option<[u8; 32]> {
    let encoded = value.strip_prefix("sha256:")?.as_bytes();
    if encoded.len() != 64 {
        return None;
    }
    let mut digest = [0_u8; 32];
    for (index, pair) in encoded.as_chunks::<2>().0.iter().enumerate() {
        let high = decode_hex_nibble(pair[0])?;
        let low = decode_hex_nibble(pair[1])?;
        digest[index] = (high << 4) | low;
    }
    Some(digest)
}

fn decode_hex_nibble(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        _ => None,
    }
}

fn field(value: &str) -> Option<FieldDigest> {
    FieldDigest::from_bytes(value.as_bytes())
}

fn bool_field(value: bool) -> FieldDigest {
    let value = [u8::from(value)];
    let mut hasher = Sha256::new();
    hasher.update(ASSISTANT_TURN_FIELD_DOMAIN);
    hasher.update(value);
    FieldDigest {
        len: 1,
        digest: hasher.finalize().into(),
    }
}

fn observe_tool_call(
    turn: &mut TurnAccumulator,
    id: &str,
    name: &str,
    arguments: &str,
    provider_executed: bool,
    dynamic: bool,
) {
    let (Some(id), Some(name), Some(arguments)) = (field(id), field(name), field(arguments)) else {
        turn.invalidate();
        return;
    };
    if id.len == 0 || name.len == 0 {
        turn.invalidate();
        return;
    }
    turn.add_part(
        3,
        &[
            id,
            name,
            arguments,
            bool_field(provider_executed),
            bool_field(dynamic),
        ],
        true,
    );
}

fn observe_content(turn: &mut TurnAccumulator, content: &Content) {
    if observe_server_search(turn, content) {
        return;
    }
    let mut fields = Vec::with_capacity(8);
    let (tag, meaningful) = match content {
        Content::Text { text, .. } => {
            if phased_message(content).is_some() {
                turn.invalidate();
                return;
            }
            let Some(value) = field(text) else {
                turn.invalidate();
                return;
            };
            fields.push(value);
            (1, !text.is_empty())
        }
        Content::Reasoning { text, .. } => {
            let Some(value) = field(text) else {
                turn.invalidate();
                return;
            };
            fields.push(value);
            (2, !text.is_empty())
        }
        Content::ToolCall {
            id,
            name,
            arguments,
            provider_executed,
            dynamic,
            provider_metadata,
        } => {
            if client_tool_metadata_present(provider_metadata) {
                turn.invalidate();
            } else {
                observe_tool_call(turn, id, name, arguments, *provider_executed, *dynamic);
            }
            return;
        }
        Content::ResponsesItem { .. }
        | Content::ToolAddition { .. }
        | Content::ResponsesVideo { .. }
        | Content::Document { .. }
        | Content::File { .. }
        | Content::ToolResult { .. }
        | Content::Source { .. }
        | Content::ToolApprovalRequest { .. }
        | Content::ToolApprovalResponse { .. } => {
            turn.invalidate();
            return;
        }
    };
    turn.add_part(tag, &fields, meaningful);
}

/// Compute the same commitment used by streaming finalization without cloning
/// or retaining the canonical response content.
pub fn assistant_turn_commitment(content: &[Content]) -> Option<AssistantTurnCommitment> {
    if content
        .iter()
        .any(|part| matches!(part, Content::ResponsesVideo { .. }))
    {
        return video::content_commitment(content);
    }
    let mut turn = TurnAccumulator::default();
    for part in content {
        observe_content(&mut turn, part);
    }
    turn.finish()
}

/// Hash the complete terminal Responses output without materializing another
/// transcript. Only protocol-neutral assistant semantics supported by the
/// post-hook stream accumulator are eligible; every other item fails closed.
pub fn terminal_assistant_turn_commitment(
    response: &serde_json::Value,
) -> Option<AssistantTurnCommitment> {
    let output = response.get("output")?.as_array()?;
    if output.iter().any(video::is_item) {
        return video::terminal_commitment(output);
    }
    if output.is_empty() {
        return None;
    }
    let mut turn = TurnAccumulator::default();
    for item in output {
        match item.get("type")?.as_str()? {
            "message" => {
                if item.get("phase").is_some_and(|phase| !phase.is_null()) {
                    return None;
                }
                if item.get("role").and_then(serde_json::Value::as_str) != Some("assistant") {
                    return None;
                }
                let content = item.get("content")?.as_array()?;
                if content.is_empty() {
                    return None;
                }
                for part in content {
                    if !matches!(
                        part.get("type").and_then(serde_json::Value::as_str),
                        Some("output_text" | "text")
                    ) || part.get("annotations").is_some_and(|annotations| {
                        !annotations.as_array().is_some_and(Vec::is_empty)
                    }) {
                        return None;
                    }
                    let text = part.get("text")?.as_str()?;
                    let value = field(text)?;
                    turn.add_part(1, std::slice::from_ref(&value), !text.is_empty());
                }
            }
            "reasoning" => {
                let summary = item.get("summary")?.as_array()?;
                if summary.is_empty() {
                    return None;
                }
                let mut value = FieldAccumulator::default();
                for part in summary {
                    if part.get("type").and_then(serde_json::Value::as_str) != Some("summary_text")
                    {
                        return None;
                    }
                    if !value.update(part.get("text")?.as_str()?.as_bytes()) {
                        return None;
                    }
                }
                let value = value.finish();
                turn.add_part(2, std::slice::from_ref(&value), value.len > 0);
            }
            "function_call" if item.get("namespace").is_none_or(serde_json::Value::is_null) => {
                observe_tool_call(
                    &mut turn,
                    item.get("call_id")?.as_str()?,
                    item.get("name")?.as_str()?,
                    function_arguments(item, response).ok()?,
                    false,
                    false,
                )
            }
            "tool_search_call" | "tool_search_output" if item["execution"] == "server" => {
                observe_content(&mut turn, &search_content(item).ok()?);
            }
            _ => return None,
        }
    }
    turn.finish()
}

fn causal_content_role(message_role: Role, content: &Content) -> Option<Role> {
    if matches!(content, Content::ToolCall {provider_metadata,..}|Content::ToolResult {provider_metadata,..}
        if server_search_metadata(provider_metadata))
    {
        return Some(Role::Assistant);
    }
    match content {
        Content::ResponsesItem { .. } | Content::ToolAddition { .. } => None,
        Content::Text { .. } => Some(message_role),
        Content::Reasoning { .. } | Content::ToolCall { .. } => Some(Role::Assistant),
        Content::ToolResult { .. } => Some(Role::Tool),
        Content::ResponsesVideo { .. }
        | Content::Document { .. }
        | Content::File { .. }
        | Content::Source { .. }
        | Content::ToolApprovalRequest { .. }
        | Content::ToolApprovalResponse { .. } => None,
    }
}

fn causal_message_role(message: &Message) -> Option<Role> {
    if matches!(message.role, Role::System | Role::Developer) {
        return Some(message.role);
    }
    let first = message.content.first()?;
    let role = causal_content_role(message.role, first)?;
    if message
        .content
        .iter()
        .any(|content| causal_content_role(message.role, content) != Some(role))
    {
        return None;
    }
    Some(role)
}

fn observe_causal_content(turn: &mut TurnAccumulator, content: &Content) {
    if observe_server_search(turn, content) {
        return;
    }
    match content {
        Content::Text { .. } | Content::Reasoning { .. } | Content::ToolCall { .. } => {
            observe_content(turn, content);
        }
        Content::ToolResult {
            call_id,
            output,
            dynamic,
            provider_metadata,
            ..
        } => {
            if client_tool_metadata_present(provider_metadata) {
                turn.invalidate();
                return;
            }
            let (output_tag, output_value) = match output {
                ToolResultOutput::Text { value } => ("text", value.as_str()),
                ToolResultOutput::ErrorText { value } => ("error_text", value.as_str()),
                ToolResultOutput::ExecutionDenied { reason } => {
                    ("execution_denied", reason.as_deref().unwrap_or(""))
                }
                ToolResultOutput::Json { .. }
                | ToolResultOutput::ErrorJson { .. }
                | ToolResultOutput::Content { .. } => {
                    turn.invalidate();
                    return;
                }
            };
            let (Some(call_id), Some(output_tag), Some(output_value)) =
                (field(call_id), field(output_tag), field(output_value))
            else {
                turn.invalidate();
                return;
            };
            if call_id.len == 0 {
                turn.invalidate();
                return;
            }
            turn.add_part(
                4,
                &[call_id, output_tag, output_value, bool_field(*dynamic)],
                true,
            );
        }
        Content::ResponsesVideo { .. }
        | Content::Document { .. }
        | Content::File { .. }
        | Content::Source { .. }
        | Content::ToolApprovalRequest { .. }
        | Content::ToolApprovalResponse { .. }
        | Content::ToolAddition { .. }
        | Content::ResponsesItem { .. } => turn.invalidate(),
    }
}

fn initial_causal_prefix() -> CausalPrefixCommitment {
    CausalPrefixCommitment::from_digest(Sha256::digest(CAUSAL_PREFIX_ROOT_DOMAIN).into())
}

fn extend_causal_step(
    prior: &CausalPrefixCommitment,
    role: Role,
    message: &AssistantTurnCommitment,
) -> CausalPrefixCommitment {
    let mut hasher = Sha256::new();
    hasher.update(CAUSAL_PREFIX_STEP_DOMAIN);
    hasher.update(prior.digest);
    hasher.update([match role {
        Role::System => 0,
        Role::User => 1,
        Role::Assistant => 2,
        Role::Tool => 3,
        Role::Developer => 4,
    }]);
    hasher.update(message.digest);
    CausalPrefixCommitment::from_digest(hasher.finalize().into())
}

fn fold_causal_messages(
    prior: Option<&CausalPrefixCommitment>,
    messages: &[Message],
    mut observe: impl FnMut(usize, Role, &CausalPrefixCommitment),
) -> Option<CausalPrefixCommitment> {
    let mut root = prior.cloned().unwrap_or_else(initial_causal_prefix);
    let mut index = 0;
    while index < messages.len() {
        let role = causal_message_role(&messages[index])?;
        let mut end = index + 1;
        let mut turn = TurnAccumulator::default();
        for content in &messages[index].content {
            observe_causal_content(&mut turn, content);
        }
        if matches!(role, Role::Assistant | Role::Tool) {
            while end < messages.len() && causal_message_role(&messages[end]) == Some(role) {
                for content in &messages[end].content {
                    observe_causal_content(&mut turn, content);
                }
                end += 1;
            }
        }
        let message = turn.finish()?;
        root = extend_causal_step(&root, role, &message);
        observe(end, role, &root);
        index = end;
    }
    Some(root)
}

/// Extend an authenticated prior causal root with the current visible suffix
/// and the newly delivered assistant turn. Canonical system/developer messages
/// are causal Responses input items and are therefore committed like other turns;
/// top-level prompt instructions are not part of `messages` and remain request
/// envelope state.
pub fn extend_causal_prefix(
    prior: Option<&CausalPrefixCommitment>,
    messages: &[Message],
    delivered: &AssistantTurnCommitment,
) -> Option<CausalPrefixCommitment> {
    let root = fold_causal_messages(prior, messages, |_, _, _| {})?;
    Some(extend_causal_step(&root, Role::Assistant, delivered))
}

/// Fixed-size HTTP continuation input commitment, using the existing canonical
/// folding rules without retaining a second prompt during a streaming response.
pub struct ContinuationSeed(CausalPrefixCommitment);
impl ContinuationSeed {
    /// Fold the visible input suffix. The caller separately proves its authority.
    pub fn new(messages: &[Message], plan: Option<&CausalPrefixPlan>) -> Option<Self> {
        let (prior, messages) = match plan {
            Some(plan) => (plan.prior.as_ref(), messages.get(plan.suffix_start?..)?),
            None => (None, messages),
        };
        fold_causal_messages(prior, messages, |_, _, _| {}).map(Self)
    }
    /// Extend the input commitment with an acknowledged assistant turn.
    pub fn finish(&self, delivered: &AssistantTurnCommitment) -> CausalPrefixCommitment {
        extend_causal_step(&self.0, Role::Assistant, delivered)
    }
}

/// Find the unique exact prior root in a complete visible history. The match
/// must end at the last assistant turn; truncated and repeated-parent suffixes
/// therefore fail closed.
pub fn find_unique_causal_prefix(
    messages: &[Message],
    expected: &CausalPrefixCommitment,
) -> Option<usize> {
    let mut matching_end = None;
    let mut ambiguous = false;
    let mut last_assistant_end = None;
    fold_causal_messages(None, messages, |end, role, root| {
        if role == Role::Assistant {
            last_assistant_end = Some(end);
            if root == expected && matching_end.replace(end).is_some() {
                ambiguous = true;
            }
        }
    })?;
    let matching_end = matching_end?;
    (!ambiguous && last_assistant_end == Some(matching_end)).then_some(matching_end)
}

/// Request-local instructions for extending a continuation's authenticated
/// causal root during required finalization.
#[derive(Clone, Debug)]
pub struct CausalPrefixPlan {
    prior: Option<CausalPrefixCommitment>,
    suffix_start: Option<usize>,
}

impl CausalPrefixPlan {
    /// Extend `prior` with `messages[suffix_start..]` and the delivered turn.
    pub fn extend(prior: CausalPrefixCommitment, suffix_start: usize) -> Self {
        Self {
            prior: Some(prior),
            suffix_start: Some(suffix_start),
        }
    }

    /// Prevent publication of a new root when ancestry cannot be reconstructed.
    pub fn ineligible() -> Self {
        Self {
            prior: None,
            suffix_start: None,
        }
    }

    /// Compute semantic prefix evidence; the caller must separately check
    /// credential authority, record ownership and delivery lifecycle.
    pub fn finalize(
        &self,
        messages: &[Message],
        delivered: &AssistantTurnCommitment,
    ) -> Option<CausalPrefixCommitment> {
        let start = self.suffix_start?;
        let suffix = messages.get(start..)?;
        extend_causal_prefix(self.prior.as_ref(), suffix, delivered)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StreamingFieldKind {
    Text,
    Reasoning,
}

struct ActiveStreamingField {
    kind: StreamingFieldKind,
    marker: Option<FieldDigest>,
    value: FieldAccumulator,
}

struct StreamingToolCall {
    id: FieldDigest,
    name: Option<FieldDigest>,
    arguments: FieldAccumulator,
}

/// Fixed-size incremental commitment builder for streamed assistant output.
/// It never retains text, reasoning, arguments, files, or tool results.
pub struct StreamingAssistantTurnCommitment {
    video_turn: video::VideoTurnCommitment,
    turn: TurnAccumulator,
    active: Option<ActiveStreamingField>,
    tools: [Option<StreamingToolCall>; MAX_STREAMING_COMMITMENT_TOOL_CALLS],
    tool_count: usize,
    tool_batch_started: bool,
}

impl Default for StreamingAssistantTurnCommitment {
    fn default() -> Self {
        Self {
            video_turn: video::VideoTurnCommitment::default(),
            turn: TurnAccumulator::default(),
            active: None,
            tools: std::array::from_fn(|_| None),
            tool_count: 0,
            tool_batch_started: false,
        }
    }
}

impl StreamingAssistantTurnCommitment {
    fn finish_active(&mut self) {
        let Some(active) = self.active.take() else {
            return;
        };
        let value = active.value.finish();
        let tag = match active.kind {
            StreamingFieldKind::Text => 1,
            StreamingFieldKind::Reasoning => 2,
        };
        self.turn
            .add_part(tag, std::slice::from_ref(&value), value.len > 0);
    }

    fn begin_field(&mut self, kind: StreamingFieldKind, marker: Option<&str>) {
        if self.tool_batch_started {
            self.turn.invalidate();
            return;
        }
        self.finish_active();
        self.active = Some(ActiveStreamingField {
            kind,
            marker: marker.and_then(field),
            value: FieldAccumulator::default(),
        });
    }

    fn update_field(&mut self, kind: StreamingFieldKind, value: &str) {
        if self
            .active
            .as_ref()
            .is_none_or(|active| active.kind != kind)
        {
            self.begin_field(kind, None);
        }
        if let Some(active) = self.active.as_mut()
            && !active.value.update(value.as_bytes())
        {
            self.turn.invalidate();
        }
    }

    fn end_field(&mut self, kind: StreamingFieldKind, marker: &str) {
        let marker = field(marker);
        if self.active.as_ref().is_none_or(|active| {
            active.kind != kind || (active.marker.is_some() && active.marker != marker)
        }) {
            self.turn.invalidate();
            return;
        }
        self.finish_active();
    }

    fn observe_tool_delta(&mut self, id: &str, name: Option<&str>, arguments: &str) {
        self.finish_active();
        self.tool_batch_started = true;
        let Some(id_digest) = field(id) else {
            self.turn.invalidate();
            return;
        };
        if id_digest.len == 0 {
            self.turn.invalidate();
            return;
        }
        let index = self.tools[..self.tool_count]
            .iter()
            .position(|tool| tool.as_ref().is_some_and(|tool| tool.id == id_digest));
        let index = match (index, name) {
            (Some(index), None) => index,
            (Some(_), Some(_)) | (None, None) => {
                self.turn.invalidate();
                return;
            }
            (None, Some(_)) if self.tool_count < MAX_STREAMING_COMMITMENT_TOOL_CALLS => {
                let index = self.tool_count;
                self.tools[index] = Some(StreamingToolCall {
                    id: id_digest,
                    name: None,
                    arguments: FieldAccumulator::default(),
                });
                self.tool_count += 1;
                index
            }
            (None, Some(_)) => {
                self.turn.invalidate();
                return;
            }
        };
        let Some(tool) = self.tools[index].as_mut() else {
            self.turn.invalidate();
            return;
        };
        if let Some(name) = name {
            let Some(name) = field(name) else {
                self.turn.invalidate();
                return;
            };
            if name.len == 0 || tool.name.as_ref().is_some_and(|existing| existing != &name) {
                self.turn.invalidate();
                return;
            }
            tool.name = Some(name);
        }
        if !tool.arguments.update(arguments.as_bytes()) {
            self.turn.invalidate();
        }
    }

    /// Observe one post-hook downstream part.
    pub fn observe(&mut self, part: &StreamPart) {
        self.video_turn.observe(part);
        match part {
            StreamPart::ResponsesOutputItemStart { .. } => {}
            StreamPart::ResponsesVideo { .. } => {
                self.finish_active();
                self.turn.invalidate();
            }
            StreamPart::TextStart { id } => {
                self.begin_field(StreamingFieldKind::Text, Some(id));
            }
            StreamPart::TextDelta { text } => {
                self.update_field(StreamingFieldKind::Text, text);
            }
            StreamPart::TextEnd { id } => self.end_field(StreamingFieldKind::Text, id),
            StreamPart::ReasoningStart { id, .. } => {
                self.begin_field(StreamingFieldKind::Reasoning, Some(id));
            }
            StreamPart::ReasoningDelta { text, .. } => {
                self.update_field(StreamingFieldKind::Reasoning, text);
            }
            StreamPart::ReasoningEnd { id, .. } => {
                self.end_field(StreamingFieldKind::Reasoning, id);
            }
            StreamPart::ToolCallDelta {
                id,
                name,
                arguments,
                provider_metadata,
            } => {
                if provider_metadata.is_empty() {
                    self.observe_tool_delta(id, name.as_deref(), arguments);
                } else {
                    self.turn.invalidate();
                }
            }
            StreamPart::ServerToolCall {
                id,
                name,
                arguments,
                dynamic,
                provider_metadata,
                ..
            } => {
                self.finish_active();
                if server_search_metadata(provider_metadata) {
                    observe_content(
                        &mut self.turn,
                        &Content::ToolCall {
                            id: id.clone(),
                            name: name.clone(),
                            arguments: arguments.clone(),
                            provider_executed: true,
                            dynamic: *dynamic,
                            provider_metadata: provider_metadata.clone(),
                        },
                    );
                    return;
                }
                if !provider_metadata.is_empty() {
                    self.turn.invalidate();
                    return;
                }
                if self.tool_batch_started {
                    self.turn.invalidate();
                    return;
                }
                observe_tool_call(&mut self.turn, id, name, arguments, true, *dynamic);
            }
            StreamPart::ServerToolResult {
                call_id,
                tool_name,
                output,
                dynamic,
                provider_metadata,
            } => {
                self.finish_active();
                if server_search_metadata(provider_metadata) {
                    observe_content(
                        &mut self.turn,
                        &Content::ToolResult {
                            call_id: call_id.clone(),
                            tool_name: tool_name.clone(),
                            output: output.clone(),
                            dynamic: *dynamic,
                            provider_metadata: provider_metadata.clone(),
                        },
                    );
                } else {
                    self.turn.invalidate();
                }
            }
            StreamPart::ResponsesItem { .. }
            | StreamPart::File { .. }
            | StreamPart::Source { .. } => {
                self.finish_active();
                self.turn.invalidate();
            }
            StreamPart::ToolCallEnd { .. }
            | StreamPart::Usage { .. }
            | StreamPart::UsageUnavailable
            | StreamPart::ResponseStarted { .. }
            | StreamPart::ResponseMetadata { .. }
            | StreamPart::MessagesResumption { .. }
            | StreamPart::Finish { .. }
            | StreamPart::ResponseCompleted { .. } => {}
        }
    }

    /// Finalize the bounded commitment. Unsupported or ambiguous stream shapes
    /// return `None`, forcing continuation pinning rather than detach.
    pub fn finish(mut self) -> Option<AssistantTurnCommitment> {
        if self.video_turn.has_video() {
            return self.video_turn.finish();
        }
        self.finish_active();
        for index in 0..self.tool_count {
            let Some(tool) = self.tools[index].take() else {
                self.turn.invalidate();
                continue;
            };
            let Some(name) = tool.name else {
                self.turn.invalidate();
                continue;
            };
            let arguments = tool.arguments.finish();
            self.turn.add_part(
                3,
                &[
                    tool.id,
                    name,
                    arguments,
                    bool_field(false),
                    bool_field(false),
                ],
                true,
            );
        }
        self.turn.finish()
    }
}

fn created_at_unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Encode the existing gateway request id into BitRouter's reserved public
/// Responses continuation namespace.
pub fn encode_gateway_continuation_id(request_id: &str) -> Result<String> {
    validate_gateway_request_id(request_id)?;
    Ok(format!(
        "{GATEWAY_CONTINUATION_PREFIX}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(request_id.as_bytes())
    ))
}

/// Strictly decode a BitRouter public continuation id. Non-reserved provider
/// ids return `None`; malformed reserved ids fail closed.
pub fn decode_gateway_continuation_id(value: &str) -> Result<Option<String>> {
    let Some(payload) = value.strip_prefix(GATEWAY_CONTINUATION_PREFIX) else {
        return Ok(None);
    };
    if payload.is_empty() {
        return Err(ModelError::invalid_request(
            "gateway continuation id has an empty payload",
        ));
    }
    let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| ModelError::invalid_request("gateway continuation id is malformed"))?;
    let request_id = String::from_utf8(decoded)
        .map_err(|_| ModelError::invalid_request("gateway continuation id is not UTF-8"))?;
    validate_gateway_request_id(&request_id)?;
    let canonical = encode_gateway_continuation_id(&request_id)?;
    if canonical != value {
        return Err(ModelError::invalid_request(
            "gateway continuation id is not canonical",
        ));
    }
    Ok(Some(request_id))
}

fn validate_gateway_request_id(request_id: &str) -> Result<()> {
    if request_id.is_empty() {
        return Err(ModelError::invalid_request("request id must not be empty"));
    }
    if request_id.len() > MAX_GATEWAY_REQUEST_ID_BYTES {
        return Err(ModelError::invalid_request(format!(
            "request id exceeds {MAX_GATEWAY_REQUEST_ID_BYTES} bytes"
        )));
    }
    if request_id.chars().any(char::is_control) {
        return Err(ModelError::invalid_request(
            "request id must not contain control characters",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod assistant_turn_commitment_tests {
    use super::*;
    use std::collections::BTreeMap;

    fn text(value: &str) -> Content {
        Content::Text {
            text: value.to_owned(),
            provider_metadata: Default::default(),
        }
    }

    fn client_tool_call(id: &str, name: &str, arguments: &str) -> Content {
        Content::ToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: arguments.to_owned(),
            provider_executed: false,
            dynamic: false,
            provider_metadata: Default::default(),
        }
    }

    #[test]
    fn commitment_is_shared_by_nonstream_history_and_fragmented_streams() {
        let content = vec![text("parent response")];
        let expected = assistant_turn_commitment(&content);
        let mut streamed = StreamingAssistantTurnCommitment::default();
        streamed.observe(&StreamPart::TextStart {
            id: "item-1".into(),
        });
        streamed.observe(&StreamPart::TextDelta {
            text: "parent ".into(),
        });
        streamed.observe(&StreamPart::TextDelta {
            text: "response".into(),
        });
        streamed.observe(&StreamPart::TextEnd {
            id: "item-1".into(),
        });

        assert!(expected.is_some());
        assert_eq!(streamed.finish(), expected);
    }

    #[test]
    fn commitment_ignores_provider_metadata_but_rejects_empty_semantics() {
        let baseline = vec![text("visible")];
        let mut metadata = BTreeMap::new();
        metadata.insert(
            "openai".to_owned(),
            serde_json::json!({"itemId": "provider-private"}),
        );
        let decorated = vec![Content::Text {
            text: "visible".to_owned(),
            provider_metadata: metadata,
        }];

        assert_eq!(
            assistant_turn_commitment(&baseline),
            assistant_turn_commitment(&decorated)
        );
        assert_eq!(assistant_turn_commitment(&[]), None);
        assert_eq!(assistant_turn_commitment(&[text("")]), None);
    }

    #[test]
    fn unsupported_content_fails_closed_in_nonstream_and_streaming_paths() {
        let unsupported = Content::Source {
            source: Source::Url {
                id: "source-1".into(),
                url: "https://example.test/evidence".into(),
                title: Some("evidence".into()),
            },
            provider_metadata: Default::default(),
        };
        assert_eq!(
            assistant_turn_commitment(&[text("answer"), unsupported]),
            None
        );

        let mut streamed = StreamingAssistantTurnCommitment::default();
        streamed.observe(&StreamPart::TextDelta {
            text: "answer".into(),
        });
        streamed.observe(&StreamPart::Source {
            source: Source::Url {
                id: "source-1".into(),
                url: "https://example.test/evidence".into(),
                title: Some("evidence".into()),
            },
            provider_metadata: ProviderMetadata::new(),
        });
        assert_eq!(streamed.finish(), None);
    }

    #[test]
    fn terminal_output_is_authoritative_and_rejects_silently_dropped_items() {
        let supported = serde_json::json!({
            "output": [{
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "answer", "annotations": []}]
            }]
        });
        assert_eq!(
            terminal_assistant_turn_commitment(&supported),
            assistant_turn_commitment(&[text("answer")])
        );

        for unsupported in [
            serde_json::json!({"output": [{"type": "mcp_call", "id": "mcp-1"}]}),
            serde_json::json!({"output": [{"type": "mcp_approval_request", "id": "approval-1"}]}),
            serde_json::json!({"output": [{"type": "web_search_call", "id": "search-1"}]}),
            serde_json::json!({
                "output": [{
                    "type": "message",
                    "role": "assistant",
                    "content": [{
                        "type": "output_text",
                        "text": "answer",
                        "annotations": [{"type": "url_citation", "url": "https://example.test"}]
                    }]
                }]
            }),
        ] {
            assert_eq!(terminal_assistant_turn_commitment(&unsupported), None);
        }
    }

    #[test]
    fn interleaved_tool_call_fragments_match_complete_content() {
        let expected = assistant_turn_commitment(&[
            client_tool_call("call-a", "inspect", r#"{"path":"src/"}"#),
            client_tool_call("call-b", "search", r#"{"query":"TODO"}"#),
        ]);
        let mut streamed = StreamingAssistantTurnCommitment::default();
        for part in [
            StreamPart::ToolCallDelta {
                id: "call-a".into(),
                name: Some("inspect".into()),
                arguments: "{\"path\":\"".into(),
                provider_metadata: Default::default(),
            },
            StreamPart::ToolCallDelta {
                id: "call-b".into(),
                name: Some("search".into()),
                arguments: "{\"query\":\"".into(),
                provider_metadata: Default::default(),
            },
            StreamPart::ToolCallDelta {
                id: "call-a".into(),
                name: None,
                arguments: "src/\"}".into(),
                provider_metadata: Default::default(),
            },
            StreamPart::ToolCallDelta {
                id: "call-b".into(),
                name: None,
                arguments: "TODO\"}".into(),
                provider_metadata: Default::default(),
            },
        ] {
            streamed.observe(&part);
        }

        assert!(expected.is_some());
        assert_eq!(streamed.finish(), expected);
    }

    #[test]
    fn duplicate_name_bearing_tool_call_id_fails_closed() {
        let mut streamed = StreamingAssistantTurnCommitment::default();
        for part in [
            StreamPart::ToolCallDelta {
                id: "call-1".into(),
                name: Some("inspect".into()),
                arguments: "{".into(),
                provider_metadata: Default::default(),
            },
            StreamPart::ToolCallDelta {
                id: "call-1".into(),
                name: Some("inspect".into()),
                arguments: "}".into(),
                provider_metadata: Default::default(),
            },
        ] {
            streamed.observe(&part);
        }

        assert_eq!(streamed.finish(), None);
    }

    #[test]
    fn streaming_tool_call_capacity_is_exactly_sixty_four() {
        let mut at_limit = StreamingAssistantTurnCommitment::default();
        for index in 0..64 {
            at_limit.observe(&StreamPart::ToolCallDelta {
                id: format!("call-{index}"),
                name: Some(format!("tool-{index}")),
                arguments: "{}".into(),
                provider_metadata: Default::default(),
            });
        }
        assert!(at_limit.finish().is_some());

        let mut over_limit = StreamingAssistantTurnCommitment::default();
        for index in 0..65 {
            over_limit.observe(&StreamPart::ToolCallDelta {
                id: format!("call-{index}"),
                name: Some(format!("tool-{index}")),
                arguments: "{}".into(),
                provider_metadata: Default::default(),
            });
        }
        assert_eq!(over_limit.finish(), None);
    }

    #[test]
    fn large_fragmented_stream_has_a_fixed_size_accumulator() {
        const FRAGMENT: &str = "0123456789abcdef0123456789abcdef";
        const REPEATS: usize = 262_144;
        let full = FRAGMENT.repeat(REPEATS);
        let expected = assistant_turn_commitment(&[text(&full)]);
        let mut streamed = StreamingAssistantTurnCommitment::default();
        streamed.observe(&StreamPart::TextStart { id: "large".into() });
        for _ in 0..REPEATS {
            streamed.observe(&StreamPart::TextDelta {
                text: FRAGMENT.into(),
            });
        }
        streamed.observe(&StreamPart::TextEnd { id: "large".into() });

        assert!(std::mem::size_of::<StreamingAssistantTurnCommitment>() <= 32 * 1024);
        assert_eq!(streamed.finish(), expected);
    }

    #[test]
    fn rolling_causal_prefix_binds_the_complete_visible_history() {
        let opening = Message::text(Role::User, "opening request");
        let parent = Message::text(Role::Assistant, "parent response");
        let parent_output = assistant_turn_commitment(&parent.content).expect("parent commitment");
        let root = extend_causal_prefix(None, std::slice::from_ref(&opening), &parent_output)
            .expect("root commitment");
        let followup = Message::text(Role::User, "follow up");
        let visible = vec![opening.clone(), parent.clone(), followup.clone()];

        assert_eq!(find_unique_causal_prefix(&visible, &root), Some(2));

        let changed = vec![
            Message::text(Role::User, "different opening"),
            parent.clone(),
            followup.clone(),
        ];
        let sliding = vec![parent.clone(), followup.clone()];
        let repeated = vec![
            opening,
            parent.clone(),
            Message::text(Role::User, "middle"),
            parent,
            followup,
        ];
        for rejected in [changed, sliding, repeated] {
            assert_eq!(find_unique_causal_prefix(&rejected, &root), None);
        }
    }

    #[test]
    fn assistant_output_item_fragmentation_keeps_one_causal_turn() {
        let opening = Message::text(Role::User, "opening request");
        let parent_content = vec![
            text("I will inspect it."),
            client_tool_call("call-1", "inspect", r#"{"path":"src"}"#),
        ];
        let delivered = assistant_turn_commitment(&parent_content).expect("parent commitment");
        let root = extend_causal_prefix(None, std::slice::from_ref(&opening), &delivered)
            .expect("root commitment");
        let visible = vec![
            opening,
            Message::text(Role::Assistant, "I will inspect it."),
            Message {
                prefix: None,
                role: Role::Assistant,
                content: vec![client_tool_call("call-1", "inspect", r#"{"path":"src"}"#)],
            },
            Message::text(Role::User, "continue"),
        ];

        assert_eq!(find_unique_causal_prefix(&visible, &root), Some(3));
    }

    #[test]
    fn hidden_suffix_extension_matches_the_full_visible_chain() {
        let opening = Message::text(Role::User, "opening request");
        let parent = Message::text(Role::Assistant, "parent response");
        let parent_output = assistant_turn_commitment(&parent.content).expect("parent commitment");
        let root = extend_causal_prefix(None, std::slice::from_ref(&opening), &parent_output)
            .expect("root commitment");
        let followup = Message::text(Role::User, "hidden follow up");
        let second = Message::text(Role::Assistant, "second response");
        let second_output = assistant_turn_commitment(&second.content).expect("second commitment");

        let extended =
            extend_causal_prefix(Some(&root), std::slice::from_ref(&followup), &second_output)
                .expect("extended commitment");
        let rebuilt = extend_causal_prefix(None, &[opening, parent, followup], &second_output)
            .expect("rebuilt commitment");

        assert_eq!(extended, rebuilt);
    }

    #[test]
    fn canonical_system_messages_are_bound_into_the_causal_root() {
        let system = Message::text(Role::System, "system one");
        let changed_system = Message::text(Role::System, "system two");
        let opening = Message::text(Role::User, "opening request");
        let parent = Message::text(Role::Assistant, "parent response");
        let parent_output = assistant_turn_commitment(&parent.content).expect("parent commitment");
        let root = extend_causal_prefix(None, &[system.clone(), opening.clone()], &parent_output)
            .expect("root commitment");
        let exact = vec![
            system,
            opening.clone(),
            parent.clone(),
            Message::text(Role::User, "follow up"),
        ];
        let changed = vec![
            changed_system,
            opening,
            parent,
            Message::text(Role::User, "follow up"),
        ];

        assert_eq!(find_unique_causal_prefix(&exact, &root), Some(3));
        assert_eq!(find_unique_causal_prefix(&changed, &root), None);
    }

    #[test]
    fn terminal_stream_part_debug_redacts_internal_commitment() {
        let sentinel = "sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let terminal = StreamPart::ResponseCompleted {
            id: "resp-debug".into(),
            source_protocol: ApiProtocol::Responses,
            status: "completed".into(),
            incomplete_details: None,
            usage: None,
            finish_reason: None,
            response_output_commitment: Some(ResponseOutputCommitment::new(sentinel.to_owned())),
        };

        let rendered = format!("{terminal:?}");
        assert!(!rendered.contains(sentinel));
        assert!(rendered.contains("<redacted>"));
    }
}

/// Synthesize a stable `tool_call_id` for a [`Content::ToolApprovalRequest`]
/// parsed from a Responses `mcp_approval_request`. That item transmits an
/// `approval_request_id` but no separate tool-call id, and V3's
/// `ToolApprovalRequest` requires one (the AI SDK generates a fresh id here);
/// deriving it deterministically from the approval id (`approval:<id>`) keeps a
/// same-protocol round-trip stable without fabricating provider-side identity.
/// <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/provider/src/language-model/v3/language-model-v3-tool-approval-request.ts>
fn synthesize_approval_tool_call_id(approval_id: &str) -> String {
    format!("approval:{approval_id}")
}

/// The tool-name prefix the AI SDK gives a remote MCP tool surfaced from an
/// `mcp_call` item (`mcp.<name>`). bitrouter keeps the same prefix so the tool
/// name round-trips and the render can recover the bare MCP tool name.
/// <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/openai-responses-language-model.ts>
const RESPONSES_MCP_TOOL_PREFIX: &str = "mcp.";
/// The synthetic tool name for an OpenAI Responses `local_shell_call` — a
/// client-executed shell tool keyed by `call_id`. Matches the AI SDK's custom
/// tool name so the input `action` payload round-trips.
/// <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/tool/local-shell.ts>
const RESPONSES_LOCAL_SHELL_TOOL: &str = "local_shell";
/// The `provider_metadata["openai"]` key holding a Responses output item's `id`,
/// distinct from its `call_id`. Restored on render so a same-protocol round-trip
/// reproduces the original item id (mirrors the AI SDK `itemId` key).
/// <https://platform.openai.com/docs/api-reference/responses/object>
const RESPONSES_ITEM_ID: &str = "itemId";

/// `provider_metadata["openai"]` key and wire field naming the program that
/// made a function or custom tool call.
const CALLER: &str = "caller";
/// `provider_metadata["openai"]` key holding the exact Responses annotation a
/// canonical [`Source`] was lifted from.
const NATIVE_ANNOTATION: &str = "responsesAnnotation";
/// The discriminator the AI SDK stamps on an `mcp_call`'s lowered tool-result
/// body (`{ type: 'call', serverLabel, name, arguments, output?, error? }`). The
/// Responses encoder recognises it to recombine a dynamic `ToolCall` + its
/// same-id `ToolResult` back into a single `mcp_call` item.
/// <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/tool/mcp.ts>
const RESPONSES_MCP_CALL_TAG: &str = "call";

/// Lower an OpenAI Responses `mcp_call` item — a provider-executed remote MCP
/// tool call whose result is carried **inline** — into the canonical pair the
/// AI SDK reference produces: a `dynamic`, provider-executed [`Content::ToolCall`]
/// plus a paired [`Content::ToolResult`] whose body is the MCP-specific
/// `{ type: 'call', serverLabel, name, arguments, output?, error? }` JSON object.
/// Keeping the result as that exact structure (rather than splitting `output`
/// onto a bare string) lets [`render_output_items`] recombine the two parts into
/// one `mcp_call` item, so the inline result round-trips same-protocol exactly.
/// The item `id` correlates the pair and is preserved under
/// `provider_metadata["openai"]["itemId"]`.
/// <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/openai-responses-language-model.ts>
fn parse_mcp_call(item: &serde_json::Value) -> Vec<Content> {
    let id = item
        .get("id")
        .and_then(|i| i.as_str())
        .unwrap_or_default()
        .to_string();
    let name = item
        .get("name")
        .and_then(|n| n.as_str())
        .unwrap_or_default()
        .to_string();
    let arguments = item
        .get("arguments")
        .and_then(|a| a.as_str())
        .unwrap_or_default()
        .to_string();
    // Build the MCP result body, mirroring the AI SDK `mcpOutputSchema`:
    // `{type:'call', serverLabel, name, arguments, output?, error?}`. `output`
    // and `error` are only present when the wire carried them.
    let mut result = serde_json::Map::new();
    result.insert("type".into(), RESPONSES_MCP_CALL_TAG.into());
    if let Some(label) = item.get("server_label") {
        result.insert("serverLabel".into(), label.clone());
    }
    result.insert("name".into(), name.clone().into());
    result.insert("arguments".into(), arguments.clone().into());
    if let Some(output) = item.get("output").filter(|v| !v.is_null()) {
        result.insert("output".into(), output.clone());
    }
    if let Some(error) = item.get("error").filter(|v| !v.is_null()) {
        result.insert("error".into(), error.clone());
    }
    let mut meta = ProviderMetadata::new();
    set_provider_metadata(
        &mut meta,
        PROVIDER_ID_OPENAI,
        RESPONSES_ITEM_ID,
        serde_json::Value::String(id.clone()),
    );
    vec![
        Content::ToolCall {
            id: id.clone(),
            name: format!("{RESPONSES_MCP_TOOL_PREFIX}{name}"),
            arguments,
            provider_executed: true,
            dynamic: true,
            provider_metadata: ProviderMetadata::new(),
        },
        Content::ToolResult {
            call_id: id,
            tool_name: Some(format!("{RESPONSES_MCP_TOOL_PREFIX}{name}")),
            output: ToolResultOutput::Json {
                value: serde_json::Value::Object(result),
            },
            dynamic: true,
            provider_metadata: meta,
        },
    ]
}

/// The OpenAI `itemId` preserved in `provider_metadata`, if any.
fn responses_item_id(meta: &ProviderMetadata) -> Option<String> {
    provider_namespace(meta, PROVIDER_ID_OPENAI)
        .and_then(|o| o.get(RESPONSES_ITEM_ID))
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// Recombine a `dynamic` provider-executed MCP [`Content::ToolCall`] with its
/// inline result — the [`Content::ToolResult`] whose `output` is the
/// `{type:'call', …}` body lowered by [`parse_mcp_call`] — back into a single
/// Responses `mcp_call` output item, inverting the parse split. Returns `None`
/// when `result_output` is not such an MCP-call body (so a dynamic call routed in
/// from a different wire, with no matching MCP result, is not mis-recombined).
/// The emitted item restores `id`, `server_label`, `name`, `arguments`, and the
/// inline `output`/`error`.
/// <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/tool/mcp.ts>
fn render_mcp_call_item(
    call_id: &str,
    result_meta: &ProviderMetadata,
    result_output: &ToolResultOutput,
) -> Option<serde_json::Value> {
    let body = match result_output {
        ToolResultOutput::Json { value } => value.as_object()?,
        _ => return None,
    };
    if body.get("type").and_then(|t| t.as_str()) != Some(RESPONSES_MCP_CALL_TAG) {
        return None;
    }
    let mut item = serde_json::Map::new();
    item.insert("type".into(), "mcp_call".into());
    // Prefer the preserved item id; fall back to the correlating call id.
    let item_id = responses_item_id(result_meta).unwrap_or_else(|| call_id.to_string());
    item.insert("id".into(), item_id.into());
    if let Some(label) = body.get("serverLabel") {
        item.insert("server_label".into(), label.clone());
    }
    if let Some(name) = body.get("name") {
        item.insert("name".into(), name.clone());
    }
    if let Some(arguments) = body.get("arguments") {
        item.insert("arguments".into(), arguments.clone());
    }
    if let Some(output) = body.get("output") {
        item.insert("output".into(), output.clone());
    }
    if let Some(error) = body.get("error") {
        item.insert("error".into(), error.clone());
    }
    Some(serde_json::Value::Object(item))
}

/// Reconstruct a Responses `local_shell_call` output item from a client
/// `local_shell` [`Content::ToolCall`], inverting the `local_shell_call` parse.
/// The `action` is carried verbatim in the call's `{action}` input (so a
/// same-protocol round-trip is byte-faithful), `call_id` is the call id, and the
/// item `id` is restored from `provider_metadata["openai"]["itemId"]`. Returns
/// `None` when the input is not the expected `{action}` object.
/// <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/openai-responses-language-model.ts>
fn render_local_shell_call_item(c: &Content) -> Option<serde_json::Value> {
    let Content::ToolCall {
        id,
        arguments,
        provider_metadata,
        ..
    } = c
    else {
        return None;
    };
    let input: serde_json::Value = serde_json::from_str(arguments).ok()?;
    let action = input.get("action")?.clone();
    let mut item = serde_json::Map::new();
    item.insert("type".into(), "local_shell_call".into());
    item.insert("call_id".into(), id.clone().into());
    // The item `id` is distinct from `call_id` on this wire; restore it when it
    // round-tripped, else fall back to the call id so the item is still valid.
    let item_id = responses_item_id(provider_metadata).unwrap_or_else(|| id.clone());
    item.insert("id".into(), item_id.into());
    item.insert("action".into(), action);
    Some(serde_json::Value::Object(item))
}

/// The Responses protocol adapter.
pub struct ResponsesAdapter;

mod video;

/// Native hosted video intent, independent of model/provider naming.
pub fn has_hosted_video(prompt: &Prompt) -> bool {
    video::has_mode(
        prompt,
        crate::protocol::responses::video::VideoExecution::Server,
    )
}

pub fn has_client_video(prompt: &Prompt) -> bool {
    video::has_mode(
        prompt,
        crate::protocol::responses::video::VideoExecution::Client,
    )
}

pub fn has_native_video(prompt: &Prompt) -> bool {
    video::has_video(prompt)
}

/// A completed provider response can hand video work to the caller without
/// completing the application's workflow. This never changes wire status.
pub fn is_client_video_call(item: &serde_json::Value) -> bool {
    matches!(
        item["type"].as_str(),
        Some("video_metadata_call" | "video_read_call")
    ) && video::output(item, false).is_ok_and(|item| item.is_client_call())
}

pub(crate) fn validate_hosted_video_request(
    prompt: &Prompt,
    protocol: &ApiProtocol,
) -> std::result::Result<(), &'static str> {
    video::validate_request(prompt, protocol)
}

// ===== wire request types =====

fn parse_role(role: &str) -> Result<Role> {
    match role {
        "system" => Ok(Role::System),
        "developer" => Ok(Role::Developer),
        "user" => Ok(Role::User),
        "assistant" => Ok(Role::Assistant),
        "tool" => Ok(Role::Tool),
        other => Err(ModelError::invalid_request(format!(
            "unknown responses message role '{other}'"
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

/// Parse a Responses `content` value (string or array of content parts) into
/// ordered canonical content.
fn parse_responses_content(value: Option<&serde_json::Value>) -> Vec<Content> {
    match value {
        Some(serde_json::Value::String(s)) => vec![Content::Text {
            text: s.clone(),
            provider_metadata: ProviderMetadata::new(),
        }],
        Some(serde_json::Value::Array(parts)) => {
            parts.iter().filter_map(parse_responses_part).collect()
        }
        _ => Vec::new(),
    }
}

/// Parse one Responses content part into canonical content.
/// <https://platform.openai.com/docs/api-reference/responses/create>
fn parse_responses_part(part: &serde_json::Value) -> Option<Content> {
    match part.get("type").and_then(|t| t.as_str())? {
        "input_text" | "output_text" | "text" => Some(Content::Text {
            text: part.get("text").and_then(|t| t.as_str())?.to_string(),
            provider_metadata: part_cache_metadata(part)?,
        }),
        "input_audio" => parse_input_audio(part),
        "input_video_reference" => video::reference(part),
        "input_image" => {
            // An image URL or `data:` URL, or a provider `file_id`.
            if !super::media::one_payload(part, &INPUT_IMAGE_PAYLOADS)
                || !super::media::detail(part.get("detail"))
                || part
                    .get("image_url")
                    .is_some_and(|url| !url.as_str().is_some_and(super::media::image_url))
                || part
                    .get("file_id")
                    .is_some_and(|id| !id.as_str().is_some_and(|id| !id.is_empty()))
            {
                return None;
            }
            let (media_type, data) = match part.get("image_url").and_then(|u| u.as_str()) {
                Some(url) => data_from_url(url),
                None => (
                    None,
                    DataContent::ProviderFile {
                        id: part.get("file_id").and_then(|f| f.as_str())?.to_string(),
                    },
                ),
            };
            // The Responses `input_image` carries the same `detail` hint
            // (`auto` | `low` | `high`) as Chat Completions' `image_url`; it is
            // provider metadata, not a payload field. Preserve it under the
            // `openai` namespace so it round-trips on a Responses request and
            // survives a hop from a Chat Completions client (same namespace).
            // <https://platform.openai.com/docs/api-reference/responses/create>
            let mut provider_metadata = part_cache_metadata(part)?;
            if let Some(detail) = part.get("detail").filter(|v| !v.is_null()) {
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
        "input_file" => {
            let filename = part
                .get("filename")
                .and_then(|f| f.as_str())
                .map(str::to_string);
            if part.get("filename").is_some_and(|value| !value.is_string()) {
                return None;
            }
            if !part
                .get("detail")
                .is_none_or(|v| v.is_null() || matches!(v.as_str(), Some("auto" | "low" | "high")))
            {
                return None;
            }
            let (media_type, data) = parse_input_file_payload(part, filename.as_deref())?;
            let mut metadata = part_cache_metadata(part)?;
            if let Some(detail) = part.get("detail").filter(|v| !v.is_null()) {
                set_provider_metadata(&mut metadata, PROVIDER_ID_OPENAI, "detail", detail.clone());
            }
            Some(Content::File {
                media_type,
                data,
                filename,
                provider_metadata: metadata,
            })
        }
        _ => None,
    }
}

fn part_cache_metadata(part: &serde_json::Value) -> Option<ProviderMetadata> {
    let mut metadata = ProviderMetadata::new();
    if let Some(value) = part.get("prompt_cache_breakpoint") {
        if !value.is_null() {
            use crate::protocol::responses::audio::ResponsesPromptCacheBreakpoint;
            serde_json::from_value::<ResponsesPromptCacheBreakpoint>(value.clone()).ok()?;
        }
        set_provider_metadata(
            &mut metadata,
            PROVIDER_ID_OPENAI,
            "promptCacheBreakpoint",
            value.clone(),
        );
    }
    Some(metadata)
}

fn parse_input_audio(part: &serde_json::Value) -> Option<Content> {
    use crate::protocol::responses::audio::ResponsesInputAudio;
    let audio: ResponsesInputAudio = serde_json::from_value(part.clone()).ok()?;
    let (media_type, data) = match audio {
        ResponsesInputAudio::File {
            file_id, format, ..
        } => (
            format
                .as_ref()
                .map_or("audio/*", |format| format.media_type())
                .to_string(),
            DataContent::ProviderFile { id: file_id },
        ),
        ResponsesInputAudio::Inline { audio_url, .. } => {
            // The typed source has already validated the data URL and base64.
            let (media_type, data) = data_from_url(&audio_url);
            (media_type?, data)
        }
    };
    let mut provider_metadata = part_cache_metadata(part)?;
    set_provider_metadata(
        &mut provider_metadata,
        PROVIDER_ID_OPENAI,
        "inputKind",
        "input_audio".into(),
    );
    if let Some(format) = part.get("format") {
        set_provider_metadata(
            &mut provider_metadata,
            PROVIDER_ID_OPENAI,
            "audioFormat",
            format.clone(),
        );
    }
    Some(Content::File {
        media_type,
        data,
        filename: None,
        provider_metadata,
    })
}

/// Revalidate hook-visible canonical data before dispatch; metadata never
/// restores a stale payload or overrides the content's role/media type.
pub(crate) fn input_audio_part(content: &Content) -> Option<serde_json::Value> {
    let Content::File {
        media_type,
        data,
        filename: None,
        provider_metadata,
    } = content
    else {
        return None;
    };
    let mut part = match data {
        DataContent::ProviderFile { id } => serde_json::json!({"type":"input_audio","file_id":id}),
        DataContent::Base64 { data } => serde_json::json!({
            "type":"input_audio","audio_url":format!("data:{media_type};base64,{data}")
        }),
        DataContent::Url { .. } => return None,
    };
    let fields = provider_namespace(provider_metadata, PROVIDER_ID_OPENAI)?;
    for (key, wire) in [
        ("audioFormat", "format"),
        ("promptCacheBreakpoint", "prompt_cache_breakpoint"),
    ] {
        if let Some(value) = fields.get(key) {
            part[wire] = value.clone();
        }
    }
    let parsed = parse_input_audio(&part)?;
    if !matches!(&parsed, Content::File { media_type: parsed_type, .. } if parsed_type == media_type)
    {
        return None;
    }
    Some(part)
}

/// Parse the inline or URL payload of an `input_file` part. `file_data` is a
/// `data:` URL; `file_url` carries no media type, so it is inferred from the
/// filename, then the URL path, and is otherwise `application/octet-stream`.
/// A `file_id` is a provider file reference of unknown type.
/// <https://developers.openai.com/api/docs/guides/file-inputs>
fn parse_input_file_payload(
    part: &serde_json::Value,
    filename: Option<&str>,
) -> Option<(String, DataContent)> {
    if payload_count(part, &INPUT_FILE_PAYLOADS) != 1 {
        return None;
    }
    let (media_type, data) = match part.get("file_data").and_then(|d| d.as_str()) {
        Some(file_data) => {
            if !file_data.starts_with("data:") || !file_data.contains(";base64,") {
                return None;
            }
            data_from_url(file_data)
        }
        None => {
            let Some(url) = part.get("file_url").and_then(|u| u.as_str()) else {
                let id = part.get("file_id").and_then(|f| f.as_str())?;
                if id.is_empty() {
                    return None;
                }
                return Some((
                    "application/octet-stream".to_string(),
                    DataContent::ProviderFile { id: id.to_string() },
                ));
            };
            let media_type = filename
                .and_then(media_type_from_path)
                .or_else(|| media_type_from_path(url))
                .map(str::to_string);
            (
                media_type,
                DataContent::Url {
                    url: url.to_string(),
                },
            )
        }
    };
    Some((
        media_type.unwrap_or_else(|| "application/octet-stream".to_string()),
        data,
    ))
}

/// The mutually exclusive payload fields of an `input_file` part.
const INPUT_FILE_PAYLOADS: [&str; 3] = ["file_id", "file_data", "file_url"];

/// The mutually exclusive payload fields of an `input_image` part.
const INPUT_IMAGE_PAYLOADS: [&str; 2] = ["file_id", "image_url"];

/// Count the payload fields an `input_file` / `input_image` part sets; a part
/// carries exactly one.
fn payload_count(part: &serde_json::Value, keys: &[&str]) -> usize {
    keys.iter().filter(|key| part.get(**key).is_some()).count()
}

/// Parse a Responses `output_text` part's `annotations[]` into canonical
/// [`Content::Source`] parts, with `next_index` tracking the running citation
/// count so synthesized ids stay unique across parts/items. Mirrors the AI SDK
/// OpenAI Responses mapping:
/// - `url_citation` (`{url, title}`) → [`Source::Url`];
/// - `file_citation` / `container_file_citation` (`{filename, file_id}`) →
///   [`Source::Document`] with `media_type: text/plain`, `title`/`filename` from
///   `filename`;
/// - `file_path` (`{file_id}`) → [`Source::Document`] with
///   `media_type: application/octet-stream`, `title`/`filename` from `file_id`.
///
/// The wire carries no citation id, so one is synthesized (from the url, or from
/// `file_id`/`filename` for documents) + index. The `index`/`start_index` text
/// offsets and the `file_id`/`container_id` provider fields have no canonical
/// slot and are dropped — see [`Source`].
/// <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/openai-responses-language-model.ts>
fn parse_responses_annotations(
    annotations: Option<&serde_json::Value>,
    next_index: &mut usize,
) -> Vec<Content> {
    let Some(arr) = annotations.and_then(|a| a.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for ann in arr {
        let source = match ann.get("type").and_then(|t| t.as_str()) {
            Some("url_citation") => {
                let Some(url) = ann.get("url").and_then(|u| u.as_str()) else {
                    continue;
                };
                Source::Url {
                    id: synthesize_source_id(url, *next_index),
                    url: url.to_string(),
                    title: ann
                        .get("title")
                        .and_then(|t| t.as_str())
                        .map(str::to_string),
                }
            }
            Some("file_citation") | Some("container_file_citation") => {
                let filename = ann
                    .get("filename")
                    .and_then(|f| f.as_str())
                    .unwrap_or_default()
                    .to_string();
                Source::Document {
                    id: synthesize_source_id(&filename, *next_index),
                    media_type: "text/plain".to_string(),
                    title: filename.clone(),
                    filename: (!filename.is_empty()).then_some(filename),
                }
            }
            Some("file_path") => {
                let file_id = ann
                    .get("file_id")
                    .and_then(|f| f.as_str())
                    .unwrap_or_default()
                    .to_string();
                Source::Document {
                    id: synthesize_source_id(&file_id, *next_index),
                    media_type: "application/octet-stream".to_string(),
                    title: file_id.clone(),
                    filename: (!file_id.is_empty()).then_some(file_id),
                }
            }
            _ => continue,
        };
        // The canonical source drops native identity (`file_id`, `container_id`,
        // text offsets); keep the exact annotation for the same wire.
        let mut provider_metadata = ProviderMetadata::new();
        set_provider_metadata(
            &mut provider_metadata,
            PROVIDER_ID_OPENAI,
            NATIVE_ANNOTATION,
            ann.clone(),
        );
        out.push(Content::Source {
            source,
            provider_metadata,
        });
        *next_index += 1;
    }
    out
}

/// Render a canonical source as a Responses annotation, restoring the exact
/// native annotation a Responses upstream produced.
fn render_source_annotation(source: &Source, metadata: &ProviderMetadata) -> serde_json::Value {
    if let Some(annotation) = provider_namespace(metadata, PROVIDER_ID_OPENAI)
        .and_then(|fields| fields.get(NATIVE_ANNOTATION))
        .filter(|annotation| annotation["type"].is_string())
    {
        return annotation.clone();
    }
    match source {
        Source::Url { url, title, .. } => {
            let mut ann = serde_json::Map::new();
            ann.insert("type".into(), "url_citation".into());
            ann.insert("url".into(), url.clone().into());
            if let Some(title) = title {
                ann.insert("title".into(), title.clone().into());
            }
            serde_json::Value::Object(ann)
        }
        Source::Document {
            title, filename, ..
        } => {
            let name = filename.clone().unwrap_or_else(|| title.clone());
            serde_json::json!({
                "type": "file_citation",
                "filename": name,
            })
        }
    }
}

/// Preserve the wire identity of client tools across the canonical boundary.
/// Custom tools take arbitrary text (`input`), and namespace-scoped calls must
/// retain their namespace even when multiple scopes use the same tool name.
fn client_tool_metadata(item: &serde_json::Value) -> ProviderMetadata {
    let mut metadata = ProviderMetadata::new();
    // `caller` names the program that made a call; the client must echo it
    // on the paired output so the provider resumes that program.
    // <https://developers.openai.com/api/docs/guides/tools-programmatic-tool-calling>
    if let Some(caller) = item.get("caller").filter(|caller| !caller.is_null()) {
        set_provider_metadata(&mut metadata, PROVIDER_ID_OPENAI, CALLER, caller.clone());
    }
    for key in ["namespace", "type"] {
        if let Some(value) = item.get(key).filter(|value| value.is_string()) {
            if key == "type"
                && !matches!(
                    value.as_str(),
                    Some(
                        "custom_tool_call"
                            | "custom_tool_call_output"
                            | "tool_search_call"
                            | "tool_search_output"
                    )
                )
            {
                continue;
            }
            set_provider_metadata(&mut metadata, PROVIDER_ID_OPENAI, key, value.clone());
        }
    }
    if matches!(
        item["type"].as_str(),
        Some(
            "tool_search_call"
                | "tool_search_output"
                | "custom_tool_call"
                | "custom_tool_call_output"
        )
    ) {
        for (wire, key) in [("id", "itemId"), ("execution", "execution")] {
            if let Some(value) = item.get(wire) {
                set_provider_metadata(&mut metadata, PROVIDER_ID_OPENAI, key, value.clone());
            }
        }
    }
    metadata
}

fn search_call(metadata: &ProviderMetadata) -> bool {
    provider_namespace(metadata, PROVIDER_ID_OPENAI)
        .and_then(|fields| fields.get("type"))
        .and_then(serde_json::Value::as_str)
        == Some("tool_search_call")
}

fn search_output(metadata: &ProviderMetadata) -> bool {
    provider_namespace(metadata, PROVIDER_ID_OPENAI)
        .and_then(|fields| fields.get("type"))
        .and_then(serde_json::Value::as_str)
        == Some("tool_search_output")
}

fn validate_item_lifecycle(item: &serde_json::Value) -> Result<()> {
    if item
        .get("id")
        .is_some_and(|id| !id.as_str().is_some_and(|id| !id.is_empty()))
        || item.get("status").is_some_and(|status| {
            !matches!(
                status.as_str(),
                Some("in_progress" | "completed" | "incomplete")
            )
        })
    {
        return Err(ModelError::invalid_request(
            "invalid tool item identity or lifecycle",
        ));
    }
    Ok(())
}

fn tool_metadata_with_lifecycle(item: &serde_json::Value) -> Result<ProviderMetadata> {
    let mut metadata = client_tool_metadata(item);
    if matches!(
        item["type"].as_str(),
        Some(
            "custom_tool_call"
                | "custom_tool_call_output"
                | "tool_search_call"
                | "tool_search_output"
        )
    ) {
        validate_item_lifecycle(item)?;
        if matches!(
            item["type"].as_str(),
            Some("custom_tool_call" | "custom_tool_call_output")
        ) && item["call_id"].as_str().is_none_or(str::is_empty)
        {
            return Err(ModelError::invalid_request(
                "custom tool item requires call identity",
            ));
        }
        let server_search = item["execution"] == "server"
            && matches!(
                item["type"].as_str(),
                Some("tool_search_call" | "tool_search_output")
            );
        if item.get("call_id").is_some_and(|id| {
            !(server_search && id.is_null()) && !id.as_str().is_some_and(|id| !id.is_empty())
        }) {
            return Err(ModelError::invalid_request(
                "invalid client tool call identity",
            ));
        }
        if server_search && let Some(call_id) = item.get("call_id") {
            set_provider_metadata(&mut metadata, PROVIDER_ID_OPENAI, "callId", call_id.clone());
        }
        if let Some(status) = item.get("status") {
            set_provider_metadata(&mut metadata, PROVIDER_ID_OPENAI, "status", status.clone());
        }
    }
    Ok(metadata)
}

pub(crate) fn discovered_function(tool: &serde_json::Value) -> Result<Tool> {
    validate_function_declaration(tool)?;
    let wire: ResponsesTool = serde_json::from_value(tool.clone())
        .map_err(|_| ModelError::invalid_request("invalid discovered function definition"))?;
    let parsed = parse_responses_tool(wire);
    match parsed {
        Some(tool) if matches!(&tool, Tool::Function { name, .. } if !name.is_empty()) => Ok(tool),
        _ => Err(ModelError::invalid_request(
            "invalid discovered function definition",
        )),
    }
}

fn validate_function_declaration(tool: &serde_json::Value) -> Result<()> {
    if (tool["type"] == "function" || (tool.get("type").is_none() && tool.get("name").is_some()))
        && tool
            .get("parameters")
            .is_some_and(|parameters| !parameters.is_object())
    {
        return Err(ModelError::invalid_request(
            "function parameters must be an object when supplied",
        ));
    }
    if tool["type"] == "namespace"
        && let Some(tools) = tool.get("tools").and_then(serde_json::Value::as_array)
    {
        for nested in tools {
            validate_function_declaration(nested)?;
        }
    }
    Ok(())
}

fn search_content(item: &serde_json::Value) -> Result<Content> {
    if !item.as_object().is_some_and(|fields| {
        fields.keys().all(|key| {
            matches!(
                key.as_str(),
                "type" | "id" | "call_id" | "status" | "execution"
            ) || (key == "arguments" && item["type"] == "tool_search_call")
                || (key == "tools" && item["type"] == "tool_search_output")
        })
    }) {
        return Err(ModelError::invalid_request(
            "unknown tool search item field",
        ));
    }
    let server = item["execution"] == "server";
    let call_id = item["call_id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .or_else(|| {
            server
                .then(|| item["id"].as_str())
                .flatten()
                .filter(|id| !id.is_empty())
        })
        .ok_or_else(|| ModelError::invalid_request("tool search item requires call_id"))?;
    if !server && item["execution"] != "client" {
        return Err(ModelError::invalid_request("invalid tool search execution"));
    }
    let metadata = tool_metadata_with_lifecycle(item)?;
    match item["type"].as_str() {
        Some("tool_search_call") if item["arguments"].is_object() => Ok(Content::ToolCall {
            id: call_id.to_owned(),
            name: "tool_search".into(),
            arguments: item["arguments"].to_string(),
            provider_executed: server,
            dynamic: false,
            provider_metadata: metadata,
        }),
        Some("tool_search_output") if item["tools"].is_array() => {
            for tool in item["tools"].as_array().into_iter().flatten() {
                if server {
                    validate_function_declaration(tool)?;
                    let wire: ResponsesTool =
                        serde_json::from_value(tool.clone()).map_err(|_| {
                            ModelError::invalid_request("invalid discovered tool definition")
                        })?;
                    if parse_responses_tool(wire).is_none() {
                        return Err(ModelError::invalid_request(
                            "invalid discovered tool definition",
                        ));
                    }
                } else {
                    discovered_function(tool)?;
                }
            }
            Ok(Content::ToolResult {
                call_id: call_id.to_owned(),
                tool_name: Some("tool_search".into()),
                output: ToolResultOutput::Json {
                    value: item["tools"].clone(),
                },
                dynamic: false,
                provider_metadata: metadata,
            })
        }
        _ => Err(ModelError::invalid_request("invalid tool search item")),
    }
}

fn custom_call(metadata: &ProviderMetadata) -> bool {
    provider_namespace(metadata, PROVIDER_ID_OPENAI)
        .and_then(|fields| fields.get("type"))
        .and_then(serde_json::Value::as_str)
        == Some("custom_tool_call")
}

/// Continuation commitments currently bind ordinary function calls only.
fn client_tool_metadata_present(metadata: &ProviderMetadata) -> bool {
    provider_namespace(metadata, PROVIDER_ID_OPENAI)
        .is_some_and(|fields| fields.contains_key("namespace") || fields.contains_key("type"))
}

fn client_call_item(
    id: &str,
    name: &str,
    arguments: &str,
    metadata: &ProviderMetadata,
) -> serde_json::Value {
    let custom = custom_call(metadata);
    if search_call(metadata) {
        let mut item = serde_json::json!({
            "type":"tool_search_call", "call_id":id, "execution":"client",
            "arguments": serde_json::from_str::<serde_json::Value>(arguments)
                .unwrap_or(serde_json::Value::Null),
        });
        apply_search_execution(&mut item, metadata);
        if let Some(identity) =
            provider_namespace(metadata, PROVIDER_ID_OPENAI).and_then(|fields| fields.get("itemId"))
        {
            item["id"] = identity.clone();
        }
        if let Some(status) =
            provider_namespace(metadata, PROVIDER_ID_OPENAI).and_then(|fields| fields.get("status"))
        {
            item["status"] = status.clone();
        }
        return item;
    }
    let mut item = serde_json::json!({
        "type": if custom { "custom_tool_call" } else { "function_call" },
        "call_id": id,
        "name": name,
        (if custom { "input" } else { "arguments" }): arguments,
    });
    if let Some(namespace) =
        provider_namespace(metadata, PROVIDER_ID_OPENAI).and_then(|fields| fields.get("namespace"))
    {
        item["namespace"] = namespace.clone();
    }
    if let Some(caller) =
        provider_namespace(metadata, PROVIDER_ID_OPENAI).and_then(|fields| fields.get(CALLER))
    {
        item[CALLER] = caller.clone();
    }
    if custom
        && let Some(identity) =
            provider_namespace(metadata, PROVIDER_ID_OPENAI).and_then(|fields| fields.get("itemId"))
    {
        item["id"] = identity.clone();
    }
    if custom
        && let Some(status) =
            provider_namespace(metadata, PROVIDER_ID_OPENAI).and_then(|fields| fields.get("status"))
    {
        item["status"] = status.clone();
    }
    item
}

fn validated_client_call_item(
    id: &str,
    name: &str,
    arguments: &str,
    metadata: &ProviderMetadata,
) -> Result<serde_json::Value> {
    if search_call(metadata) {
        validate_search_identity(id, metadata)?;
        if name != "tool_search" {
            return Err(ModelError::invalid_request("invalid search call name"));
        }
    }
    let item = client_call_item(id, name, arguments, metadata);
    if search_call(metadata) {
        search_content(&item)?;
    } else if custom_call(metadata) {
        tool_metadata_with_lifecycle(&item)?;
    }
    Ok(item)
}

fn render_search_output(
    call_id: &str,
    tools: &serde_json::Value,
    metadata: &ProviderMetadata,
) -> Result<serde_json::Value> {
    validate_search_identity(call_id, metadata)?;
    let mut item = serde_json::json!({
        "type":"tool_search_output","execution":"client","call_id":call_id,"tools":tools,
    });
    apply_search_execution(&mut item, metadata);
    if let Some(fields) = provider_namespace(metadata, PROVIDER_ID_OPENAI) {
        for (key, wire) in [("itemId", "id"), ("status", "status")] {
            if let Some(value) = fields.get(key) {
                item[wire] = value.clone();
            }
        }
    }
    search_content(&item)?;
    Ok(item)
}

fn apply_search_execution(item: &mut serde_json::Value, metadata: &ProviderMetadata) {
    if let Some(fields) = provider_namespace(metadata, PROVIDER_ID_OPENAI)
        && fields.get("execution").and_then(serde_json::Value::as_str) == Some("server")
    {
        item["execution"] = "server".into();
        if fields.get("callId").is_some_and(serde_json::Value::is_null) {
            item["call_id"] = serde_json::Value::Null;
        } else if fields
            .get("callId")
            .is_some_and(serde_json::Value::is_string)
        {
            // Keep the validated canonical correlation key already in `item`.
        } else if let Some(item) = item.as_object_mut() {
            item.remove("call_id");
        }
    }
}

fn validate_search_identity(id: &str, metadata: &ProviderMetadata) -> Result<bool> {
    let fields = provider_namespace(metadata, PROVIDER_ID_OPENAI)
        .ok_or_else(|| ModelError::invalid_request("missing search identity"))?;
    match fields.get("execution").and_then(serde_json::Value::as_str) {
        Some("client") if !id.is_empty() => Ok(false),
        Some("server") => {
            let item_id = fields
                .get("itemId")
                .and_then(serde_json::Value::as_str)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| {
                    ModelError::invalid_request("missing server search item identity")
                })?;
            let expected = match fields.get("callId") {
                Some(serde_json::Value::String(call_id)) if !call_id.is_empty() => call_id.as_str(),
                None | Some(serde_json::Value::Null) => item_id,
                _ => {
                    return Err(ModelError::invalid_request(
                        "invalid server search correlation",
                    ));
                }
            };
            if id != expected {
                return Err(ModelError::invalid_request(
                    "server search canonical identity changed",
                ));
            }
            Ok(true)
        }
        _ => Err(ModelError::invalid_request("invalid search execution")),
    }
}

fn render_search_projection(content: &Content) -> Result<Option<serde_json::Value>> {
    let metadata = match content {
        Content::ToolCall {
            provider_metadata, ..
        }
        | Content::ToolResult {
            provider_metadata, ..
        } if search_call(provider_metadata) || search_output(provider_metadata) => {
            provider_metadata
        }
        _ => return Ok(None),
    };
    let item = match content {
        Content::ToolCall {
            id,
            name,
            arguments,
            provider_executed,
            dynamic: false,
            ..
        } if search_call(metadata)
            && name == "tool_search"
            && *provider_executed == validate_search_identity(id, metadata)? =>
        {
            validated_client_call_item(id, name, arguments, metadata)?
        }
        Content::ToolResult {
            call_id,
            tool_name: Some(name),
            output: ToolResultOutput::Json { value },
            dynamic: false,
            ..
        } if search_output(metadata) && name == "tool_search" => {
            render_search_output(call_id, value, metadata)?
        }
        _ => {
            return Err(ModelError::invalid_request(
                "search canonical semantics changed",
            ));
        }
    };
    Ok(Some(item))
}

pub(crate) fn server_search_metadata(metadata: &ProviderMetadata) -> bool {
    (search_call(metadata) || search_output(metadata))
        && provider_namespace(metadata, PROVIDER_ID_OPENAI)
            .and_then(|fields| fields.get("execution"))
            .and_then(serde_json::Value::as_str)
            == Some("server")
}

fn observe_server_search(turn: &mut TurnAccumulator, content: &Content) -> bool {
    let metadata = match content {
        Content::ToolCall {
            provider_metadata, ..
        }
        | Content::ToolResult {
            provider_metadata, ..
        } if server_search_metadata(provider_metadata) => provider_metadata,
        _ => return false,
    };
    let tag = if search_call(metadata) { 6 } else { 7 };
    let item = render_search_projection(content).and_then(|item| {
        item.map(|item| (tag, item))
            .ok_or_else(|| ModelError::invalid_request("invalid server search semantics"))
    });
    match item.and_then(|(tag, item)| {
        serde_json::to_string(&item)
            .map(|item| (tag, item))
            .map_err(|_| ModelError::invalid_request("invalid server search commitment"))
    }) {
        Ok((tag, item)) => {
            if let Some(value) = field(&item) {
                turn.add_part(tag, std::slice::from_ref(&value), true);
            } else {
                turn.invalidate();
            }
        }
        Err(_) => turn.invalidate(),
    }
    true
}

/// Reuse the established validated server-discovery semantics as one indexed
/// part of a video turn. This is delivery evidence, not replay authority.
fn server_search_commitment(content: &Content) -> Option<[u8; 32]> {
    let mut turn = TurnAccumulator::default();
    if !observe_server_search(&mut turn, content) {
        return None;
    }
    Some(turn.finish()?.digest)
}

/// Parse the Responses `input` field — a string or a heterogeneous item array.
/// Request ingress admission rejects omitted shapes before this conversion.
/// Known heterogeneous Codex items and additional_tools declarations remain supported.
fn parse_input(value: &serde_json::Value) -> Result<Vec<Message>> {
    match value {
        serde_json::Value::String(s) => Ok(vec![Message::text(Role::User, s.clone())]),
        serde_json::Value::Array(items) => {
            let mut messages = Vec::new();
            for item in items {
                let item_type = item.get("type").and_then(|t| t.as_str());
                match item_type {
                    Some(_) if video::is_item(item) => {
                        messages.push(Message {
                            prefix: None,
                            role: Role::Assistant,
                            content: vec![video::input(item)?],
                        });
                    }
                    Some(kind) if extensions::is_item(kind) => {
                        extensions::validate(item, false)?;
                        messages.push(Message {
                            role: Role::Assistant,
                            content: vec![Content::ResponsesItem { item: item.clone() }],
                            prefix: None,
                        });
                    }
                    // a plain message item, or an item with no `type` but a `role`
                    Some("message") | None => {
                        if let Some(role) = item.get("role").and_then(|r| r.as_str()) {
                            let role = parse_role(role)?;
                            let mut content = parse_responses_content(item.get("content"));
                            if role == Role::Assistant {
                                for part in &mut content {
                                    if let Content::Text {
                                        provider_metadata, ..
                                    } = part
                                    {
                                        provider_metadata.extend(message_metadata(item));
                                    }
                                }
                            }
                            messages.push(Message {
                                role,
                                content,
                                prefix: None,
                            });
                        }
                    }
                    Some("function_call" | "custom_tool_call") => {
                        messages.push(Message {
                            prefix: None,
                            role: Role::Assistant,
                            // tool calls are single-part assistant turns
                            content: vec![Content::ToolCall {
                                id: item
                                    .get("call_id")
                                    .or_else(|| item.get("id"))
                                    .and_then(|i| i.as_str())
                                    .unwrap_or_default()
                                    .to_string(),
                                name: item
                                    .get("name")
                                    .and_then(|n| n.as_str())
                                    .unwrap_or_default()
                                    .to_string(),
                                arguments: item
                                    .get(if item_type == Some("custom_tool_call") {
                                        "input"
                                    } else {
                                        "arguments"
                                    })
                                    .and_then(|a| a.as_str())
                                    .unwrap_or_default()
                                    .to_string(),
                                // A `function_call` input item is always a client
                                // tool call; provider-executed server-tool calls
                                // (`web_search_call`, …) are never re-sent as
                                // input items.
                                provider_executed: false,
                                // …nor is it a provider-executed MCP (`dynamic`)
                                // call (those arrive as `mcp_call` items).
                                dynamic: false,
                                provider_metadata: tool_metadata_with_lifecycle(item)?,
                            }],
                        });
                    }
                    // OpenAI Responses `function_call_output {call_id, output}`:
                    // `output` is a string, a content-part array, or (loosely) a
                    // bare JSON value, with no tool name and no error flag on the
                    // wire. A string → Text, a part array → Content, any other
                    // value → Json.
                    // <https://platform.openai.com/docs/api-reference/responses/create>
                    Some("function_call_output" | "custom_tool_call_output") => {
                        let output = item
                            .get("output")
                            .map(parse_responses_tool_output)
                            .unwrap_or_else(|| ToolResultOutput::Text {
                                value: String::new(),
                            });
                        messages.push(Message {
                            prefix: None,
                            role: Role::Tool,
                            content: vec![Content::ToolResult {
                                call_id: item
                                    .get("call_id")
                                    .and_then(|i| i.as_str())
                                    .unwrap_or_default()
                                    .to_string(),
                                tool_name: None,
                                output,
                                // A `function_call_output` is a plain client
                                // tool-result item, never an inline MCP result.
                                dynamic: false,
                                provider_metadata: tool_metadata_with_lifecycle(item)?,
                            }],
                        });
                    }
                    Some("tool_search_call" | "tool_search_output") => {
                        messages.push(Message {
                            prefix: None,
                            role: if item_type == Some("tool_search_call")
                                || item["execution"] == "server"
                            {
                                Role::Assistant
                            } else {
                                Role::Tool
                            },
                            content: vec![search_content(item)?],
                        });
                    }
                    // OpenAI Responses `mcp_approval_response {approval_request_id,
                    // approve}` — the human-in-the-loop grant/deny for a
                    // provider-executed MCP tool call. It becomes a
                    // `Content::ToolApprovalResponse` (a `tool`-role part). A
                    // **denial** (`approve == false`) additionally yields a paired
                    // `ToolResult` whose output is `ExecutionDenied`, carrying the
                    // approval id under `provider_metadata["openai"]["approvalId"]`
                    // so render knows the denial was already conveyed by the
                    // approval item and skips re-emitting it as a string — matching
                    // the AI SDK's `execution-denied` skip rule.
                    // <https://platform.openai.com/docs/api-reference/responses/object>
                    // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/convert-to-openai-responses-input.ts>
                    Some("mcp_approval_response") => {
                        let approval_id = item
                            .get("approval_request_id")
                            .and_then(|i| i.as_str())
                            .unwrap_or_default()
                            .to_string();
                        let approved = item
                            .get("approve")
                            .and_then(|a| a.as_bool())
                            .unwrap_or(false);
                        let mut content = vec![Content::ToolApprovalResponse {
                            approval_id: approval_id.clone(),
                            approved,
                            reason: None,
                            provider_metadata: ProviderMetadata::new(),
                        }];
                        if !approved {
                            let mut denial_meta = ProviderMetadata::new();
                            set_provider_metadata(
                                &mut denial_meta,
                                PROVIDER_ID_OPENAI,
                                "approvalId",
                                approval_id.clone().into(),
                            );
                            content.push(Content::ToolResult {
                                call_id: approval_id,
                                tool_name: None,
                                output: ToolResultOutput::ExecutionDenied { reason: None },
                                // An approval denial is not an MCP inline result.
                                dynamic: false,
                                provider_metadata: denial_meta,
                            });
                        }
                        messages.push(Message {
                            prefix: None,
                            role: Role::Tool,
                            content,
                        });
                    }
                    Some("reasoning") => {
                        let native = NativeReasoning::Responses(item.clone());
                        native_reasoning_item(&native).map_err(|_| {
                            ModelError::invalid_request("invalid native Responses reasoning input")
                        })?;
                        messages.push(Message {
                            prefix: None,
                            role: Role::Assistant,
                            content: vec![Content::Reasoning {
                                text: native.visible_text(),
                                provider_metadata: ProviderMetadata::new(),
                                native: Some(native),
                            }],
                        });
                    }
                    // An `mcp_call` echoed back into the request `input[]` (a
                    // stateless client replaying the assistant turn) is lowered to
                    // the same `dynamic` `ToolCall` + inline `ToolResult` pair as
                    // on the response side, carried as one assistant message. This
                    // is symmetric in IR-lowering only: `render_request` then drops
                    // the dynamic pair (a provider-executed call is not replayed on
                    // the input wire, mirroring the AI SDK), so the pair survives a
                    // request→response re-render, not a request→request one.
                    // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/convert-to-openai-responses-input.ts>
                    Some("mcp_call") => {
                        messages.push(Message {
                            prefix: None,
                            role: Role::Assistant,
                            content: parse_mcp_call(item),
                        });
                    }
                    // A `local_shell_call` input item — a client shell call replayed
                    // into the request. Mapped to the same client `local_shell`
                    // `ToolCall` as the response parse, as an assistant message.
                    Some("local_shell_call") => {
                        let call_id = item
                            .get("call_id")
                            .and_then(|i| i.as_str())
                            .unwrap_or_default()
                            .to_string();
                        let action = item.get("action").cloned().unwrap_or(serde_json::json!({}));
                        let mut meta = ProviderMetadata::new();
                        if let Some(id) = item.get("id").and_then(|i| i.as_str()) {
                            set_provider_metadata(
                                &mut meta,
                                PROVIDER_ID_OPENAI,
                                RESPONSES_ITEM_ID,
                                serde_json::Value::String(id.to_string()),
                            );
                        }
                        messages.push(Message {
                            prefix: None,
                            role: Role::Assistant,
                            content: vec![Content::ToolCall {
                                id: call_id,
                                name: RESPONSES_LOCAL_SHELL_TOOL.to_string(),
                                arguments: serde_json::json!({ "action": action }).to_string(),
                                provider_executed: false,
                                dynamic: false,
                                provider_metadata: meta,
                            }],
                        });
                    }
                    // Other native tool items replayed into the request: client
                    // outputs are tool results, calls and hosted outputs are
                    // assistant history. None is re-executed here.
                    Some(kind) if native_items::is_item(kind) => {
                        let content = native_items::parse(item).ok_or_else(|| {
                            ModelError::invalid_request("invalid native tool item")
                        })?;
                        messages.push(Message {
                            prefix: None,
                            role: if native_items::is_assistant_item(kind) {
                                Role::Assistant
                            } else {
                                Role::Tool
                            },
                            content: vec![content],
                        });
                    }
                    // Native shell items replayed into the request. A replayed
                    // `shell_call` is history, never re-executed here; both
                    // hosted and local calls re-render as native input items.
                    Some(kind) if shell::is_item(kind) => {
                        let content = shell::parse(item, false)
                            .ok_or_else(|| ModelError::invalid_request("invalid shell item"))?;
                        messages.push(Message {
                            prefix: None,
                            role: if kind == "shell_call" {
                                Role::Assistant
                            } else {
                                Role::Tool
                            },
                            content: vec![content],
                        });
                    }
                    // Declarations are promoted separately; other omitted shapes
                    // have already been refused by request ingress admission.
                    Some(_) => {}
                }
            }
            Ok(messages)
        }
        _ => Err(ModelError::invalid_request(
            "responses 'input' must be a string or an array of items",
        )),
    }
}

/// Map an OpenAI error object (from the Responses error envelope) to a HTTP
/// status code so 4xx upstream errors are not silently 502'd. A rate limit is
/// identified by its code: `type` names the exhausted limit, such as `tokens`,
/// and `response.failed` carries no type. Spec:
/// <https://platform.openai.com/docs/guides/error-codes> +
/// <https://platform.openai.com/docs/api-reference/responses-streaming/response/failed>.
fn openai_error_status(error: &serde_json::Value) -> u16 {
    if error.get("code").and_then(serde_json::Value::as_str) == Some("rate_limit_exceeded") {
        return 429;
    }
    match openai_error_kind(error) {
        "invalid_request_error" | "audio_too_large" => 400,
        "authentication_error" => 401,
        "permission_error" => 403,
        "not_found_error" => 404,
        "rate_limit_error" | "tokens_limit_error" | "requests_limit_error" => 429,
        "server_error" | "api_error" | "" => 502,
        _ => 502,
    }
}

fn openai_policy_violation(error: Option<&serde_json::Value>, message: &str) -> bool {
    let policy_code = error
        .and_then(|value| value.get("code").or_else(|| value.get("type")))
        .and_then(|value| value.as_str())
        .is_some_and(|value| {
            matches!(
                value,
                "content_policy_violation" | "content_filter" | "safety_violation"
            )
        });
    let normalized = message.to_ascii_lowercase();
    policy_code
        || normalized.contains("flagged for possible cybersecurity risk")
        || normalized.contains("content policy violation")
}

fn openai_error_kind(error: &serde_json::Value) -> &str {
    error
        .get("type")
        .and_then(serde_json::Value::as_str)
        .filter(|kind| !kind.is_empty() && *kind != "error")
        .or_else(|| error.get("code").and_then(serde_json::Value::as_str))
        .unwrap_or("")
}

/// Validate provider failure independently of parsing successful output. A
/// failed response is terminal evidence, including any independently valid
/// usage, rather than an inference with an unknown outcome.
/// <https://developers.openai.com/api/reference/resources/responses/streaming-events#response.failed>
pub fn failed_terminal(body: &serde_json::Value) -> Option<(ModelError, Option<Usage>)> {
    if body.get("status")?.as_str()? != "failed" || body.get("id")?.as_str()?.is_empty() {
        return None;
    }
    let error = body.get("error")?;
    let message = error.get("message")?.as_str()?;
    let status = openai_error_status(error);
    let failure = if openai_policy_violation(Some(error), message) {
        ModelError::PolicyViolation {
            message: message.to_owned(),
        }
    } else if status == 400 {
        ModelError::ProviderBadRequest {
            error: error.clone(),
        }
    } else {
        ModelError::Provider {
            status,
            message: message.to_owned(),
        }
    };
    match checked_usage(body.get("usage")) {
        Ok(usage) => Some((failure, usage)),
        Err(error) => Some((error, None)),
    }
}

fn terminal_finish(response: &serde_json::Value) -> Option<FinishReason> {
    match response.get("status")?.as_str()? {
        "completed" => {
            let has_call = response["output"].as_array().is_some_and(|items| {
                items.iter().any(|item| {
                    matches!(
                        item["type"].as_str(),
                        Some("function_call" | "custom_tool_call")
                    ) || is_client_video_call(item)
                }) || shell::has_client_call(items)
                    || native_items::has_client_call(items)
            });
            Some(if has_call {
                FinishReason::ToolCalls
            } else {
                FinishReason::Stop
            })
        }
        "incomplete" if response["incomplete_details"]["reason"] == "content_filter" => {
            Some(FinishReason::ContentFilter)
        }
        "incomplete" => Some(FinishReason::Length),
        _ => None,
    }
}

fn terminal_fields(reason: Option<&FinishReason>) -> (&'static str, Option<&'static str>) {
    match reason {
        Some(FinishReason::Length) => ("incomplete", Some("max_output_tokens")),
        Some(FinishReason::ContentFilter) => ("incomplete", Some("content_filter")),
        Some(FinishReason::Error(_)) => ("failed", None),
        _ => ("completed", None),
    }
}

/// Refuse items/content the input mapper would otherwise omit. Tool declarations
/// are handled by the existing additional_tools promotion, not treated as history.
fn ingress_admission(
    body: &serde_json::Value,
) -> crate::conversion::conversion_report::ConversionReport {
    use crate::conversion::conversion_report::{
        ConversionEffect, ConversionLocation, ConversionReason, ConversionReport,
    };
    let mut report = ConversionReport::default();
    let Some(items) = body.get("input").and_then(serde_json::Value::as_array) else {
        return report;
    };
    for (item, value) in items.iter().enumerate() {
        match value.get("type").and_then(serde_json::Value::as_str) {
            Some(kind) if extensions::is_item(kind) => {
                if extensions::validate(value, false).is_err() {
                    report.push_ingress(
                        &ApiProtocol::Responses,
                        ConversionLocation::InputItem { item },
                        ConversionReason::InputContentUnrepresentable,
                        ConversionEffect::TaskSemantics,
                    );
                }
            }
            Some("message") | None
                if value
                    .get("role")
                    .and_then(serde_json::Value::as_str)
                    .is_some() =>
            {
                if let Some(content) = value.get("content").filter(|value| !value.is_null()) {
                    if let Some(parts) = content.as_array() {
                        for (block, part) in parts.iter().enumerate() {
                            let refusal = if (value["role"] == "assistant"
                                && part["type"] == "input_image")
                                || (value["role"] != "user"
                                    && matches!(
                                        part["type"].as_str(),
                                        Some("input_audio" | "input_video_reference")
                                    )) {
                                Some((
                                    ConversionReason::InputContentUnrepresentable,
                                    ConversionEffect::TaskSemantics,
                                ))
                            } else if parse_responses_part(part).is_none() {
                                Some((
                                    ConversionReason::UnclassifiedInputContent,
                                    ConversionEffect::Unknown,
                                ))
                            } else if match part.get("type").and_then(serde_json::Value::as_str) {
                                Some("input_file") => payload_count(part, &INPUT_FILE_PAYLOADS) > 1,
                                Some("input_image") => {
                                    payload_count(part, &INPUT_IMAGE_PAYLOADS) > 1
                                }
                                _ => false,
                            } {
                                Some((
                                    ConversionReason::InputContentUnrepresentable,
                                    ConversionEffect::TaskSemantics,
                                ))
                            } else {
                                None
                            };
                            if let Some((reason, effect)) = refusal {
                                report.push_ingress(
                                    &ApiProtocol::Responses,
                                    ConversionLocation::InputContent { item, block },
                                    reason,
                                    effect,
                                );
                            }
                        }
                    } else if !content.is_string() {
                        report.push_ingress(
                            &ApiProtocol::Responses,
                            ConversionLocation::InputContentValue { item },
                            ConversionReason::UnclassifiedInputContent,
                            ConversionEffect::Unknown,
                        );
                    }
                }
            }
            Some("function_call_output" | "custom_tool_call_output") => {
                if let Some(parts) = value.get("output").and_then(serde_json::Value::as_array) {
                    for (block, part) in parts.iter().enumerate() {
                        let refusal = if parse_responses_tool_output_part(part).is_none() {
                            Some((
                                ConversionReason::UnclassifiedInputContent,
                                ConversionEffect::Unknown,
                            ))
                        } else if match part.get("type").and_then(serde_json::Value::as_str) {
                            Some("input_file") => payload_count(part, &INPUT_FILE_PAYLOADS) > 1,
                            Some("input_image") => payload_count(part, &INPUT_IMAGE_PAYLOADS) > 1,
                            _ => false,
                        } {
                            Some((
                                ConversionReason::InputContentUnrepresentable,
                                ConversionEffect::TaskSemantics,
                            ))
                        } else if part.get("filename").is_some_and(|value| !value.is_null()) {
                            Some((
                                ConversionReason::InputAttributeUnclassified,
                                ConversionEffect::Unknown,
                            ))
                        } else {
                            None
                        };
                        if let Some((reason, effect)) = refusal {
                            report.push_ingress(
                                &ApiProtocol::Responses,
                                ConversionLocation::InputToolResultContent { item, block },
                                reason,
                                effect,
                            );
                        }
                    }
                }
            }
            Some(_) if video::is_item(value) => {
                if video::input(value).is_err() {
                    report.push_ingress(
                        &ApiProtocol::Responses,
                        ConversionLocation::InputItem { item },
                        ConversionReason::InputContentUnrepresentable,
                        ConversionEffect::TaskSemantics,
                    );
                }
            }
            Some("function_call" | "custom_tool_call") => {
                let field = if value.get("type").and_then(serde_json::Value::as_str)
                    == Some("custom_tool_call")
                {
                    "input"
                } else {
                    "arguments"
                };
                if value.get(field).is_some_and(|value| !value.is_string()) {
                    report.push_ingress(
                        &ApiProtocol::Responses,
                        ConversionLocation::InputItem { item },
                        ConversionReason::ToolArgumentsUnrepresentable,
                        ConversionEffect::TaskSemantics,
                    );
                }
            }
            Some("tool_search_call" | "tool_search_output") => {
                if search_content(value).is_err() {
                    report.push_ingress(
                        &ApiProtocol::Responses,
                        ConversionLocation::InputItem { item },
                        ConversionReason::UnclassifiedInputItem,
                        ConversionEffect::TaskSemantics,
                    );
                }
            }
            Some(kind) if shell::is_item(kind) => {
                if shell::parse(value, false).is_none() {
                    report.push_ingress(
                        &ApiProtocol::Responses,
                        ConversionLocation::InputItem { item },
                        ConversionReason::UnclassifiedInputItem,
                        ConversionEffect::TaskSemantics,
                    );
                }
            }
            Some(kind) if native_items::is_item(kind) => {
                if native_items::parse(value).is_none() {
                    report.push_ingress(
                        &ApiProtocol::Responses,
                        ConversionLocation::InputItem { item },
                        ConversionReason::UnclassifiedInputItem,
                        ConversionEffect::TaskSemantics,
                    );
                }
            }
            Some(
                "mcp_approval_response"
                | "reasoning"
                | "mcp_call"
                | "local_shell_call"
                | "additional_tools",
            ) => {}
            _ => report.push_ingress(
                &ApiProtocol::Responses,
                ConversionLocation::InputItem { item },
                ConversionReason::UnclassifiedInputItem,
                ConversionEffect::Unknown,
            ),
        }
    }
    report
}

impl InboundAdapter for ResponsesAdapter {
    fn parse_request(&self, body: serde_json::Value) -> Result<Prompt> {
        if let Some(tools) = body.get("tools").and_then(serde_json::Value::as_array) {
            for tool in tools {
                validate_function_declaration(tool)?;
                if tool["type"] == "video_read" {
                    video::validate_tool(tool)?;
                }
            }
        }
        // The envelope deserializes strictly; `input` stays `Value` and is
        // checked by ingress admission before parse_input can omit a shape.
        // Known Codex-style heterogeneous items remain supported.
        let req = ResponsesRequest::deserialize(&body)
            .map_err(|_| ModelError::invalid_request("failed to deserialize ResponsesRequest"))?;
        ingress_admission(&body).require_admitted()?;

        let messages = parse_input(&req.input)?;
        let system = req.instructions.filter(|s| !s.is_empty());

        // Responses packs function tools and provider-defined ("server") tools
        // into one flat array, discriminated by `type`. `type:"function"` (or a
        // typeless entry that still carries a `name`, tolerated for lenient
        // clients) becomes a `Tool::Function`; every other `type`
        // (`web_search_preview`, `code_interpreter`, `file_search`,
        // `image_generation`, `computer_use_preview`, …) is a provider-defined
        // tool whose config keys ride in `extra` and are preserved verbatim under
        // an `openai.<type>` id.
        // <https://platform.openai.com/docs/api-reference/responses/create#responses-create-tools>
        let mut tools: Vec<_> = req
            .tools
            .into_iter()
            .filter_map(parse_responses_tool)
            .collect();
        // Recent Codex clients send local tool declarations as developer
        // `additional_tools` input items instead of the top-level array. They
        // are declarations, not messages; promote them through the same tool
        // parser so namespace names and nested custom-tool schemas survive.
        if let Some(items) = req.input.as_array() {
            for item in items {
                if item.get("type").and_then(serde_json::Value::as_str) != Some("additional_tools")
                {
                    continue;
                }
                let definitions = item.get("tools").cloned().unwrap_or_default();
                if let Some(tools) = definitions.as_array() {
                    for tool in tools {
                        validate_function_declaration(tool)?;
                    }
                }
                let declarations: Vec<ResponsesTool> = serde_json::from_value(definitions.clone())
                    .map_err(|error| {
                        describe_deser_error("additional_tools.tools", &error, &definitions)
                    })?;
                tools.extend(declarations.into_iter().filter_map(parse_responses_tool));
            }
        }

        // `text` is a typed field. Promote `text.format: json_schema` into the
        // canonical slot; other formats and sibling keys (e.g. `verbosity`)
        // re-attach to `extra["text"]` to pass through on render.
        let mut extra = req.extra;
        if let Some(options) = req.prompt_cache_options {
            extra.insert(
                "prompt_cache_options".into(),
                serde_json::to_value(options)
                    .map_err(|_| ModelError::invalid_request("invalid prompt cache options"))?,
            );
        }
        let reasoning_effort = req.reasoning.and_then(|reasoning| {
            let ResponsesReasoningConfig {
                effort,
                extra: mut reasoning_extra,
            } = reasoning;
            if body["reasoning"]
                .get("effort")
                .is_some_and(serde_json::Value::is_null)
            {
                reasoning_extra.insert("effort".into(), serde_json::Value::Null);
            }
            if !reasoning_extra.is_empty() {
                extra.insert(
                    "reasoning".to_string(),
                    serde_json::Value::Object(sorted_object(reasoning_extra)),
                );
            }
            effort
        });
        let response_format = match req.text {
            Some(ResponsesText {
                format,
                extra: text_extra,
            }) => match format {
                Some(ResponsesTextFormat::JsonSchema {
                    name,
                    description,
                    strict,
                    schema,
                }) => {
                    if !text_extra.is_empty() {
                        extra.insert(
                            "text".to_string(),
                            serde_json::Value::Object(sorted_object(text_extra)),
                        );
                    }
                    Some(ResponseFormat::JsonSchema {
                        name: Some(name),
                        description,
                        strict,
                        schema,
                    })
                }
                other => {
                    let mut text_map = sorted_object(text_extra);
                    if let Some(f) = other
                        && let Ok(v) = serde_json::to_value(&f)
                    {
                        text_map.insert("format".to_string(), v);
                    }
                    if !text_map.is_empty() {
                        extra.insert("text".to_string(), serde_json::Value::Object(text_map));
                    }
                    None
                }
            },
            None => None,
        };

        // Promote a known-shape `tool_choice` into the canonical slot so it can
        // translate across protocols; unmapped shapes (hosted-tool selectors,
        // `allowed_tools`, …) stay in `extra` and pass through.
        let tool_choice = parse_responses_tool_choice(&mut extra);

        let prompt = Prompt {
            model: req.model,
            system,
            // Responses carries no system-level `cache_control` on its wire.
            system_provider_metadata: ProviderMetadata::new(),
            messages,
            tools,
            params: GenerationParams {
                temperature: req.temperature,
                top_p: req.top_p,
                max_tokens: req.max_output_tokens,
                chat_token_limit_field: None,
                chat_thinking: None,
                reasoning_effort,
                reasoning_effort_source: Default::default(),
                response_modalities: Vec::new(),
                // The Responses API has no top-level top_k / seed / stop /
                // presence_penalty / frequency_penalty — they are unsupported on
                // this wire and dropped by the reference implementation, so the
                // canonical slots stay empty here and the outbound adapter
                // renders none of them.
                // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/openai-responses-language-model.ts>
                top_k: None,
                seed: None,
                stop: Vec::new(),
                presence_penalty: None,
                frequency_penalty: None,
                store: req.store,
                parallel_tool_calls: req.parallel_tool_calls,
                chat_stream_options: None,
                extra_protocol: Some(ApiProtocol::Responses),
                supplemental_extra: HashMap::new(),
                // Splat every remaining Responses-API field without a typed slot
                // — max_tool_calls, metadata, include[], previous_response_id,
                // stream_options, … — into `extra`
                // so render_request can put them back.
                extra,
            },
            response_format,
            tool_choice,
            stream: req.stream,
        };
        crate::conversion::protocol::agent_tools::validate(&prompt)?;
        if let Err(message) = video::validate_request(&prompt, &ApiProtocol::Responses) {
            return Err(ModelError::invalid_request(message));
        }
        Ok(prompt)
    }

    fn render_response(
        &self,
        result: &GenerateResult,
        prompt: &Prompt,
        request_id: &str,
    ) -> Result<serde_json::Value> {
        crate::conversion::protocol::reject_google_continuity(result, &ApiProtocol::Responses)?;
        crate::conversion::protocol::reject_messages_native_output(result)?;
        let output = render_output_items(result)?;
        let response_id = encode_gateway_continuation_id(request_id)?;
        let (status, incomplete_reason) = terminal_fields(result.finish_reason.as_ref());
        let mut body = serde_json::json!({
            "id": response_id,
            "object": "response",
            "created_at": created_at_unix_seconds(),
            "model": prompt.model,
            "status": status,
            "output": output,
        });
        let native_finish = provider_namespace(&result.provider_metadata, PROVIDER_ID_OPENAI)
            .and_then(|fields| fields.get("incompleteFinish"));
        if let Some(reason) = incomplete_reason
            && !extensions::same_incomplete_finish(native_finish, result.finish_reason.as_ref())
        {
            body["incomplete_details"] = serde_json::json!({"reason": reason});
        }
        // Mirror the streaming `emit_terminal` behaviour: omit the `usage`
        // key entirely when the upstream reported no token counts. A
        // zero-filled object would let downstream callers conclude the
        // request used zero tokens.
        if let Some(usage) = &result.usage {
            body["usage"] = render_responses_usage(usage);
        }
        if let Some(details) = provider_namespace(&result.provider_metadata, PROVIDER_ID_OPENAI)
            .and_then(|fields| fields.get("incompleteDetails"))
            && (status == "incomplete" || details.is_null())
            && extensions::details_match_finish(details, result.finish_reason.as_ref())
        {
            extensions::validate_incomplete_details(details)?;
            body["incomplete_details"] = details.clone();
        }
        Ok(body)
    }

    fn stream_encoder(&self, request_id: &str, model: &str) -> Box<dyn StreamEncoder> {
        self.stream_encoder_with_storage(request_id, model, false)
    }
}

fn render_responses_request(
    prompt: &Prompt,
    replay: &ReasoningReplay,
) -> Result<serde_json::Value> {
    let selection =
        crate::conversion::admission::function_tool_selection(prompt, &ApiProtocol::Responses);
    let mut input = Vec::new();
    for m in &prompt.messages {
        input.extend(render_message_items(m, replay)?);
    }
    let mut req = serde_json::Map::new();
    req.insert("model".into(), prompt.model.clone().into());
    req.insert("input".into(), input.into());
    if let Some(system) = &prompt.system {
        req.insert("instructions".into(), system.clone().into());
    }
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
                .map(|tool| render_responses_tool(tool, prompt.params.extra_protocol.as_ref()))
                .collect::<Vec<_>>()
                .into(),
        );
    }
    if let Some(t) = prompt.params.temperature {
        req.insert("temperature".into(), t.into());
    }
    if let Some(p) = prompt.params.top_p {
        req.insert("top_p".into(), p.into());
    }
    if let Some(mt) = prompt.params.max_tokens {
        req.insert("max_output_tokens".into(), mt.into());
    }
    let mut reasoning =
        extra_value_for_protocol(&prompt.params, &ApiProtocol::Responses, "reasoning")
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
    if let Some(effort) = &prompt.params.reasoning_effort {
        reasoning.insert("effort".into(), effort.as_str().into());
    }
    if !reasoning.is_empty() {
        req.insert("reasoning".into(), serde_json::Value::Object(reasoning));
    }
    if let Some(store) = prompt.params.store {
        req.insert("store".into(), store.into());
    }
    if let Some(parallel) = prompt.params.parallel_tool_calls {
        req.insert("parallel_tool_calls".into(), parallel.into());
    }
    // Render the canonical response_format into Responses' `text.format`.
    // Merge with any extras-supplied `text` blob so caller-supplied
    // sibling keys (e.g. `verbosity`) survive.
    if let Some(rf) = &prompt.response_format {
        let mut text = extra_value_for_protocol(&prompt.params, &ApiProtocol::Responses, "text")
            .and_then(|t| t.as_object().cloned())
            .unwrap_or_default();
        text.insert(
            "format".into(),
            render_responses_response_format(rf, prompt.params.extra_protocol.as_ref()),
        );
        req.insert("text".into(), serde_json::Value::Object(text));
    }
    // Render the canonical tool_choice into Responses' native shape, before
    // the extras splat so it wins over any leftover `tool_choice`.
    if let Some(tc) = selection
        .as_ref()
        .map(|selection| &selection.choice)
        .or(prompt.tool_choice.as_ref())
    {
        req.insert("tool_choice".into(), render_responses_tool_choice(tc));
    }
    // Splat Responses-API extras (metadata, include, …) only for a native
    // round trip. Typed fields win.
    for (k, v) in extras_for_protocol(&prompt.params, &ApiProtocol::Responses) {
        req.entry(k.clone()).or_insert_with(|| v.clone());
    }
    req.insert("stream".into(), prompt.stream.into());
    if let Some(tools) = req.get("tools").and_then(serde_json::Value::as_array) {
        for tool in tools {
            validate_function_declaration(tool)?;
        }
    }
    Ok(serde_json::Value::Object(req))
}

impl ResponsesAdapter {
    /// Render an explicitly stateless source with the same server-tool
    /// restrictions as its streaming encoder.
    pub fn stateless_render_response(
        &self,
        result: &GenerateResult,
        prompt: &Prompt,
        request_id: &str,
    ) -> Result<serde_json::Value> {
        for content in &result.content {
            if let Some(item) = render_search_projection(content)?
                && item["execution"] == "server"
            {
                return Err(invalid_responses_tool(
                    "stateless target cannot emit server tool search",
                ));
            }
        }
        let mut body = self.render_response(result, prompt, request_id)?;
        body["store"] = false.into();
        body["previous_response_id"] = serde_json::Value::Null;
        Ok(body)
    }

    /// Encode output from an explicitly stateless source without claiming that
    /// response IDs can resume provider-side conversation state.
    pub fn stateless_stream_encoder(
        &self,
        request_id: &str,
        model: &str,
    ) -> Box<dyn StreamEncoder> {
        self.stream_encoder_with_storage(request_id, model, true)
    }

    fn stream_encoder_with_storage(
        &self,
        request_id: &str,
        model: &str,
        stateless: bool,
    ) -> Box<dyn StreamEncoder> {
        Box::new(ResponsesStreamEncoder {
            response_id: encode_gateway_continuation_id(request_id),
            model: model.to_string(),
            created_at: created_at_unix_seconds(),
            seq: 0,
            created: false,
            stateless,
            next_output_index: 0,
            reasoning_item: None,
            reasoning_source: None,
            reasoning_native: None,
            text_item: None,
            tool_items: HashMap::new(),
            tool_indexes: HashMap::new(),
            output_items: BTreeMap::new(),
            output_ids: HashSet::new(),
            annotation_index: 0,
            mcp_calls: HashMap::new(),
            pending_usage: None,
            usage_unavailable: false,
            video_items: video::VideoWireState::default(),
        })
    }

    /// Render a Responses request using `replay` to authorize encrypted reasoning.
    pub fn render_request_with(
        &self,
        prompt: &Prompt,
        replay: &ReasoningReplay,
    ) -> Result<serde_json::Value> {
        crate::conversion::admission::request_admission_with(
            prompt,
            &ApiProtocol::Responses,
            replay,
        )
        .require_admitted()?;
        render_responses_request(prompt, replay)
    }
}

impl OutboundAdapter for ResponsesAdapter {
    fn protocol(&self) -> ApiProtocol {
        ApiProtocol::Responses
    }

    fn render_request(&self, prompt: &Prompt) -> Result<serde_json::Value> {
        crate::conversion::protocol::require_request_admission(prompt, &ApiProtocol::Responses)?;
        render_responses_request(prompt, &ReasoningReplay::default())
    }

    fn parse_response(&self, body: serde_json::Value) -> Result<GenerateResult> {
        let usage = checked_usage(body.get("usage"))?;
        let project = || {
            let output = body
                .get("output")
                .and_then(|o| o.as_array())
                .ok_or_else(|| {
                    ModelError::invalid_request("responses response missing 'output'")
                })?;
            extensions::validate_output(output)?;
            video::validate_output_family(output)?;
            let mut content = Vec::new();
            // Running citation counter so synthesized source ids stay unique across
            // every annotated output_text part in the response.
            let mut source_index = 0usize;
            for item in output {
                match item.get("type").and_then(|t| t.as_str()) {
                    Some(_) if video::is_item(item) => {
                        content.push(Content::ResponsesVideo {
                            video: Box::new(video::output(item, false)?),
                        });
                    }
                    Some(kind) if extensions::is_item(kind) => {
                        extensions::validate(item, true)?;
                        content.push(Content::ResponsesItem { item: item.clone() });
                    }
                    // `shell_call` / `shell_call_output`. A hosted call names its
                    // container `environment` and a local call carries `null`;
                    // without the field, a call answered by an output in the same
                    // response ran at the provider. `local_shell_call_output` is
                    // input-only.
                    Some(kind @ ("shell_call" | "shell_call_output")) => {
                        let hosted = shell::hosted_in(item, output);
                        content.push(shell::parse(item, hosted).ok_or_else(|| {
                            invalid_responses_tool(if kind == "shell_call" {
                                "invalid shell call item"
                            } else {
                                "invalid shell call output item"
                            })
                        })?);
                    }
                    Some("message") => {
                        if let Some(parts) = item.get("content").and_then(|c| c.as_array()) {
                            for part in parts {
                                if let Some(text) = part.get("text").and_then(|t| t.as_str()) {
                                    content.push(Content::Text {
                                        text: text.to_string(),
                                        provider_metadata: message_metadata(item),
                                    });
                                }
                                // An `output_text` part may carry web-search / file
                                // citations on `annotations[]`; lift them into
                                // `Content::Source` parts right after the text.
                                content.extend(parse_responses_annotations(
                                    part.get("annotations"),
                                    &mut source_index,
                                ));
                            }
                        }
                    }
                    Some("reasoning") => {
                        let retained = NativeReasoning::Responses(item.clone());
                        native_reasoning_item(&retained)?;
                        let text = retained.visible_text();
                        let native = if item.get("id").is_some()
                            || item.get("encrypted_content").is_some()
                            || item.get("content").is_some()
                        {
                            Some(retained)
                        } else {
                            None
                        };
                        if !text.is_empty() || native.is_some() {
                            content.push(Content::Reasoning {
                                text,
                                provider_metadata: ProviderMetadata::new(),
                                native,
                            });
                        }
                    }
                    Some("function_call" | "custom_tool_call") => {
                        content.push(Content::ToolCall {
                            id: item
                                .get("call_id")
                                .and_then(|i| i.as_str())
                                .unwrap_or_default()
                                .to_string(),
                            name: item
                                .get("name")
                                .and_then(|n| n.as_str())
                                .unwrap_or_default()
                                .to_string(),
                            arguments: if item["type"] == "custom_tool_call" {
                                call_arguments(item.get("input"))?
                            } else {
                                function_arguments(item, &body)?
                            }
                            .to_string(),
                            // A `function_call` output item is a client tool call.
                            provider_executed: false,
                            dynamic: false,
                            provider_metadata: tool_metadata_with_lifecycle(item)?,
                        });
                    }
                    Some("tool_search_call" | "tool_search_output") => {
                        if item["type"] == "tool_search_output" && item["execution"] != "server" {
                            return Err(invalid_responses_tool(
                                "client discovery output is not provider output",
                            ));
                        }
                        content.push(search_content(item)?);
                    }
                    // Native tool items (`computer_call`, `apply_patch_call`,
                    // `program` / `program_output` and the hosted `web_search_call`,
                    // `file_search_call`, `image_generation_call` and
                    // `code_interpreter_call`) keep every native field, so the
                    // same wire re-renders them exactly. Client calls are keyed by
                    // `call_id` and await the client; hosted calls report work the
                    // provider already did.
                    Some(kind) if native_items::is_item(kind) => {
                        content.push(
                            native_items::parse(item).ok_or_else(|| {
                                invalid_responses_tool("invalid native tool item")
                            })?,
                        );
                    }
                    // OpenAI Responses `mcp_approval_request {id, server_label, name,
                    // arguments, approval_request_id?}` — a provider-executed MCP tool
                    // call paused for human approval. It becomes a
                    // `Content::ToolApprovalRequest`. The MCP server identity
                    // (`server_label` / `name` / `arguments`) has no slot on the flat
                    // content shape, so it rides in `provider_metadata["openai"]` to
                    // reproduce the exact item on render.
                    //
                    // The wire carries TWO ids that can differ: the item `id` and the
                    // optional `approval_request_id` (the correlation key the later
                    // `mcp_approval_response.approval_request_id` and any `mcp_call`
                    // reference). `approval_id` takes the correlation key —
                    // `approval_request_id`, falling back to `id` — matching the AI SDK
                    // reference (`approval_request_id ?? id`). When the item ALSO had a
                    // distinct `id`, that raw item id would otherwise be lost on a
                    // same-protocol round-trip (render keys the item by `approval_id`),
                    // so it is preserved under `provider_metadata["openai"]["itemId"]`
                    // — the same key the AI SDK uses for the OpenAI item id — and
                    // restored on render. `tool_call_id` is synthesized from
                    // `approval_id` (the wire carries no separate tool-call id),
                    // mirroring the AI SDK reference which generates a fresh id here.
                    // <https://platform.openai.com/docs/api-reference/responses/object>
                    // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/openai-responses-language-model.ts>
                    Some("mcp_approval_request") => {
                        let item_id = item.get("id").and_then(|i| i.as_str());
                        let approval_id = item
                            .get("approval_request_id")
                            .and_then(|i| i.as_str())
                            .or(item_id)
                            .unwrap_or_default()
                            .to_string();
                        let mut meta = ProviderMetadata::new();
                        for key in ["server_label", "name", "arguments"] {
                            if let Some(v) = item.get(key) {
                                // Store under the camelCase form the AI SDK uses for
                                // the OpenAI namespace (`serverLabel`).
                                let meta_key = if key == "server_label" {
                                    "serverLabel"
                                } else {
                                    key
                                };
                                set_provider_metadata(
                                    &mut meta,
                                    PROVIDER_ID_OPENAI,
                                    meta_key,
                                    v.clone(),
                                );
                            }
                        }
                        // Preserve the raw item `id` only when it differs from the
                        // chosen `approval_id`, so it round-trips without bloating the
                        // common case (where the two coincide and `id` is recoverable).
                        if let Some(id) = item_id
                            && id != approval_id
                        {
                            set_provider_metadata(
                                &mut meta,
                                PROVIDER_ID_OPENAI,
                                "itemId",
                                serde_json::Value::String(id.to_string()),
                            );
                        }
                        content.push(Content::ToolApprovalRequest {
                            tool_call_id: synthesize_approval_tool_call_id(&approval_id),
                            approval_id,
                            provider_metadata: meta,
                        });
                    }
                    // `mcp_call` — a provider-executed remote MCP tool call whose
                    // *result* is carried **inline** on the same item
                    // (`{ server_label, name, arguments, output?, error? }`). It is
                    // lowered (mirroring the AI SDK reference) to a `dynamic`,
                    // provider-executed `ToolCall` PLUS a paired `ToolResult` whose
                    // body is the MCP-specific `{ type: 'call', serverLabel, name,
                    // arguments, output?, error? }` structure. `render_output_items`
                    // recombines the two back into a single `mcp_call` item, so the
                    // inline result round-trips same-protocol exactly.
                    // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/openai-responses-language-model.ts>
                    Some("mcp_call") => content.extend(parse_mcp_call(item)),
                    // `mcp_list_tools` — the catalogue of tools a remote MCP server
                    // advertised. The AI SDK reference skips it (it is neither a call
                    // nor a result the model acts on), and so does bitrouter; there is
                    // no canonical content part for a tool catalogue.
                    // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/openai-responses-language-model.ts>
                    Some("mcp_list_tools") => {}
                    // `local_shell_call` — a *client*-executed shell tool call (the AI
                    // SDK leaves `providerExecuted` unset and keys it by `call_id`),
                    // carrying an `action` payload. It maps to an ordinary client
                    // `ToolCall` named `local_shell` whose input is `{action}` (the
                    // wire action preserved verbatim); `render_output_items`
                    // reconstructs the `local_shell_call` item from the same name, so
                    // the call round-trips same-protocol. The item `id` (distinct from
                    // `call_id`) rides in `provider_metadata["openai"]["itemId"]`.
                    //
                    // The paired `local_shell_call_output` arrives on a follow-up
                    // request; its item kind rides in the result's
                    // `provider_metadata["openai"]["type"]`, so it re-renders as
                    // `local_shell_call_output` rather than `function_call_output`.
                    // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/tool/local-shell.ts>
                    Some("local_shell_call") => {
                        let call_id = item
                            .get("call_id")
                            .and_then(|i| i.as_str())
                            .unwrap_or_default()
                            .to_string();
                        let action = item.get("action").cloned().unwrap_or(serde_json::json!({}));
                        let mut meta = ProviderMetadata::new();
                        if let Some(id) = item.get("id").and_then(|i| i.as_str()) {
                            set_provider_metadata(
                                &mut meta,
                                PROVIDER_ID_OPENAI,
                                RESPONSES_ITEM_ID,
                                serde_json::Value::String(id.to_string()),
                            );
                        }
                        content.push(Content::ToolCall {
                            id: call_id,
                            name: RESPONSES_LOCAL_SHELL_TOOL.to_string(),
                            arguments: serde_json::json!({ "action": action }).to_string(),
                            // A `local_shell_call` is a client tool call (the client
                            // runs the shell), not a provider-executed or MCP call.
                            provider_executed: false,
                            dynamic: false,
                            provider_metadata: meta,
                        });
                    }
                    // Any other unknown item type is skipped for forward
                    // compatibility on the output side, rather
                    // than failing the whole response.
                    _ => {}
                }
            }
            let finish_reason = terminal_finish(&body);
            // Responses: top-level `id` (`resp_...`).
            // <https://platform.openai.com/docs/api-reference/responses/object>
            let response_id = body
                .get("id")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let mut provider_metadata = ProviderMetadata::new();
            if body["status"] == "incomplete" {
                set_provider_metadata(
                    &mut provider_metadata,
                    PROVIDER_ID_OPENAI,
                    "incompleteFinish",
                    serde_json::json!(if finish_reason == Some(FinishReason::ContentFilter) {
                        "content_filter"
                    } else {
                        "length"
                    }),
                );
            }
            let details = extensions::incomplete_details(&body)?;
            if let Some(details) = details {
                set_provider_metadata(
                    &mut provider_metadata,
                    PROVIDER_ID_OPENAI,
                    "incompleteDetails",
                    details,
                );
            }
            Ok(GenerateResult {
                content,
                usage: None,
                finish_reason,
                response_id,
                stop_details: None,
                provider_metadata,
            })
        };
        match project() {
            Ok(mut result) => {
                result.usage = usage;
                Ok(result)
            }
            Err(error) => Err(crate::conversion::response::with_observed_usage(
                error,
                usage.map(Box::new),
            )),
        }
    }

    fn stream_decoder(&self) -> Box<dyn StreamDecoder> {
        Box::new(ResponsesStreamDecoder::default())
    }

    fn supports_response_format(&self) -> bool {
        true
    }
}

/// Parse one Responses `tools` entry into a canonical [`Tool`]. A
/// `type:"function"` entry (or a typeless one that still has a `name`) is a
/// [`Tool::Function`]; anything else is a provider-defined server tool keyed by
/// its `type`, namespaced `openai.<type>`, with its config keys preserved
/// verbatim as `args`. An entry that is neither (no `type`, no `name`) is
/// dropped — there is nothing to forward.
fn parse_responses_tool(t: ResponsesTool) -> Option<Tool> {
    let is_function = t.kind.as_deref() == Some("function");
    if is_function || (t.kind.is_none() && t.name.is_some()) {
        return Some(Tool::Function {
            name: t.name.unwrap_or_default(),
            description: t.description,
            parameters: if t.parameters.is_null() {
                serde_json::json!({})
            } else {
                t.parameters
            },
            strict: t.strict,
            provider_metadata: ProviderMetadata::new(),
        });
    }
    // Provider-defined server tool. `type` is the tool kind (and the tool name);
    // config keys live in `extra`. A few server tools (`file_search`) accept a
    // distinct `name`; default to the kind when absent.
    let kind = t.kind?;
    let mut args = sorted_object(t.extra);
    if let Some(description) = t.description {
        args.insert("description".into(), description.into());
    }
    if !t.parameters.is_null() {
        args.insert("parameters".into(), t.parameters);
    }
    if let Some(strict) = t.strict {
        args.insert("strict".into(), strict.into());
    }
    Some(Tool::ProviderDefined {
        id: format!("{PROVIDER_ID_OPENAI}.{kind}"),
        name: t.name.unwrap_or_else(|| kind.clone()),
        args: serde_json::Value::Object(args),
        provider_metadata: ProviderMetadata::new(),
    })
}

/// Render one canonical [`Tool`] into a Responses `tools` entry.
///
/// A [`Tool::Function`] becomes the flat `{type:"function", name, description?,
/// parameters, strict?}` shape; `strict` is emitted when set (previously always
/// dropped). A [`Tool::ProviderDefined`] is rendered to its source-native shape
/// via [`provider_defined_native`]: for an `openai.*` id this is the exact
/// Responses server-tool object (`{type:<tool>, …args}`), a lossless
/// same-protocol round-trip; a foreign-provider id is preserved verbatim
/// (faithful passthrough) so the upstream decides.
/// <https://platform.openai.com/docs/api-reference/responses/create#responses-create-tools>
fn render_responses_tool(tool: &Tool, source: Option<&ApiProtocol>) -> serde_json::Value {
    match tool {
        Tool::Function {
            name,
            description,
            parameters,
            strict,
            provider_metadata,
        } => {
            let mut obj = serde_json::Map::new();
            obj.insert("type".into(), "function".into());
            obj.insert("name".into(), name.clone().into());
            obj.insert(
                "description".into(),
                description
                    .clone()
                    .map_or(serde_json::Value::Null, serde_json::Value::String),
            );
            obj.insert("parameters".into(), parameters.clone());
            // Messages and Chat use non-strict tools by default. Responses
            // can attempt strict mode when the flag is absent.
            let strict = match source {
                Some(ApiProtocol::Messages) => strict
                    .or_else(|| super::messages::native_function_tool_strict(provider_metadata))
                    .or(Some(false)),
                Some(ApiProtocol::ChatCompletions) => strict.or(Some(false)),
                _ => *strict,
            };
            if let Some(strict) = strict {
                obj.insert("strict".into(), strict.into());
            }
            serde_json::Value::Object(obj)
        }
        Tool::ProviderDefined { id, name, args, .. } => provider_defined_native(id, name, args),
    }
}

/// Render a canonical [`ResponseFormat`] into Responses' native
/// `{ type: "json_schema", name, description?, strict?, schema }` body that sits
/// under `text.format`. OpenAI requires `name`; default it. `description` is
/// emitted only when the canonical slot carries it.
/// <https://platform.openai.com/docs/api-reference/responses/create>
fn render_responses_response_format(
    rf: &ResponseFormat,
    source: Option<&ApiProtocol>,
) -> serde_json::Value {
    let ResponseFormat::JsonSchema {
        name,
        description,
        strict,
        schema,
    } = rf;
    let mut obj = serde_json::Map::new();
    obj.insert("type".into(), "json_schema".into());
    obj.insert(
        "name".into(),
        name.clone()
            .unwrap_or_else(|| "response".to_string())
            .into(),
    );
    if let Some(description) = description {
        obj.insert("description".into(), description.clone().into());
    }
    // A Messages JSON output schema already implies strict enforcement.
    if let Some(strict) =
        strict.or_else(|| (source == Some(&ApiProtocol::Messages)).then_some(true))
    {
        obj.insert("strict".into(), strict.into());
    }
    obj.insert("schema".into(), schema.clone());
    serde_json::Value::Object(obj)
}

/// Promote a Responses `tool_choice` into the canonical [`ToolChoice`], removing
/// it from `extra` when it maps to a known shape. Hosted-tool / `allowed_tools`
/// selectors are left untouched so they pass through opaquely.
/// <https://platform.openai.com/docs/api-reference/responses/create#responses-create-tool_choice>
fn parse_responses_tool_choice(
    extra: &mut std::collections::HashMap<String, serde_json::Value>,
) -> Option<ToolChoice> {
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
            // Responses carries the forced function name flat on the object,
            // not nested under `function` as Chat Completions does.
            o.get("name")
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

/// Render the canonical [`ToolChoice`] into Responses' native shape: the bare
/// strings `auto` / `required` / `none`, or `{ type: "function", name }` to
/// force one tool (flat `name`, unlike Chat Completions' nested form).
fn render_responses_tool_choice(tc: &ToolChoice) -> serde_json::Value {
    match tc {
        ToolChoice::Auto => serde_json::json!("auto"),
        ToolChoice::Required => serde_json::json!("required"),
        ToolChoice::None => serde_json::json!("none"),
        ToolChoice::Tool { name } => serde_json::json!({ "type": "function", "name": name }),
    }
}

/// Render one canonical message into zero or more Responses `input` items.
fn render_message_items(m: &Message, replay: &ReasoningReplay) -> Result<Vec<serde_json::Value>> {
    let mut items = Vec::new();
    let mut text_parts = Vec::new();
    for c in &m.content {
        let projected;
        let c = if let Content::Document {
            document,
            provider_metadata,
        } = c
        {
            projected = document.file_projection(provider_metadata).ok_or_else(|| {
                crate::conversion::error::ModelError::InvalidRequest {
                    message: "native document cannot project to Responses".into(),
                }
            })?;
            &projected
        } else {
            c
        };
        if m.role == Role::Assistant
            && let Some(item) = phased_message(c)
        {
            if !text_parts.is_empty() {
                items.push(serde_json::json!({"type":"message", "role":role_str(m.role), "content":std::mem::take(&mut text_parts)}));
            }
            items.push(item);
            continue;
        }
        let item_start = items.len();
        // Native shell and other native tool items replay as themselves, hosted
        // calls included, so a replayed output is never orphaned from its call.
        if let Some(item) = shell::render_input(c)?.or(native_items::render_input(c)?) {
            if !text_parts.is_empty() {
                items.push(serde_json::json!({"type":"message","role":role_str(m.role),
                    "content":std::mem::take(&mut text_parts)}));
            }
            items.push(item);
            continue;
        }
        if let Some(item) = render_search_projection(c)? {
            if !text_parts.is_empty() {
                items.push(serde_json::json!({"type":"message","role":role_str(m.role),
                    "content":std::mem::take(&mut text_parts)}));
            }
            items.push(item);
            continue;
        }
        match c {
            Content::Document { .. } => {
                return Err(crate::conversion::error::ModelError::InvalidRequest {
                    message: "native document cannot project to Responses".into(),
                });
            }
            Content::ResponsesItem { item } => {
                extensions::validate(item, false)?;
                if !text_parts.is_empty() {
                    items.push(serde_json::json!({"type":"message","role":role_str(m.role),
                        "content":std::mem::take(&mut text_parts)}));
                }
                items.push(item.clone());
            }
            Content::Text {
                text,
                provider_metadata,
            } => {
                let kind = if m.role == Role::Assistant {
                    "output_text"
                } else {
                    "input_text"
                };
                let mut part = serde_json::json!({ "type": kind, "text": text });
                restore_part_cache(&mut part, provider_metadata)?;
                text_parts.push(part);
            }
            Content::Reasoning {
                native: Some(NativeReasoning::Responses(item)),
                ..
            } if m.role == Role::Assistant && has_inline_reasoning(item) => {
                items.push(serde_json::json!({
                    "type": "reasoning",
                    "summary": item["summary"].as_array().map(Vec::as_slice).unwrap_or_default(),
                    "content": item["content"],
                }));
            }
            // Encrypted reasoning is replayed only when the caller proved that
            // this target's credential produced its encrypted content. Only the
            // members that carry it are sent: a client item ID could name
            // reasoning stored in the provider account.
            Content::Reasoning {
                native: Some(native @ NativeReasoning::Responses(item)),
                ..
            } if m.role == Role::Assistant && replay.covers(native) => {
                items.push(serde_json::json!({
                    "type": "reasoning",
                    "summary": item.get("summary").cloned().unwrap_or_else(|| serde_json::json!([])),
                    "encrypted_content": item.get("encrypted_content").cloned(),
                }));
            }
            Content::ResponsesVideo { video } => {
                let value =
                    serde_json::to_value(video.replay().map_err(ModelError::invalid_request)?)
                        .map_err(|_| {
                            ModelError::invalid_request("cannot serialize native video input")
                        })?;
                if video.is_reference() {
                    text_parts.push(value);
                } else {
                    items.push(value);
                }
            }
            Content::Reasoning { .. } | Content::ToolAddition { .. } => {}
            Content::ToolCall {
                id,
                name,
                arguments,
                provider_executed,
                provider_metadata,
                ..
            } => {
                // A provider-executed server-tool call is NOT re-sent as a client
                // `function_call` input item — the provider already ran it, and
                // the Responses input wire has no slot to replay a server-tool
                // call (the AI SDK reference drops it / emits an item_reference).
                // This also covers a `dynamic` provider-executed MCP call.
                // Only client tool calls round-trip as input items.
                // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/convert-to-openai-responses-input.ts>
                if !provider_executed {
                    // A client `local_shell` call reproduces its `local_shell_call`
                    // input item (with the `action` payload), matching the AI SDK;
                    // every other client call is a `function_call`.
                    if name == RESPONSES_LOCAL_SHELL_TOOL
                        && let Some(item) = render_local_shell_call_item(c)
                    {
                        items.push(item);
                    } else {
                        items.push(validated_client_call_item(
                            id,
                            name,
                            arguments,
                            provider_metadata,
                        )?);
                    }
                }
            }
            // image/* -> `input_image`, other media -> `input_file`; the payload
            // is a URL or `data:` URI via the shared helper.
            // <https://platform.openai.com/docs/api-reference/responses/create>
            Content::File {
                media_type,
                data,
                filename,
                provider_metadata,
            } => {
                let mut part = if crate::protocol::responses::audio::is_input_audio(c) {
                    input_audio_part(c).ok_or_else(|| {
                        ModelError::invalid_request("invalid native audio content")
                    })?
                } else if media_type.starts_with("image/") {
                    let mut image = match (data, data_to_url(data, media_type)) {
                        (DataContent::ProviderFile { id }, _) => {
                            serde_json::json!({ "type": "input_image", "file_id": id })
                        }
                        (_, url) => serde_json::json!({ "type": "input_image", "image_url": url }),
                    };
                    // Restore the OpenAI `detail` hint from the `openai`
                    // namespace when it round-tripped through `provider_metadata`
                    // (set by this protocol's parse path, or by Chat Completions'
                    // image_url parse — same namespace).
                    // <https://platform.openai.com/docs/api-reference/responses/create>
                    if let Some(detail) = provider_namespace(provider_metadata, PROVIDER_ID_OPENAI)
                        .and_then(|o| o.get("detail"))
                        && let Some(obj) = image.as_object_mut()
                    {
                        obj.insert("detail".into(), detail.clone());
                    }
                    image
                } else {
                    // A URL rides `file_url`; inline bytes ride `file_data`.
                    // <https://developers.openai.com/api/docs/guides/file-inputs>
                    let mut file = match data {
                        DataContent::Url { url } => {
                            serde_json::json!({ "type": "input_file", "file_url": url })
                        }
                        DataContent::Base64 { data: bytes } => serde_json::json!({
                            "type": "input_file",
                            "file_data": format!("data:{media_type};base64,{bytes}")
                        }),
                        DataContent::ProviderFile { id } => {
                            serde_json::json!({ "type": "input_file", "file_id": id })
                        }
                    };
                    if let Some(name) = filename {
                        file["filename"] = serde_json::Value::String(name.clone());
                    }
                    if let Some(detail) = provider_namespace(provider_metadata, PROVIDER_ID_OPENAI)
                        .and_then(|fields| fields.get("detail"))
                    {
                        file["detail"] = detail.clone();
                    }
                    file
                };
                restore_part_cache(&mut part, provider_metadata)?;
                text_parts.push(part);
            }
            // Responses `function_call_output {call_id, output}`. `output` is a
            // string or content-part array, with no error flag and no tool name,
            // so an error output degrades to its value and `tool_name` is dropped.
            // `Json` / `ErrorJson` stringify; `Content` becomes a part array.
            //
            // An `ExecutionDenied` output paired with an approval (its approval id
            // rides in `provider_metadata["openai"]["approvalId"]`) is **skipped**
            // here: the sibling `ToolApprovalResponse` already re-emits the
            // `mcp_approval_response` that conveys the denial, so emitting a
            // `function_call_output` too would duplicate it. An *unpaired* denial
            // (no approval id) falls through and degrades to the denial string.
            // <https://platform.openai.com/docs/api-reference/responses/create>
            // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/convert-to-openai-responses-input.ts>
            Content::ToolResult {
                call_id,
                output,
                dynamic,
                provider_metadata,
                ..
            } => {
                // A `dynamic` MCP result is the inline result of a
                // provider-executed `mcp_call`; the provider already ran it, so it
                // is NOT re-sent as a client `function_call_output` (the AI SDK
                // reference likewise does not replay provider-executed results on
                // the input wire). It rides the response path instead, where the
                // `mcp_call` item recombines its call and inline result.
                // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/convert-to-openai-responses-input.ts>
                let denial_paired_with_approval =
                    matches!(output, ToolResultOutput::ExecutionDenied { .. })
                        && provider_namespace(provider_metadata, PROVIDER_ID_OPENAI)
                            .is_some_and(|o| o.contains_key("approvalId"));
                if !*dynamic && !denial_paired_with_approval {
                    let output_value = render_responses_tool_output(output);
                    let mut item = serde_json::json!({
                        "type": if provider_namespace(provider_metadata, PROVIDER_ID_OPENAI)
                            .and_then(|fields| fields.get("type")).and_then(serde_json::Value::as_str)
                            == Some("custom_tool_call_output") { "custom_tool_call_output" } else { "function_call_output" },
                        "call_id": call_id,
                        "output": output_value,
                    });
                    if let Some(caller) = provider_namespace(provider_metadata, PROVIDER_ID_OPENAI)
                        .and_then(|fields| fields.get(CALLER))
                    {
                        item[CALLER] = caller.clone();
                    }
                    if item["type"] == "custom_tool_call_output" {
                        if let Some(fields) =
                            provider_namespace(provider_metadata, PROVIDER_ID_OPENAI)
                        {
                            for (key, wire) in [("itemId", "id"), ("status", "status")] {
                                if let Some(value) = fields.get(key) {
                                    item[wire] = value.clone();
                                }
                            }
                        }
                        tool_metadata_with_lifecycle(&item)?;
                    }
                    items.push(item);
                }
            }
            // Responses `mcp_approval_response {approval_request_id, approve}` —
            // the grant/deny for a provider-executed MCP tool call, re-emitted on
            // the input wire. The optional canonical `reason` has no slot on this
            // item and is dropped (the wire carries none).
            // <https://platform.openai.com/docs/api-reference/responses/object>
            // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/convert-to-openai-responses-input.ts>
            Content::ToolApprovalResponse {
                approval_id,
                approved,
                ..
            } => {
                items.push(serde_json::json!({
                    "type": "mcp_approval_response",
                    "approval_request_id": approval_id,
                    "approve": approved,
                }));
            }
            // A `mcp_approval_request` is an *output* item (an assistant reply), so
            // it never appears in a request `input` array — the request render
            // skips it. It round-trips via the response path
            // (`render_output_items`).
            Content::ToolApprovalRequest { .. } => {}
            // Citation sources are response-side metadata only; they are never
            // re-sent as a request input item, so the request path skips them.
            Content::Source { .. } => {}
        }
        // Flush contiguous message parts before an emitted standalone item;
        // later text/media belongs after that item, never at the input head.
        if items.len() > item_start && !text_parts.is_empty() {
            items.insert(
                item_start,
                serde_json::json!({
                    "type": "message",
                    "role": role_str(m.role),
                    "content": std::mem::take(&mut text_parts),
                }),
            );
        }
    }
    if !text_parts.is_empty() {
        items.push(serde_json::json!({
            "type": "message",
            "role": role_str(m.role),
            "content": text_parts,
        }));
    }
    Ok(items)
}

fn restore_part_cache(part: &mut serde_json::Value, metadata: &ProviderMetadata) -> Result<()> {
    if let Some(value) = provider_namespace(metadata, PROVIDER_ID_OPENAI)
        .and_then(|fields| fields.get("promptCacheBreakpoint"))
    {
        if !value.is_null() {
            use crate::protocol::responses::audio::ResponsesPromptCacheBreakpoint;
            serde_json::from_value::<ResponsesPromptCacheBreakpoint>(value.clone())
                .map_err(|_| ModelError::invalid_request("invalid prompt cache breakpoint"))?;
        }
        part["prompt_cache_breakpoint"] = value.clone();
    }
    Ok(())
}

/// Render a [`ToolResultOutput`] into a Responses `function_call_output.output`
/// value. The wire's `output` is `string | content-part-array`, never a bare
/// JSON-value slot: `Text` / `ErrorText` pass through as a string, `Json` /
/// `ErrorJson` are **stringified** (the reference does `JSON.stringify`), and a
/// multimodal `Content` becomes a part array of `input_text` / `input_image` /
/// `input_file` — the same wire shapes a user message uses, so media survives
/// rather than being flattened to text. The error flag and tool name have no
/// slot here and are dropped.
/// <https://platform.openai.com/docs/api-reference/responses/create>
/// <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/convert-to-openai-responses-input.ts>
fn render_responses_tool_output(output: &ToolResultOutput) -> serde_json::Value {
    match output {
        // `output` is a string slot, not a JSON-value slot: stringify the value
        // (matching the reference's `JSON.stringify(output.value)`) rather than
        // emitting a bare object the wire would reject.
        ToolResultOutput::Json { value } | ToolResultOutput::ErrorJson { value } => {
            serde_json::Value::String(value.to_string())
        }
        ToolResultOutput::Content { value } => serde_json::Value::Array(
            value
                .iter()
                .map(render_responses_tool_output_part)
                .collect(),
        ),
        other => serde_json::Value::String(render_tool_result_output(other)),
    }
}

/// Render one [`ToolResultContentPart`] into a Responses tool-output content
/// part. `text` → `input_text`; `image/*` media or an image file reference →
/// `input_image`; any other media or file reference → `input_file`. Media bytes
/// ride as a `data:` URL or a plain URL; a provider file reference rides as
/// `file_id`.
/// <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/convert-to-openai-responses-input.ts>
fn render_responses_tool_output_part(part: &ToolResultContentPart) -> serde_json::Value {
    match part {
        // Shared request admission refuses this non-equivalent loading operation.
        ToolResultContentPart::ToolReference { .. } => serde_json::Value::Null,
        ToolResultContentPart::Text { text } => {
            serde_json::json!({ "type": "input_text", "text": text })
        }
        ToolResultContentPart::Media {
            media_type,
            data,
            provider_metadata,
            ..
        } => {
            let kind = if media_type.starts_with("image/") {
                "input_image"
            } else {
                "input_file"
            };
            // An image rides `image_url`; a file rides `file_url` for a URL and
            // `file_data` for inline bytes. A provider reference rides `file_id`.
            let mut part = match (data, kind) {
                (DataContent::ProviderFile { id }, _) => {
                    serde_json::json!({ "type": kind, "file_id": id })
                }
                (DataContent::Url { url }, "input_file") => {
                    serde_json::json!({ "type": kind, "file_url": url })
                }
                (_, "input_file") => {
                    serde_json::json!({ "type": kind, "file_data": data_to_url(data, media_type) })
                }
                _ => {
                    serde_json::json!({ "type": kind, "image_url": data_to_url(data, media_type) })
                }
            };
            if let Some(detail) = provider_namespace(provider_metadata, PROVIDER_ID_OPENAI)
                .and_then(|fields| fields.get("detail"))
            {
                part["detail"] = detail.clone();
            }
            part
        }
        ToolResultContentPart::FileId { media_type, id } => {
            let kind = match media_type {
                Some(mt) if mt.starts_with("image/") => "input_image",
                _ => "input_file",
            };
            serde_json::json!({ "type": kind, "file_id": id })
        }
    }
}

/// Parse a Responses `function_call_output.output` value into a canonical
/// [`ToolResultOutput`]. A string or bare JSON value uses the untyped mapping
/// (string → `Text`, else `Json`); a content-part array becomes the multimodal
/// `Content` variant, inverting [`render_responses_tool_output`].
/// <https://platform.openai.com/docs/api-reference/responses/create>
fn parse_responses_tool_output(value: &serde_json::Value) -> ToolResultOutput {
    match value {
        serde_json::Value::Array(parts) => ToolResultOutput::Content {
            value: parts
                .iter()
                .filter_map(parse_responses_tool_output_part)
                .collect(),
        },
        other => parse_untyped_tool_result(other),
    }
}

/// Parse one Responses tool-output content part into a [`ToolResultContentPart`].
/// `input_text` → text; `input_image` / `input_file` carry either a `file_id`
/// (→ [`ToolResultContentPart::FileId`]) or an inline/URL payload
/// (→ [`ToolResultContentPart::Media`]).
/// <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/convert-to-openai-responses-input.ts>
fn parse_responses_tool_output_part(part: &serde_json::Value) -> Option<ToolResultContentPart> {
    // Tool output has no classified cache-boundary projection. Reject instead
    // of carrying a boundary that this renderer cannot reproduce.
    if part.get("prompt_cache_breakpoint").is_some() {
        return None;
    }
    match part.get("type").and_then(|t| t.as_str())? {
        "input_text" | "text" => Some(ToolResultContentPart::Text {
            text: part.get("text").and_then(|t| t.as_str())?.to_string(),
        }),
        "input_image" => {
            let content = parse_responses_part(part)?;
            // File-id detail is ignored upstream. Keep historical references
            // byte-stable rather than migrating them to a different IR variant.
            if let Some(id) = part.get("file_id").and_then(|f| f.as_str())
                && !id.starts_with("file_br_")
            {
                return Some(ToolResultContentPart::FileId {
                    media_type: Some("image/*".to_string()),
                    id: id.to_string(),
                });
            }
            let Content::File {
                media_type,
                data,
                filename,
                provider_metadata,
            } = content
            else {
                return None;
            };
            Some(ToolResultContentPart::Media {
                media_type,
                data,
                filename,
                provider_metadata,
            })
        }
        "input_file" => {
            if let Some(id) = part.get("file_id").and_then(|f| f.as_str())
                && !id.starts_with("file_br_")
            {
                return Some(ToolResultContentPart::FileId {
                    media_type: None,
                    id: id.to_string(),
                });
            }
            let Content::File {
                media_type,
                data,
                provider_metadata,
                filename,
            } = parse_responses_part(part)?
            else {
                return None;
            };
            Some(ToolResultContentPart::Media {
                media_type,
                data,
                filename,
                provider_metadata,
            })
        }
        _ => None,
    }
}

fn native_reasoning_item(native: &NativeReasoning) -> Result<&serde_json::Value> {
    let NativeReasoning::Responses(item) = native else {
        return Err(ModelError::invalid_request(
            "foreign native reasoning is not Responses content",
        ));
    };
    check_native_reasoning_item(item)?;
    Ok(item)
}

fn check_native_reasoning_item(item: &serde_json::Value) -> Result<()> {
    if item.get("type").and_then(serde_json::Value::as_str) != Some("reasoning") {
        return Err(ModelError::InvalidResponse {
            message: "native reasoning payload is not a Responses reasoning item".into(),
            usage: None,
        });
    }
    for field in ["id", "encrypted_content"] {
        if item
            .get(field)
            .is_some_and(|value| !value.is_null() && !value.is_string())
        {
            return Err(ModelError::InvalidResponse {
                message: "native reasoning contains a malformed identity or encrypted field".into(),
                usage: None,
            });
        }
    }
    for (field, kind) in [("summary", "summary_text"), ("content", "reasoning_text")] {
        if let Some(value) = item.get(field).filter(|value| !value.is_null()) {
            let Some(parts) = value.as_array() else {
                return Err(ModelError::InvalidResponse {
                    message: "native reasoning text parts must be arrays".into(),
                    usage: None,
                });
            };
            if parts.iter().any(|part| {
                part.get("type").and_then(serde_json::Value::as_str) != Some(kind)
                    || part
                        .get("text")
                        .and_then(serde_json::Value::as_str)
                        .is_none()
            }) {
                return Err(ModelError::InvalidResponse {
                    message: "native reasoning text part is malformed".into(),
                    usage: None,
                });
            }
        }
    }
    Ok(())
}

fn flush_output_text(
    items: &mut Vec<serde_json::Value>,
    text: &mut String,
    annotations: &mut Vec<serde_json::Value>,
) {
    if text.is_empty() {
        return;
    }
    let mut part = serde_json::json!({"type":"output_text", "text":std::mem::take(text)});
    if !annotations.is_empty() {
        part["annotations"] = std::mem::take(annotations).into();
    }
    items.push(serde_json::json!({"type":"message", "role":"assistant", "content":[part]}));
}

/// Render a canonical result into Responses `output` items.
/// Re-render canonical content recorded from a native shell or other native
/// tool item; `None` for any other content.
fn render_native_item(content: &Content) -> Result<Option<serde_json::Value>> {
    Ok(shell::render(content)?.or(native_items::render(content)?))
}

fn render_output_items(result: &GenerateResult) -> Result<Vec<serde_json::Value>> {
    video::validate_content_family(&result.content)?;
    let mut items = Vec::new();
    let mut text = String::new();
    let mut annotations = Vec::new();
    for c in &result.content {
        if let Some(item) = render_native_item(c)? {
            flush_output_text(&mut items, &mut text, &mut annotations);
            items.push(item);
            continue;
        }
        if let Some(item) = render_search_projection(c)? {
            if item["type"] == "tool_search_output" && item["execution"] != "server" {
                return Err(invalid_responses_tool(
                    "client discovery output is not provider output",
                ));
            }
            flush_output_text(&mut items, &mut text, &mut annotations);
            items.push(item);
            continue;
        }
        if let Some(item) = phased_message(c) {
            flush_output_text(&mut items, &mut text, &mut annotations);
            items.push(item);
            continue;
        }
        match c {
            Content::Document { .. } => {
                return Err(crate::conversion::error::ModelError::InvalidRequest {
                    message: "native document is input-only".into(),
                });
            }
            Content::ResponsesItem { item } => {
                extensions::validate(item, true)?;
                flush_output_text(&mut items, &mut text, &mut annotations);
                items.push(item.clone());
            }
            Content::Text { text: fragment, .. } => text.push_str(fragment),
            Content::ResponsesVideo { video } => {
                flush_output_text(&mut items, &mut text, &mut annotations);
                video.validate_output().map_err(video::invalid)?;
                items.push(
                    serde_json::to_value(video)
                        .map_err(|_| video::invalid("cannot serialize native video output"))?,
                );
            }
            Content::Source {
                source,
                provider_metadata,
            } => {
                let annotation = render_source_annotation(source, provider_metadata);
                // A citation that follows a phased message item annotates that
                // item, which was already rendered whole.
                match items.last_mut() {
                    Some(item)
                        if text.is_empty()
                            && item["type"] == "message"
                            && item.get("phase").is_some() =>
                    {
                        let part = &mut item["content"][0];
                        match part["annotations"].as_array_mut() {
                            Some(existing) => existing.push(annotation),
                            None => part["annotations"] = serde_json::json!([annotation]),
                        }
                    }
                    _ => annotations.push(annotation),
                }
            }
            Content::Reasoning {
                text: reasoning,
                native,
                provider_metadata,
            } => {
                flush_output_text(&mut items, &mut text, &mut annotations);
                if let Some(native @ NativeReasoning::Responses(_)) = native {
                    if native.visible_text() != *reasoning {
                        return Err(ModelError::InvalidResponse {
                            message: "native reasoning text differs from the current result block"
                                .into(),
                            usage: None,
                        });
                    }
                    items.push(native_reasoning_item(native)?.clone());
                } else if !reasoning.is_empty() && !super::messages::redacted(provider_metadata) {
                    items.push(serde_json::json!({"type":"reasoning","summary":[{"type":"summary_text","text":reasoning}]}));
                }
            }
            Content::ToolCall { .. } => {
                flush_output_text(&mut items, &mut text, &mut annotations);

                if let Content::ToolCall {
                    id,
                    name,
                    arguments,
                    provider_executed,
                    dynamic,
                    provider_metadata,
                    ..
                } = c
                {
                    // A `dynamic` provider-executed MCP call recombines with its
                    // same-id result into ONE `mcp_call` item: a `{type:'call', …}`
                    // body restores the item of a Responses upstream, any other
                    // result renders as in the stream. Without a result (e.g. an
                    // upstream truncated the response after the call) the call is
                    // degraded to a plain `function_call` below — it must NOT fall into
                    // the `{name}_call` server-tool branch, which would emit an invalid
                    // `mcp.<name>_call` item the Responses API does not define. A call
                    // that has its result never becomes a `function_call`: the client
                    // would run it again.
                    if *dynamic
                        && *provider_executed
                        && let Some(item) = result.content.iter().find_map(|r| match r {
                            Content::ToolResult {
                                call_id,
                                output,
                                dynamic: true,
                                provider_metadata: result_metadata,
                                ..
                            } if call_id == id => Some(
                                render_mcp_call_item(call_id, result_metadata, output)
                                    .unwrap_or_else(|| {
                                        mcp_call_item(
                                            id,
                                            name,
                                            arguments,
                                            super::messages::mcp_server_name(provider_metadata)
                                                .as_deref(),
                                            output,
                                            result_metadata,
                                        )
                                    }),
                            ),
                            _ => None,
                        })
                    {
                        items.push(item);
                        continue;
                    }
                    // A client `local_shell` call reproduces its `local_shell_call` output
                    // item, keyed by `call_id`, restoring the `action` payload and the
                    // item `id` from `provider_metadata["openai"]["itemId"]`.
                    // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/openai-responses-language-model.ts>
                    if !*provider_executed
                        && name == RESPONSES_LOCAL_SHELL_TOOL
                        && let Some(item) = render_local_shell_call_item(c)
                    {
                        items.push(item);
                        continue;
                    }
                    if *provider_executed && !*dynamic {
                        // Reproduce the provider-executed server-tool output item on the
                        // same wire. The Responses API names these items `<tool>_call`
                        // (e.g. `web_search_call`) and keys them by item `id` rather than
                        // `call_id`. `code_interpreter_call` carries its `code` /
                        // `container_id` back out; the others have no echoed input.
                        // A `dynamic` MCP call is deliberately excluded here: its native
                        // shape is `mcp_call` (emitted only when its inline result is
                        // paired, above), and `mcp.<name>_call` is not a valid Responses
                        // item type — an unpaired one degrades to `function_call` instead.
                        // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/openai-responses-language-model.ts>
                        let mut item = serde_json::Map::new();
                        item.insert("type".into(), format!("{name}_call").into());
                        item.insert("id".into(), id.clone().into());
                        if name == "code_interpreter"
                            && let Ok(serde_json::Value::Object(input)) =
                                serde_json::from_str::<serde_json::Value>(arguments)
                        {
                            if let Some(code) = input.get("code") {
                                item.insert("code".into(), code.clone());
                            }
                            if let Some(container) = input.get("containerId") {
                                item.insert("container_id".into(), container.clone());
                            }
                        }
                        items.push(serde_json::Value::Object(item));
                    } else {
                        // A client `function_call`, or a `dynamic` MCP call whose inline
                        // result was not paired (handled above): both render as a valid
                        // `function_call` item. The MCP tool name keeps its `mcp.` prefix
                        // so a downstream consumer can still recover the bare tool name.
                        items.push(validated_client_call_item(
                            id,
                            name,
                            arguments,
                            provider_metadata,
                        )?);
                    }
                }
            }
            Content::ToolApprovalRequest { .. } => {
                flush_output_text(&mut items, &mut text, &mut annotations);

                if let Content::ToolApprovalRequest {
                    approval_id,
                    provider_metadata,
                    ..
                } = c
                {
                    let mut item = serde_json::Map::new();
                    item.insert("type".into(), "mcp_approval_request".into());
                    let openai = provider_namespace(provider_metadata, PROVIDER_ID_OPENAI);
                    let item_id = openai
                        .and_then(|o| o.get("itemId"))
                        .and_then(|v| v.as_str());
                    item.insert("id".into(), item_id.unwrap_or(approval_id).into());
                    // The correlation key is carried separately only when it differs from
                    // the item id (i.e. the source had both); otherwise `id` alone conveys
                    // it, matching the single-id items the parse path also accepts.
                    if item_id.is_some() {
                        item.insert("approval_request_id".into(), approval_id.clone().into());
                    }
                    if let Some(openai) = openai {
                        if let Some(label) = openai.get("serverLabel") {
                            item.insert("server_label".into(), label.clone());
                        }
                        if let Some(name) = openai.get("name") {
                            item.insert("name".into(), name.clone());
                        }
                        if let Some(arguments) = openai.get("arguments") {
                            item.insert("arguments".into(), arguments.clone());
                        }
                    }
                    items.push(serde_json::Value::Object(item));
                }
            }
            Content::File { .. } => {
                flush_output_text(&mut items, &mut text, &mut annotations);

                if let Content::File {
                    media_type, data, ..
                } = c
                {
                    let image_url = data_to_url(data, media_type).ok_or_else(|| {
                        ModelError::InvalidResponse {
                            message: "a provider file reference has no Responses output form"
                                .into(),
                            usage: None,
                        }
                    })?;
                    items.push(serde_json::json!({
                        "type": "message", "role": "assistant",
                        "content": [{ "type": "output_image", "image_url": image_url }],
                    }));
                }
            }
            // The result itself stands on its call's item, but it ends the text
            // before it, as in the stream.
            Content::ToolResult { .. } => {
                flush_output_text(&mut items, &mut text, &mut annotations);
            }
            Content::ToolApprovalResponse { .. } | Content::ToolAddition { .. } => {}
        }
    }
    flush_output_text(&mut items, &mut text, &mut annotations);
    extensions::validate_output(&items)?;
    Ok(items)
}

/// Render a Responses-shaped `usage` object that always emits the canonical
/// numeric fields and adds the cache subtree only when it'd carry signal.
fn render_responses_usage(usage: &Usage) -> serde_json::Value {
    let mut obj = serde_json::json!({
        "input_tokens": usage.prompt_tokens,
        "output_tokens": usage.completion_tokens,
        "total_tokens": usage.total(),
        "output_tokens_details": { "reasoning_tokens": usage.reasoning_tokens },
    });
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
        obj["input_tokens_details"] = serde_json::Value::Object(details);
    }
    obj
}

pub(crate) fn checked_usage(value: Option<&serde_json::Value>) -> Result<Option<Usage>> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    if !value.is_object() {
        return Err(super::usage::invalid());
    }
    // Both wires report inclusive input/output totals. Reuse one counter rule,
    // not defaults or a second contradictory validation policy.
    let mut chat = serde_json::Map::new();
    for (source, target) in [
        ("input_tokens", "prompt_tokens"),
        ("output_tokens", "completion_tokens"),
        ("total_tokens", "total_tokens"),
        ("input_tokens_details", "prompt_tokens_details"),
        ("output_tokens_details", "completion_tokens_details"),
    ] {
        if let Some(value) = value.get(source) {
            chat.insert(target.into(), value.clone());
        }
    }
    let mut usage = super::chat_completions::checked_usage(Some(&serde_json::Value::Object(chat)))?;
    if let Some(usage) = &mut usage {
        usage.raw = Some(Box::new(value.clone()));
    }
    Ok(usage)
}

pub fn parse_usage(value: &serde_json::Value) -> Option<Usage> {
    checked_usage(Some(value)).ok().flatten()
}

#[cfg(test)]
#[test]
fn parse_usage_retains_provider_payload_and_origin() {
    use crate::types::UsageOrigin;

    let raw = serde_json::json!({
        "input_tokens": 12,
        "output_tokens": 4,
        "input_tokens_details": { "cached_tokens": 5 },
        "provider_extension": { "service_tier": "flex" }
    });

    let usage = parse_usage(&raw).expect("usage present");
    assert_eq!(usage.origin, UsageOrigin::ProviderReported);
    assert_eq!(usage.raw.as_deref(), Some(&raw));
}

// ===== streaming =====

/// Responses SSE decoder. Explicit state machine over the lifecycle
/// envelope. Tracks `item_id → call_id` so `function_call_arguments.delta`
/// events map back to the canonical tool-call id (#434).
#[derive(Default)]
struct ResponsesStreamDecoder {
    video_items: video::VideoStreamState,
    extensions: extensions::StreamItems,
    tool_items: HashMap<String, NativeToolItem>,
    server_search_items: HashMap<String, NativeServerSearch>,
    open_text_items: HashSet<String>,
    tool_call_ids: HashSet<String>,
    tool_output_indexes: HashSet<u64>,
    terminal_tool_ends: Vec<StreamPart>,
    reasoning_deltas: HashMap<String, (String, String)>,
    /// Running citation count across `response.output_text.annotation.added`
    /// events, so synthesized [`Source`] ids stay unique within the stream
    /// (mirrors `next_index` on the non-streaming `parse_responses_annotations`).
    source_index: usize,
    /// Native identity introduced by `response.created`, when the upstream
    /// emits that optional lifecycle event. It must be unique, non-empty, and
    /// match the terminal response id.
    created_id: Option<String>,
    /// A successful terminal is buffered until EOF. This forces the production
    /// executor to consume and validate every later SSE event before exposing
    /// success to the pipeline, where a terminal otherwise stops polling.
    successful_terminal: Option<StreamPart>,
    usage_reported: bool,
    usage_failed: bool,
    /// Completed `shell_call` items that omit `environment`, so are not yet
    /// known to be hosted or local. Such a call is hosted when the next opened
    /// item is its `shell_call_output`, and otherwise awaits the client.
    pending_shell_calls: Vec<Content>,
}

struct NativeServerSearch {
    identity: ProviderMetadata,
    index: Option<u64>,
    completed: Option<[u8; 32]>,
}

fn search_digest(content: &Content) -> Result<[u8; 32]> {
    serde_json::to_vec(content)
        .map(|value| Sha256::digest(value).into())
        .map_err(|_| invalid_responses_tool("invalid server search projection"))
}

struct NativeToolItem {
    call_id: String,
    name: String,
    custom: bool,
    search: bool,
    metadata: ProviderMetadata,
    index: Option<u64>,
    arguments: Sha256,
    /// A function call that has received no argument text so far.
    no_arguments: bool,
    arguments_done: bool,
    item_done: Option<Option<String>>,
}

/// The arguments of a `function_call` item in `response`. A finished call
/// without any takes none.
fn function_arguments<'a>(
    item: &'a serde_json::Value,
    response: &serde_json::Value,
) -> Result<&'a str> {
    let arguments = call_arguments(item.get("arguments"))?;
    let cut_off = item["status"] == "incomplete" || response["status"] == "incomplete";
    Ok(if arguments.is_empty() && !cut_off {
        NO_ARGUMENTS
    } else {
        arguments
    })
}

fn invalid_responses_tool(message: &str) -> ModelError {
    ModelError::InvalidResponse {
        message: message.into(),
        usage: None,
    }
}

fn continue_search_arguments(arguments: &str) -> Result<()> {
    if serde_json::from_str::<serde_json::Value>(arguments).is_ok_and(|value| value.is_object()) {
        Ok(())
    } else {
        Err(invalid_responses_tool(
            "tool search arguments must be a JSON object",
        ))
    }
}

fn tool_index(value: &serde_json::Value) -> Result<Option<u64>> {
    value
        .get("output_index")
        .map(|value| {
            value
                .as_u64()
                .ok_or_else(|| invalid_responses_tool("invalid Responses tool output index"))
        })
        .transpose()
}

impl NativeToolItem {
    fn check_index(&self, index: Option<u64>) -> Result<()> {
        if self
            .index
            .zip(index)
            .is_some_and(|(opened, current)| opened != current)
        {
            return Err(invalid_responses_tool(
                "Responses tool output index changed",
            ));
        }
        Ok(())
    }

    fn bind_index(&mut self, index: Option<u64>, used: &mut HashSet<u64>) -> Result<()> {
        self.check_index(index)?;
        if let (None, Some(index)) = (self.index, index) {
            if !used.insert(index) {
                return Err(invalid_responses_tool(
                    "duplicate Responses tool output index",
                ));
            }
            self.index = Some(index);
        }
        Ok(())
    }

    fn argument_field(&self) -> &'static str {
        if self.custom { "input" } else { "arguments" }
    }

    fn check_arguments(&self, snapshot: &serde_json::Value) -> Result<()> {
        let value = snapshot
            .get(self.argument_field())
            .ok_or_else(|| invalid_responses_tool("Responses tool snapshot has no arguments"))?;
        let owned;
        let text = if self.search {
            if !value.is_object() {
                return Err(invalid_responses_tool("invalid search arguments"));
            }
            owned = value.to_string();
            owned.as_str()
        } else {
            value
                .as_str()
                .ok_or_else(|| invalid_responses_tool("Responses tool snapshot has no arguments"))?
        };
        if self.arguments.clone().finalize() != Sha256::digest(text.as_bytes()) {
            return Err(invalid_responses_tool(
                "Responses tool snapshot contradicts its arguments",
            ));
        }
        Ok(())
    }

    fn snapshot(&self, item: &serde_json::Value, index: Option<u64>) -> Result<Option<String>> {
        self.check_index(index)?;
        if self.custom || self.search {
            validate_item_lifecycle(item)?;
        }
        let expected_type = if self.search {
            "tool_search_call"
        } else if self.custom {
            "custom_tool_call"
        } else {
            "function_call"
        };
        if item["type"].as_str() != Some(expected_type)
            || item["call_id"].as_str() != Some(self.call_id.as_str())
            || (!self.search && item["name"].as_str() != Some(self.name.as_str()))
            || client_tool_metadata(item) != self.metadata
        {
            return Err(invalid_responses_tool(
                "Responses tool snapshot changed identity",
            ));
        }
        self.check_arguments(item)?;
        match item.get("status") {
            None | Some(serde_json::Value::Null) => Ok(None),
            Some(status) => match status.as_str() {
                Some(status @ ("completed" | "incomplete" | "in_progress")) => {
                    Ok(Some(status.to_owned()))
                }
                _ => Err(invalid_responses_tool("invalid Responses tool item status")),
            },
        }
    }

    /// The text a finished call still lacks: a function call that received no
    /// arguments takes none. Its native snapshots keep the empty text.
    fn missing_arguments(&self) -> Option<StreamPart> {
        self.no_arguments.then(|| StreamPart::ToolCallDelta {
            id: self.call_id.clone(),
            name: None,
            arguments: NO_ARGUMENTS.into(),
            provider_metadata: Default::default(),
        })
    }

    fn item_end(&self, status: Option<String>, terminal_only: bool) -> StreamPart {
        StreamPart::ToolCallEnd {
            id: self.call_id.clone(),
            boundary: ToolCallBoundary::ResponsesItem {
                status,
                terminal_only,
            },
        }
    }
}

impl ResponsesStreamDecoder {
    /// Release buffered shell calls in arrival order. The call answered by the
    /// `shell_call_output` being opened ran at the provider; the rest are
    /// client calls.
    fn release_shell_calls(&mut self, answered: Option<&str>) -> Vec<StreamPart> {
        std::mem::take(&mut self.pending_shell_calls)
            .into_iter()
            .flat_map(|call| {
                let hosted =
                    matches!(&call, Content::ToolCall { id, .. } if answered == Some(id.as_str()));
                native_items::stream_call(call, hosted)
            })
            .collect()
    }

    fn server_search_event(
        &mut self,
        item: &serde_json::Value,
        index: Option<u64>,
        done: bool,
    ) -> Result<Option<StreamPart>> {
        let content = search_content(item)?;
        let id = item["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| invalid_responses_tool("server search requires item identity"))?;
        let mut identity = tool_metadata_with_lifecycle(item)?;
        if let Some(fields) = identity
            .get_mut(PROVIDER_ID_OPENAI)
            .and_then(serde_json::Value::as_object_mut)
        {
            fields.remove("status");
        }
        if !done {
            if !self.open_text_items.is_empty()
                || !self.reasoning_deltas.is_empty()
                || self
                    .tool_items
                    .values()
                    .any(|item| item.item_done.is_none())
                || self
                    .server_search_items
                    .values()
                    .any(|item| item.completed.is_none())
            {
                return Err(invalid_responses_tool(
                    "overlapping server discovery is not representable",
                ));
            }
            if self.server_search_items.contains_key(id)
                || self.tool_items.contains_key(id)
                || index.is_some_and(|index| !self.tool_output_indexes.insert(index))
            {
                return Err(invalid_responses_tool("duplicate server search identity"));
            }
            self.server_search_items.insert(
                id.to_owned(),
                NativeServerSearch {
                    identity,
                    index,
                    completed: None,
                },
            );
            return Ok(None);
        }
        let state = self
            .server_search_items
            .get_mut(id)
            .ok_or_else(|| invalid_responses_tool("unknown server search completion"))?;
        if state.identity != identity
            || state
                .index
                .zip(index)
                .is_some_and(|(before, after)| before != after)
            || state.completed.is_some()
            || item["status"] == "in_progress"
        {
            return Err(invalid_responses_tool(
                "contradictory server search completion",
            ));
        }
        state.completed = Some(search_digest(&content)?);
        Ok(Some(match content {
            Content::ToolCall {
                id,
                name,
                arguments,
                provider_metadata,
                ..
            } => StreamPart::ServerToolCall {
                id,
                name,
                arguments,
                server_name: None,
                dynamic: false,
                provider_metadata,
            },
            Content::ToolResult {
                call_id,
                tool_name,
                output,
                provider_metadata,
                ..
            } => StreamPart::ServerToolResult {
                call_id,
                tool_name,
                output,
                dynamic: false,
                provider_metadata,
            },
            _ => return Err(invalid_responses_tool("invalid server search content")),
        }))
    }

    fn terminal_tools(&self, output: Option<&serde_json::Value>) -> Result<Vec<StreamPart>> {
        if self.tool_items.is_empty() && self.server_search_items.is_empty() {
            return Ok(Vec::new());
        }
        let Some(output) = output.and_then(serde_json::Value::as_array) else {
            return Err(invalid_responses_tool(
                "Responses terminal omitted its tool output",
            ));
        };
        let mut seen = HashSet::new();
        let mut parts = Vec::new();
        let mut server_seen = HashSet::new();
        for (index, item) in output.iter().enumerate() {
            if item["execution"] == "server"
                && matches!(
                    item["type"].as_str(),
                    Some("tool_search_call" | "tool_search_output")
                )
            {
                let id = item["id"]
                    .as_str()
                    .ok_or_else(|| invalid_responses_tool("server search has no item ID"))?;
                let state = self
                    .server_search_items
                    .get(id)
                    .ok_or_else(|| invalid_responses_tool("unknown terminal server search"))?;
                if !server_seen.insert(id)
                    || state.index.is_some_and(|opened| opened != index as u64)
                    || state.completed != Some(search_digest(&search_content(item)?)?)
                {
                    return Err(invalid_responses_tool(
                        "terminal server search contradicts emitted content",
                    ));
                }
                continue;
            }
            let is_tool = matches!(
                item["type"].as_str(),
                Some("function_call" | "custom_tool_call" | "tool_search_call")
            );
            let Some(id) = item["id"].as_str() else {
                if is_tool {
                    return Err(invalid_responses_tool(
                        "Responses terminal tool has no item ID",
                    ));
                }
                continue;
            };
            let Some(tool) = self.tool_items.get(id) else {
                if is_tool {
                    return Err(invalid_responses_tool(
                        "Responses terminal introduced an unknown tool item",
                    ));
                }
                continue;
            };
            let status = tool.snapshot(item, Some(index as u64))?;
            if !seen.insert(id)
                || tool
                    .item_done
                    .as_ref()
                    .and_then(Option::as_ref)
                    .zip(status.as_ref())
                    .is_some_and(|(done, terminal)| done != terminal)
            {
                return Err(invalid_responses_tool(
                    "Responses terminal contradicts tool item completion",
                ));
            }
            if status.as_deref() == Some("completed") {
                parts.extend(tool.missing_arguments());
            }
            parts.push(tool.item_end(status, true));
        }
        if seen.len() != self.tool_items.len()
            || server_seen.len() != self.server_search_items.len()
        {
            return Err(invalid_responses_tool(
                "Responses terminal omitted a streamed tool item",
            ));
        }
        Ok(parts)
    }
}

/// Derive the block id for a [`StreamPart::TextStart`] / [`StreamPart::TextEnd`]
/// (and reasoning counterpart) from an `output_item.added` / `output_item.done`
/// event: prefer the upstream `item.id`, falling back to the event's
/// `output_index` when an upstream omits it. The id is used only to correlate a
/// start with its matching end; outbound encoders generate their own item ids,
/// so an exact value is not required for fidelity.
fn block_marker_id(item: &serde_json::Value, event: &serde_json::Value) -> String {
    if let Some(id) = item.get("id").and_then(|i| i.as_str()) {
        return id.to_string();
    }
    event
        .get("output_index")
        .and_then(|i| i.as_u64())
        .map(|i| i.to_string())
        .unwrap_or_default()
}

impl StreamDecoder for ResponsesStreamDecoder {
    fn pending_terminal(&self) -> Option<StreamPart> {
        self.successful_terminal.clone()
    }

    fn decode(&mut self, event: &SseEvent) -> Result<Vec<StreamPart>> {
        if self.usage_failed {
            return Err(super::usage::invalid());
        }
        let data = event.data.trim();
        if data.is_empty() {
            return Ok(Vec::new());
        }
        if self.successful_terminal.is_some() {
            return Err(ModelError::InvalidResponse {
                message: "Responses stream emitted non-empty data after its terminal".to_string(),
                usage: None,
            });
        }
        let json: serde_json::Value = match serde_json::from_str(data) {
            Ok(v) => v,
            Err(_) => {
                self.extensions.unrepresented()?;
                return Ok(Vec::new());
            }
        };
        // When an explicit Responses `event:` name is present it must agree
        // with the JSON `type`. `message` is the SSE default used when the
        // event line is omitted, so body `type` remains authoritative there.
        let body_type = json.get("type").and_then(|t| t.as_str());
        let explicit_event = event.event.as_deref().filter(|name| *name != "message");
        if let (Some(header), Some(body)) = (explicit_event, body_type)
            && header != body
        {
            return Err(ModelError::InvalidResponse {
                message: format!(
                    "Responses SSE event name '{header}' contradicts JSON type '{body}'"
                ),
                usage: None,
            });
        }
        let event_type = body_type.or(explicit_event).unwrap_or_default();
        self.extensions.observe_event(event_type, &json)?;
        if self.extensions.pending()
            && (event_type == "response.output_item.added"
                || (event_type == "response.output_item.done"
                    && !json["item"]["type"]
                        .as_str()
                        .is_some_and(extensions::is_item))
                || [
                    "response.output_text.",
                    "response.reasoning",
                    "response.content_part.",
                    "response.function_call_arguments.",
                    "response.custom_tool_call_input.",
                ]
                .iter()
                .any(|prefix| event_type.starts_with(prefix)))
        {
            return Err(invalid_responses_tool(
                "overlapping native extension is not representable",
            ));
        }
        if let Some((pending, _)) = self
            .server_search_items
            .iter()
            .find(|(_, item)| item.completed.is_none())
        {
            let overlaps = event_type == "response.output_item.added"
                || (event_type == "response.output_item.done"
                    && json["item"]["id"].as_str() != Some(pending.as_str()))
                || [
                    "response.output_text.",
                    "response.reasoning",
                    "response.content_part.",
                    "response.function_call_arguments.",
                    "response.custom_tool_call_input.",
                ]
                .iter()
                .any(|prefix| event_type.starts_with(prefix));
            if overlaps {
                return Err(invalid_responses_tool(
                    "overlapping server discovery is not representable",
                ));
            }
        }
        let mut parts = Vec::new();
        match event_type {
            "response.created" => {
                let id = json
                    .get("response")
                    .and_then(|response| response.get("id"))
                    .and_then(|id| id.as_str())
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| ModelError::InvalidResponse {
                        message: "Responses response.created missing non-empty response id"
                            .to_string(),
                        usage: None,
                    })?;
                if self.created_id.is_some() {
                    return Err(ModelError::InvalidResponse {
                        message: "Responses stream emitted duplicate response.created".to_string(),
                        usage: None,
                    });
                }
                self.created_id = Some(id.to_owned());
                self.usage_reported = json
                    .get("response")
                    .and_then(|response| response.get("usage"))
                    .is_some_and(super::usage::responses_reported);
                parts.push(StreamPart::ResponseStarted {
                    id: id.to_owned(),
                    source_protocol: ApiProtocol::Responses,
                });
            }
            "response.in_progress"
            | "response.content_part.added"
            | "response.content_part.done"
            | "response.output_text.done"
            | "response.reasoning_summary_text.done" => {}
            "response.output_item.added" => {
                // Buffered shell calls keep their own output slots, so release
                // them before the next item reserves its slot.
                let answered = (json["item"]["type"] == "shell_call_output")
                    .then(|| json["item"]["call_id"].as_str())
                    .flatten();
                parts.extend(self.release_shell_calls(answered));
                if let Some(marker) = self.video_items.start(&json)? {
                    parts.push(marker);
                }
                // Streaming approval gap: a streamed `mcp_approval_request` item
                // would need a dedicated `StreamPart` variant to surface, but no
                // outbound encoder has a target for it (the other three protocols
                // carry no streaming approval frame), so adding one would be
                // unconstructed dead code. The non-streaming handshake
                // (`parse_response` / `render_output_items`) is the complete,
                // faithful round trip; a streamed approval item is simply not
                // emitted as a delta here. <https://platform.openai.com/docs/api-reference/responses-streaming>
                if let Some(item) = json.get("item") {
                    let item_type = item
                        .get("type")
                        .and_then(|t| t.as_str())
                        .unwrap_or_default();
                    let item_id = block_marker_id(item, &json);
                    self.extensions.observe_opening(&json)?;
                    match item_type {
                        _ if video::is_item(item) => {
                            parts.push(self.video_items.observe(&json, false)?);
                        }
                        kind if extensions::is_item(kind) => {
                            let overlapping = !self.open_text_items.is_empty()
                                || !self.reasoning_deltas.is_empty()
                                || self
                                    .tool_items
                                    .values()
                                    .any(|item| item.item_done.is_none())
                                || self
                                    .server_search_items
                                    .values()
                                    .any(|item| item.completed.is_none());
                            self.extensions.added(&json, overlapping)?;
                        }
                        // A `message` / `reasoning` item open is an explicit
                        // block boundary on this wire — surface it as a canonical
                        // start marker so a framing client encoder opens a fresh
                        // block (the merged-block fix: two distinct message items
                        // re-encode as two blocks, not one). The block id is the
                        // upstream item id, falling back to `output_index` if the
                        // upstream omitted it (used only for marker correlation).
                        "tool_search_output" => {
                            if item["execution"] != "server" {
                                return Err(invalid_responses_tool(
                                    "client discovery output is not provider output",
                                ));
                            }
                            self.server_search_event(item, tool_index(&json)?, false)?;
                        }
                        "tool_search_call" if item["execution"] == "server" => {
                            self.server_search_event(item, tool_index(&json)?, false)?;
                        }
                        "message" => {
                            self.open_text_items.insert(item_id.clone());
                            parts.push(StreamPart::TextStart { id: item_id });
                        }
                        "reasoning" => {
                            self.reasoning_deltas
                                .insert(item_id.clone(), Default::default());
                            parts.push(StreamPart::ReasoningStart {
                                id: item_id,
                                source_protocol: Some(ApiProtocol::Responses),
                            });
                        }
                        "function_call" | "custom_tool_call" | "tool_search_call" => {
                            let required = |key| {
                                item[key]
                                    .as_str()
                                    .filter(|value| !value.is_empty())
                                    .ok_or_else(|| {
                                        invalid_responses_tool(
                                            "Responses tool item has missing identity",
                                        )
                                    })
                            };
                            if item_type != "function_call" {
                                validate_item_lifecycle(item)?;
                            }
                            let real_item_id = required("id")?;
                            let call_id = required("call_id")?;
                            let search = item_type == "tool_search_call";
                            if search && item["execution"] != "client" {
                                return Err(invalid_responses_tool(
                                    "tool search must be client executed",
                                ));
                            }
                            let name = if search {
                                "tool_search"
                            } else {
                                required("name")?
                            };
                            let index = tool_index(&json)?;
                            let custom = item_type == "custom_tool_call";
                            let metadata = client_tool_metadata(item);
                            let argument_field = if custom { "input" } else { "arguments" };
                            let search_arguments;
                            let arguments = if search {
                                if !item["arguments"].is_object() {
                                    return Err(invalid_responses_tool("invalid search arguments"));
                                }
                                search_arguments = item["arguments"].to_string();
                                search_arguments.as_str()
                            } else {
                                item.get(argument_field)
                                    .map(|value| {
                                        value.as_str().ok_or_else(|| {
                                            invalid_responses_tool(
                                                "invalid initial Responses tool arguments",
                                            )
                                        })
                                    })
                                    .transpose()?
                                    .unwrap_or_default()
                            };
                            if self.tool_items.contains_key(real_item_id)
                                || !self.tool_call_ids.insert(call_id.to_owned())
                                || index
                                    .is_some_and(|index| !self.tool_output_indexes.insert(index))
                            {
                                return Err(invalid_responses_tool(
                                    "duplicate Responses tool identity",
                                ));
                            }
                            let mut digest = Sha256::new();
                            digest.update(arguments.as_bytes());
                            self.tool_items.insert(
                                real_item_id.to_owned(),
                                NativeToolItem {
                                    call_id: call_id.to_owned(),
                                    name: name.to_owned(),
                                    custom,
                                    search,
                                    metadata: metadata.clone(),
                                    index,
                                    arguments: digest,
                                    no_arguments: item_type == "function_call"
                                        && arguments.is_empty(),
                                    arguments_done: false,
                                    item_done: None,
                                },
                            );
                            parts.push(StreamPart::ToolCallDelta {
                                id: call_id.to_owned(),
                                name: Some(name.to_owned()),
                                arguments: arguments.to_owned(),
                                provider_metadata: metadata,
                            });
                        }
                        // Streaming MCP gap: a streamed `mcp_call` item (a
                        // provider-executed remote MCP call with its inline
                        // result) is currently dropped on this delta path — like
                        // the `mcp_approval_request` gap documented above, it has
                        // no `StreamPart` variant to carry the call+inline-result
                        // pair, and surfacing it would require new cross-protocol
                        // `StreamPart` plumbing the other encoders cannot yet
                        // target. The non-streaming handshake (`parse_response` /
                        // `render_output_items`) is the complete, faithful round
                        // trip; a streamed `mcp_call` is simply not emitted as a
                        // delta here. Deferred, not lost.
                        // <https://platform.openai.com/docs/api-reference/responses-streaming>
                        "mcp_call" => {}
                        _ => {}
                    }
                }
            }
            "response.output_text.delta" => {
                if let Some(marker) = self.video_items.text_delta(&json)? {
                    parts.push(marker);
                }
                if let Some(delta) = json.get("delta").and_then(|d| d.as_str()) {
                    parts.push(StreamPart::TextDelta {
                        text: delta.to_string(),
                    });
                }
            }
            "response.output_text.annotation.added" => {
                // A streamed citation mutates an open `output_text` item: the
                // single new annotation rides on the `annotation` field with the
                // same shape `parse_responses_annotations` reads. Lift it into a
                // `StreamPart::Source` (the client-side encoder re-attaches it at
                // the protocol's native citation location). Wrapped in a
                // one-element array to reuse the array parser; `source_index`
                // keeps synthesized ids unique across the stream.
                // <https://platform.openai.com/docs/api-reference/responses-streaming/response/output_text/annotation_added>
                if let Some(annotation) = json.get("annotation") {
                    let arr = serde_json::Value::Array(vec![annotation.clone()]);
                    for content in parse_responses_annotations(Some(&arr), &mut self.source_index) {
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
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                if let Some(delta) = json.get("delta").and_then(serde_json::Value::as_str) {
                    let summary = event_type == "response.reasoning_summary_text.delta";
                    if let Some(item_id) = json.get("item_id").and_then(serde_json::Value::as_str) {
                        if let Some((summary_text, reasoning_text)) =
                            self.reasoning_deltas.get_mut(item_id)
                        {
                            if summary {
                                summary_text
                            } else {
                                reasoning_text
                            }
                            .push_str(delta);
                        }
                    } else {
                        for (summary_text, reasoning_text) in self.reasoning_deltas.values_mut() {
                            if summary {
                                summary_text
                            } else {
                                reasoning_text
                            }
                            .push_str(delta);
                        }
                    }
                    parts.push(StreamPart::ReasoningDelta {
                        text: delta.to_owned(),
                        source_kind: Some(if summary {
                            ReasoningTextKind::Summary
                        } else {
                            ReasoningTextKind::Text
                        }),
                    });
                }
            }
            "response.function_call_arguments.delta"
            | "response.custom_tool_call_input.delta"
            | "response.function_call_arguments.done"
            | "response.custom_tool_call_input.done" => {
                let tool = json["item_id"]
                    .as_str()
                    .and_then(|id| self.tool_items.get_mut(id))
                    .ok_or_else(|| {
                        invalid_responses_tool("Responses tool event has no open item")
                    })?;
                tool.bind_index(tool_index(&json)?, &mut self.tool_output_indexes)?;
                if tool.search
                    || tool.custom != event_type.starts_with("response.custom_tool_call_input.")
                    || tool.arguments_done
                    || tool.item_done.is_some()
                {
                    return Err(invalid_responses_tool(
                        "invalid Responses tool argument lifecycle",
                    ));
                }
                if event_type.ends_with(".done") {
                    tool.check_arguments(&json)?;
                    tool.arguments_done = true;
                    parts.extend(tool.missing_arguments());
                    tool.no_arguments = false;
                    parts.push(StreamPart::ToolCallEnd {
                        id: tool.call_id.clone(),
                        boundary: ToolCallBoundary::Arguments,
                    });
                } else {
                    let delta = json["delta"].as_str().ok_or_else(|| {
                        invalid_responses_tool("missing Responses tool argument delta")
                    })?;
                    tool.arguments.update(delta.as_bytes());
                    tool.no_arguments &= delta.is_empty();
                    parts.push(StreamPart::ToolCallDelta {
                        id: tool.call_id.clone(),
                        name: None,
                        arguments: delta.to_owned(),
                        provider_metadata: Default::default(),
                    });
                }
            }
            "response.output_item.done" => {
                if let Some(marker) = self.video_items.start(&json)? {
                    parts.push(marker);
                }
                // Keep each item's own close boundary and validate tool snapshots.
                if let Some(item) = json.get("item") {
                    self.extensions.observe_completion(&json)?;
                    let item_type = item
                        .get("type")
                        .and_then(|t| t.as_str())
                        .unwrap_or_default();
                    let item_id = block_marker_id(item, &json);
                    match item_type {
                        _ if video::is_item(item) => {
                            parts.push(self.video_items.observe(&json, true)?);
                        }
                        kind if extensions::is_item(kind) => {
                            parts.push(self.extensions.done(&json)?);
                        }
                        "shell_call" => {
                            let declared = shell::declared_hosted(item);
                            let call = shell::parse(item, declared.unwrap_or(false))
                                .ok_or_else(|| invalid_responses_tool("invalid shell call item"))?;
                            match declared {
                                Some(hosted) => {
                                    parts.extend(native_items::stream_call(call, hosted))
                                }
                                None => self.pending_shell_calls.push(call),
                            }
                        }
                        kind if native_items::is_item(kind) => {
                            parts.extend(native_items::stream_parts(item).ok_or_else(|| {
                                invalid_responses_tool("invalid native tool item")
                            })?);
                        }
                        "shell_call_output" => {
                            let output = shell::parse(item, false)
                                .and_then(native_items::stream_output)
                                .ok_or_else(|| {
                                    invalid_responses_tool("invalid shell call output item")
                                })?;
                            parts.push(output);
                        }
                        "tool_search_output" => {
                            if item["execution"] != "server" {
                                return Err(invalid_responses_tool(
                                    "client discovery output is not provider output",
                                ));
                            }
                            if let Some(part) =
                                self.server_search_event(item, tool_index(&json)?, true)?
                            {
                                parts.push(part);
                            }
                        }
                        "tool_search_call" if item["execution"] == "server" => {
                            if let Some(part) =
                                self.server_search_event(item, tool_index(&json)?, true)?
                            {
                                parts.push(part);
                            }
                        }
                        "message" => {
                            if let Some(text) = self.video_items.finish_message(item)? {
                                parts.push(StreamPart::TextDelta { text });
                            }
                            self.open_text_items.remove(&item_id);
                            parts.push(StreamPart::TextEnd { id: item_id });
                        }
                        "function_call" | "custom_tool_call" | "tool_search_call" => {
                            let tool = item["id"]
                                .as_str()
                                .and_then(|id| self.tool_items.get_mut(id))
                                .ok_or_else(|| {
                                    invalid_responses_tool("Responses closed an unknown tool item")
                                })?;
                            let index = tool_index(&json)?;
                            tool.bind_index(index, &mut self.tool_output_indexes)?;
                            let status = tool.snapshot(item, index)?;
                            if tool.item_done.is_some() || status.as_deref() == Some("in_progress")
                            {
                                return Err(invalid_responses_tool(
                                    "invalid Responses tool item completion",
                                ));
                            }
                            if status.as_deref() != Some("incomplete") {
                                parts.extend(tool.missing_arguments());
                                tool.no_arguments = false;
                            }
                            parts.push(tool.item_end(status.clone(), false));
                            tool.item_done = Some(status);
                        }
                        "reasoning" => {
                            let seen = self.reasoning_deltas.remove(&item_id);
                            // A bare legacy block-close marker is not a completed
                            // native snapshot. Real reasoning items carry summary.
                            let has_snapshot = ["summary", "content", "encrypted_content"]
                                .iter()
                                .any(|field| item.get(field).is_some());
                            let native = if has_snapshot {
                                Some(NativeReasoning::Responses(item.clone()))
                            } else {
                                None
                            };
                            if let Some(native) = &native {
                                native_reasoning_item(native)?;
                                if let Some((summary_seen, text_seen)) = seen {
                                    for (field, observed, kind) in [
                                        ("summary", summary_seen, ReasoningTextKind::Summary),
                                        ("content", text_seen, ReasoningTextKind::Text),
                                    ] {
                                        let complete = item
                                            .get(field)
                                            .and_then(serde_json::Value::as_array)
                                            .map(|parts| {
                                                parts
                                                    .iter()
                                                    .filter_map(|part| {
                                                        part.get("text")
                                                            .and_then(serde_json::Value::as_str)
                                                    })
                                                    .collect::<String>()
                                            })
                                            .unwrap_or_default();
                                        let Some(suffix) = complete.strip_prefix(&observed) else {
                                            return Err(ModelError::InvalidResponse { message: "native reasoning snapshot contradicts its visible deltas".into() , usage: None });
                                        };
                                        if !suffix.is_empty() {
                                            parts.push(StreamPart::ReasoningDelta {
                                                text: suffix.to_owned(),
                                                source_kind: Some(kind),
                                            });
                                        }
                                    }
                                }
                            }
                            parts.push(StreamPart::ReasoningEnd {
                                id: item_id,
                                signature: None,
                                native,
                            });
                        }
                        _ => {}
                    }
                    self.video_items.mark_done(item);
                }
            }
            "response.completed" | "response.incomplete" => {
                // #454-2: the full `response` object is carried here..3:
                // map `response.completed` to the dedicated `ResponseCompleted`
                // part so the response id + status survive (a bare `Finish`
                // would lose them).
                parts.extend(self.release_shell_calls(None));
                let response = json.get("response");
                let expected_status = if event_type == "response.incomplete" {
                    "incomplete"
                } else {
                    "completed"
                };
                let actual_status = response
                    .and_then(|r| r.get("status"))
                    .and_then(|status| status.as_str());
                if actual_status != Some(expected_status) {
                    return Err(ModelError::InvalidResponse {
                        message: format!(
                            "Responses terminal event '{event_type}' contradicts body status '{}'",
                            actual_status.unwrap_or("<missing>")
                        ),
                        usage: None,
                    });
                }
                let response_output_commitment = response
                    .and_then(terminal_assistant_turn_commitment)
                    .map(|commitment| {
                        ResponseOutputCommitment::new(commitment.as_str().to_owned())
                    });
                let id = response
                    .and_then(|r| r.get("id"))
                    .and_then(|i| i.as_str())
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| ModelError::InvalidResponse {
                        message: "Responses terminal event missing non-empty response id"
                            .to_string(),
                        usage: None,
                    })?
                    .to_string();
                if self
                    .created_id
                    .as_deref()
                    .is_some_and(|created_id| created_id != id)
                {
                    return Err(ModelError::InvalidResponse {
                        message: "Responses terminal id does not match response.created id"
                            .to_string(),
                        usage: None,
                    });
                }
                let usage = match checked_usage(response.and_then(|r| r.get("usage"))) {
                    Ok(usage) => usage,
                    Err(error) => {
                        self.usage_failed = true;
                        return Err(error);
                    }
                };
                self.usage_reported |= response
                    .and_then(|r| r.get("usage"))
                    .is_some_and(super::usage::responses_reported);
                if self.usage_reported && usage.is_none() {
                    parts.push(StreamPart::UsageUnavailable);
                }
                let (tool_ends, incomplete_details) = self
                    .extensions
                    .terminal(response.and_then(|r| r.get("output")))
                    .and_then(|()| {
                        let details = response
                            .map(extensions::incomplete_details)
                            .transpose()?
                            .flatten();
                        self.terminal_tools(response.and_then(|r| r.get("output")))
                            .map(|tools| (tools, details))
                    })
                    .map_err(|error| match error {
                        ModelError::InvalidResponse {
                            message,
                            usage: observed,
                        } => ModelError::InvalidResponse {
                            message,
                            usage: observed.or_else(|| usage.clone().map(Box::new)),
                        },
                        ModelError::InvalidUsage { .. } => error,
                        error => ModelError::InvalidResponse {
                            message: error.to_string(),
                            usage: usage.clone().map(Box::new),
                        },
                    })?;
                let output_items = response.and_then(|response| response.get("output"));
                for action in self.video_items.terminal(output_items)? {
                    match action {
                        video::TerminalAction::Video {
                            output_index,
                            video,
                        } => parts.push(StreamPart::ResponsesVideo {
                            output_index,
                            video,
                            stage: crate::protocol::responses::video::VideoStreamStage::Terminal,
                        }),
                        video::TerminalAction::Message(index)
                        | video::TerminalAction::Reasoning(index) => {
                            let item = output_items
                                .and_then(serde_json::Value::as_array)
                                .and_then(|items| {
                                    usize::try_from(index)
                                        .ok()
                                        .and_then(|index| items.get(index))
                                })
                                .ok_or_else(|| video::invalid("missing terminal native item"))?;
                            let item_id = item["id"]
                                .as_str()
                                .ok_or_else(|| video::invalid("terminal item has no ID"))?;
                            if item["type"] == "message" && self.video_items.message_closed(item_id)
                            {
                                self.video_items.finish_message(item)?;
                                continue;
                            }
                            if !self.video_items.known(item_id) {
                                let opening = serde_json::json!({"item":item,"output_index":index});
                                if let Some(marker) = self.video_items.start(&opening)? {
                                    parts.push(marker);
                                }
                                if item["type"] == "message" {
                                    parts.push(StreamPart::TextStart {
                                        id: item_id.to_owned(),
                                    });
                                } else {
                                    self.reasoning_deltas
                                        .insert(item_id.to_owned(), Default::default());
                                    parts.push(StreamPart::ReasoningStart {
                                        id: item_id.to_owned(),
                                        source_protocol: Some(ApiProtocol::Responses),
                                    });
                                }
                            }
                            parts.extend(self.decode(&SseEvent {
                                event:Some("response.output_item.done".into()),
                                data:serde_json::json!({"type":"response.output_item.done","output_index":index,"item":item}).to_string(),
                            })?);
                        }
                    }
                }
                self.terminal_tool_ends = tool_ends;
                self.successful_terminal = Some(StreamPart::ResponseCompleted {
                    id,
                    source_protocol: ApiProtocol::Responses,
                    status: expected_status.to_string(),
                    incomplete_details,
                    usage,
                    finish_reason: response.and_then(terminal_finish),
                    response_output_commitment,
                });
            }
            "error" | "response.failed" => {
                if event_type == "response.failed" {
                    let invalid = || ModelError::InvalidResponse {
                        message: "Responses failure has invalid terminal identity or status".into(),
                        usage: None,
                    };
                    let response = json.get("response").ok_or_else(invalid)?;
                    let (failure, _) = failed_terminal(response).ok_or_else(invalid)?;
                    if self.created_id.as_deref().is_some_and(|id| {
                        response.get("id").and_then(serde_json::Value::as_str) != Some(id)
                    }) {
                        return Err(invalid());
                    }
                    if matches!(failure, ModelError::InvalidUsage { .. }) {
                        self.usage_failed = true;
                    }
                    return Err(failure);
                }
                // Map OpenAI's `error.type` to an HTTP status so 4xx upstream
                // errors don't always 502 here (which would trigger fallback
                // retries). Spec:
                // <https://platform.openai.com/docs/guides/error-codes>.
                let error_obj = json
                    .get("response")
                    .and_then(|r| r.get("error"))
                    .or_else(|| json.get("error"))
                    .or(Some(&json));
                let status = error_obj.map_or(502, openai_error_status);
                let msg = error_obj
                    .and_then(|e| e.get("message"))
                    .or_else(|| json.get("message"))
                    .and_then(|m| m.as_str())
                    .unwrap_or("responses stream error");
                if openai_policy_violation(error_obj, msg) {
                    return Err(ModelError::PolicyViolation {
                        message: msg.to_string(),
                    });
                }
                if status == 400
                    && let Some(error) = error_obj.filter(|error| {
                        error
                            .get("message")
                            .is_some_and(serde_json::Value::is_string)
                    })
                {
                    return Err(ModelError::ProviderBadRequest {
                        error: error.clone(),
                    });
                }
                return Err(ModelError::Provider {
                    status,
                    message: msg.to_string(),
                });
            }
            // genuinely unknown, forward-compatible event — ignore (#432)
            _ => {
                tracing::debug!("ignoring unknown responses stream event");
            }
        }
        Ok(parts)
    }

    fn finish(&mut self) -> Result<Vec<StreamPart>> {
        if self.usage_failed {
            return Err(super::usage::invalid());
        }
        self.successful_terminal
            .take()
            .map(|terminal| {
                let mut parts = std::mem::take(&mut self.terminal_tool_ends);
                parts.push(terminal);
                parts
            })
            .ok_or_else(|| ModelError::InvalidResponse {
                message: "Responses stream ended before a valid terminal event".to_string(),
                usage: None,
            })
    }
}

/// Responses SSE encoder. Emits the complete lifecycle envelope:
///
/// ```text
/// response.created
/// (per output item, in arrival order)
///   response.output_item.added
///   response.content_part.added            (for `message` / `reasoning` items)
///   response.<text|reasoning_text|...>.delta  (one per chunk)
///   response.<text|reasoning_text|...>.done
///   response.content_part.done
///   response.output_item.done
/// response.completed
/// ```
///
/// Strict clients (e.g. Codex CLI) silently discard deltas whose
/// `output_index` was never opened via `response.output_item.added` +
/// `response.content_part.added`, then time out the stream. Emitting
/// the full lifecycle is required for Responses-API compatibility —
/// this mirrors the v0 emitter in
/// `bitrouter-core/src/api/openai/responses/convert.rs::StreamConverter`.
///
/// Every event carries a monotonically increasing `sequence_number`.
/// Never emits `[DONE]` (#454-2).
struct ResponsesStreamEncoder {
    video_items: video::VideoWireState,
    response_id: Result<String>,
    model: String,
    created_at: u64,
    seq: u64,
    created: bool,
    stateless: bool,
    /// Next free `output_index` to hand to a newly-opened item.
    next_output_index: u64,
    /// State of the in-flight reasoning item, if any. Reasoning is
    /// closed before a message item opens.
    reasoning_item: Option<ReasoningItemState>,
    reasoning_source: Option<ApiProtocol>,
    reasoning_native: Option<NativeReasoning>,
    /// State of the in-flight message item, if any. Closes on the
    /// first `ToolCallDelta` (new function-call item starts) or on
    /// `Finish` / `ResponseCompleted`.
    text_item: Option<ItemState>,
    /// Client tool calls can overlap. Keep each open by call ID until its
    /// source-proven item boundary or a legacy projected turn terminal.
    tool_items: HashMap<String, ToolItemState>,
    tool_indexes: HashMap<String, u64>,
    /// Final output items by their original output index.
    /// Replayed into `response.completed.response.output` so the
    /// terminal envelope mirrors the non-streaming Responses object —
    /// Codex CLI reconstructs the assistant turn from this array, so an
    /// empty `output` renders as a blank turn (the symptom this fixes).
    output_items: BTreeMap<u64, serde_json::Value>,
    output_ids: HashSet<String>,
    /// Running count of `response.output_text.annotation.added` events emitted,
    /// supplying the monotonically increasing `annotation_index` each event
    /// carries.
    annotation_index: u64,
    /// Server tool calls by ID that still await their result. OpenAI carries
    /// call and result on a single `mcp_call` item, and tools that run in
    /// parallel can finish in any order.
    mcp_calls: HashMap<String, McpCall>,
    pending_usage: Option<Usage>,
    usage_unavailable: bool,
}

/// A server tool call awaiting its [`StreamPart::ServerToolResult`].
struct McpCall {
    /// The position its `output_item.added` was sent with. `None` for a call
    /// without a server label, whose item appears together with its result.
    output_index: Option<u64>,
    name: String,
    arguments: String,
    server_name: Option<String>,
}

/// An `mcp_call` item without a result.
fn open_mcp_call_item(
    id: &str,
    name: &str,
    arguments: &str,
    server_label: Option<&str>,
    status: &str,
) -> serde_json::Value {
    let mut item = serde_json::json!({
        "type": "mcp_call", "id": id, "name": name, "arguments": arguments, "status": status,
    });
    if let Some(label) = server_label {
        item["server_label"] = label.into();
    }
    item
}

/// Render a server tool call and its result as one `mcp_call` item. An error
/// stands only in `error`, in the form that typed OpenAI clients read. The
/// result of a call that did not run records the item status under
/// `provider_metadata["openai"]["status"]`; its text is no error of the tool.
/// <https://platform.openai.com/docs/api-reference/responses/object>
fn mcp_call_item(
    id: &str,
    name: &str,
    arguments: &str,
    server_label: Option<&str>,
    output: &ToolResultOutput,
    metadata: &ProviderMetadata,
) -> serde_json::Value {
    let recorded_status = provider_namespace(metadata, PROVIDER_ID_OPENAI)
        .and_then(|fields| fields.get("status"))
        .and_then(serde_json::Value::as_str);
    let (text, is_error) = mcp_call_output(output);
    let (status, output, error) = match recorded_status {
        Some(status) => (status, text.into(), serde_json::Value::Null),
        None if is_error => (
            "failed",
            serde_json::Value::Null,
            serde_json::json!({
                "type": "mcp_tool_execution_error",
                "content": [{"type": "text", "text": text}],
            }),
        ),
        None => ("completed", text.into(), serde_json::Value::Null),
    };
    let mut item = open_mcp_call_item(id, name, arguments, server_label, status);
    item["output"] = output;
    item["error"] = error;
    item
}

/// The text of a tool result on an `mcp_call` item, and whether it is an error.
fn mcp_call_output(output: &ToolResultOutput) -> (String, bool) {
    match output {
        ToolResultOutput::Text { value } => (value.clone(), false),
        ToolResultOutput::ErrorText { value } => (value.clone(), true),
        ToolResultOutput::Json { value } => (value.to_string(), false),
        ToolResultOutput::ErrorJson { value } => (value.to_string(), true),
        ToolResultOutput::Content { value } => {
            let text = value
                .iter()
                .filter_map(|p| match p {
                    ToolResultContentPart::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n");
            (text, false)
        }
        ToolResultOutput::ExecutionDenied { reason } => (
            format!("execution denied: {}", reason.as_deref().unwrap_or("")),
            true,
        ),
    }
}

/// Tracking state for one open message / reasoning item.
struct ItemState {
    item_id: String,
    output_index: u64,
    /// Accumulated text — written into the `*.done` event so the
    /// final envelope carries the full body, matching the
    /// non-streaming Responses object.
    accumulated_text: String,
    /// Annotations emitted for this item, repeated in its final snapshot.
    annotations: Vec<serde_json::Value>,
}

struct ReasoningItemState {
    item_id: String,
    output_index: u64,
    summary_text: String,
    reasoning_text: String,
    summary_opened: bool,
    text_opened: bool,
}

/// Tracking state for one open function-call item.
struct ToolItemState {
    item_id: String,
    output_index: u64,
    tool_name: String,
    /// Accumulated argument JSON fragments.
    accumulated_args: String,
    arguments_done: bool,
    provider_metadata: ProviderMetadata,
    /// A client call whose complete native item was rendered when it opened
    /// (a `shell_call`); it has no argument delta lane.
    native: Option<serde_json::Value>,
}

impl ToolItemState {
    fn arguments_end(&self) -> (&'static str, serde_json::Value) {
        let (event, field) = if custom_call(&self.provider_metadata) {
            ("response.custom_tool_call_input.done", "input")
        } else {
            ("response.function_call_arguments.done", "arguments")
        };
        (
            event,
            serde_json::json!({
                "item_id": self.item_id, "output_index": self.output_index,
                (field): self.accumulated_args,
            }),
        )
    }
}

impl ResponsesStreamEncoder {
    fn emit_whole_item(
        &mut self,
        frames: &mut Vec<SseFrame>,
        item: serde_json::Value,
    ) -> Result<()> {
        extensions::record_output_id(&mut self.output_ids, &item)?;
        self.close_reasoning_item(frames);
        self.close_text_item(frames);
        let index = self.allocate_output_index()?;
        let mut opening = item.clone();
        opening["status"] = "in_progress".into();
        frames.push(self.ev(
            "response.output_item.added",
            serde_json::json!({"output_index":index,"item":opening}),
        ));
        frames.push(self.ev(
            "response.output_item.done",
            serde_json::json!({"output_index":index,"item":item}),
        ));
        self.output_items.insert(index, item);
        Ok(())
    }

    fn ev(&mut self, type_name: &str, mut data: serde_json::Value) -> SseFrame {
        let seq = self.seq;
        self.seq += 1;
        if self.stateless
            && let Some(response) = data
                .get_mut("response")
                .and_then(serde_json::Value::as_object_mut)
        {
            response.insert("store".into(), false.into());
            response.insert("previous_response_id".into(), serde_json::Value::Null);
        }
        if let Some(obj) = data.as_object_mut() {
            obj.insert("type".into(), type_name.into());
            obj.insert("sequence_number".into(), seq.into());
        }
        SseFrame::Event {
            event: Some(type_name.to_string()),
            data: data.to_string(),
        }
    }

    fn ensure_created(&mut self, frames: &mut Vec<SseFrame>) -> Result<()> {
        if !self.created {
            let response_id = self.response_id.clone()?;
            self.created = true;
            let response = serde_json::json!({
                "id": response_id,
                "object": "response",
                "created_at": self.created_at,
                "model": self.model,
                "status": "in_progress",
                "output": [],
            });
            // The Responses stream opens with `response.created`
            // *then* `response.in_progress`. Codex CLI's state machine
            // waits for `in_progress` before it starts consuming output
            // items — emit both.
            frames.push(self.ev(
                "response.created",
                serde_json::json!({ "response": response.clone() }),
            ));
            frames.push(self.ev(
                "response.in_progress",
                serde_json::json!({ "response": response }),
            ));
        }
        Ok(())
    }

    /// Allocate the next `output_index`, opening a fresh slot. Returns
    /// the index that should be set on the item being opened.
    fn allocate_output_index(&mut self) -> Result<u64> {
        let idx = self
            .video_items
            .take_pending()
            .unwrap_or(self.next_output_index);
        if self.output_index_occupied(idx) {
            return Err(video::invalid(
                "native output reservation is already occupied",
            ));
        }
        self.next_output_index = self.next_output_index.max(
            idx.checked_add(1)
                .ok_or_else(|| video::invalid("native output index overflow"))?,
        );
        Ok(idx)
    }

    /// Whether a finished or open item already holds this position.
    fn output_index_occupied(&self, index: u64) -> bool {
        self.output_items.contains_key(&index)
            || self
                .text_item
                .as_ref()
                .is_some_and(|item| item.output_index == index)
            || self
                .reasoning_item
                .as_ref()
                .is_some_and(|item| item.output_index == index)
            || self
                .tool_items
                .values()
                .any(|item| item.output_index == index)
            || self
                .mcp_calls
                .values()
                .any(|call| call.output_index == Some(index))
    }

    /// Open a reasoning item: `output_item.added` (type=reasoning) +
    /// `content_part.added` (type=reasoning_text). Idempotent — closes
    /// any open message item first.
    fn open_reasoning_item(
        &mut self,
        frames: &mut Vec<SseFrame>,
        native_id: Option<&str>,
    ) -> Result<()> {
        if self.reasoning_item.is_some() {
            return Ok(());
        }
        let item_id =
            native_id.map_or_else(|| format!("rs_{}", uuid::Uuid::new_v4()), str::to_owned);
        extensions::record_id(&mut self.output_ids, &item_id)?;
        self.begin_reasoning_item(frames, item_id)?;
        Ok(())
    }

    /// Emit a pre-reserved identity; rejected openings must not mutate live
    /// items or become part of a later failure terminal.
    fn begin_reasoning_item(&mut self, frames: &mut Vec<SseFrame>, item_id: String) -> Result<()> {
        self.close_text_item(frames);
        let output_index = self.allocate_output_index()?;
        frames.push(self.ev(
            "response.output_item.added",
            serde_json::json!({
                "output_index": output_index,
                "item": {
                    "type": "reasoning",
                    "id": item_id,
                    "summary": [],
                    "content": [],
                    "status": "in_progress",
                },
            }),
        ));
        if self.reasoning_source != Some(ApiProtocol::Responses) {
            frames.push(self.ev(
                "response.content_part.added",
                serde_json::json!({
                    "item_id": item_id,
                    "output_index": output_index,
                    "content_index": 0,
                    "part": { "type": "reasoning_text", "text": "" },
                }),
            ));
        }
        self.reasoning_item = Some(ReasoningItemState {
            item_id,
            output_index,
            summary_text: String::new(),
            reasoning_text: String::new(),
            summary_opened: false,
            text_opened: self.reasoning_source != Some(ApiProtocol::Responses),
        });
        Ok(())
    }

    /// Close the open reasoning item, if any: `reasoning_text.done` +
    /// `content_part.done` + `output_item.done`.
    fn close_reasoning_item(&mut self, frames: &mut Vec<SseFrame>) {
        self.finish_reasoning_item(frames, true);
    }

    fn finish_reasoning_item(&mut self, frames: &mut Vec<SseFrame>, complete: bool) {
        let Some(state) = self.reasoning_item.take() else {
            return;
        };
        for (summary, text, opened) in [
            (true, &state.summary_text, state.summary_opened),
            (false, &state.reasoning_text, state.text_opened),
        ] {
            if !opened || !complete {
                continue;
            }
            frames.push(self.ev(if summary {"response.reasoning_summary_text.done"} else {"response.reasoning_text.done"}, serde_json::json!({"item_id":state.item_id,"output_index":state.output_index,if summary {"summary_index"} else {"content_index"}:0,"text":text})));
            frames.push(self.ev(if summary {"response.reasoning_summary_part.done"} else {"response.content_part.done"}, serde_json::json!({"item_id":state.item_id,"output_index":state.output_index,if summary {"summary_index"} else {"content_index"}:0,"part":{"type":if summary {"summary_text"} else {"reasoning_text"},"text":text}})));
        }
        self.reasoning_source = None;
        let mut item = match self.reasoning_native.take() {
            Some(NativeReasoning::Responses(item)) => item,
            None | Some(NativeReasoning::Messages(_)) => {
                serde_json::json!({"type":"reasoning","id":state.item_id,"summary":if state.summary_opened {serde_json::json!([{"type":"summary_text","text":state.summary_text}])} else {serde_json::json!([])},"content":if state.text_opened {serde_json::json!([{"type":"reasoning_text","text":state.reasoning_text}])} else {serde_json::json!([])},"status":"completed"})
            }
        };
        if complete {
            frames.push(self.ev(
                "response.output_item.done",
                serde_json::json!({
                    "output_index": state.output_index,
                    "item": item.clone(),
                }),
            ));
        } else {
            item["status"] = "incomplete".into();
        }
        self.output_items.insert(state.output_index, item);
    }

    /// Force-open a *fresh* reasoning item for an explicit
    /// [`StreamPart::ReasoningStart`]. Unlike [`Self::open_reasoning_item`] this
    /// first closes any reasoning item already open, so two distinct upstream
    /// `reasoning` items re-encode as two `output_item.added`s rather than one
    /// merged block (the merged-block fix on this wire). Closing the prior item
    /// before reopening also re-runs the cross-kind close inside
    /// `open_reasoning_item`, so message / tool items never interleave.
    /// <https://platform.openai.com/docs/api-reference/responses-streaming>
    fn open_fresh_reasoning_item(
        &mut self,
        frames: &mut Vec<SseFrame>,
        id: &str,
        source: Option<&ApiProtocol>,
    ) -> Result<()> {
        let item_id = if source == Some(&ApiProtocol::Responses) {
            id.to_owned()
        } else {
            format!("rs_{}", uuid::Uuid::new_v4())
        };
        extensions::record_id(&mut self.output_ids, &item_id)?;
        self.close_reasoning_item(frames);
        self.reasoning_source = source.cloned();
        self.begin_reasoning_item(frames, item_id)?;
        Ok(())
    }

    /// Open a message item: `output_item.added` (type=message) +
    /// `content_part.added` (type=output_text). Idempotent — closes any
    /// open reasoning item first.
    fn open_text_item(&mut self, frames: &mut Vec<SseFrame>) -> Result<()> {
        if self.text_item.is_some() {
            return Ok(());
        }
        let item_id = format!("msg_{}", uuid::Uuid::new_v4());
        extensions::record_id(&mut self.output_ids, &item_id)?;
        self.begin_text_item(frames, item_id)?;
        Ok(())
    }

    fn begin_text_item(&mut self, frames: &mut Vec<SseFrame>, item_id: String) -> Result<()> {
        self.close_reasoning_item(frames);
        let output_index = self.allocate_output_index()?;
        frames.push(self.ev(
            "response.output_item.added",
            serde_json::json!({
                "output_index": output_index,
                "item": {
                    "type": "message",
                    "id": item_id,
                    "role": "assistant",
                    "content": [],
                    "status": "in_progress",
                },
            }),
        ));
        frames.push(self.ev(
            "response.content_part.added",
            serde_json::json!({
                "item_id": item_id,
                "output_index": output_index,
                "content_index": 0,
                "part": { "type": "output_text", "text": "" },
            }),
        ));
        self.text_item = Some(ItemState {
            item_id,
            output_index,
            accumulated_text: String::new(),
            annotations: Vec::new(),
        });
        Ok(())
    }

    /// Close the open message item, if any: `output_text.done` +
    /// `content_part.done` + `output_item.done`.
    fn close_text_item(&mut self, frames: &mut Vec<SseFrame>) {
        self.finish_text_item(frames, true);
    }

    fn finish_text_item(&mut self, frames: &mut Vec<SseFrame>, complete: bool) {
        let Some(state) = self.text_item.take() else {
            return;
        };
        let final_text = state.accumulated_text;
        let mut part = serde_json::json!({ "type": "output_text", "text": final_text });
        if !state.annotations.is_empty() {
            part["annotations"] = state.annotations.into();
        }
        if complete {
            frames.push(self.ev(
                "response.output_text.done",
                serde_json::json!({
                    "item_id": state.item_id,
                    "output_index": state.output_index,
                    "content_index": 0,
                    "text": final_text,
                }),
            ));
            frames.push(self.ev(
                "response.content_part.done",
                serde_json::json!({
                    "item_id": state.item_id,
                    "output_index": state.output_index,
                    "content_index": 0,
                    "part": part.clone(),
                }),
            ));
        }
        let item = serde_json::json!({
            "type": "message",
            "id": state.item_id,
            "role": "assistant",
            "content": [part],
            "status": if complete { "completed" } else { "incomplete" },
        });
        if complete {
            frames.push(self.ev(
                "response.output_item.done",
                serde_json::json!({
                    "output_index": state.output_index,
                    "item": item.clone(),
                }),
            ));
        }
        self.output_items.insert(state.output_index, item);
    }

    /// Force-open a *fresh* message item for an explicit
    /// [`StreamPart::TextStart`]. Unlike [`Self::open_text_item`] this first
    /// closes any message item already open, so two distinct upstream `message`
    /// items re-encode as two `output_item.added`s rather than one merged block
    /// (the merged-block fix on this wire). Closing the prior item before
    /// reopening also closes any open reasoning item.
    /// <https://platform.openai.com/docs/api-reference/responses-streaming>
    fn open_fresh_text_item(&mut self, frames: &mut Vec<SseFrame>) -> Result<()> {
        let item_id = format!("msg_{}", uuid::Uuid::new_v4());
        extensions::record_id(&mut self.output_ids, &item_id)?;
        self.close_text_item(frames);
        self.begin_text_item(frames, item_id)?;
        Ok(())
    }

    /// Open a client tool item, preserving its type and namespace.
    fn open_tool_item(
        &mut self,
        frames: &mut Vec<SseFrame>,
        call_id: &str,
        name: &str,
        arguments: &str,
        metadata: &ProviderMetadata,
    ) -> Result<()> {
        if search_call(metadata) && validate_search_identity(call_id, metadata)? {
            return Err(invalid_responses_tool(
                "server search cannot use a client call delta",
            ));
        }
        let starting_arguments = if search_call(metadata) { arguments } else { "" };
        let mut item = validated_client_call_item(call_id, name, starting_arguments, metadata)?;
        let item_id = provider_namespace(metadata, PROVIDER_ID_OPENAI)
            .and_then(|fields| fields.get("itemId"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("fc_{}", uuid::Uuid::new_v4()));
        extensions::record_id(&mut self.output_ids, &item_id)?;
        self.close_reasoning_item(frames);
        self.close_text_item(frames);
        let output_index = self.allocate_output_index()?;
        item["id"] = item_id.clone().into();
        item["status"] = "in_progress".into();
        frames.push(self.ev(
            "response.output_item.added",
            serde_json::json!({
                "output_index": output_index, "item": item,
            }),
        ));
        self.tool_indexes.insert(call_id.to_owned(), output_index);
        self.tool_items.insert(
            call_id.to_owned(),
            ToolItemState {
                item_id,
                output_index,
                tool_name: name.to_string(),
                accumulated_args: String::new(),
                arguments_done: false,
                provider_metadata: metadata.clone(),
                native: None,
            },
        );
        Ok(())
    }

    /// Open a native client call (`shell_call`, `computer_call`,
    /// `apply_patch_call`). Its whole payload arrives with the opening delta, so
    /// the complete native item is rendered once, here.
    fn open_native_call(
        &mut self,
        frames: &mut Vec<SseFrame>,
        call_id: &str,
        name: &str,
        arguments: &str,
        metadata: &ProviderMetadata,
    ) -> Result<()> {
        let item = render_native_item(&Content::ToolCall {
            id: call_id.to_owned(),
            name: name.to_owned(),
            arguments: arguments.to_owned(),
            provider_executed: false,
            dynamic: false,
            provider_metadata: metadata.clone(),
        })?
        .ok_or_else(|| invalid_responses_tool("invalid native client call"))?;
        extensions::record_output_id(&mut self.output_ids, &item)?;
        self.close_reasoning_item(frames);
        self.close_text_item(frames);
        let output_index = self.allocate_output_index()?;
        let mut opening = item.clone();
        opening["status"] = "in_progress".into();
        frames.push(self.ev(
            "response.output_item.added",
            serde_json::json!({"output_index": output_index, "item": opening}),
        ));
        self.tool_indexes.insert(call_id.to_owned(), output_index);
        self.tool_items.insert(
            call_id.to_owned(),
            ToolItemState {
                item_id: item["id"].as_str().unwrap_or_default().to_owned(),
                output_index,
                tool_name: name.to_owned(),
                accumulated_args: arguments.to_owned(),
                arguments_done: true,
                provider_metadata: metadata.clone(),
                native: Some(item),
            },
        );
        Ok(())
    }

    /// Announce a server tool call before its tool runs, so that a slow tool is
    /// visible. Open client calls stay open: items overlap by their ID.
    fn open_mcp_call(
        &mut self,
        frames: &mut Vec<SseFrame>,
        id: &str,
        name: &str,
        arguments: &str,
        server_label: &str,
    ) -> Result<u64> {
        self.close_reasoning_item(frames);
        self.close_text_item(frames);
        let output_index = self.allocate_output_index()?;
        frames.push(self.ev(
            "response.output_item.added",
            serde_json::json!({
                "output_index": output_index,
                "item": open_mcp_call_item(id, name, "", Some(server_label), "in_progress"),
            }),
        ));
        frames.push(self.ev(
            "response.mcp_call.in_progress",
            serde_json::json!({"item_id": id, "output_index": output_index}),
        ));
        if !arguments.is_empty() {
            frames.push(self.ev(
                "response.mcp_call_arguments.delta",
                serde_json::json!({
                    "item_id": id, "output_index": output_index, "delta": arguments,
                }),
            ));
        }
        frames.push(self.ev(
            "response.mcp_call_arguments.done",
            serde_json::json!({
                "item_id": id, "output_index": output_index, "arguments": arguments,
            }),
        ));
        Ok(output_index)
    }

    fn finish_tool_item(
        &mut self,
        frames: &mut Vec<SseFrame>,
        call_id: &str,
        state: ToolItemState,
        status: Option<&str>,
        emit_item: bool,
    ) {
        let mut item = match state.native {
            Some(item) => item,
            None => {
                let mut item = client_call_item(
                    call_id,
                    &state.tool_name,
                    &state.accumulated_args,
                    &state.provider_metadata,
                );
                item["id"] = state.item_id.into();
                item
            }
        };
        if let Some(status) = status {
            item["status"] = status.into();
        }
        if emit_item {
            frames.push(self.ev(
                "response.output_item.done",
                serde_json::json!({
                    "output_index": state.output_index, "item": item,
                }),
            ));
        }
        self.output_items.insert(state.output_index, item);
    }

    fn finish_projected_tool(
        &mut self,
        frames: &mut Vec<SseFrame>,
        id: &str,
        state: ToolItemState,
        complete: bool,
    ) {
        if complete && !state.arguments_done && !search_call(&state.provider_metadata) {
            let (event, data) = state.arguments_end();
            frames.push(self.ev(event, data));
        }
        let status = if complete { "completed" } else { "incomplete" };
        self.finish_tool_item(frames, id, state, Some(status), complete);
    }

    fn end_tool(
        &mut self,
        frames: &mut Vec<SseFrame>,
        id: &str,
        boundary: &ToolCallBoundary,
    ) -> Result<()> {
        let missing = || invalid_responses_tool("Responses tool end has no matching call");
        match boundary {
            ToolCallBoundary::Arguments => {
                let state = self.tool_items.get_mut(id).ok_or_else(missing)?;
                if search_call(&state.provider_metadata) {
                    return Err(invalid_responses_tool(
                        "tool search has no argument delta lane",
                    ));
                }
                if state.arguments_done {
                    return Err(invalid_responses_tool(
                        "repeated Responses argument completion",
                    ));
                }
                state.arguments_done = true;
                let (event, data) = state.arguments_end();
                frames.push(self.ev(event, data));
            }
            ToolCallBoundary::ResponsesItem {
                status,
                terminal_only,
            } => {
                if let Some(state) = self.tool_items.remove(id) {
                    self.finish_tool_item(frames, id, state, status.as_deref(), !terminal_only);
                } else if *terminal_only {
                    let item = self
                        .tool_indexes
                        .get(id)
                        .and_then(|index| self.output_items.get_mut(index))
                        .ok_or_else(missing)?;
                    if let Some(status) = status {
                        item["status"] = status.as_str().into();
                    } else if let Some(item) = item.as_object_mut() {
                        item.remove("status");
                    }
                } else {
                    return Err(missing());
                }
            }
            ToolCallBoundary::MessagesBlock { complete } | ToolCallBoundary::Turn { complete } => {
                let state = self.tool_items.remove(id).ok_or_else(missing)?;
                self.finish_projected_tool(frames, id, state, *complete);
            }
        }
        Ok(())
    }

    /// Emit the terminal lifecycle frame — `response.completed` (or
    /// `response.incomplete`), carrying the full `response` object (#454-2).
    /// Shared by the `Finish` and `ResponseCompleted` encode arms.
    /// Finalizes open items, then replays them in output-index order so the terminal
    /// envelope mirrors the non-streaming Responses object — Codex CLI
    /// reconstructs the assistant turn from this array.
    fn emit_terminal(
        &mut self,
        frames: &mut Vec<SseFrame>,
        status: &str,
        response_id: &str,
        usage: Option<Usage>,
        incomplete_details: Option<serde_json::Value>,
    ) -> Result<()> {
        if matches!(status, "completed" | "incomplete") {
            self.video_items.require_supported_family()?;
            // The client has seen the item start and would never see it end.
            if self
                .mcp_calls
                .values()
                .any(|call| call.output_index.is_some())
            {
                return Err(invalid_responses_tool("server tool call has no result"));
            }
        }
        self.finalize_output_items(frames, status == "completed");
        if matches!(status, "completed" | "incomplete")
            && self
                .output_items
                .keys()
                .enumerate()
                .any(|(expected, index)| u64::try_from(expected).ok() != Some(*index))
        {
            return Err(video::invalid(
                "native output indices do not match terminal array positions",
            ));
        }
        extensions::validate_output(self.output_items.values())?;
        self.emit_terminal_with_error(frames, status, response_id, usage, incomplete_details, None);
        Ok(())
    }

    fn finalize_output_items(&mut self, frames: &mut Vec<SseFrame>, complete: bool) {
        self.finish_reasoning_item(frames, complete);
        self.finish_text_item(frames, complete);
        let mut tools: Vec<_> = self.tool_items.drain().collect();
        tools.sort_unstable_by_key(|(_, state)| state.output_index);
        for (call_id, state) in tools {
            self.finish_projected_tool(frames, &call_id, state, complete);
        }
        // A call announced without a result leaves only a failed response here;
        // `emit_terminal` refuses the other terminals.
        for (id, call) in self.mcp_calls.drain() {
            if let Some(index) = call.output_index {
                let item = open_mcp_call_item(
                    &id,
                    &call.name,
                    &call.arguments,
                    call.server_name.as_deref(),
                    "incomplete",
                );
                self.output_items.insert(index, item);
            }
        }
    }

    fn emit_terminal_with_error(
        &mut self,
        frames: &mut Vec<SseFrame>,
        status: &str,
        response_id: &str,
        usage: Option<Usage>,
        incomplete_details: Option<serde_json::Value>,
        error: Option<serde_json::Value>,
    ) {
        self.finalize_output_items(frames, status == "completed");
        let event_name = match status {
            "completed" => "response.completed",
            "incomplete" => "response.incomplete",
            _ => "response.failed",
        };
        let mut response = serde_json::json!({
            "id": response_id,
            "object": "response",
            "created_at": self.created_at,
            "model": self.model,
            "status": status,
            "output": std::mem::take(&mut self.output_items).into_values().collect::<Vec<_>>(),
        });
        if let Some(u) = usage {
            // #454-5: numeric, never null; absent stays absent.
            response["usage"] = render_responses_usage(&u);
        }
        if let Some(error) = error {
            response["error"] = error;
        }
        if let Some(details) =
            incomplete_details.filter(|details| status == "incomplete" || details.is_null())
        {
            response["incomplete_details"] = details;
        }
        frames.push(self.ev(event_name, serde_json::json!({ "response": response })));
    }

    fn failed_terminal(&mut self, error: serde_json::Value) -> Vec<SseFrame> {
        let response_id = self
            .response_id
            .clone()
            .unwrap_or_else(|_| "brc_aW52YWxpZC1yZXF1ZXN0LWlk".to_owned());
        let usage = self.pending_usage.take();
        let mut frames = Vec::new();
        self.emit_terminal_with_error(
            &mut frames,
            "failed",
            &response_id,
            usage,
            None,
            Some(error),
        );
        frames
    }
}

impl StreamEncoder for ResponsesStreamEncoder {
    fn encode(&mut self, part: &StreamPart) -> Result<Vec<SseFrame>> {
        crate::conversion::protocol::reject_google_continuity_part(part, &ApiProtocol::Responses)?;
        crate::conversion::protocol::reject_messages_native_part(part)?;
        self.video_items.observe_family(part);
        let mut frames = Vec::new();
        self.ensure_created(&mut frames)?;
        match part {
            StreamPart::ResponsesOutputItemStart { output_index, id } => {
                self.reserve_native_item(*output_index, id)?;
            }
            StreamPart::ResponsesVideo {
                output_index,
                video,
                stage,
            } => {
                self.encode_video_item(&mut frames, *output_index, video, *stage)?;
            }
            StreamPart::ResponsesItem { item } => {
                extensions::validate(item, true)?;
                if !self.tool_items.is_empty() || !self.mcp_calls.is_empty() {
                    return Err(invalid_responses_tool(
                        "native extension overlaps an open tool",
                    ));
                }
                extensions::record_output_id(&mut self.output_ids, item)?;
                self.close_reasoning_item(&mut frames);
                self.close_text_item(&mut frames);
                let index = self.allocate_output_index()?;
                frames.push(self.ev(
                    "response.output_item.added",
                    serde_json::json!({"output_index":index,"item":item}),
                ));
                frames.push(self.ev(
                    "response.output_item.done",
                    serde_json::json!({"output_index":index,"item":item}),
                ));
                self.output_items.insert(index, item.clone());
            }
            StreamPart::File { .. } => {
                // Responses streaming surfaces generated files on the
                // non-streaming path; no inline file-output delta is emitted here.
            }
            StreamPart::TextStart { .. } => {
                // Explicit block boundary from a block-framed upstream — open a
                // *fresh* message item so two distinct upstream text blocks
                // re-encode as two `output_item.added`s, not one merged block.
                self.open_fresh_text_item(&mut frames)?;
            }
            StreamPart::ReasoningStart {
                id,
                source_protocol,
            } => {
                self.open_fresh_reasoning_item(&mut frames, id, source_protocol.as_ref())?;
            }
            StreamPart::TextEnd { id } => {
                self.video_items.clear_pending(id);
                // Close the message item the matching start opened, emitting its
                // `output_text.done` + `content_part.done` + `output_item.done`.
                // A no-op if nothing is open, so a stray end is harmless.
                self.close_text_item(&mut frames);
            }
            StreamPart::ReasoningEnd { id, native, .. } => {
                self.video_items.clear_pending(id);
                if let Some(native @ NativeReasoning::Responses(_)) = native {
                    let item = native_reasoning_item(native)?;
                    let Some(state) = &self.reasoning_item else {
                        return Err(ModelError::InvalidResponse {
                            message: "native reasoning ended after its output block was closed"
                                .into(),
                            usage: None,
                        });
                    };
                    if state.item_id != *id
                        || item.get("id").and_then(serde_json::Value::as_str) != Some(id)
                    {
                        return Err(ModelError::InvalidResponse {
                            message:
                                "native reasoning identity does not match its open output block"
                                    .into(),
                            usage: None,
                        });
                    }
                    if native.visible_text()
                        != format!("{}{}", state.summary_text, state.reasoning_text)
                    {
                        return Err(ModelError::InvalidResponse {
                            message: "native reasoning text differs from the emitted block".into(),
                            usage: None,
                        });
                    }
                    self.reasoning_native = Some(native.clone());
                }
                self.close_reasoning_item(&mut frames);
            }
            StreamPart::TextDelta { text } => {
                // `open_text_item` closes any open reasoning / tool item
                // first — items never interleave their deltas.
                self.open_text_item(&mut frames)?;
                let state = self
                    .text_item
                    .as_mut()
                    .ok_or_else(|| invalid_responses_tool("text item was not opened"))?;
                state.accumulated_text.push_str(text);
                let (item_id, output_index) = (state.item_id.clone(), state.output_index);
                frames.push(self.ev(
                    "response.output_text.delta",
                    serde_json::json!({
                        "item_id": item_id,
                        "output_index": output_index,
                        "content_index": 0,
                        "delta": text,
                    }),
                ));
            }
            StreamPart::ReasoningDelta { text, source_kind } => {
                self.open_reasoning_item(&mut frames, None)?;
                let summary = *source_kind == Some(ReasoningTextKind::Summary);
                let state =
                    self.reasoning_item
                        .as_mut()
                        .ok_or_else(|| ModelError::InvalidResponse {
                            message: "reasoning output block could not be opened".into(),
                            usage: None,
                        })?;
                let opened = if summary {
                    &mut state.summary_opened
                } else {
                    &mut state.text_opened
                };
                let needs_part = !*opened;
                *opened = true;
                if summary {
                    &mut state.summary_text
                } else {
                    &mut state.reasoning_text
                }
                .push_str(text);
                let (item_id, output_index) = (state.item_id.clone(), state.output_index);
                if needs_part {
                    frames.push(self.ev(if summary {"response.reasoning_summary_part.added"} else {"response.content_part.added"}, serde_json::json!({"item_id":item_id,"output_index":output_index,if summary {"summary_index"} else {"content_index"}:0,"part":{"type":if summary {"summary_text"} else {"reasoning_text"},"text":""}})));
                }
                frames.push(self.ev(if summary {"response.reasoning_summary_text.delta"} else {"response.reasoning_text.delta"}, serde_json::json!({"item_id":item_id,"output_index":output_index,if summary {"summary_index"} else {"content_index"}:0,"delta":text})));
            }
            StreamPart::ToolCallDelta {
                id,
                name,
                arguments,
                provider_metadata,
            } => {
                // A present but empty name is also a continuation.
                if let Some(name) = name.as_deref().filter(|n| !n.is_empty()) {
                    if id.is_empty() || self.tool_indexes.contains_key(id) {
                        return Err(ModelError::InvalidResponse {
                            message: "Responses tool call has a missing or duplicate ID".into(),
                            usage: None,
                        });
                    }
                    if shell::is_call(provider_metadata)
                        || native_items::is_client_call(provider_metadata)
                    {
                        self.open_native_call(&mut frames, id, name, arguments, provider_metadata)?;
                        return Ok(frames);
                    }
                    self.open_tool_item(&mut frames, id, name, arguments, provider_metadata)?;
                }
                if !arguments.is_empty() {
                    let state =
                        self.tool_items
                            .get_mut(id)
                            .ok_or_else(|| ModelError::InvalidResponse {
                                message: "Responses tool arguments have no matching call".into(),
                                usage: None,
                            })?;
                    if state.native.is_some() {
                        return Err(invalid_responses_tool(
                            "shell call has no argument delta lane",
                        ));
                    }
                    if state.arguments_done {
                        return Err(invalid_responses_tool(
                            "Responses arguments followed their completion",
                        ));
                    }
                    if search_call(&state.provider_metadata) {
                        if !state.accumulated_args.is_empty() {
                            return Err(invalid_responses_tool(
                                "tool search has no argument delta lane",
                            ));
                        }
                        continue_search_arguments(arguments)?;
                        state.accumulated_args.push_str(arguments);
                        return Ok(frames);
                    }
                    state.accumulated_args.push_str(arguments);
                    let (item_id, output_index) = (state.item_id.clone(), state.output_index);
                    let custom = custom_call(&state.provider_metadata);
                    frames.push(self.ev(
                        if custom {
                            "response.custom_tool_call_input.delta"
                        } else {
                            "response.function_call_arguments.delta"
                        },
                        serde_json::json!({
                            "item_id": item_id,
                            "output_index": output_index,
                            "delta": arguments,
                        }),
                    ));
                }
            }
            StreamPart::ToolCallEnd { id, boundary } => self.end_tool(&mut frames, id, boundary)?,
            // Announce a router-executed call; the matching result completes its
            // `mcp_call` output item.
            StreamPart::ServerToolCall {
                id,
                name,
                arguments,
                server_name,
                provider_metadata,
                dynamic,
            } => {
                // A hosted `shell_call` or other hosted native call re-emits its
                // native item.
                if shell::is_call(provider_metadata)
                    || native_items::kind(provider_metadata).is_some()
                {
                    let item = render_native_item(&Content::ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                        provider_executed: true,
                        dynamic: *dynamic,
                        provider_metadata: provider_metadata.clone(),
                    })?
                    .ok_or_else(|| invalid_responses_tool("invalid native call"))?;
                    self.emit_whole_item(&mut frames, item)?;
                    return Ok(frames);
                }
                if search_call(provider_metadata) || search_output(provider_metadata) {
                    if self.stateless {
                        return Err(invalid_responses_tool(
                            "stateless target cannot emit server tool search",
                        ));
                    }
                    let content = Content::ToolCall {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                        provider_executed: true,
                        dynamic: *dynamic,
                        provider_metadata: provider_metadata.clone(),
                    };
                    let item = render_search_projection(&content)?
                        .ok_or_else(|| invalid_responses_tool("invalid server search semantics"))?;
                    self.emit_whole_item(&mut frames, item)?;
                    return Ok(frames);
                }
                extensions::record_id(&mut self.output_ids, id)?;
                let output_index = match server_name {
                    Some(server) if *dynamic => {
                        Some(self.open_mcp_call(&mut frames, id, name, arguments, server)?)
                    }
                    _ => None,
                };
                self.mcp_calls.insert(
                    id.clone(),
                    McpCall {
                        output_index,
                        name: name.clone(),
                        arguments: arguments.clone(),
                        server_name: server_name.clone(),
                    },
                );
            }
            // Complete the `mcp_call` output item of the matching call.
            StreamPart::ServerToolResult {
                call_id,
                output,
                provider_metadata,
                tool_name,
                dynamic,
            } => {
                // A hosted `shell_call_output` or other native output re-emits
                // its native item.
                if shell::kind(provider_metadata).is_some()
                    || native_items::kind(provider_metadata).is_some()
                {
                    let item = render_native_item(&Content::ToolResult {
                        call_id: call_id.clone(),
                        tool_name: tool_name.clone(),
                        output: output.clone(),
                        dynamic: *dynamic,
                        provider_metadata: provider_metadata.clone(),
                    })?
                    .ok_or_else(|| invalid_responses_tool("invalid native output"))?;
                    self.emit_whole_item(&mut frames, item)?;
                    return Ok(frames);
                }
                if search_call(provider_metadata) || search_output(provider_metadata) {
                    if self.stateless {
                        return Err(invalid_responses_tool(
                            "stateless target cannot emit server tool search",
                        ));
                    }
                    let content = Content::ToolResult {
                        call_id: call_id.clone(),
                        tool_name: tool_name.clone(),
                        output: output.clone(),
                        dynamic: *dynamic,
                        provider_metadata: provider_metadata.clone(),
                    };
                    let item = render_search_projection(&content)?
                        .ok_or_else(|| invalid_responses_tool("invalid server search semantics"))?;
                    self.emit_whole_item(&mut frames, item)?;
                    return Ok(frames);
                }
                let call = self.mcp_calls.remove(call_id).ok_or_else(|| {
                    invalid_responses_tool("server tool result has no matching call")
                })?;
                let item = mcp_call_item(
                    call_id,
                    &call.name,
                    &call.arguments,
                    call.server_name.as_deref(),
                    output,
                    provider_metadata,
                );
                // The text after a result belongs to the next model request and
                // must not join the text before it.
                self.close_reasoning_item(&mut frames);
                self.close_text_item(&mut frames);
                let output_index = match call.output_index {
                    Some(output_index) => {
                        let event = match item["status"].as_str() {
                            Some("completed") => Some("response.mcp_call.completed"),
                            Some("failed") => Some("response.mcp_call.failed"),
                            // A call that did not run has no outcome to report.
                            _ => None,
                        };
                        if let Some(event) = event {
                            frames.push(self.ev(
                                event,
                                serde_json::json!({"item_id": call_id, "output_index": output_index}),
                            ));
                        }
                        output_index
                    }
                    None => {
                        let output_index = self.allocate_output_index()?;
                        frames.push(self.ev(
                            "response.output_item.added",
                            serde_json::json!({"output_index": output_index, "item": item}),
                        ));
                        output_index
                    }
                };
                frames.push(self.ev(
                    "response.output_item.done",
                    serde_json::json!({"output_index": output_index, "item": item}),
                ));
                self.output_items.insert(output_index, item);
            }
            StreamPart::Source {
                source,
                provider_metadata,
            } => {
                // A citation is a `response.output_text.annotation.added` event
                // that mutates an `output_text` item. Ensure a text item is open
                // (a cross-protocol source may arrive before any text delta), so
                // the annotation has a valid item to attach to, then emit it
                // referencing that item. This mirrors the decode arm above and
                // the non-streaming `render_responses_annotations`.
                // <https://platform.openai.com/docs/api-reference/responses-streaming/response/output_text/annotation_added>
                self.open_text_item(&mut frames)?;
                if let Some(state) = self.text_item.as_mut() {
                    let (item_id, output_index) = (state.item_id.clone(), state.output_index);
                    let annotation = render_source_annotation(source, provider_metadata);
                    state.annotations.push(annotation.clone());
                    let annotation_index = self.annotation_index;
                    self.annotation_index += 1;
                    frames.push(self.ev(
                        "response.output_text.annotation.added",
                        serde_json::json!({
                            "item_id": item_id,
                            "output_index": output_index,
                            "content_index": 0,
                            "annotation_index": annotation_index,
                            "annotation": annotation,
                        }),
                    ));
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
            StreamPart::ResponseStarted { .. } => {
                // Provider response identity is request-local continuation
                // metadata. The public lifecycle remains on the gateway id.
            }
            // Response-level provider data of another wire (an Anthropic
            // container) has no Responses field.
            StreamPart::ResponseMetadata { .. } | StreamPart::MessagesResumption { .. } => {}
            StreamPart::Finish { reason } => {
                self.video_items.require_closed()?;
                // A bare `Finish` (e.g. inbound was Chat Completions / Messages /
                // Generate Content) — synthesise the terminal envelope from the reason.
                let (status, incomplete_reason) = terminal_fields(Some(reason));
                let response_id = self.response_id.clone()?;
                let usage = self.pending_usage.take();
                self.emit_terminal(
                    &mut frames,
                    status,
                    &response_id,
                    usage,
                    incomplete_reason.map(|reason| serde_json::json!({"reason":reason})),
                )?;
            }
            StreamPart::ResponseCompleted {
                status,
                usage,
                incomplete_details,
                finish_reason,
                source_protocol,
                ..
            } => {
                self.video_items.require_closed()?;
                let (_, incomplete_reason) = terminal_fields(finish_reason.as_ref());
                let response_id = self.response_id.clone()?;
                let usage = if self.usage_unavailable {
                    None
                } else {
                    usage.clone().or_else(|| self.pending_usage.take())
                };
                if let Some(details) = incomplete_details {
                    extensions::validate_incomplete_details(details)?;
                }
                let details = incomplete_details
                    .as_ref()
                    .filter(|details| {
                        extensions::details_match_finish(details, finish_reason.as_ref())
                    })
                    .cloned()
                    .or_else(|| {
                        (*source_protocol != ApiProtocol::Responses || incomplete_details.is_some())
                            .then(|| {
                                incomplete_reason.map(|reason| serde_json::json!({"reason":reason}))
                            })
                            .flatten()
                    });
                self.emit_terminal(&mut frames, status, &response_id, usage, details)?;
            }
        }
        Ok(frames)
    }

    fn encode_error(&mut self, message: &str) -> Vec<SseFrame> {
        // Responses surfaces a mid-stream error as a `response.failed` event,
        // carrying the full response object with an `error` (#454-2 envelope).
        self.failed_terminal(serde_json::json!({"code":"upstream_error","message":message}))
    }

    fn encode_stream_error(&mut self, error: &StreamError) -> Vec<SseFrame> {
        self.failed_terminal(serde_json::json!({"code":error.code,"message":error.message}))
    }

    fn finish(&mut self) -> Result<Vec<SseFrame>> {
        // #454-2: Responses never emits a `[DONE]` sentinel.
        Ok(Vec::new())
    }
}

/// Validate retained reasoning without granting any selected-target replay authority.
pub fn validate_reasoning_projection(content: &Content) -> std::result::Result<(), &'static str> {
    let Content::Reasoning {
        text,
        native,
        provider_metadata,
    } = content
    else {
        return Ok(());
    };
    let legacy = provider_namespace(provider_metadata, "openai")
        .and_then(|fields| fields.get("reasoningItem"));
    let item = match (native, legacy) {
        (Some(NativeReasoning::Responses(item)), Some(legacy)) if item != legacy => {
            return Err("responses_reasoning_item_invalid");
        }
        (Some(NativeReasoning::Responses(item)), _) | (None, Some(item)) => item,
        (None, None) => return Ok(()),
        (Some(NativeReasoning::Messages(_)), _) => {
            return crate::conversion::protocol::messages::validate_native_reasoning(content)
                .map_err(|_| "messages_reasoning_item_invalid");
        }
    };
    let foreign_opaque = provider_namespace(provider_metadata, "anthropic").is_some_and(|fields| {
        fields.contains_key("redactedThinking") || fields.contains_key("redactedData")
    });
    let retained = NativeReasoning::Responses(item.clone());
    if foreign_opaque || retained.visible_text() != *text {
        return Err("responses_reasoning_item_invalid");
    }
    validate_reasoning_fields(item)
}

/// Whether the full reasoning text can be sent inline after discarding the provider item ID.
/// A summary or an encrypted payload can require provider-owned state.
/// <https://api-docs.deepseek.com/guides/responses_api/#input-items>
pub fn has_inline_reasoning(item: &serde_json::Value) -> bool {
    contains_inline_text(item) && validate_reasoning_fields(item).is_ok()
}

pub(crate) fn can_replay_inline(content: &Content) -> bool {
    matches!(content, Content::Reasoning { native: Some(NativeReasoning::Responses(item)), .. }
        if contains_inline_text(item) && validate_reasoning_projection(content).is_ok())
}

fn contains_inline_text(item: &serde_json::Value) -> bool {
    item["encrypted_content"].is_null()
        && item["content"].as_array().is_some_and(|parts| {
            parts
                .iter()
                .any(|part| part["text"].as_str().is_some_and(|s| !s.is_empty()))
        })
}

fn validate_reasoning_fields(item: &serde_json::Value) -> std::result::Result<(), &'static str> {
    let known = item.as_object().is_some_and(|fields| {
        fields.keys().all(|key| {
            matches!(
                key.as_str(),
                "type" | "id" | "summary" | "content" | "status" | "encrypted_content"
            )
        })
    });
    if !known
        || check_native_reasoning_item(item).is_err()
        || item
            .get("id")
            .is_some_and(|value| !value.as_str().is_some_and(|id| !id.is_empty()))
        || item.get("encrypted_content").is_some_and(|value| {
            !value.is_null() && !value.as_str().is_some_and(|value| !value.is_empty())
        })
        || item.get("status").is_some_and(|value| {
            !value.is_null()
                && !matches!(
                    value.as_str(),
                    Some("in_progress" | "completed" | "incomplete")
                )
        })
        || ["summary", "content"].iter().any(|field| {
            item.get(*field)
                .and_then(serde_json::Value::as_array)
                .is_some_and(|parts| {
                    parts.iter().any(|part| {
                        !part.as_object().is_some_and(|fields| {
                            fields
                                .keys()
                                .all(|key| matches!(key.as_str(), "type" | "text"))
                        })
                    })
                })
        })
    {
        return Err("responses_reasoning_item_invalid");
    }
    Ok(())
}

pub(super) fn validate_reasoning_history(
    content: &Content,
) -> std::result::Result<(), &'static str> {
    validate_reasoning_projection(content)?;
    let Content::Reasoning {
        native,
        provider_metadata,
        ..
    } = content
    else {
        return Err("reasoning_history_would_be_dropped");
    };
    let item = match native {
        Some(NativeReasoning::Responses(item)) => Some(item),
        Some(NativeReasoning::Messages(_)) => return Err("reasoning_history_would_be_dropped"),
        None => provider_namespace(provider_metadata, "openai")
            .and_then(|fields| fields.get("reasoningItem")),
    }
    .ok_or("reasoning_history_would_be_dropped")?;
    if item
        .get("id")
        .and_then(serde_json::Value::as_str)
        .is_none_or(str::is_empty)
    {
        return Err("responses_reasoning_item_invalid");
    }
    Ok(())
}

/// Whether all output items have a complete canonical history representation.
pub fn output_replayable(response: &serde_json::Value) -> bool {
    fn fields(value: &serde_json::Value, known: &[&str]) -> bool {
        value
            .as_object()
            .is_some_and(|object| object.keys().all(|key| known.contains(&key.as_str())))
    }
    response
        .get("output")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|items| {
            !items.is_empty()
                && items.iter().all(|item| {
                    match item.get("type").and_then(serde_json::Value::as_str) {
                        Some("reasoning") => validate_reasoning_history(&Content::Reasoning {
                            text: NativeReasoning::Responses(item.clone()).visible_text(),
                            native: Some(NativeReasoning::Responses(item.clone())),
                            provider_metadata: ProviderMetadata::new(),
                        })
                        .is_ok(),
                        Some("message") => {
                            fields(item, &["type", "id", "role", "status", "content", "phase"])
                                && item.get("phase").is_none_or(|phase| {
                                    phase.is_null()
                                        || matches!(
                                            phase.as_str(),
                                            Some("commentary" | "final_answer")
                                        )
                                })
                                && item.get("role").and_then(serde_json::Value::as_str)
                                    == Some("assistant")
                                && item
                                    .get("content")
                                    .and_then(serde_json::Value::as_array)
                                    .is_some_and(|parts| {
                                        !parts.is_empty()
                                            && parts.iter().all(|part| {
                                                fields(
                                                    part,
                                                    &["type", "text", "annotations", "logprobs"],
                                                ) && part
                                                    .get("type")
                                                    .and_then(serde_json::Value::as_str)
                                                    == Some("output_text")
                                                    && part
                                                        .get("text")
                                                        .is_some_and(serde_json::Value::is_string)
                                                    && ["annotations", "logprobs"].iter().all(
                                                        |key| {
                                                            part.get(*key).is_none_or(|value| {
                                                                value.is_null()
                                                                    || value
                                                                        .as_array()
                                                                        .is_some_and(Vec::is_empty)
                                                            })
                                                        },
                                                    )
                                            })
                                    })
                        }
                        Some("tool_search_call" | "tool_search_output")
                            if item["execution"] == "server" =>
                        {
                            search_content(item).is_ok()
                        }
                        Some("function_call" | "custom_tool_call") => {
                            fields(
                                item,
                                &[
                                    "type",
                                    "id",
                                    "status",
                                    "call_id",
                                    "name",
                                    if item["type"] == "custom_tool_call" {
                                        "input"
                                    } else {
                                        "arguments"
                                    },
                                    "namespace",
                                ],
                            ) && ["call_id", "name"].iter().all(|key| {
                                item.get(*key)
                                    .and_then(serde_json::Value::as_str)
                                    .is_some_and(|value| !value.is_empty())
                            }) && item
                                .get(if item["type"] == "custom_tool_call" {
                                    "input"
                                } else {
                                    "arguments"
                                })
                                .is_some_and(serde_json::Value::is_string)
                                && item
                                    .get("namespace")
                                    .is_none_or(|value| value.is_null() || value.is_string())
                        }
                        _ => false,
                    }
                })
        })
}

// Message phase separates commentary from a final answer in replayed Codex
// history. Preserve it on each text block instead of requiring stored state.
// https://github.com/openai/codex/blob/main/codex-rs/protocol/src/models.rs
fn message_metadata(item: &serde_json::Value) -> ProviderMetadata {
    let mut metadata = ProviderMetadata::new();
    if let Some(phase) = item.get("phase").filter(|phase| !phase.is_null()) {
        set_provider_metadata(
            &mut metadata,
            PROVIDER_ID_OPENAI,
            "messagePhase",
            phase.clone(),
        );
    }
    metadata
}

fn phased_message(content: &Content) -> Option<serde_json::Value> {
    let Content::Text {
        text,
        provider_metadata,
    } = content
    else {
        return None;
    };
    let phase = provider_namespace(provider_metadata, PROVIDER_ID_OPENAI)?.get("messagePhase")?;
    Some(
        serde_json::json!({"type":"message", "role":"assistant", "phase":phase, "content":[{"type":"output_text","text":text}]}),
    )
}

#[cfg(test)]
mod reasoning_tests;
