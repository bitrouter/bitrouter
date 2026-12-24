//! Gateway adapters and HTTP transports composed with shared protocol codecs.

use crate::gateway::model::error::Result;
use crate::gateway::model::target::ModelTarget;
use async_trait::async_trait;
use bitrouter_ai::conversion::admission::ReasoningReplay;
use bitrouter_ai::conversion::protocol::SseEvent;
use bitrouter_ai::conversion::protocol::{rendered_finish_reason, stash_raw_finish_reason};
use bitrouter_ai::conversion::stream::{SseFrame, StreamError};
use bitrouter_ai::types::{ApiProtocol, GenerateResult, Prompt, StreamPart};
use std::collections::HashMap;
use std::sync::Arc;

/// Core error adaptation; codec state stays in the protocol library.
struct Decoder(Box<dyn bitrouter_ai::conversion::protocol::StreamDecoder>);
impl StreamDecoder for Decoder {
    fn decode(&mut self, event: &SseEvent) -> Result<Vec<StreamPart>> {
        self.0.decode(event).map_err(Into::into)
    }
    fn pending_terminal(&self) -> Option<StreamPart> {
        self.0.pending_terminal()
    }
    fn presentation_tail(&self) -> Vec<StreamPart> {
        self.0.presentation_tail()
    }
    fn finish(&mut self) -> Result<Vec<StreamPart>> {
        self.0.finish().map_err(Into::into)
    }
}
struct Encoder(Box<dyn bitrouter_ai::conversion::protocol::StreamEncoder>);
impl StreamEncoder for Encoder {
    fn encode(&mut self, part: &StreamPart) -> Result<Vec<SseFrame>> {
        self.0.encode(part).map_err(Into::into)
    }
    fn encode_error(&mut self, message: &str) -> Vec<SseFrame> {
        self.0.encode_error(message)
    }
    fn encode_stream_error(&mut self, error: &StreamError) -> Vec<SseFrame> {
        self.0.encode_stream_error(error)
    }
    fn finish(&mut self) -> Result<Vec<SseFrame>> {
        self.0.finish().map_err(Into::into)
    }
}

macro_rules! shared_adapter {
    ($adapter:ident, $codec:path $(, $target:item)*) => {
        impl super::InboundAdapter for $adapter {
            fn parse_request(&self, body: serde_json::Value) -> crate::gateway::model::error::Result<bitrouter_ai::types::Prompt> {
                bitrouter_ai::conversion::protocol::InboundAdapter::parse_request(&$codec, body).map_err(Into::into)
            }
            fn render_response(&self, result: &bitrouter_ai::types::GenerateResult, prompt: &bitrouter_ai::types::Prompt, request_id: &str) -> crate::gateway::model::error::Result<serde_json::Value> {
                bitrouter_ai::conversion::protocol::InboundAdapter::render_response(&$codec, result, prompt, request_id).map_err(Into::into)
            }
            fn stream_encoder(&self, request_id: &str, model: &str) -> Box<dyn super::StreamEncoder> {
                Box::new(super::Encoder(bitrouter_ai::conversion::protocol::InboundAdapter::stream_encoder(&$codec, request_id, model)))
            }
        }
        impl super::OutboundAdapter for $adapter {
            fn protocol(&self) -> bitrouter_ai::types::ApiProtocol { bitrouter_ai::conversion::protocol::OutboundAdapter::protocol(&$codec) }
            fn render_request(&self, prompt: &bitrouter_ai::types::Prompt) -> crate::gateway::model::error::Result<serde_json::Value> {
                bitrouter_ai::conversion::protocol::OutboundAdapter::render_request(&$codec, prompt).map_err(Into::into)
            }
            fn admission(&self, prompt: &bitrouter_ai::types::Prompt) -> bitrouter_ai::conversion::conversion_report::ConversionReport {
                bitrouter_ai::conversion::protocol::OutboundAdapter::admission(&$codec, prompt)
            }
            fn parse_response(&self, body: serde_json::Value) -> crate::gateway::model::error::Result<bitrouter_ai::types::GenerateResult> {
                bitrouter_ai::conversion::protocol::OutboundAdapter::parse_response(&$codec, body).map_err(Into::into)
            }
            fn stream_decoder(&self) -> Box<dyn super::StreamDecoder> {
                Box::new(super::Decoder(bitrouter_ai::conversion::protocol::OutboundAdapter::stream_decoder(&$codec)))
            }
            fn supports_response_format(&self) -> bool { bitrouter_ai::conversion::protocol::OutboundAdapter::supports_response_format(&$codec) }
            $($target)*
        }
    };
}

pub mod chat_completions;
pub mod decisions;
pub mod generate_content;
pub mod messages;
pub mod responses;
#[cfg(test)]
mod tests;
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
/// Stateless. Pair with a [`Transport`] in [`OutboundDispatch`].
pub trait OutboundAdapter: Send + Sync {
    /// The wire protocol this adapter speaks.
    fn protocol(&self) -> ApiProtocol;

    /// Render a canonical [`Prompt`] into this protocol's upstream request body.
    fn render_request(&self, prompt: &Prompt) -> Result<serde_json::Value>;

