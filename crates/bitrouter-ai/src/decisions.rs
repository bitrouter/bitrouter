//! Typed evidence, questions and answers for native decision model calls.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::types::Usage;

pub mod json;

/// Evidence and questions evaluated by one selected model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
pub struct DecisionRequest {
    /// Caller-facing selector; invocation projects the selected native model.
    pub model: String,
    /// Shared text or ordered conversation evidence.
    pub input: DecisionInput,
    /// Independent questions, in answer order.
    pub questions: Vec<DecisionQuestion>,
    /// Caller-supplied opaque identity; it grants no authentication authority.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_nullable"
    )]
    pub safety_identifier: Option<Option<String>>,
    /// Optional cache partition key; never authentication authority.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_nullable"
    )]
    pub prompt_cache_key: Option<Option<String>>,
    /// Optional native prompt caching controls.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_nullable"
    )]
    pub prompt_cache_options: Option<Option<DecisionCacheOptions>>,
}

impl Serialize for DecisionRequest {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        Self::serialize(self, serializer)
    }
}

impl<'de> Deserialize<'de> for DecisionRequest {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Box::<serde_json::value::RawValue>::deserialize(deserializer)?;
        let (projection, evidence) =
            json::project_request(&raw).map_err(serde::de::Error::custom)?;
        let mut request = Self::deserialize(projection).map_err(serde::de::Error::custom)?;
        json::restore_request(&mut request, evidence).map_err(serde::de::Error::custom)?;
        Ok(request)
    }
}

/// Native request cache controls.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionCacheOptions {
    /// Whether the provider adds an implicit boundary.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_nullable"
    )]
    pub mode: Option<Option<DecisionCacheMode>>,
    /// Minimum cache lifetime, currently only `30m`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_nonnull"
    )]
    pub ttl: Option<DecisionCacheTtl>,
}

/// Provider cache boundary selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionCacheMode {
    /// Add a provider-selected breakpoint.
    Implicit,
    /// Use only caller-marked breakpoints.
    Explicit,
}

/// Currently supported cache lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DecisionCacheTtl {
    /// Thirty minutes.
    #[serde(rename = "30m")]
    ThirtyMinutes,
}

/// An explicit cache boundary on shared text or image evidence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionCacheBreakpoint {
    /// Explicit boundary marker.
    pub mode: DecisionExplicitCacheMode,
}

/// The only supported content-level cache boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionExplicitCacheMode {
    /// Mark the exact end of the reusable prefix.
    Explicit,
}

/// Model-visible text categories for operation-aware admission and estimation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecisionTextKind {
    /// Shared evidence text.
    Evidence,
    /// Caller-supplied question name.
    QuestionName,
    /// Question criteria.
    Instructions,
    /// A string-valued choice, distinct from a boolean spelling.
    StringChoice,
    /// A boolean-valued choice.
    BooleanChoice,
    /// Choice criteria.
    ChoiceDescription,
    /// Rubric label.
    LevelLabel,
    /// Rubric criteria.
    LevelDescription,
}

impl DecisionRequest {
    /// Visit covered text in evidence/question order, excluding identity/images.
    pub fn visit_text(&self, mut visitor: impl FnMut(DecisionTextKind, Option<usize>, &str)) {
        match &self.input {
            DecisionInput::Text(text) => visitor(DecisionTextKind::Evidence, None, text),
            DecisionInput::Messages(items) => {
                for item in items {
                    match item {
                        DecisionInputItem::Message(message) => {
                            message.content.visit_text(&mut |text| {
                                visitor(DecisionTextKind::Evidence, None, text)
                            })
                        }
                        DecisionInputItem::Tool(DecisionToolItem::FunctionCall {
                            name,
                            arguments,
                            namespace,
                            ..
                        }) => {
                            visitor(DecisionTextKind::Evidence, None, name);
                            visitor(DecisionTextKind::Evidence, None, arguments);
                            if let Some(Some(namespace)) = namespace {
                                visitor(DecisionTextKind::Evidence, None, namespace);
                            }
                        }
                        DecisionInputItem::Tool(DecisionToolItem::CustomToolCall {
                            name,
                            input,
                            namespace,
                            ..
                        }) => {
                            visitor(DecisionTextKind::Evidence, None, name);
                            visitor(DecisionTextKind::Evidence, None, input);
                            if let Some(Some(namespace)) = namespace {
                                visitor(DecisionTextKind::Evidence, None, namespace);
                            }
                        }
                        DecisionInputItem::Tool(
                            DecisionToolItem::FunctionCallOutput { output, .. }
                            | DecisionToolItem::CustomToolCallOutput { output, .. },
                        ) => output.visit_text(&mut |text| {
                            visitor(DecisionTextKind::Evidence, None, text)
                        }),
                    }
                }
            }
        }
        for (index, question) in self.questions.iter().enumerate() {
            let index = Some(index);
            if let Some(name) = question.name() {
                visitor(DecisionTextKind::QuestionName, index, name);
            }
            question
                .instructions()
                .visit_text(&mut |text| visitor(DecisionTextKind::Instructions, index, text));
            match question {
                DecisionQuestion::Predicate { .. } => {}
                DecisionQuestion::Choice { choices, .. } => {
                    for choice in choices {
                        match &choice.value {
                            DecisionChoiceValue::String(value) => {
                                visitor(DecisionTextKind::StringChoice, index, value)
                            }
                            DecisionChoiceValue::Boolean(value) => visitor(
                                DecisionTextKind::BooleanChoice,
                                index,
                                if *value { "true" } else { "false" },
                            ),
                        }
                        if let Some(description) = &choice.description {
                            visitor(DecisionTextKind::ChoiceDescription, index, description);
                        }
                    }
                }
                DecisionQuestion::Score { levels, .. } => {
                    for level in levels {
                        visitor(DecisionTextKind::LevelLabel, index, &level.label);
                        if let Some(description) = &level.description {
                            visitor(DecisionTextKind::LevelDescription, index, description);
                        }
                    }
                }
            }
        }
    }

