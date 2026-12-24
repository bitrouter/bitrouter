//! Wire types for caller-addressed model executions.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::value::RawValue;

pub mod conversion;
pub mod deployment;
/// Authenticated namespace of the original execution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Owner {
    /// Persistent service installation.
    pub installation_id: crate::tenancy::identity::InstallationId,
    /// Owning tenant.
    pub tenant_id: crate::tenancy::identity::TenantId,
    /// Stable principal, independent of bearer rotation.
    pub principal_id: crate::tenancy::identity::PrincipalId,
}

/// UTC first admission decision on a newly created stream.
pub const ACCEPTED_AT_HEADER: &str = "bitrouter-execution-accepted-at";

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

/// HTTP collection, relative to the service prefix.
pub const PATH: &str = "v1beta/executions";

tagged_beta! {
    /// The exact version implemented by these wire types.
    SPEC_VERSION = "executions/1.0.0-beta.5";
    /// The supported wire version. Other beta versions fail deserialization.
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
    pub enum Version {
        /// Unified execution and evidence contract.
        #[default]
        Beta5
    }
}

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
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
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
    /// Caller constraint intersected with the immutable route's policy.
    #[serde(
        default,
        skip_serializing_if = "conversion::ProtocolPolicy::is_default"
    )]
    pub protocol_policy: conversion::ProtocolPolicy,
    /// Request scoped access to original provider bytes for independent verification.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub source_evidence: bool,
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

/// Ask Core to stop the caller's own running execution and settle it as
/// cancelled, or return the state it already reached.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelRequest {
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
    /// Wire revision of this response projection.
    pub spec_version: Version,
    /// Caller's execution ID.
    pub execution_id: String,
    /// Original authenticated scope.
    pub owner: Owner,
    /// First admission decision, if admitted.
    #[serde(deserialize_with = "nullable")]
    pub accepted_at: Option<String>,
    /// First valid native output observed by Core.
    #[serde(deserialize_with = "nullable")]
    pub first_output_at: Option<String>,
    /// Settled terminal observation.
    #[serde(deserialize_with = "nullable")]
    pub ended_at: Option<String>,
    /// Durable decision preventing first admission.
    #[serde(deserialize_with = "nullable")]
    pub fenced_at: Option<String>,
    /// Latest visible execution state.
    pub state: State,
    /// Latest committed receipt for terminal work.
    #[serde(deserialize_with = "nullable")]
    pub receipt: Option<Receipt>,
}

fn observation_time(value: &str) -> bool {
    use crate::tenancy::identity::Timestamp;
    match value.strip_suffix("+00:00") {
        Some(utc) => Timestamp::try_from(format!("{utc}Z")).is_ok(),
        None => Timestamp::try_from(value).is_ok(),
    }
}

impl View {
    /// Check the identity and the relationship between current state and receipt.
    pub fn matches(&self, id: &str) -> bool {
        self.execution_id == id
            && [
                &self.accepted_at,
                &self.first_output_at,
                &self.ended_at,
                &self.fenced_at,
            ]
            .into_iter()
            .flatten()
            .all(|s| observation_time(s))
            && match &self.receipt {
                Some(receipt) => {
                    self.state == State::from(receipt.state)
                        && receipt.matches(id)
                        && self.owner == receipt.owner
                        && self.accepted_at.as_ref() == Some(&receipt.accepted_at)
                        && self.first_output_at == receipt.first_output_at
                        && self.ended_at == receipt.ended_at
                        && self.fenced_at.is_none()
                }
                None => {
                    self.ended_at.is_none()
                        && match self.state {
                            State::Fenced => {
                                self.fenced_at.is_some()
                                    && self.accepted_at.is_none()
                                    && self.first_output_at.is_none()
                            }
                            State::Accepted | State::Running => {
                                self.accepted_at.is_some() && self.fenced_at.is_none()
                            }
                            _ => false,
                        }
                }
            }
    }
}

