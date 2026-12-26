# BitRouter service API

Status: **accepted, `service-api/1.0.0-beta.7`**. This contract covers the shared service records and transport bindings described below.
[Control](../control/README.md) and [Executions](../executions/README.md) own
their respective wire envelopes. Service records retain their existing wire discriminators.
The revision is distinct from each existing URL namespace, ACP version, schema
version and beta-negotiation value. Beta changes can be incompatible, but must
be identified and reviewed explicitly. MUST, MUST NOT, SHOULD and MAY express
requirements on conforming peers.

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

### Managed Files

Beta.7 adds explicit `files.read` and `files.write` credential permissions.
Files lives on the inference listener and uses the existing authority actor.
The owner is the installation, tenant and stable principal, preserved across
credential rotation. Caller-supplied owner hints cannot change it. Reads and
references require read; upload/delete require write. Both require active current
binding and whole-tenant scope. Viewer includes read; Editor and TenantAdmin
include both. TenantOperator and audit-reader delegation imply neither. Existing
credential permission vectors remain unchanged; issue new explicit grants.
Control beta.3 carries these permission values; its older grammar is rejected.
Ordinary execution, resource and receipt permissions retain their own meanings.

File mutation, quotas, cleanup and named execution manifests use the existing
fenced writer and storage budget. Full behavior, persistence and rollback are in
[managed Files](../../behavior/gateway/managed-files.md). Executions beta.5 admits
authorized managed IDs; other provider file IDs remain refused. A two-Core request
carries only native inline content and creates no inner file resource.

### Resource provisioning

The [put](resource-provisioning/put.schema.json), [revoke](resource-provisioning/revoke.schema.json) and [status](resource-provisioning/status.schema.json) schemas describe the resource envelopes.

Retained route and policy revisions bind exact dependency revisions. Profiles
can share a health group only when their health rules match. Revoking a route
or credential revision fences future use of that exact dependency.

### Execution usage evidence

Usage evidence preserves bounded technical observations from an exact
execution, independently of prices, charges or payable quantities.

