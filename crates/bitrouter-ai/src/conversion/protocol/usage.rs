//! Presence-aware Chat cache aliases, shared by codecs and original evidence.

use crate::conversion::error::{ModelError, Result};
use serde_json::Value;

pub(crate) fn invalid() -> ModelError {
    ModelError::InvalidUsage {
        message: "malformed, contradictory or decreasing usage counters".into(),
    }
}

/// Fixed-size presence-aware cumulative counters. Source containers and raw
/// evidence remain outside this accumulator; snapshots are never summed.
#[derive(Default)]
pub(crate) struct Snapshots {
    pub(crate) values: [Option<u64>; 7],
    complete_seen: bool,
    latest_complete: bool,
}

impl Snapshots {
    pub(crate) fn observe_chat(
        &mut self,
        mut values: [Option<u64>; 7],
        complete: bool,
    ) -> Result<()> {
        if values.iter().any(Option::is_some) {
            let lower = values[0]
                .or(self.values[0])
                .zip(values[1].or(self.values[1]))
                .and_then(|(input, output)| input.checked_add(output));
            let current = values[0]
                .zip(values[1])
                .and_then(|(input, output)| input.checked_add(output));
            if lower.is_some_and(|sum| sum > MAX_TOKENS)
                || values[6]
                    .zip(self.values[6])
                    .is_some_and(|(total, previous)| total < previous)
                || values[6]
                    .zip(lower)
                    .is_some_and(|(total, minimum)| total < minimum)
                || current
                    .zip(self.values[6])
                    .is_some_and(|(sum, previous)| sum < previous)
            {
                return Err(invalid());
            }
            // A private cumulative lower bound; never an original observation.
            values[6] = values[6]
                .into_iter()
                .chain(self.values[6])
                .chain(lower)
                .max();
        }
        self.observe(values, complete)
    }

    pub(crate) fn observe(&mut self, values: [Option<u64>; 7], complete: bool) -> Result<()> {
        for (previous, value) in self.values.iter_mut().zip(values) {
            if let Some(value) = value {
                if previous.is_some_and(|previous| value < previous) {
                    return Err(invalid());
                }
                *previous = Some(value);
            }
        }
        if values.iter().any(Option::is_some) {
            self.complete_seen |= complete;
            self.latest_complete = complete;
        }
        Ok(())
    }

    pub(crate) fn final_available(&self) -> bool {
        self.complete_seen && self.latest_complete
    }

    pub(crate) fn reported(&self) -> bool {
        self.values.iter().any(Option::is_some)
    }
}

/// Largest exact integer admitted by the usage-evidence contract.
pub const MAX_TOKENS: u64 = 9_007_199_254_740_991;

/// Parse an exact nonnegative, safely representable JSON integer.
pub fn number(value: &Value) -> Option<u64> {
    value.as_u64().filter(|value| *value <= MAX_TOKENS)
}

/// A present field must be an exact integer; missing is not explicit zero.
pub fn optional_number(value: Option<&Value>) -> Option<Option<u64>> {
    match value {
        Some(value) => Some(Some(number(value)?)),
        None => Some(None),
    }
}

/// Original Chat input facts. Cache misses are never cache creation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ChatInputCounters {
    /// Inclusive input total, or the sum of explicit hit and miss counters.
    pub input: Option<u64>,
    /// Standard cached-token field and DeepSeek hit alias, coalesced once;
    /// otherwise the exact complement of explicit inclusive total and miss.
    pub cache_read: Option<u64>,
    /// Original DeepSeek miss count; never a cache-write observation.
    pub cache_miss: Option<u64>,
}

impl ChatInputCounters {
    /// Exact miss bound from this frame's facts, not an original observation.
    /// It must never be copied into raw/native quantities when miss was absent.
    pub fn miss_bound(self) -> Option<u64> {
        self.cache_miss.or_else(|| {
            self.input
                .zip(self.cache_read)
                .and_then(|(input, read)| input.checked_sub(read))
        })
    }
}

/// Validate same-snapshot aliases and input relationships without default zeroes.
/// Unknown keys are deliberately neither copied nor interpreted.
pub fn chat_input(value: &Value) -> Option<ChatInputCounters> {
    value.as_object()?;
    let input = optional_number(value.get("prompt_tokens"))?;
    let details = value.get("prompt_tokens_details");
    if details.is_some_and(|details| !details.is_object()) {
        return None;
    }
    let standard = optional_number(details.and_then(|details| details.get("cached_tokens")))?;
    let hit = optional_number(value.get("prompt_cache_hit_tokens"))?;
    let miss = optional_number(value.get("prompt_cache_miss_tokens"))?;
    if let (Some(standard), Some(hit)) = (standard, hit)
        && standard != hit
    {
        return None;
    }
    let read = standard.or(hit);
    let split = match (read, miss) {
        (Some(read), Some(miss)) => Some(read.checked_add(miss).filter(|n| *n <= MAX_TOKENS)?),
        _ => None,
    };
    if let (Some(input), Some(split)) = (input, split)
        && input != split
    {
        return None;
    }
    let input = input.or(split);
    if let Some(input) = input
        && (read.is_some_and(|read| read > input) || miss.is_some_and(|miss| miss > input))
    {
        return None;
    }
    // The documented buckets partition inclusive input. This derives a
    // normalized read count, not an original hit observation or cache creation.
    let read = read.or_else(|| {
        input
            .zip(miss)
            .and_then(|(input, miss)| input.checked_sub(miss))
    });
    Some(ChatInputCounters {
        input,
        cache_read: read,
        cache_miss: miss,
    })
}

/// Check redundant same-frame totals without requiring absent optional counters.
pub fn chat_snapshot_consistent(value: &Value) -> bool {
    super::chat_completions::checked_usage(Some(value)).is_ok()
}

/// Qualify original Responses quantities with the same bounds and redundant
/// relationships as the native codec, without synthesizing absent counters.
pub fn responses_snapshot_consistent(value: &Value) -> bool {
    super::responses::checked_usage(Some(value)).is_ok()
}

pub(crate) fn responses_reported(value: &Value) -> bool {
    ["input_tokens", "output_tokens", "total_tokens"]
        .iter()
        .any(|key| value.get(*key).is_some())
        || ["input_tokens_details", "output_tokens_details"]
            .iter()
            .any(|key| {
                value.get(*key).is_some_and(|details| {
                    ["cached_tokens", "cache_write_tokens", "reasoning_tokens"]
                        .iter()
                        .any(|key| details.get(*key).is_some())
                })
            })
}

/// Messages' exclusive input plus explicit cache buckets must fit safely.
/// Nullable partial-update counters are absence, never implicit observations.
pub fn messages_snapshot_consistent(value: &Value) -> bool {
    super::messages::checked_usage(Some(value)).is_ok()
}