    /// Render a canonical request for one concrete selected model target.
    ///
    /// Custom adapters may use generic rendering. A built-in adapter
    /// overrides this only when provider/model compatibility
    /// changes wire spelling without changing canonical prompt semantics.
    fn render_request_for_target(
        &self,
        prompt: &Prompt,
        _target: &ModelTarget,
    ) -> Result<serde_json::Value> {
        self.render_request(prompt)
    }

    /// Render for a target to which `replay` proves that retained reasoning
    /// items may be sent. Adapters that cannot replay them render as
    /// usual, and [`Self::admission_with`] keeps refusing such items for them.
    fn render_request_with(
        &self,
        prompt: &Prompt,
        target: &ModelTarget,
        _replay: &ReasoningReplay,
    ) -> Result<serde_json::Value> {
        self.render_request_for_target(prompt, target)
    }

    /// [`Self::admission`] for a target to which `replay` proves that retained
    /// reasoning items may be sent.
    fn admission_with(
        &self,
        prompt: &Prompt,
        _replay: &ReasoningReplay,
    ) -> bitrouter_ai::conversion::conversion_report::ConversionReport {
        self.admission(prompt)
    }

    /// Selected-interface representation checks, including wire dialect
    /// constraints that generic protocol admission cannot know.
    fn admission_for_target(
        &self,
        prompt: &Prompt,
        _target: &ModelTarget,
        replay: &ReasoningReplay,
    ) -> bitrouter_ai::conversion::conversion_report::ConversionReport {
        self.admission_with(prompt, replay)
    }

    /// Content-free admission shared by direct calls and router preflight.
    /// Custom adapters can add rules for effects their request renderer detects.
    fn admission(
        &self,
        prompt: &Prompt,
    ) -> bitrouter_ai::conversion::conversion_report::ConversionReport {
        use bitrouter_ai::conversion::conversion_report::{
            ConversionDisposition, ConversionEffect, ConversionIssue, ConversionLocation,
            ConversionReason, ConversionStage,
        };
        let mut report =
            bitrouter_ai::conversion::admission::request_admission(prompt, &self.protocol());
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

    /// Parse a provider response body into a canonical [`GenerateResult`].
    fn parse_response(&self, body: serde_json::Value) -> Result<GenerateResult>;

    /// A fresh stateful decoder turning this protocol's SSE events into
    /// canonical [`StreamPart`]s.
    fn stream_decoder(&self) -> Box<dyn StreamDecoder>;

    /// Whether this protocol can honour
    /// [`Prompt::response_format`](bitrouter_ai::types::Prompt::response_format).
    /// Default is `false` so callers can reject unsupported requests
    /// rather than silently dropping the schema. The three built-in adapters
    /// override this to `true`.
    fn supports_response_format(&self) -> bool {
        false
    }
}

pub(crate) fn target_admission(
    adapter: &dyn OutboundAdapter,
    prompt: &Prompt,
    target: &ModelTarget,
    replay: &ReasoningReplay,
) -> bitrouter_ai::conversion::conversion_report::ConversionReport {
    let mut report = adapter.admission_for_target(prompt, target, replay);
    let document_inputs = match target.api_protocol {
        ApiProtocol::ChatCompletions => target.compatibility.chat_completions.document_inputs,
        ApiProtocol::Responses => target.compatibility.responses.document_inputs,
        ApiProtocol::Messages => target.compatibility.messages.document_inputs,
        _ => bitrouter_ai::types::DocumentInputs::NativeInline,
    };
    report.issues.extend(
        bitrouter_ai::conversion::admission::document_target_admission(
            prompt,
            &target.api_protocol,
            document_inputs,
        )
        .issues,
    );
    report
        .issues
        .extend(crate::gateway::providers::google_chat::admission(prompt, target).issues);
    report
        .issues
        .extend(crate::gateway::providers::native_agents::admission(prompt, target).issues);
    report
}

/// Dispatch policy for one outbound provider — endpoint URL shape and
/// authentication scheme.
///
/// The built-in protocols ship with their own straightforward transports
/// (Bearer / `x-api-key` / `x-goog-api-key`); a platform-specific provider
/// overrides this trait to install e.g. AWS SigV4 signing or Azure AAD
/// tokens. The trait is async so signers that need credential resolution or
/// async key fetches can run them here.
#[async_trait]
pub trait Transport: Send + Sync {
    /// The wire protocol this transport speaks. Must match the paired
    /// [`OutboundAdapter`]'s [`protocol()`](OutboundAdapter::protocol).
    fn protocol(&self) -> ApiProtocol;

    /// The endpoint URL for an upstream request. `stream` distinguishes the
    /// streaming endpoint from the non-streaming one when the protocol does
    /// (Google encodes it in the path verb).
    fn endpoint_url(&self, target: &ModelTarget, stream: bool) -> String;

    /// GET URL for this protocol's model catalog. `None` means the protocol
    /// does not publish a list; callers must not substitute a generation.
    fn model_catalog_url(&self, _target: &ModelTarget) -> Option<String> {
        None
    }

