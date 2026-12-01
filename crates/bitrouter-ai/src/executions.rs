//! Wire types for caller-addressed model executions.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;

pub mod deployment;
pub mod lifecycle;

macro_rules! strict_strings {
    ($name:ident, $($wire:pat => $variant:ident),+ $(,)?) => {
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                match String::deserialize(d)?.as_str() {
                    $($wire => Ok(Self::$variant),)+
                    _ => Err(serde::de::Error::custom(concat!("unknown execution ", stringify!($name)))),
                }
            }
        }
    };
}

/// The exact version implemented by these wire types.
pub const SPEC_VERSION: &str = "executions/1.0.0-beta.1";
/// HTTP collection, relative to the service prefix.
pub const PATH: &str = "v1beta/executions";

/// The supported wire version. Other beta versions fail deserialization.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub enum Version {
    /// Initial caller-addressed wire contract.
    #[default]
    #[serde(rename = "executions/1.0.0-beta.1")]
    Beta1,
}

strict_strings!(Version, SPEC_VERSION => Beta1);

/// Test whether an ID can be sent as one literal path segment.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id.as_bytes()[0].is_ascii_alphanumeric()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// Selects the native request and response format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Protocol {
    /// OpenAI Chat Completions.
    ChatCompletions,
    /// OpenAI Responses.
    Responses,
    /// Anthropic Messages.
    Messages,
}

strict_strings!(Protocol, "chat_completions" => ChatCompletions, "responses" => Responses, "messages" => Messages);

/// First submission of a caller-addressed execution.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Submission {
    /// Exact wire version.
    pub spec_version: Version,
    /// Immutable routing selection, when supplied.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub routing: Option<Routing>,
    /// First-admission limits.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub limits: Option<Limits>,
    /// The native request and its protocol.
    pub input: Input,
}

/// A native model request.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    /// Native API family.
    pub protocol: Protocol,
    /// The native request object.
    pub body: NativeObject,
}

redacted_contract_debug!(Submission, Input, Output);

/// Native JSON held in its original form, including decimal tokens and field spelling.
#[derive(Clone, Serialize)]
#[serde(transparent)]
pub struct NativeObject(Box<RawValue>);

impl NativeObject {
    /// The original JSON object.
    pub fn as_json(&self) -> &str {
        self.0.get()
    }

    fn from_raw<E: serde::de::Error>(raw: Box<RawValue>) -> Result<Self, E> {
        if !raw.get().starts_with('{') {
            return Err(E::custom("native execution payload must be a JSON object"));
        }
        Ok(Self(raw))
    }
}

impl<'de> Deserialize<'de> for NativeObject {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Self::from_raw(Box::<RawValue>::deserialize(d)?)
    }
}

redacted_contract_debug!(NativeObject);

/// A caller's revision-pinned routing selection.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Routing {
    /// Execute under an authorized immutable policy revision.
    Policy {
        /// Opaque policy revision.
        policy: String,
    },
    /// Attempt only these authorized immutable deployments, in order.
    Targets {
        /// Opaque deployment revisions.
        targets: Vec<String>,
    },
}

/// Limits sent with the submission.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    /// Exclusive first-admission deadline in UTC.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub accept_before: Option<String>,
}

/// Atomically fence the original execution ID against first admission.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FenceRequest {
    /// Exact wire version.
    pub spec_version: Version,
}

/// Execution state, including states before receipt issuance.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Durably admitted.
    Accepted,
    /// Upstream work may be in progress.
    Running,
    /// A fence prevented first admission.
    Fenced,
    /// Generation succeeded.
    Succeeded,
    /// Generation failed.
    Failed,
    /// Generation was cancelled.
    Cancelled,
    /// Upstream disposition is unknown.
    Unknown,
}

strict_strings!(State, "accepted" => Accepted, "running" => Running, "fenced" => Fenced, "succeeded" => Succeeded, "failed" => Failed, "cancelled" => Cancelled, "unknown" => Unknown);

/// Durable generation or attempt outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Generation succeeded.
    Succeeded,
    /// Generation failed.
    Failed,
    /// Generation was cancelled.
    Cancelled,
    /// Upstream disposition is unknown.
    Unknown,
}

strict_strings!(Outcome, "succeeded" => Succeeded, "failed" => Failed, "cancelled" => Cancelled, "unknown" => Unknown);

impl From<Outcome> for State {
    fn from(outcome: Outcome) -> Self {
        match outcome {
            Outcome::Succeeded => Self::Succeeded,
            Outcome::Failed => Self::Failed,
            Outcome::Cancelled => Self::Cancelled,
            Outcome::Unknown => Self::Unknown,
        }
    }
}

/// Current state read by the original ID.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct View {
    /// Stored wire version.
    pub spec_version: Version,
    /// Caller's execution ID.
    pub execution_id: String,
    /// Latest visible execution state.
    pub state: State,
    /// Latest committed receipt for terminal work.
    #[serde(deserialize_with = "nullable")]
    pub receipt: Option<Receipt>,
}

