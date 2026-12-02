# BitRouter service API

Status: **accepted, `service-api/1.0.0-beta.6`**. The [code constant](../../../crates/bitrouter-ai/src/control/mod.rs)
identifies this contract independently of transport versions. This is the single
compatibility contract for BitRouter-owned service messages and API formats.
The revision is distinct from each existing URL namespace, ACP version, schema
version and beta-negotiation value. Beta changes can be incompatible, but must
be identified and reviewed explicitly. MUST, MUST NOT, SHOULD and MAY express
requirements on conforming peers.

Current installations use the [Control HTTP API](../control/README.md).
This document specifies retained service data and the Eval exchange.
Caller-addressed inference uses the [Executions API](../executions/README.md).

## Scope and compatibility review

This specification covers request/response shapes, identity, authentication
selection, negotiation, errors, pagination and safe replay. Third-party inference
and MCP formats retain their upstream specifications; implementation, routing,
module ownership and deployment procedures live in the development and operator
guides. The sections below are parts of this one API contract, not independently
versioned feature specifications.

Changes require review of compatibility in both client/server directions.
Do not silently change a field's type, units, default, nullability, enum meaning,
identifier scope, error semantics, terminal event or fingerprint encoding.
Capability discovery is required where offered; an unknown optional response
field can be ignored only where that message's schema permits extensions.
Unsupported required behavior must fail visibly.
Request strictness varies by schema; adding a request field is not automatically
compatible with a reader that rejects unknown fields. Schema/DTO changes,
examples and compatibility cases must be reviewed together. Feature availability
and authorization remain distinct from format compatibility.

## Control API

Host management is defined in the [Control HTTP API](../control/README.md).

## Tenancy API