/// Immutable terminal facts for an execution revision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    /// Wire revision of this response projection.
    pub spec_version: Version,
    /// Submitted protocol, null for a historical admission with no retained fact.
    #[serde(deserialize_with = "nullable")]
    pub input_protocol: Option<Protocol>,
    /// Caller-format result, null if no historical presentation facts were retained.
    #[serde(deserialize_with = "nullable")]
    pub presentation: Option<conversion::Presentation>,
    /// Caller's execution ID.
    pub execution_id: String,
    /// Original authenticated scope.
    pub owner: Owner,
    /// First admission decision, if admitted.
    pub accepted_at: String,
    /// First valid native output observed by Core.
    #[serde(deserialize_with = "nullable")]
    pub first_output_at: Option<String>,
    /// Settled terminal observation.
    #[serde(deserialize_with = "nullable")]
    pub ended_at: Option<String>,
    /// Output statistics when recorded. Missing measurements stay unknown.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub output: Option<OutputProgress>,
    /// Qualified failure evidence when recorded.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub failure: Option<FailureObservation>,
    /// Positive monotonic revision for this execution.
    #[serde(deserialize_with = "crate::tenancy::number::full_integer")]
    pub revision: u64,
    /// Terminal outcome or uncertainty.
    pub state: Outcome,
    /// Actual upstream attempts in send order.
    pub attempts: Vec<Attempt>,
}

impl From<Receipt> for View {
    fn from(receipt: Receipt) -> Self {
        Self {
            spec_version: receipt.spec_version,
            owner: receipt.owner.clone(),
            execution_id: receipt.execution_id.clone(),
            state: receipt.state.into(),
            accepted_at: Some(receipt.accepted_at.clone()),
            first_output_at: receipt.first_output_at.clone(),
            ended_at: receipt.ended_at.clone(),
            fenced_at: None,
            receipt: Some(receipt),
        }
    }
}

impl Receipt {
    /// Check execution identity and intrinsic receipt invariants.
    pub fn matches(&self, id: &str) -> bool {
        let mut attempts = std::collections::HashSet::new();
        self.execution_id == id
            && self.revision > 0
            && self.presentation.as_ref().is_none_or(|presentation| {
                self.input_protocol == Some(presentation.protocol)
                    && (self.state != Outcome::Succeeded
                        || presentation.state == conversion::PresentationState::Completed)
                    && presentation.error.as_ref().is_none_or(|error| {
                        presentation.state == conversion::PresentationState::Failed
                            && matches!(
                                error.stage,
                                conversion::Stage::RequestConversion
                                    | conversion::Stage::ResponseConversion
                            )
                            && error.valid()
                            && error
                                .attempt_id
                                .as_ref()
                                .is_none_or(|id| self.attempts.iter().any(|a| &a.attempt_id == id))
                    })
            })
            && observation_time(&self.accepted_at)
            && self.first_output_at.as_deref().is_none_or(observation_time)
            && self.ended_at.as_deref().is_none_or(observation_time)
            && (self.ended_at.is_some() == (self.state != Outcome::Unknown))
            && self.output.as_ref().is_none_or(|out| {
                out.last_output_at.as_deref().is_none_or(observation_time)
                    && (out.events > 0) == out.last_output_at.is_some()
                    && (out.events > 0) == self.first_output_at.is_some()
                    && (out.events > 0 || out.bytes == 0)
            })
            && self.failure.as_ref().is_none_or(|failure| {
                observation_time(&failure.observed_at)
                    && failure.upstream_status.is_none_or(|status| {
                        (100..=599).contains(&status) && failure.attempt_id.is_some()
                    })
                    && failure.progress_floor_secs.is_none_or(|seconds| {
                        seconds > 0 && failure.class == FailureClass::UpstreamStall
                    })
                    && matches!(self.state, Outcome::Failed | Outcome::Cancelled)
                    && failure.attempt_id.as_ref().is_none_or(|a| {
                        self.attempts.iter().any(|attempt| &attempt.attempt_id == a)
                    })
                    && (failure.attempt_id.is_some()
                        || matches!(
                            failure.class,
                            FailureClass::PlatformFault
                                | FailureClass::RequestRejected
                                | FailureClass::CallerCancelled
                        ))
            })
            && self.attempts.iter().all(|attempt| {
                !attempt.attempt_id.is_empty()
                    && !attempt.deployment.is_empty()
                    && attempts.insert(attempt.attempt_id.as_str())
                    && attempt.finish_matches()
                    && attempt.upstream_error.as_ref().is_none_or(|error| {
                        error.stage == conversion::Stage::Upstream
                            && error.valid()
                            && error.attempt_id.as_ref() == Some(&attempt.attempt_id)
                            && attempt.outcome != Outcome::Succeeded
                    })
                    && attempt
                        .source_evidence
                        .as_ref()
                        .is_none_or(conversion::SourceDigest::valid)
                    && attempt.usage.as_ref().is_none_or(Usage::counts_match)
            })
            && (self.state != Outcome::Succeeded
                || self
                    .attempts
                    .iter()
                    .any(|attempt| attempt.outcome == Outcome::Succeeded))
    }
}