impl View {
    /// Check the identity and the relationship between current state and receipt.
    pub fn matches(&self, id: &str) -> bool {
        self.execution_id == id
            && match &self.receipt {
                Some(receipt) => self.state == State::from(receipt.state) && receipt.matches(id),
                None => matches!(self.state, State::Accepted | State::Running | State::Fenced),
            }
    }
}

/// Immutable terminal facts for an execution revision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    /// Stored wire version.
    pub spec_version: Version,
    /// Caller's execution ID.
    pub execution_id: String,
    /// Positive monotonic revision for this execution.
    #[serde(deserialize_with = "crate::tenancy::number::full_integer")]
    pub revision: u64,
    /// Terminal outcome or uncertainty.
    pub state: Outcome,
    /// Actual upstream attempts in send order.
    pub attempts: Vec<Attempt>,
}

impl Receipt {
    /// Check execution identity and intrinsic receipt invariants.
    pub fn matches(&self, id: &str) -> bool {
        let mut attempts = std::collections::HashSet::new();
        self.execution_id == id
            && self.revision > 0
            && self.attempts.iter().all(|attempt| {
                !attempt.attempt_id.is_empty()
                    && !attempt.deployment.is_empty()
                    && attempts.insert(attempt.attempt_id.as_str())
            })
            && (self.state != Outcome::Succeeded
                || self
                    .attempts
                    .iter()
                    .any(|attempt| attempt.outcome == Outcome::Succeeded))
    }
}

/// Observed upstream work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attempt {
    /// Unique within this execution.
    pub attempt_id: String,
    /// Immutable deployment revision actually contacted.
    pub deployment: String,
    /// Observed outcome.
    pub outcome: Outcome,
    /// Qualified usage, if any.
    #[serde(deserialize_with = "nullable")]
    pub usage: Option<Usage>,
}

/// Source of qualified usage counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageSource {
    /// Reported by the selected provider.
    Provider,
    /// Independently measured.
    Measured,
}

strict_strings!(UsageSource, "provider" => Provider, "measured" => Measured);

/// Disjoint input buckets and output usage. Null denotes unavailable evidence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Usage {
    /// Metering provenance.
    pub source: UsageSource,
    /// Input tokens excluding cache reads.
    #[serde(deserialize_with = "crate::tenancy::number::nullable_full_integer")]
    pub uncached_input_tokens: Option<u64>,
    /// Input tokens read from the prompt cache.
    #[serde(deserialize_with = "crate::tenancy::number::nullable_full_integer")]
    pub cached_input_tokens: Option<u64>,
    /// Output tokens.
    #[serde(deserialize_with = "crate::tenancy::number::nullable_full_integer")]
    pub output_tokens: Option<u64>,
}

/// The value used to mark the actual native terminal output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Terminal;

impl Serialize for Terminal {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bool(true)
    }
}

impl<'de> Deserialize<'de> for Terminal {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        if bool::deserialize(deserializer)? {
            Ok(Self)
        } else {
            Err(serde::de::Error::custom(
                "terminal must be true when present",
            ))
        }
    }
}

/// A native payload inside the outer SSE stream.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    /// Native event name, where present.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub event: Option<String>,
    /// Native event ID, where present.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub id: Option<String>,
    /// Native JSON or Chat's sentinel.
    pub data: OutputData,
    /// Present on the final native event or the one complete JSON body.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub terminal: Option<Terminal>,
}

impl Output {
    /// Validate the native frame shape and terminal marker for the selected protocol.
    pub fn valid_for(&self, protocol: Protocol, stream: bool) -> bool {
        if self
            .event
            .as_deref()
            .is_some_and(|event| event.contains(['\r', '\n']))
            || self
                .id
                .as_deref()
                .is_some_and(|id| id.contains(['\0', '\r', '\n']))
        {
            return false;
        }
        if !stream {
            return self.event.is_none()
                && self.id.is_none()
                && self.terminal.is_some()
                && matches!(self.data, OutputData::Json(_));
        }
        let terminal = match (&self.data, protocol) {
            (OutputData::Sentinel(_), Protocol::ChatCompletions) => true,
            (OutputData::Sentinel(_), _) => return false,
            (OutputData::Json(_), Protocol::ChatCompletions) => false,
            (OutputData::Json(data), Protocol::Messages | Protocol::Responses) => {
                #[derive(Deserialize)]
                struct NativeKind<'a> {
                    #[serde(rename = "type")]
                    kind: Option<std::borrow::Cow<'a, str>>,
                    response: Option<NativeResponse<'a>>,
                }

                #[derive(Deserialize)]
                struct NativeResponse<'a> {
                    status: Option<std::borrow::Cow<'a, str>>,
                }
                let Ok(field) = serde_json::from_str::<NativeKind<'_>>(data.as_json()) else {
                    return false;
                };
                let kind = field.kind.as_deref();
                let is_terminal = |value| match protocol {
                    Protocol::Messages => value == "message_stop" || value == "error",
                    Protocol::Responses => matches!(
                        value,
                        "response.completed" | "response.incomplete" | "response.failed" | "error"
                    ),
                    Protocol::ChatCompletions => false,
                };
                let semantic_event = self.event.as_deref().filter(|event| {
                    protocol != Protocol::Responses || !matches!(*event, "" | "message")
                });
                if let (Some(event), Some(kind)) = (semantic_event, kind)
                    && (is_terminal(event) || is_terminal(kind))
                    && event != kind
                {
                    return false;
                }
                let event = semantic_event.or(kind);
                if let (Protocol::Responses, Some(kind)) = (protocol, event)
                    && let Some(status) =
                        kind.strip_prefix("response.").filter(|_| is_terminal(kind))
                    && field
                        .response
                        .as_ref()
                        .and_then(|response| response.status.as_deref())
                        != Some(status)
                {
                    return false;
                }
                event.is_some_and(is_terminal)
            }
        };
        terminal == self.terminal.is_some()
    }
}

