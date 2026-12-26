# Caller-addressed executions

Status: **proposed, `executions/1.0.0-beta.5`**. This document specifies a
contract for implementation and review. Endpoint availability is deployment-specific.

An application can name a generation before submitting it, choose an authorized
deployment or routing policy, receive native model output and recover the same
execution after losing the connection. An audit consumer can read execution
facts independently of the submitting process. The submitter's identity,
replay semantics and retained receipt format form one compatibility boundary.
The [wire schema](wire.schema.json) defines the JSON objects. MUST, SHOULD and
MAY specify requirements on conforming peers.

The [protocol conversion contract](protocol-conversion.md) governs admission, source
evidence, failures and caller-format presentation. An execution can use different
input and upstream protocols while retaining its authorized deployment identity.

## Version and existing interfaces

`/v1beta/executions` is the HTTP collection. `executions/1.0.0-beta.5` is the
exact contract identifier. Every Executions request **body**, status view,
independently storable receipt, feed page and API error carries
this `spec_version`. Output events inherit the contract version and native
protocol of the submission. The URL, SDK version and service build do not
select the wire revision.

Missing versions and unknown fields in a beta.5 envelope fail validation.
Writers and readers MUST reject unsupported versions, including a later
`beta.N`, without dispatch or reinterpretation. A changed wire meaning gets
a new contract identifier. Serve one active beta at a time. Ordinary GET and fence project the active
representation, including for old records. They have no version selector.
Stop new admission, drain streams and record outstanding IDs before switching
writers and readers. Recover outstanding work by the original ID. Restore an
older binary only against an isolated, compatible store or after verifying it
can read every outstanding obligation. See the [shared compatibility rules](../README.md#compatibility-over-a-supported-major).

Beta.5 adds authorized managed file inputs. First admission prepares verified
inline bytes in bounded process memory and atomically freezes a private file
metadata manifest with its claim. The public request cannot supply a manifest.
Equivalent repeats resolve the original claim before file access, including after
deletion or restart. No retry reloads files or dispatches inference again. Raw
provider file IDs retain their previous refusal. Current file read permission
is required again at send. File deletion only blocks new admission; it does not
invalidate an already prepared admitted snapshot. Recovery after process loss
returns the original facts and never resumes preparation. The frozen identity
encoder remains unchanged. The original self-contained input and output formats
remain available. Old beta.4 durable records project through beta.5; live beta.4
requests are rejected. See [managed Files](../../behavior/gateway/managed-files.md).

Beta.4 replaced the beta.3 native-only submission. It admits compatible directed
protocol pairs at first PUT and separates upstream
attempt outcomes from presentation. The default permits all three protocols.
Publish a same-protocol restriction before cutover where required. See the
[compatibility and recovery rules](protocol-conversion.md#compatibility-and-conformance).

Existing Chat Completions, Responses and Messages endpoints retain their public
request/response formats. Clients MUST NOT downgrade an ambiguous Executions
submission by sending the generation to an older endpoint.

## Operations and authority

| Operation | Success |
| --- | --- |
| `PUT /v1beta/executions/{id}` with a `Submission` | First success: `201 text/event-stream` carrying native output followed by one committed receipt. Equivalent repeat: `303` with the same `Location`. |
| `GET /v1beta/executions/{id}` | `200` with a `View` containing current state and the latest receipt when available. |
| `PUT /v1beta/executions/{id}/fence` with a `FenceRequest` | `200` with the resulting `View`. Atomically prevents first admission if it has not happened. |
| `PUT /v1beta/executions/{id}/cancel` with a `CancelRequest` | `200` with the resulting `View`. Stops the caller's running execution and settles it `cancelled`, or returns the state it already reached. |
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

**Delegated recovery.** An installation administrator issues an audit-reader
access credential (Control `{"kind":"audit_reader"}`) for one tenant and the
submitting `principal_id`. That credential resolves to exactly that owner
namespace and reads the status of its executions by ID. Only a reader issued
with `"recovery": true` also fences them, and it holds the
`execution.recover` permission. A reader issued without it, the default,
gets `403` for a fence. No reader can submit. A read of another principal's ID
returns `404`, because it resolves in the reader's own namespace. A fence of
such an ID also acts only on that namespace, where the ID is unused, so it
returns `200` with a `fenced` view and the other principal's execution is
unaffected. Its authority does not depend on the owner's other credentials or on
the tenant lifecycle. It keeps working after the submitting credential is
revoked and while the tenant is `suspended` or `deleting`, so a service can
settle outstanding work for an owner it is shutting off. The administrator
can issue the reader before or after suspending the tenant. A fence by the reader
has the ordinary fence semantics: it prevents a first admission that has not
happened and otherwise returns the original state. Revoking or expiring the
reader ends the delegation. Bound credentials keep the ordinary rules:
fencing needs current submit authority, and a revoked credential or inactive
tenant is refused.

A fence writes a permanent claim, so a recovery reader could fence unused IDs
that the owner later submits, and each fence uses storage reserved for
maintenance. Issue recovery readers only to the service that settles the
owner's work, not to an outside auditor. Core does not limit how many fences a
recovery reader writes; that risk is accepted because only an installation
administrator can issue one.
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
  "spec_version": "executions/1.0.0-beta.5",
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
- Native client tools are forwarded, never executed. `tools`, `tool_choice`
  and the protocol's other function-calling fields reach the provider as part
  of the native request, under the same identity comparison as the rest of
  `input.body`. Core runs no tool loop and makes no further upstream call for a
  tool call. The provider's tool-call output streams back as ordinary native
  `output` events, and that attempt's `finish_reason` is `tool_calls`. A caller
  that executes the tool submits the next turn as a new execution ID. Tool
  results in the native history are forwarded the same way.
- Only tools the caller executes are forwarded:
  - function tools and Messages `custom` tools;
  - Responses `custom`, `local_shell`, `apply_patch`, `computer` and
    `computer_use_preview`, a Responses `shell` whose `environment.type` is
    `local`, and a Responses `namespace` whose nested `tools`, at any depth,
    are all forwarded tools (an empty or absent `tools` qualifies);
  - a top-level Responses `video_read` with explicit `execution: client`,
    under the closed [client video profile](../../behavior/gateway/file-inputs.md#native-client-responses-video):
    one client declaration, exclusive application references, client-only
    typed history and inline frame/audio results. This does not allow nested
    video declarations, hosted video/files or other server work. The selected
    interface separately needs `client_video` and positive tools/video input;
  - Messages `bash_<date>`, `text_editor_<date>`, `computer_<date>`,
    `computer_toolset_<date>`, `memory_<date>` and `browser_toolset_<date>`,
    where `<date>` is exactly eight digits (e.g. `bash_20250124`), so a
    server tool that only shares a prefix is not forwarded.

  A provider-executed tool fails before dispatch with `422 unsupported_input`;
  the error message says it needs a tenant-owned (BYOK) provider credential.
  That covers Responses `web_search`, `code_interpreter`, `file_search`,
  `image_generation` and `mcp`, a Responses `shell` with a `container_auto`
  or `container_reference` environment or none (OpenAI does not document
  where an environment-less shell runs), a Responses `namespace` that
  contains any refused tool, Responses `tool_search` (where it executes is
  not settled), Messages server tools such as `web_search_*`, `web_fetch_*`
  and `code_execution_*`, Messages `mcp_toolset`, and every other
  provider-defined tool. A BitRouter
  server-tool declaration such as `bitrouter:advisor` or `bitrouter:fusion` is
  refused the same way. Such tools run and bill inside the shared upstream
  account, where the receipt does not fully record their cost, and can resolve
  another tenant's provider objects.
- Every top-level member of `input.body` must be a documented member of the
  native API that starts no provider-side work; any other member fails before
  dispatch with `422 unsupported_input`. The error message is the one for
  provider-executed tools. Non-standard extensions such as `plugins` or
  `enable_search` are refused, and so are `service_tier`, Responses `prompt`
  (a stored prompt), Messages `container` and `mcp_servers`, and Chat
  Completions `web_search_options`. The allowed members are, for Chat
  Completions: `model`, `messages`, `tools`, `tool_choice`,
  `functions`, `function_call`, `temperature`, `top_p`, `max_tokens`,
  `max_completion_tokens`, `reasoning_effort`, `response_format`, `seed`,
  `stop`, `presence_penalty`, `frequency_penalty`, `n`, `logprobs`,
  `top_logprobs`, `logit_bias`, `stream`, `stream_options`, `store`,
  `parallel_tool_calls`, `user`, `metadata`, `modalities`, `audio`,
  `prediction`, `verbosity`, `safety_identifier`, `prompt_cache_key` and
  `prompt_cache_retention`. For Responses: `model`, `input`, `previous_response_id`,
  `instructions`, `tools`, `tool_choice`,
  `temperature`, `top_p`, `max_output_tokens`, `max_tool_calls`, `reasoning`,
  `text`, `top_logprobs`, `include`, `truncation`, `stream`, `stream_options`,
  `store`, `background`, `parallel_tool_calls`, `user`, `metadata`,
  `client_metadata`, `safety_identifier`, `prompt_cache_key` and
  `prompt_cache_retention`. For Messages:
  `model`, `system`, `messages`, `tools`, `tool_choice`, `max_tokens`,
  `temperature`, `top_p`, `top_k`, `stop_sequences`, `thinking`,
  `context_management`, `output_config`, `output_format`, `cache_control`,
  `stream` and `metadata`.
- A Responses `reasoning.experimental.persistent` setting and native
  timing/clock/configuration-update history require a tenant-owned (BYOK)
  provider credential. Shared-credential submissions fail before dispatch with
  `422 unsupported_input`, even with plain text input, no `clock` tool and
  omitted, false or null `background`. An upstream requirement for the clock
  declaration is not an authorization check at this boundary.
- A provider file reference fails before dispatch with `422
  unsupported_input`: a Responses `input_file` or `input_image` with `file_id`,
  a Messages content `source` of type `file`, a Chat Completions `file` part
  with `file_id`, or such a reference in a tool result. So does a Responses
  input `reasoning` item with a non-null `id` that carries neither a valid
  inline text payload nor non-empty `encrypted_content`. The provider would
  need to hydrate the item from stored state.
  The reserved `file_br_` IDs are the exception: they resolve under the
  installation/tenant/principal owner and require current `files.read`.
  Chat's reserved managed-image URI is also resolved locally. Unknown, foreign,
  expired or deleted managed IDs fail 404 before admission. These do not grant
  access to provider account files. Other IDs resolve in the shared upstream account. The error message is the
  one for provider-executed tools.
- A Responses target accepts self-contained assistant reasoning with one or more
  non-empty `reasoning_text` parts and absent or null `encrypted_content`.
  Core sends the ordered `content` and `summary` and removes the provider item ID
  and the IDs paired with it. Tool outputs keep their original `call_id`.
  A target using another protocol drops the native reasoning as before.
- An encrypted Responses input `reasoning` item is replayed only to the upstream
  credential and model that produced it. Only the organization that produced
  its `encrypted_content` can decrypt it, and another one refuses the whole
  request. While an attempt streams or returns Responses output, Core notes the
  SHA-256 of each non-empty `encrypted_content`, at most 16 for each attempt.
  When the attempt ends with a validated successful terminal, Core records
  them with that attempt's credential, credential version and native model, in
  the transaction that commits the receipt. A failed, cancelled or unknown
  attempt records nothing. A record is scoped to the receipt's tenant, proves a
  replay for 30 days and is not counted in receipt capacity. Turns of
  [Responses WebSocket sessions](../../behavior/tenancy/README.md#responses-websocket-sessions)
  write and use the same records. Each receipt of either kind that commits
  removes at most 64 expired records. When dispatch of a
  submission that replays reasoning starts, Core waits up to 10 seconds for this tenant's
  running attempts that produced one of its items to commit or fail their
  receipts, then reads the records once for the execution. Before each
  attempt to a Responses target, Core sends a replayed item, as its `type`,
  `summary` and `encrypted_content` only, when its record names that
  attempt's credential at the same version and the same model. Otherwise, and
  for every target of another protocol, it drops the item and removes the
  provider item IDs of the assistant items that follow it up to the next
  `reasoning` item or non-assistant item, because the provider pairs those IDs
  with the dropped item. A `local_shell_call` then carries its `call_id` as its
  required `id`. A dropped item is logged in Core's diagnostics, never refuses
  the submission and does not appear in the receipt. An ordered fallback to
  another credential, model or protocol therefore drops an item that the first
  target sent. The request identity uses the submitted body.
- Client video uses that same reasoning provenance without another proof format.
  Each caller-submitted metadata/read result starts one new execution and one
  generation. Full ordered replay with proven ciphertext is not a stored
  continuation. Conversation hydration, hosted tools and provider-file admission
  remain excluded. Pending client video calls can occur
  in native `status: completed`; receipts classify them as `tool_calls` without
  rewriting native output status. Missing/unproven reasoning retains the
  preceding drop/refusal rules. `compatibility.responses.stateless` still
  forbids ciphertext, including proven content; ordinary HTTP `store: false`
  does not enable that separate dialect.
- Responses also support `previous_response_id` for a provider-confirmed stored
  response. This is distinct from client-supplied full history: Core retains
  only the existing owner-bound continuation metadata, not a new transcript.
  JSON and SSE response identifiers use the public `brc_` encoding of the
  caller-addressed execution ID, rather than exposing the provider response ID.
  A follow-up passes that public identifier and only its new input.
  - The existing continuation authority checks installation, tenant, principal,
    route, credential revision, effective authentication and producing model.
    A raw provider ID, another owner's ID, an expired mapping or an unavailable
    origin cannot authorize an upstream send. `store: false` creates no mapping.
  - The currently authorized target list must still contain the original
    Responses target. Core narrows it to that target, preserves its original
    deployment ordinal for admission and receipts, and never falls back to a
    different provider after a continuation failure.
  - Successful mapping publication uses the existing required-finalization and
    delivery acknowledgement path. Client cancellation, lost delivery and
    unconfirmed work retain its existing compensation and recovery fences.
  - Only response and parent identifiers are rewritten on the native wire;
    source evidence and opted-in retained source frames keep their original
    provider identities. Existing mappings remain readable without migration.
    Older servers reject a continuation submission; full-history requests stay
    compatible in both directions. Conversations API objects remain unsupported.
- A Messages submission names `anthropic-version` `2023-06-01` or
  `2026-10-21` at most once. An absent header means `2023-06-01`. Another
  value, or more than one, fails before dispatch with `422 unsupported_input`.
  On `2026-10-21` the native body must also meet the request rules that version
  adds. These inputs fail before dispatch with `422 invalid_native_input`:
  - a `temperature`, `top_p` or `top_k` other than `null`, even at its default
    value;
  - a `document` block directly in an `assistant` message;
  - a `text` block with non-empty `citations` in a `user` message, directly
    or in a `search_result`, including a `search_result` inside a
    `tool_result`.

  These rules only add refusals. An admitted `2026-10-21` request therefore
  means the same under `2023-06-01`, and Core forwards `2023-06-01` for both
  versions, which every Messages upstream accepts. A deployment's
  `generation_defaults` can still fill the temperature that such a request
  omits. The request identity uses the submitted value. See the
  [Anthropic migration guide](https://platform.claude.com/docs/en/api/migration-2026-10-21).
- Core forwards only these Messages `anthropic-beta` values:
  `interleaved-thinking-2025-05-14`, `fine-grained-tool-streaming-2025-05-14`,
  `token-efficient-tools-2025-02-19`, `output-128k-2025-02-19`,
  `prompt-caching-2024-07-31`, `context-management-2025-06-27`,
  `structured-outputs-2025-11-13`, `effort-2025-11-24`,
  `computer-use-2024-10-22`, `computer-use-2025-01-24` and
  `computer-use-2025-11-24`. It drops any other value instead of refusing the
  submission, because harnesses such as Claude Code send profile betas
  (`claude-code-20250219`) on every request. A beta for a provider-side feature
  or a differently priced mode therefore never reaches the provider; the body
  checks above refuse the members and tools that would need it. The request
  identity uses the submitted values, not the forwarded subset.
- A `background` member other than `false` or `null` fails before dispatch with
  `422 unsupported_input`. A background Responses request returns before
  generation finishes and keeps running at the provider, so Core could observe
  neither the terminal, the usage nor a cancellation of that work. `false` and
  `null` are admitted on every protocol; only Responses defines the member, so
  Core removes it from a Chat Completions or Messages body before forwarding.
- Omitted `routing` selects the configured route for the requested model.
  `routing.policy` selects an immutable policy revision. `routing.targets`
  selects an ordered list of 1–64 distinct immutable deployments. These two
  alternatives are exclusive. A singleton authorizes only that deployment.
  The targets must belong to one published configuration and route revision,
  with the same admission mode. Every target must support the requested model,
  protocol and required features. An incompatible list fails before dispatch
  with the corresponding [admission error](protocol-conversion.md#error-contract).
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
status representation is not model output. Beta.4 guarantees recovery of the
execution identity and facts. Clients can use their original ID even if they
never received a response header. Output storage requires the opt-in below.
There is no stream resumption.

### Retained Responses output

A client can send `Bitrouter-Retain-Output: responses-ndjson-v1` on its first
execution PUT for a streaming Responses request. It participates in the
submission fingerprint. A duplicate with different retention intent conflicts.
Repeated or unknown header values, other protocols and non-streaming input
are invalid. Omission preserves the existing fingerprint and storage behavior.

For a successful native Responses stream, the receipt transaction also inserts
an immutable SHA-256 commitment and the ordered data records. Each record is
the exact UTF-8 JSON data payload followed by one LF, including the final LF.
The commitment covers these bytes, including whitespace. SSE headers,
delimiters, comments, IDs, private evidence and framing stay out of the log.
Core discards the whole capture on conversion, multiline data, a counter
mismatch or size above 4 MiB including delimiters. Failed and unknown attempts
have no readable result. A crash before the transaction commits can still
leave an unknown execution. The read path never invokes a model.

`GET /v1beta/executions/{id}/output` returns 200 with
`application/x-ndjson`, `Bitrouter-Execution-Id` and
`Bitrouter-Output-Sha256` (lowercase hexadecimal). Verify both headers and the
digest against the bytes before interpreting any event. `HEAD` returns the
same commitment without fetching the body. Both require the original
installation, tenant and principal with current execution read and submit
authority. Delegated audit-only credentials cannot read these results.
The caller must also check the original execution receipt and deployment.
An absent commitment returns 404. A missing or expired body with a commitment
returns 410 on GET and remains queryable by HEAD. A failed integrity check
does not return the body.

The read window is 15 minutes from the terminal write. Later retained writes
clear up to four expired bodies at a time. Idle stores and backups may still
contain expired data. The digest stays in the execution output table.
Protect these stores like response data. Operators must upgrade the SQLite
or PostgreSQL store before use and keep older writers offline.
The [HTTP fixture](../../../apps/bitrouter/src/tenancy/tests/execution/receipts/named.rs)
and [storage tests](../../../apps/bitrouter/src/tenancy/executions/retained.rs)
cover opt-in, identity, byte preservation, bounds and upgrade.

### Output and inline receipts

A complete submission stream has this sequence of application events:

```text
output (zero or more intermediate) → terminal output or execution_error → receipt → EOF
```

An opted-in, authorized consumer can also receive attempt-scoped private source
chunks before the receipt. Core MUST flush the terminal output as soon as it is available, independently
of receipt persistence. It then waits for a committed receipt, emits it once
and closes the response. Each outer SSE `data` is JSON. Comments can keep the
connection alive, including while waiting for the receipt.

**Successful non-streaming model request.** Emit exactly one `output` with the complete
caller-protocol JSON response in `data` and `terminal: true` (schema
`CompleteOutputEvent`), then one `receipt`. For example:

```text
event: output
data: {"data":{"id":"chatcmpl-1","object":"chat.completion","created":1796083200,"model":"example/text","choices":[{"index":0,"message":{"role":"assistant","content":"Hello"},"finish_reason":"stop"}]},"terminal":true}

event: receipt
data: {"spec_version":"executions/1.0.0-beta.5","execution_id":"ex_781","revision":1,"input_protocol":"chat_completions","presentation":{"protocol":"chat_completions","state":"completed","error":null},"state":"succeeded","attempts":[{"attempt_id":"a1","deployment":"dep_B@7","target_protocol":"chat_completions","upstream_error":null,"source_evidence":null,"finish_reason":"stop","outcome":"succeeded","usage":{"source":"provider","input_tokens":16,"uncached_input_tokens":12,"cached_input_tokens":4,"cache_write_tokens":2,"output_tokens":7,"reasoning_tokens":null,"web_search_requests":null,"media_input_tokens":null,"media_output_tokens":null}}],"owner":{"installation_id":"installation","tenant_id":"tenant","principal_id":"principal"},"accepted_at":"2026-01-01T00:00:00Z","first_output_at":"2026-01-01T00:00:00Z","ended_at":"2026-01-01T00:00:00Z"}

```

**Streaming model request.** Emit caller-format `output` events in order. Mark
only the final successful output with `terminal: true`. This example shows the end
of a Chat stream:

```text
event: output
data: {"data":{"id":"chatcmpl-1","object":"chat.completion.chunk","created":1796083200,"model":"example/text","choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}}

event: output
data: {"data":"[DONE]","terminal":true}

event: receipt
data: {"spec_version":"executions/1.0.0-beta.5","execution_id":"ex_781","revision":1,"input_protocol":"chat_completions","presentation":{"protocol":"chat_completions","state":"completed","error":null},"state":"succeeded","attempts":[{"attempt_id":"a1","deployment":"dep_B@7","target_protocol":"chat_completions","upstream_error":null,"source_evidence":null,"finish_reason":"stop","outcome":"succeeded","usage":{"source":"provider","input_tokens":16,"uncached_input_tokens":12,"cached_input_tokens":4,"cache_write_tokens":2,"output_tokens":7,"reasoning_tokens":null,"web_search_requests":null,"media_input_tokens":null,"media_output_tokens":null}}],"owner":{"installation_id":"installation","tenant_id":"tenant","principal_id":"principal"},"accepted_at":"2026-01-01T00:00:00Z","first_output_at":"2026-01-01T00:00:00Z","ended_at":"2026-01-01T00:00:00Z"}

```

- `output` carries an `OutputEvent`. Its `data` is the native JSON payload
  with all public fields preserved, or the literal string `"[DONE]"` for
  Chat's sentinel. Optional `event` and `id` carry native SSE field values
  when present. A relay emits `data: [DONE]` for the sentinel and JSON for an
  object. Event order, names, IDs and payload semantics survive relaying. If a
  deployment requires byte-exact upstream evidence, it must capture it at the
  observation boundary. SSE comments may be used as transport heartbeats.
- `terminal` is omitted on intermediate events and set to `true` on the
  actual final caller-format event. Core MUST deliver all preceding output events,
  including any requested usage chunk, before it. Examples include Chat's
  `[DONE]`, Messages' `message_stop`, and Responses' `response.completed`,
  or a valid `response.incomplete`. A provider error, including
  `response.failed` in HTTP 200, produces one outer `execution_error`.
  Neither Chat's `finish_reason` alone nor an unexpected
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
delivered. Recover the receipt by the original execution ID or feed. The [Core gateway](../../behavior/gateway/README.md#executions-upstream) exposes the original ID in its response headers. Neither
disconnect cancels durable receipt finalization. A null receipt, an early EOF
or a duplicate submission is never a substitute for the required receipt event.

## Identity, races and retention

Authenticate the caller and validate the envelope. Reject duplicate JSON keys,
including in the native input, before a parser discards them. Compare submissions
by the admitted semantic contract, input, explicit routing and limits. Equivalent
version-only changes described below preserve identity. JSON member order, whitespace
and equivalent string escaping are insignificant. Array order is significant.
Compare JSON numbers by exact decimal value (e.g. `1` equals `1.0`); validation
must reject unrepresentable values rather than rounding distinct inputs into
the same submission. Optional fields may be omitted; explicit null is accepted
only where the schema allows it. Compare `accept_before` by its submitted
string. Raw credentials, trace IDs and server-selected defaults do not enter the
comparison. Beta.3 admits `anthropic-version` and ordered `anthropic-beta`
values for Messages as semantic headers. Compare their values after trimming
HTTP outer whitespace, preserving value order and absence. Other headers
cannot add upstream execution semantics in beta.3.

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

### Caller cancel

A cancel uses a JSON body containing only `spec_version` and the owner's
credential with current submit authority. An audit reader cannot cancel.
Core cancels when all of these hold: the execution runs on this instance, its
receipt is still open, and no attempt has observed a validated provider
terminal. Core then makes no further send, stops reading the upstream
response and settles the execution `cancelled` with
`failure: {"class": "caller_cancelled", "attempt_id": null}`. The live attempt
has outcome `cancelled` and `finish_reason: null`. Its `usage` holds what the
provider reported before Core stopped reading, for example the input counts
of a Messages `message_start`. It is `null` when the provider reported
nothing yet, such as a Chat stream before its final usage chunk. Core does not
estimate. Earlier settled attempts keep their facts. The provider may have
generated, and may bill, more than it reported. The submission stream ends
without a native terminal or an inline receipt.

If the provider's terminal is validated after Core accepted the cancel but
before it stopped reading, the terminal wins. The receipt commits that
attempt's own outcome, finish reason and usage, with no `caller_cancelled`
failure, because the caller may already hold the complete output.

Otherwise cancel changes nothing and returns the current `View`. That covers
a settled or fenced execution, an execution whose native terminal was already
observed (its receipt commits its own outcome), and work this instance does
not run. Cancel is best effort per instance: a cancel that reaches an instance
other than the one running the execution changes nothing and returns the
state that instance can see, such as `accepted` or `unknown` after a restart.
When Core does cancel, it waits a bounded time for the committed receipt. If
the view is still `accepted`, the caller recovers the receipt by GET. Repeating a cancel is idempotent. A missing ID
returns `404`, a retired ID `410`.

`caller_cancelled` appears only after this operation. A cancellation that
Core starts itself, such as an execution deadline, a shutdown or a lost
admission response, is `platform_fault`. This is a beta.3 change: released
beta.2 recorded those Core-side cancels as `caller_cancelled`. Receipts
committed before this operation existed are reprojected, so every read of
them reports `platform_fault`. A reader can therefore treat
`state: "cancelled"` with `class: "caller_cancelled"` as a cancel the caller
requested.

## Execution facts and receipt feed

The authenticated owner contains `installation_id`, `tenant_id` and stable
`principal_id`. Both the view and each independently storable receipt carry
this identity and UTC RFC 3339 milestones. `accepted_at` records admission
before any send. `first_output_at` is null without a recorded native output.
`ended_at` is present only for settled work. A fenced view has only
`fenced_at` set. The first 201 response also exposes the original admission
time in `BitRouter-Execution-Accepted-At`.

For a given owner, ID and receipt revision, the inline receipt, nested GET
receipt and enabled feed expose identical evidence. A new representation alone
never advances the revision. Optional `output` records observed native data
event and byte counts and last output time. Optional `failure` records class,
observation time and the associated attempt ID for upstream causes.
An optional `upstream_status` records the observed HTTP status for that
attempt, including HTTP 200 with a native error. A positive
`progress_floor_secs` may accompany an observed `upstream_stall`. Omit
uncollected evidence, including on historical rows. An explicit zero requires
observation. Core observation does not prove delivery to the caller.

### Output and failure evidence

Core counts `output` as it reads valid native events from the upstream,
including after the caller stops reading or disconnects. It records `output` on
each settled receipt of an execution admitted with collection enabled, and
omits it for `unknown` outcomes. `events` is zero exactly when
`first_output_at` and `last_output_at` are null.

`failure` appears only on `failed` and `cancelled` receipts. `observed_at` is
when Core observed the cause, at or before `ended_at`.

| `class` | Cause | `attempt_id` |
| --- | --- | --- |
| `upstream_error` | Non-success status other than 400, 413 or 422; a native terminal error of another category in a JSON response or stream; or invalid native output | The attempt |
| `request_rejected` | Upstream 400, 413 or 422 status, a native failure of that category in a JSON response or stream, or a content-policy refusal | The attempt |
| `request_rejected` | Core rejected the request | null |
| `upstream_disconnect` | Core observed the upstream connection break, or an accepted response end without a native terminal | The attempt |
| `upstream_timeout` | The upstream transport read timed out | The attempt |
| `upstream_stall` | The configured progress floor expired | The attempt |
| `caller_cancelled` | The caller cancelled the work with the cancel operation | null |
| `platform_fault` | Core refused or could not finish admitted work, including a cancellation Core started itself, or has no qualifying evidence | null |

Attribution prefers the attempt's observed HTTP status over the gateway error,
which can merge route failures. A failed attempt without qualifying evidence
is not attributed to the upstream. Attribution never adds an attempt: a
singleton `routing.targets` execution makes exactly one upstream attempt, and a
caller that wants a replacement submits a new execution ID.

The optional operator setting `tenancy.progress_floor_secs` is the progress
floor of a streaming execution. It is off unless configured; omission keeps
only the transport idle timeout. When configured, Core fails the execution as
`upstream_stall` when no valid native output arrives within the floor of the
upstream send or the previous output. The floor covers the wait for response
headers. Local admission before the send, time blocked on a caller that does
not read, and SSE keepalive comments do not count as upstream progress. Timing
ends at the native terminal; trailing data and EOF remain bounded by the
transport idle timeout. A non-streaming execution is bounded by
`tenancy.stream_idle_timeout_secs`, and its timeout is `upstream_timeout`.
A per-execution floor needs a new submission version.

Recover a pre-upgrade admission by the original ID under the original fingerprint
rules. An equivalent request returns 303, changed semantics conflict, and neither
dispatches. A retired beta version in a new request returns 400. Keep original
evidence bytes and project unavailable historical presentation facts as null.

A `View` has `accepted` or `running` while work is pending, `fenced` when first
admission was prevented, and `succeeded`, `failed`, `cancelled` or `unknown`
when reporting an observed outcome or uncertainty. Pending and fenced views
carry `receipt: null`. Other views carry a receipt matching their ID and state.
An absent receipt or unavailable count MUST NOT be interpreted as zero.

```json
{
  "spec_version": "executions/1.0.0-beta.5",
  "execution_id": "ex_781",
  "owner": {"installation_id": "installation", "tenant_id": "tenant", "principal_id": "principal"}, "accepted_at": "2026-01-01T00:00:00Z", "first_output_at": "2026-01-01T00:00:00Z", "ended_at": "2026-01-01T00:00:00Z", "fenced_at": null,
  "state": "succeeded",
  "receipt": {
    "spec_version": "executions/1.0.0-beta.5",
    "execution_id": "ex_781",
    "owner": {"installation_id": "installation", "tenant_id": "tenant", "principal_id": "principal"}, "accepted_at": "2026-01-01T00:00:00Z", "first_output_at": "2026-01-01T00:00:00Z", "ended_at": "2026-01-01T00:00:00Z",
    "revision": 1,
    "input_protocol": "chat_completions",
    "presentation": {"protocol":"chat_completions","state":"completed","error":null},
    "state": "succeeded",
    "attempts": [{
      "attempt_id": "a1",
      "deployment": "dep_B@7",
      "target_protocol": "chat_completions",
      "upstream_error": null,
      "source_evidence": null,
      "outcome": "succeeded",
      "usage": {
        "source": "provider",
        "input_tokens": 16,
        "uncached_input_tokens": 12,
        "cached_input_tokens": 4,
        "cache_write_tokens": 2,
        "output_tokens": 7,
        "reasoning_tokens": 3,
        "web_search_requests": null,
        "media_input_tokens": null,
        "media_output_tokens": null
      },
      "finish_reason": "stop"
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
are null and `input_tokens` still carries the aggregate. A usage object
identifies provider-reported or independently measured quantities; `usage:
null` denotes absent qualified metering. Every member of `Usage` is always
present. Receipts contain execution facts. Public client delivery, prices, billing decisions, prompts,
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

### Usage counts

All counts in a `Usage` object come from the same attempt's provider usage
reports. Each is null when that provider did not report it or reported it
inconsistently, and null never means zero.

| Member | Meaning | Relationship |
| --- | --- | --- |
| `input_tokens` | All input tokens of the attempt | `uncached_input_tokens + cached_input_tokens` when both are present. **Reported when the split is null** |
| `uncached_input_tokens` | Input tokens not read from the prompt cache | Disjoint from `cached_input_tokens`. **Includes cache writes** |
| `cached_input_tokens` | Input tokens read from the prompt cache | Disjoint from `uncached_input_tokens` |
| `cache_write_tokens` | Input tokens written to the prompt cache | A part of `uncached_input_tokens`, never of `cached_input_tokens` |
| `output_tokens` | Output tokens | Includes reasoning |
| `reasoning_tokens` | Output tokens spent on reasoning | A part of `output_tokens` |
| `web_search_requests` | Web search requests the provider executed | Add-on quantity, not tokens |
| `media_input_tokens` | Audio plus image input tokens | Part of the attempt's input |
| `media_output_tokens` | Audio plus image output tokens | A part of `output_tokens` |

A reader validates that the two buckets are both present or both null, that
`input_tokens` is present and equals `uncached_input_tokens +
cached_input_tokens` when they are present, and that neither
`cache_write_tokens` nor `media_input_tokens` exceeds `input_tokens`. A
mismatched receipt is invalid. Core never guesses a split it was not given.

So the input billed at the plain input rate is `uncached_input_tokens -
cache_write_tokens` when both are present. A reader validates that
`cache_write_tokens <= uncached_input_tokens`, `reasoning_tokens <=
output_tokens` and `media_output_tokens <= output_tokens` whenever both sides
are present. Core never emits a part above its whole: it reports
both as null instead of clamping either. `cache_write_tokens` can be
reported while the input split is null.

Core reads these original provider fields:

| Member | Chat Completions | Responses | Messages |
| --- | --- | --- | --- |
| `input_tokens` | `prompt_tokens`, or a validated DeepSeek hit/miss sum | `input_tokens` | `input_tokens` + `cache_read_input_tokens` + `cache_creation_input_tokens`, or `input_tokens` alone when neither cache field is reported |
| `cached_input_tokens` | `prompt_tokens_details.cached_tokens` or DeepSeek `prompt_cache_hit_tokens`; a validated total-minus-miss complement is also supported | `input_tokens_details.cached_tokens` | `cache_read_input_tokens`, with both cache fields required for the input split |
| `cache_write_tokens` | `prompt_tokens_details.cache_write_tokens` | `input_tokens_details.cache_write_tokens` | `cache_creation_input_tokens` |
| `reasoning_tokens` | `completion_tokens_details.reasoning_tokens` | `output_tokens_details.reasoning_tokens` | None, so null |
| `web_search_requests` | None, so null | None, so null | `server_tool_use.web_search_requests` |
| `media_input_tokens` | `prompt_tokens_details.audio_tokens` + `image_tokens` | `input_tokens_details.audio_tokens` + `image_tokens` | None, so null |
| `media_output_tokens` | `completion_tokens_details.audio_tokens` + `image_tokens` | `output_tokens_details.audio_tokens` + `image_tokens` | None, so null |

Inconsistent reports give nulls, never a repaired value. When a Chat
Completions or Responses report has `total_tokens` that differs from its input
plus output, `input_tokens`, both input buckets and `output_tokens` are null. A
Messages report with only one of the two cache fields has no input total. When
it has neither, `input_tokens` is its `input_tokens` and the split is null.

DeepSeek `prompt_cache_miss_tokens` counts uncached input, not cache writes.
Its hit/miss aliases must agree with any standard total/cache fields in the
same observation. A derived sum or complement is normalized receipt evidence,
not an invented original provider field; the original dimensions remain in
the [technical usage evidence](../service-api/README.md#execution-usage-evidence).

A media count sums the members the provider reported and is null when it
reported neither. These counts follow the same rules as the other counts. Each
report replaces the quantities it names. For media and web-search counts,
repeated Chat Completions and Responses reports must agree, and Messages
reports may only grow. Such a count is null when a report naming it is malformed,
contradicts those cumulative rules, or the sum overflows. In a Messages report, an explicit `null`
counter or `server_tool_use` means that report does not carry it. If Core's bounded capture of an attempt's usage reports was
truncated, its web search and media counts are null. Hosted tools that the
provider bills outside its usage object, such as a Responses `web_search_call`
output item, are not counted. A count is presence evidence for the provider's
own report, not proof that no such work happened when it is null.

Primary Chat streaming token counters may grow monotonically, independently of
the media-count agreement rule above. Cumulative reports on every chunk have no
count limit, so a long stream keeps its latest totals. Final normalized usage requires qualified
terminal evidence: an incomplete or invalid final usage report cannot reuse
earlier successful totals. Original observations remain in bounded technical
evidence.

### Attempt finish reason

Every attempt carries `finish_reason`: the provider's finish reason committed
with that attempt's validated terminal, normalized to `stop`, `length`,
`tool_calls`, `content_filter`, `error` or `other`. It is `null` when no
validated provider terminal was observed, including an HTTP rejection, a
transport loss or an end of response before any provider terminal (even after
partial output), a cancelled or unknown attempt, and receipts committed before
finish capture. Every validated failed terminal is `error`: a provider error
event, a Responses `failed` status, a Chat error chunk, or a Chat
`finish_reason: "error"` in an HTTP 200 response, even after partial output or
alongside a refusal. An `error` finish has a `failed` outcome. Each attempt
keeps its own finish; a later fallback never lends one to an earlier attempt.
Provider strings, error text and billing decisions are not carried.

| Native protocol | Source | Mapping |
| --- | --- | --- |
| Chat Completions | `choices[0].finish_reason` | `stop`; `length`; `tool_calls`/`function_call` → `tool_calls`; `content_filter`; `error`; any other value → `other`. In a complete response, a nonempty `message.refusal` maps any value but `error` to `content_filter` |
| Messages | `stop_reason` (JSON or `message_delta.delta`) | `end_turn`/`stop_sequence` → `stop`; `max_tokens` → `length`; `tool_use` → `tool_calls`; `refusal` → `content_filter`; `pause_turn` or any other value → `other` |
| Responses | terminal `status` and `incomplete_details.reason` | `completed` → `stop`, or `tool_calls` when output has a call the client runs: a `function_call`/`custom_tool_call` item, a client video call, a `computer_call` or `apply_patch_call`, or a `shell_call` whose `environment` is null, or absent with no `shell_call_output` for it in the same output; `incomplete` with `max_output_tokens` → `length`, with `content_filter` → `content_filter`, otherwise `other`; `failed` → `error` |

The value is read from the original provider payload, using the same
normalization that decides the attempt outcome, so it does not depend on the
native protocol delivered to the client. The inline receipt, a later GET and
the feed expose the same finish for the same revision.

## Failure and compatibility cases

Before SSE response headers are sent, an Executions error uses JSON with `spec_version`
and a classified `error` containing `stage`, `code`, `message`, `attempt_id` and
`upstream_status`. After acceptance a known failure uses the outer
`execution_error` terminal. If transport ends before either terminal, recover
the original ID by GET or feed. Neither an error nor a missing terminal
grants permission to submit a second ID.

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
| Successful buffered request | One terminal `output` carrying the entire caller-protocol object, followed by one committed `receipt` |
| Native terminal forwarded while the receipt is pending | Downstream HTTP response finishes; the same Core stream remains open for the receipt |
| Core connection breaks after terminal output but before the receipt | Preserve the downstream delivery outcome; reconcile the original execution by ID or feed |
| Core stream truncated before native terminal | Report incomplete output; never synthesize success from EOF or an execution receipt |
| Upstream stream broken, or abandoned at the progress floor, after the send | `failed` attempt and execution with incomplete usage and a classified `failure`; a crash with an unresolved send stays `unknown` |
| Restart, downgrade or a later beta reading persisted facts | Read the exact supported revision or fail visibly; never reinterpret or reroute old work |
| Earlier service or client with only native/ordered APIs | Its existing endpoints retain their original contracts; encountering an unsupported beta route/version is an explicit capability failure |

Client video verification: [JSON/SSE client handoffs, receipts and proven replay](../../../apps/bitrouter/src/tenancy/tests/execution/receipts/named/client_video.rs)
and [public stored continuation](../../../apps/bitrouter/src/tenancy/tests/execution/http_continuation/client_video.rs)
exercise explicit three-generation workflows, pending completed responses,
unknown/foreign reasoning and refused hosted/provider objects.

Stored continuation verification: [JSON/SSE origin binding through caller-addressed executions](../../../apps/bitrouter/src/tenancy/tests/execution/receipts/named/continuation.rs)
and the [existing owner, delivery and recovery suites](../../../apps/bitrouter/src/tenancy/tests/execution/http_continuation.rs).

Project ID: `executions`

Coverage: [nine protocol pairs across buffered and streaming requests](../../../apps/bitrouter/src/tenancy/tests/execution/receipts/named/conversion.rs), [native transport extraction and recovery](../../../apps/bitrouter/src/gateway/pipeline/executor/executions/tests.rs), [HTTP SDK contract](../../../crates/bitrouter-sdk/tests/executions_http.rs), [admission fingerprint compatibility](../../../apps/bitrouter/src/tenancy/executions/wire.rs), [gateway delivery and restart recovery](../../../apps/bitrouter/src/tenancy/tests/execution/receipts/named.rs), [output and failure evidence with pre-upgrade recovery](../../../apps/bitrouter/src/tenancy/tests/execution/receipts/named/attribution.rs), [forwarded client tools](../../../apps/bitrouter/src/tenancy/tests/execution/receipts/named/tools.rs), [reasoning replay to its producing credential](../../../apps/bitrouter/src/tenancy/tests/execution/receipts/named/reasoning.rs), [reasoning provenance storage and per-target projection](../../../apps/bitrouter/src/tenancy/executions/provenance/tests.rs), [beta.3 usage counts](../../../apps/bitrouter/src/tenancy/tests/execution/receipts/named/usage.rs), [usage count consistency](../../../apps/bitrouter/src/tenancy/executions/projection.rs), [caller cancel](../../../apps/bitrouter/src/tenancy/tests/execution/receipts/named/cancel.rs), [delegated recovery by an audit reader](../../../apps/bitrouter/src/tenancy/tests/execution/receipts/named/delegated.rs), [direct PUT admission and Messages versions](../../../apps/bitrouter/src/tenancy/tests/execution/receipts/named/admission.rs), and [a Control-published singleton target](../../../apps/bitrouter/src/tenancy/tests/resources/pinned_attribution.rs).

### Retained caller-format output

`bitrouter-retain-output: execution-output-ndjson-v1` on the first PUT opts in
for all three input protocols, in buffered or streaming mode and across compatible
protocol conversions. `GET /v1beta/executions/{id}/output` returns one serialized
`Output` object per NDJSON line, in original presentation order. Event names,
IDs, sentinels and the terminal marker are retained. The output is captured
independently of HTTP subscribers and committed with the successful receipt.
A failed, cancelled, incomplete, or oversized presentation has no recoverable
complete log. This opt-in is part of the execution identity.

For converted JSON and streaming output, `model` names the submitted
`input.body.model`, frozen before internal router selection. It does not expose
an internal selector or seller service ID. Same-protocol native output remains
unchanged. Retained output preserves the model originally emitted; existing
logs are never rewritten when upgrading Core.
Converted buffered Responses receive missing output item IDs, message status and
text annotations before publication and retention; existing native fields stay intact.

The original `responses-ndjson-v1` opt-in and its identity remain unchanged.
Its lines are raw native Responses data, not `Output` objects. The two formats
are not interchangeable. Both have the existing bounded 15-minute body lifetime;
expiry returns 410 while HEAD can still read the committed checksum. Reading
output requires current submit authority, rather than a receipt-only audit reader.
The SDK exposes `put_execution_retained` and `execution_output`; neither retries.

For reservation correlation across protocol conversion, Executions recognizes
native `metadata` containing exactly `bitrouter_reservation_id` and
`bitrouter_execution_id`. The reservation is a nonempty string of at most 128
bytes and the execution ID must match the PUT path; a malformed closed pair
is rejected before admission. Core preserves this pair on the target wire.
These values grant no authority. Other metadata retains the normal protocol
conversion admission rules, and all metadata remains part of submission identity.