    /// Image count across shared evidence and question instructions.
    pub fn image_count(&self) -> u64 {
        let shared = match &self.input {
            DecisionInput::Text(_) => 0,
            DecisionInput::Messages(items) => items
                .iter()
                .map(|item| match item {
                    DecisionInputItem::Message(message) => message.content.image_count(),
                    DecisionInputItem::Tool(
                        DecisionToolItem::FunctionCallOutput { output, .. }
                        | DecisionToolItem::CustomToolCallOutput { output, .. },
                    ) => output.image_count(),
                    _ => 0,
                })
                .fold(0, u64::saturating_add),
        };
        self.questions
            .iter()
            .map(|question| question.instructions().image_count())
            .fold(shared, u64::saturating_add)
    }

    /// Rough text count for host estimates; it is never provider usage proof.
    pub fn text_chars(&self) -> u64 {
        let mut chars = 0_u64;
        self.visit_text(|_, _, text| chars = chars.saturating_add(text.chars().count() as u64));
        chars
    }
}

/// Shared decision evidence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DecisionInput {
    /// Plain text evidence.
    Text(String),
    /// Ordered messages, tool calls and tool outputs.
    Messages(Vec<DecisionInputItem>),
}

/// One native conversation item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DecisionInputItem {
    /// A message with role-specific content.
    Message(DecisionMessage),
    /// A tool call or matching output, used as evidence, never executed.
    Tool(DecisionToolItem),
}

/// Roles admitted by native Decisions input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionRole {
    /// User-supplied evidence.
    User,
    /// Application instructions.
    Developer,
    /// System instructions, treated as developer instructions upstream.
    System,
    /// Previous model output.
    Assistant,
}

/// Optional assistant message phase.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionPhase {
    /// Intermediate assistant commentary.
    Commentary,
    /// Final assistant answer.
    FinalAnswer,
}

/// Optional tool item status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionToolStatus {
    /// Call in progress.
    InProgress,
    /// Completed call.
    Completed,
    /// Incomplete call.
    Incomplete,
}

/// Native tool history. These entries are evidence, not requests to execute tools.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum DecisionToolItem {
    /// Historical function call.
    FunctionCall {
        /// Matching output identity.
        call_id: String,
        /// Function name.
        name: String,
        /// Serialized call arguments.
        arguments: String,
        /// Optional native item identity.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_nullable"
        )]
        id: Option<Option<String>>,
        /// Optional function namespace.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_nullable"
        )]
        namespace: Option<Option<String>>,
        /// Optional call status.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_nullable"
        )]
        status: Option<Option<DecisionToolStatus>>,
    },
    /// Evidence returned by a function call.
    FunctionCallOutput {
        /// Identity of the preceding function call.
        call_id: String,
        /// Text and image evidence.
        output: DecisionContent,
        /// Optional native item identity.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_nullable"
        )]
        id: Option<Option<String>>,
        /// Optional output status.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_nullable"
        )]
        status: Option<Option<DecisionToolStatus>>,
    },
    /// Historical custom tool call.
    CustomToolCall {
        /// Matching output identity.
        call_id: String,
        /// Tool name.
        name: String,
        /// Custom tool input.
        input: String,
        /// Optional native item identity.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_nullable"
        )]
        id: Option<Option<String>>,
        /// Optional tool namespace.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_nullable"
        )]
        namespace: Option<Option<String>>,
        /// Optional call status.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_nullable"
        )]
        status: Option<Option<DecisionToolStatus>>,
    },
    /// Evidence returned by a custom tool call.
    CustomToolCallOutput {
        /// Identity of the preceding custom tool call.
        call_id: String,
        /// Text and image evidence.
        output: DecisionContent,
        /// Optional native item identity.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_nullable"
        )]
        id: Option<Option<String>>,
        /// Optional output status.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_nullable"
        )]
        status: Option<Option<DecisionToolStatus>>,
    },
}

