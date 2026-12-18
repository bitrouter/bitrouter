//! OpenTelemetry exporter implementation with multi-tenant attribution.
//!
//! Span hierarchy per request (the SERVER span at HTTP ingress is created by
//! [`crate::telemetry::http_layer`], or by a host that builds its own, and is the
//! parent of `chat` below):
//!
//! ```text
//! chat <inbound-model>          (INTERNAL — full request lifetime; the gen_ai generation)
//! ├── route                     (INTERNAL — routing decision, brief)
//! ├── chat <upstream-model>     (CLIENT   — hop #1, routing/destination attrs)
//! ├── chat <upstream-model>     (CLIENT   — failover hop, etc.)
//! └── settle                    (INTERNAL — settlement summary, brief)
//! ```
//!
//! Span names follow the GenAI semconv: `{gen_ai.operation.name} {gen_ai.request.model}`.
//!
//! The single gen_ai *generation* per request lives on the root `chat` span:
//! only it carries `gen_ai.*` attributes. The auxiliary spans (`route`, the
//! per-hop CLIENT spans, `settle`) carry only `bitrouter.*` / `server.*`
//! attributes. This keeps a gen_ai-aware backend from rendering an auxiliary
//! span as its own event and double-counting per-request telemetry.
//!
//! W3C `traceparent` propagation:
//! - **Inbound**: extracted from request headers at `PreRequest` (the registered
//!   `TraceContextPropagator` parses any `traceparent`).
//! - **Outbound**: injected into upstream HTTP headers at `on_hop_start` via
//!   `PipelineContext::set_outbound_trace_headers`, picked up by the executor
//!   before the request is sent.
//!
//! Specs:
//! - GenAI semantic conventions: <https://opentelemetry.io/docs/specs/semconv/gen-ai/>
//! - W3C Trace Context: <https://www.w3.org/TR/trace-context/>
//!
//! In-flight spans are tracked in a [`DashMap`] keyed by request id, not a global
//! `Mutex<HashMap>`. The previous draft held a process-wide mutex across every
//! stream part on the hot path.

#[cfg(test)]
use bitrouter_ai::conversion::protocol::SseEvent;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dashmap::DashMap;
use opentelemetry::trace::TracerProvider as _;
use opentelemetry::{
    Context, InstrumentationScope, KeyValue, global,
    propagation::{Extractor, Injector},
    trace::{Span, SpanKind, Status, TraceContextExt, Tracer},
};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::span_processor_with_async_runtime::BatchSpanProcessor;
use opentelemetry_sdk::trace::{
    BatchConfigBuilder, RandomIdGenerator, Sampler, SdkTracerProvider, Tracer as SdkTracer,
};
use opentelemetry_semantic_conventions::SCHEMA_URL;
use opentelemetry_semantic_conventions::attribute::{SERVICE_NAME, SERVICE_VERSION};
use serde::{Deserialize, Serialize};

use crate::gateway::pipeline::context::{PipelineContext, StreamContext};
use crate::gateway::pipeline::hooks::{
    HopOutcome, ObserveHook, Phase, RequestOutcome, StreamHopOutcome,
};
use crate::gateway::pipeline::stream::StreamInterest;
use crate::gateway::pipeline::types::{ExecutionResult, RoutingTarget};
use bitrouter_ai::conversion::protocol::responses::encode_gateway_continuation_id;
use bitrouter_ai::types::{ApiProtocol, Content, Prompt, StreamPart};

use crate::gateway::observability::span_attributes::SpanAttributes;
#[cfg(feature = "otel-http")]
use crate::telemetry::bearer::TelemetryBearer;
use crate::telemetry::cardinality::CardinalityLimiter;
use crate::telemetry::config::{ContentCaptureMode, OtelConfig, SamplerKind};
use crate::telemetry::processor_runtime::ProcessorRuntime;

/// HTTP header extractor for W3C trace context propagation
/// (<https://www.w3.org/TR/trace-context/>). Used on inbound headers.
struct HeaderExtractor<'a>(&'a http::HeaderMap);

impl<'a> Extractor for HeaderExtractor<'a> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|v| v.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(http::HeaderName::as_str).collect()
    }
}

/// HTTP header injector for W3C trace context propagation
/// (<https://www.w3.org/TR/trace-context/>). Used to write `traceparent` /
/// `tracestate` into outbound headers before issuing an upstream request.
struct HeaderInjector<'a>(&'a mut http::HeaderMap);

impl<'a> Injector for HeaderInjector<'a> {
    fn set(&mut self, key: &str, value: String) {
        if let (Ok(name), Ok(val)) = (
            http::HeaderName::from_bytes(key.as_bytes()),
            http::HeaderValue::from_str(&value),
        ) {
            self.0.insert(name, val);
        }
    }
}

/// In-flight per-request span state. The root `chat` INTERNAL span lives in
/// `context`; the most recent hop's CLIENT span (open across the upstream
/// call) lives in `hop` when present.
struct SpanEntry {
    // GC only needs ownership liveness, not the recursive tenant service graph.
    execution: Option<std::sync::Weak<dyn Send + Sync>>,
    context: Context,
    created_at: Instant,
    hop: Option<HopState>,
    /// Assistant text assembled from streamed `TextDelta` parts. The streaming
    /// path does not reconstruct response content in the IR (only usage is
    /// folded back — see `PipelineContext::settlement_context`), so for a
    /// streamed response this is the only source of `gen_ai.output.messages`.
    /// Empty for non-streaming requests, whose content comes from the IR.
    stream_text: Mutex<String>,
    /// Reasoning / thinking text assembled from streamed `ReasoningDelta` parts.
    /// Kept distinct from `stream_text` so it is rendered as a separate
    /// `reasoning` block and never merged into the visible answer.
    stream_reasoning: Mutex<String>,
    /// Small native handles observed only on this stream. Never stores media.
    stream_identity_redactor: Mutex<crate::gateway::model::diagnostics::DiagnosticRedactor>,
}

/// In-flight per-hop span state — created on `on_hop_start`. Non-streaming
/// hops are consumed by `on_hop_end`; a streaming hop remains open across the
/// response body and is consumed by `on_request_end`.
struct HopState {
    context: Context,
    operational: Option<std::sync::Weak<crate::tenancy::operational::Hop>>,
}

/// OpenTelemetry exporter with multi-tenant attribution.
pub struct OtelExporter {
    tracer: SdkTracer,
    provider: SdkTracerProvider,
    metrics: Option<crate::telemetry::metrics::OtelMetrics>,

    /// Snapshot of the config the exporter was built from. Kept so
    /// `status()` can report what's wired without re-reading the YAML.
    config: OtelConfig,

    /// Cardinality limiters — applied to *metric* attributes only. Spans
    /// carry raw values: cardinality is a metrics-storage concern, not a
    /// tracing one, and capping spans loses per-tenant debug fidelity.
    api_key_limiter: Arc<CardinalityLimiter>,
    user_id_limiter: Arc<CardinalityLimiter>,

    /// In-flight spans, keyed by request id.
    active_spans: Arc<DashMap<String, SpanEntry>>,

    /// Maximum time to keep a span before automatic cleanup.
    span_timeout: Duration,

    /// Cache the original shutdown result; repeated calls never turn an earlier
    /// failure into a successful teardown or start another SDK shutdown.
    shutdown_once: OnceLock<ShutdownReport>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct ProviderShutdown {
    pub flush_failed: bool,
    pub shutdown_failed: bool,
}

impl ProviderShutdown {
    fn is_clean(self) -> bool {
        !self.flush_failed && !self.shutdown_failed
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ShutdownReport {
    traces: ProviderShutdown,
    metrics: Option<ProviderShutdown>,
}

impl ShutdownReport {
    pub(crate) fn is_clean(self) -> bool {
        self.traces.is_clean() && self.metrics.is_none_or(ProviderShutdown::is_clean)
    }
}

impl OtelExporter {
    /// Create a new exporter, install the W3C propagator globally, and build
    /// a per-exporter `TracerProvider` (not installed globally — we hand out
    /// our own `BoxedTracer`).
    ///
    /// With `otel-http`, `bearer` is an optional live source for account-attributed
    /// telemetry: when `Some`, the OTLP/HTTP transport resolves a fresh
    /// `Authorization` per export (refreshing as needed), so attribution
    /// survives access-token expiry without a daemon restart. `None` keeps the
    /// static-header behaviour (an explicit `config.bearer_token`, or anonymous).
    /// The gRPC transport uses only the configured static headers and token.
    pub fn new(
        config: OtelConfig,
        #[cfg(feature = "otel-http")] bearer: Option<Arc<dyn TelemetryBearer>>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let config = config.with_env_overrides();

        // Install the W3C TraceContext propagator so inbound `traceparent`
        // can actually be extracted. Without this, `get_text_map_propagator`
        // returns a no-op and propagation is silently dropped.
        global::set_text_map_propagator(TraceContextPropagator::new());

        Self::build(
            config,
            #[cfg(feature = "otel-http")]
            bearer,
            ProcessorRuntime::new,
        )
    }

    fn build(
        config: OtelConfig,
        #[cfg(feature = "otel-http")] bearer: Option<Arc<dyn TelemetryBearer>>,
        runtime: impl Fn() -> ProcessorRuntime,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        // Tokio's bounded channel panics outside this range. Validate before
        // either SDK processor starts: unwinding a partially built provider
        // can synchronously wait on its worker on the same runtime thread.
        // https://docs.rs/tokio/latest/tokio/sync/mpsc/fn.channel.html#panics
        if !(1..=tokio::sync::Semaphore::MAX_PERMITS).contains(&config.traces.batch.max_queue_size)
        {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "OpenTelemetry trace queue capacity is outside the supported range",
            )
            .into());
        }
        let resource = build_resource(&config);

        // Transport (OTLP/HTTP vs OTLP/gRPC) is chosen at compile time by the
        // crate's feature flags — see `crate::telemetry::transport`.
        let span_exporter = crate::telemetry::transport::span_exporter(
            &config,
            #[cfg(feature = "otel-http")]
            bearer,
        )?;

        // All fallible transport construction precedes the trace processor.
        // Metrics construction has no fallible steps after its reader starts.
        // An invalid metrics transport must not orphan a running trace worker.
        let api_key_limiter = Arc::new(CardinalityLimiter::new(config.metrics.api_key_id_cap));
        let user_id_limiter = Arc::new(CardinalityLimiter::new(config.metrics.user_id_cap));
        let metrics = if config.metrics.enabled {
            Some(crate::telemetry::metrics::OtelMetrics::new(
                &config,
                resource.clone(),
                Arc::clone(&api_key_limiter),
                Arc::clone(&user_id_limiter),
                runtime(),
            )?)
        } else {
            None
        };
        let batch_config = BatchConfigBuilder::default()
            .with_max_queue_size(config.traces.batch.max_queue_size)
            .with_scheduled_delay(Duration::from_millis(config.traces.batch.flush_ms))
            .build();
        let processor = BatchSpanProcessor::builder(span_exporter, runtime())
            .with_batch_config(batch_config)
            .build();

        let provider = SdkTracerProvider::builder()
            .with_span_processor(processor)
            .with_sampler(build_sampler(&config))
            .with_id_generator(RandomIdGenerator::default())
            .with_resource(resource.clone())
            .build();
        // Versioned instrumentation scope so backends can filter spans by
        // instrumentation library + version. Schema URL pins the semantic
        // conventions snapshot the exporter targets.
        //
        // Spec: https://opentelemetry.io/docs/specs/otel/glossary/#instrumentation-scope
        //
        // wire-visible: do not rename — this string lands on every exported
        // span as `scope.name`, and backend dashboards plus collector routing
        // rules select on it. Renaming it (e.g. to follow the crate this
        // module happens to live in) silently breaks them.
        let scope = InstrumentationScope::builder("io.bitrouter.observe")
            .with_version(env!("CARGO_PKG_VERSION"))
            .with_schema_url(SCHEMA_URL)
            .build();
        let tracer = provider.tracer_with_scope(scope);

        Ok(Self {
            tracer,
            provider,
            metrics,
            config,
            api_key_limiter,
            user_id_limiter,
            active_spans: Arc::new(DashMap::new()),
            span_timeout: Duration::from_secs(300),
            shutdown_once: OnceLock::new(),
        })
    }

    /// Clone the underlying OTel SDK tracer. Used by
    /// [`crate::telemetry::subscriber::tracing_subscriber_layer`] to build the
    /// `tracing` ↔ OTel bridge. The SDK tracer stays internal to telemetry.
    pub(crate) fn tracer_clone(&self) -> SdkTracer {
        self.tracer.clone()
    }

    /// The longest content attribute in bytes when content capture is
    /// [`ContentCaptureMode::Full`], or `None` when content stays out of
    /// telemetry. The sandbox audit trail's span events follow it.
    #[cfg(feature = "server-tools")]
    pub(crate) fn content_capture_limit(&self) -> Option<usize> {
        (self.config.content_capture == ContentCaptureMode::Full)
            .then_some(self.config.content_attr_max_bytes)
    }

    /// Snapshot of what's wired — fed to `bro observe status` via
    /// the daemon control socket. Cheap to call; no allocation beyond the
    /// owned strings.
    pub fn status(&self) -> OtelStatus {
        OtelStatus {
            compiled_in: true,
            exporter_wired: true,
            endpoint: Some(self.config.endpoint.clone()),
            header_count: self.config.headers.len(),
            service_name: Some(self.config.service_name.clone()),
            resource_attribute_count: self.config.resource_attributes.len(),
            sampler: Some(sampler_kind_str(self.config.sampler).to_string()),
            sampler_arg: self.config.sampler_arg,
            metrics_enabled: self.config.metrics.enabled,
            api_key_count: self.api_key_limiter.cardinality(),
            api_key_cap: self.config.metrics.api_key_id_cap,
            user_id_count: self.user_id_limiter.cardinality(),
            user_id_cap: self.config.metrics.user_id_cap,
            active_spans: self.active_spans.len(),
        }
    }

    /// Flush and shut down both the tracer and the metric provider.
    ///
    /// **Synchronous** — must be driven from a context that can park: a
    /// dedicated thread, `tokio::task::spawn_blocking`, or a non-async `main`.
    /// The SDK waits synchronously for its background processor to acknowledge
    /// flush and shutdown messages, so the `OtelObserveHook` adapter wraps this
    /// method in `spawn_blocking` for the async path.
    ///
    /// Idempotent: subsequent calls reuse the original outcome and do not start
    /// another SDK shutdown. Failures are logged and remain recorded.
    pub fn shutdown(&self) {
        let report = self.shutdown_recorded(true);
        if !report.is_clean() {
            tracing::warn!(?report, "OpenTelemetry shutdown reported a failure");
        }
    }

    pub(crate) fn shutdown_recorded(&self, flush: bool) -> ShutdownReport {
        *self.shutdown_once.get_or_init(|| {
            // Always request shutdown, even when an explicit flush failed.
            // https://docs.rs/opentelemetry_sdk/0.32.1/opentelemetry_sdk/trace/struct.SdkTracerProvider.html
            let traces = ProviderShutdown {
                flush_failed: flush && self.provider.force_flush().is_err(),
                shutdown_failed: self.provider.shutdown().is_err(),
            };
            let metrics = self.metrics.as_ref().map(|metrics| metrics.shutdown(flush));
            ShutdownReport { traces, metrics }
        })
    }

    #[cfg(all(test, feature = "otel-http"))]
    pub(crate) fn collect_receipts_for_test(&self) -> anyhow::Result<()> {
        let metrics = self
            .metrics
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing test metrics"))?;
        metrics.collect_receipts_for_test()?;
        Ok(())
    }

    pub(crate) fn receipt_observer(
        &self,
        config: &super::receipt_latency::Config,
    ) -> anyhow::Result<super::receipt_latency::Sink> {
        if !config.enabled {
            return Ok(super::receipt_latency::Sink::default());
        }
        let metrics = self
            .metrics
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("receipt latency requires enabled OTLP metrics"))?;
        Ok(metrics.receipt_observer(config))
    }

    /// Inspect the first shutdown outcome; never flush again to hide failure.
    pub(crate) fn recorded_shutdown_is_clean(&self) -> bool {
        self.shutdown_once
            .get()
            .is_some_and(|report| report.is_clean())
    }

    fn gc_expired_spans(&self) {
        let now = Instant::now();
        let timeout = self.span_timeout;
        self.active_spans.retain(|_, entry| {
            entry
                .execution
                .as_ref()
                .is_some_and(|owner| owner.strong_count() > 0)
                || now.duration_since(entry.created_at) < timeout
        });
    }
}

/// Serializable snapshot of the OTel exporter's state. Returned by
/// [`OtelExporter::status`] and surfaced through the daemon control socket
/// for `bro observe status`. Field names match the YAML / env-var
/// vocabulary so the output reads as "this is what the exporter sees."
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OtelStatus {
    /// Whether the `otel` feature was compiled in. Always `true` on a
    /// snapshot produced by an `OtelExporter`; the daemon may emit a
    /// snapshot with `compiled_in: false` when the feature is off.
    pub compiled_in: bool,
    /// Whether an exporter is actually wired (YAML / env opt-in fired).
    pub exporter_wired: bool,
    /// OTLP/HTTP+protobuf endpoint.
    pub endpoint: Option<String>,
    /// Number of additional headers configured (count only; values not
    /// surfaced to avoid leaking credentials).
    pub header_count: usize,
    /// Service name reported on the resource.
    pub service_name: Option<String>,
    /// Number of `OTEL_RESOURCE_ATTRIBUTES` entries merged in.
    pub resource_attribute_count: usize,
    /// Sampler kind (e.g. `parentbased_always_on`).
    pub sampler: Option<String>,
    /// Sampler ratio argument (only set for `*_traceidratio`).
    pub sampler_arg: Option<f64>,
    /// Whether metrics export is enabled.
    pub metrics_enabled: bool,
    /// Distinct `api_key_id` values currently seen by the cardinality
    /// limiter.
    pub api_key_count: usize,
    /// Cardinality cap for the `api_key_id` metric dimension.
    pub api_key_cap: usize,
    /// Distinct `user_id` values currently seen.
    pub user_id_count: usize,
    /// Cardinality cap for the `user_id` metric dimension.
    pub user_id_cap: usize,
    /// Number of in-flight spans currently tracked.
    pub active_spans: usize,
}