/// Aggregate valid native output observed by Core.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputProgress {
    /// Number of native data events.
    #[serde(deserialize_with = "crate::tenancy::number::full_integer")]
    pub events: u64,
    /// Total UTF-8 bytes of native data.
    #[serde(deserialize_with = "crate::tenancy::number::full_integer")]
    pub bytes: u64,
    /// Last observation, absent for measured zero output.
    #[serde(deserialize_with = "nullable")]
    pub last_output_at: Option<String>,
}

/// Evidence about a classified failure. The class identifies the responsible party.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FailureObservation {
    /// Cause observed by Core.
    pub class: FailureClass,
    /// Attempt to which this observation applies, if any.
    #[serde(deserialize_with = "nullable")]
    pub attempt_id: Option<String>,
    /// Observed upstream HTTP status, including a success status with a native error.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub upstream_status: Option<u16>,
    /// Effective idle threshold when a progress-floor expiry was observed.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub progress_floor_secs: Option<u64>,
    /// UTC RFC 3339 time of observation.
    pub observed_at: String,
}

/// Closed classification of execution failures.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    /// Upstream reported an error.
    UpstreamError,
    /// Upstream disconnected before the native terminal.
    UpstreamDisconnect,
    /// Upstream transport timed out.
    UpstreamTimeout,
    /// Upstream stopped producing valid output.
    UpstreamStall,
    /// The request was rejected locally or by an upstream.
    RequestRejected,
    /// Caller cancelled execution.
    CallerCancelled,
    /// Execution failed locally.
    PlatformFault,
}

strict_strings!(FailureClass,
    "upstream_error" => UpstreamError, "upstream_disconnect" => UpstreamDisconnect,
    "upstream_timeout" => UpstreamTimeout, "upstream_stall" => UpstreamStall,
    "request_rejected" => RequestRejected, "caller_cancelled" => CallerCancelled, "platform_fault" => PlatformFault);

/// Observed upstream work.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Attempt {
    /// Unique within this execution.
    pub attempt_id: String,
    /// Immutable deployment revision actually contacted.
    pub deployment: String,
    /// Native protocol of the observed deployment. Historical rows can lack it.
    #[serde(default)]
    pub target_protocol: Option<Protocol>,
    /// Verified failure of this provider attempt.
    #[serde(default)]
    pub upstream_error: Option<conversion::Diagnostic>,
    /// Original source byte facts for an authorized, opted-in capture.
    #[serde(default)]
    pub source_evidence: Option<conversion::SourceDigest>,
    /// Observed outcome.
    pub outcome: Outcome,
    /// Qualified usage, if any.
    #[serde(deserialize_with = "nullable")]
    pub usage: Option<Usage>,
    /// Provider finish committed with this attempt's validated terminal, or
    /// null when none was observed. Always written; a record retained before
    /// finish capture reads as null.
    #[serde(default, deserialize_with = "nullable")]
    pub finish_reason: Option<FinishReason>,
}

