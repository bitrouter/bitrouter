//! Streaming primitives for the `language_model` protocol: `StreamInterest`,
//! `StreamOutcome`, AI `SseFrame` framing, `SseKeepaliveStream`, and the
//! `StreamProcessor` that records evidence and delivers stream observations.

use bitrouter_ai::conversion::stream::SseFrame;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use futures_core::Stream;
use pin_project_lite::pin_project;
use tokio::time::{Instant, Sleep};

use crate::gateway::error::{BitrouterError, Result};
use crate::gateway::pipeline::context::StreamContext;
use crate::gateway::pipeline::hooks::ObserveHook;
#[cfg(test)]
use crate::gateway::pipeline::hooks::StreamHook;
use bitrouter_ai::types::{ApiProtocol, StreamPart, Usage};
use serde::Serialize;
use sha2::{Digest, Sha256};

/// Characters per token used by the SDK's fallback stream estimator.
pub const STREAM_USAGE_ESTIMATOR_CHARS_PER_TOKEN: u64 = 4;

/// A bitset of the `StreamPart` kinds a hook cares about. Lets the pipeline skip
/// hooks on parts they declared no interest in (keeps the per-token hot path
/// proportional to declared interest).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct StreamInterest(u8);

impl StreamInterest {
    const TEXT_DELTA: u8 = 1 << 0;
    const REASONING_DELTA: u8 = 1 << 1;
    const TOOL_CALL_DELTA: u8 = 1 << 2;
    const USAGE: u8 = 1 << 3;
    const FINISH: u8 = 1 << 4;
    const RESPONSE_STARTED: u8 = 1 << 5;
    const NATIVE_VIDEO: u8 = 1 << 6;
    const RESPONSES_ITEM: u8 = 1 << 7;

    /// Interested in nothing.
    pub const fn none() -> Self {
        Self(0)
    }

    /// Interested in every part kind.
    #[cfg(any(test, feature = "otel-http", feature = "otel-grpc"))]
    pub const fn all() -> Self {
        Self(
            Self::TEXT_DELTA
                | Self::REASONING_DELTA
                | Self::TOOL_CALL_DELTA
                | Self::USAGE
                | Self::FINISH
                | Self::RESPONSE_STARTED
                | Self::RESPONSES_ITEM,
        )
        .with_native_video()
    }

    /// Add interest in `TextDelta`.
    pub const fn with_text_delta(self) -> Self {
        Self(self.0 | Self::TEXT_DELTA)
    }

    /// Add interest in `ToolCallDelta`.
    pub const fn with_tool_call_delta(self) -> Self {
        Self(self.0 | Self::TOOL_CALL_DELTA)
    }

    /// Add interest in `Usage`.
    pub const fn with_usage(self) -> Self {
        Self(self.0 | Self::USAGE)
    }

    /// Observe authoritative native video snapshots, including partial openings.
    #[cfg(any(test, feature = "otel-http", feature = "otel-grpc"))]
    pub const fn with_native_video(self) -> Self {
        Self(self.0 | Self::NATIVE_VIDEO)
    }

    /// Add interest in `Finish`.
    pub const fn with_finish(self) -> Self {
        Self(self.0 | Self::FINISH)
    }

    /// Whether this interest set matches `part`.
    pub fn matches(&self, part: &StreamPart) -> bool {
        let bit = match part {
            StreamPart::TextDelta { .. } => Self::TEXT_DELTA,
            StreamPart::ReasoningDelta { .. } => Self::REASONING_DELTA,
            StreamPart::ToolCallDelta { .. } => Self::TOOL_CALL_DELTA,
            StreamPart::ResponsesVideo { .. } => Self::NATIVE_VIDEO,
            StreamPart::Usage { .. } | StreamPart::UsageUnavailable => Self::USAGE,
            // Delta hooks leave the enclosing start and end frames intact.
            StreamPart::TextStart { .. }
            | StreamPart::TextEnd { .. }
            | StreamPart::ReasoningStart { .. }
            | StreamPart::ReasoningEnd { .. }
            | StreamPart::ToolCallEnd { .. }
            | StreamPart::ResponsesOutputItemStart { .. } => 0,
            // No hook subscribes to file parts yet; they pass through unfiltered.
            StreamPart::File { .. } => 0,
            StreamPart::ResponsesItem { .. } => Self::RESPONSES_ITEM,
            // No hook subscribes to source (citation) parts; they pass through
            // unfiltered, exactly like file parts.
            StreamPart::Source { .. } => 0,
            // Server-tool activity (router-executed calls + results) carries no
            // assistant text and gates no hook; passes through unfiltered.
            StreamPart::ServerToolCall { .. }
            | StreamPart::ServerToolResult { .. }
            | StreamPart::McpToolListing { .. }
            | StreamPart::ToolApprovalRequest { .. } => 0,
            StreamPart::ResponseStarted { .. } => Self::RESPONSE_STARTED,
            // Response-level provider data carries no assistant text and gates
            // no hook; it passes through unfiltered.
            StreamPart::ResponseMetadata { .. } | StreamPart::MessagesResumption { .. } => 0,
            // `ResponseCompleted` is a terminal part — a hook interested in
            // `Finish` is, by construction, also interested in it.
            StreamPart::Finish { .. } | StreamPart::ResponseCompleted { .. } => Self::FINISH,
        };
        self.0 & bit != 0
    }
}

/// Test-only mutation of a canonical stream part.
#[cfg(test)]
#[derive(Debug)]
pub enum StreamAction {
    /// Emit the part unchanged.
    Pass,
    /// Replace the part with zero or more parts (rewrite / inject / split).
    Replace(Vec<StreamPart>),
    /// Swallow the part — do not emit it.
    Drop,
    /// Abort the stream. The pipeline appends a terminal error frame in the
    /// outbound protocol's format, stops emitting, and fires `on_stream_end`
    /// with `StreamOutcome::Aborted`.
    Abort(BitrouterError),
}

