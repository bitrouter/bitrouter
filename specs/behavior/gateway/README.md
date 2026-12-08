# Gateway adaptation

## Endpoints and upstream contracts

| Method/path | Inbound protocol |
| --- | --- |
| POST `/v1/chat/completions` | [Chat Completions](https://platform.openai.com/docs/api-reference/chat) |
| POST `/v1/messages` | [Messages](https://platform.claude.com/docs/en/api/messages) |
| POST `/v1/responses` | [Responses](https://platform.openai.com/docs/api-reference/responses) |
| POST `/v1/decisions` | Decisions, using the [public DTOs](../../../crates/bitrouter-ai/src/decisions.rs) |
| GET `/v1/models` | Available only when model listing is enabled |
| GET `/health`, `/metrics` | Host health and metrics; not inference protocols |

MCP endpoints are described in the [MCP gateway profile](README.md#mcp-adaptation).
Provider/model configuration and auth determine which operation can actually
run. A listed model or catalog record is not proof of adapter availability,
authorization, pricing or support for every operation. Requests requiring an
unsupported conversion or operation must fail rather than silently claim faithful
execution. The current set of accepted fields, extension handling and failure
behavior is described by the relevant public DTO and adapter; callers should
consult the corresponding vendor specification for the base protocol.

## Executions relay

`bitrouter relay --upstream URL` starts a native inference listener on
`127.0.0.1:4356` (`--listen` overrides it). It accepts the three generation
POSTs listed above and exposes `GET /health`. Every POST submits its original
native body once to the fixed Core origin under a new execution ID. Supply
a tenant access credential through `Authorization: Bearer …` or `x-api-key`.
Conflicting credentials fail before dispatch. The upstream Core authenticates
the caller, authorizes generation and receipt access, and holds provider
credentials. Use HTTPS for credentials crossing an untrusted network.

By default the upstream resolves the requested model under its active
configuration. `--deployment REF` submits a singleton `routing.targets` to
pin all requests on this listener to an immutable Control-published deployment.
The listener preserves Messages version and beta headers. An admitted response
includes `bitrouter-execution-id` for authorized lookups on the upstream Core.
Client tools run in the client. Each subsequent generation gets its own execution.
Native terminal output ends the downstream response while the relay continues
reading the same upstream attachment through its receipt. An interrupted native
stream ends in a delivery error. When the attachment breaks, the relay makes one
authorized status read using the original ID and records its outcome. See the [Executions relay contract](../../protocol/executions/README.md#submit-and-return-native-output).

## Streaming and termination

Streaming uses server-sent events where supported. Chat Completions ends with
`[DONE]`; Messages uses `message_stop`; Responses has a completed, incomplete or
failed terminal event. Decisions is JSON. A finish reason, successful HTTP
status, EOF, keepalive or a decoded ordinary event does not by itself prove a
successful protocol end. An upstream/transport error after HTTP headers cannot
change the already committed HTTP status. An implementation must not present a
truncated or mismatched stream as successful completion, and must not synthesize
a successful terminal from a transport error. The application may send its Chat
error-then-DONE trailer; that trailer is not proof of success.

Same-protocol transport preserves supported extension fields and absent/null
distinctions where represented by the public wire types. Cross-protocol
conversions can be lossy or unsupported; client applications requiring exact
fidelity should use a compatible native protocol and verify required features.
A client must tolerate unknown response fields, but must not interpret an
unknown terminal event as success. The SDK does not automatically replay a request after uncertain delivery;
the gateway may apply configured upstream retry or fallback policy. No
provider-side exactly-once execution is promised, and a disconnect may leave
the upstream outcome unknown.

## Owned tenant service

The opt-in [tenant service](../tenancy/README.md) uses an exclusively owned
file-backed SQLite database on Unix or, with `db-postgres`, a PostgreSQL database
under a session advisory lock. It uses a protected control listener and supports
immutable resource publication, revision-bound SDK dispatch and durable
execution receipts with separate native usage evidence.
[Tenant routing](../tenancy/tenant-routing.md) describes the actual-send limits and health
state inside the authorized retained candidate set.

## Model Policy and Eval

Gateway model Policy selects a model and optional effort while preserving
admitted context. Semantic classification yields a `policy::RouteClass`.
Policy source files and tenant resources use the same typed document. The
runtime binds the immutable resource revision and literal policy name, and
validates dependencies and live authority before dispatch. Operator-configured
server tools and provider continuation have separate permissions.

The minimum gateway includes model Policy and tenant Eval exchange. External
evaluators submit facts about the exact configuration and can freeze the
evidence. An authorized operator publishes an immutable Policy revision and
activates it with an explicit compare-and-swap operation.

Before startup, storage validates the current schema and retained authority
under single-process ownership. Shared gateway mode is retired. An uncertain upstream outcome remains
unknown during reconciliation. See [tenant service](../tenancy/README.md) for
receipt and configuration ownership.

## Adapter validation

Authentication, routes and model availability are deployment-specific. Unknown
fields and validation are governed by each protocol and its selected adapter;
this contract does not promise that an arbitrary unknown request field is
forwarded. The [adapter contracts](../../../crates/bitrouter-ai/src/protocol)
and their consuming tests define the supported conversion shapes.

## MCP adaptation

When configured, the gateway accepts JSON-RPC requests at `POST /mcp/{server}`
and an aggregate path (normally `/mcp`, configurable). Direct requests select
one named upstream; the aggregate merges eligible upstreams and namespaces
items. The gateway is not an arbitrary JSON-RPC tunnel: it relays supported
standard methods and an explicit extension allowlist. Unsupported methods fail
rather than being forwarded. Downstream connection identity and request context
are not forwarded as the upstream's own identity.

When `Accept: text/event-stream` is requested, gateway frames contain JSON-RPC
messages in SSE `data:` events. The stream ends after its final result or first
error. Without streaming, the response is JSON. Protocol failures use JSON-RPC
error objects, and HTTP status can also reflect a transport or pipeline failure.
A client must handle both layers and must not infer execution success solely
from an HTTP status.

## Negotiation and skills

The upstream configuration `mcp.upstream_protocol` selects lifecycle:
`auto` (default) and `2026-07-28` use modern discovery with classified legacy
fallback; `latest` selects the legacy initialize path. Discovery timeout or a
correlated legacy-classified JSON-RPC error can trigger fallback. Transport,
malformed or uncorrelated replies and modern security/metadata rejections do
not authorize fallback. Upstream tasks or input-required tool results that the
gateway cannot represent are errors, not synthesized successful tool output.

The supported skills extension methods are `skills/list`, `skills/get` and,
when advertised, `resources/directory/read`. On aggregate routes `skill://`
URIs are namespaced by upstream and reversed on dispatch. Unsupported URI
schemes are not silently converted into a different upstream's identity.
Unrecognized extension metadata is preserved where represented by the skills
wire types. Source permission and per-skill consent are independent of the
existence of cached content; listing a skill does not authorize execution.
Upstream connections use configured server credentials, not a downstream user's
inference credential. Connection sharing does not confer tenant isolation.

Schemas and bounded skills representations are in the [wire types](../../../apps/bitrouter/src/skills/wire.rs).
The protocol is evolving; callers must use discovered capabilities, tolerate
unknown optional response fields, reject unsupported required behavior and
handle errors.

## MCP connection ownership

The gateway retains configured upstream clients, aggregation, server-side tool
execution and skill relay; it does not ship a separate first-party local
control-origin MCP server. Shell-capable local agents use structured CLI and the
BitRouter skill. The upstream connection pool is keyed by configured server
name and uses daemon-scoped credentials. Deriving per-request headers alone
cannot isolate callers sharing that connection: a future per-caller credential
model would need an appropriate pool identity and authorization design.

A native harness uses its own explicit source grants and execution ownership.
Gateway cache membership, upstream metadata and downloaded skill bytes do not
confer native consent or workspace authority. Keep those boundaries with
[harness resource loading](../bro/harness-resources.md).

## Related behavior

- [File inputs](file-inputs.md)
- [Configuration-state comparison](configuration-state.md)
- [Compiled extensions and request checks](extensions.md)
- [Observation and export](observability.md)
- [Remote administration](remote-administration.md)

Project ID: `gateway`

The [streaming tool loop](../streaming-tool-loop/README.md) exercises native extraction between two Core processes. Comparing saved and active state after a rejected remote reload still needs coverage.

Coverage: [terminal delivery and attachment recovery](../../../apps/bitrouter/src/gateway/execution_relay/tests.rs).
