# bitrouter-ai

Lightweight public contracts shared by BitRouter, BRO and the HTTP SDK. Import
types from their defining modules:

```rust
use bitrouter_ai::types::{Prompt, ReasoningEffort, ToolResultOutput};
use bitrouter_ai::protocol::chat_completions::ChatRequest;
```

Model content, protocol requests/responses, stream termination, control reports,
routing identities, artifact identities, Policy, Eval and tenancy DTOs live here.
Serde representation and intrinsic field validation stay beside these types.
Provider metadata and native payloads carry data, never authority to replay
work under a different account.

The `control` reports carry routing and artifact identities consumed by typed
clients. Managed tenant resources carry `policy` source. The service compiles
the policy and checks authorization. `eval` defines independently retained
subjects, results and frozen snapshots.

`executions` defines named submissions and receipts. `tenancy` defines
resource, execution and usage evidence payloads under the
[service API](../../specs/protocol/service-api/README.md).

JSON decoding preserves finite pricing values and object insertion order
independently of application feature unification. Nested tool schemas can form
part of a retained manifest digest; a decode/encode must preserve those members.

Local harness types, including tool permissions, effect outcomes, turn events,
snapshots and skill records, live in [BRO](../../apps/bro/src).
Request-check callbacks and registration, lifecycle events, observation schema,
bounded response encoding and Axum adapters belong to `bitrouter::gateway`.
The [application example](../../apps/bitrouter/examples/axum_gateway.rs) composes
its adapters with the SDK. `stream::ServerEvent` remains the decoded SSE event
structure; `StreamItem` carries explicit protocol termination separately.

## Features

- The base crate provides model and native wire types, stream events, and shared
  routing and artifact identities. Set `default-features = false` for just these types.
- `contracts` is enabled by default. It adds BitRouter-owned Control, Executions,
  Policy, Eval and service records. The SDK explicitly enables this feature.
- `conversion`: [request, response and stream conversion](#embedded-conversion) for Chat
  Completions, Messages and Responses. The gateway enables this feature.
- `schema`: JSON Schema support for enabled types. The Policy and Eval schema
  examples use both `contracts` and `schema`.

Each combination stays free of HTTP transports, async runtimes, databases and
terminal libraries. Protocol revision declarations are described in the
[specification index](../../specs/protocol/README.md).

## Migrating Rust callers

Existing service imports continue to work with the default features. If you
disable defaults, enable `contracts` to use these types. Replace
`bitrouter-protocol` with `bitrouter-ai` and enable `conversion`. Import native
adapters from `bitrouter_ai::conversion::protocol`, preflight checks from
`bitrouter_ai::conversion::admission`, and stream, error and wire types from the
corresponding modules under `bitrouter_ai::conversion`.

## Embedded conversion

Enable `bitrouter-ai/conversion` to use the gateway's Chat Completions,
Responses and Messages converters in process. Callers provide transport,
authorization, routing and billing. The crate also defines the native wire
types and canonical model types used by the adapters.

### Convert a request

The source inbound adapter parses and checks the native request. The target
outbound adapter checks its canonical representation before rendering:

```rust
use bitrouter_ai::conversion::admission::{ReportAdmission, request_admission};
use bitrouter_ai::conversion::protocol::{InboundAdapter, OutboundAdapter};
use bitrouter_ai::conversion::protocol::messages::MessagesAdapter;
use bitrouter_ai::conversion::protocol::responses::ResponsesAdapter;
use bitrouter_ai::types::ApiProtocol;

let prompt = ResponsesAdapter.parse_request(serde_json::json!({
    "model": "selected-model",
    "max_output_tokens": 64,
    "input": "Hello"
}))?;
request_admission(&prompt, &ApiProtocol::Messages).require_admitted()?;
let request = MessagesAdapter.render_request(&prompt)?;
assert_eq!(request["max_tokens"], 64);
# Ok::<(), bitrouter_ai::conversion::error::ModelError>(())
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

### Convert a stream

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

### Admission and authority

`bitrouter_ai::conversion::admission::request_admission` provides content-free
diagnostics for preflight.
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

Run `cargo test -p bitrouter-ai --no-default-features --features conversion` for standalone codec
coverage. Core's existing conversion matrix and gateway tests also exercise this
shared implementation.