/// Optional native input message discriminator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionMessageType {
    /// An evidence message.
    Message,
}

/// A native evidence message, validated according to its role.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionMessage {
    /// Native role.
    pub role: DecisionRole,
    /// Optional native discriminator.
    #[serde(
        default,
        rename = "type",
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_nonnull"
    )]
    pub message_type: Option<DecisionMessageType>,
    /// Ordered evidence content.
    pub content: DecisionContent,
    /// Assistant phase; invalid on other roles.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_nullable"
    )]
    pub phase: Option<Option<DecisionPhase>>,
}

/// Text or ordered native content parts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DecisionContent {
    /// Plain text.
    Text(String),
    /// Ordered parts; allowed variants depend on the containing role or field.
    Parts(Vec<DecisionInputPart>),
}

impl From<String> for DecisionContent {
    fn from(text: String) -> Self {
        Self::Text(text)
    }
}

impl From<&str> for DecisionContent {
    fn from(text: &str) -> Self {
        Self::Text(text.into())
    }
}

impl DecisionContent {
    /// Visit model-visible text, including compact JSON evidence.
    pub fn visit_text(&self, visitor: &mut impl FnMut(&str)) {
        match self {
            Self::Text(text) => visitor(text),
            Self::Parts(parts) => {
                for part in parts {
                    match part {
                        DecisionInputPart::InputText { text, .. }
                        | DecisionInputPart::OutputText { text } => visitor(text),
                        DecisionInputPart::Refusal { refusal } => visitor(refusal),
                        DecisionInputPart::InputJson { data } => visitor(data.get()),
                        DecisionInputPart::InputImage { .. } => {}
                    }
                }
            }
        }
    }

    fn image_count(&self) -> u64 {
        match self {
            Self::Text(_) => 0,
            Self::Parts(parts) => parts
                .iter()
                .filter(|part| matches!(part, DecisionInputPart::InputImage { .. }))
                .count() as u64,
        }
    }
}

/// Native Decisions image detail choices.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecisionImageDetail {
    /// Low-detail processing.
    Low,
    /// High-detail processing.
    High,
    /// Provider-selected detail.
    Auto,
    /// Original image detail.
    Original,
}

/// A native content part, with allowed variants checked by its containing field.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum DecisionInputPart {
    /// Text evidence.
    InputText {
        /// Evidence text.
        text: String,
        /// Optional explicit boundary, only in shared input.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_nullable"
        )]
        prompt_cache_breakpoint: Option<Option<DecisionCacheBreakpoint>>,
    },
    /// An inline base64 data URL or an HTTP(S) image URL, fetched by the provider.
    InputImage {
        /// Native data URL.
        image_url: String,
        /// Optional native image detail.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_nullable"
        )]
        detail: Option<Option<DecisionImageDetail>>,
        /// Optional explicit boundary, only in shared input.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_nullable"
        )]
        prompt_cache_breakpoint: Option<Option<DecisionCacheBreakpoint>>,
    },
    /// Structured evidence, an object or an array of objects.
    InputJson {
        /// Compact JSON, bounded before dispatch.
        #[serde(deserialize_with = "json::deserialize_data")]
        data: json::JsonData,
    },
    /// Historical assistant text.
    OutputText {
        /// Previous output.
        text: String,
    },
    /// Historical assistant refusal.
    Refusal {
        /// Previous refusal.
        refusal: String,
    },
}

/// A typed category value; boolean true differs from string "true".
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(untagged)]
pub enum DecisionChoiceValue {
    /// String category.
    String(String),
    /// Boolean category.
    Boolean(bool),
}

/// One supplied choice and its optional meaning.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionChoice {
    /// Typed category value.
    pub value: DecisionChoiceValue,
    /// Optional criteria for this choice.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_nonnull"
    )]
    pub description: Option<String>,
}

/// One ordered rubric level, whose index starts at zero.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionLevel {
    /// Native level label.
    pub label: String,
    /// Optional criteria for this level.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present_nonnull"
    )]
    pub description: Option<String>,
}