impl Attempt {
    /// An error finish is a failed terminal; a cancelled or unknown attempt
    /// observed no terminal.
    fn finish_matches(&self) -> bool {
        match self.finish_reason {
            None => true,
            Some(FinishReason::Error) => self.outcome == Outcome::Failed,
            Some(_) => matches!(self.outcome, Outcome::Succeeded | Outcome::Failed),
        }
    }
}

/// A provider's finish reason, normalized to a closed set. Provider strings
/// and error text are never carried.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    /// Natural completion or a stop sequence.
    Stop,
    /// The output token limit was reached.
    Length,
    /// The model requested tool calls.
    ToolCalls,
    /// Output was withheld or stopped by a content policy.
    ContentFilter,
    /// The provider reported a terminal error.
    Error,
    /// Any other provider reason.
    Other,
}

strict_strings!(FinishReason, "stop" => Stop, "length" => Length, "tool_calls" => ToolCalls, "content_filter" => ContentFilter, "error" => Error, "other" => Other);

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

/// Disjoint input buckets and output usage, with the provider's reported
/// subsets and add-on quantities. Null denotes unavailable evidence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Usage {
    /// Metering provenance.
    pub source: UsageSource,
    /// All input tokens: the sum of the two input buckets when both are known,
    /// and still reported when the provider gave no cache split.
    #[serde(deserialize_with = "crate::tenancy::number::nullable_full_integer")]
    pub input_tokens: Option<u64>,
    /// Input tokens excluding cache reads, including cache writes.
    #[serde(deserialize_with = "crate::tenancy::number::nullable_full_integer")]
    pub uncached_input_tokens: Option<u64>,
    /// Input tokens read from the prompt cache.
    #[serde(deserialize_with = "crate::tenancy::number::nullable_full_integer")]
    pub cached_input_tokens: Option<u64>,
    /// The part of `uncached_input_tokens` written to the prompt cache.
    #[serde(deserialize_with = "crate::tenancy::number::nullable_full_integer")]
    pub cache_write_tokens: Option<u64>,
    /// Output tokens, including reasoning.
    #[serde(deserialize_with = "crate::tenancy::number::nullable_full_integer")]
    pub output_tokens: Option<u64>,
    /// The part of `output_tokens` spent on reasoning.
    #[serde(deserialize_with = "crate::tenancy::number::nullable_full_integer")]
    pub reasoning_tokens: Option<u64>,
    /// Provider-executed web search requests.
    #[serde(deserialize_with = "crate::tenancy::number::nullable_full_integer")]
    pub web_search_requests: Option<u64>,
    /// Audio and image input tokens, part of the input total.
    #[serde(deserialize_with = "crate::tenancy::number::nullable_full_integer")]
    pub media_input_tokens: Option<u64>,
    /// Audio and image output tokens, part of `output_tokens`.
    #[serde(deserialize_with = "crate::tenancy::number::nullable_full_integer")]
    pub media_output_tokens: Option<u64>,
}

