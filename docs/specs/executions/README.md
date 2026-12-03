# Caller-addressed executions

Status: **proposed, `executions/1.0.0-beta.2`**, with `executions/1.0.0-beta.1`
retained unchanged. This document specifies a
contract for implementation and review. Endpoint availability is deployment-specific.

An application can name a generation before submitting it, choose an authorized
deployment or routing policy, receive native model output and recover the same
execution after losing the connection. An audit consumer can read execution
facts independently of the submitting process. The submitter's identity,
replay semantics and retained receipt format form one compatibility boundary.
The [wire schema](wire.schema.json) defines the JSON objects. MUST, SHOULD and
MAY specify requirements on conforming peers.

## Version and existing interfaces

`/v1beta/executions` is the HTTP collection. `executions/1.0.0-beta.1` and
`executions/1.0.0-beta.2` are the exact contract identifiers. Beta.2 adds
only each receipt attempt's [`finish_reason`](#attempt-finish-reason); every
other object has the same shape in both. Every Executions request **body**,
status view, independently storable receipt, feed page and API error carries
a `spec_version`. Output events inherit the contract version and native
protocol of the submission. The URL, SDK version and service build do not
select the wire revision.

Missing versions and unknown fields in an envelope fail validation, including
`finish_reason` in beta.1. Writers and readers MUST reject unsupported
versions, including a later `beta.N`, without dispatch or reinterpretation. A
changed wire meaning gets a new contract identifier. Promotion to a stable URL
is a separate contract decision.

Both versions share the URL, and each request selects its version explicitly.
The submission's `spec_version` selects the version of its inline receipt, and
a fence body's selects the view it returns. A by-ID `GET` accepts the optional
`spec_version` query and the collection accepts it for the feed; omission
means beta.1, including after a server upgrade. A version is a representation
of the same committed facts: one receipt revision read in beta.1 and beta.2
differs only by `finish_reason`. Error bodies have the same shape in both
versions; Core labels them `executions/1.0.0-beta.1`. Submissions compare by
version, so the same ID submitted again under the other version is an
`id_conflict`.

Existing Chat Completions, Responses and Messages endpoints retain their public
request/response formats. Clients MUST NOT downgrade an ambiguous Executions
submission by sending the generation to an older endpoint.

## Operations and authority

| Operation | Success |
| --- | --- |
| `PUT /v1beta/executions/{id}` with a `Submission` | First success: `201 text/event-stream` carrying native output followed by one committed receipt. Equivalent repeat: `303` with the same `Location`. |
| `GET /v1beta/executions/{id}?spec_version={version}` | `200` with a `View` containing current state and the latest receipt when available. The query is optional and is the only one accepted. |
| `PUT /v1beta/executions/{id}/fence` with a `FenceRequest` | `200` with the resulting `View`. Atomically prevents first admission if it has not happened. |
| `GET /v1beta/executions?after={cursor}&limit={n}` | Optional audit feed. `200` with a `Page` or `501 feed_unavailable` if disabled. |

The caller chooses `{id}`, a case-sensitive, single ASCII path segment matching
`^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$`. Clients send it literally. Each key
belongs to the persistent service installation, authenticated tenant and stable
principal. Credential rotation preserves that scope. For example, a service
can bind a business attempt to an ID before its first network call. Multiple
executions can use the same deployment.

Any tenant may be granted access. Submit, status read, fence and audit-feed
access require current authority for the operation and its scope. Deployment or
policy use additionally requires a current execution grant on those resources.
A known ID, cursor or deployment reference grants no access. An audit reader
can be delegated access to a specific owner's facts. Each read credential must
resolve to exactly one owner namespace for these paths; refuse ambiguous scope.
The feed applies the same boundary as per-ID reads, so two principals' locally
identical IDs cannot collide in a page. Clients cannot set the owner in the body.