/// Payload of one native output event.
#[derive(Clone, Serialize)]
#[serde(untagged)]
pub enum OutputData {
    /// Original JSON object.
    Json(NativeObject),
    /// Native Chat terminator.
    Sentinel(ChatSentinel),
}

impl<'de> Deserialize<'de> for OutputData {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = Box::<RawValue>::deserialize(d)?;
        if raw.get().starts_with('{') {
            return NativeObject::from_raw(raw).map(Self::Json);
        }
        serde_json::from_str(raw.get())
            .map(Self::Sentinel)
            .map_err(serde::de::Error::custom)
    }
}

redacted_contract_debug!(OutputData);

/// The single legal string-valued output payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum ChatSentinel {
    /// Native Chat end-of-stream sentinel.
    #[serde(rename = "[DONE]")]
    Done,
}

strict_strings!(ChatSentinel, "[DONE]" => Done);

/// One page of the optional audit feed.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    /// Stored wire version of the page's receipts.
    pub spec_version: Version,
    /// Published receipt revisions.
    pub items: Vec<Receipt>,
    /// Opaque exclusive continuation cursor.
    pub next_cursor: String,
}

/// A pre-stream service error.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApiError {
    /// Error contract version.
    pub spec_version: Version,
    /// Machine and human error details.
    pub error: ErrorDetail,
}

/// Error details.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorDetail {
    /// Stable machine-readable identifier.
    pub code: String,
    /// Brief human-readable explanation.
    pub message: String,
}

fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(d: D) -> Result<Option<T>, D::Error> {
    Option::<T>::deserialize(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_an_exact_string() {
        for version in [
            r#"{"executions/1.0.0-beta.1":null}"#,
            r#""executions/1.0.0-beta.2""#,
            "null",
        ] {
            assert!(
                serde_json::from_str::<FenceRequest>(&format!(r#"{{"spec_version":{version}}}"#))
                    .is_err()
            );
        }
    }

    #[test]
    fn protocol_objects_keep_original_number_tokens() -> Result<(), serde_json::Error> {
        let raw = r#"{"data":{"rate":9007199254740993.0,"$serde_json::private::Number":"opaque"}}"#;
        let frame: Output = serde_json::from_str(raw)?;
        assert_eq!(serde_json::to_string(&frame)?, raw);
        assert!(serde_json::from_str::<Output>(r#"{"data":{"x":1},"terminal":false}"#).is_err());
        Ok(())
    }

    #[test]
    fn receipt_counts_are_exact_and_required() -> Result<(), serde_json::Error> {
        let usage: Usage = serde_json::from_str(
            r#"{"source":"provider","uncached_input_tokens":1e0,"cached_input_tokens":0.0,"output_tokens":18446744073709551615}"#,
        )?;
        assert_eq!(usage.uncached_input_tokens, Some(1));
        assert_eq!(usage.cached_input_tokens, Some(0));
        assert_eq!(usage.output_tokens, Some(u64::MAX));
        assert!(
            serde_json::from_str::<Usage>(
                r#"{"source":"provider","uncached_input_tokens":null,"output_tokens":0}"#
            )
            .is_err()
        );
        assert!(serde_json::from_str::<Usage>(
            r#"{"source":"provider","uncached_input_tokens":null,"cached_input_tokens":null,"output_tokens":1.00000000000000000001}"#
        ).is_err());
        Ok(())
    }

    #[test]
    fn responses_terminal_status_must_match_its_event() -> Result<(), serde_json::Error> {
        let frame: Output = serde_json::from_str(
            r#"{
            "event":"response.completed",
            "data":{"type":"response.completed","response":{"status":"failed"}},
            "terminal":true
        }"#,
        )?;
        assert!(!frame.valid_for(Protocol::Responses, true));
        let frame: Output = serde_json::from_str(
            r#"{
            "event":"response.failed",
            "data":{"type":"response.failed","response":{"status":"failed"}},
            "terminal":true
        }"#,
        )?;
        assert!(frame.valid_for(Protocol::Responses, true));
        for event in ["", "message"] {
            let frame: Output = serde_json::from_value(serde_json::json!({
                "event": event,
                "data": {"type":"response.completed","response":{"status":"completed"}},
                "terminal": true,
            }))?;
            assert_eq!(frame.event.as_deref(), Some(event));
            assert!(frame.valid_for(Protocol::Responses, true));
        }
        Ok(())
    }
}