/// How a stream terminated. `on_stream_end` is called for every variant.
#[derive(Debug, Clone)]
pub enum StreamOutcome {
    /// Upstream sent a clean `Finish`.
    Completed,
    /// The client disconnected before completion.
    ClientDisconnected,
    /// A `StreamHook` returned `Abort`.
    Aborted(BitrouterError),
    /// Upstream errored mid-stream.
    UpstreamError(BitrouterError),
}

pin_project! {
    /// Wraps a frame stream and injects a host-selected keepalive frame
    /// whenever the inner stream is idle longer than `interval`.
    pub struct SseKeepaliveStream<S, T = SseFrame> {
        #[pin]
        inner: S,
        interval: Duration,
        #[pin]
        timer: Sleep,
        done: bool,
        keepalive: fn() -> T,
    }
}

impl<S> SseKeepaliveStream<S> {
    /// Wrap `inner`, emitting a `:keepalive` comment after each `interval` of
    /// inner-stream silence.
    #[cfg(test)]
    pub fn new(inner: S, interval: Duration) -> Self {
        Self {
            inner,
            interval,
            timer: tokio::time::sleep(interval),
            done: false,
            keepalive: || SseFrame::Comment("keepalive".to_string()),
        }
    }
}

impl<S, T> SseKeepaliveStream<S, T> {
    /// Wrap already-encoded frames without encoding after a delivery gate.
    pub fn with_frame(inner: S, interval: Duration, keepalive: fn() -> T) -> Self {
        Self {
            inner,
            interval,
            timer: tokio::time::sleep(interval),
            done: false,
            keepalive,
        }
    }
}

impl<S, T> Stream for SseKeepaliveStream<S, T>
where
    S: Stream<Item = T>,
{
    type Item = T;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut this = self.project();
        if *this.done {
            return Poll::Ready(None);
        }
        match this.inner.as_mut().poll_next(cx) {
            Poll::Ready(Some(frame)) => {
                this.timer.as_mut().reset(Instant::now() + *this.interval);
                Poll::Ready(Some(frame))
            }
            Poll::Ready(None) => {
                *this.done = true;
                Poll::Ready(None)
            }
            Poll::Pending => match this.timer.as_mut().poll(cx) {
                Poll::Ready(()) => {
                    this.timer.as_mut().reset(Instant::now() + *this.interval);
                    Poll::Ready(Some((this.keepalive)()))
                }
                Poll::Pending => Poll::Pending,
            },
        }
    }
}

/// One flat bracket used to compare provider-reported usage snapshots.
///
/// Rates are micro-USD per token. This type deliberately performs no billing:
/// it only gives the stream normalizer enough information to choose the most
/// conservative snapshot when an upstream emits conflicting cumulative usage.
#[derive(Debug, Clone, Default, Serialize)]
pub struct UsagePricingBracket {
    /// Uncached prompt-token rate.
    pub input_micro_usd_per_token: Option<f64>,
    /// Cache-read prompt-token rate; missing falls back to `input`.
    pub cache_read_micro_usd_per_token: Option<f64>,
    /// Cache-write prompt-token rate; missing falls back to `input`.
    pub cache_write_micro_usd_per_token: Option<f64>,
    /// Micro-USD per one-hour cache-write token. No fallback to the default TTL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_1h_micro_usd_per_token: Option<f64>,
    /// Non-reasoning completion-token rate.
    pub output_micro_usd_per_token: Option<f64>,
    /// Reasoning-token rate; missing falls back to `output`.
    pub reasoning_output_micro_usd_per_token: Option<f64>,
}

/// A higher context-pricing bracket. The greatest threshold strictly below
/// the reported prompt-token count wins.
#[derive(Debug, Clone, Default, Serialize)]
pub struct UsagePricingTier {
    /// Exclusive lower bound for selecting this tier.
    pub above_input_tokens: u64,
    /// Complete pricing bracket active above the threshold.
    pub bracket: UsagePricingBracket,
}

/// Route-local pricing used only for conservative stream-usage selection.
#[derive(Debug, Clone, Default, Serialize)]
pub struct UsagePricing {
    /// Exact interface tariff, used only after endpoint/profile admission.
    #[serde(with = "bitrouter_registry::json::optional_document")]
    pub registry_price: Option<registry_json::Value>,
    /// Pricing for the lowest context range.
    pub base: UsagePricingBracket,
    /// Optional higher context brackets.
    pub context_tiers: Vec<UsagePricingTier>,
}

/// Content-free identity of the effective target for a frozen price projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PricingTargetKey {
    /// Configured provider identity.
    pub provider: String,
    /// Selected native model id.
    pub model: String,
    /// Actual selected wire.
    pub protocol: ApiProtocol,
    /// Digest of the effective endpoint, never its credential-bearing URL.
    pub endpoint_digest: String,
}

impl PricingTargetKey {
    /// Capture the selected endpoint after per-request overrides.
    pub fn from_target(target: &crate::gateway::pipeline::types::RoutingTarget) -> Self {
        Self {
            provider: target.provider_name.clone(),
            model: target.service_id.clone(),
            protocol: target.api_protocol.clone(),
            endpoint_digest: format!(
                "sha256:{}",
                Sha256::digest(target.effective_api_base().as_bytes())
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect::<String>()
            ),
        }
    }
}

/// Host-owned rates projected into the SDK's stream usage selector. A frozen
/// unknown entry disables live lookup; hosts without snapshots retain table lookup.
#[derive(Debug, Clone, Serialize)]
pub struct UsagePricingSnapshot {
    /// Exact target to which these rates apply.
    pub target: PricingTargetKey,
    /// Available route-local rates, or explicit unavailability.
    pub pricing: Option<UsagePricing>,
}

impl crate::gateway::observability::event::PipelineEvent for UsagePricingSnapshot {
    fn event_name(&self) -> &'static str {
        "pricing.usage_snapshot"
    }
}

impl UsagePricing {
    fn bracket_for(&self, input_tokens: u64) -> &UsagePricingBracket {
        self.context_tiers
            .iter()
            .filter(|tier| input_tokens > tier.above_input_tokens)
            .max_by_key(|tier| tier.above_input_tokens)
            .map_or(&self.base, |tier| &tier.bracket)
    }