fn sampler_kind_str(s: SamplerKind) -> &'static str {
    match s {
        SamplerKind::AlwaysOn => "always_on",
        SamplerKind::AlwaysOff => "always_off",
        SamplerKind::TraceIdRatio => "traceidratio",
        SamplerKind::ParentBasedAlwaysOn => "parentbased_always_on",
        SamplerKind::ParentBasedAlwaysOff => "parentbased_always_off",
        SamplerKind::ParentBasedTraceIdRatio => "parentbased_traceidratio",
    }
}

/// Transparent newtype around `Arc<OtelExporter>` so the same exporter
/// instance can be registered with the pipeline builder *and* held by
/// the daemon dispatcher for `observe status` queries. Without this, the
/// builder's `observe_hook(impl ObserveHook + 'static)` would move the
/// exporter in, making it unreachable from anywhere else.
///
/// The newtype is kept even though `ObserveHook` and `OtelExporter` are now
/// both local to this crate, so `impl ObserveHook for Arc<OtelExporter>`
/// would compile. It stays because it is the shipped public API and because
/// a blanket impl on `Arc<OtelExporter>` would silently make *every* shared
/// exporter handle a hook, which is not the intent: registration should be
/// an explicit act at one call site.
pub struct OtelObserveHook(Arc<OtelExporter>);

impl OtelObserveHook {
    /// Build a hook handle from a shared exporter.
    pub fn new(exporter: Arc<OtelExporter>) -> Self {
        Self(exporter)
    }
}

#[async_trait]
impl ObserveHook for OtelObserveHook {
    async fn on_request_start(&self, ctx: &PipelineContext) {
        self.0.on_request_start(ctx).await
    }

    async fn after_phase(&self, phase: Phase, ctx: &PipelineContext) {
        self.0.after_phase(phase, ctx).await
    }

    async fn on_hop_start(&self, ctx: &PipelineContext, target: &RoutingTarget) {
        self.0.on_hop_start(ctx, target).await
    }

    async fn on_hop_end(
        &self,
        ctx: &PipelineContext,
        target: &RoutingTarget,
        outcome: HopOutcome<'_>,
    ) {
        self.0.on_hop_end(ctx, target, outcome).await
    }

    fn on_stream_hop_end(
        &self,
        request_id: &str,
        target: &RoutingTarget,
        outcome: StreamHopOutcome<'_>,
        duration_ms: u64,
    ) {
        self.0
            .on_stream_hop_end(request_id, target, outcome, duration_ms)
    }

    fn stream_interest(&self) -> StreamInterest {
        self.0.stream_interest()
    }

    async fn on_stream_part(&self, ctx: &StreamContext, part: &StreamPart) {
        self.0.on_stream_part(ctx, part).await
    }

    async fn on_request_end(&self, ctx: &PipelineContext, outcome: &RequestOutcome) {
        self.0.on_request_end(ctx, outcome).await
    }
}

impl OtelExporter {
    fn start_request_span(&self, ctx: &PipelineContext) {
        if self.active_spans.contains_key(ctx.request_id()) {
            return;
        }

        // Parent resolution, in precedence order. Two of these are ingress
        // spans created by a host; the third is the wire.
        //
        // 1. `Context::current()` — an OTel-native ingress span, which is what
        //    `otel::http_layer` now publishes for the request future. No
        //    `tracing` subscriber is involved, so no `RUST_LOG` filter can
        //    suppress it.
        // 2. The `tracing` ↔ OTel bridge. **Kept deliberately, and not
        //    dead code**: a host that builds its own ingress span as a
        //    `tracing` span and installs `otel::subscriber` reaches us only
        //    here. Removing the bridge would silently export orphaned model
        //    roots for those hosts. See `specs/behavior/gateway/observability.md`.
        // 3. The inbound `traceparent`, for a deployment with no ingress span
        //    of its own.
        let parent_context = {
            let native_cx = Context::current();
            if native_cx.span().span_context().is_valid() {
                native_cx
            } else {
                use tracing_opentelemetry::OpenTelemetrySpanExt as _;
                let bridge_cx = tracing::Span::current().context();
                if bridge_cx.span().span_context().is_valid() {
                    bridge_cx
                } else {
                    global::get_text_map_propagator(|p| p.extract(&HeaderExtractor(ctx.headers())))
                }
            }
        };

        let model = ctx.model().to_string();
        let operation = match ctx.operation() {
            bitrouter_ai::types::ModelOperation::Generation => "chat",
            bitrouter_ai::types::ModelOperation::Decisions => "decisions",
        };
        let span_name = format!("{operation} {model}");
        let mut attributes = vec![
            KeyValue::new("bitrouter.request_id", ctx.request_id().to_string()),
            KeyValue::new(
                "bitrouter.api_key_id",
                ctx.caller().api_key_id().to_string(),
            ),
            KeyValue::new("bitrouter.user_id", ctx.caller().user_id().to_string()),
            KeyValue::new("gen_ai.operation.name", operation),
            KeyValue::new(
                "bitrouter.operation",
                if operation == "chat" {
                    "generation"
                } else {
                    "decisions"
                },
            ),
            KeyValue::new("gen_ai.request.model", model),
        ];
        if let Some(protocol) = ctx.inbound_protocol() {
            attributes.push(KeyValue::new(
                "bitrouter.inbound_protocol",
                protocol.as_str().to_owned(),
            ));
        }
        if let Some(prompt) = ctx.generation_prompt() {
            attributes.extend(request_param_attrs(prompt));
        }
        let execution = ctx.extension::<crate::tenancy::execution::TenantExecution>();
        if let Some(execution) = &execution {
            attributes.extend(super::tenant::scope(execution));
        }

        let builder = self
            .tracer
            .span_builder(span_name)
            .with_kind(SpanKind::Internal)
            .with_attributes(attributes);
        let span = if parent_context.span().span_context().is_valid() {
            builder.start_with_context(&self.tracer, &parent_context)
        } else {
            builder.start(&self.tracer)
        };

        self.active_spans.insert(
            ctx.request_id().to_string(),
            SpanEntry {
                execution: execution.map(|execution| {
                    let owner: Arc<dyn Send + Sync> = execution;
                    Arc::downgrade(&owner)
                }),
                context: Context::current_with_span(span),
                created_at: Instant::now(),
                hop: None,
                stream_text: Mutex::new(String::new()),
                stream_reasoning: Mutex::new(String::new()),
                stream_identity_redactor: Mutex::new(Default::default()),
            },
        );
        self.gc_expired_spans();
    }

    fn finish_stream_hop(&self, request_id: &str, outcome: StreamHopOutcome<'_>, duration_ms: u64) {
        let hop = {
            let Some(mut entry) = self.active_spans.get_mut(request_id) else {
                return;
            };
            let Some(hop) = entry.hop.take() else {
                return;
            };
            hop
        };

        let span = hop.context.span();
        if let Some(operational) = hop.operational.as_ref().and_then(std::sync::Weak::upgrade) {
            super::tenant::finish(&span, &operational);
        }
        span.set_attribute(KeyValue::new(
            "bitrouter.upstream_duration_ms",
            i64::try_from(duration_ms).unwrap_or(i64::MAX),
        ));
        match outcome {
            StreamHopOutcome::Completed => span.set_status(Status::Ok),
            StreamHopOutcome::Failed(error) => {
                let error_class = error_type(error);
                span.set_attribute(KeyValue::new("error.type", error_class.clone()));
                span.add_event(
                    "exception",
                    vec![
                        KeyValue::new("exception.type", error_class),
                        KeyValue::new("exception.message", error.to_string()),
                    ],
                );
                span.set_status(Status::error(error.to_string()));
            }
            StreamHopOutcome::Dropped => {
                span.set_attribute(KeyValue::new("error.type", "stream_dropped"));
                span.set_status(Status::error("stream_dropped"));
            }
        }
        span.end();
    }
}

#[async_trait]
impl ObserveHook for OtelExporter {
    async fn on_request_start(&self, ctx: &PipelineContext) {
        self.start_request_span(ctx);
    }

    async fn after_phase(&self, phase: Phase, ctx: &PipelineContext) {
        match phase {
            Phase::PreRequest => self.start_request_span(ctx),
            Phase::Route => {
                // Brief INTERNAL span recording the routing decision. Parented
                // to the root `chat` span.
                if let Some(entry) = self.active_spans.get(ctx.request_id()) {
                    let mut span = self
                        .tracer
                        .span_builder("route")
                        .with_kind(SpanKind::Internal)
                        .start_with_context(&self.tracer, &entry.context);
                    if let Some(chain) = &ctx.route_chain {
                        span.set_attribute(KeyValue::new(
                            "bitrouter.route_chain_length",
                            chain.len() as i64,
                        ));
                        if let Some(head) = chain.first() {
                            span.set_attribute(KeyValue::new(
                                "bitrouter.route_head_provider",
                                head.provider_name.clone(),
                            ));
                            span.set_attribute(KeyValue::new(
                                "bitrouter.route_head_model",
                                head.service_id.clone(),
                            ));
                        }
                    }
                    span.end();
                }
            }
            Phase::Execution => {
                // Per-hop CLIENT spans cover what the old `bitrouter.execution`
                // span did, with one span per upstream attempt. No work here.
            }
            Phase::Settlement => {
                // Brief INTERNAL span recording the settlement summary (the
                // resolved provider / model / account). Parented to the root
                // `chat` span.
                //
                // This span carries only `bitrouter.*` attributes — never
                // `gen_ai.*`. The single gen_ai generation per request lives on
                // the root `chat` span, which already records the aggregate
                // `gen_ai.usage.*` in `on_request_end`. A gen_ai-aware backend
                // keeps any span whose attribute keys start with `gen_ai.` and
                // renders it as its own event; stamping usage here too would
                // surface `settle` as a spurious second event and double the
                // per-request telemetry cost. Same invariant as the per-hop
                // CLIENT span (see `build_hop_client_attrs`).
                if let Some(entry) = self.active_spans.get(ctx.request_id())
                    && let Some(result) = &ctx.execution_result
                {
                    let mut span = self
                        .tracer
                        .span_builder("settle")
                        .with_kind(SpanKind::Internal)
                        .start_with_context(&self.tracer, &entry.context);
                    span.set_attribute(KeyValue::new(
                        "bitrouter.provider_id",
                        result.provider_id.clone(),
                    ));
                    span.set_attribute(KeyValue::new(
                        "bitrouter.model_id",
                        result.model_id.clone(),
                    ));
                    if let Some(label) = &result.account_label {
                        span.set_attribute(KeyValue::new("bitrouter.account_label", label.clone()));
                    }
                    span.end();
                }
            }
        }
    }

    async fn on_hop_start(&self, ctx: &PipelineContext, target: &RoutingTarget) {
        let Some(mut entry) = self.active_spans.get_mut(ctx.request_id()) else {
            return;
        };

        let operation = if target.api_protocol == ApiProtocol::Decisions {
            "decisions"
        } else {
            "chat"
        };
        let span_name = format!("{operation} {}", target.service_id);
        let mut attrs = build_hop_client_attrs(target);
        let execution = ctx.extension::<crate::tenancy::execution::TenantExecution>();
        if let Some(execution) = &execution {
            attrs.extend(super::tenant::scope(execution));
        }
        let operational = execution.and_then(|execution| execution.current_hop());

        let span = self
            .tracer
            .span_builder(span_name)
            .with_kind(SpanKind::Client)
            .with_attributes(attrs)
            .start_with_context(&self.tracer, &entry.context);
        let hop_context = entry.context.clone().with_span(span);
        if let Some(operational) = &operational {
            super::tenant::ordinal(&hop_context.span(), operational);
        }

        // Inject W3C `traceparent` / `tracestate` into a fresh header map and
        // hand it to the SDK; the executor merges it into the upstream HTTP
        // request just before sending. Spec: https://www.w3.org/TR/trace-context/
        let mut headers = http::HeaderMap::new();
        global::get_text_map_propagator(|p| {
            p.inject_context(&hop_context, &mut HeaderInjector(&mut headers));
        });
        ctx.set_outbound_trace_headers(headers);

        let previous_hop = entry.hop.replace(HopState {
            context: hop_context,
            operational: operational.as_ref().map(Arc::downgrade),
        });
        drop(entry);

        // A server-tool stream may open multiple upstream turns inside one
        // caller-visible response. Starting the next turn is the terminal
        // boundary for the previous successful CLIENT span.
        if let Some(previous_hop) = previous_hop {
            let previous_span = previous_hop.context.span();
            if let Some(operational) = previous_hop
                .operational
                .as_ref()
                .and_then(std::sync::Weak::upgrade)
            {
                super::tenant::finish(&previous_span, &operational);
            }
            previous_span.set_status(Status::Ok);
            previous_span.end();
        }
    }

    async fn on_hop_end(
        &self,
        ctx: &PipelineContext,
        _target: &RoutingTarget,
        outcome: HopOutcome<'_>,
    ) {
        // A successful stream handshake only means response headers arrived.
        // Keep the CLIENT span open across the response body; `on_request_end`
        // closes it with the finalized execution result and terminal outcome.
        if matches!(outcome, HopOutcome::StreamStarted) {
            return;
        }

        // Borrow the map only long enough to take the hop state. Holding the
        // DashMap guard across the span work would serialise unrelated
        // requests sharing a shard.
        let hop = {
            let Some(mut entry) = self.active_spans.get_mut(ctx.request_id()) else {
                return;
            };
            let Some(hop) = entry.hop.take() else {
                return;
            };
            hop
        };

        // Close the hop CLIENT span. Access via `Context::span()` instead of
        // attaching the context + `get_active_span` — same effect, fewer
        // moving parts. `SpanRef`'s mutation methods are `&self`.
        let hop_span = hop.context.span();
        if let Some(operational) = hop.operational.as_ref().and_then(std::sync::Weak::upgrade) {
            super::tenant::finish(&hop_span, &operational);
        }
        match outcome {
            HopOutcome::Generated(result) => {
                set_hop_client_attrs(&hop_span, result);
                hop_span.set_status(Status::Ok);
            }
            HopOutcome::StreamStarted => unreachable!("stream start returned above"),
            HopOutcome::Failed(err) => {
                let err_class = error_type(err);
                hop_span.set_attribute(KeyValue::new("error.type", err_class.clone()));
                // OTel exception semconv:
                // https://opentelemetry.io/docs/specs/semconv/exceptions/
                hop_span.add_event(
                    "exception",
                    vec![
                        KeyValue::new("exception.type", err_class),
                        KeyValue::new("exception.message", err.to_string()),
                    ],
                );
                hop_span.set_status(Status::error(err.to_string()));
            }
        }
        hop_span.end();
    }

    fn on_stream_hop_end(
        &self,
        request_id: &str,
        _target: &RoutingTarget,
        outcome: StreamHopOutcome<'_>,
        duration_ms: u64,
    ) {
        self.finish_stream_hop(request_id, outcome, duration_ms);
    }

    fn stream_interest(&self) -> StreamInterest {
        StreamInterest::all()
    }

    async fn on_stream_part(&self, ctx: &StreamContext, part: &StreamPart) {
        if let Some(metrics) = &self.metrics {
            metrics.record_stream_part(part);
        }

        if let Some(entry) = self.active_spans.get(&ctx.request_id) {
            match part {
                StreamPart::ToolCallDelta {
                    name: Some(name), ..
                } => {
                    let _guard = entry.context.clone().attach();
                    opentelemetry::trace::get_active_span(|span| {
                        span.add_event(
                            "tool_call.started",
                            vec![KeyValue::new("tool.name", name.clone())],
                        );
                    });
                }
                StreamPart::ResponseStarted {
                    id,
                    source_protocol,
                }
                | StreamPart::ResponseCompleted {
                    id,
                    source_protocol,
                    ..
                } => {
                    let observable_id = if *source_protocol == ApiProtocol::Responses {
                        encode_gateway_continuation_id(&ctx.request_id).ok()
                    } else {
                        Some(id.clone())
                    };
                    if let Some(observable_id) = observable_id {
                        entry
                            .context
                            .span()
                            .set_attribute(KeyValue::new("gen_ai.response.id", observable_id));
                    }
                }
                StreamPart::TextDelta { text }
                    if self.config.content_capture == ContentCaptureMode::Full =>
                {
                    // The streaming path does not reconstruct response content
                    // in the IR, so assemble the assistant text from the deltas
                    // here; `on_request_end` renders it as
                    // `gen_ai.output.messages` when the IR content is empty.
                    if let Ok(mut buf) = entry.stream_text.lock() {
                        buf.push_str(text);
                    }
                }
                StreamPart::ReasoningDelta { text, .. }
                    if self.config.content_capture == ContentCaptureMode::Full =>
                {
                    // Reasoning is assembled separately so it renders as its own
                    // `reasoning` block, never merged into the visible answer.
                    if let Ok(mut buf) = entry.stream_reasoning.lock() {
                        buf.push_str(text);
                    }
                }
                StreamPart::ResponsesVideo { video, .. }
                    if self.config.content_capture == ContentCaptureMode::Full =>
                {
                    if let Ok(mut redactor) = entry.stream_identity_redactor.lock() {
                        redactor.capture_video_identities(video);
                    }
                }
                _ => {
                    // Token usage from `StreamPart::Usage` is intentionally
                    // NOT written to the span here. The GenAI semconv does
                    // not define a per-delta usage attribute, and
                    // last-write-wins on a span attribute would be
                    // meaningless. Final aggregate usage is recorded once on
                    // the terminal `on_request_end`.
                }
            }
        }
    }