/// A predicate, category choice or ordered score question.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum DecisionQuestion {
    /// Estimate whether a statement holds.
    Predicate {
        /// Question instructions.
        instructions: DecisionContent,
        /// Optional answer identity; position remains authoritative.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_nonnull"
        )]
        name: Option<String>,
    },
    /// Choose one supplied typed value.
    Choice {
        /// Question instructions.
        instructions: DecisionContent,
        /// Supplied categories, in native order.
        choices: Vec<DecisionChoice>,
        /// Optional answer identity.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_nonnull"
        )]
        name: Option<String>,
    },
    /// Evaluate an ordered rubric.
    Score {
        /// Question instructions.
        instructions: DecisionContent,
        /// Supplied rubric levels, lowest first.
        levels: Vec<DecisionLevel>,
        /// Optional answer identity.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "present_nonnull"
        )]
        name: Option<String>,
    },
}

impl DecisionQuestion {
    /// Caller-supplied name, without replacing positional identity.
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Predicate { name, .. } | Self::Choice { name, .. } | Self::Score { name, .. } => {
                name.as_deref()
            }
        }
    }

    /// Instructions defining this question's criteria.
    pub fn instructions(&self) -> &DecisionContent {
        match self {
            Self::Predicate { instructions, .. }
            | Self::Choice { instructions, .. }
            | Self::Score { instructions, .. } => instructions,
        }
    }
}

/// A native per-choice probability.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DecisionChoiceProbability {
    /// Supplied typed choice value.
    pub value: DecisionChoiceValue,
    /// Provider estimate in [0, 1].
    pub probability: f64,
    /// Same-wire additive fields, retained without interpretation.
    #[serde(default, flatten)]
    pub extensions: BTreeMap<String, serde_json::Value>,
}

/// A native per-level probability.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct DecisionScoreProbability {
    /// Zero-based rubric level index.
    pub value: u32,
    /// Supplied level label.
    pub label: String,
    /// Provider estimate in [0, 1].
    pub probability: f64,
    /// Same-wire additive fields.
    #[serde(default, flatten)]
    pub extensions: BTreeMap<String, serde_json::Value>,
}

/// One ordered typed answer or refusal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DecisionAnswer {
    /// Estimated predicate probability.
    Predicate {
        /// Echoed question name, or null when unnamed.
        name: Option<String>,
        /// Estimated probability in [0, 1].
        probability: f64,
        /// Same-wire additive fields.
        #[serde(default, flatten)]
        extensions: BTreeMap<String, serde_json::Value>,
    },
    /// Selected category and its distribution.
    Choice {
        /// Echoed question name.
        name: Option<String>,
        /// Selected supplied typed value.
        choice: DecisionChoiceValue,
        /// Native probability distribution.
        probabilities: Vec<DecisionChoiceProbability>,
        /// Provider confidence; it is not an application accuracy measurement.
        confidence: f64,
        /// Same-wire additive fields.
        #[serde(default, flatten)]
        extensions: BTreeMap<String, serde_json::Value>,
    },
    /// Probability-weighted rubric level index.
    Score {
        /// Echoed question name.
        name: Option<String>,
        /// Native weighted score, without rounding.
        score: f64,
        /// Native per-level distribution.
        probabilities: Vec<DecisionScoreProbability>,
        /// Provider confidence, preserved independently of the distribution.
        confidence: f64,
        /// Same-wire additive fields.
        #[serde(default, flatten)]
        extensions: BTreeMap<String, serde_json::Value>,
    },
    /// This question was declined; other answers may still succeed.
    Refusal {
        /// Echoed question name.
        name: Option<String>,
        /// Same-wire additive fields.
        #[serde(default, flatten)]
        extensions: BTreeMap<String, serde_json::Value>,
    },
}

impl DecisionAnswer {
    /// Echoed name, retaining positional answer correspondence.
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Predicate { name, .. }
            | Self::Choice { name, .. }
            | Self::Score { name, .. }
            | Self::Refusal { name, .. } => name.as_deref(),
        }
    }
}

/// A complete decision result, without generative content or finish reasons.
#[derive(Debug, Clone, PartialEq)]
pub struct DecisionResult {
    /// Actual provider-reported model.
    pub model: String,
    /// Answers in request order.
    pub answers: Vec<DecisionAnswer>,
    /// Validated canonical usage, retaining the native usage object.
    pub usage: Usage,
    /// Same-wire additive envelope fields.
    pub extensions: BTreeMap<String, serde_json::Value>,
}

/// Evidence retained when a complete provider response fails validation.
#[derive(Clone)]
pub struct DecisionResponseFailure {
    /// Content-free structural diagnostic.
    pub message: String,
    /// Independently validated usage, even when answers are malformed.
    pub usage: Option<Box<Usage>>,
}

impl fmt::Display for DecisionResponseFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl fmt::Debug for DecisionResponseFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecisionResponseFailure")
            .field("message", &self.message)
            .field("usage_available", &self.usage.is_some())
            .finish()
    }
}

fn present_nullable<'de, D, T>(deserializer: D) -> std::result::Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

fn present_nonnull<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}
