//! Original numeric observations with bounds independent of receipt totals.

use bitrouter_ai::tenancy::{
    execution::ExecutionReceipt,
    identity::{AttemptId, AuthorityRevision},
    usage_evidence::EvidenceBudget,
    usage_evidence::{
        AttemptEvidence, Capture, Dimension, Estimation, ExecutionUsageEvidence, Frame,
        MAX_ATTEMPT_FRAMES, Protocol, Quantity, Semantics, Source,
    },
    validation::ValidationError,
};
use serde_json::Value;

pub(super) mod storage;
#[cfg(test)]
mod tests;

/// Retained prefix with a sticky stop; terminal metadata has separate capacity.
#[derive(Clone, Default)]
pub(crate) struct Snapshot {
    budget: Option<EvidenceBudget>,
    frames: Vec<Frame>,
    bytes: usize,
    dropped: u64,
    pub(crate) terminals: Vec<AttemptId>,
    pub(crate) estimator_seen: bool,
    pub(crate) estimate: Option<bitrouter_ai::tenancy::usage_evidence::Estimate>,
    pub(crate) parent: Option<bitrouter_ai::tenancy::identity::ExecutionId>,
    pub(crate) children: Vec<bitrouter_ai::tenancy::identity::ExecutionId>,
}
impl Snapshot {
    pub(super) fn ordered(accepted_count: usize) -> Result<Self, ValidationError> {
        Ok(Self {
            budget: Some(EvidenceBudget::for_attempts(accepted_count)?),
            ..Self::default()
        })
    }
    pub(crate) fn observe(
        &mut self,
        attempt: &AttemptId,
        protocol: Protocol,
        source: Source,
        original: &Value,
    ) {
        // Chat's nonfinal chunks legitimately carry usage:null. These are
        // absence markers, not malformed usage frames or retention pressure.
        if matches!(
            protocol,
            Protocol::ChatCompletions | Protocol::Responses | Protocol::Messages
        ) && original.is_null()
        {
            return;
        }
        if self.dropped > 0 {
            self.drop_frame();
            return;
        }
        let mut frame = Frame {
            sequence: self.frames.len() as u64,
            attempt_id: attempt.clone(),
            protocol,
            source,
            semantics: if protocol == Protocol::Decisions {
                Semantics::Unknown
            } else {
                Semantics::Snapshot
            },
            quantities: Vec::new(),
            unsupported: false,
            invalid: false,
        };
        if protocol == Protocol::ChatCompletions {
            frame.invalid = !super::evidence::valid_chat_text_tokens(original)
                || !super::evidence::valid_chat_advisory_cost(original)
                || !bitrouter_ai::conversion::protocol::usage::chat_snapshot_consistent(original);
            frame.unsupported = !super::evidence::supported_chat_prompt_metadata(original);
        }
        if protocol == Protocol::Responses {
            frame.invalid =
                !bitrouter_ai::conversion::protocol::usage::responses_snapshot_consistent(original);
        }
        if protocol == Protocol::Messages {
            use bitrouter_ai::conversion::protocol::{messages, usage};
            frame.invalid = match source {
                Source::MessageDelta => !messages::delta_usage_consistent(original),
                _ => !usage::messages_snapshot_consistent(original),
            };
        }
        extract(original, mapping(protocol), "", &mut frame);
        let size = match serde_json::to_vec(&frame) {
            Ok(bytes) => bytes.len(),
            Err(_) => {
                self.drop_frame();
                return;
            }
        };
        if !self.fits(attempt, size) {
            // Past the bound, the latest cumulative snapshot replaces the last
            // retained one, so a report on every token keeps its final totals.
            let Some(last) = self.frames.pop_if(|last| superseded(last, &frame)) else {
                self.drop_frame();
                return;
            };
            let released = serde_json::to_vec(&last).map_or(0, |bytes| bytes.len());
            self.bytes = self.bytes.saturating_sub(released);
            if !self.fits(attempt, size) {
                self.bytes += released;
                self.frames.push(last);
                self.drop_frame();
                return;
            }
            frame.sequence = last.sequence;
        }
        self.bytes += size;
        self.frames.push(frame);
    }
    /// Whether one more frame of `size` encoded bytes stays within every bound.
    fn fits(&self, attempt: &AttemptId, size: usize) -> bool {
        let budget = self.budget.unwrap_or(EvidenceBudget::STRICT);
        // V1 reserves 64 KiB for terminal metadata. Ordered executions scale
        // both frame and terminal capacity by each accepted block of eight.
        // The array's brackets and separators are part of its encoded budget.
        let encoded_size = self
            .bytes
            .saturating_add(size)
            .saturating_add(self.frames.len() + 2);
        self.frames.len() < budget.max_frames
            && encoded_size <= budget.max_frame_bytes
            && self
                .frames
                .iter()
                .filter(|f| &f.attempt_id == attempt)
                .count()
                < MAX_ATTEMPT_FRAMES
    }
    fn drop_frame(&mut self) {
        self.dropped = self.dropped.saturating_add(1).min(AuthorityRevision::MAX);
    }
    pub(super) fn document(self, receipt: &ExecutionReceipt) -> ExecutionUsageEvidence {
        ExecutionUsageEvidence {
            dispatch: receipt.dispatch.clone(),
            installation_id: receipt.installation_id.clone(),
            tenant_id: receipt.tenant_id.clone(),
            execution_id: receipt.execution_id.clone(),
            capture: Capture::Captured,
            extractor_version: ExecutionUsageEvidence::extractor_version_for(
                &receipt.dispatch,
                &self.frames,
            ),
            estimation: if self.estimate.is_some() {
                Estimation::Captured
            } else if self.estimator_seen {
                Estimation::NotUsed
            } else {
                Estimation::NotCaptured
            },
            estimate: self.estimate,
            parent_execution_id: self.parent,
            child_execution_ids: self.children,
            attempts: receipt
                .attempts
                .iter()
                .map(|a| AttemptEvidence {
                    attempt_id: a.attempt_id.clone(),
                    target: a.target.clone(),
                    outcome: a.outcome,
                    terminal_observed: self.terminals.contains(&a.attempt_id)
                        && matches!(
                            a.outcome,
                            bitrouter_ai::tenancy::execution::Outcome::Completed
                                | bitrouter_ai::tenancy::execution::Outcome::Failed
                        ),
                })
                .collect(),
            frames: self.frames,
            truncated: self.dropped > 0,
            dropped_frames: self.dropped,
        }
    }
}