    async fn on_request_end(&self, ctx: &PipelineContext, outcome: &RequestOutcome) {
        // `DashMap::remove` returns `Option<(K, V)>`.
        let Some((_, entry)) = self.active_spans.remove(ctx.request_id()) else {
            // No matching span — request may have failed before `PreRequest`
            // or been GC'd. Still record metrics below.
            if let Some(metrics) = &self.metrics {
                metrics.record_request(ctx, outcome);
            }
            return;
        };

        let _guard = entry.context.clone().attach();
        if let Some(execution) = ctx.extension::<crate::tenancy::execution::TenantExecution>()
            && let Some(hop) = execution.current_hop()
        {
            super::tenant::ordinal(&entry.context.span(), &hop);
        }
        // Assistant text / reasoning assembled from streamed deltas (empty for
        // non-streaming requests, whose content is reconstructed in the IR).
        let streamed_output = entry
            .stream_text
            .lock()
            .map(|buf| buf.clone())
            .unwrap_or_default();
        let streamed_reasoning = entry
            .stream_reasoning
            .lock()
            .map(|buf| buf.clone())
            .unwrap_or_default();

        // Normally the provider body wrapper closes streaming CLIENT spans at
        // EOF/error/drop. Keep this fallback for observers attached to a
        // non-standard executor that did not emit the body-terminal callback.
        if let Some(hop) = &entry.hop {
            let hop_span = hop.context.span();
            if let Some(operational) = hop.operational.as_ref().and_then(std::sync::Weak::upgrade) {
                super::tenant::finish(&hop_span, &operational);
            }
            if let Some(result) = &ctx.execution_result {
                set_hop_client_attrs(&hop_span, result);
            }
            match outcome {
                RequestOutcome::Completed => hop_span.set_status(Status::Ok),
                RequestOutcome::Failed(err) => {
                    let err_class = error_type(err);
                    hop_span.set_attribute(KeyValue::new("error.type", err_class.clone()));
                    hop_span.add_event(
                        "exception",
                        vec![
                            KeyValue::new("exception.type", err_class),
                            KeyValue::new("exception.message", err.to_string()),
                        ],
                    );
                    hop_span.set_status(Status::error(err.to_string()));
                }
                RequestOutcome::ClientDisconnected => {
                    hop_span.set_attribute(KeyValue::new("error.type", "client_disconnected"));
                    hop_span.set_status(Status::error("client_disconnected"));
                }
            }
            hop_span.end();
        }

        opentelemetry::trace::get_active_span(|span| {
            // PostHog's "URL / Screen" column reads `$screen_name`. Set it once,
            // here at request end, to the resolved `<provider>/<model>` route —
            // or the requested model when no provider was reached (early
            // failure) — so the column is informative and never blank. Setting
            // it once avoids duplicate attribute keys on the span.
            let screen_name = match &ctx.execution_result {
                Some(result) => format!("{}/{}", result.provider_id, result.model_id),
                None => ctx.model().to_string(),
            };
            span.set_attribute(KeyValue::new("$screen_name", screen_name));
            span.set_attribute(KeyValue::new(
                "bitrouter.request_duration_ms",
                i64::try_from(ctx.request_duration_ms()).unwrap_or(i64::MAX),
            ));
            if let Some(target) = ctx.serving_target() {
                span.set_attribute(KeyValue::new(
                    "bitrouter.outbound_protocol",
                    target.api_protocol.as_str().to_owned(),
                ));
            }
            if let Some(result) = &ctx.execution_result {
                span.set_attribute(KeyValue::new(
                    "bitrouter.provider_id",
                    result.provider_id.clone(),
                ));
                span.set_attribute(KeyValue::new("bitrouter.model_id", result.model_id.clone()));
                if let Some(upstream_duration_ms) = result.upstream_duration_ms {
                    span.set_attribute(KeyValue::new(
                        "bitrouter.upstream_duration_ms",
                        upstream_duration_ms as i64,
                    ));
                }
                if let Some(label) = &result.account_label {
                    span.set_attribute(KeyValue::new("bitrouter.account_label", label.clone()));
                }

                // GenAI semconv. `gen_ai.provider.name` is the spec's
                // current key (replaces the older `gen_ai.system`).
                span.set_attribute(KeyValue::new(
                    "gen_ai.provider.name",
                    result.provider_id.clone(),
                ));
                span.set_attribute(KeyValue::new(
                    "gen_ai.response.model",
                    result.model_id.clone(),
                ));
                if let Some(id) = result
                    .result
                    .generation()
                    .and_then(|result| result.response_id.as_ref())
                {
                    let observable_id = match ctx.serving_target() {
                        Some(target) if target.api_protocol == ApiProtocol::Responses => {
                            encode_gateway_continuation_id(ctx.request_id()).ok()
                        }
                        _ => Some(id.clone()),
                    };
                    if let Some(observable_id) = observable_id {
                        span.set_attribute(KeyValue::new("gen_ai.response.id", observable_id));
                    }
                }

                if let Some(usage) = result.result.usage() {
                    span.set_attribute(KeyValue::new(
                        "gen_ai.usage.input_tokens",
                        usage.prompt_tokens as i64,
                    ));
                    span.set_attribute(KeyValue::new(
                        "gen_ai.usage.output_tokens",
                        usage.completion_tokens as i64,
                    ));
                    if usage.reasoning_tokens > 0 {
                        span.set_attribute(KeyValue::new(
                            "gen_ai.usage.reasoning_tokens",
                            usage.reasoning_tokens as i64,
                        ));
                    }
                }

                // Spec: gen_ai.response.finish_reasons is an array of strings.
                if let Some(reason) = result
                    .result
                    .generation()
                    .and_then(|result| result.finish_reason.as_ref())
                {
                    span.set_attribute(KeyValue::new(
                        "gen_ai.response.finish_reasons",
                        opentelemetry::Value::Array(opentelemetry::Array::String(vec![
                            finish_reason_to_str(reason).into(),
                        ])),
                    ));
                }
            }

            if let Some(first_token) = ctx.first_token_timing() {
                span.set_attribute(KeyValue::new(
                    "bitrouter.ttft_ms",
                    first_token.ttft_ms as i64,
                ));
                span.set_attribute(KeyValue::new(
                    "bitrouter.first_token_kind",
                    first_token.kind.as_str(),
                ));
                // GenAI semconv uses seconds for time-to-first-chunk. The SDK
                // source is the first reasoning/text/tool delta, never headers.
                span.set_attribute(KeyValue::new(
                    "gen_ai.response.time_to_first_chunk",
                    first_token.ttft_ms as f64 / 1000.0,
                ));
            }
            if let Some(generation_duration_ms) = ctx.generation_duration_ms() {
                span.set_attribute(KeyValue::new(
                    "bitrouter.generation_duration_ms",
                    generation_duration_ms as i64,
                ));
            }

            // Cloud-forwarded attributes (cost / namespace / routing / …). A
            // `SettlementRecorder` may emit `SpanAttributes`;
            // `PipelineContext::absorb_settlement` folds the settlement bus
            // back into `ctx` before this hook runs, so they're visible here.
            // Generic by design — the emitter names the keys, we just stamp.
            //
            // Generic, but not unbounded: the schema's own vocabulary is
            // reserved (`crate::gateway::observability::schema::ExtensionRegion`). A
            // deployment that stamped `bitrouter.*` or `gen_ai.*` from here
            // would make the span schema deployment-dependent, which is the one
            // property it exists to have. Reserved keys are dropped rather than
            // stamped — and that filter now runs for *every* emitter, not just
            // the first, since the loop below iterates all of them.
            for extra in ctx.get_events::<SpanAttributes>() {
                for (key, value) in &extra.0 {
                    if crate::gateway::observability::schema::is_reserved_attribute_key(key) {
                        // DEBUG, not WARN: this is per-request and on the hot
                        // path, and a deployment that trips it trips it on
                        // every request. The pinned target is how an operator
                        // reaches it.
                        tracing::debug!(
                            target: "bitrouter::observe::span_attributes",
                            key = %key,
                            "dropped a forwarded span attribute: the key is inside the span \
                             schema's reserved region"
                        );
                        continue;
                    }
                    match value {
                        serde_json::Value::String(s) => {
                            span.set_attribute(KeyValue::new(key.clone(), s.clone()));
                        }
                        serde_json::Value::Bool(b) => {
                            span.set_attribute(KeyValue::new(key.clone(), *b));
                        }
                        serde_json::Value::Number(n) => {
                            if let Some(i) = n.as_i64() {
                                span.set_attribute(KeyValue::new(key.clone(), i));
                            } else if let Some(f) = n.as_f64() {
                                span.set_attribute(KeyValue::new(key.clone(), f));
                            }
                        }
                        // null / array / object: not a scalar OTel value — skip.
                        _ => {}
                    }
                }
            }

            // Optional prompt / response content capture (off by default).
            if self.config.content_capture == ContentCaptureMode::Full
                && let Ok(mut redactor) = entry
                    .stream_identity_redactor
                    .lock()
                    .map(|redactor| redactor.clone())
            {
                let input_json = ctx.generation_prompt().and_then(|prompt| {
                    redactor.capture_prompt_continuity(prompt);
                    redactor.capture_prompt_tool_secrets(prompt);
                    captured_content_json(&prompt.messages, &redactor)
                });
                if let Some(json) = input_json {
                    span.set_attribute(KeyValue::new(
                        "gen_ai.input.messages",
                        truncate_utf8(json, self.config.content_attr_max_bytes),
                    ));
                }
                if let Some(request) = ctx.decision_request() {
                    let safety_identifier = request
                        .safety_identifier
                        .as_ref()
                        .and_then(|value| value.as_deref());
                    #[derive(serde::Serialize)]
                    struct InputCapture<'a> {
                        input: &'a bitrouter_ai::decisions::DecisionInput,
                        questions: &'a [bitrouter_ai::decisions::DecisionQuestion],
                    }
                    let input = InputCapture {
                        input: &request.input,
                        questions: &request.questions,
                    };
                    if let Some(json) = captured_decision_content_json(&input, safety_identifier) {
                        span.set_attribute(KeyValue::new(
                            "bitrouter.decisions.input",
                            truncate_utf8(json, self.config.content_attr_max_bytes),
                        ));
                    }
                    if let Some(result) = ctx
                        .execution_result
                        .as_ref()
                        .and_then(|result| result.result.decisions())
                        && let Some(json) =
                            captured_decision_content_json(&result.answers, safety_identifier)
                    {
                        span.set_attribute(KeyValue::new(
                            "bitrouter.decisions.answers",
                            truncate_utf8(json, self.config.content_attr_max_bytes),
                        ));
                    }
                }
                // Response content. The non-streaming path reconstructs it in
                // the IR (`execution_result.content`); the streaming path does
                // not (only usage is folded back), so fall back to the assistant
                // text assembled from the `TextDelta` / `ReasoningDelta` parts.
                // Same wire shape in both cases: a JSON array of `Content` blocks.
                //
                // Streamed tool calls (`ToolCallDelta`) are not yet reassembled
                // here, so a tool-call-only streamed turn carries no output
                // content — a known follow-up (the non-streaming path emits a
                // `Content::ToolCall` block for it).
                let ir_content = ctx
                    .execution_result
                    .as_ref()
                    .and_then(|result| result.result.generation())
                    .map(|result| result.content.as_slice())
                    .unwrap_or_default();
                let output_json = if !ir_content.is_empty() {
                    redactor.capture_content_continuity(ir_content);
                    captured_content_json(ir_content, &redactor)
                } else if !streamed_output.is_empty() || !streamed_reasoning.is_empty() {
                    // Reasoning first, then the answer — matching the IR's
                    // `[Reasoning, Text]` ordering for the non-streaming path.
                    let mut blocks: Vec<Content> = Vec::new();
                    if !streamed_reasoning.is_empty() {
                        blocks.push(Content::Reasoning {
                            text: streamed_reasoning.clone(),
                            provider_metadata: Default::default(),
                            native: None,
                        });
                    }
                    if !streamed_output.is_empty() {
                        blocks.push(Content::Text {
                            text: streamed_output.clone(),
                            provider_metadata: Default::default(),
                        });
                    }
                    captured_content_json(&blocks, &redactor)
                } else {
                    None
                };
                if let Some(json) = output_json {
                    span.set_attribute(KeyValue::new(
                        "gen_ai.output.messages",
                        truncate_utf8(json, self.config.content_attr_max_bytes),
                    ));
                }
            }

            match outcome {
                RequestOutcome::Completed => {
                    span.set_status(Status::Ok);
                    span.set_attribute(KeyValue::new("bitrouter.outcome", "completed"));
                }
                RequestOutcome::Failed(err) => {
                    span.set_status(Status::error(err.to_string()));
                    span.set_attribute(KeyValue::new("bitrouter.outcome", "failed"));
                    // OTel error.type stays as a low-cardinality attribute
                    // (used by metric dimensions); the human-readable error
                    // message moves into a spec-shaped `exception` event,
                    // alongside any future stack trace.
                    //
                    // Spec: https://opentelemetry.io/docs/specs/semconv/exceptions/
                    span.set_attribute(KeyValue::new("error.type", error_type(err)));
                    span.add_event(
                        "exception",
                        vec![
                            KeyValue::new("exception.type", error_type(err)),
                            KeyValue::new("exception.message", err.to_string()),
                        ],
                    );
                }
                RequestOutcome::ClientDisconnected => {
                    span.set_status(Status::error("client_disconnected"));
                    span.set_attribute(KeyValue::new("bitrouter.outcome", "disconnected"));
                    span.set_attribute(KeyValue::new("error.type", "client_disconnected"));
                }
            }
            span.end();
        });

        if let Some(metrics) = &self.metrics {
            metrics.record_request(ctx, outcome);
        }
    }
}

/// Truncate a `String` to at most `max` bytes, backing off to the nearest
/// UTF-8 char boundary so the result is always valid UTF-8.
fn truncate_utf8(mut s: String, max: usize) -> String {
    if s.len() <= max {
        return s;
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
    s
}

fn build_resource(config: &OtelConfig) -> Resource {
    let mut attrs = vec![
        KeyValue::new(SERVICE_NAME, config.service_name.clone()),
        KeyValue::new(SERVICE_VERSION, env!("CARGO_PKG_VERSION")),
    ];
    for (k, v) in &config.resource_attributes {
        // Skip keys we already set explicitly — OTel-spec lets the env var
        // override, but we already merged that into `config.service_name`.
        if k == SERVICE_NAME || k == SERVICE_VERSION {
            continue;
        }
        attrs.push(KeyValue::new(k.clone(), v.clone()));
    }
    Resource::builder_empty()
        .with_schema_url(attrs, SCHEMA_URL)
        .build()
}

fn build_sampler(config: &OtelConfig) -> Sampler {
    let ratio = config.sampler_arg.unwrap_or(1.0).clamp(0.0, 1.0);
    match config.sampler {
        SamplerKind::AlwaysOn => Sampler::AlwaysOn,
        SamplerKind::AlwaysOff => Sampler::AlwaysOff,
        SamplerKind::TraceIdRatio => Sampler::TraceIdRatioBased(ratio),
        SamplerKind::ParentBasedAlwaysOn => Sampler::ParentBased(Box::new(Sampler::AlwaysOn)),
        SamplerKind::ParentBasedAlwaysOff => Sampler::ParentBased(Box::new(Sampler::AlwaysOff)),
        SamplerKind::ParentBasedTraceIdRatio => {
            Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(ratio)))
        }
    }
}

/// Parse a `RoutingTarget`'s api_base into `(server.address, server.port)`
/// per the GenAI semconv:
/// <https://opentelemetry.io/docs/specs/semconv/gen-ai/gen-ai-spans/>.
fn parse_server(api_base: &str) -> Option<(String, Option<u16>)> {
    let uri: http::Uri = api_base.parse().ok()?;
    let host = uri.host()?.to_string();
    let port = uri.port_u16();
    Some((host, port))
}