    pub(crate) fn nominal_cost(&self, usage: &Usage) -> Option<num_rational::BigRational> {
        if usage.web_search_count > 0 {
            return None;
        }
        let n = usage.normalized_buckets().ok()?;
        let long = n
            .cache_creation
            .map_or(0, |split| split.ephemeral_1h_input_tokens);
        if let Some(price) = &self.registry_price {
            use bitrouter_registry::{
                document::ReaderPolicy,
                pricing::{TokenUsage, charge},
            };
            let tokens = TokenUsage {
                uncached_input: Some(n.uncached_input_tokens),
                cache_read: Some(n.cache_read_tokens),
                cache_write: Some(n.cache_write_tokens),
                cache_write_1h: long,
                non_reasoning_output: Some(n.output_tokens),
                reasoning_output: Some(n.reasoning_tokens),
            };
            return charge(
                price,
                &tokens,
                &Default::default(),
                price["endpoint_profile"].as_str(),
                &ReaderPolicy::default(),
            )
            .ok();
        }
        let bracket = self.bracket_for(usage.prompt_tokens);
        let input_rate = valid_rate(bracket.input_micro_usd_per_token)?;
        let output_rate = valid_rate(bracket.output_micro_usd_per_token)?;
        let cache_read_rate =
            optional_rate(bracket.cache_read_micro_usd_per_token)?.unwrap_or(input_rate);
        let short = n.cache_write_tokens - long;
        let cache_write_rate = if short > 0 && n.cache_creation.is_some() {
            valid_rate(bracket.cache_write_micro_usd_per_token)?
        } else {
            optional_rate(bracket.cache_write_micro_usd_per_token)?.unwrap_or(input_rate)
        };
        let hour_rate = if long > 0 {
            valid_rate(bracket.cache_write_1h_micro_usd_per_token)?
        } else {
            0.0
        };
        let reasoning_rate =
            optional_rate(bracket.reasoning_output_micro_usd_per_token)?.unwrap_or(output_rate);
        let cost = n.uncached_input_tokens as f64 * input_rate
            + usage.cache_read_tokens as f64 * cache_read_rate
            + short as f64 * cache_write_rate
            + long as f64 * hour_rate
            + n.output_tokens as f64 * output_rate
            + usage.reasoning_tokens as f64 * reasoning_rate;
        cost.is_finite()
            .then(|| num_rational::BigRational::from_float(cost))
            .flatten()
    }
}

fn valid_rate(rate: Option<f64>) -> Option<f64> {
    rate.filter(|value| value.is_finite() && *value >= 0.0)
}

fn optional_rate(rate: Option<f64>) -> Option<Option<f64>> {
    match rate {
        Some(value) if value.is_finite() && value >= 0.0 => Some(Some(value)),
        Some(_) => None,
        None => Some(None),
    }
}

/// Accumulates token usage seen across a stream. With complete route pricing,
/// the highest-cost eligible cumulative snapshot wins; without usable pricing,
/// the last snapshot wins. Chat snapshots without an observed cache split cannot
/// outrank a later qualified split by treating unknown cache usage as zero.
/// Provider usage frames are cumulative totals, never deltas.
///
/// Also tracks the character count of observed text and reasoning deltas.
/// When a stream ends before an upstream usage frame arrives, these counts
/// support a local token estimate with explicit coverage and provenance. See
/// [`UsageAccumulator::estimated_output_tokens`] and the
/// disconnect branch inside [`StreamProcessor::finish`].
///
/// The local heuristic uses four Unicode scalar values per token. Accuracy
/// varies with language and content; it never establishes provider usage.
#[derive(Debug, Clone, Default)]
pub struct UsageAccumulator {
    usage: Usage,
    seen: bool,
    unavailable: bool,
    pricing: Option<UsagePricing>,
    priced_winner: Option<(num_rational::BigRational, Usage)>,
    every_snapshot_priced: bool,
    /// Total `char` count of `TextDelta` + `ReasoningDelta` text observed.
    delta_chars: u64,
    /// `char` count of the request prompt's text, seeded at stream start. Lets a
    /// client disconnect *before* the upstream usage frame still estimate the
    /// token count for textual prompt payloads independently of output delivery.
    prompt_chars: u64,
}

impl UsageAccumulator {
    /// Character-count inputs for the local stream usage estimator.
    /// A fresh accumulator seeded with the request prompt's `char` count, so a
    /// disconnect before the upstream usage frame can still estimate prompt
    /// tokens. Pass `0` when no prompt-token estimate is wanted.
    pub fn with_prompt_chars(prompt_chars: u64) -> Self {
        Self {
            prompt_chars,
            every_snapshot_priced: true,
            ..Default::default()
        }
    }

    /// Supply the selected route's immutable pricing snapshot.
    pub fn set_pricing(&mut self, pricing: Option<UsagePricing>) {
        self.pricing = pricing;
        if !self.seen {
            self.every_snapshot_priced = true;
        }
    }

    /// Observe a part; updates the running usage from a `Usage` part or from a
    /// `ResponseCompleted` part that carries usage. Text / reasoning deltas
    /// are counted (chars) into the disconnect-time estimate.
    pub fn observe(&mut self, part: &StreamPart) {
        match part {
            StreamPart::UsageUnavailable => {
                self.unavailable = true;
                self.usage = Usage::default();
                self.seen = false;
                self.priced_winner = None;
            }
            StreamPart::Usage { usage }
            | StreamPart::ResponseCompleted {
                usage: Some(usage), ..
            } => {
                if self.unavailable {
                    return;
                }
                self.usage = usage.clone();
                self.seen = true;
                if !Self::cache_pricing_eligible(usage) {
                    return;
                }
                match self
                    .pricing
                    .as_ref()
                    .and_then(|pricing| pricing.nominal_cost(usage))
                {
                    Some(cost) => {
                        if self
                            .priced_winner
                            .as_ref()
                            .is_none_or(|(winner, previous)| {
                                // A later TTL split supersedes provisional aggregate pricing.
                                cost >= *winner
                                    || (usage.cache_creation.is_some()
                                        && previous.cache_creation.is_none())
                            })
                        {
                            self.priced_winner = Some((cost, usage.clone()));
                        }
                    }
                    None => self.every_snapshot_priced = false,
                }
            }
            StreamPart::TextDelta { text } | StreamPart::ReasoningDelta { text, .. } => {
                self.delta_chars = self.delta_chars.saturating_add(text.chars().count() as u64);
            }
            _ => {}
        }
    }

