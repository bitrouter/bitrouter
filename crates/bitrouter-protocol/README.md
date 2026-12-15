# BitRouter Protocol

Embeddable Chat Completions, Responses and Messages codecs, using the same
implementation as the BitRouter gateway. This crate depends on the public
contracts in `bitrouter-ai`. It has no HTTP client, HTTP server, async runtime,
credential lookup, routing or billing policy.

Use matching BitRouter workspace releases for `bitrouter-ai`,
`bitrouter-protocol` and, when needed, `bitrouter-sdk`. Matching the local crates
does not establish the version or selected-target capabilities of a remote Core.

## Convert a request

The source inbound adapter parses and checks the native request. The target
outbound adapter checks its canonical representation before rendering:

```rust
use bitrouter_protocol::protocol::{InboundAdapter, OutboundAdapter};
use bitrouter_protocol::protocol::messages::MessagesAdapter;
use bitrouter_protocol::protocol::responses::ResponsesAdapter;

let prompt = ResponsesAdapter.parse_request(serde_json::json!({
    "model": "selected-model",
    "max_output_tokens": 64,
    "input": "Hello"
}))?;
let request = MessagesAdapter.render_request(&prompt)?;
assert_eq!(request["max_tokens"], 64);
# Ok::<(), bitrouter_protocol::error::ModelError>(())
```

For a successful complete body, call the provider protocol's
`parse_successful_response`, then the
client protocol's `render_response` with its original prompt and a
caller-selected request ID. Rendering enforces the existing output compatibility
rules and preserves stashed native finish reasons when rendering their source
wire. The public factories `inbound_adapter_for` and `outbound_adapter_for`
select the three built-in generation protocols; Decisions and custom protocols
return `None`.

`parse_successful_response` applies Core's existing complete-body validation:
Responses must have a completed/incomplete status and nonempty ID, and malformed
Chat output retains independently reported usage in its response error. The
lower-level `parse_response(Value)` is a projection for already validated input;
it does not establish a successful terminal. The caller still owns HTTP status
handling and native failure delivery. In particular, never render a failed or
pending Responses object through the successful-response path.

## Convert a stream

Create one source `stream_decoder()` and one destination
`stream_encoder(request_id, model)` per generation. Feed each parsed native SSE
`SseEvent` to `decode`, then each returned `StreamPart` to `encode`. Each call
can produce zero or multiple parts or frames. Keep both state machines alive
across all events; tool IDs and argument fragments depend on their state.

After clean upstream EOF, process all parts from `decoder.finish()`. Validate
the terminal outcome before calling `encoder.finish()` to emit trailing frames;
the caller owns delivery and records any downstream failure. EOF alone is not success:
for example, a truncated Chat stream can finish without emitting any terminal.
`pending_terminal()` exposes validated termination held for trailing usage,
without consuming decoder state. A Responses terminal can itself report
failure or incomplete output.

A codec failure can occur after some output has been delivered. Stop normal
encoding and use `encode_stream_error` with a caller-selected safe
`StreamError`. Codecs preserve native error facts; HTTP status selection,
diagnostic redaction, retry decisions and delivery accounting belong to the
embedding application. Provider execution/usage and downstream delivery remain
separate facts.

## Native Responses extensions

On Responses-to-Responses conversions, persistent-reasoning configuration and
the `clock` declaration retain their native form. Ordered timing/clock items
and input `configuration_update` items use hook-visible
`Content::ResponsesItem`; streaming timing/clock output uses
`StreamPart::ResponsesItem`. The codec checks known structural fields, retains
additional fields and does not interpret the deadline or run the clock.
Input configuration updates carry only `type` and an object-valued `reasoning`,
not arbitrary tool or instruction changes.
Native `incomplete_details` survives full results and stream terminals, including
`reasoning_deadline_exceeded`. Nonportable extensions are refused on foreign
wires rather than dropped. Existing encrypted-reasoning replay checks still apply.
Contradictory source statuses, cross-kind output-slot collisions, changed clock
correlations and duplicate post-hook output IDs are rejected. Extension-bearing
SSE must have a representable opening order and complete matching terminal
snapshots; unsupported overlap or a terminal omitting streamed items is not
treated as a successful lossless conversion. An explicit null effort remains
null, and native input items retain their canonical assistant role.
The mixed SSE subset requires owned content, closed slots and matching
observed/done/terminal data. It refuses phased messages, annotated/refusal
content and multi-part text lanes instead of silently losing them. Legacy-only
stream admission and existing JSON phase handling are unchanged. Rejected
opening IDs do not enter later error snapshots; final JSON validation also
checks extensions produced by generic canonical tool branches. Low-level
Responses projection errors retain independently checked usage, not a proof
of successful completion.

This does **not** implement persistent execution or background response
retrieval/cancellation. Pending Responses objects remain invalid on the
successful-response path. Model support, configuration validity, timeouts,
polling, tools and explicit renewal belong to the provider and embedding owner.
See the [codec contract](../../specs/behavior/gateway/protocol-codecs.md#native-responses-persistent-reasoning-extensions).

## Admission and authority

`conversion::request_admission` provides content-free diagnostics for preflight.
The real parsing/rendering entry points perform their checks even if preflight
was skipped. `ModelError::Incompatible` retains the report and distinguishes
request rejection, target exclusion, replay refusal and output failure.

The library preserves the gateway's existing conversion rules, including
refusals. It does not prove credential-bound replay authority or guarantee that
a selected provider/model accepts a request. Core retains target compatibility,
Google account-bound checks, authentication and HTTP transport. Semantic
continuation commitments exposed by the Responses codec grant no authorization.

Canonical usage and rendered usage retain the gateway's existing presentation
semantics. Use qualified execution receipts for metering; rendering is not a
source of billing evidence.

Run `cargo test -p bitrouter-protocol --all-features` for standalone codec
coverage. Core's existing conversion matrix and gateway tests also exercise this
shared implementation.

`cargo run -p bitrouter-protocol --example responses_extension_probe` reads a
JSON witness from stdin (`operation`: `request`, `json` or `sse`) to verify
native settings and response roundtrips. It performs no network calls and reads
no credentials; an embedding-owned live runner supplies bounded upstream
observations. Do not put credentials in witness files or publish raw encrypted
reasoning histories.