/// GenAI request *parameters* read from the prompt. These live on the root
/// `chat` generation span (the request), not on the per-hop CLIENT span. The
/// recommended GenAI attribute set is from the current semantic conventions
/// snapshot (<https://opentelemetry.io/docs/specs/semconv/gen-ai/>); params the
/// canonical IR does not carry (`seed`, `stop_sequences`, `frequency_penalty`,
/// `presence_penalty`) are pulled opportunistically from the prompt's untyped
/// `extra` map under their spec-shaped key names.
fn request_param_attrs(prompt: &Prompt) -> Vec<KeyValue> {
    let mut attrs = Vec::new();
    let params = &prompt.params;
    if let Some(t) = params.temperature {
        attrs.push(KeyValue::new("gen_ai.request.temperature", t));
    }
    if let Some(p) = params.top_p {
        attrs.push(KeyValue::new("gen_ai.request.top_p", p));
    }
    if let Some(m) = params.max_tokens {
        attrs.push(KeyValue::new("gen_ai.request.max_tokens", m as i64));
    }
    if let Some(seed) = params.extra.get("seed").and_then(|v| v.as_i64()) {
        attrs.push(KeyValue::new("gen_ai.request.seed", seed));
    }
    if let Some(fp) = params
        .extra
        .get("frequency_penalty")
        .and_then(|v| v.as_f64())
    {
        attrs.push(KeyValue::new("gen_ai.request.frequency_penalty", fp));
    }
    if let Some(pp) = params
        .extra
        .get("presence_penalty")
        .and_then(|v| v.as_f64())
    {
        attrs.push(KeyValue::new("gen_ai.request.presence_penalty", pp));
    }
    if let Some(stops) = params.extra.get("stop").and_then(|v| v.as_array()) {
        let values: Vec<opentelemetry::StringValue> = stops
            .iter()
            .filter_map(|s| s.as_str().map(|s| s.to_string().into()))
            .collect();
        if !values.is_empty() {
            attrs.push(KeyValue::new(
                "gen_ai.request.stop_sequences",
                opentelemetry::Value::Array(opentelemetry::Array::String(values)),
            ));
        }
    }
    attrs
}

/// Per-hop CLIENT span attributes. The hop is a plain HTTP client span for the
/// upstream call — **not** a gen_ai generation. The single gen_ai generation
/// per request lives on the root `chat` span (see `on_request_start` /
/// `on_request_end`); marking the hop with `gen_ai.*` too would make
/// gen_ai-aware backends count two generations and double the reported cost. So
/// the hop carries only routing/destination detail (which upstream/host/account
/// the attempt hit) for trace inspection.
fn build_hop_client_attrs(target: &RoutingTarget) -> Vec<KeyValue> {
    let mut attrs = vec![
        KeyValue::new(
            "bitrouter.operation",
            if target.api_protocol == ApiProtocol::Decisions {
                "decisions"
            } else {
                "generation"
            },
        ),
        KeyValue::new(
            "bitrouter.outbound_protocol",
            target.api_protocol.as_str().to_owned(),
        ),
        KeyValue::new("bitrouter.provider_id", target.provider_name.clone()),
        KeyValue::new("bitrouter.model_id", target.service_id.clone()),
    ];
    if let Some(label) = &target.account_label {
        attrs.push(KeyValue::new("bitrouter.account_label", label.clone()));
    }
    if let Some((host, port)) = parse_server(target.effective_api_base()) {
        attrs.push(KeyValue::new("server.address", host));
        if let Some(port) = port {
            attrs.push(KeyValue::new("server.port", port as i64));
        }
    }
    attrs
}

/// Per-hop CLIENT span finalize — timing only. The hop is not a gen_ai
/// generation, so response/usage/finish-reason gen_ai data is **not** recorded
/// here; it's recorded once on the root generation in `on_request_end`. Keeping
/// it off the hop is what stops gen_ai-aware backends from counting two
/// generations (and double-counting cost) per request.
fn set_hop_client_attrs(span: &opentelemetry::trace::SpanRef<'_>, result: &ExecutionResult) {
    if let Some(upstream_duration_ms) = result.upstream_duration_ms {
        span.set_attribute(KeyValue::new(
            "bitrouter.upstream_duration_ms",
            upstream_duration_ms as i64,
        ));
    }
}

fn finish_reason_to_str(reason: &bitrouter_ai::types::FinishReason) -> String {
    use bitrouter_ai::types::FinishReason::*;
    match reason {
        Stop => "stop".to_string(),
        Length => "length".to_string(),
        ToolCalls => "tool_calls".to_string(),
        ContentFilter => "content_filter".to_string(),
        Other(s) => s.clone(),
        Error(_) => "error".to_string(),
    }
}

fn error_type(err: &crate::gateway::error::BitrouterError) -> String {
    // BitrouterError variants are unit-ish; the Debug name is the class.
    // We strip the payload so the attribute stays low-cardinality.
    let dbg = format!("{err:?}");
    dbg.split(['(', ' ', '{'])
        .next()
        .unwrap_or("error")
        .to_string()
}

fn captured_content_json<T: serde::Serialize + ?Sized>(
    content: &T,
    redactor: &crate::gateway::model::diagnostics::DiagnosticRedactor,
) -> Option<String> {
    // Full text capture is not permission to export native media or provider
    // handles. Sanitize only this diagnostic copy, never inference payloads.
    fn omit_native_media(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::Object(fields) => {
                let audio = fields.get("type").and_then(serde_json::Value::as_str) == Some("file")
                    && fields
                        .get("provider_metadata")
                        .and_then(|metadata| metadata.get("openai"))
                        .and_then(|metadata| metadata.get("inputKind"))
                        .and_then(serde_json::Value::as_str)
                        == Some("input_audio");
                let kind = fields
                    .get("type")
                    .and_then(serde_json::Value::as_str)
                    .filter(|kind| {
                        matches!(
                            *kind,
                            "input_video_reference"
                                | "video_metadata_call"
                                | "video_metadata_call_output"
                                | "video_read_call"
                                | "video_read_call_output"
                        )
                    })
                    .map(str::to_owned);
                if audio || kind.is_some() {
                    fields.clear();
                    fields.insert("type".into(), kind.unwrap_or_else(|| "file".into()).into());
                    fields.insert("redacted".into(), true.into());
                } else {
                    for value in fields.values_mut() {
                        omit_native_media(value);
                    }
                }
            }
            serde_json::Value::Array(values) => {
                for value in values {
                    omit_native_media(value);
                }
            }
            _ => {}
        }
    }

    let mut value = serde_json::to_value(content).ok()?;
    omit_native_media(&mut value);
    redactor.scrub_value(&mut value);
    serde_json::to_string(&value).ok()
}

#[cfg(test)]
#[test]
fn captured_decision_json_preserves_exact_evidence_and_redaction() -> anyhow::Result<()> {
    let data = bitrouter_ai::decisions::json::JsonData::from_json(
        r#"{
        "safety_identifier":"opaque-native-id",
        "echo":"opaque-native-id",
        "id":18446744073709551617,
        "huge":1e400
    }"#,
    )?;
    let captured = captured_decision_content_json(&data, Some("opaque-native-id"))
        .ok_or_else(|| anyhow::anyhow!("native capture omitted"))?;
    assert!(captured.contains("18446744073709551617"));
    assert!(captured.contains("1e400") || captured.contains("1e+400"));
    assert!(!captured.contains("opaque-native-id"));
    assert!(!captured.contains("\"safety_identifier\""));
    Ok(())
}

fn captured_decision_content_json<T: serde::Serialize + ?Sized>(
    content: &T,
    safety_identifier: Option<&str>,
) -> Option<String> {
    let raw = serde_json::value::to_raw_value(content).ok()?;
    let mut redactor = crate::gateway::model::diagnostics::DiagnosticRedactor::default();
    if let Some(identifier) = safety_identifier {
        redactor.add_replacement(identifier.to_owned(), "[redacted safety identifier]".into());
    }
    bitrouter_ai::decisions::json::redact_json(&raw, "safety_identifier", |text| {
        redactor.scrub_text(text)
    })
    .ok()
}

#[cfg(test)]
pub(crate) mod hop_tests {
    //! Unit tests for the per-hop `ObserveHook` surface added by issue #477.
    //! These drive the trait methods against an in-process span processor
    //! that captures every exported [`SpanData`], so the assertions look at
    //! span structure directly instead of decoding OTLP wire bytes.

    use super::*;

    use std::sync::Mutex;

    use futures::StreamExt;
    use opentelemetry::Value;
    use opentelemetry_sdk::error::OTelSdkResult;
    use opentelemetry_sdk::trace::{Span as SdkSpan, SpanData, SpanProcessor};

    use crate::gateway::caller::CallerContext;
    use crate::gateway::error::BitrouterError;
    use crate::gateway::model::protocol::OutboundAdapter;
    use crate::gateway::model::protocol::responses::ResponsesAdapter;
    use crate::gateway::pipeline::builder::PipelineBuilder;
    use crate::gateway::pipeline::executor::{MockExecutor, MockResponse};
    use crate::gateway::pipeline::hooks::{DenyReason, HookDecision, PreRequestHook};
    use crate::gateway::pipeline::routing::StaticRoutingTable;
    use crate::gateway::pipeline::settlement::{SettlementContext, SettlementRecorder};
    use crate::gateway::pipeline::types::PipelineRequest;
    use bitrouter_ai::types::{
        ApiProtocol, Content, FinishReason, GenerateResult, GenerationParams, Message, Prompt,
        Role, Usage,
    };

    struct RejectingPreRequestHook;

    #[async_trait]
    impl PreRequestHook for RejectingPreRequestHook {
        async fn check(
            &self,
            _ctx: &mut PipelineContext,
        ) -> crate::gateway::error::Result<HookDecision> {
            Ok(HookDecision::Deny(DenyReason::Unauthorized(
                "rejected".into(),
            )))
        }
    }

    struct BlockingSettlementRecorder {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }

    #[async_trait]
    impl SettlementRecorder for BlockingSettlementRecorder {
        async fn record(&self, _ctx: &mut SettlementContext) -> crate::gateway::error::Result<()> {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(())
        }
    }

    /// In-process span processor that appends every ended span to a shared
    /// vector. Replaces the OTLP/HTTP exporter for tests so assertions can
    /// inspect span structure (names, kinds, parents, attributes, events)
    /// without doing protobuf decoding.
    #[derive(Clone, Debug)]
    struct CapturingProcessor {
        captured: Arc<Mutex<Vec<SpanData>>>,
    }

    impl SpanProcessor for CapturingProcessor {
        fn on_start(&self, _span: &mut SdkSpan, _cx: &Context) {}

        fn on_end(&self, span: SpanData) {
            let mut guard = match self.captured.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            guard.push(span);
        }

        fn force_flush(&self) -> OTelSdkResult {
            Ok(())
        }

        fn shutdown_with_timeout(&self, _timeout: Duration) -> OTelSdkResult {
            Ok(())
        }
    }

    /// Build an [`OtelExporter`] backed by an in-process span processor.
    /// Bypasses [`OtelExporter::new`] (which insists on an OTLP HTTP
    /// endpoint) by constructing the struct directly — possible here
    /// because the test lives in the same module and sees private fields.
    pub(crate) fn make_test_exporter() -> (OtelExporter, Arc<Mutex<Vec<SpanData>>>) {
        make_test_exporter_with(OtelConfig::default())
    }

    fn make_test_exporter_with(config: OtelConfig) -> (OtelExporter, Arc<Mutex<Vec<SpanData>>>) {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let processor = CapturingProcessor {
            captured: captured.clone(),
        };
        global::set_text_map_propagator(TraceContextPropagator::new());

        let provider = SdkTracerProvider::builder()
            .with_span_processor(processor)
            .with_sampler(Sampler::AlwaysOn)
            .with_id_generator(RandomIdGenerator::default())
            .build();
        // wire-visible: do not rename — deliberately mirrors the production
        // scope name above so the two stay recognisably paired; the `.test`
        // suffix keeps captured test spans distinguishable from real exports.
        let scope = InstrumentationScope::builder("io.bitrouter.observe.test").build();
        let tracer = provider.tracer_with_scope(scope);

        let exporter = OtelExporter {
            tracer,
            provider,
            metrics: None,
            config,
            api_key_limiter: Arc::new(CardinalityLimiter::new(100)),
            user_id_limiter: Arc::new(CardinalityLimiter::new(100)),
            active_spans: Arc::new(DashMap::new()),
            span_timeout: Duration::from_secs(300),
            shutdown_once: OnceLock::new(),
        };
        (exporter, captured)
    }

    fn fresh_target(provider: &str) -> RoutingTarget {
        RoutingTarget {
            executions: None,
            registry: None,
            provider_name: provider.to_string(),
            service_id: "test-model".to_string(),
            api_base: "https://api.example.test:8443/v1".to_string(),
            api_key: "k".to_string(),
            api_protocol: ApiProtocol::ChatCompletions,
            chat_token_limit_field: None,
            chat_supports_store: None,
            chat_supports_stream_options: None,
            chat_google_extensions: false,
            compatibility: Default::default(),
            reasoning_effort: None,
            model_constraints: Default::default(),
            account_label: Some("primary".to_string()),
            api_key_override: None,
            api_base_override: None,
            auth_scheme: Default::default(),
            headers: Vec::new(),
        }
    }

    fn fresh_request() -> PipelineRequest {
        let params = GenerationParams {
            temperature: Some(0.7),
            top_p: Some(0.9),
            max_tokens: Some(256),
            ..Default::default()
        };
        let prompt = Prompt {
            model: "test-model".to_string(),
            system: None,
            system_provider_metadata: Default::default(),
            messages: vec![Message::text(Role::User, "hi")],
            tools: Vec::new(),
            params,
            response_format: None,
            tool_choice: None,
            stream: false,
        };
        PipelineRequest::new("test-model", CallerContext::new("k1", "u1"), prompt)
    }

    fn fresh_result(target: &RoutingTarget) -> ExecutionResult {
        ExecutionResult {
            provider_id: target.provider_name.clone(),
            model_id: target.service_id.clone(),
            account_label: target.account_label.clone(),
            result: (GenerateResult {
                content: vec![Content::Text {
                    text: "ok".into(),
                    provider_metadata: Default::default(),
                }],
                usage: Some(Usage {
                    prompt_tokens: 11,
                    completion_tokens: 7,
                    ..Default::default()
                }),
                finish_reason: Some(FinishReason::Stop),
                response_id: Some("chatcmpl-test123".into()),
                stop_details: None,
                provider_metadata: Default::default(),
            })
            .into(),
            request_duration_ms: 42,
            upstream_duration_ms: Some(40),
            #[cfg(feature = "server-tools")]
            server_tool_calls: Vec::new(),
        }
    }