    /// Missing Chat cache counters are not an observed zero for comparing
    /// cumulative prices. Explicit zero and uniquely derived read counts both
    /// qualify. Other wire shapes and legacy observations keep their policy.
    fn cache_pricing_eligible(usage: &Usage) -> bool {
        let Some(raw) = usage.raw.as_deref() else {
            return true;
        };
        if [
            "prompt_tokens",
            "completion_tokens",
            "prompt_tokens_details",
            "prompt_cache_hit_tokens",
            "prompt_cache_miss_tokens",
        ]
        .iter()
        .any(|key| raw.get(*key).is_some())
        {
            return bitrouter_ai::conversion::protocol::usage::chat_input(raw)
                .is_some_and(|input| input.cache_read.is_some());
        }
        true
    }

    /// The accumulated usage, if any `Usage` part was seen.
    pub fn finalized(&self) -> Option<Usage> {
        if !self.seen || self.unavailable {
            return None;
        }
        if self.pricing.is_some()
            && Self::cache_pricing_eligible(&self.usage)
            && self.every_snapshot_priced
            && let Some((_, usage)) = &self.priced_winner
        {
            return Some(usage.clone());
        }
        Some(self.usage.clone())
    }

    pub(crate) fn final_unavailable(&self) -> bool {
        self.unavailable
    }

    /// Estimated output-token count from accumulated delta text, for the
    /// disconnect estimation fallback. Returns `0` when no text deltas were
    /// observed.
    pub fn estimated_output_tokens(&self) -> u64 {
        self.delta_chars
            .div_ceil(STREAM_USAGE_ESTIMATOR_CHARS_PER_TOKEN)
    }

    /// Estimated prompt-token count from the seeded prompt char count, for the
    /// disconnect estimation fallback. Returns `0` when the accumulator was not
    /// seeded with a prompt char count.
    pub fn estimated_prompt_tokens(&self) -> u64 {
        self.prompt_chars
            .div_ceil(STREAM_USAGE_ESTIMATOR_CHARS_PER_TOKEN)
    }
}

/// Records original upstream evidence and delivers canonical parts to observers.
/// Test hooks exercise mutations without adding production interception APIs.
pub struct StreamProcessor {
    #[cfg(test)]
    hooks: Vec<Arc<dyn StreamHook>>,
    observe: Vec<Arc<dyn ObserveHook>>,
    ctx: StreamContext,
    ended: bool,
}

impl StreamProcessor {
    /// Build a processor over the observers and stream context.
    pub fn new(
        #[cfg(test)] hooks: Vec<Arc<dyn StreamHook>>,
        observe: Vec<Arc<dyn ObserveHook>>,
        ctx: StreamContext,
    ) -> Self {
        Self {
            #[cfg(test)]
            hooks,
            observe,
            ctx,
            ended: false,
        }
    }

    /// Shared access to the in-flight stream context.
    #[cfg(test)]
    pub fn context(&self) -> &StreamContext {
        &self.ctx
    }

    /// Record the original part and return canonical downstream parts.
    /// Standalone usage snapshots are buffered until the terminal, when
    /// observers receive the selected snapshot. Test mutations run after
    /// original evidence is recorded.
    pub async fn process_part(&mut self, part: StreamPart) -> Result<Vec<StreamPart>> {
        self.ctx.accumulated_usage.observe(&part);
        self.ctx.observe_upstream_part(&part);
        self.ctx.parts_emitted += 1;

        let current = match part {
            StreamPart::Usage { .. } | StreamPart::UsageUnavailable => Vec::new(),
            StreamPart::Finish { reason } => {
                let mut parts = Vec::new();
                if let Some(usage) = self.ctx.accumulated_usage.finalized() {
                    parts.push(StreamPart::Usage { usage });
                }
                parts.push(StreamPart::Finish { reason });
                parts
            }
            StreamPart::ResponseCompleted {
                id,
                source_protocol,
                status,
                incomplete_details,
                finish_reason,
                response_output_commitment,
                ..
            } => vec![StreamPart::ResponseCompleted {
                id,
                source_protocol,
                status,
                incomplete_details,
                usage: self.ctx.accumulated_usage.finalized(),
                finish_reason,
                response_output_commitment,
            }],
            part => vec![part],
        };
        #[cfg(test)]
        let current = self.apply_test_hooks(current).await?;

        // Fan out to observers (read-only, errors swallowed).
        for p in &current {
            self.ctx.observe_downstream_part(p);
            for obs in &self.observe {
                if obs.stream_interest().matches(p) {
                    obs.on_stream_part(&self.ctx, p).await;
                }
            }
        }
        Ok(current)
    }

    #[cfg(test)]
    async fn apply_test_hooks(&mut self, mut current: Vec<StreamPart>) -> Result<Vec<StreamPart>> {
        for hook in &self.hooks {
            let interest = hook.interest();
            let mut next = Vec::with_capacity(current.len());
            for p in current {
                if !interest.matches(&p) {
                    next.push(p);
                    continue;
                }
                // Clone for the hook so `StreamAction::Pass` can re-emit the
                // original verbatim — the hook receives the part by value per
                // the trait signature, but the processor keeps the identity.
                let original = p.clone();
                match hook.on_part(&mut self.ctx, p).await? {
                    StreamAction::Pass => next.push(original),
                    StreamAction::Replace(parts) => next.extend(parts),
                    StreamAction::Drop => {}
                    StreamAction::Abort(err) => return Err(err),
                }
            }
            current = next;
        }

        Ok(current)
    }