    /// Model ids from a successful catalog body, in response order. `None`
    /// means the body is not this protocol's list document.
    fn parse_model_catalog(&self, _body: &serde_json::Value) -> Option<Vec<String>> {
        None
    }

    /// Apply authentication to a fully-built request. The body is already
    /// serialized so signers that hash the body (SigV4, HMAC) can read it.
    /// Receives ownership of the request and returns it ready to send.
    async fn authorise(
        &self,
        request: reqwest::Request,
        target: &ModelTarget,
    ) -> Result<reqwest::Request>;
}

/// OpenAI- and Anthropic-shaped catalog: `{ "data": [{ "id": "…" }] }`.
/// An empty `data` array is a list. Any other shape is not.
pub(crate) fn catalog_ids(body: &serde_json::Value) -> Option<Vec<String>> {
    let data = body.get("data")?.as_array()?;
    let mut ids = Vec::with_capacity(data.len());
    for entry in data {
        let id = entry.get("id").and_then(serde_json::Value::as_str)?;
        if id.is_empty() {
            return None;
        }
        ids.push(id.to_string());
    }
    Some(ids)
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

pub(crate) fn tenant_adapter_for(protocol: &ApiProtocol) -> Option<Box<dyn InboundAdapter>> {
    if matches!(protocol, ApiProtocol::Custom(name) if name ==
        bitrouter_ai::tenancy::generate_content::PROTOCOL)
    {
        Some(Box::new(generate_content::GenerateContentAdapter))
    } else {
        inbound_adapter_for(protocol)
    }
}

/// One `(adapter, transport)` pair for one outbound protocol.
struct DispatchEntry {
    adapter: Arc<dyn OutboundAdapter>,
    transport: Arc<dyn Transport>,
}

/// Borrowed `(adapter, transport)` pair returned by [`OutboundDispatch::lookup`].
pub type DispatchHandle<'a> = (&'a Arc<dyn OutboundAdapter>, &'a Arc<dyn Transport>);

/// Registry the executor consults to dispatch an outbound request: maps
/// [`ApiProtocol`] → ([`OutboundAdapter`], [`Transport`]). Built-in protocols
/// are pre-registered by [`OutboundDispatch::builtin`]; plug-in crates call
/// [`register`](Self::register) to add their own.
///
/// See the [module-level docs](self) for a Bedrock-shaped example.
pub struct OutboundDispatch {
    entries: HashMap<ApiProtocol, DispatchEntry>,
}

impl OutboundDispatch {
    /// An empty registry. Useful only for tests; production callers want
    /// [`builtin`](Self::builtin).
    pub fn empty() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    /// A registry pre-populated with the three built-in protocols.
    pub fn builtin() -> Self {
        let mut d = Self::empty();
        d.register(
            Arc::new(chat_completions::ChatCompletionsAdapter),
            Arc::new(chat_completions::ChatCompletionsTransport),
        );
        d.register(
            Arc::new(messages::MessagesAdapter),
            Arc::new(messages::MessagesTransport),
        );
        d.register(
            Arc::new(responses::ResponsesAdapter),
            Arc::new(responses::ResponsesTransport),
        );
        d
    }

    /// Register one `(adapter, transport)` pair. Both must agree on their
    /// `protocol()`; a mismatch is a programming error and panics. Re-
    /// registering the same protocol overwrites the previous entry.
    pub fn register(&mut self, adapter: Arc<dyn OutboundAdapter>, transport: Arc<dyn Transport>) {
        let protocol = adapter.protocol();
        assert_eq!(
            protocol,
            transport.protocol(),
            "OutboundAdapter and Transport must agree on protocol() — got {} vs {}",
            adapter.protocol(),
            transport.protocol(),
        );
        self.entries
            .insert(protocol, DispatchEntry { adapter, transport });
    }

    /// Look up the dispatch entry for `protocol`. Returns the adapter and the
    /// transport as a borrowed pair so callers don't pay a clone per request.
    pub fn lookup(&self, protocol: &ApiProtocol) -> Option<DispatchHandle<'_>> {
        self.entries
            .get(protocol)
            .map(|e| (&e.adapter, &e.transport))
    }
}

impl Default for OutboundDispatch {
    fn default() -> Self {
        Self::builtin()
    }
}

/// Strip ANSI escape sequences and control bytes from a model name before it
/// is used for routing. v0 #276: an escape sequence such as `\x1b[1m` leaking
/// into the model name produced a 500; after sanitising, an unknown model is a
/// clean 404. The result is trimmed; empty input stays empty (the router then
/// 404s).
pub fn sanitize_model_name(raw: &str) -> String {
    // First drop CSI escape sequences: ESC `[` … final byte in `@`..=`~`.
    let mut without_csi = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // consume an optional `[` and everything up to the final byte
            if chars.peek() == Some(&'[') {
                chars.next();
                for inner in chars.by_ref() {
                    if ('@'..='~').contains(&inner) {
                        break;
                    }
                }
            }
            continue;
        }
        without_csi.push(c);
    }
    // Then drop any remaining control / delete bytes.
    without_csi
        .chars()
        .filter(|c| !c.is_control() && *c != '\u{7f}')
        .collect::<String>()
        .trim()
        .to_string()
}