A bound credential may request original provider bytes for its own named
executions when its permission ceiling and current role both grant
`execution.evidence.read`. The tenant administrator role can grant this
permission. A receipt reader or recovery delegation alone cannot request the
private stream. See the [source evidence contract](../executions/protocol-conversion.md#output-and-attempt-evidence).

The [evidence DTOs and validators](../../../crates/bitrouter-ai/src/tenancy/usage_evidence.rs)
describe the field catalog and cross-field constraints. `ExecutionReceipt` and
`ExecutionUsageEvidence` each have one wire shape with a required `dispatch`:
`{"mode":"strict"}` or `{"mode":"ordered","accepted_selection":{...},"attempt_limit":N}`.
A named selection spanning native protocol roots records
`accepted_selection.candidate_origins` in selection order. Each entry stores
the protocol root and its original ordinal. Resolve an attempt's candidate index
through the accepted selection before reconstructing its immutable deployment.
Older native selections omit this mapping and retain their original encoding.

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

#### DeepSeek Chat cache counters (extractor 3)

The original Chat usage fields
[`prompt_cache_hit_tokens` and `prompt_cache_miss_tokens`](https://api-docs.deepseek.com/guides/kv_cache/)
are qualified as `prompt_cache_hit_tokens` and `prompt_cache_miss_tokens`
technical dimensions. They retain independent original facts, including
explicit zeroes, even when standard `prompt_tokens_details.cached_tokens` is
also present. The cache-hit field is an alias of cache read, not an additional
quantity. Consistent duplicate aliases coalesce once in normalized receipt
usage; contradictory aliases set `invalid` and cannot establish a normalized
input/cache-read total.

`prompt_tokens` is inclusive input. When hit/read and miss are both explicit,
their sum MUST equal a present `prompt_tokens` and remain within the existing
safe integer range. If the inclusive total is absent, that explicit split may
establish the normalized total, but no original `input_tokens` quantity or
`native_usage` input counter is synthesized. A missing hit or miss is not zero.
Conversely, explicit inclusive `prompt_tokens` and an explicit miss uniquely
determine normalized cache read as `prompt_tokens - prompt_cache_miss_tokens`.
Subtraction is checked, miss greater than total is invalid, and any reported
hit/standard alias must agree with that complement. An explicit miss of zero
means all explicitly reported input was read. Without a total or independent
hit/read observation, miss alone leaves input/read unknown. This is normalized
arithmetic provenance only: no original
`prompt_cache_hit_tokens`, `cache_read_tokens` quantity or native hit observation
is invented when its source field was absent. Raw/native evidence keeps absence.
Null, fractional, negative, overflowing and contradictory counters are invalid.
**Cache miss is uncached input, never cache creation**; neither the codec,
receipt projection nor metering invents a cache-write count from it.

Original accepted JSON and streaming usage use the same mapping. Chat usage
chunks are cumulative snapshots: repetitions are idempotent, monotonic updates
replace counters rather than being added, and conflicting/decreasing counters
cannot heal an invalid projection. A later snapshot's omitted `total_tokens`
is not the previous snapshot's total asserting equality against newly reported
output. Earlier explicit totals and observed primary counts still impose
cumulative lower bounds; later complete counts cannot silently discard a larger
pending total. These bounds are private consistency state, not synthesized
original quantities. Only accepted Chat-chunk sources use cumulative rules:
ordinary JSON observations retain their same-body pending-total and duplicate
consistency constraints. Messages' final usage likewise replaces initial counters,
never adds them; its `input_tokens` excludes both cache buckets, whereas
[Responses input tokens](https://api-docs.deepseek.com/guides/responses_api)
already include cache hits.

Cache partitions follow the current snapshot, not equality against an omitted
older miss count. A miss uniquely implied by current inclusive input and read
is a cumulative consistency bound only; a decrease is invalid, and no original
miss quantity is synthesized. A prior original miss remains in raw evidence but
does not override a later qualified partition.

For Chat pricing selection, a snapshot with unobserved cache split cannot
compete as a fully qualified priced winner ahead of a later explicit or uniquely
derived read count. Explicit zero qualifies; missing is not observed zero.
Original missing-field presence remains unchanged. Other wires and legacy
observations retain the existing conservative highest-cost policy. This adds
no rate, charge field, price provider or commercial qualification.

Native complete-body and streaming decoders reject malformed or contradictory
recognized token counters as a typed `InvalidUsage`, rather than silently reusing an
earlier valid snapshot. Every reported chunk is checked, including content-bearing
chunks. A streaming usage failure clears any pending success terminal and latches
the decoder closed; neither EOF nor `[DONE]` can release that earlier success.
Absent/null usage and valid partial observations remain allowed without inventing
missing counters. Original receipt evidence is captured before this validation.
The gateway preserves the existing external `upstream_invalid_response` / HTTP
502 presentation. Usage failures and explicit unavailable-final signals invalidate
earlier canonical usage and its normalized final receipt projection; unrelated content errors retain independently
valid usage custody. Invalid raw source frames remain in bounded evidence before
the final projection is invalidated, including when no canonical `Usage` can be
constructed. Such failures do not become zero usage or an estimator result.

Public optional usage parsers apply the same checked rules: missing output is
not explicit output zero, including on `response.failed`. Accepted partial
source quantities remain evidence even when no complete canonical usage exists.
Chat `[DONE]` ends source eligibility. Subsequent non-keepalive data fails the
stream without becoming another accepted usage observation or overwriting
earlier receipt quantities. Same-frame evidence validity uses the decoder's
complete counter checker; a cross-frame regression does not relabel an otherwise
valid original frame as malformed. Stored historical documents are not reinterpreted.

`StreamPart::UsageUnavailable` is a distinct internal availability signal, with
no provider quantities. A valid content terminal with genuinely incomplete
reported-final usage clears earlier canonical/priced snapshots, embedded stale
error totals and estimator fallback, while preserving content/lifecycle success
and original numeric observations. It is not rendered as native usage or zeroes.
`InvalidUsage` instead identifies malformed or contradictory/decreasing counters,
fails the response, and invalidates final accounting. A stream that never
reported usage retains its existing estimator policy; null containers and
keepalives do not erase already-qualified final counts.

Chat cumulative counters may repeat or increase, but may not decrease. A partial
snapshot may be completed by a later full snapshot. For a stream that reported
usage, only a complete snapshot on/after `finish_reason` (including a trailing
usage chunk before `[DONE]`) can qualify its final totals and formerly reported
billable subsets. An incomplete final is Unknown, not an older success.
Messages has a different documented contract: partial nullable `message_delta`
counters merge with explicitly observed initial/cumulative counters, with
monotonic checks on each present field. The terminal `stop_reason` delta must
itself report a non-null `output_tokens`; an initial zero or an interim count
does not prove the final count. Explicit final zero remains valid, absent a
contradiction. Its exclusive input plus cache buckets is normalized once, never
summed across snapshots. Responses partial/missing final usage likewise cannot
reuse earlier reports.

[Messages cache creation](https://platform.claude.com/docs/en/build-with-claude/prompt-caching#mixing-different-ttls)
may include a non-null `usage.cache_creation` object. It must contain both
`ephemeral_5m_input_tokens` and `ephemeral_1h_input_tokens` as exact nonnegative
counters. Their sum must equal `cache_creation_input_tokens` after cumulative
merge. Each subset is monotonic. A delta omitting the object retains the
previous split. A later split supersedes any aggregate-only price estimate
for this stream. Malformed or contradictory splits yield `InvalidUsage`.
With no detail across the response (absent or null), aggregate-only usage
remains valid. Requests and their cache controls never supply usage evidence.

The [Messages codec](../../../crates/bitrouter-ai/src/conversion/protocol/messages.rs)
retains this partition on canonical and normalized usage and renders it on
Messages output. The aggregate alone participates in the input total. Local
[pricing](../registry/README.md#6-billing-and-pricing) uses the two disjoint
subsets when present. This adds no dimension to the existing technical evidence
format and leaves the Executions receipt's aggregate field unchanged.

Content success and client representation are separate. Chat and Responses may
represent success without final usage. A successful Messages response requires
integer usage counters: when final usage is unavailable, JSON encoding returns
`InvalidResponse`, and SSE encoding emits an error with **no `message_stop`**,
rather than a successful `usage: null` or synthetic zero. Existing integer zero
framing in an initial `message_start` is only a provisional framing placeholder,
not final provider evidence; it cannot qualify receipt or billing quantities.
Actual final zero counts remain valid. Provider content/lifecycle observations
can remain successful/unknown independently of this downstream delivery failure.

Final availability affects normalized receipts and metering, not the original
source facts: independently observed quantities remain in bounded native
evidence. When an accepted terminal actually reports absence, its observation
may retain an empty quantity list. No synthetic provider units or EOF-only
provider event are created, and no historical receipt is recomputed.

New evidence selects `extractor_version: 3` exactly when either DeepSeek source
dimension is retained. Documents without those dimensions continue using
version 1, or version 2 for native GenerateContent ingress/observations.
Versions 1 and 2 retain their existing validation and bytes; no historical
receipt/evidence recomputation or digest migration occurs. The current schema
accepts all three supported versions with their exact mapping discriminators.
The new dimensions are valid only for Chat observations.

This is also a reader and rollback compatibility boundary. New DeepSeek captures
can contain extractor version 3 and its new closed dimension values. Readers
supporting only versions 1/2 must upgrade or refuse these documents recoverably;
they must not silently drop the unfamiliar quantities or reinterpret misses as
writes. Ordinary legacy stored documents are not rewritten. Rolling back to an
older binary does not promise that it can read newly saved v3 evidence; retain
an upgraded reader for those documents. The existing extractor discriminator,
not a new API envelope, identifies this boundary.

Native Chat clients receive the original validated DeepSeek hit/miss fields,
including zero, alongside normalized standard counters where appropriate.
Only these allowlisted numeric fields may be restored from canonical raw usage:
unknown metadata, advisory provider cost and unrelated raw values are not copied
into the client response. Raw provider usage remains available to its existing
bounded audit path. Usage normalization uses inclusive input minus cache-read
and explicit cache-write subsets; rates remain those of the admitted target.
This change declares no new price and no positive cache-write evidence.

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
prefix. One case keeps the final totals of a long stream: a Chat chunk that does
not fit replaces the last retained frame and takes its sequence number when both
are valid chunks of the same attempt, it reports every dimension of that frame,
no token count is lower and media counts are equal. This is not truncation.
Otherwise, once a frame cannot fit, truncation is sticky; `dropped_frames` counts
discarded observations with saturation at the exact integer maximum, and
`truncated` MUST equal `dropped_frames > 0`. Neither truncation, unsupported or
invalid data nor missing completion evidence establishes complete provider
totals or zero cost for unseen work.

`estimation` distinguishes unrecorded estimator provenance (`not_captured`),
affirmatively observed non-use of an estimator (`not_used`), and an estimate
actually used (`captured`). The installed stream finalizer can record non-use.
Historical non-streaming native GenerateContent records may also retain explicit
non-use; that executor is retired. Absence of an observation MUST remain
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
and PostgreSQL stores, only in genuinely empty locations. Incomplete initialization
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
A new installation requires empty tenant-owned stores. Interrupted schema
initialization rolls back atomically before a retry.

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

Project ID: `service-api`

Coverage: [Rust contract checks](../../../crates/bitrouter-ai/tests/directory_contracts.rs).

Supporting schemas cover [directory](directory.schema.json), [generation-defaults](generation-defaults.schema.json), [retained ordered-dispatch records](../../../crates/bitrouter-ai/src/tenancy/ordered/wire-schema.json), [profile-observation-entry](profile-observation-entry.schema.json), [profile-observation-request](profile-observation-request.schema.json), [profile-observation-snapshot](profile-observation-snapshot.schema.json).

## Version compatibility

Apply compatibility at the owned message boundary, including credential binding, cursor scope and stored evidence. Native inference payloads retain their upstream contracts. See the [shared compatibility rules](../README.md#compatibility-over-a-supported-major).