    /// Finalize stream evidence exactly once. Repeated calls are no-ops.
    /// Test hooks receive the terminal outcome before usage is selected.
    ///
    /// Technical usage selection at the end of a stream:
    /// - If an authoritative `Usage` part was observed at any point, that
    ///   wins — covers both clean termination and disconnect *after* the
    ///   usage chunk.
    /// - If the stream completed cleanly or ended via
    ///   [`StreamOutcome::ClientDisconnected`] before any `Usage` was seen,
    ///   synthesise a usage estimate: `prompt_tokens` from the request prompt's
    ///   char count (seeded into the accumulator at stream start) and
    ///   `completion_tokens` from observed delta text. Some upstreams omit
    ///   usage on successful streams. An explicit estimate preserves observed
    ///   work instead of representing missing quantities as provider zeroes.
    ///   Input coverage is textual prompt payloads; output coverage includes
    ///   only text and reasoning deltas observed before termination.
    /// - Otherwise (error with no usage, or no seeded prompt/deltas), leave
    ///   `final_usage` empty; no usage quantity is asserted.
    pub async fn finish(&mut self, outcome: StreamOutcome) -> &StreamContext {
        if self.ended {
            return &self.ctx;
        }
        self.ended = true;
        #[cfg(test)]
        for hook in &self.hooks {
            if let Err(e) = hook.on_stream_end(&mut self.ctx, &outcome).await {
                tracing::warn!(error = %e, "StreamHook::on_stream_end failed");
            }
        }
        let estimated_usage = || {
            let prompt_tokens = self.ctx.accumulated_usage.estimated_prompt_tokens();
            let completion_tokens = self.ctx.accumulated_usage.estimated_output_tokens();
            if prompt_tokens > 0 || completion_tokens > 0 {
                Some(Usage {
                    prompt_tokens,
                    completion_tokens,
                    origin: bitrouter_ai::types::UsageOrigin::Estimated,
                    ..Default::default()
                })
            } else {
                None
            }
        };
        let mut estimator_used = false;
        if self.ctx.accumulated_usage.unavailable
            || matches!(
                &outcome,
                StreamOutcome::UpstreamError(
                    crate::gateway::error::BitrouterError::UpstreamInvalidUsage { .. }
                ) | StreamOutcome::Aborted(
                    crate::gateway::error::BitrouterError::UpstreamInvalidUsage { .. }
                )
            )
        {
            // Invalid usage is not an unrelated content failure. No earlier
            // snapshot or estimator can become the final accounting truth.
            self.ctx.final_usage = None;
            self.ctx
                .accumulated_usage
                .observe(&StreamPart::UsageUnavailable);
        } else if let Some(usage) = self.ctx.accumulated_usage.finalized() {
            if usage == Usage::default()
                && matches!(
                    outcome,
                    StreamOutcome::Completed | StreamOutcome::ClientDisconnected
                )
                && let Some(estimated) = estimated_usage()
            {
                tracing::debug!(
                    request_id = %self.ctx.request_id,
                    estimated_prompt_tokens = estimated.prompt_tokens,
                    estimated_output_tokens = estimated.completion_tokens,
                    "stream reported zero usage despite prompt/output evidence; recording local usage estimate"
                );
                estimator_used = true;
                self.ctx.final_usage = Some(estimated);
            } else {
                self.ctx.final_usage = Some(usage);
            }
        } else if matches!(
            outcome,
            StreamOutcome::Completed | StreamOutcome::ClientDisconnected
        ) && let Some(estimated) = estimated_usage()
        {
            match outcome {
                StreamOutcome::ClientDisconnected => {
                    tracing::warn!(
                        request_id = %self.ctx.request_id,
                        estimated_prompt_tokens = estimated.prompt_tokens,
                        estimated_output_tokens = estimated.completion_tokens,
                        "client disconnected before upstream usage frame; recording local usage estimate"
                    );
                }
                StreamOutcome::Completed => {
                    tracing::debug!(
                        request_id = %self.ctx.request_id,
                        estimated_prompt_tokens = estimated.prompt_tokens,
                        estimated_output_tokens = estimated.completion_tokens,
                        "stream completed without upstream usage frame; recording local usage estimate"
                    );
                }
                StreamOutcome::UpstreamError(_) | StreamOutcome::Aborted(_) => {}
            }
            estimator_used = true;
            self.ctx.final_usage = Some(estimated);
        }
        if let Some(execution) = self
            .ctx
            .extension::<crate::tenancy::execution::TenantExecution>()
        {
            use bitrouter_ai::tenancy::usage_evidence::{
                Estimate, EstimateCoverage, EstimateTrigger, EstimatorAlgorithm,
            };
            let estimate = if estimator_used {
                self.ctx.final_usage.as_ref().map(|usage| Estimate {
                    algorithm: EstimatorAlgorithm::StreamCharacterCeiling,
                    version: 1,
                    characters_per_token: 4,
                    coverage: EstimateCoverage::PromptTextAndObservedTextReasoning,
                    trigger: if matches!(outcome, StreamOutcome::ClientDisconnected) {
                        EstimateTrigger::Disconnected
                    } else {
                        EstimateTrigger::Completed
                    },
                    prompt_characters: self.ctx.accumulated_usage.prompt_chars,
                    output_characters: self.ctx.accumulated_usage.delta_chars,
                    input_tokens: usage.prompt_tokens,
                    output_tokens: usage.completion_tokens,
                })
            } else {
                None
            };
            if let Err(code) = execution.journal().and_then(|journal| {
                journal
                    .observe_estimator(estimate)
                    .map_err(crate::tenancy::receipts::journal_error)
            }) {
                let _ = execution.reject(code);
            }
        }
        &self.ctx
    }