Provision endpoints and upstream credentials on the authenticated management
plane. [Control deployment publication](../control/README.md#deployments)
returns the deployment references for `routing.targets`.
A deployment reference is an opaque immutable revision bound to model, endpoint,
protocol capabilities and credential revision. Publishers return or map these
references before execution. Rotation issues a new reference. An existing
reference MUST NOT silently acquire another destination or credential.

## Submit and return native output

For example, send the following body to `PUT /v1beta/executions/ex_781` with
`Content-Type: application/json` and `Accept: text/event-stream`. Here
`dep_B@7` is a deployment reference already granted to the caller.

```json
{
  "spec_version": "executions/1.0.0-beta.1",
  "routing": {"targets": ["dep_B@7"]},
  "input": {
    "protocol": "chat_completions",
    "body": {
      "model": "example/text",
      "messages": [{"role": "user", "content": "Hello"}],
      "stream": true
    }
  }
}
```

- `input.protocol` selects `chat_completions`, `responses` or `messages`.
  Validate `input.body` as that native request, including its model, output
  limit and stream flag. Native model field names and protocol defaults apply.
  A server may explicitly refuse unsupported protocols or native features
  before sending. Executions fields are consumed by Core.
- Omitted `routing` selects the configured route for the requested model.
  `routing.policy` selects an immutable policy revision. `routing.targets`
  selects an ordered list of 1–64 distinct immutable deployments. These two
  alternatives are exclusive. A singleton authorizes only that deployment.
  The targets must belong to one published configuration and route revision,
  with the same admission mode. Every target must support the requested model,
  protocol and required features. An incompatible list fails before dispatch
  with `422 unsupported_input`.
  Fallback to a later entry requires evidence that the prior attempt can safely
  be replaced, within the authorized limits and before incompatible public
  output or tool effects. Ambiguous dispatch MUST NOT trigger fallback.
- Optional `limits.accept_before` is an exclusive UTC timestamp for **first
  admission**. A first admission at or after it is refused. It does not expire
  an accepted request or establish its completion. Configured hard limits and
  live authorization continue to apply. The server freezes the effective
  configuration and target revisions at admission.

First success sets `Location: /v1beta/executions/{id}` and
`Content-Type: text/event-stream` for both native output modes.
`input.body.stream` (or its native default) controls the granularity of the
model output. An explicit `Accept` that excludes SSE on a first submission
yields `406` before dispatch. A duplicate returns
`303 See Other` with that Location. Following it performs a status GET; the
status representation is not model output. Beta.1 guarantees recovery of the
execution identity and facts. It does not promise regeneration, output storage
or stream resumption. Clients can use their original ID even if they never
received a response header.

### Output and inline receipts

A complete submission stream has this sequence of application events:

```text
output (zero or more intermediate) → output (terminal: true) → receipt → EOF
```

Core MUST flush the terminal output as soon as it is available, independently
of receipt persistence. It then waits for a committed receipt, emits it once
and closes the response. Each outer SSE `data` is JSON. Comments can keep the
connection alive, including while waiting for the receipt.

**Non-streaming model request.** Emit exactly one `output` with the complete
native JSON response in `data` and `terminal: true` (schema
`CompleteOutputEvent`), then one `receipt`. For example:

```text
event: output
data: {"data":{"id":"chatcmpl-1","object":"chat.completion","created":1796083200,"model":"example/text","choices":[{"index":0,"message":{"role":"assistant","content":"Hello"},"finish_reason":"stop"}]},"terminal":true}

event: receipt
data: {"spec_version":"executions/1.0.0-beta.1","execution_id":"ex_781","revision":1,"state":"succeeded","attempts":[{"attempt_id":"a1","deployment":"dep_B@7","outcome":"succeeded","usage":{"source":"provider","uncached_input_tokens":12,"cached_input_tokens":4,"output_tokens":7}}]}

```

**Streaming model request.** Emit an `output` per native event in order. Mark
only the final native event with `terminal: true`. This example shows the end
of a Chat stream:

```text
event: output
data: {"data":{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1796083200,"model":"example/text","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}}

event: output
data: {"data":"[DONE]","terminal":true}

event: receipt
data: {"spec_version":"executions/1.0.0-beta.1","execution_id":"ex_781","revision":1,"state":"succeeded","attempts":[{"attempt_id":"a1","deployment":"dep_B@7","outcome":"succeeded","usage":{"source":"provider","uncached_input_tokens":12,"cached_input_tokens":4,"output_tokens":7}}]}

```

- `output` carries an `OutputEvent`. Its `data` is the native JSON payload
  with all public fields preserved, or the literal string `"[DONE]"` for
  Chat's sentinel. Optional `event` and `id` carry native SSE field values
  when present. A relay emits `data: [DONE]` for the sentinel and JSON for an
  object. Event order, names, IDs and payload semantics survive relaying. If a
  deployment requires byte-exact upstream evidence, it must capture it at the
  observation boundary. SSE comments may be used as transport heartbeats.
- `terminal` is omitted on intermediate events and set to `true` on the
  actual final native event. Core MUST deliver all preceding native events,
  including any requested usage chunk, before it. Examples include Chat's
  `[DONE]`, Messages' `message_stop`, and Responses' `response.completed`,
  `response.incomplete` or `response.failed`. Preserve a native terminal
  error as an error. Neither Chat's `finish_reason` alone nor an unexpected
  EOF supplies a native terminal. No further output may follow that event.
- `receipt` carries the durable `Receipt` itself with the matching execution ID,
  revision and facts. Check authority to disclose this execution's receipt at
  admission and delivery. Later revisions are available through authorized
  GET or feed reads; consumers deduplicate by owner, execution ID and revision.
  Native event IDs and the feed cursor have separate meanings.

**Relaying to a client.** On terminal output, a relay writes the complete
native JSON body or the native final SSE event to its downstream client,
finishes that HTTP response and records the delivery outcome. The relay keeps
its Core response reader alive independently and asynchronously reads the
receipt. Finishing the downstream response MUST NOT cancel that reader.

If the Core connection breaks before terminal output, the relay has incomplete
model output. If it breaks after terminal output but before the receipt, the
Executions stream is incomplete even when the downstream response was fully
delivered. Recover the receipt by the original execution ID or feed. Neither
disconnect cancels durable receipt finalization. A null receipt, an early EOF
or a duplicate submission is never a substitute for the required receipt event.

## Identity, races and retention

Authenticate the caller and validate the envelope. Reject duplicate JSON keys,
including in the native input, before a parser discards them. Compare submissions
by the version, input, explicit routing and limits. JSON member order, whitespace
and equivalent string escaping are insignificant. Array order is significant.
Compare JSON numbers by exact decimal value (e.g. `1` equals `1.0`); validation
must reject unrepresentable values rather than rounding distinct inputs into
the same submission. Optional fields may be omitted; explicit null is accepted
only where the schema allows it. Compare `accept_before` by its submitted
string. Raw credentials, trace IDs and server-selected defaults do not enter the
comparison. Beta.1 admits `anthropic-version` and ordered `anthropic-beta`
values for Messages as semantic headers. Compare their values after trimming
HTTP outer whitespace, preserving value order and absence. Other headers
cannot add upstream execution semantics in beta.1.

New admission MUST atomically claim the scoped ID, persist the request identity
and frozen execution intent before an upstream send. An authorized repeat with
equivalent content observes the original even after the deadline or a policy
change. Different content for an admitted ID yields `409 id_conflict`.
Recheck authority before any actual send. A crash after a possible upstream
send can yield `unknown`; recovery MUST NOT silently send it again.

A fence uses a JSON body containing only `spec_version`. It competes with first
admission on the same key. If it wins, `state` is `fenced`, repetitions are
idempotent and a delayed submit returns `409 execution_fenced`. If admission
won, the fence returns the original state without stopping execution. A status
`404`, transport failure or dropped stream proves neither non-execution nor
upstream cancellation.

An ID MUST NOT be reused in its ownership scope. Keep sufficient durable
identity or a tombstone after output, evidence or full records expire.
An authorized request for a retired ID returns `410 execution_retired`;
retirement cannot re-open first admission. A definitive `fenced` response can
authorize the caller to use a different ID for a replacement.

## Execution facts and receipt feed

The separately versioned [lifecycle read](lifecycle.md) can expose durable
observation times to an authorized execution reader.

A `View` has `accepted` or `running` while work is pending, `fenced` when first
admission was prevented, and `succeeded`, `failed`, `cancelled` or `unknown`
when reporting an observed outcome or uncertainty. Pending and fenced views
carry `receipt: null`. Other views carry a receipt matching their ID and state.
An absent receipt or unavailable count MUST NOT be interpreted as zero.

```json
{
  "spec_version": "executions/1.0.0-beta.1",
  "execution_id": "ex_781",
  "state": "succeeded",
  "receipt": {
    "spec_version": "executions/1.0.0-beta.1",
    "execution_id": "ex_781",
    "revision": 1,
    "state": "succeeded",
    "attempts": [{
      "attempt_id": "a1",
      "deployment": "dep_B@7",
      "outcome": "succeeded",
      "usage": {
        "source": "provider",
        "uncached_input_tokens": 12,
        "cached_input_tokens": 4,
        "output_tokens": 7
      }
    }]
  }
}
```

Record each actual upstream attempt in send order, including failures and
uncertain sends. Attempt IDs are unique within an execution. Rejected or skipped
candidates do not become fabricated attempts. A successful execution names a
successful attempt. Each reported count is a nonnegative integer; the two input
buckets are disjoint. Null represents an unavailable dimension. When the native
meter only supplies aggregate input and the cache split is unknown, both buckets
are null. A usage object identifies provider-reported or independently measured
quantities; `usage: null` denotes absent qualified metering. Receipts contain
execution facts. Public client delivery, prices, billing decisions, prompts,
credentials and generated content are outside their payload.

A receipt revision is an immutable positive integer scoped to the execution.
Later evidence, including resolution of `unknown`, produces a higher revision.
Feed entries are committed receipt revisions in publication order. Omit
`after` to start at the earliest retained entry. `limit` defaults to 100 and
accepts 1–100; pages may be shorter to bound bytes. Each page has `items`
and an opaque, exclusive `next_cursor` usable even on an empty page. An empty
poll MUST NOT skip a later publication. Cursors bind installation, authority
scope and contract revision. Reject a mismatched cursor; an expired cursor
returns `410 cursor_expired`. A reader saves a cursor after durable consumption,
deduplicates by owner, execution ID and receipt revision, and may recover known
outstanding IDs by GET. On cursor expiry it can open a fresh feed and reconcile
outstanding IDs; expired historical evidence need not be reconstructible.

### Attempt finish reason

In beta.2 every attempt carries `finish_reason`: the provider's finish reason
committed with that attempt's validated terminal, normalized to `stop`,
`length`, `tool_calls`, `content_filter`, `error` or `other`. It is `null` when
no validated provider terminal was observed, including an HTTP rejection, a
transport loss or EOF before any provider terminal (even after partial
output), a cancelled or unknown attempt, and receipts committed before finish
capture. Every validated failed terminal is `error`: a provider
error event, a Responses `failed` status, a Chat error chunk, or a Chat
`finish_reason: "error"` in an HTTP 200 response, even after partial output.
An `error` finish has a `failed` outcome. Each attempt keeps its own finish: a
later fallback never lends one to an earlier attempt. Provider strings, error
text and billing decisions are not carried.

| Native protocol | Source | Mapping |
| --- | --- | --- |
| Chat Completions | `choices[].finish_reason` (first non-null) | `stop`; `length`; `tool_calls`/`function_call` → `tool_calls`; `content_filter`; `error`; any other value → `other` |
| Messages | `stop_reason` (JSON or `message_delta.delta`) | `end_turn`/`stop_sequence` → `stop`; `max_tokens` → `length`; `tool_use` → `tool_calls`; `refusal` → `content_filter`; `pause_turn` or any other value → `other` |
| Responses | terminal `status` and `incomplete_details.reason` | `completed` → `stop`, or `tool_calls` when output has a `function_call`/`custom_tool_call` item; `incomplete` with `max_output_tokens` → `length`, with `content_filter` → `content_filter`, otherwise `other`; `failed` → `error` |

The value is read from the original provider payload before protocol
conversion, so it does not depend on the native protocol delivered to the
client. The inline receipt and a later beta.2 read of the same revision carry
the same finish.

## Failure and compatibility cases

Before SSE response headers are sent, an Executions error uses JSON with `spec_version`
and an `error` object containing `code` and `message`. The HTTP status reports
the error on this call. Once streaming has started, use the native terminal
boundary above to classify a broken stream; query the named execution for its state. Neither an
error status nor a missing terminal event grants permission to submit a second ID.

| Condition | Required result |
| --- | --- |
| Missing/wrong/unsupported version, unknown envelope field, malformed input or cursor | `400`; a first submission starts no work |
| First submission only accepts `application/json` | `406` before dispatch, including for a non-streaming native request |
| Unsupported protocol capability, invalid target/model combination or invalid native semantics | `422` before dispatch |
| Missing/invalid bearer or insufficient authority | `401` or `403`; resources outside read visibility may appear as `404` |
| Same ID and content from concurrent requests or a rotated credential for the same principal | One durable admission; repeats return `303` to the same resource |
| Same ID, different content, prior fence, or first admission deadline elapsed | `409` with `id_conflict`, `execution_fenced` or `admission_expired` respectively |
| Disconnection after acceptance and uncertain upstream outcome | Original ID remains queryable; recovery cannot infer a safe resend |
| Absent vs. measured zero cache usage, or corrected evidence | Preserve the distinction; publish a new receipt revision for a correction |
| Native JSON requested | One terminal `output` carrying the entire native object, followed by one committed `receipt` |
| Native terminal forwarded while the receipt is pending | Downstream HTTP response finishes; the same Core stream remains open for the receipt |
| Core connection breaks after terminal output but before the receipt | Preserve the downstream delivery outcome; reconcile the original execution by ID or feed |
| Core stream truncated before native terminal | Report incomplete output; never synthesize success from EOF or an execution receipt |
| Beta.1 reader after a beta.2 submission, or a beta.2 read of an earlier receipt | Beta.1 reads omit `finish_reason`; a receipt committed before finish capture reads `null` in beta.2 |
| Executions stream lost after terminal output, before the receipt | A beta.2 GET of the committed revision returns the same `finish_reason` the inline receipt carried |
| Restart, downgrade or a later beta reading persisted facts | Read the exact supported revision or fail visibly; never reinterpret or reroute old work |
| Earlier service or client with only native/ordered APIs | Its existing endpoints retain their original contracts; encountering an unsupported beta route/version is an explicit capability failure |