impl Usage {
    /// A known input split sums to the input total, and a reported subset never
    /// exceeds its reported total.
    fn counts_match(&self) -> bool {
        let within = |part: Option<u64>, total: Option<u64>| {
            part.zip(total).is_none_or(|(part, total)| part <= total)
        };
        let input = self.input_tokens;
        // A known split sums to the total. An unknown split has both buckets
        // null; Core never reports one bucket without the other.
        let split = match (self.uncached_input_tokens, self.cached_input_tokens) {
            (Some(uncached), Some(cached)) => {
                input.is_some() && uncached.checked_add(cached) == input
            }
            (None, None) => true,
            _ => false,
        };
        split
            && within(self.cache_write_tokens, self.uncached_input_tokens)
            && within(self.cache_write_tokens, input)
            && within(self.reasoning_tokens, self.output_tokens)
            && within(self.media_input_tokens, input)
            && within(self.media_output_tokens, self.output_tokens)
    }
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
    /// Validate a caller-visible model frame. Native failure payloads belong in
    /// a classified execution error even when the upstream sent HTTP 200.
    pub fn valid_for(&self, protocol: Protocol, stream: bool) -> bool {
        if !self.valid_native_for(protocol, stream) {
            return false;
        }
        let OutputData::Json(body) = &self.data else {
            return true;
        };
        #[derive(Deserialize)]
        struct Chat<'a> {
            #[serde(borrow)]
            error: Option<&'a RawValue>,
            #[serde(default)]
            choices: Vec<Choice>,
        }
        #[derive(Deserialize)]
        struct Choice {
            finish_reason: Option<String>,
        }
        #[derive(Deserialize)]
        struct Message<'a> {
            #[serde(borrow)]
            error: Option<&'a RawValue>,
            #[serde(rename = "type")]
            kind: Option<String>,
        }
        #[derive(Deserialize)]
        struct Responses<'a> {
            #[serde(borrow)]
            error: Option<&'a RawValue>,
            #[serde(rename = "type")]
            kind: Option<String>,
            status: Option<String>,
            response: Option<ResponseStatus>,
        }
        #[derive(Deserialize)]
        struct ResponseStatus {
            status: Option<String>,
        }
        match protocol {
            Protocol::ChatCompletions => {
                self.event.as_deref() != Some("error")
                    && serde_json::from_str::<Chat<'_>>(body.as_json()).is_ok_and(|v| {
                        v.error.is_none()
                            && v.choices
                                .iter()
                                .all(|c| c.finish_reason.as_deref() != Some("error"))
                    })
            }
            Protocol::Messages => {
                self.event.as_deref() != Some("error")
                    && serde_json::from_str::<Message<'_>>(body.as_json())
                        .is_ok_and(|v| v.error.is_none() && v.kind.as_deref() != Some("error"))
            }
            Protocol::Responses => {
                !matches!(self.event.as_deref(), Some("error" | "response.failed"))
                    && serde_json::from_str::<Responses<'_>>(body.as_json()).is_ok_and(|v| {
                        v.error.is_none()
                            && !matches!(v.kind.as_deref(), Some("error" | "response.failed"))
                            && v.status.as_deref() != Some("failed")
                            && v.response.and_then(|r| r.status).as_deref() != Some("failed")
                    })
            }
        }
    }

    /// Validate the original protocol framing, including native error terminals,
    /// when observing the upstream. This does not classify the provider outcome.
    pub fn valid_native_for(&self, protocol: Protocol, stream: bool) -> bool {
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
    /// Wire revision of the projected page and receipts.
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

/// Structured details shared by admission errors, stream failures and receipts.
pub type ErrorDetail = conversion::Diagnostic;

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
    fn attempts_carry_a_closed_finish_bound_to_their_outcome() -> Result<(), serde_json::Error> {
        use serde_json::json;
        let at = "2026-01-01T00:00:00Z";
        let receipt = |outcome: &str, finish: serde_json::Value| {
            let attempt = json!({"attempt_id":"a","deployment":"d","outcome":outcome,"usage":null,"finish_reason":finish});
            serde_json::from_value::<Receipt>(json!({
                "spec_version": SPEC_VERSION, "execution_id": "ex", "state": "failed",
                "input_protocol": null, "presentation": null, "revision": 1, "owner": {"installation_id":"i","tenant_id":"t","principal_id":"p"},
                "accepted_at": at, "first_output_at": null, "ended_at": at,
                "attempts": [attempt]
            }))
        };
        let failed = receipt("failed", json!("error"))?;
        assert!(failed.matches("ex"));
        assert_eq!(failed.attempts[0].finish_reason, Some(FinishReason::Error));
        assert!(serde_json::to_string(&failed)?.contains(r#""finish_reason":"error""#));
        // Always written, null when unobserved.
        let unobserved = receipt("failed", json!(null))?;
        assert!(unobserved.matches("ex"));
        assert!(serde_json::to_string(&unobserved)?.contains(r#""finish_reason":null"#));
        // Provider strings never cross the closed set.
        assert!(receipt("failed", json!("end_turn")).is_err());
        // An error finish is a failed terminal; an unknown attempt observed none.
        assert!(!receipt("succeeded", json!("error"))?.matches("ex"));
        assert!(!receipt("unknown", json!("stop"))?.matches("ex"));
        Ok(())
    }

    #[test]
    fn historical_receipts_and_optional_observations_keep_distinct_meanings()
    -> Result<(), serde_json::Error> {
        use serde_json::json;
        let at = "2026-01-01T00:00:00Z";
        let mut wire = json!({
            "spec_version": SPEC_VERSION, "execution_id": "ex", "state":"failed", "revision": 1, "input_protocol":null, "presentation":null,
            "owner":{"installation_id":"i","tenant_id":"t","principal_id":"p"},
            "accepted_at":at,"first_output_at":null,"ended_at":at,
            "attempts":[{"attempt_id":"a","deployment":"d","outcome":"failed","usage":null}]
        });
        let receipt: Receipt = serde_json::from_value(wire.clone())?;
        assert!(receipt.matches("ex") && receipt.output.is_none() && receipt.failure.is_none());
        let mut view = View::from(receipt);
        assert!(view.matches("ex"));
        view.ended_at = None;
        assert!(!view.matches("ex"));
        wire["output"] = json!({"events":0,"bytes":0,"last_output_at":null});
        wire["failure"] = json!({"attempt_id":"a","class":"upstream_stall","observed_at":at,"progress_floor_secs":3,"upstream_status":200});
        let valid = |wire| -> Result<bool, serde_json::Error> {
            Ok(serde_json::from_value::<Receipt>(wire)?.matches("ex"))
        };
        assert!(valid(wire.clone())?);
        for (field, value) in [
            ("attempt_id", json!("other")),
            ("observed_at", json!("future")),
            ("upstream_status", json!(99)),
            ("progress_floor_secs", json!(0)),
        ] {
            let mut wrong = wire.clone();
            wrong["failure"][field] = value;
            assert!(!valid(wrong)?);
        }
        wire["output"] = json!(null);
        assert!(serde_json::from_value::<Receipt>(wire).is_err());
        Ok(())
    }

    #[test]
    fn version_is_an_exact_string() {
        for version in [
            r#"{"executions/1.0.0-beta.3":null}"#,
            r#""executions/1.0.0-beta.6""#,
            r#""executions/1.0.0-beta.4""#,
            r#""executions/1.0.0-beta.3""#,
            r#""executions/1.0.0-beta.2""#,
            r#""executions/1.0.0-beta.1""#,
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
            r#"{"source":"provider","input_tokens":1,"uncached_input_tokens":1e0,"cached_input_tokens":0.0,"cache_write_tokens":1,"output_tokens":18446744073709551615,"reasoning_tokens":null,"web_search_requests":0,"media_input_tokens":null,"media_output_tokens":null}"#,
        )?;
        assert_eq!(usage.input_tokens, Some(1));
        assert_eq!(usage.uncached_input_tokens, Some(1));
        assert_eq!(usage.cached_input_tokens, Some(0));
        assert_eq!(usage.cache_write_tokens, Some(1));
        assert_eq!(usage.output_tokens, Some(u64::MAX));
        assert_eq!(usage.reasoning_tokens, None);
        assert_eq!(usage.web_search_requests, Some(0));
        assert!(usage.counts_match());
        // Every count is required; a beta.2 usage object is not a beta.3 one.
        for beta2 in [
            r#"{"source":"provider","uncached_input_tokens":null,"output_tokens":0}"#,
            r#"{"source":"provider","uncached_input_tokens":1,"cached_input_tokens":0,"output_tokens":0}"#,
            r#"{"source":"provider","uncached_input_tokens":null,"cached_input_tokens":null,"cache_write_tokens":null,"output_tokens":0,"reasoning_tokens":null,"web_search_requests":null,"media_input_tokens":null,"media_output_tokens":null}"#,
        ] {
            assert!(serde_json::from_str::<Usage>(beta2).is_err());
        }
        assert!(serde_json::from_str::<Usage>(
            r#"{"source":"provider","input_tokens":null,"uncached_input_tokens":null,"cached_input_tokens":null,"cache_write_tokens":null,"output_tokens":1.00000000000000000001,"reasoning_tokens":null,"web_search_requests":null,"media_input_tokens":null,"media_output_tokens":null}"#
        ).is_err());
        let usage = |input: &str, uncached: &str, cached: &str, write: &str| {
            serde_json::from_str::<Usage>(&format!(
                r#"{{"source":"provider","input_tokens":{input},"uncached_input_tokens":{uncached},"cached_input_tokens":{cached},"cache_write_tokens":{write},"output_tokens":4,"reasoning_tokens":2,"web_search_requests":null,"media_input_tokens":null,"media_output_tokens":null}}"#
            ))
        };
        // A known split sums to the total; an unknown split keeps the total.
        for (input, uncached, cached, write, valid) in [
            ("7", "5", "2", "3", true),
            ("8", "5", "2", "null", false),
            ("6", "5", "2", "null", false),
            ("null", "5", "2", "null", false),
            ("7", "null", "null", "3", true),
            ("7", "null", "null", "8", false),
            ("7", "8", "null", "null", false),
            // Half a split is not a split.
            ("7", "null", "0", "null", false),
            ("7", "7", "null", "null", false),
            ("null", "null", "null", "null", true),
            (
                "18446744073709551615",
                "18446744073709551615",
                "1",
                "null",
                false,
            ),
        ] {
            assert_eq!(
                usage(input, uncached, cached, write)?.counts_match(),
                valid,
                "{input} = {uncached} + {cached}, write {write}"
            );
        }
        // A cache write is part of the uncached input, reasoning part of output.
        let over: Usage = serde_json::from_str(
            r#"{"source":"provider","input_tokens":7,"uncached_input_tokens":2,"cached_input_tokens":5,"cache_write_tokens":3,"output_tokens":4,"reasoning_tokens":4,"web_search_requests":null,"media_input_tokens":null,"media_output_tokens":null}"#,
        )?;
        assert!(!over.counts_match());
        // Media counts are parts of the input total and of output.
        let media = |input: u64, output: u64| {
            serde_json::from_str::<Usage>(&format!(
                r#"{{"source":"provider","input_tokens":6,"uncached_input_tokens":4,"cached_input_tokens":2,"cache_write_tokens":null,"output_tokens":5,"reasoning_tokens":null,"web_search_requests":null,"media_input_tokens":{input},"media_output_tokens":{output}}}"#
            ))
        };
        assert!(media(6, 5)?.counts_match());
        assert!(!media(7, 5)?.counts_match());
        assert!(!media(6, 6)?.counts_match());
        Ok(())
    }

    #[test]
    fn chat_error_event_is_never_public_output() -> Result<(), serde_json::Error> {
        let frame: Output = serde_json::from_value(serde_json::json!({
            "event": "error",
            "data": {"message":"native failure"}
        }))?;
        assert!(!frame.valid_for(Protocol::ChatCompletions, true));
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
        assert!(frame.valid_native_for(Protocol::Responses, true));
        assert!(!frame.valid_for(Protocol::Responses, true));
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