    /// Consume the processor, yielding the final stream context.
    pub fn into_context(self) -> StreamContext {
        self.ctx
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::caller::CallerContext;
    use crate::gateway::pipeline::context::PipelineContext;
    use crate::gateway::pipeline::timing::FirstTokenKind;
    use crate::gateway::pipeline::types::PipelineRequest;
    use bitrouter_ai::types::{ApiProtocol, FinishReason, GenerationParams, Message, Prompt, Role};
    use futures::StreamExt;

    fn timed_stream_context() -> StreamContext {
        let prompt = Prompt {
            model: "test-model".into(),
            system: None,
            system_provider_metadata: Default::default(),
            messages: vec![Message::text(Role::User, "hello")],
            tools: Vec::new(),
            params: GenerationParams::default(),
            response_format: None,
            tool_choice: None,
            stream: true,
        };
        let mut ctx = PipelineContext::new(PipelineRequest::new(
            "test-model",
            CallerContext::local(),
            prompt,
        ));
        ctx.set_stream_provider_started_at(std::time::Instant::now());
        ctx.stream_context()
    }

    fn usage(prompt_tokens: u64, completion_tokens: u64) -> Usage {
        Usage {
            prompt_tokens,
            completion_tokens,
            origin: bitrouter_ai::types::UsageOrigin::ProviderReported,
            ..Usage::default()
        }
    }

    fn asymmetric_pricing() -> UsagePricing {
        UsagePricing {
            registry_price: None,
            base: UsagePricingBracket {
                input_micro_usd_per_token: Some(1.0),
                output_micro_usd_per_token: Some(10.0),
                ..UsagePricingBracket::default()
            },
            context_tiers: Vec::new(),
        }
    }

    fn reported_chat_usage(raw: serde_json::Value) -> Result<Usage> {
        bitrouter_ai::conversion::protocol::chat_completions::parse_usage(&raw).ok_or_else(|| {
            BitrouterError::UpstreamInvalidResponse {
                message: "invalid synthetic Chat usage fixture".into(),
                usage: None,
            }
        })
    }

    fn cache_discount_pricing() -> UsagePricing {
        let mut pricing = asymmetric_pricing();
        pricing.base.input_micro_usd_per_token = Some(10.0);
        pricing.base.output_micro_usd_per_token = Some(1.0);
        pricing.base.cache_read_micro_usd_per_token = Some(0.1);
        pricing
    }

    #[test]
    fn late_cache_write_ttl_split_supersedes_an_aggregate_only_snapshot() {
        let mut pricing = asymmetric_pricing();
        pricing.base.cache_write_micro_usd_per_token = Some(3.0);
        pricing.base.cache_write_1h_micro_usd_per_token = Some(2.0);
        let mut accumulator = UsageAccumulator::default();
        accumulator.set_pricing(Some(pricing));
        let mut reported = usage(248, 1);
        reported.cache_write_tokens = 248;
        accumulator.observe(&StreamPart::Usage {
            usage: reported.clone(),
        });
        reported.cache_creation = Some(bitrouter_ai::types::CacheCreation {
            ephemeral_5m_input_tokens: 148,
            ephemeral_1h_input_tokens: 100,
        });
        accumulator.observe(&StreamPart::Usage {
            usage: reported.clone(),
        });
        assert_eq!(accumulator.finalized(), Some(reported));
    }

    #[tokio::test]
    async fn late_chat_cache_split_supersedes_an_unqualified_priced_snapshot() -> Result<()> {
        let initial = reported_chat_usage(serde_json::json!({
            "prompt_tokens":10,"completion_tokens":1
        }))?;
        let final_usage = reported_chat_usage(serde_json::json!({
            "prompt_tokens":10,"completion_tokens":2,
            "prompt_cache_hit_tokens":9,"prompt_cache_miss_tokens":1
        }))?;
        let pricing = cache_discount_pricing();
        assert!(pricing.nominal_cost(&initial) > pricing.nominal_cost(&final_usage));
        let mut context = timed_stream_context();
        context.accumulated_usage.set_pricing(Some(pricing));
        let mut processor = StreamProcessor::new(Vec::new(), Vec::new(), context);
        for usage in [initial, final_usage.clone()] {
            assert!(
                processor
                    .process_part(StreamPart::Usage { usage })
                    .await?
                    .is_empty()
            );
        }
        assert_eq!(
            processor
                .process_part(StreamPart::Finish {
                    reason: FinishReason::Stop,
                })
                .await?,
            vec![
                StreamPart::Usage {
                    usage: final_usage.clone(),
                },
                StreamPart::Finish {
                    reason: FinishReason::Stop,
                },
            ]
        );
        assert_eq!(
            processor.finish(StreamOutcome::Completed).await.final_usage,
            Some(final_usage)
        );
        Ok(())
    }

    #[test]
    fn chat_priced_candidates_distinguish_missing_zero_and_derived_cache_read() -> Result<()> {
        for (raw, eligible) in [
            (
                serde_json::json!({"prompt_tokens":10,"completion_tokens":2}),
                false,
            ),
            (
                serde_json::json!({"prompt_tokens":10,"completion_tokens":2,
                    "prompt_tokens_details":{"cached_tokens":0}}),
                true,
            ),
            (
                serde_json::json!({"prompt_tokens":10,"completion_tokens":2,
                    "prompt_cache_miss_tokens":2}),
                true,
            ),
        ] {
            let usage = reported_chat_usage(raw)?;
            let mut accumulator = UsageAccumulator::default();
            accumulator.set_pricing(Some(cache_discount_pricing()));
            accumulator.observe(&StreamPart::Usage {
                usage: usage.clone(),
            });
            assert_eq!(accumulator.priced_winner.is_some(), eligible);
            assert_eq!(accumulator.finalized(), Some(usage));
        }
        Ok(())
    }

    #[test]
    fn an_unknown_final_chat_split_cannot_publish_an_older_priced_snapshot() -> Result<()> {
        let first = reported_chat_usage(serde_json::json!({
            "prompt_tokens":10,"completion_tokens":1,
            "prompt_tokens_details":{"cached_tokens":0}
        }))?;
        let last = reported_chat_usage(serde_json::json!({
            "prompt_tokens":12,"completion_tokens":2
        }))?;
        let mut pricing = cache_discount_pricing();
        pricing.context_tiers.push(UsagePricingTier {
            above_input_tokens: 10,
            bracket: UsagePricingBracket {
                input_micro_usd_per_token: Some(0.1),
                output_micro_usd_per_token: Some(0.1),
                ..Default::default()
            },
        });
        assert!(pricing.nominal_cost(&first) > pricing.nominal_cost(&last));
        let mut accumulator = UsageAccumulator::default();
        accumulator.set_pricing(Some(pricing));
        for usage in [first, last.clone()] {
            accumulator.observe(&StreamPart::Usage { usage });
        }
        assert_eq!(accumulator.finalized(), Some(last));
        Ok(())
    }

    #[tokio::test]
    async fn unavailable_final_usage_clears_priced_winner_and_disables_only_its_estimate()
    -> Result<()> {
        let mut ctx = timed_stream_context();
        ctx.accumulated_usage
            .set_pricing(Some(asymmetric_pricing()));
        let mut processor = StreamProcessor::new(Vec::new(), Vec::new(), ctx);
        processor
            .process_part(StreamPart::Usage {
                usage: usage(1000, 5),
            })
            .await?;
        ensure_no_parts(processor.process_part(StreamPart::UsageUnavailable).await?);
        processor
            .process_part(StreamPart::Usage {
                usage: usage(2000, 9),
            })
            .await?;
        processor
            .process_part(StreamPart::TextDelta {
                text: "more output".into(),
            })
            .await?;
        let final_ctx = processor.finish(StreamOutcome::Completed).await;
        assert!(final_ctx.final_usage.is_none());
        assert!(final_ctx.accumulated_usage.finalized().is_none());
        assert!(final_ctx.accumulated_usage.priced_winner.is_none());

        let mut legacy = StreamProcessor::new(Vec::new(), Vec::new(), timed_stream_context());
        legacy
            .process_part(StreamPart::TextDelta {
                text: "more output".into(),
            })
            .await?;
        assert!(
            legacy
                .finish(StreamOutcome::Completed)
                .await
                .final_usage
                .as_ref()
                .is_some_and(|usage| usage.origin == bitrouter_ai::types::UsageOrigin::Estimated)
        );
        Ok(())
    }

    fn ensure_no_parts(parts: Vec<StreamPart>) {
        assert!(
            parts.is_empty(),
            "availability is not a provider quantity or client event"
        );
    }

    #[test]
    fn usage_accumulator_uses_highest_nominal_cost_when_priced() {
        let expensive = usage(1_000, 1);
        let last = usage(10, 50);
        let mut accumulator = UsageAccumulator::default();
        accumulator.set_pricing(Some(asymmetric_pricing()));
        accumulator.observe(&StreamPart::Usage {
            usage: expensive.clone(),
        });
        accumulator.observe(&StreamPart::Usage {
            usage: last.clone(),
        });

        assert_eq!(accumulator.finalized(), Some(expensive));
    }

    #[test]
    fn usage_accumulator_uses_last_snapshot_without_complete_pricing() {
        let first = usage(1_000, 1);
        let last = usage(10, 50);
        let mut accumulator = UsageAccumulator::default();
        accumulator.observe(&StreamPart::Usage { usage: first });
        accumulator.observe(&StreamPart::Usage {
            usage: last.clone(),
        });

        assert_eq!(accumulator.finalized(), Some(last));
    }

    #[tokio::test]
    async fn processor_emits_one_selected_usage_immediately_before_terminal() -> Result<()> {
        let expensive = usage(1_000, 1);
        let last = usage(10, 50);
        let mut context = timed_stream_context();
        context
            .accumulated_usage
            .set_pricing(Some(asymmetric_pricing()));
        let mut processor = StreamProcessor::new(Vec::new(), Vec::new(), context);

        assert!(
            processor
                .process_part(StreamPart::Usage {
                    usage: expensive.clone(),
                })
                .await?
                .is_empty()
        );
        assert!(
            processor
                .process_part(StreamPart::Usage { usage: last })
                .await?
                .is_empty()
        );
        let emitted = processor
            .process_part(StreamPart::Finish {
                reason: FinishReason::Stop,
            })
            .await?;

        assert_eq!(
            emitted,
            vec![
                StreamPart::Usage { usage: expensive },
                StreamPart::Finish {
                    reason: FinishReason::Stop,
                },
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn semantic_deltas_capture_ttft_and_generation_window() {
        let mut processor = StreamProcessor::new(Vec::new(), Vec::new(), timed_stream_context());

        processor
            .process_part(StreamPart::ResponseStarted {
                id: "r".into(),
                source_protocol: ApiProtocol::Responses,
            })
            .await
            .unwrap();
        processor
            .process_part(StreamPart::ReasoningDelta {
                text: "think".into(),
                source_kind: None,
            })
            .await
            .unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        processor
            .process_part(StreamPart::TextDelta {
                text: "answer".into(),
            })
            .await
            .unwrap();

        let timing = processor
            .context()
            .first_token_timing()
            .expect("first token timing");
        assert_eq!(timing.kind, FirstTokenKind::Reasoning);
        assert!(timing.ttft_ms >= 1);
        assert!(processor.context().generation_duration_ms() >= Some(5));
    }

    #[tokio::test]
    async fn one_semantic_delta_has_zero_generation_duration() {
        let mut processor = StreamProcessor::new(Vec::new(), Vec::new(), timed_stream_context());

        processor
            .process_part(StreamPart::TextDelta { text: "x".into() })
            .await
            .unwrap();

        assert_eq!(processor.context().generation_duration_ms(), Some(0));
    }

    #[tokio::test]
    async fn metadata_usage_and_terminal_parts_do_not_set_first_token_timing() {
        let mut processor = StreamProcessor::new(Vec::new(), Vec::new(), timed_stream_context());

        for part in [
            StreamPart::ResponseStarted {
                id: "r".into(),
                source_protocol: ApiProtocol::Responses,
            },
            StreamPart::Usage {
                usage: Usage::default(),
            },
            StreamPart::Finish {
                reason: FinishReason::Stop,
            },
        ] {
            processor.process_part(part).await.unwrap();
        }

        assert!(processor.context().first_token_timing().is_none());
        assert_eq!(processor.context().generation_duration_ms(), None);
    }

    #[tokio::test]
    async fn responses_terminal_status_maps_to_finish_reason() {
        for (status, expected) in [
            ("completed", FinishReason::Stop),
            ("incomplete", FinishReason::Length),
            ("failed", FinishReason::Other("failed".into())),
        ] {
            let mut processor =
                StreamProcessor::new(Vec::new(), Vec::new(), timed_stream_context());
            processor
                .process_part(StreamPart::ResponseCompleted {
                    id: "r".into(),
                    source_protocol: ApiProtocol::Responses,
                    status: status.into(),
                    incomplete_details: None,
                    usage: None,
                    finish_reason: None,
                    response_output_commitment: None,
                })
                .await
                .unwrap();

            assert_eq!(processor.context().finish_reason(), Some(&expected));
        }
    }

    #[test]
    fn native_video_is_hook_visible_but_structural_markers_are_not() -> anyhow::Result<()> {
        let video = serde_json::from_value(serde_json::json!({
            "type":"video_metadata_call","id":"metadata","call_id":"call",
            "execution":"server","file_id":"file-video"
        }))?;
        let part = StreamPart::ResponsesVideo {
            output_index: 0,
            video: Box::new(video),
            stage: bitrouter_ai::protocol::responses::video::VideoStreamStage::Added,
        };
        assert!(StreamInterest::none().with_native_video().matches(&part));
        assert!(StreamInterest::all().matches(&part));
        assert!(!StreamInterest::none().with_text_delta().matches(&part));
        assert!(
            !StreamInterest::all().matches(&StreamPart::ResponsesOutputItemStart {
                output_index: 0,
                id: "id".into()
            })
        );
        Ok(())
    }

    #[test]
    fn interest_matches_only_declared_kinds() {
        let i = StreamInterest::none().with_usage().with_finish();
        assert!(i.matches(&StreamPart::Usage {
            usage: Usage::default()
        }));
        assert!(i.matches(&StreamPart::Finish {
            reason: FinishReason::Stop
        }));
        assert!(!i.matches(&StreamPart::TextDelta {
            text: "x".to_string()
        }));
        assert!(StreamInterest::all().matches(&StreamPart::TextDelta {
            text: "x".to_string()
        }));
        assert!(!StreamInterest::none().matches(&StreamPart::TextDelta {
            text: "x".to_string()
        }));
        // Block-lifecycle markers gate no hook: never matched even by `all()`,
        // so they pass through the hook chain unfiltered (the `=> 0` arm).
        for marker in [
            StreamPart::TextStart { id: "0".into() },
            StreamPart::TextEnd { id: "0".into() },
            StreamPart::ReasoningStart {
                id: "1".into(),
                source_protocol: None,
            },
            StreamPart::ReasoningEnd {
                id: "1".into(),
                signature: None,
                native: None,
            },
        ] {
            assert!(
                !StreamInterest::all().matches(&marker),
                "block markers are passthrough: {marker:?}"
            );
        }
    }

    #[test]
    fn block_markers_do_not_affect_disconnect_usage_estimate() {
        // Disconnect estimation derives output tokens from observed `TextDelta` /
        // `ReasoningDelta` chars. The new block-lifecycle markers carry no text,
        // so they must contribute zero; the estimate is unaffected by the boundary
        // frames a block-framed stream now emits.
        let mut acc = UsageAccumulator::default();
        for marker in [
            StreamPart::TextStart { id: "0".into() },
            StreamPart::TextEnd { id: "0".into() },
            StreamPart::ReasoningStart {
                id: "1".into(),
                source_protocol: None,
            },
            StreamPart::ReasoningEnd {
                id: "1".into(),
                signature: None,
                native: None,
            },
        ] {
            acc.observe(&marker);
        }
        assert_eq!(
            acc.estimated_output_tokens(),
            0,
            "markers alone estimate zero output tokens"
        );

        // With real deltas interleaved, only the delta chars count toward the
        // estimate — the markers add nothing on top.
        let mut acc = UsageAccumulator::default();
        for part in [
            StreamPart::TextStart { id: "0".into() },
            StreamPart::TextDelta {
                text: "12345678".into(), // 8 chars
            },
            StreamPart::TextEnd { id: "0".into() },
        ] {
            acc.observe(&part);
        }
        // 8 chars / 4 chars-per-token = 2 tokens, same as if the markers were absent.
        assert_eq!(acc.estimated_output_tokens(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn keepalive_injects_comment_on_idle() {
        // A stream that yields one frame, then stays pending forever.
        let slow = futures::stream::once(async {
            SseFrame::Event {
                event: None,
                data: "first".to_string(),
            }
        })
        .chain(futures::stream::pending());

        let ka = SseKeepaliveStream::new(slow, Duration::from_secs(30));
        let mut ka = std::pin::pin!(ka);

        // The real data frame comes through immediately.
        assert_eq!(
            ka.next().await,
            Some(SseFrame::Event {
                event: None,
                data: "first".to_string()
            })
        );
        // After the idle interval, a keepalive comment is injected.
        let next = ka.next().await;
        assert_eq!(next, Some(SseFrame::Comment("keepalive".to_string())));
    }

    #[tokio::test]
    async fn keepalive_passes_through_when_not_idle() {
        let fast = futures::stream::iter(vec![
            SseFrame::Event {
                event: None,
                data: "a".to_string(),
            },
            SseFrame::Event {
                event: None,
                data: "b".to_string(),
            },
        ]);
        let ka = SseKeepaliveStream::new(fast, Duration::from_secs(30));
        let frames: Vec<_> = ka.collect().await;
        assert_eq!(frames.len(), 2);
        assert!(frames.iter().all(|f| matches!(f, SseFrame::Event { .. })));
    }
}