Use [Control](../control/README.md#tenant-administration) for installation and
tenant administration. Use [Executions](../executions/README.md) for
caller-addressed inference, explicit deployment selection and committed
receipts. Ordinary inference uses its native API and the active configuration.

### Resource provisioning

Retained route and policy revisions bind exact dependency revisions. Profiles
can share a health group only when their health rules match. Revoking a route
or credential revision fences future use of that exact dependency.

### Execution usage evidence

Usage evidence preserves bounded technical observations from an exact
execution, independently of prices, charges or payable quantities.

The [evidence DTOs and validators](../../../crates/bitrouter-ai/src/tenancy/usage_evidence.rs)
describe the field catalog and cross-field constraints. `ExecutionReceipt` and
`ExecutionUsageEvidence` each have one wire shape with a required `dispatch`:
`{"mode":"strict"}` or `{"mode":"ordered","accepted_selection":{...},"attempt_limit":N}`.
Strict attempts require `candidate_index: null`; ordered attempts carry an exact
ordinal and form a unique subsequence of the original accepted selection.
Both retain actual attempt order and observed HTTP status. The evidence dispatch
must equal the receipt dispatch. `validate_against(&ExecutionReceipt)` binds
identities, dispatch and every captured attempt's target and outcome.

Retained evidence is limited to 256 KiB and 512 frames for ordinary dispatch.
Explicit deployment selection reserves one such block per eight candidates,
up to 2 MiB and 4096 frames. Original response bytes count toward these limits.
Each attempt retains at most 128 frames. Ordered evidence uses a null parent
and empty child linkage.

#### Capture and recovery

Evidence MUST be bound to its immutable terminal receipt and committed under
the same durable publication gate. A required document that is missing, corrupt
or bound to another receipt MUST fail closed.

| Capture state | Required interpretation |
| --- | --- |
| `captured` | Capture was installed. Observations may be empty, incomplete or truncated regardless of execution outcome. |
| `unavailable` | A version-1 admission seed proves capture was installed. If recovery loses the observations, retain an unknown outcome and durable unavailable evidence. |

`unavailable` requires empty attempts, frames and child IDs, null parent and
estimate, `estimation: not_captured`, `truncated: false` and `dropped_frames: 0`.
Admission seeds retain their declared serialization. Unsupported capture
versions and missing required seeds fail validation. A failed or unsupported
evidence endpoint provides no capture state for an execution.

#### Native observations and ordering

Evidence attempts MUST preserve receipt dispatch order, exact attempt IDs,
targets and outcomes, together with whether a terminal was observed. Targets
may be null as allowed by the schema; populated targets identify provider,
model, account and credential revisions without exposing credentials. Some
observed usage MUST NOT turn an unknown execution outcome into a completed one.
Frames preserve repeated observations in arrival order with zero-based
contiguous sequence numbers and references to actual attempts.

#### Attempt finish

Every captured attempt carries `finish`, the provider's finish reason as one
closed value: `stop`, `length`, `tool_calls`, `content_filter`, `error`,
`other` or `absent`. Provider strings are never retained. Documents captured
before this field omit it on every attempt and keep their exact bytes and
digests; a present `finish` is never null. A document never mixes attempts with
and without `finish`, and current producers always write it, so its presence
identifies finish capture without a separate version.

| Original protocol | Source | Mapping |
| --- | --- | --- |
| Chat Completions | `choices[].finish_reason` (first non-null) | `stop`; `length`; `tool_calls`/`function_call` → `tool_calls`; `content_filter`; `error`; any other value → `other`; null or missing → `absent` |
| Messages | `stop_reason` (JSON or `message_delta.delta`) | `end_turn`/`stop_sequence` → `stop`; `max_tokens` → `length`; `tool_use` → `tool_calls`; `refusal` → `content_filter`; `pause_turn` or any other value → `other` |
| Responses | terminal `status` and `incomplete_details.reason` | `completed` → `stop`, or `tool_calls` when output has a `function_call`/`custom_tool_call` item; `incomplete` with `max_output_tokens` → `length`, with `content_filter` → `content_filter`, otherwise `other`; `failed` → `error` |
| Decisions | none | `absent` |

A finish is committed only with a validated terminal. Without
`terminal_observed`, `finish` MUST be `absent`, including transport loss after
partial output. A validated failed terminal — a provider error event, a failed
Responses status, a Chat error chunk or a Chat `finish_reason: "error"` in an
HTTP 200 response, even after partial output — has a failed outcome and MUST be
`error`. HTTP rejections record no finish.

Values MUST come from original upstream payloads before protocol conversion or
zero-filled canonical projections. Arbitrary upstream keys, strings, response
IDs, prompts, generated content and tool arguments/results MUST NOT be copied.
Only the closed quantity dimensions are retained, in their native token,
cache, reasoning, reported search or media units. A missing source quantity has
no entry; explicit zero remains zero; an invalid known value is null and sets
`invalid`. Unknown source fields set `unsupported` without retaining names or
values. Exact nonnegative integers are bounded by 9,007,199,254,740,991; consumers
MUST NOT round or synthesize quantities from content or default zeroes.

| Original protocol | Eligible source | Extractor version 1 semantics |
| --- | --- | --- |
| Chat Completions | JSON, HTTP error usage, accepted usage chunk | Snapshot |
| Responses | JSON, HTTP error usage, accepted terminal usage | Snapshot |
| Messages | JSON, HTTP error usage, message start, message delta | Snapshot |
| Decisions | JSON, HTTP error usage | Unknown |

Snapshots replace the observed dimensions; repeated frames MUST NOT be summed.
A Messages `message_delta` is cumulative despite its event name. Version 1
qualifies no additive delta source, even though the semantics enum names delta.
Unknown semantics MUST NOT be assigned an arithmetic interpretation. Malformed
or mislabeled streams cannot qualify a source merely by containing usage-like
fields.

Chat Completions may include `text_tokens` inside `prompt_tokens_details` or
`completion_tokens_details`. This capture compatibility case qualifies only a
redundant text-only breakdown: each present text counter MUST be an exact
nonnegative integer within the existing safe range and equal its corresponding
`prompt_tokens` or `completion_tokens` in the same observation. A present cache
read or reasoning counter respectively MUST be an exact in-range integer no
larger than that total. Present audio or image counters in the same detail object
MUST be exact zero; other modality or extension fields remain unsupported.
Missing text counters do not change existing capture behavior. Invalid or
contradictory redundant counters set `invalid` and make normalized projection
incomplete, while preserving independently observed quantities. In particular,
output text already includes reasoning; the two MUST NOT be added together.

Chat capture also recognizes these exact metadata paths, for JSON and qualified
usage chunks alike:

- Root `cost` is advisory provider metadata. If present, it MUST be a finite,
  nonnegative JSON number; malformed values set `invalid` and make normalized
  projection incomplete. Its units are not inferred. Its value MUST NOT enter
  quantities, tariff selection or charge calculation.
- `prompt_tokens_details.created_cache_tokens` is qualified only when it is the
  exact integer zero. This is a zero-only constraint, not a new cache-write
  quantity. Cache-write observations therefore remain absent. Positive, null and malformed values remain
  `unsupported`; this compatibility case assigns no positive cache pricing.
- `prompt_tokens_details.multimodal_tokens` is qualified only when null, meaning
  no multimodal input breakdown. Every non-null value, including an empty object
  or a populated zero-valued modality, remains `unsupported`.

The prompt-detail shapes are documented by
[vLLM's PromptTokenUsageInfo](https://docs.vllm.ai/en/stable/api/vllm/entrypoints/serve/engine/protocol/).
The advisory-cost acceptance rule is this extractor's explicit metadata policy,
not a provider currency or billing contract. These exceptions apply only to
Chat Completions at the stated paths; other protocols, paths and unknown fields
retain their existing refusal behavior. No metadata names or values are retained.

These validated redundant counters and metadata add no quantity, default
zero or retained field. Preserve retained evidence, flags and digests exactly.
An extractor revision does not qualify commercial usage.

Upstream usage field meanings remain defined by the
[Chat API reference](https://developers.openai.com/api/reference/resources/chat),
[Qwen Chat usage reference](https://help.aliyun.com/en/model-studio/qwen-api-via-openai-chat-completions)
(including the overlapping text/reasoning counters), and
[Messages streaming specification](https://platform.claude.com/docs/en/build-with-claude/streaming).
The extractor's qualified sources and bounded projection above do not extend
those upstream contracts.

#### Bounds, estimates and children

Ordinary dispatch allows 256 KiB of encoded evidence, eight attempts, 512
frames per execution, 128 per attempt, 32 quantities per frame and 64 child
IDs. Ordered bounds depend on selection size. Both count encoded whitespace. Capture retains an ordered
prefix. Once a frame cannot fit, truncation is sticky; `dropped_frames` counts
discarded observations with saturation at the exact integer maximum, and
`truncated` MUST equal `dropped_frames > 0`. Neither truncation, unsupported or
invalid data nor missing completion evidence establishes complete provider
totals or zero cost for unseen work.

`estimation` distinguishes unrecorded estimator provenance (`not_captured`),
affirmatively observed non-use of an estimator (`not_used`), and an estimate
actually used (`captured`). Non-use is recorded by the installed stream
finalizer or the successful non-streaming native generate-content executor,
which does not install that estimator. Absence of an observation MUST remain
`not_captured`; it MUST NOT be inferred to mean `not_used`. Only `captured`
permits a nonnull `estimate`.

Algorithm `stream_character_ceiling`, version 1, rounds each prompt/output
Unicode scalar count divided by four upward. It retains the numerical inputs,
text/reasoning coverage and completed/disconnected trigger defined in the
schema. It excludes media, unseen output and tool execution. An estimate MUST
NOT replace native observations or be treated as a per-attempt provider amount
or a total over fallback and children.

Parent/child IDs MUST come from independently owned execution admissions,
never caller correlation or provider IDs. Parent and child retain separate
receipts and evidence; child quantities MUST NOT be folded into parent frames.
The schema rejects self-links, duplicates and a parent also listed as a child.
Consumers requiring linkage MUST check discovery before relying on it.

### Optional provider technical facts

The [provider facts schema](../../../crates/bitrouter-ai/src/tenancy/provider_technical_facts/schema.json)
describes the single flattened response. The document binds to the exact
execution and receipt. `operations`, nullable `pipeline_scope`,
`hop_observations` and `observer_hops` are required fields in the same object.
The observer category records the independent local callback clock when
captured. Empty arrays and a null pipeline scope mean unobserved categories;
at least one category must contain observations. One 64 KiB bound applies to
the entire response.
Operations identify unique ordered subsequences of actual attempts, including
authentication recovery. Cross-check observed groups, ordinals and closing
attempts against the retained receipt. Provider/model labels and correlation
IDs do not establish timing identity.

The document has no `receipt_format` discriminator. Bind it with
`ProviderTechnicalFacts::validate_against(&ExecutionReceipt)`. The receipt's
`dispatch` limits strict executions to eight actual attempts; ordered attempts
must be a subsequence of the accepted selection, whose count cannot exceed
`attempt_limit` (at most 64). The facts' standalone 64-arm transfer bound does
not admit extra attempts: every referenced arm must occur in that validated
receipt. Accepted candidates that were never armed supply no observations.

#### Timing sources

Provider operation time covers the original monotonic operation, including
authentication recovery and response consumption. JSON truncates to whole
milliseconds. Stream times round a positive submillisecond sample to one.
First semantic output means nonempty reasoning, text, a tool name or arguments
before rendering hooks. Usage, metadata, terminal markers and tool IDs alone
do not count. No semantic sample yields null first and generation times. A
single semantic sample yields zero for generation time. Internal stream
collection for a JSON reply follows JSON timing and has no stream TTFT.
Independently rounded TTFT and generation durations need not add up to the
operation duration.

The nullable pipeline scope describes the actual owning pipeline context and
its settlement path. Positive submillisecond pipeline duration rounds up
to one. An observed stream uses the first opened upstream clock
through the owning processor's finalization and its accepted pre-hook deltas.
Across internal turns, the source auth arm and the selected terminal arm may
differ. Both must belong to the original receipt in order. Partial observations
cannot certify termination.

Hop observations describe each armed group and its actual callback boundary.
Failed-open and JSON callback guards, the successful opened-stream notify
scalar and observer-local callback clocks have separate meanings. A completed
wrapper without a successful provider terminal can still be partial. An
unobserved end has null duration and is partial. The
`core_json_hop_observer_floor_v1` and `core_stream_open_hop_observer_floor_v1` samples use the paired observer's
own start and end callbacks and floor the elapsed duration to milliseconds.
The observer runs first, so its sample includes subsequent start callbacks
and excludes subsequent end callbacks. Pairing is specific to a context and
fork. The second profile applies only to a failed stream open. Missing
callbacks or uncertain pairing omit the sample. A positive submillisecond sample may be zero.
A successful stream open uses the original `core_stream_hop_notify_v1` scalar
for its opened-stream hop.

A Core-owned clock cannot report upstream work performed in a paired external
bridge or merge observations across independent execution owners. Validate any
parent/child linkage against the actual usage evidence and each receipt. A
measured callback completion establishes neither complete delivery nor cost.

#### Retention

Capture is optional and runs outside required receipt or financial publication.
The original execution and shutdown take priority over the bounded capture
task. Missing measurements require no repair, replay or second write. Where
observer validation or the shared size bound prevents capture, omit that
category only if the remaining operation, pipeline and hop facts validate
within the bound. Corrupt retained facts fail the optional read; reads never
rewrite or repair the stored object. Where
an optional write outcome is uncertain, keep its bounded capacity charge until
it is safe to resolve. Exact-key readback validates immutable bytes and their
original scope. An optional capture failure cannot change receipt authority,
terminal evidence or startup eligibility. Optional objects install atomically
outside required schema initialization. Once written, facts read by their
original key and digest. Parent archival preserves the child bytes and
deleting the original parent cascades to the child.

### Resource and evidence migration and rollback

The service opens supported current runtime and tenant datasets. Each store is selected independently of software release and
Policy source versions. Archive incompatible datasets with their matching
binary and configuration before provisioning a new installation.

Store validation checks the expected runtime schema and its ownership metadata.
The current tenant baseline requires a format-6 authority header, which
binds the installation independently of the schema ledger. Validation also
authenticates retained content.

Initialize current schema/baseline atomically in supported transactional SQLite
and PostgreSQL stores, only in genuinely empty locations. For generic runtime
backends with nontransactional DDL, including MySQL, incomplete initialization
remains nonready; publish the current ledger marker only after complete schema
validation under exclusive initialization custody. Never stamp/adopt a nonempty
old or foreign layout. Tenant service supports file-owned SQLite and, with
`db-postgres`, session-owned PostgreSQL. PostgreSQL uses one physical connection
and a database-scoped session advisory lock; connection loss fences the service
until restart. Shared gateway stores require an explicit migration before startup.

Normal tenant startup verifies the current schema, installation header,
key epoch and durable admission projection. It recovers unfinished dispatch
intents before publishing readiness. Completed execution history, dormant
identities and retained resource versions are authenticated through selected
reads and explicit offline audits. Selected corrupt authority and resource
records fail their operation and invalidate cached authority and retained payload
access. Healthy requests can obtain fresh facts. Read-only Eval content errors
reject the selected read. SQL failures and unconfirmed transaction cleanup retain
the instance fence.

Full offline restore validates the retained affected sources and envelopes,
including inactive, revoked, hidden and terminal history, and compares source
quantities with durable admission accounting. Supported predecessor formats
receive a versioned upgrade and an initial accounting backfill under migration
custody. Source mutations update the projection in their own transactions.
Subsequent opens read that projection. Missing identity on a populated tenant
store, unsupported layouts and incomplete current projections refuse readiness.
A new installation requires empty tenant-owned stores. An interrupted MySQL DDL
stage can resume only after its exact schema and empty unpublished projection
have been verified.

An imported route or configuration must retain its exact current source,
bindings and credentials. Policy-bearing closures retain the model Policy
document and selected name. The selected route's ordinary, profiled or native
dispatch semantics survive publication and reopening.

Stop old ingress and finish resolvable work before a format upgrade. Preserve
the matching binary, consistent database, configuration and key copy for rollback.
Supported upgrades preserve installation identity, execution IDs, receipts and
unresolved obligations. Incompatible datasets require an explicit new location
and installation with current resource provisioning. Provider recovery preserves
uncertain outcomes and dispatches no replacement provider request. A rollback
must account for writes accepted after upgrading.

Current-format recovery is mandatory. Preserve no-send/observed/unknown dispatch
meaning, original receipts/output/usage and immutable bindings. Missing provider
evidence never implies success or zero usage. Missing terminal becomes Unknown
only with required exclusion, cleanup and stop-set proofs; otherwise refuse
ready/dispatch. Missing evidence from an installed capture remains unavailable.
Retain capacity/custody until settlement and cleanup acknowledgement. Begin,
rollback, commit errors, cancellation and lost acknowledgements retain unknown
obligations. The cumulative accepted-job count does not decrease after completion, failure,
cancellation or repeated recovery. Reduced builds refuse ready when they cannot service
current obligations. Recovery never replays providers or silently drops current
writers or obligations.

## Eval exchange API

The [Eval specification](../eval/README.md) defines subjects, results and
snapshots. Gateway Eval uses the configured inference credential boundary,
including explicit development configurations that allow unauthenticated
requests. Tenant Eval uses the protected control listener.

| Method | Path under `/v1/evals` | Request | Response |
| --- | --- | --- | --- |
| POST | `/subjects` | `EvalSubject` | `PutSubjectReport` |
| GET | `/subjects` | — | Subject list |
| GET | `/subjects/{eval_id}` | — | `EvalSubject` |
| POST | `/results` | `EvaluationResult` | `AdmissionOutcome` |
| POST | `/snapshots` | Empty or `FreezeRequest` | `EvalSnapshot` |
| GET | `/snapshots/{evidence_root}` | — | `EvalSnapshot` |
| GET | `/status` | — | Ledger status |

Gateway errors use the Eval `{"error":"message"}` envelope. A result's evaluator
must match the host's configured authority, principal binding, kinds and metric
permissions. For either listener, resolve ambiguous write responses with a
read when possible. A network error cannot establish rollback.

### Tenant Eval profile

Every operation requires a tenant bearer credential and exactly one
`Bitrouter-Installation-Id` header. The specified installation, tenant path
and any submitted subject identity MUST agree. The credential and its current
binding must cover the whole tenant. State, expiry and grants are rechecked
after waits and before commit. A resource-scoped grant or installation-operator
credential cannot authorize this ledger.

| Method | Path under `/control/v1/tenants/{tenant_id}/evals` | Request | HTTP 200 body | Permission |
| --- | --- | --- | --- | --- |
| POST | `/subjects` | `EvalSubject` | `PutSubjectReport` | `evaluation.submit` |
| GET | `/subjects` | — | Subject list | `resource.read` |
| GET | `/subjects/{eval_id}` | — | `EvalSubject` | `resource.read` |
| POST | `/results` | `EvaluationResult` | `AdmissionOutcome` | `evaluation.submit` |
| POST | `/snapshots` | Empty or `FreezeRequest` | `EvalSnapshot` | Both |
| GET | `/snapshots/{evidence_root}` | — | `EvalSnapshot` | `resource.read` |
| GET | `/status` | — | Ledger status | `resource.read` |

These endpoints reject query parameters and duplicate JSON keys at every
nesting level. Subject/result POSTs and nonempty snapshot POSTs require JSON.
An empty snapshot request or omitted or null `frozen_at` selects the service
clock. Status reports the `heldout` count. Every response uses
`Cache-Control: no-store`. HEAD inherits GET authorization.

Manual result submission requires `kind: generic`, the authenticated
principal as `evaluator.authority_id` and no hard violations. Requests that
fail these requirements are rejected. Host evaluator configuration does not
grant trusted authority on the tenant API.

Result admission and any resulting disputes commit together. An exact
authorized result replay returns the existing outcome with `duplicate: true`.
Conflicting immutable content fails. A rotated credential for the same
principal may replay without changing creator provenance. Freeze atomically
selects and stores an immutable snapshot. Its timestamp is a label and
does not act as an as-of query or an idempotency key.

Tenancy errors have null operation and execution IDs and
`dispatch_state: not_started`. This dispatch state describes provider work.
The ledger may already have committed when the response cannot be delivered.
Invalid content is 400, invalid credentials 401, denied grants or inactive
tenancy 403, missing authorized facts 404 and installation mismatch 409.
Limits can return 413 or 429. Storage or integrity failure and uncertain
outcomes return 503. Clients MUST NOT retry an uncertain mutation implicitly.

Header bounds are 128 values and 64 KiB. Subject/result wire and canonical
payloads are bounded to 1 MiB and freeze requests to 4 KiB. Each collection or
conflict set is limited to 1,024 rows. The service bounds serialized work to
32 MiB and an encoded success response to 8 MiB. Overflow fails without
truncating the collection. Eight leases bound concurrent operations, including
body custody. Work has a five-second absolute deadline including queue time.
Precommit cleanup gets one additional second. Uncertain cleanup or commit
fences new authority while the actor owns the transaction.