/// Whether a Chat chunk repeats `last` with every token count at least as high.
/// Media counts must agree.
fn superseded(last: &Frame, next: &Frame) -> bool {
    use Dimension::*;
    last.source == Source::ChatChunk
        && next.source == Source::ChatChunk
        && last.attempt_id == next.attempt_id
        && !last.invalid
        && !next.invalid
        && last.unsupported == next.unsupported
        && !last.quantities.is_empty()
        && last.quantities.iter().all(|previous| {
            next.quantities.iter().any(|current| {
                current.dimension == previous.dimension
                    && match current.dimension {
                        InputTokens
                        | OutputTokens
                        | TotalTokens
                        | CacheReadTokens
                        | PromptCacheHitTokens
                        | PromptCacheMissTokens
                        | ReasoningTokens => current.value >= previous.value,
                        _ => current.value == previous.value,
                    }
            })
        })
}

fn mapping(protocol: Protocol) -> &'static [(&'static str, Dimension)] {
    // Extractor v1: original source fields only. message_delta counters are
    // cumulative snapshots; the event name does not imply additive usage.
    // https://platform.claude.com/docs/en/build-with-claude/streaming
    // https://developers.openai.com/api/reference/resources/chat
    // https://developers.openai.com/api/reference/resources/responses
    use Dimension::*;
    match protocol {
        Protocol::ChatCompletions => &[
            ("prompt_tokens", InputTokens),
            ("completion_tokens", OutputTokens),
            ("total_tokens", TotalTokens),
            ("prompt_tokens_details.cached_tokens", CacheReadTokens),
            ("prompt_cache_hit_tokens", PromptCacheHitTokens),
            ("prompt_cache_miss_tokens", PromptCacheMissTokens),
            ("prompt_tokens_details.audio_tokens", InputAudioTokens),
            ("prompt_tokens_details.image_tokens", InputImageTokens),
            (
                "completion_tokens_details.reasoning_tokens",
                ReasoningTokens,
            ),
            ("completion_tokens_details.audio_tokens", OutputAudioTokens),
            ("completion_tokens_details.image_tokens", OutputImageTokens),
        ],
        Protocol::Responses => &[
            ("input_tokens", InputTokens),
            ("output_tokens", OutputTokens),
            ("total_tokens", TotalTokens),
            ("input_tokens_details.cached_tokens", CacheReadTokens),
            ("input_tokens_details.audio_tokens", InputAudioTokens),
            ("input_tokens_details.image_tokens", InputImageTokens),
            ("output_tokens_details.reasoning_tokens", ReasoningTokens),
            ("output_tokens_details.audio_tokens", OutputAudioTokens),
            ("output_tokens_details.image_tokens", OutputImageTokens),
        ],
        Protocol::Messages => &[
            ("input_tokens", InputTokens),
            ("output_tokens", OutputTokens),
            ("cache_read_input_tokens", CacheReadTokens),
            ("cache_creation_input_tokens", CacheWriteTokens),
            (
                "cache_creation.ephemeral_5m_input_tokens",
                CacheWriteFiveMinuteTokens,
            ),
            (
                "cache_creation.ephemeral_1h_input_tokens",
                CacheWriteOneHourTokens,
            ),
            ("server_tool_use.web_search_requests", WebSearchRequests),
        ],
        // Native scalar facts remain separate; optional fields are not implicit zero.
        // https://github.com/googleapis/googleapis/blob/master/google/ai/generativelanguage/v1beta/generative_service.proto
        Protocol::GenerateContent => &[
            ("promptTokenCount", InputTokens),
            ("candidatesTokenCount", OutputTokens),
            ("totalTokenCount", TotalTokens),
            ("cachedContentTokenCount", CacheReadTokens),
            ("thoughtsTokenCount", ReasoningTokens),
        ],
        Protocol::Decisions => &[
            ("input_tokens", InputTokens),
            ("output_tokens", OutputTokens),
            ("total_tokens", TotalTokens),
        ],
    }
}