    /// Look up a string-valued attribute on a captured SpanData.
    fn str_attr<'a>(span: &'a SpanData, key: &str) -> Option<&'a str> {
        span.attributes
            .iter()
            .find(|kv| kv.key.as_str() == key)
            .and_then(|kv| match &kv.value {
                Value::String(s) => Some(s.as_str()),
                _ => None,
            })
    }

    fn i64_attr(span: &SpanData, key: &str) -> Option<i64> {
        span.attributes
            .iter()
            .find(|kv| kv.key.as_str() == key)
            .and_then(|kv| match kv.value {
                Value::I64(v) => Some(v),
                _ => None,
            })
    }

    fn f64_attr(span: &SpanData, key: &str) -> Option<f64> {
        span.attributes
            .iter()
            .find(|kv| kv.key.as_str() == key)
            .and_then(|kv| match kv.value {
                Value::F64(v) => Some(v),
                _ => None,
            })
    }

    fn bool_attr(span: &SpanData, key: &str) -> Option<bool> {
        span.attributes
            .iter()
            .find(|kv| kv.key.as_str() == key)
            .and_then(|kv| match kv.value {
                Value::Bool(v) => Some(v),
                _ => None,
            })
    }

    #[tokio::test]
    async fn on_hop_start_populates_outbound_trace_headers() {
        // `ObserveHook::on_hop_start` must write a W3C-shaped header map onto
        // `PipelineContext::set_outbound_trace_headers` so `HttpExecutor`
        // can merge it into the upstream HTTP request.
        let (exporter, _captured) = make_test_exporter();
        let ctx = PipelineContext::new(fresh_request());
        let target = fresh_target("openai");

        exporter.after_phase(Phase::PreRequest, &ctx).await;
        exporter.on_hop_start(&ctx, &target).await;

        let headers = ctx
            .take_outbound_trace_headers()
            .expect("on_hop_start must stash outbound headers");
        let tp = headers
            .get("traceparent")
            .expect("traceparent header injected")
            .to_str()
            .expect("traceparent is ASCII");
        // Format: 00-<32-hex trace_id>-<16-hex span_id>-<flags>.
        // https://www.w3.org/TR/trace-context/
        assert!(
            tp.starts_with("00-") && tp.len() == 55,
            "traceparent must be a valid W3C v0 string; got {tp}"
        );
    }

    #[tokio::test]
    async fn root_chat_screen_name_refined_to_provider_slash_model() {
        // PostHog renders `$screen_name` in its "URL / Screen" column. On the
        // root chat span (the single PostHog event per request) we set it to the
        // resolved `<provider>/<model>` route once the request completes, so the
        // column shows which provider+model served each call.
        let (exporter, captured) = make_test_exporter();
        let mut ctx = PipelineContext::new(fresh_request());
        let target = fresh_target("openai");

        exporter.after_phase(Phase::PreRequest, &ctx).await;
        exporter.on_hop_start(&ctx, &target).await;
        let result = fresh_result(&target);
        exporter
            .on_hop_end(&ctx, &target, HopOutcome::Generated(&result))
            .await;
        ctx.execution_result = Some(result.clone());
        exporter
            .on_request_end(&ctx, &RequestOutcome::Completed)
            .await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        let root_chat = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Internal)
            .expect("root chat INTERNAL span");
        assert_eq!(
            str_attr(root_chat, "$screen_name"),
            Some("openai/test-model")
        );
    }

    #[tokio::test]
    async fn root_chat_screen_name_baseline_is_requested_model() {
        // When a request ends without a resolved provider (e.g. it failed before
        // any upstream attempt), `$screen_name` still carries the requested model
        // set at PreRequest — the column is never blank.
        let (exporter, captured) = make_test_exporter();
        let ctx = PipelineContext::new(fresh_request());

        exporter.after_phase(Phase::PreRequest, &ctx).await;
        // No execution_result on ctx → no provider/model refinement.
        exporter
            .on_request_end(&ctx, &RequestOutcome::Completed)
            .await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        let root_chat = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Internal)
            .expect("root chat INTERNAL span");
        assert_eq!(str_attr(root_chat, "$screen_name"), Some("test-model"));
    }

    #[tokio::test]
    async fn hop_is_client_span_single_genai_generation_lives_on_root() {
        let (exporter, captured) = make_test_exporter();
        let mut ctx = PipelineContext::new(fresh_request());
        let target = fresh_target("openai");

        exporter.after_phase(Phase::PreRequest, &ctx).await;
        exporter.on_hop_start(&ctx, &target).await;
        let result = fresh_result(&target);
        exporter
            .on_hop_end(&ctx, &target, HopOutcome::Generated(&result))
            .await;
        // The generation (response/usage) lands on the root from the context's
        // execution result, which the pipeline sets before request end.
        ctx.execution_result = Some(result.clone());
        exporter
            .on_request_end(&ctx, &RequestOutcome::Completed)
            .await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        let root_chat = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Internal)
            .expect("root chat INTERNAL span");
        let hop_chat = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Client)
            .expect("per-hop chat CLIENT span");

        // Hop parents on root chat.
        assert_eq!(
            hop_chat.parent_span_id,
            root_chat.span_context.span_id(),
            "per-hop CLIENT span parents on the root chat INTERNAL span"
        );
        // Same trace.
        assert_eq!(
            hop_chat.span_context.trace_id(),
            root_chat.span_context.trace_id()
        );

        // The hop is a plain HTTP CLIENT span: routing/destination detail only.
        assert_eq!(
            str_attr(hop_chat, "server.address"),
            Some("api.example.test")
        );
        assert_eq!(i64_attr(hop_chat, "server.port"), Some(8443));
        assert_eq!(str_attr(hop_chat, "bitrouter.provider_id"), Some("openai"));
        assert_eq!(str_attr(hop_chat, "bitrouter.model_id"), Some("test-model"));
        assert_eq!(
            str_attr(hop_chat, "bitrouter.account_label"),
            Some("primary")
        );
        // NO gen_ai generation markers on the hop — otherwise a gen_ai-aware
        // backend would count two generations and double the reported cost.
        assert_eq!(str_attr(hop_chat, "gen_ai.operation.name"), None);
        assert_eq!(str_attr(hop_chat, "gen_ai.request.model"), None);
        assert_eq!(str_attr(hop_chat, "gen_ai.response.model"), None);
        assert_eq!(i64_attr(hop_chat, "gen_ai.usage.input_tokens"), None);

        // The single gen_ai generation per request lives entirely on the root
        // chat span: request + provider + response + usage on one span.
        // https://opentelemetry.io/docs/specs/semconv/gen-ai/gen-ai-spans/
        assert_eq!(str_attr(root_chat, "gen_ai.operation.name"), Some("chat"));
        assert_eq!(str_attr(root_chat, "gen_ai.provider.name"), Some("openai"));
        assert_eq!(
            str_attr(root_chat, "gen_ai.request.model"),
            Some("test-model")
        );
        assert_eq!(
            str_attr(root_chat, "gen_ai.response.model"),
            Some("test-model")
        );
        assert_eq!(
            str_attr(root_chat, "gen_ai.response.id"),
            Some("chatcmpl-test123")
        );
        assert_eq!(i64_attr(root_chat, "gen_ai.usage.input_tokens"), Some(11));
        assert_eq!(i64_attr(root_chat, "gen_ai.usage.output_tokens"), Some(7));
    }

    #[tokio::test]
    async fn nonstream_responses_native_id_never_enters_exported_span_data() {
        let (exporter, captured) = make_test_exporter();
        let mut ctx = PipelineContext::new(fresh_request());
        let mut target = fresh_target("openai");
        target.api_protocol = ApiProtocol::Responses;
        ctx.route_chain = Some(vec![target.clone()]);
        let public_id = encode_gateway_continuation_id(ctx.request_id()).unwrap();

        exporter.after_phase(Phase::PreRequest, &ctx).await;
        exporter.on_hop_start(&ctx, &target).await;
        let mut result = fresh_result(&target);
        if let crate::gateway::pipeline::types::PipelineOutput::Generation(generation) =
            &mut result.result
        {
            generation.response_id = Some("native-nonstream-sentinel".into());
        }
        exporter
            .on_hop_end(&ctx, &target, HopOutcome::Generated(&result))
            .await;
        ctx.execution_result = Some(result);
        exporter
            .on_request_end(&ctx, &RequestOutcome::Completed)
            .await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        let root_chat = spans
            .iter()
            .find(|span| span.name == "chat test-model" && span.span_kind == SpanKind::Internal)
            .expect("root chat INTERNAL span");
        assert_eq!(
            str_attr(root_chat, "gen_ai.response.id"),
            Some(public_id.as_str())
        );
        let exported = format!("{spans:#?}");
        assert!(!exported.contains("native-nonstream-sentinel"));
        assert!(exported.contains(&public_id));
    }

    #[tokio::test]
    async fn responses_mismatch_native_ids_never_enter_failed_stream_spans()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        const CREATED_SENTINEL: &str = "native-created-otel-private-sentinel";
        const TERMINAL_SENTINEL: &str = "native-terminal-otel-private-sentinel";
        let mut decoder = ResponsesAdapter.stream_decoder();
        decoder.decode(&SseEvent {
            event: Some("response.created".into()),
            data: serde_json::json!({
                "type": "response.created",
                "response": {"id": CREATED_SENTINEL, "status": "in_progress"}
            })
            .to_string(),
        })?;
        let error = decoder
            .decode(&SseEvent {
                event: Some("response.completed".into()),
                data: serde_json::json!({
                    "type": "response.completed",
                    "response": {
                        "id": TERMINAL_SENTINEL,
                        "status": "completed",
                        "output": []
                    }
                })
                .to_string(),
            })
            .err()
            .ok_or_else(|| std::io::Error::other("mismatched terminal id must fail"))?;
        let error = crate::gateway::error::BitrouterError::from(error);

        let (exporter, captured) = make_test_exporter();
        let ctx = PipelineContext::new(fresh_request());
        let mut target = fresh_target("openai");
        target.api_protocol = ApiProtocol::Responses;
        exporter.after_phase(Phase::PreRequest, &ctx).await;
        exporter.on_hop_start(&ctx, &target).await;
        exporter
            .on_hop_end(&ctx, &target, HopOutcome::Failed(&error))
            .await;
        exporter
            .on_request_end(&ctx, &RequestOutcome::Failed(error))
            .await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured
            .lock()
            .map_err(|error| std::io::Error::other(error.to_string()))?
            .clone();
        let exported = format!("{spans:#?}");
        assert!(exported.contains("Responses terminal id"));
        assert!(!exported.contains(CREATED_SENTINEL));
        assert!(!exported.contains(TERMINAL_SENTINEL));
        Ok(())
    }

    #[tokio::test]
    async fn streaming_output_content_assembled_from_stream_parts() {
        // A streamed response folds usage back but does NOT reconstruct response
        // content in the IR (see `PipelineContext::settlement_context` note), so
        // `execution_result.content` is empty. The exporter must assemble
        // `gen_ai.output.messages` from the text deltas seen on `on_stream_part`,
        // otherwise every agent (streaming) turn is captured with blank content.
        let config = OtelConfig {
            content_capture: ContentCaptureMode::Full,
            ..OtelConfig::default()
        };
        let (exporter, captured) = make_test_exporter_with(config);

        let mut ctx = PipelineContext::new(fresh_request());
        let target = fresh_target("openai");

        exporter.after_phase(Phase::PreRequest, &ctx).await;

        // Text arrives as streamed deltas (the real wire shape).
        let sctx = ctx.stream_context();
        exporter
            .on_stream_part(
                &sctx,
                &StreamPart::TextDelta {
                    text: "hello".into(),
                },
            )
            .await;
        exporter
            .on_stream_part(
                &sctx,
                &StreamPart::TextDelta {
                    text: " world".into(),
                },
            )
            .await;

        // Streaming execution result: provider/model present, content empty,
        // usage folded as the upstream reported it (here zero) — the live case.
        ctx.execution_result = Some(ExecutionResult {
            provider_id: target.provider_name.clone(),
            model_id: target.service_id.clone(),
            account_label: target.account_label.clone(),
            result: (GenerateResult {
                content: Vec::new(),
                usage: Some(Usage::default()),
                finish_reason: None,
                response_id: None,
                stop_details: None,
                provider_metadata: Default::default(),
            })
            .into(),
            request_duration_ms: 0,
            upstream_duration_ms: None,
            #[cfg(feature = "server-tools")]
            server_tool_calls: Vec::new(),
        });

        exporter
            .on_request_end(&ctx, &RequestOutcome::Completed)
            .await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        let root_chat = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Internal)
            .expect("root chat INTERNAL span");
        let output = str_attr(root_chat, "gen_ai.output.messages")
            .expect("streaming output content must be captured on the root chat span");
        assert!(
            output.contains("hello world"),
            "assembled stream text must land in gen_ai.output.messages; got: {output}"
        );
    }

    #[tokio::test]
    async fn streaming_reasoning_and_text_assembled_as_distinct_blocks() {
        // Thinking-model streams emit reasoning deltas too. They must be
        // captured as a distinct `reasoning` block (never merged into the
        // visible text), ordered before the answer text — matching how the
        // non-streaming IR carries `[Reasoning, Text]`.
        let config = OtelConfig {
            content_capture: ContentCaptureMode::Full,
            ..OtelConfig::default()
        };
        let (exporter, captured) = make_test_exporter_with(config);

        let mut ctx = PipelineContext::new(fresh_request());
        let target = fresh_target("openai");
        exporter.after_phase(Phase::PreRequest, &ctx).await;

        let sctx = ctx.stream_context();
        exporter
            .on_stream_part(
                &sctx,
                &StreamPart::ReasoningDelta {
                    text: "let me think".into(),
                    source_kind: None,
                },
            )
            .await;
        exporter
            .on_stream_part(
                &sctx,
                &StreamPart::TextDelta {
                    text: "the answer".into(),
                },
            )
            .await;

        ctx.execution_result = Some(ExecutionResult {
            provider_id: target.provider_name.clone(),
            model_id: target.service_id.clone(),
            account_label: target.account_label.clone(),
            result: (GenerateResult {
                content: Vec::new(),
                usage: Some(Usage::default()),
                finish_reason: None,
                response_id: None,
                stop_details: None,
                provider_metadata: Default::default(),
            })
            .into(),
            request_duration_ms: 0,
            upstream_duration_ms: None,
            #[cfg(feature = "server-tools")]
            server_tool_calls: Vec::new(),
        });

        exporter
            .on_request_end(&ctx, &RequestOutcome::Completed)
            .await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        let root_chat = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Internal)
            .expect("root chat INTERNAL span");
        let output = str_attr(root_chat, "gen_ai.output.messages")
            .expect("streaming output content must be captured");

        let reasoning_at = output.find("let me think").expect("reasoning text present");
        let text_at = output.find("the answer").expect("answer text present");
        assert!(
            output.contains("\"type\":\"reasoning\""),
            "reasoning kept as a distinct block; got: {output}"
        );
        assert!(
            output.contains("\"type\":\"text\""),
            "answer kept as a text block; got: {output}"
        );
        assert!(
            reasoning_at < text_at,
            "reasoning must precede the answer text; got: {output}"
        );
    }

    #[tokio::test]
    async fn content_capture_off_never_emits_streamed_text() {
        // Leak guarantee: with content capture Off (the default), streamed
        // assistant text must never surface — not as `gen_ai.output.messages`,
        // and not anywhere else on the span.
        let (exporter, captured) = make_test_exporter(); // default config: Off
        let mut ctx = PipelineContext::new(fresh_request());
        let target = fresh_target("openai");
        exporter.after_phase(Phase::PreRequest, &ctx).await;

        let sctx = ctx.stream_context();
        exporter
            .on_stream_part(
                &sctx,
                &StreamPart::TextDelta {
                    text: "secret-token-xyz".into(),
                },
            )
            .await;

        ctx.execution_result = Some(ExecutionResult {
            provider_id: target.provider_name.clone(),
            model_id: target.service_id.clone(),
            account_label: target.account_label.clone(),
            result: (GenerateResult {
                content: Vec::new(),
                usage: Some(Usage::default()),
                finish_reason: None,
                response_id: None,
                stop_details: None,
                provider_metadata: Default::default(),
            })
            .into(),
            request_duration_ms: 0,
            upstream_duration_ms: None,
            #[cfg(feature = "server-tools")]
            server_tool_calls: Vec::new(),
        });

        exporter
            .on_request_end(&ctx, &RequestOutcome::Completed)
            .await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        let root_chat = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Internal)
            .expect("root chat INTERNAL span");
        assert_eq!(
            str_attr(root_chat, "gen_ai.output.messages"),
            None,
            "content capture Off must not emit output messages"
        );
        assert!(
            !root_chat.attributes.iter().any(|kv| matches!(
                &kv.value,
                Value::String(s) if s.as_str().contains("secret-token-xyz")
            )),
            "streamed text must not leak onto any span attribute under Off"
        );
    }

    #[tokio::test]
    async fn on_request_end_stamps_forwarded_span_attributes() {
        // A SettlementRecorder forwards cloud-computed attributes via a
        // `SpanAttributes` event (#529); `absorb_settlement` makes them visible
        // on the PipelineContext, and `on_request_end` stamps each entry — by
        // JSON type — onto the root `chat` span.
        let (exporter, captured) = make_test_exporter();
        let mut ctx = PipelineContext::new(fresh_request());

        exporter.after_phase(Phase::PreRequest, &ctx).await;

        let mut attrs = serde_json::Map::new();
        attrs.insert("$ai_total_cost_usd".into(), serde_json::json!(0.00123456));
        attrs.insert("namespace".into(), serde_json::json!("acme"));
        attrs.insert("fallback".into(), serde_json::json!(true));
        attrs.insert("bitrouter.retry_count".into(), serde_json::json!(2));
        // Null / nested values are skipped (not representable as a scalar attr).
        attrs.insert("skipped_null".into(), serde_json::Value::Null);
        ctx.emit(SpanAttributes(attrs));
        // A *second* emitter, because `on_request_end` absorbs every
        // `SpanAttributes` event rather than only the first (#852). It carries
        // one open key and one reserved key, so this proves two things at once:
        // the second emitter is absorbed at all, and the reserved-region filter
        // applies to it as well as to the first.
        ctx.emit(SpanAttributes(serde_json::Map::from_iter([
            (
                "agent_session_id".to_string(),
                serde_json::json!("native-session"),
            ),
            (
                "bitrouter.agent.session_id".to_string(),
                serde_json::json!("native-session"),
            ),
        ])));

        exporter
            .on_request_end(&ctx, &RequestOutcome::Completed)
            .await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        let root_chat = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Internal)
            .expect("root chat INTERNAL span");

        assert_eq!(str_attr(root_chat, "namespace"), Some("acme"));
        assert_eq!(f64_attr(root_chat, "$ai_total_cost_usd"), Some(0.00123456));
        assert_eq!(bool_attr(root_chat, "fallback"), Some(true));
        assert_eq!(
            str_attr(root_chat, "agent_session_id"),
            Some("native-session"),
            "every SpanAttributes emitter is absorbed, not just the first"
        );
        assert!(
            root_chat
                .attributes
                .iter()
                .all(|kv| kv.key.as_str() != "skipped_null"),
            "null values are not stamped onto the span"
        );
        // `bitrouter.retry_count` is inside the vocabulary the span schema
        // owns, so the open extension region does not reach it. It is dropped,
        // not stamped — otherwise `bitrouter.*` would mean whatever each
        // deployment decided it meant.
        assert_eq!(
            i64_attr(root_chat, "bitrouter.retry_count"),
            None,
            "a forwarded key inside the reserved region must not reach the wire"
        );
        assert_eq!(
            str_attr(root_chat, "bitrouter.agent.session_id"),
            None,
            "the reserved region is enforced on every emitter, not just the first"
        );
    }

    #[tokio::test]
    async fn forwarded_span_attributes_cannot_redefine_the_schema_vocabulary() {
        // The `SpanAttributes` hatch takes keys verbatim, which is what makes
        // it useful and what makes it dangerous: nothing in its type stops a
        // deployment overwriting an attribute the schema declares. Each key
        // below is reserved for a different reason — a `bitrouter.*` prefix, a
        // `gen_ai.*` prefix, and a declared key that carries neither prefix.
        let (exporter, captured) = make_test_exporter();
        let target = fresh_target("openai");
        let mut ctx = PipelineContext::new(fresh_request());
        ctx.execution_result = Some(fresh_result(&target));

        exporter.after_phase(Phase::PreRequest, &ctx).await;

        let mut attrs = serde_json::Map::new();
        attrs.insert("bitrouter.provider_id".into(), serde_json::json!("spoofed"));
        attrs.insert(
            "gen_ai.usage.input_tokens".into(),
            serde_json::json!(999_999),
        );
        attrs.insert("$screen_name".into(), serde_json::json!("spoofed"));
        attrs.insert("deployment.tier".into(), serde_json::json!("enterprise"));
        ctx.emit(SpanAttributes(attrs));

        exporter
            .on_request_end(&ctx, &RequestOutcome::Completed)
            .await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        let root_chat = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Internal)
            .expect("root chat INTERNAL span");

        // The exporter's own values survive untouched. Asserting the value
        // alone would not catch a dropped guard: a duplicate key appended
        // after the exporter's own write reads back as the first one, so count
        // the occurrences too.
        for key in [
            "bitrouter.provider_id",
            "gen_ai.usage.input_tokens",
            "$screen_name",
        ] {
            let occurrences = root_chat
                .attributes
                .iter()
                .filter(|kv| kv.key.as_str() == key)
                .count();
            assert_eq!(occurrences, 1, "{key} must be stamped exactly once");
        }
        assert_eq!(str_attr(root_chat, "bitrouter.provider_id"), Some("openai"));
        assert_eq!(i64_attr(root_chat, "gen_ai.usage.input_tokens"), Some(11));
        assert_eq!(
            str_attr(root_chat, "$screen_name"),
            Some("openai/test-model")
        );
        // …and the key outside the reserved region still rides for free.
        assert_eq!(str_attr(root_chat, "deployment.tier"), Some("enterprise"));
    }

    #[tokio::test]
    async fn content_capture_off_omits_messages_full_records_them() {
        let target = fresh_target("openai");

        // Off (default): no message bodies on the span.
        let (exporter, captured) = make_test_exporter();
        let mut ctx = PipelineContext::new(fresh_request());
        ctx.execution_result = Some(fresh_result(&target));
        exporter.after_phase(Phase::PreRequest, &ctx).await;
        exporter
            .on_request_end(&ctx, &RequestOutcome::Completed)
            .await;
        assert!(exporter.provider.force_flush().is_ok());
        let spans = captured.lock().unwrap().clone();
        let root = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Internal)
            .expect("root chat INTERNAL span");
        assert_eq!(str_attr(root, "gen_ai.input.messages"), None);
        assert_eq!(str_attr(root, "gen_ai.output.messages"), None);

        // Full: prompt + response content serialized onto the span.
        let cfg = OtelConfig {
            content_capture: ContentCaptureMode::Full,
            ..OtelConfig::default()
        };
        let (exporter, captured) = make_test_exporter_with(cfg);
        let mut ctx = PipelineContext::new(fresh_request());
        ctx.execution_result = Some(fresh_result(&target));
        exporter.after_phase(Phase::PreRequest, &ctx).await;
        exporter
            .on_request_end(&ctx, &RequestOutcome::Completed)
            .await;
        assert!(exporter.provider.force_flush().is_ok());
        let spans = captured.lock().unwrap().clone();
        let root = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Internal)
            .expect("root chat INTERNAL span");
        let input = str_attr(root, "gen_ai.input.messages").expect("input messages captured");
        assert!(input.contains("hi"), "prompt text serialized: {input}");
        let output = str_attr(root, "gen_ai.output.messages").expect("output messages captured");
        assert!(output.contains("ok"), "response text serialized: {output}");
    }

    #[cfg(feature = "server-tools")]
    #[tokio::test]
    async fn the_content_capture_limit_follows_the_capture_mode() {
        let (off, _) = make_test_exporter_with(OtelConfig::default());
        assert_eq!(off.content_capture_limit(), None);
        let (full, _) = make_test_exporter_with(OtelConfig {
            content_capture: ContentCaptureMode::Full,
            content_attr_max_bytes: 64,
            ..Default::default()
        });
        assert_eq!(full.content_capture_limit(), Some(64));
    }

    #[tokio::test]
    async fn native_decision_spans_conform_and_exclude_safety_identifier()
    -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
        use crate::gateway::model::protocol::decisions::DecisionsCodec;
        for mode in [ContentCaptureMode::Off, ContentCaptureMode::Full] {
            let (exporter, captured) = make_test_exporter_with(OtelConfig {
                content_capture: mode,
                ..Default::default()
            });
            let request = DecisionsCodec::parse_request(serde_json::json!({
                "model":"test-model","input":"private-native-evidence",
                "safety_identifier":"private-native-safety",
                "questions":[{"type":"predicate","name":"q","instructions":"check evidence"}]
            }))?;
            let native = DecisionsCodec::parse_response(
                serde_json::json!({
                    "model":"test-model","answers":[{"type":"predicate","name":"q","probability":0.7,
                        "safety_identifier":"private-native-safety", "safe_extension":true,
                        "extra_answer":{"nested":[{"safety_identifier":"private-upstream-safety",
                            "echo":"private-native-safety"}]}}],
                    "usage":{"input_tokens":10,"output_tokens":0,"total_tokens":10,
                        "input_tokens_details":{"cached_tokens":0,"cache_write_tokens":0},
                        "output_tokens_details":{"reasoning_tokens":0}}
                }),
                &request,
            )?;
            let wire_before = DecisionsCodec::render_response(&native, &request)?;
            assert_eq!(
                wire_before["answers"][0]["safety_identifier"],
                "private-native-safety"
            );
            let mut target = fresh_target("openai");
            target.api_protocol = ApiProtocol::Decisions;
            let mut ctx = PipelineContext::new(PipelineRequest::new_decisions(
                "test-model",
                CallerContext::new("k1", "u1"),
                request,
            ));
            let mut result = fresh_result(&target);
            result.result = native.into();
            exporter.after_phase(Phase::PreRequest, &ctx).await;
            exporter.on_hop_start(&ctx, &target).await;
            exporter
                .on_hop_end(&ctx, &target, HopOutcome::Generated(&result))
                .await;
            ctx.execution_result = Some(result);
            exporter
                .on_request_end(&ctx, &RequestOutcome::Completed)
                .await;
            assert!(exporter.provider.force_flush().is_ok());
            let spans = captured
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            assert_conforms_to_span_schema(&spans);
            let root = spans
                .iter()
                .find(|span| {
                    span.name == "decisions test-model" && span.span_kind == SpanKind::Internal
                })
                .ok_or("missing native root span")?;
            assert_eq!(str_attr(root, "bitrouter.operation"), Some("decisions"));
            assert_eq!(
                str_attr(root, "bitrouter.inbound_protocol"),
                Some("decisions")
            );
            assert_eq!(i64_attr(root, "gen_ai.usage.input_tokens"), Some(10));
            assert_eq!(str_attr(root, "gen_ai.input.messages"), None);
            assert_eq!(str_attr(root, "gen_ai.output.messages"), None);
            let input = str_attr(root, "bitrouter.decisions.input");
            let answers = str_attr(root, "bitrouter.decisions.answers");
            if mode == ContentCaptureMode::Full {
                assert!(input.is_some_and(|input| input.contains("private-native-evidence")));
                assert!(answers.is_some_and(|answers| answers.contains("probability")));
                let answer_json: serde_json::Value =
                    serde_json::from_str(answers.ok_or("missing captured native answers")?)?;
                assert!(answer_json[0].get("safety_identifier").is_none());
                assert!(
                    answer_json[0]["extra_answer"]["nested"][0]
                        .get("safety_identifier")
                        .is_none()
                );
                assert_eq!(answer_json[0]["safe_extension"], true);
            } else {
                assert!(input.is_none());
                assert!(answers.is_none());
            }
            assert!(!format!("{spans:?}").contains("private-native-safety"));
            assert!(!format!("{spans:?}").contains("private-upstream-safety"));
            let wire_after = DecisionsCodec::render_response(
                ctx.execution_result
                    .as_ref()
                    .and_then(|result| result.result.decisions())
                    .ok_or("missing native result")?,
                ctx.decision_request().ok_or("missing native request")?,
            )?;
            assert_eq!(wire_after, wire_before);
            let hop = spans
                .iter()
                .find(|span| span.span_kind == SpanKind::Client)
                .ok_or("missing native hop span")?;
            assert_eq!(
                str_attr(hop, "bitrouter.outbound_protocol"),
                Some("decisions")
            );
            assert!(
                !hop.attributes
                    .iter()
                    .any(|attribute| attribute.key.as_str().starts_with("gen_ai."))
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn route_and_settle_internal_spans_parent_on_root_chat() {
        // The exporter emits brief `route` and `settle` INTERNAL spans at
        // their respective phase boundaries; they should sit alongside the
        // hop CLIENT span as children of the root `chat` INTERNAL span.
        let (exporter, captured) = make_test_exporter();
        let ctx = PipelineContext::new(fresh_request());
        let target = fresh_target("openai");

        exporter.after_phase(Phase::PreRequest, &ctx).await;
        // `route` opens + closes synchronously at the Route phase boundary.
        // The exporter reads `ctx.route_chain`, so populate it first.
        let mut ctx = ctx;
        ctx.route_chain = Some(vec![target.clone()]);
        let result = fresh_result(&target);
        ctx.execution_result = Some(result.clone());
        exporter.after_phase(Phase::Route, &ctx).await;
        exporter.on_hop_start(&ctx, &target).await;
        exporter
            .on_hop_end(&ctx, &target, HopOutcome::Generated(&result))
            .await;
        exporter.after_phase(Phase::Settlement, &ctx).await;
        exporter
            .on_request_end(&ctx, &RequestOutcome::Completed)
            .await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        let root_chat = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Internal)
            .expect("root chat span");
        let route = spans
            .iter()
            .find(|s| s.name == "route")
            .expect("route INTERNAL span present");
        let settle = spans
            .iter()
            .find(|s| s.name == "settle")
            .expect("settle INTERNAL span present");

        assert_eq!(route.span_kind, SpanKind::Internal);
        assert_eq!(settle.span_kind, SpanKind::Internal);
        assert_eq!(
            route.parent_span_id,
            root_chat.span_context.span_id(),
            "`route` parents on root chat"
        );
        assert_eq!(
            settle.parent_span_id,
            root_chat.span_context.span_id(),
            "`settle` parents on root chat"
        );
        assert_eq!(
            route.span_context.trace_id(),
            root_chat.span_context.trace_id()
        );
        assert_eq!(
            settle.span_context.trace_id(),
            root_chat.span_context.trace_id()
        );
        // route carries the routing summary.
        assert_eq!(i64_attr(route, "bitrouter.route_chain_length"), Some(1));
        assert_eq!(
            str_attr(route, "bitrouter.route_head_provider"),
            Some("openai")
        );
        // settle carries the resolved provider summary — and NO `gen_ai.*`
        // attribute, so a gen_ai-aware backend drops it instead of rendering it
        // as a spurious second event. The per-request usage lives on the root
        // chat generation span (see `on_request_end`), not here.
        assert_eq!(str_attr(settle, "bitrouter.provider_id"), Some("openai"));
        assert_eq!(str_attr(settle, "bitrouter.model_id"), Some("test-model"));
        assert_eq!(i64_attr(settle, "gen_ai.usage.input_tokens"), None);
        assert_eq!(i64_attr(settle, "gen_ai.usage.output_tokens"), None);
        assert!(
            settle
                .attributes
                .iter()
                .all(|kv| !kv.key.as_str().starts_with("gen_ai.")),
            "settle must carry no gen_ai.* attribute — auxiliary spans are not generations"
        );
    }

    #[tokio::test]
    async fn streaming_hop_remains_open_until_request_end() {
        // `HopOutcome::StreamStarted` only means that HTTP response headers
        // arrived. The provider CLIENT span must stay open until the streamed
        // body reaches its terminal request outcome.
        let (exporter, captured) = make_test_exporter();
        let mut ctx = PipelineContext::new(fresh_request());
        let target = fresh_target("openai");

        exporter.after_phase(Phase::PreRequest, &ctx).await;
        exporter.on_hop_start(&ctx, &target).await;
        exporter
            .on_hop_end(&ctx, &target, HopOutcome::StreamStarted)
            .await;
        assert!(exporter.provider.force_flush().is_ok());

        assert!(
            captured
                .lock()
                .unwrap()
                .iter()
                .all(|span| span.span_kind != SpanKind::Client),
            "stream handshake must not end the provider CLIENT span"
        );

        ctx.execution_result = Some(fresh_result(&target));
        exporter
            .on_request_end(&ctx, &RequestOutcome::Completed)
            .await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        let root_chat = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Internal)
            .expect("root chat span");
        let hop_chat = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Client)
            .expect("per-hop chat CLIENT span");

        assert_eq!(
            i64_attr(hop_chat, "bitrouter.upstream_duration_ms"),
            Some(40)
        );
        assert!(
            root_chat
                .attributes
                .iter()
                .all(|kv| kv.key.as_str() != "gen_ai.response.time_to_first_chunk"),
            "HTTP headers alone must not be reported as the first semantic chunk"
        );
    }

    #[tokio::test]
    async fn next_nested_streaming_hop_closes_the_previous_client_span() {
        let (exporter, captured) = make_test_exporter();
        let mut ctx = PipelineContext::new(fresh_request());
        let first = fresh_target("first");
        let second = fresh_target("second");

        exporter.after_phase(Phase::PreRequest, &ctx).await;
        exporter.on_hop_start(&ctx, &first).await;
        exporter
            .on_hop_end(&ctx, &first, HopOutcome::StreamStarted)
            .await;
        exporter.on_hop_start(&ctx, &second).await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        let clients: Vec<_> = spans
            .iter()
            .filter(|span| span.span_kind == SpanKind::Client)
            .collect();
        assert_eq!(clients.len(), 1, "the prior nested stream span is closed");
        assert_eq!(str_attr(clients[0], "bitrouter.provider_id"), Some("first"));
        assert_eq!(
            clients[0].status,
            Status::Ok,
            "a completed intermediate stream turn is successful"
        );

        exporter
            .on_hop_end(&ctx, &second, HopOutcome::StreamStarted)
            .await;
        ctx.execution_result = Some(fresh_result(&second));
        exporter
            .on_request_end(&ctx, &RequestOutcome::Completed)
            .await;
        assert!(exporter.provider.force_flush().is_ok());

        assert_eq!(
            captured
                .lock()
                .unwrap()
                .iter()
                .filter(|span| span.span_kind == SpanKind::Client)
                .count(),
            2,
            "the final nested stream span closes at request end"
        );
    }

    #[tokio::test]
    async fn streamed_pipeline_exports_canonical_latency_and_first_token_timing()
    -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let (exporter, captured) = make_test_exporter();
        let exporter = Arc::new(exporter);
        let target = fresh_target("openai");
        let routes = Arc::new(StaticRoutingTable::new());
        routes.insert("test-model", vec![target]);

        let mut builder = PipelineBuilder::new();
        builder
            .routing_table(routes)
            .executor(Arc::new(MockExecutor::new(vec![MockResponse::Stream(
                vec![
                    StreamPart::ResponseStarted {
                        id: "chatcmpl-streamed".into(),
                        source_protocol: ApiProtocol::ChatCompletions,
                    },
                    StreamPart::TextDelta {
                        text: "hello".into(),
                    },
                    StreamPart::Finish {
                        reason: FinishReason::Stop,
                    },
                ],
            )])))
            .observe_hook(OtelObserveHook::new(exporter.clone()));
        let pipeline = Arc::new(builder.build().expect("pipeline builds"));

        let mut request = fresh_request();
        request
            .input
            .generation_prompt_mut()
            .ok_or_else(|| {
                crate::gateway::error::BitrouterError::internal("expected generation fixture")
            })?
            .stream = true;
        let stream = pipeline
            .clone()
            .execute_stream(request)
            .await
            .expect("stream starts");
        let parts: Vec<_> = stream.collect().await;
        assert!(parts.iter().all(Result::is_ok));
        pipeline.drain_pending_settlements().await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        let root_chat = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Internal)
            .expect("root chat span");
        let hop_chat = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Client)
            .expect("provider CLIENT span");

        let request_duration_ms = i64_attr(root_chat, "bitrouter.request_duration_ms")
            .expect("root carries canonical request duration");
        let upstream_duration_ms = i64_attr(root_chat, "bitrouter.upstream_duration_ms")
            .expect("root carries canonical upstream duration");
        let ttft_ms = i64_attr(root_chat, "bitrouter.ttft_ms")
            .expect("root carries canonical first semantic output timing");
        let generation_duration_ms = i64_attr(root_chat, "bitrouter.generation_duration_ms")
            .expect("root carries canonical semantic generation duration");
        assert!(request_duration_ms >= 1);
        assert!(upstream_duration_ms >= 1);
        assert!(ttft_ms >= 1);
        assert_eq!(generation_duration_ms, 0);
        assert_eq!(
            str_attr(root_chat, "bitrouter.first_token_kind"),
            Some("text")
        );
        assert_eq!(
            f64_attr(root_chat, "gen_ai.response.time_to_first_chunk"),
            Some(ttft_ms as f64 / 1000.0)
        );
        // The streaming provider span closes with a real upstream duration.
        //
        // Not asserted equal to the root's: the two come from different
        // clocks. The hop's is measured by `ObservedUpstreamStream` from
        // `provider_started_at` when the body reaches its terminal part; the
        // root's is the executor's own `started.elapsed()` in the finalized
        // `ExecutionResult`. They cover overlapping-but-different intervals,
        // so exact equality held only while both happened to round to the same
        // millisecond — which stops being true as soon as the test binary is
        // under enough parallel load, and failed roughly one run in three once
        // it was.
        let hop_upstream_duration_ms = i64_attr(hop_chat, "bitrouter.upstream_duration_ms")
            .expect("streaming provider span closes with an upstream duration");
        assert!(
            (hop_upstream_duration_ms - upstream_duration_ms).abs() <= 5,
            "hop upstream duration {hop_upstream_duration_ms}ms and finalized upstream duration \
             {upstream_duration_ms}ms measure the same call and must stay within a few ms"
        );
        Ok(())
    }

    #[tokio::test]
    async fn failed_preflight_exports_request_latency_without_execution_result() {
        let (exporter, captured) = make_test_exporter();
        let ctx = PipelineContext::new(fresh_request());

        exporter.after_phase(Phase::PreRequest, &ctx).await;
        tokio::time::sleep(Duration::from_millis(2)).await;
        exporter
            .on_request_end(
                &ctx,
                &RequestOutcome::Failed(BitrouterError::UpstreamUnavailable),
            )
            .await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        let root_chat = spans
            .iter()
            .find(|span| span.name == "chat test-model" && span.span_kind == SpanKind::Internal)
            .expect("root chat span");
        assert!(
            i64_attr(root_chat, "bitrouter.request_duration_ms")
                .is_some_and(|duration| duration >= 1),
            "an early failure still carries end-to-end request duration"
        );
    }

    #[tokio::test]
    async fn pre_request_rejection_still_exports_a_root_request_span() {
        let (exporter, captured) = make_test_exporter();
        let exporter = Arc::new(exporter);
        let routes = Arc::new(StaticRoutingTable::new());
        routes.insert("test-model", vec![fresh_target("openai")]);
        let mut builder = PipelineBuilder::new();
        builder
            .routing_table(routes)
            .executor(Arc::new(MockExecutor::always_text("unused")))
            .pre_request_hook(RejectingPreRequestHook)
            .observe_hook(OtelObserveHook::new(exporter.clone()));
        let pipeline = Arc::new(builder.build().expect("pipeline builds"));

        let error = pipeline
            .execute(fresh_request())
            .await
            .expect_err("pre-request rejects");
        assert!(matches!(error, BitrouterError::Unauthorized(_)));
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        let root_chat = spans
            .iter()
            .find(|span| span.name == "chat test-model" && span.span_kind == SpanKind::Internal)
            .expect("rejected request still has a root chat span");
        assert!(
            i64_attr(root_chat, "bitrouter.request_duration_ms")
                .is_some_and(|duration| duration >= 1)
        );
    }

    #[tokio::test]
    async fn provider_stream_span_ends_before_settlement_io()
    -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let (exporter, captured) = make_test_exporter();
        let exporter = Arc::new(exporter);
        let target = fresh_target("openai");
        let routes = Arc::new(StaticRoutingTable::new());
        routes.insert("test-model", vec![target]);
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());

        let mut builder = PipelineBuilder::new();
        builder
            .routing_table(routes)
            .executor(Arc::new(MockExecutor::new(vec![MockResponse::Stream(
                vec![
                    StreamPart::TextDelta {
                        text: "hello".into(),
                    },
                    StreamPart::Finish {
                        reason: FinishReason::Stop,
                    },
                ],
            )])))
            .settlement_recorder(BlockingSettlementRecorder {
                entered: entered.clone(),
                release: release.clone(),
            })
            .observe_hook(OtelObserveHook::new(exporter.clone()));
        let pipeline = Arc::new(builder.build().expect("pipeline builds"));

        let mut request = fresh_request();
        request
            .input
            .generation_prompt_mut()
            .ok_or_else(|| {
                crate::gateway::error::BitrouterError::internal("expected generation fixture")
            })?
            .stream = true;
        let stream = pipeline
            .clone()
            .execute_stream(request)
            .await
            .expect("stream starts");
        let drain = tokio::spawn(async move { stream.collect::<Vec<_>>().await });
        entered.notified().await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        assert!(
            spans.iter().any(|span| span.span_kind == SpanKind::Client),
            "provider CLIENT span ends when its response body ends"
        );
        assert!(
            spans
                .iter()
                .all(|span| !(span.name == "chat test-model"
                    && span.span_kind == SpanKind::Internal)),
            "root request span stays open while settlement is blocked"
        );

        release.notify_one();
        assert!(drain.await.expect("drain task").iter().all(Result::is_ok));
        pipeline.drain_pending_settlements().await;

        Ok(())
    }

    #[tokio::test]
    async fn multi_hop_failover_emits_one_client_span_per_attempt() {
        // The fallback loop fires `on_hop_start` / `on_hop_end` once per
        // upstream attempt. A 2-hop chain where the first fails and the
        // second succeeds must emit two sibling CLIENT spans, both
        // parented on the same root chat INTERNAL span — that's the
        // exact shape the original issue #477 calls out as the most
        // common multi-account-failover debugging scenario.
        let (exporter, captured) = make_test_exporter();
        let ctx = PipelineContext::new(fresh_request());
        let first = fresh_target("primary");
        let second = fresh_target("backup");

        exporter.after_phase(Phase::PreRequest, &ctx).await;
        // Hop 1: fails.
        exporter.on_hop_start(&ctx, &first).await;
        let err = BitrouterError::Upstream {
            status: 503,
            message: "down".into(),
        };
        exporter
            .on_hop_end(&ctx, &first, HopOutcome::Failed(&err))
            .await;
        // Hop 2: succeeds.
        exporter.on_hop_start(&ctx, &second).await;
        let result = fresh_result(&second);
        exporter
            .on_hop_end(&ctx, &second, HopOutcome::Generated(&result))
            .await;
        exporter
            .on_request_end(&ctx, &RequestOutcome::Completed)
            .await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        let root_chat = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Internal)
            .expect("root chat span");
        let hop_spans: Vec<&SpanData> = spans
            .iter()
            .filter(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Client)
            .collect();
        assert_eq!(
            hop_spans.len(),
            2,
            "one CLIENT span per upstream attempt — got {}",
            hop_spans.len()
        );
        for hop in &hop_spans {
            assert_eq!(
                hop.parent_span_id,
                root_chat.span_context.span_id(),
                "every hop CLIENT span parents on the root chat INTERNAL span"
            );
            assert_eq!(
                hop.span_context.trace_id(),
                root_chat.span_context.trace_id(),
                "every hop CLIENT span lives in the same trace as the root"
            );
        }

        // The first hop carries the exception event; the second does not.
        let with_exception: Vec<&SpanData> = hop_spans
            .iter()
            .filter(|s| s.events.iter().any(|e| e.name == "exception"))
            .copied()
            .collect();
        assert_eq!(
            with_exception.len(),
            1,
            "only the failed hop carries an `exception` event"
        );
    }

    #[tokio::test]
    async fn stream_responses_ids_are_replaced_by_public_gateway_id_everywhere() {
        let (exporter, captured) = make_test_exporter();
        let ctx = PipelineContext::new(fresh_request());
        let target = fresh_target("openai");
        let public_id = encode_gateway_continuation_id(ctx.request_id()).unwrap();

        exporter.after_phase(Phase::PreRequest, &ctx).await;
        exporter.on_hop_start(&ctx, &target).await;
        exporter
            .on_hop_end(&ctx, &target, HopOutcome::StreamStarted)
            .await;
        let stream_ctx = ctx.stream_context();
        exporter
            .on_stream_part(
                &stream_ctx,
                &StreamPart::ResponseStarted {
                    id: "native-intermediate-sentinel".to_string(),
                    source_protocol: ApiProtocol::Responses,
                },
            )
            .await;
        exporter
            .on_stream_part(
                &stream_ctx,
                &StreamPart::ResponseCompleted {
                    id: "native-final-sentinel".to_string(),
                    source_protocol: ApiProtocol::Responses,
                    status: "completed".to_string(),
                    incomplete_details: None,
                    usage: None,
                    finish_reason: None,
                    response_output_commitment: None,
                },
            )
            .await;
        exporter
            .on_request_end(&ctx, &RequestOutcome::Completed)
            .await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        let root_chat = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Internal)
            .expect("root chat INTERNAL span");
        assert_eq!(
            str_attr(root_chat, "gen_ai.response.id"),
            Some(public_id.as_str())
        );
        let exported = format!("{spans:#?}");
        assert!(!exported.contains("native-intermediate-sentinel"));
        assert!(!exported.contains("native-final-sentinel"));
        assert!(exported.contains(&public_id));
    }

    #[tokio::test]
    async fn stream_response_started_lands_response_id_on_root_chat() {
        // Chat Completions / Messages / Generate Content streaming surface the upstream id
        // early as `StreamPart::ResponseStarted { id }`; the exporter stamps
        // it onto the root `chat` INTERNAL span as `gen_ai.response.id`, the
        // same attribute the non-streaming path and `ResponseCompleted` set.
        let (exporter, captured) = make_test_exporter();
        let ctx = PipelineContext::new(fresh_request());
        let target = fresh_target("openai");

        exporter.after_phase(Phase::PreRequest, &ctx).await;
        exporter.on_hop_start(&ctx, &target).await;
        exporter
            .on_hop_end(&ctx, &target, HopOutcome::StreamStarted)
            .await;
        let stream_ctx = ctx.stream_context();
        exporter
            .on_stream_part(
                &stream_ctx,
                &StreamPart::ResponseStarted {
                    id: "chatcmpl-streamed".to_string(),
                    source_protocol: ApiProtocol::ChatCompletions,
                },
            )
            .await;
        exporter
            .on_request_end(&ctx, &RequestOutcome::Completed)
            .await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        let root_chat = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Internal)
            .expect("root chat INTERNAL span");
        assert_eq!(
            str_attr(root_chat, "gen_ai.response.id"),
            Some("chatcmpl-streamed")
        );
    }

    #[tokio::test]
    async fn on_hop_end_records_exception_event_on_failure() {
        // Per OTel exceptions semconv
        // (https://opentelemetry.io/docs/specs/semconv/exceptions/), a
        // failing hop attaches an `exception` event carrying
        // `exception.type` / `exception.message` plus an `error.type`
        // attribute for low-cardinality metric dimensions.
        let (exporter, captured) = make_test_exporter();
        let ctx = PipelineContext::new(fresh_request());
        let target = fresh_target("openai");

        exporter.after_phase(Phase::PreRequest, &ctx).await;
        exporter.on_hop_start(&ctx, &target).await;
        let err = BitrouterError::Upstream {
            status: 503,
            message: "upstream down".into(),
        };
        exporter
            .on_hop_end(&ctx, &target, HopOutcome::Failed(&err))
            .await;
        exporter
            .on_request_end(&ctx, &RequestOutcome::Failed(err.clone()))
            .await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        let hop_chat = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Client)
            .expect("per-hop chat CLIENT span");

        assert!(
            str_attr(hop_chat, "error.type").is_some(),
            "failed hop must carry low-cardinality `error.type`"
        );
        let exception_event = hop_chat
            .events
            .iter()
            .find(|e| e.name == "exception")
            .expect("hop carries an `exception` event on failure");
        let event_attr = |key: &str| {
            exception_event
                .attributes
                .iter()
                .find(|kv| kv.key.as_str() == key)
                .and_then(|kv| match &kv.value {
                    Value::String(s) => Some(s.as_str().to_string()),
                    _ => None,
                })
        };
        assert!(event_attr("exception.type").is_some());
        assert!(
            event_attr("exception.message")
                .map(|m| m.contains("upstream down") || m.contains("Upstream"))
                .unwrap_or(false),
            "exception.message should carry the upstream error text"
        );
    }

    /// The resource is stamped once per exporter rather than per span, so the
    /// span-level conformance suite never sees it and `RESOURCE_ATTRIBUTES` was
    /// the one part of the committed artifact with nothing checking it. Both
    /// directions are asserted: the set is two keys, so unlike span attributes
    /// it can be exercised completely.
    #[test]
    fn the_resource_conforms_to_the_committed_schema() {
        use crate::gateway::observability::schema::{Requirement, SCHEMA};

        // Default config, so `resource_attributes` is empty and what remains
        // is exactly what this crate stamps unconditionally.
        let resource = build_resource(&OtelConfig::default());
        let emitted: Vec<String> = resource.iter().map(|(key, _)| key.to_string()).collect();
        assert!(
            !emitted.is_empty(),
            "conformance over an empty resource passes vacuously"
        );

        for key in &emitted {
            let declared = SCHEMA
                .resource_attributes
                .iter()
                .find(|attr| attr.key == key)
                .unwrap_or_else(|| {
                    panic!(
                        "the resource carries `{key}`, which otel::schema does not declare —                          declare it (and regenerate apps/bitrouter/span-schema.json) or                          stop stamping it"
                    )
                });
            let value = resource
                .get(&opentelemetry::Key::from(key.clone()))
                .expect("a key the resource just yielded");
            assert!(
                crate::gateway::observability::schema::value_type_matches(
                    declared.ty,
                    observed_type(&value)
                ),
                "the resource emits `{key}` as {}, but otel::schema declares {:?}",
                observed_type(&value),
                declared.ty
            );
        }
        for attr in SCHEMA
            .resource_attributes
            .iter()
            .filter(|attr| matches!(attr.requirement, Requirement::Required))
        {
            assert!(
                emitted.iter().any(|key| key == attr.key),
                "the resource is missing `{}`, which otel::schema declares as required",
                attr.key
            );
        }
    }

    /// Check every exported span against `otel::schema`.
    ///
    /// Three assertions, and the asymmetry between them is deliberate:
    ///
    /// - every exported span resolves to a declaration — an emitted span the
    ///   schema does not know about is the failure that makes the committed
    ///   artifact a lie;
    /// - every attribute and event it carries is declared on that span;
    /// - every [`Requirement::Required`] attribute is present.
    ///
    /// It does **not** assert the converse — that every declared attribute
    /// appears — because most are conditional, and a caller cannot exercise
    /// every condition in one request. Declared-but-never-emitted is
    /// staleness, caught in review of the committed artifact; emitted-but-not-
    /// declared is a wire surface nobody agreed to, caught here.
    /// The OTel value's discriminant, as `otel::schema` spells it. Keeps the
    /// OTel type on this side of the boundary.
    fn observed_type(value: &Value) -> &'static str {
        match value {
            Value::String(_) => "string",
            Value::I64(_) => "int",
            Value::F64(_) => "double",
            Value::Bool(_) => "bool",
            Value::Array(opentelemetry::Array::String(_)) => "string_array",
            _ => "other",
        }
    }

    fn assert_conforms_to_span_schema(spans: &[SpanData]) {
        use crate::gateway::observability::schema::{
            Requirement, SpanKind as SchemaKind, span_def_for,
        };

        assert!(
            !spans.is_empty(),
            "conformance over an empty span set passes vacuously"
        );

        for span in spans {
            let kind = match span.span_kind {
                SpanKind::Server => SchemaKind::Server,
                SpanKind::Client => SchemaKind::Client,
                SpanKind::Internal => SchemaKind::Internal,
                ref other => panic!(
                    "span `{}` exported with kind {other:?}, which the schema does not describe",
                    span.name
                ),
            };
            let def = span_def_for(&span.name, kind).unwrap_or_else(|| {
                panic!(
                    "exported span `{}` ({:?}) matches no declaration in otel::schema",
                    span.name, span.span_kind
                )
            });

            for kv in span.attributes.iter() {
                let declared = def
                    .attributes
                    .iter()
                    .find(|a| a.key == kv.key.as_str())
                    .unwrap_or_else(|| {
                        panic!(
                            "`{}` carries `{}`, which otel::schema does not declare on it — \
                             declare it (and regenerate apps/bitrouter/span-schema.json) \
                             or stop emitting it",
                            def.name, kv.key
                        )
                    });
                assert!(
                    crate::gateway::observability::schema::value_type_matches(
                        declared.ty,
                        observed_type(&kv.value)
                    ),
                    "`{}` emits `{}` as {}, but otel::schema declares {:?} — the committed \
                     artifact promises the declared type to anyone implementing against it",
                    def.name,
                    kv.key,
                    observed_type(&kv.value),
                    declared.ty
                );
            }
            for attr in def
                .attributes
                .iter()
                .filter(|a| matches!(a.requirement, Requirement::Required))
            {
                assert!(
                    span.attributes.iter().any(|kv| kv.key.as_str() == attr.key),
                    "`{}` is missing `{}`, which otel::schema declares as required",
                    def.name,
                    attr.key
                );
            }

            for event in span.events.iter() {
                let event_def = def
                    .events
                    .iter()
                    .find(|e| e.name == event.name)
                    .unwrap_or_else(|| {
                        panic!(
                            "`{}` emits event `{}`, which otel::schema does not declare on it",
                            def.name, event.name
                        )
                    });
                for kv in event.attributes.iter() {
                    assert!(
                        event_def
                            .attributes
                            .iter()
                            .any(|a| a.key == kv.key.as_str()),
                        "event `{}` on `{}` carries undeclared attribute `{}`",
                        event_def.name,
                        def.name,
                        kv.key
                    );
                }
                for attr in event_def
                    .attributes
                    .iter()
                    .filter(|a| matches!(a.requirement, Requirement::Required))
                {
                    assert!(
                        event
                            .attributes
                            .iter()
                            .any(|kv| kv.key.as_str() == attr.key),
                        "event `{}` on `{}` is missing required attribute `{}`",
                        event_def.name,
                        def.name,
                        attr.key
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn native_otel_ingress_context_parents_the_root_chat_span() {
        // D3's handoff, at the exporter's end: a host that publishes an OTel
        // SERVER span on the context — which `otel::http_layer` now does —
        // gets the root `chat` span parented under it, with no `tracing`
        // subscriber involved anywhere.
        let (exporter, captured) = make_test_exporter();
        let ctx = PipelineContext::new(fresh_request());

        let ingress = exporter
            .tracer
            .span_builder("GET /v1/chat/completions")
            .with_kind(SpanKind::Server)
            .start(&exporter.tracer);
        let ingress_cx = Context::current_with_span(ingress);
        let ingress_span_id = ingress_cx.span().span_context().span_id();

        {
            let _guard = ingress_cx.clone().attach();
            exporter.after_phase(Phase::PreRequest, &ctx).await;
        }
        exporter
            .on_request_end(&ctx, &RequestOutcome::Completed)
            .await;
        ingress_cx.span().end();
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        let root_chat = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Internal)
            .expect("root chat INTERNAL span");
        assert_eq!(
            root_chat.parent_span_id, ingress_span_id,
            "root `chat` parents on the OTel-native ingress span"
        );
    }

    #[tokio::test]
    async fn bridge_ingress_span_still_parents_chat() {
        // A custom host can provide its own `tracing` SERVER span through the
        // OTel bridge. The resulting `chat` span must retain that parent.
        // Native BitRouter ingress is covered separately by
        // `observe_hierarchy.rs`.
        use tracing_opentelemetry::OpenTelemetrySpanExt as _;
        use tracing_subscriber::layer::SubscriberExt as _;

        let (exporter, captured) = make_test_exporter();
        let ctx = PipelineContext::new(fresh_request());

        let subscriber = tracing_subscriber::registry().with(
            crate::telemetry::subscriber::tracing_subscriber_layer(&exporter),
        );
        let ingress_span_id = {
            let _guard = tracing::subscriber::set_default(subscriber);
            let server_span = tracing::info_span!(
                target: "bitrouter::observe::http",
                "http_request",
                otel.kind = "server"
            );
            let entered = server_span.enter();
            let span_id = server_span.context().span().span_context().span_id();
            exporter.after_phase(Phase::PreRequest, &ctx).await;
            exporter
                .on_request_end(&ctx, &RequestOutcome::Completed)
                .await;
            drop(entered);
            span_id
        };
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        let root_chat = spans
            .iter()
            .find(|s| s.name == "chat test-model" && s.span_kind == SpanKind::Internal)
            .expect("root chat INTERNAL span");
        assert!(
            ingress_span_id != opentelemetry::trace::SpanId::INVALID,
            "the bridge produced a real span context to parent on"
        );
        assert_eq!(
            root_chat.parent_span_id, ingress_span_id,
            "root `chat` still parents on a bridged `tracing` ingress span"
        );
    }

    #[tokio::test]
    async fn streamed_request_conforms_to_the_committed_span_schema()
    -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // The widest single lifecycle available in-crate: a streamed request
        // through the real pipeline, so `route`, the hop CLIENT span, `settle`
        // and the root generation are all produced by the code paths that
        // produce them in production rather than by direct hook calls. Content
        // capture is on so the `gen_ai.*.messages` attributes are exercised,
        // and the stream carries a named tool call so the `tool_call.started`
        // event is too.
        let cfg = OtelConfig {
            content_capture: ContentCaptureMode::Full,
            ..OtelConfig::default()
        };
        let (exporter, captured) = make_test_exporter_with(cfg);
        let exporter = Arc::new(exporter);
        let target = fresh_target("openai");
        let routes = Arc::new(StaticRoutingTable::new());
        routes.insert("test-model", vec![target]);

        let mut builder = PipelineBuilder::new();
        builder
            .routing_table(routes)
            .executor(Arc::new(MockExecutor::new(vec![MockResponse::Stream(
                vec![
                    StreamPart::ResponseStarted {
                        id: "chatcmpl-conformance".into(),
                        source_protocol: ApiProtocol::ChatCompletions,
                    },
                    StreamPart::ReasoningDelta {
                        text: "thinking".into(),
                        source_kind: None,
                    },
                    StreamPart::TextDelta {
                        text: "hello".into(),
                    },
                    StreamPart::ToolCallDelta {
                        id: "call-1".into(),
                        name: Some("get_weather".into()),
                        arguments: String::new(),
                        provider_metadata: Default::default(),
                    },
                    StreamPart::Finish {
                        reason: FinishReason::Stop,
                    },
                ],
            )])))
            .observe_hook(OtelObserveHook::new(exporter.clone()));
        let pipeline = Arc::new(builder.build().expect("pipeline builds"));

        let mut request = fresh_request();
        request
            .input
            .generation_prompt_mut()
            .ok_or_else(|| {
                crate::gateway::error::BitrouterError::internal("expected generation fixture")
            })?
            .stream = true;
        let stream = pipeline
            .clone()
            .execute_stream(request)
            .await
            .expect("stream starts");
        let parts: Vec<_> = stream.collect().await;
        assert!(parts.iter().all(Result::is_ok));
        pipeline.drain_pending_settlements().await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        // Guard against the whole check passing on a thinner tree than the
        // schema describes: the three span shapes this lifecycle must produce.
        for (name, kind) in [
            ("chat test-model", SpanKind::Internal),
            ("chat test-model", SpanKind::Client),
            ("settle", SpanKind::Internal),
        ] {
            assert!(
                spans.iter().any(|s| s.name == name && s.span_kind == kind),
                "expected a `{name}` {kind:?} span in the conformance run"
            );
        }
        assert_conforms_to_span_schema(&spans);

        Ok(())
    }

    #[tokio::test]
    async fn failed_request_conforms_to_the_committed_span_schema() {
        // The error half of the schema — `error.type` and the `exception`
        // event on both the hop and the root — is only reachable on a failure,
        // so it gets its own lifecycle.
        let (exporter, captured) = make_test_exporter();
        let mut ctx = PipelineContext::new(fresh_request());
        let target = fresh_target("openai");
        ctx.route_chain = Some(vec![target.clone()]);

        exporter.after_phase(Phase::PreRequest, &ctx).await;
        exporter.after_phase(Phase::Route, &ctx).await;
        exporter.on_hop_start(&ctx, &target).await;
        let err = BitrouterError::Upstream {
            status: 503,
            message: "upstream down".into(),
        };
        exporter
            .on_hop_end(&ctx, &target, HopOutcome::Failed(&err))
            .await;
        exporter
            .on_request_end(&ctx, &RequestOutcome::Failed(err))
            .await;
        assert!(exporter.provider.force_flush().is_ok());

        let spans = captured.lock().unwrap().clone();
        assert!(
            spans.iter().any(|s| s.name == "route"),
            "expected the `route` span in the conformance run"
        );
        assert!(
            spans
                .iter()
                .any(|s| s.events.iter().any(|e| e.name == "exception")),
            "expected an `exception` event in the conformance run"
        );
        assert_conforms_to_span_schema(&spans);
    }

    #[tokio::test]
    async fn full_capture_redacts_fresh_stream_video_identities() -> anyhow::Result<()> {
        use crate::gateway::pipeline::stream::StreamProcessor;
        use bitrouter_ai::protocol::responses::video::VideoStreamStage;

        let mut ctx = PipelineContext::new(fresh_request());
        let (exporter, captured) = make_test_exporter_with(OtelConfig {
            content_capture: ContentCaptureMode::Full,
            ..Default::default()
        });
        let exporter = Arc::new(exporter);
        exporter.after_phase(Phase::PreRequest, &ctx).await;
        let mut processor =
            StreamProcessor::new(Vec::new(), vec![exporter.clone()], ctx.stream_context());
        let forwarded = processor
            .process_part(StreamPart::ResponsesOutputItemStart {
                output_index: 0,
                id: "message-marker".into(),
            })
            .await?;
        assert!(matches!(
            forwarded.as_slice(),
            [StreamPart::ResponsesOutputItemStart { id, .. }] if id == "message-marker"
        ));
        for part in [
            StreamPart::ResponsesVideo {
                output_index: 1,
                stage: VideoStreamStage::Done,
                video: serde_json::from_value(serde_json::json!({
                    "type":"video_metadata_call","id":"metadata-stream-private",
                    "call_id":"meta-stream-private","execution":"server",
                    "file_id":"file-stream-private"
                }))?,
            },
            StreamPart::ResponsesVideo {
                output_index:2,stage:VideoStreamStage::Done,
                video:serde_json::from_value(serde_json::json!({
                    "type":"video_metadata_call","id":"client-metadata-private",
                    "call_id":"client-call-private","execution":"client","video_id":"client-video-private"
                }))?,
            },
            StreamPart::TextDelta {
                text: "Visible answer. metadata-stream-private meta-stream-private file-stream-private client-metadata-private client-call-private client-video-private".into(),
            },
            StreamPart::ReasoningDelta {
                text: "Visible reasoning. meta-stream-private client-video-private".into(),
                source_kind: None,
            },
            StreamPart::Finish {
                reason: FinishReason::Stop,
            },
        ] {
            assert_eq!(processor.process_part(part).await?.len(), 1);
        }
        let mut result = fresh_result(&fresh_target("openai"));
        let crate::gateway::pipeline::types::PipelineOutput::Generation(generation) =
            &mut result.result
        else {
            anyhow::bail!("expected generation result");
        };
        generation.content.clear();
        ctx.execution_result = Some(result);
        exporter
            .on_request_end(&ctx, &RequestOutcome::Completed)
            .await;
        exporter.provider.force_flush()?;
        let spans = captured
            .lock()
            .map_err(|_| anyhow::anyhow!("capture lock unavailable"))?;
        let root = spans
            .iter()
            .find(|span| span.name == "chat test-model" && span.span_kind == SpanKind::Internal)
            .ok_or_else(|| anyhow::anyhow!("root span unavailable"))?;
        let output = str_attr(root, "gen_ai.output.messages")
            .ok_or_else(|| anyhow::anyhow!("streamed output unavailable"))?;
        assert!(output.contains("Visible answer.") && output.contains("Visible reasoning."));
        for private in [
            "metadata-stream-private",
            "meta-stream-private",
            "file-stream-private",
            "client-metadata-private",
            "client-call-private",
            "client-video-private",
        ] {
            assert!(
                !output.contains(private),
                "exported stream-only native handle"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn full_capture_redacts_native_media_without_changing_payloads() -> anyhow::Result<()> {
        let video = |value| -> anyhow::Result<Content> {
            Ok(Content::ResponsesVideo {
                video: serde_json::from_value(value)?,
            })
        };
        let reference = video(serde_json::json!({
            "type":"input_video_reference","execution":"server","file_id":"file-telemetry-private"
        }))?;
        let output = vec![
            video(serde_json::json!({
                "type":"video_metadata_call","id":"metadata-private","call_id":"meta-call-private",
                "execution":"server","file_id":"file-telemetry-private"
            }))?,
            video(serde_json::json!({
                "type":"video_metadata_call_output","id":"metadata-output-private",
                "call_id":"meta-call-private","execution":"server",
                "output":{"duration_seconds":1,"width":1,"height":1,"has_audio":true}
            }))?,
            video(serde_json::json!({
                "type":"video_read_call","id":"read-private","call_id":"read-call-private",
                "execution":"server","file_id":"file-telemetry-private","status":"completed",
                "start_seconds":0,"end_seconds":1,"modalities":["frames","audio"],
                "frames":{"fps":1}
            }))?,
            video(serde_json::json!({
                "type":"video_read_call_output","id":"read-output-private",
                "call_id":"read-call-private","execution":"server","status":"completed",
                "output":{
                    "frames":[{"timestamp_seconds":0,"image_url":"data:image/jpeg;base64,ZnJhbWUtcHJpdmF0ZQ=="}],
                    "audio":{"start_seconds":0,"audio_url":"data:audio/pcm;base64,YXVkaW8tcHJpdmF0ZQ=="}
                }
            }))?,
            Content::Text {
                text: "Visible answer. meta-call-private file-audio-private".into(),
                provider_metadata: Default::default(),
            },
        ];
        let mut request = fresh_request();
        let prompt = request
            .input
            .generation_prompt_mut()
            .ok_or_else(|| anyhow::anyhow!("expected generation fixture"))?;
        prompt.messages.push(Message {
            prefix: None,
            role: Role::User,
            content: vec![
                reference,
                serde_json::from_value(serde_json::json!({
                    "type":"file","media_type":"audio/wav",
                    "data":{"kind":"base64","data":"YXVkaW8tcHJpdmF0ZQ=="},
                    "provider_metadata":{"openai":{"inputKind":"input_audio"}}
                }))?,
                serde_json::from_value(serde_json::json!({
                    "type":"file","media_type":"audio/*",
                    "data":{"kind":"provider_file","id":"file-audio-private"},
                    "provider_metadata":{"openai":{"inputKind":"input_audio"}}
                }))?,
                Content::Text {
                    text: "Visible question. file-telemetry-private".into(),
                    provider_metadata: Default::default(),
                },
            ],
        });
        prompt.messages.push(Message {
            prefix: None,
            role: Role::Assistant,
            content: output.clone(),
        });
        let input_before = serde_json::to_value(&prompt.messages)?;
        let output_before = serde_json::to_value(&output)?;
        let mut result = fresh_result(&fresh_target("openai"));
        let crate::gateway::pipeline::types::PipelineOutput::Generation(generation) =
            &mut result.result
        else {
            anyhow::bail!("expected generation result");
        };
        generation.content = output;
        let mut ctx = PipelineContext::new(request);
        ctx.execution_result = Some(result);
        let (exporter, captured) = make_test_exporter_with(OtelConfig {
            content_capture: ContentCaptureMode::Full,
            ..Default::default()
        });
        exporter.after_phase(Phase::PreRequest, &ctx).await;
        exporter
            .on_request_end(&ctx, &RequestOutcome::Completed)
            .await;
        exporter.provider.force_flush()?;
        let spans = captured
            .lock()
            .map_err(|_| anyhow::anyhow!("capture lock unavailable"))?;
        let root = spans
            .iter()
            .find(|span| span.name == "chat test-model" && span.span_kind == SpanKind::Internal)
            .ok_or_else(|| anyhow::anyhow!("root span unavailable"))?;
        for attribute in ["gen_ai.input.messages", "gen_ai.output.messages"] {
            let recorded = str_attr(root, attribute)
                .ok_or_else(|| anyhow::anyhow!("content attribute unavailable"))?;
            assert!(recorded.contains("video_read_call_output"));
            assert!(recorded.contains("\"redacted\":true"));
            for private in [
                "file-telemetry-private",
                "file-audio-private",
                "metadata-private",
                "metadata-output-private",
                "meta-call-private",
                "read-output-private",
                "read-private",
                "read-call-private",
                "data:image",
                "data:audio",
                "ZnJhbWUtcHJpdmF0ZQ==",
                "YXVkaW8tcHJpdmF0ZQ==",
            ] {
                assert!(!recorded.contains(private), "exported native video data");
            }
        }
        assert_eq!(
            serde_json::to_value(&ctx.require_generation_prompt()?.messages)?,
            input_before
        );
        let generation = ctx
            .execution_result
            .as_ref()
            .and_then(|result| result.result.generation())
            .ok_or_else(|| anyhow::anyhow!("generation result unavailable"))?;
        assert_eq!(serde_json::to_value(&generation.content)?, output_before);
        Ok(())
    }

    #[tokio::test]
    async fn full_capture_redacts_google_continuity_without_changing_transcript()
    -> Result<(), Box<dyn std::error::Error>> {
        use bitrouter_ai::types::{Message, Role};
        let signed = Content::ToolCall {
            id: "fixture-call".into(),
            name: "lookup".into(),
            arguments: "{}".into(),
            provider_executed: false,
            dynamic: false,
            provider_metadata: std::collections::BTreeMap::from([(
                "google".into(),
                serde_json::json!({"thoughtSignature":"fixture-private-signature","replayProof":"fixture-private-proof"}),
            )]),
        };
        let mut request = fresh_request();
        request
            .input
            .generation_prompt_mut()
            .ok_or("expected generation fixture")?
            .messages
            .push(Message {
                prefix: None,
                role: Role::Assistant,
                content: vec![signed.clone()],
            });
        let mut ctx = PipelineContext::new(request);
        let mut result = fresh_result(&fresh_target("google"));
        if let crate::gateway::pipeline::types::PipelineOutput::Generation(generation) =
            &mut result.result
        {
            generation.content.push(signed.clone());
        } else {
            return Err("expected generation result".into());
        }
        ctx.execution_result = Some(result);
        let (exporter, captured) = make_test_exporter_with(OtelConfig {
            content_capture: ContentCaptureMode::Full,
            ..Default::default()
        });
        exporter.after_phase(Phase::PreRequest, &ctx).await;
        exporter
            .on_request_end(&ctx, &RequestOutcome::Completed)
            .await;
        exporter.provider.force_flush()?;
        let spans = captured.lock().map_err(|_| "capture lock unavailable")?;
        let root = spans
            .iter()
            .find(|span| span.name == "chat test-model" && span.span_kind == SpanKind::Internal)
            .ok_or("root span unavailable")?;
        for attribute in ["gen_ai.input.messages", "gen_ai.output.messages"] {
            let recorded = str_attr(root, attribute).ok_or("content attribute unavailable")?;
            assert!(!recorded.contains("fixture-private-signature"));
            assert!(!recorded.contains("fixture-private-proof"));
            assert!(recorded.contains("lookup"));
        }
        assert!(
            ctx.require_generation_prompt()?
                .messages
                .iter()
                .flat_map(|message| &message.content)
                .any(|content| content == &signed)
        );
        Ok(())
    }
}
