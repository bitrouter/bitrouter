# BitRouter SDK

The HTTP service SDK follows the shared BitRouter beta release line. To adopt
it, update both Cargo dependencies together.

```toml
bitrouter-ai = "1.0.0-beta.4"
bitrouter-sdk = "1.0.0-beta.4"
```

The SDK in this workspace enables `bitrouter-ai/contracts` for its typed
service clients. See the [Rust migration notes](../bitrouter-ai/README.md#migrating-rust-callers)
when updating downstream applications to the new package layout.

The default HTTP transport User-Agent reflects the selected SDK version.

HTTP access to an independently running BitRouter gateway. Import request and
response contracts from `bitrouter-ai`; the SDK supplies transport, bounded
SSE consumption. Configuration discovery, daemon lifecycle, provider selection
and storage belong to the serving application.

```rust,no_run
use bitrouter_ai::protocol::chat_completions::ChatRequest;
use bitrouter_sdk::gateway::GatewayClient;

async fn call_gateway() -> Result<(), Box<dyn std::error::Error>> {
    let client = GatewayClient::new("http://127.0.0.1:4356", Some("service-key"))?;
    let request: ChatRequest = serde_json::from_value(serde_json::json!({
        "model": "configured-route",
        "messages": [{"role": "user", "content": "Hello"}]
    }))?;
    let response = client.chat_completions(&request).await?;
    println!("{} choices", response.choices.len());
    Ok(())
}
```

`GatewayClient` supports Chat Completions, Messages, Responses, native Decisions,
model discovery, health and metrics. The three generation protocols also have
`stream_*` methods. Set the request's `stream` field to match the selected method;
the client rejects mismatches before dispatch. Stream items retain their event
name, ID and typed data, including usage-only chunks and native extension data.
Optional response/event fields distinguish missing (`None`), explicit null
(`Some(None)`) and a value (`Some(Some(value))`); use `.flatten()` only when
that distinction is unnecessary. Default wire-payload diagnostics redact their
contents. A Responses `response.failed` event remains a typed terminal response with its
failure status/error. A top-level stream error is an SDK `Error::Stream`.

For BitRouter [Multi-agent Responses](../../docs/orchestration.md),
`responses`/`stream_responses` add `OpenAI-Beta: responses_multi_agent=v1` when
the body enables Multi-agent, names a `resp_br_` parent or contains recognized
public agent history. The caller supplies `multi_agent.enabled`, collects
history, executes functions and handles retries. A Native `store:false` caller resubmits
initial input and each completed response's final output exactly once,
preserving call IDs, attribution and encrypted directed messages. Whole-Run
checkpoints are unsupported. A stored parent cannot switch to `store:false`.

The ordinary `ResponsesRequest` accepts `bitrouter: {"team":"configured-name"}`
through its extra fields. Root's `model` stays the actual requested model.
Member models/harnesses and caller grants belong to the server. Any selected
ACP team requires storage and an explicit server unmetered-inference opt-in.
Adapter model selection does not attest gateway routing, token usage or spend.
Only Native execution can provide the gateway's regular inference metering.

## Building another HTTP gateway

`chat_reply`, `messages_reply` and `responses_reply` select JSON/SSE from the
request's stream flag. They return `gateway::reply::Reply` with bounded,
allowlisted metadata and a `Body::Json` or `Body::Stream`. The stream yields
`bitrouter_ai::stream::StreamItem`, retaining explicit `ProtocolEnd` alongside
typed data events. Its protocol end is not a receipt or settlement decision.
The `stream_*` methods yield protocol-specific data events.

Compose `bitrouter::gateway::http_adapter::response::Reply` with your handlers
when embedding the application adapters. Map SDK errors to safe public
errors yourself; neither headers nor private diagnostics are forwarded by the
adapter. The SDK itself has no production Axum dependency.

The [Axum gateway example](../../apps/bitrouter/examples/axum_gateway.rs) demonstrates all three
generation protocols and Decisions using a shared connection pool:

```sh
BITROUTER_URL=http://127.0.0.1:4356 cargo run -p bitrouter --example axum_gateway
```

It listens on loopback port 4357; deployment identity, middleware and business
logic remain application-owned. Unscoped public reply methods do not add tenant dispatch
authority. Use the [Executions API](../../specs/protocol/executions/README.md) for
caller-addressed requests with a durable receipt.

`GatewayClient::put_execution` sends the original input, Messages headers and
routing policy in one request. To use a selected deployment, pass its immutable
reference as the only entry in `routing.targets`. A first PUT rejected with
`protocol_not_allowed` or `request_unrepresentable` leaves the ID unclaimed.

On the first PUT, read `Submitted::Opened` through its receipt. A terminal
`Event::Output` or `Event::ExecutionError` closes model delivery. Authorized
submissions with `source_evidence: true` can also receive private
`Event::SourceEvidence` chunks before the receipt, including after a terminal
error. Keep those chunks on the authenticated consumer path. The SDK checks
their sequence, byte count and SHA-256 against the corresponding attempt.
After an interrupted stream, use `get_execution` with the original ID to
recover committed facts.

Use `with_options` and `TransportOptions` to configure connect/read/total timeouts
and response/event byte limits. System/environment proxy discovery is disabled
by default; opt in with `system_proxy` when required. The default total timeout is disabled; the read
idle timeout is 120 seconds. Endpoints may include a reverse-proxy prefix and an
optional trailing `/v1`. `None` credentials are for servers whose configuration
permits unauthenticated calls; they do not bypass service authorization.

The default-enabled `http2` Cargo feature forwards `reqwest/http2`.
`TransportOptions::http_version` explicitly selects the transport:

| `gateway::HttpVersion` | Behavior |
| --- | --- |
| `Auto` (default) | HTTPS negotiates HTTP/2 or HTTP/1.1 with ALPN; cleartext HTTP uses HTTP/1.1. |
| `Http1Only` | Always HTTP/1.1, including HTTPS. |
| `Http2PriorKnowledge` (`http2` feature) | Requires HTTP/2; cleartext HTTP sends the h2c preface directly. HTTPS selects only HTTP/2. |

```rust,no_run
use bitrouter_sdk::gateway::{GatewayClient, HttpVersion, TransportOptions};

# #[cfg(feature = "http2")]
# {
let client = GatewayClient::with_options(
    "http://127.0.0.1:4356",
    Some("service-key"),
    TransportOptions {
        http_version: HttpVersion::Http2PriorKnowledge,
        ..Default::default()
    },
)?;
# }
# Ok::<(), bitrouter_sdk::error::Error>(())
```

Use prior knowledge only for an endpoint known to support HTTP/2. There is no
HTTP/1.1 Upgrade probe or retry using a different version on failure. JSON,
submission and SSE methods share the selected protocol and connection pool;
cloned clients share that pool.

To disable HTTP/2, set `default-features = false` on the `bitrouter-sdk`
dependency. `Auto` then uses HTTP/1.1 even if another dependency enables
reqwest's HTTP/2 feature. Enable `bitrouter-sdk/http2` explicitly to opt in
when SDK defaults are disabled.

The transport disables redirects and automatic retries. An interrupted request
may already be executing. An SSE connection ending before its terminal marker
returns `IncompleteStream`; dropping a stream closes local consumption without
claiming upstream cancellation. Service errors retain status, headers and a
structured body when available. If that body cannot be read or decoded, its
failure is recorded separately without discarding authentication or retry
metadata. Default error/client diagnostics exclude credentials and response
bodies.

Gateway wire usage is distinct from canonical model accounting: Messages cache
buckets are not added into `input_tokens`, and Decisions retains its required
native usage object. Protocol adaptation, conversion admission and provider
execution remain in the service.

Use `control::ControlClient` with an explicit origin or `/v1beta/control`
endpoint and a scoped management bearer. Plain HTTP is allowed on loopback.
Remote clients use HTTPS or a local tunnel.

Tenant operations use the installation ID from discovery. The client supports
directory and identity management, tenant bindings, one-time access credential
issuance, upstream credential revisions, routes, policy source, configuration
drafts and activation. `publish_deployment` publishes a retained configuration
and returns opaque references bound to exact provider targets. An operation ID
can recover a deployment's references with `tenant_operation_details` after a
lost response. Access credential secrets are only returned on the first issuance
response. The [Control API](../../specs/protocol/control/README.md) describes the
authorization and replay rules.

For native inference use `GatewayClient` with the tenant credential and the
usual Chat Completions, Messages, Responses or Decisions method. The tenant's
active configuration controls routing.

For owned evaluation on the protected listener, `TenancyClient` exposes the same
seven method names, each with leading `&InstallationId` and `&TenantId`
arguments. The routes are `/control/v1/tenants/{tenant_id}/evals`: POST/GET
`subjects`, GET `subjects/{eval_id}`, POST `results`, POST/GET `snapshots`
(GET adds `/{evidence_root}`), and GET `status`. Use an explicit tenant credential;
an installation operator credential does not authorize these routes. Reads need
current tenant-wide `resource.read`, writes need `evaluation.submit`, and freezing
needs both. The service checks current authority and evaluator eligibility.
Both clients use the public `bitrouter_ai::eval` DTOs and require no
additional SDK feature.

Every owned Eval request, including POST, carries exactly one
`Bitrouter-Installation-Id` header and `Cache-Control: no-store`. The SDK never
caches responses. Subject/result JSON encoding stops at 1 MiB and freeze encoding
at 4 KiB; `FreezeRequest::default()` sends JSON with service-selected time.
Responses respect the smaller of the configured `TenancyOptions` limit and
8 MiB; the default remains 2 MiB. Logical path IDs are bounded and escaped as one
segment. Returned subject IDs and snapshot lookup roots must match the request.
An explicit freeze timestamp must retain the same string spelling in the reply;
equivalent timestamps with different offsets or fractional notation are not
interchangeable snapshot labels. An omitted timestamp uses the service's clock.
The DTOs do not echo tenant/installation, and `AdmissionOutcome` does not echo
the submitted eval ID or idempotency key. The SDK checks bounded wire identities
but cannot independently attest server namespace or correlate a result receipt
by recreating private digest algorithms. Use a trusted endpoint.

Owned Eval read errors use `Error::Tenancy`, retaining status, headers (including
the service's `no-store`) and the optional existing tenancy error body. After a
mutation is sent, any failed or untrustworthy response is conservatively wrapped
in `Error::OwnedEvalUnknown { source }`. This includes 401/403/503: a ledger write
may commit before a final authority check denies the response. The error's
`dispatch_state=not_started` only describes provider work, not ledger commit.
No management operation ID is invented, no automatic retry occurs, and freeze
has no exactly-once recovery guarantee. Inspect the ledger with current authority
before deciding whether to explicitly resubmit identical subject/result content.
These client methods do not enable server endpoints or change capability flags.