fn extract(value: &Value, paths: &[(&str, Dimension)], prefix: &str, frame: &mut Frame) {
    let Some(object) = value.as_object() else {
        frame.invalid = true;
        return;
    };
    // Messages update types declare their counters and containers nullable:
    // an explicit null is not reported in this frame, never an invalid value.
    let messages = frame.protocol == Protocol::Messages;
    let reported = |name: &str| {
        object
            .get(name)
            .filter(|value| !(messages && value.is_null()))
    };
    // Iterate only known paths for capture. Unknown names are never copied.
    for (path, dimension) in paths {
        if let Some(suffix) = path.strip_prefix(prefix)
            && !suffix.contains('.')
            && let Some(value) = reported(suffix)
        {
            let number = if frame.protocol == Protocol::GenerateContent {
                super::evidence::native_number(value)
            } else {
                value.as_u64().filter(|n| *n <= AuthorityRevision::MAX)
            };
            frame.invalid |= number.is_none();
            frame.quantities.push(Quantity {
                dimension: *dimension,
                value: number,
            });
        }
    }
    // Scan at most the allowlist size, regardless of arbitrary source keys.
    let mut known_keys = Vec::with_capacity(paths.len());
    for (path, _) in paths {
        let Some(suffix) = path.strip_prefix(prefix) else {
            continue;
        };
        let Some(head) = suffix.split('.').next() else {
            continue;
        };
        if known_keys.contains(&head) {
            continue;
        }
        known_keys.push(head);
        if suffix.contains('.')
            && let Some(value) = reported(head)
        {
            extract(value, paths, &path[..prefix.len() + head.len() + 1], frame);
        }
    }
    // These exact Chat detail fields are redundant constraints checked against
    // the original same-frame totals, not extra quantities or generic extensions.
    if frame.protocol == Protocol::ChatCompletions
        && matches!(
            prefix,
            "prompt_tokens_details." | "completion_tokens_details."
        )
    {
        known_keys.push("text_tokens");
    }
    if frame.protocol == Protocol::ChatCompletions {
        match prefix {
            "" => known_keys.push("cost"),
            "prompt_tokens_details." => {
                known_keys.extend(["created_cache_tokens", "multimodal_tokens"]);
            }
            _ => {}
        }
    }
    frame.unsupported |= object.len() > known_keys.len()
        || object
            .keys()
            .take(known_keys.len() + 1)
            .any(|key| !known_keys.contains(&key.as_str()));
}
