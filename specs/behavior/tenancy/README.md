# Tenant service implementation

The tenant service owns installation and resource revisions. The [service API](../../protocol/control/README.md#tenant-administration) is the
canonical wire contract; the [configuration specification](../../protocol/configuration/README.md)
and generated schema define host settings.

## Deployment and ownership

Tenancy is an explicit opt-in to one owning process. File-backed SQLite on Unix
uses an exclusive file lease. PostgreSQL requires `db-postgres` and holds a
database-scoped session advisory lock on one physical connection. The owner
session is never replaced. A late reply proves the lock is retained, so a slow
liveness ping only warns; an error or 15 seconds without a reply fences dispatch,
and the host exits non-zero so its supervisor restarts it. Transaction-pooling
endpoints cannot retain this ownership. It requires authenticated inference, an
enabled control listener and an explicit `control:tenancy` operator credential.
Startup validates the configuration and obtains ownership before
opening listeners; decoding public types does not enable these capabilities.
The [configuration validator](../../../apps/bitrouter/src/config/tenancy.rs) and
[database owner](../../../apps/bitrouter/src/tenancy/ownership.rs) enforce eligibility.
This profile does not establish distributed tenant authority or hosted capacity.

## Model-only policy boundary

The [Policy specification](../../protocol/policy/README.md) defines the shared source.
The gateway retains that source and derives a private model selection view.
Source digest, classifier digest, resource revision and configuration revision
identify different inputs to selection. Imports and configuration activation
validate the reachable dependency closure and bind an exact resource revision
and literal policy name.

External evaluators run against a verified configuration and submit facts
through the tenant Eval exchange. Generic tenant, model-policy and local
gateway evidence have separate scopes. Publishing a new source and activating
its configuration require explicit authorization and compare-and-swap. BRO
retains workspace context and agent state in its local home.

| Component | Responsibility |
| --- | --- |
| `bitrouter-ai` | Public types, intrinsic validation and explicit stream endings; optional schema definitions |
| `bitrouter-sdk` | Pooled HTTP transport, caller-scoped dispatch, bounded JSON/SSE decoding, protected management and evidence reads |
| `bitrouter` | Authentication and resource authority, encrypted immutable configuration, routing, execution custody, technical evidence and durable recovery |
| Consumer service | External identity, business roles, prices, credits, payments, public API compatibility and reconciliation against execution identities |

AI opens no client or listener and owns no storage or lifecycle hooks. SDK owns
no routing executor, application accounting or production Axum dependency.
Consumers compose their own handlers and middleware with application-owned
`gateway::http_adapter` bindings; the [application example](../../../apps/bitrouter/examples/axum_gateway.rs)
shows that composition. A framework adapter's protocol end does not itself prove
that the service committed an execution receipt.

## Recovery

Recovery checks the installation header, key epoch, durable admission quantities
and unfinished dispatch intents before resuming service.
Proven producer exclusion and cleanup allow a missing terminal outcome to be
recorded as Unknown. Capacity and custody stay held through durable settlement
and cleanup acknowledgement, including after a lost transaction response.
Clients look up the original operation identity. An uncertain provider effect
does not authorize another send.

## Runtime budgets and indexed authority

`tenancy.capacity` supplies startup budgets for active execution, waiting
work, ingress, management, caches, authority views, routing, transport and
WebSocket sessions. The
[configuration specification](../../protocol/configuration/README.md#process-capacity)
defines their fields, units and defaults. Operators can raise them subject to
machine representation, checked allocation and budget relationships. They do
not impose a directory-size ceiling or preallocate one entry per stored tenant.
One owned database connection and one authority writer serialize mutations;
ordinary, safety and completion queues rotate service so each can make progress.

Normal startup does not enumerate completed history, dormant identities or
retained resource versions. Runtime reads validate the selected caller and exact
dependency closure under read custody. The authority registry retains a small
publication header and bounded leased views. Committed deltas update those views
under a common publication gate; unrelated mutations do not invalidate a native caller solely
because the public revision advanced. Every final lease check observes the same
service liveness fence. Shutdown closes dispatch before draining HTTP while
retaining the writer for admitted completion and cleanup.

Authority-view bytes reserve one third for leased and optionally retained facts
and two thirds for staged replacements and construction overlap. Fresh submission
ingress may reuse a bounded retained lease after checking its current authority
and exact dependencies; reuse still consumes an admitted read job. Pressure drops
optional retention, without evicting active leases, before retrying allocation.
Expansion is checked before cloning; revocation can publish when the resident
budget is full. Allocation is lazy and does not preload directory entries.
Immutable cache entries and pinned values have separate entry/byte budgets.
These are payload-accounting bounds, not a measurement of total allocator RSS.

## Resource publication

The [resource authority](../../../apps/bitrouter/src/tenancy/resources/management.rs)
serializes credential, route and policy publication through the existing authority
actor. Secrets are encrypted in immutable, installation-bound revisions, with
keyed command fingerprints and nonsecret status projections. Configuration
activation explicitly selects revisions; rotating a credential does not retarget
an existing configuration. Revocation fences subsequent compilation, activation
and sends, including cached routes, while retaining earlier execution evidence.

Tenant-authored routes require operator-approved exact origins and restricted
headers. An empty origin list keeps route provisioning operator-only. The
operator owns origin approval and DNS/network reachability. Removing an origin
from startup configuration does not revoke a retained resource; withdraw its
revision explicitly. The [operator guide](../../../skills/bitrouter/references/remote-administration.md)
describes setup and management operations; permission, CAS and replay behavior
are defined in the canonical service API.

The current tenant baseline includes a format-6 authority header, the persistent
admission index and a dedicated index for resource lifecycle head lookups.
`tenancy_admission_index` uses byte-exact keys. It stores a reference to an
authenticated immutable revision for each Policy or profile key, permanently
protected route key and owner/health-group pair. Rotation and revocation
preserve the witness and original revision. Immutable rules let one
authenticated witness validate a rotation without loading every member of
the group.

Under exclusive startup custody, the service authenticates all retained
resource revisions in bounded pages and verifies their admission witnesses,
immutable rules and managed profile heads. These read-only checks refuse
missing or mismatched witnesses before startup imports resources or publishes
readiness. The index relies on the same database transaction integrity as
persisted heads and grants.

Resource publication and import retain each new revision, its admission
witnesses and its lifecycle metadata in the same transaction. Managed
publication also commits the lifecycle CAS and operation replay result in that
transaction. Commands and authority reads batch relevant index keys and load
exact pins and current heads in one authority view. Both the pinned revision and
the current head are checked for revocation. Publication updates affected live
views before final-send checks. View memory follows selected references and
reserves space for head updates per selected key.

The profiled configuration envelope uses format 4 independently of the authority
header. Each profiled projection stays in its original immutable artifact. The
gateway reconstructs the visible execution route once from that artifact and
the bound configuration defaults. The stored ordinary route sequence
must match the corresponding original artifacts exactly. Reconstruction uses the
existing cumulative byte bounds and charges the shared operation budget before
copying. Immutable resource artifacts and hidden ordinary child projections keep
their representation; the complete persisted plaintext still has a 1 MiB limit.

Effect eligibility is checked separately from grant-only reads. Revision
activation, queued admission, cached execution, provider arm, continuation
and OAuth effects consult current route-key protection. The authority
guard spans the final check and arm, so publication acknowledgement prevents new
eligible arms. Already-armed work keeps its terminal obligation. Operational
state is process-local, intended for one owning instance, and cannot provide a
distributed RPM or circuit guarantee across processes or restarts.

Reached-hop admission follows the exact selected ordinal, after request guards
and before constructing or authenticating the provider request. A successful
entry charges its shared window once and supplies a private single-use arm
token. Cancellation, construction failure or a later authority refusal does not
refund that timestamp; arming rechecks authority without charging again. Exact
60-second timestamps remain counted. Rate windows have a 16 MiB allocation
budget independent of the profile's RPM ceiling. When that budget is full, the
gateway refuses new charges and preserves the live window.

Admission-profile observation takes one synchronous read snapshot for all candidates.
Its optional read-only group association shares the same counter namespace but
does not enable rate admission or acquire another member's circuit probe. Reads
do not allocate windows or reconstruct them from receipts. No lock crosses I/O.

Tenant pipelines reuse the configured process OpenTelemetry exporter. Trusted
execution scope, original ordinal, armed AttemptId, actual provider status and
typed terminal outcome are emitted through the existing bounded exporter.
Weak execution liveness protects an active stream from age-based span cleanup;
it does not keep execution or probe ownership alive. Exporter absence, sampling,
queue loss or export failure cannot change admission, receipts or recovery.

## Client dispatch

Construct a `GatewayClient` with the gateway origin and issued tenant bearer.
Ordinary native methods use that credential and the tenant's active configuration
or authorized file-catalog route. Chat Completions, Messages and Responses
support JSON/SSE; Decisions uses JSON. The retired capability-binding helper and
its routing headers are not supported by current ingress.
The transport can select HTTP/1.1 or feature-gated HTTP/2 prior knowledge. It
does not probe another protocol or replay inference after an uncertain result.

Discovery describes available facilities; live service authority is still
checked for each attempt. Keep admitted execution identity separately from
caller correlation. A trusted `not_started` refusal is different from unknown
delivery. For caller-addressed inference, submit with the
[Executions API](../../protocol/executions/README.md) and recover by the original
scoped caller ID with current authority. Ordinary native calls do not provide
that caller-addressed recovery guarantee. A missing receipt is not proof that
provider work never ran. Management writes instead recover by their original
stable operation ID.
See the [SDK usage guide](../../../crates/bitrouter-sdk/README.md) for concrete types,
transport limits and response metadata.

## Execution ownership

An admitted invocation has one execution identity and receipt owner in the
existing execution registry. Ordinary native calls allocate a fresh identity;
caller-addressed submissions retain their scoped caller ID and replay rules. The owner binds the installation, tenant,
principal, correlation and immutable configuration revision. Reusing a correlation
identifier creates another execution; it never deduplicates inference.

The ordinary admission mutex reserves execution capacity and completion storage
together. A disconnected HTTP waiter cannot release either reservation while
provider work, required finalization or durable receipt work remains unsettled.
The existing task tracker owns preparation, stream polling and rendering. Returned
bodies use bounded, revocable handoffs rather than retaining the execution owner.

Strict dispatch permits at most eight actual model attempts. Explicit ordered
selection and file-catalog dispatch use the configured `tenancy.ordered_attempt_limit`,
which defaults to eight and can be raised to 64. A private permit is reserved
before upstream request authentication and armed only after the last current-authority
check binds the actual authenticated request. Attempt facts preserve the configured
provider identifier, exact retained target and configured credential slot. They
exclude credential secrets, raw account labels, prompts and model output.

## Provider facts and completion

Usage comes from the original supported provider response, before canonical
conversion or hooks. Missing counters remain unknown; explicit zero is evidence.
Repeated snapshots do not add usage twice. Conflicts, invalid quantities and
unsupported evidence cannot be repaired by canonical defaults. A local output
failure does not erase a provider completion already observed and validated.

The sole authority writer persists an immutable terminal candidate through its
existing transaction custody. Provider output and durable completion are separate
facts. Caller-addressed Executions flushes native terminal output before receipt
persistence, then emits the committed receipt. The terminal output alone does
not assert durable completion. Native endpoints retain their own protocol
termination behavior; consumers needing a recoverable receipt use Executions.

HTTP continuation publication and receipt persistence have separate obligations.
A committed receipt cannot prove that continuation cleanup succeeded. Only the
concrete continuation owner can acknowledge its own compensated preparation;
unknown or failed cleanup remains retained.

An acknowledged rollback may reconcile exactly the same receipt candidate.
An uncertain consuming SQL operation retains writer and execution ownership.
Neither reconciliation, freeing disk space nor an elapsed timer replays inference
or turns an unknown outcome into success. Revoking a caller prevents future sends
and reads while preserving completion of previously admitted obligations.

## Responses WebSocket sessions

[Responses WebSocket mode](../gateway/README.md#responses-websocket-mode) is an
ingress form of native inference. The handshake authenticates its bearer token
and applies the origin rule of tenant HTTP requests. The session itself carries
no authority:

- Each `response.create` authenticates that token again when its turn starts.
  Revocation, suspension and grant or configuration changes therefore apply from
  the next turn. A refused turn is an `error` event; the connection stays open.
- Each turn is one execution with its own ID, admission, attempts and receipt,
  as for `POST /v1/responses`. Its last event follows the durable receipt.
  `generate: false` is authenticated and validated but starts no execution.
- Closing the connection cancels its running executions like an HTTP disconnect.
- The gateway renders the conversation held by the session as complete input and,
  by default, sends it over HTTP, so continuation also works on ordered and
  catalog routes. It names a provider-stored response only when private reasoning
  requires it, the response was stored and the route accepts response IDs.
  Elsewhere that reasoning is dropped.
- Encrypted reasoning returns only to the credential, credential version and
  model that produced it in a session turn or a caller-addressed execution of
  the same tenant, under the [Executions rules](../../protocol/executions/README.md).
  A new connection can therefore replay it for 30 days. It is dropped for every
  other target.

`tenancy.capacity.sessions` sets optional session counts and bounds the bytes sessions hold: queued
events, the complete input of running turns and each lane's latest response. A
handshake over the count is refused with 429. An event over the byte budget is
refused; a response over it is delivered but cannot be continued, and the next
turn gets `previous_response_not_found`. One event or complete input is limited to
16 MiB. Sessions wait for no execution slot between turns, but each occupies one
transport connection.

### Upstream WebSocket for tenants

`tenancy.upstream_websocket` is off by default. Turned on, a session's turns may
use [WebSocket mode upstream](../gateway/README.md#upstream-websocket) for
`openai` at `api.openai.com` and for models that set
`compatibility.responses.websocket`. `openai-codex` needs that setting too. An
upstream connection carries no authority. It only shortens the next send:

- A connection belongs to one lane of one session and to one retained target and
  credential revision. Another session, target or revision never uses it, even
  with an equal secret. It closes with its session and when a turn is refused
  with 401 or 403.
- The handshake uses the same egress guard as tenant HTTP requests, follows no
  redirect and uses no environment proxy. It is not an attempt. If it fails for
  any reason, the turn uses HTTP, whose admitted request gives the
  authoritative answer.
- After the connection is open, the turn passes the same send gate as an HTTP
  request: current credential, grants, target and owner. The attempt is recorded
  before the turn is written, so authority lost during the handshake or while
  the connection was idle prevents the send.
- A WebSocket response has no HTTP status. `observed_http_status` stays null,
  except for the status an `error` event names. Usage, finish and outcome are
  recorded from the same response fields as over HTTP.
- A turn the provider provably did not accept is sent again as described for the
  gateway. The first attempt is recorded as failed and the second needs its own
  permit within the attempt limit. An ordered execution sends to each candidate
  at most once, so there the rejection is the result. A turn whose acceptance is
  unknown is recorded as unknown and never sent again.

`tenancy.capacity.sessions` can bound these connections per tenant and for the
instance. At a limit, opening another closes the least recently used idle
connection. A connection with an active turn is never closed for another one; if
all are active, the turn uses HTTP. The output kept to recognize a continuation
counts toward the session bytes. Without room for it, the next turn sends its
full input.

## Limits and storage

Ingress defaults to no upload count limit and 64 MiB of reserved body bytes, selected by
`tenancy.capacity.ingress`, with a
16 MiB ceiling per request and an absolute submission deadline (60 seconds by
default, configured with `tenancy.submission_timeout_secs`). Bodies
without Content-Length reserve the entire per-request ceiling. These reservation
limits are not a claim about total process RSS.

Submission bounds upload, queueing and initial admission. After admission,
`tenancy.execution_timeout_secs` optionally bounds the whole execution; omission
or `null` means no total deadline. A configured total starts when capacity is
admitted. Unattached admissions expire within the submission budget. Provider
preparation follows execution cancellation and its optional total. Per-stream-part
callbacks use the idle budget; storage operations retain their shorter bounds.

`tenancy.stream_idle_timeout_secs` defaults to 120 seconds. It independently
bounds provider reads and a blocked output handoff; each new read or handoff gets
that idle window. Thus active streams can continue beyond 60 seconds, while a
silent upstream or an unread output slot cannot indefinitely hold capacity.
Dropping the preparation waiter cancels its owned provider call, including before
response headers. Already admitted settlement work remains retained until its
actual producers and durable receipt settle. No timer retries provider work.

`tenancy.progress_floor_secs` is optional and off by default, so an existing
configuration keeps its behavior. When set, it is the progress floor of a
streaming caller-addressed execution: the upstream reader ends the attempt
as a failed upstream stall when no valid native output arrives within the floor.
The clock starts when the upstream request is sent, so local admission waits do
not count, and it covers the wait for response headers. It pauses while Core is
blocked on a caller that does not read, so a slow or departed caller is never
reported as an upstream stall, and it stops at the native terminal. A caller disconnect does not stop the upstream
reader: frames are dropped, and output is still counted until the native
terminal. The cause and the output counts are committed with the terminal
receipt and projected onto the execution receipt's `output` and `failure`.
These are startup-only host settings, not tenant-controlled public contracts.
All configured durations must be positive integer seconds, at most 31,536,000
(one year); zero, overflow and values outside that bound are rejected.

When the gateway itself ends a native stream, for example because a provider
event cannot be encoded for the caller, it stops reading the provider before it
settles the receipt. The caller promptly gets the upstream error, the
unfinished attempt is recorded as unknown, and other executions are unaffected.

Terminal receipt settlement has a fixed 30-second budget. Cancellation and
shutdown stop new sends, revoke output slots and start a separate, single
30-second producer-join budget, capped by the configured total plus its cleanup
grace. An unread response can outlive settled receipt work without spending its
later cancellation budget in advance. Neither budget renews a transaction or an
already running callback. Unknown provider effects remain unknown, and
successful delivery still requires an acknowledged durable receipt. If actual
producers or storage cannot be joined, authority is fenced and owners are
retained. A later drain may confirm those joins and release capacity against the
same expired deadline; it cannot clear the failure fence, replay work, or infer
cleanup from elapsed time.

Each admitted execution reserves 4 MiB for its bounded receipt and initial
storage allowance. `tenancy.capacity.receipts` defaults to a 768 MiB admission
free-space floor, an 8 GiB live-receipt high-water budget and a 256 MiB maintenance
reserve. Accounting includes a conservative 16 KiB row allowance. Each grant
batch refreshes free space under the accounting mutex and includes outstanding
physical charges for management and receipt writes. Physical write
amplification and filesystem exhaustion still require measurement and fault
qualification. Terminal archived history is accounted separately from live
receipt bytes; neither operation IDs nor retained history has a lifetime quota.

Under exclusive startup custody, stopped-owner recovery validates retained
ordered intents in bounded keyset pages before converting them to unknown
receipts. Admission limits for new work do not cap the recovery backlog. Each
conversion commits its receipt, usage evidence and intent retirement together.
On restart, recovery continues with the remaining intents and preserves the
committed receipt bytes and execution identities. The recovery path writes the
local ledger with provider effects marked unknown.

Unknown obligation count limits are optional. When configured they cover both
outstanding unknown effects and uncovered active executions. The transactionally maintained
indexed projection covers both receipts and pending OAuth work, deduplicated by
execution. Startup validates its complete count and digest without retaining a
vector of all unresolved identities. A cold tenant uses an indexed count under
the existing read permit and actor transaction; a pin retains that count through
admission. Live committed deltas update pinned counts, and idle tenants need no
resident count entry. Global pressure is checked before a cold count and again
at grant time. Lowering a budget does not invalidate retained evidence.
Indexed, resumable maintenance escalates unresolved work after 15 minutes
without pruning or reclassifying it. The 30-second cleanup window is not
permission to forget an uncertain transaction or an unjoined producer.

Startup and offline restore require the current dataset baseline and format-6
tenant authority header. Validation preserves authority, receipt history and
existing cleanup obligations. See the
[offline evidence and restore commands](../../../skills/bitrouter/references/cli.md#local-db-only-offline-evidence)
for current-format backup procedures. Public request, attempt and evidence
limits and offline bundle limits remain independent of host capacity.

## Receipt archive and physical storage

The existing writer moves eligible terminal receipt and usage-evidence payloads
into an archive table in the same owned database. It uses bounded compression
and preserves the original bytes and integrity digests, retaining the indexed
receipt identity and correlation metadata. Readers transparently decode one
bounded payload through the same authorized receipt/page APIs. There is no
external archive service, history-row ceiling, age-based deletion or operation
ID reuse.

Maintenance begins before the live high-water budget is exhausted. Each turn
examines a bounded key page and relocates at most one eligible payload, retaining
a cursor across turns. The writer rechecks live execution custody, unresolved
obligations and pending native/paid ownership before the archive transaction.
Unknown effects remain inline. Compression runs outside the authority publication
gate; only a confirmed COMMIT moves the accounting charge from live bytes to
history. An uncertain transaction retains its real owner and reservation.

Live receipt, history and OAuth byte values are conservative logical estimates.
They are not the database file size, SQLite freelist capacity, WAL size, measured
RSS or physical bytes returned to the filesystem. Compression may leave the file
unchanged or temporarily increase writes. Admission uses a fresh volume free-space
probe plus outstanding physical write estimates; maintenance retains its own
write custody and cannot manufacture free-space credit from a predicted ratio.

BRO stores its local checkpoints independently of the gateway database. Its
thread history and tool effects do not share the gateway's receipt storage or
physical write budget. Gateway receipt completion retains its own protected
maintenance path.

The database lease excludes cooperating writers to that database, not other
users of the filesystem. Concurrent external consumption, filesystem metadata,
SQLite page/index layout and journal or WAL amplification can still cause ENOSPC
after a successful probe. Budgets therefore provide admission control rather
than an absolute allocation guarantee. Operators must monitor actual volume
space and qualify write amplification, archive progress, crash recovery and
mixed live/history reads for their deployment. Capacity defaults and synthetic
directory fixtures do not establish throughput, latency or a deployment maximum.

## Capacity diagnostics

Startup traces the effective capacity configuration. The existing telemetry
`receipt_latency.enabled` opt-in, which requires enabled OTel metrics and tenancy,
also adds fixed fields to `bitrouter.receipt.capacity.bytes` and
`bitrouter.receipt.capacity.state`. It uses the existing provider and reader;
disabled telemetry creates no capacity observer. Callbacks only try-lock existing
owners and copy numeric accounting. They do not scan entries, query SQL, probe
the filesystem, reclaim caches or retain the Service.

The current-only `execution_cache_*` and `credential_cache_*` fields report
resident entries and charged bytes, including pinned entries and reserved cache
metadata. `routing_*` reports target/provider entries, charged bytes and active
guards. These values describe the existing budgets, not measured RSS. Each
component has its own `*_available` field; zero omits that component's unreadable
values rather than reporting zero usage. These current working-set fields are
independent of the receipt ledger's immutable initial/final checkpoints.

`observed_free` is the last successful owner-side volume probe. It may already
be stale and does not promise a later write will fit. `volume_available=0` omits
it for an unbound volume. Logical receipt/history bytes and estimated physical
write reservations remain separate fields. Admission `closed` stops new work;
`fenced` describes the hard receipt-accounting fence. A soft receipt failure can
close admission while retained owners still reconcile against trusted accounting.
Neither flag establishes a transaction outcome.

Authority debug traces report checked bytes **as of** registration/replacement,
after releasing the publication gate. They are neither a live registry count nor
a lifetime accounting ledger. Startup phase traces and rate-limited directory
page progress identify completed validation work without row identifiers. The
final startup trace publishes four directory totals and ordinary/safety operation
totals from the validated authority snapshot only after all startup phases and
transaction cleanup succeed. Its revision identifies that as-of snapshot; it
does not claim live counts after later mutations. Partial phase progress is not a
percentage or a readiness claim. Existing admission decisions and scheduled
archive/obligation turns emit finite refusal/progress/lateness debug fields,
without per-tenant labels, backlog queries or another worker.

## Reading evidence

Caller-addressed execution status and receipts use
`GET /v1beta/executions/{id}` on the inference listener. The optional audit feed
uses the same collection with bounded pagination. Reads require current owner
or delegated audit authority and recheck it after waits. Responses use
`Cache-Control: no-store`. These paths recover named submissions, not arbitrary
ordinary-native execution or correlation IDs. A missing receipt is never proof
that no model call occurred. The retired Control receipt/evidence GETs are not
available; see the [Executions contract](../../protocol/executions/README.md).

## Native usage evidence

The [capture module](../../../apps/bitrouter/src/tenancy/receipts/usage_evidence.rs)
records bounded numeric observations before conversion, with actual attempt
identity, source order and snapshot semantics. It does not retain prompts,
generated text, arbitrary provider keys, tool payloads or secrets. Missing, zero,
invalid, unsupported and truncated observations stay distinct. Estimator
provenance and owned child links cannot substitute for provider-reported totals.
The [usage evidence contract](../../protocol/service-api/README.md#execution-usage-evidence)
defines the wire interpretation and compatibility cases.

The terminal receipt and its evidence sidecar share one durable publication
gate and are bound by integrity digests. Recovery preserves capture ownership. Missing
provider observations produce Unavailable where proved, and required recovery
seeds must be present.
No read or recovery path repeats inference to repair missing evidence.

The [evidence reader](../../../apps/bitrouter/src/tenancy/receipts/usage_evidence/storage.rs)
charges actual bounded SQL-measured UTF-8 sizes before transferring payloads.
It retains a shared operation budget across records, absolute cell limits,
measured-length guards against intervening growth and receipt/evidence integrity
checks. Stored byte-count metadata is not trusted to authorize allocation.

The current SQLite and PostgreSQL schemas initialize atomically only in empty
locations. Supported predecessor formats receive a versioned upgrade that audits
receipt sources and backfills durable admission quantities once. Current startup
reads that projection without scanning completed history; missing or inconsistent
required state refuses readiness. Full offline restore validates retained content,
including non-head revisions and encrypted envelopes, and compares receipt source
quantities against the projection. It requires the matching installation identity
and wrapping key.

## Routing and diagnostics

[Runtime routing](tenant-routing.md) explains the authorized candidate set,
provider/model RPM, metric ordering, circuit ownership and bounded fallback.
These controls remain process-local. Resource, receipt and evidence reads
recheck current scope after waits; telemetry is diagnostic and never substitutes
for the durable receipt or grants execution authority.

Generation parameters use their native request fields and retained
route/configuration defaults. Ingress rejects retired routing headers and
reserved BitRouter body members, including `bitrouter_generation_defaults`,
before provider work. A per-call option does not mutate the retained route
cache or grant authority. Historical selection digests remain evidence of their
original records; they do not enable a retired per-call defaults object.

## Related behavior

- [Request evidence and model Policy evaluation](evidence-learning.md)
- [Owned OAuth and retained auxiliary evidence](tenancy-auxiliary.md)
- [Tenant routing runtime](tenant-routing.md)

Project ID: `tenancy`

Coverage: [tenant Responses WebSocket sessions](../../../apps/bitrouter/src/tenancy/tests/execution/http_continuation/websocket.rs), [their upstream WebSocket connections](../../../apps/bitrouter/src/tenancy/tests/execution/http_continuation/upstream_websocket.rs), and [streams the gateway refuses to deliver](../../../apps/bitrouter/src/tenancy/tests/execution/receipts/refused_stream.rs). TODO recover a receipt after disconnect and verify ownership of the original execution.
