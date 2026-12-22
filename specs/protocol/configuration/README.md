# BitRouter configuration formats

Status: **accepted, `configuration/1.0.0-beta.9`**.

Beta.6 removes shared gateway and its separate Operator listener. Single-instance
tenant authority and PostgreSQL remain supported. A former shared configuration
or shared database layout requires an explicit migration before serving.

The [shared version constant](../../../crates/bitrouter-ai/src/revision.rs)
and schema annotation `x-bitrouter-spec-version` identify this contract.
The schema URL identifies its software distribution.
This is the format contract for
`bitrouter.yaml` and Policy source loading.
The [Policy contract](../policy/README.md) governs portable routing policy files.
MUST, MUST NOT, SHOULD and MAY express requirements on readers and writers.

## Compatibility and validation

Changes to accepted keys, scalar types, defaults, units, references, nullability,
merge/precedence rules or enum values require compatibility review. Review both
an old reader given a new document and a new reader given an old document.
An additive key can break a strict reader. A syntactically accepted configuration
can still be invalid for the selected feature set, authority or deployment.
Unknown required semantics MUST fail visibly instead of selecting a different
mode or weakening a security constraint. Beta permits reviewed incompatible
changes; it does not permit an undocumented change in interpretation.

The [generated application schema](../../../dist/schema/bitrouter.config.schema.json)
is the field/type reference for ordinary application YAML. The configuration
parser performs additional reference, derivation and semantic validation.
The CLI config validator uses that parser. Runtime acceptance also requires
semantic validation. The schema, parser, rejection behavior, examples and this
contract must be reviewed together. Do not hand-maintain another copy of the
complete field catalog in prose.

## Application YAML

`bitrouter.yaml` is a YAML mapping with no top-level format-version field.
The root rejects unknown fields. Each nested object follows its schema and
parser rules, including defaults and nullability. The generated schema is the
catalog of root groups and field units. Environment substitution in the local
profile precedes parsing and semantic validation. An explicit `--config` selects
the file. Otherwise the [local resolver](../../../apps/bitrouter/src/paths.rs)
tries `./bitrouter.yaml`, then `$BITROUTER_HOME/bitrouter.yaml` if a home was
specified. A missing file at that explicit home is an error. With no configured
home, it tries `~/.bitrouter/bitrouter.yaml` before using in-memory defaults.
Run `bitrouter config validate` to check the selected configuration.

`providers.<id>.api_base` accepts a native HTTP(S) URL string or a mapping
with the remote Core URL in `executions` and an optional immutable
`deployment` reference. The endpoint and transport belong to that provider.
The existing `api_protocol` selects the native generation format within an
execution. File routes use the configured upstream key; Control routes bind
their own credential slot. The beta.8 reader accepts existing string bases.
Earlier readers reject the mapping where they require a string. Roll back
active routes that contain this form before downgrading.
[Gateway example and delivery semantics](../../behavior/gateway/README.md#executions-upstream)

`providers.<id>.auth_scheme` selects Messages credential presentation using
exactly `x-api-key` or `bearer`. Omission or null declares no override: a derived
provider inherits its parent's explicit scheme; otherwise Messages defaults to
`x-api-key`. An explicit child value takes precedence. This setting also applies
to configured account slots and selects one credential header. Other transport
authentication retains its existing behavior. Unsupported values are rejected.

The closed `server_tools` mapping accepts configured MCP servers, the hosted
web-search/fetch backends and the hosted-tool round limit. Legacy `advisor`,
`subagent` and `fusion` settings and the Fusion model alias are removed;
unknown settings fail even when false or null. Migrate consultation, delegation
and multi-model work to the single Multi-agent Responses lifecycle.

The closed `orchestrator` mapping independently limits concurrent model calls
(default 4) and safe hosted tools (`max_concurrent_tools`, default 16, range
1–256). Stored Runs and new Native Runs reconstructed from public history use
the same scheduler. Earlier readers reject the new configuration key. Remove it before
downgrading. New readers reject removed legacy tool settings instead of
silently disabling them. The [orchestration contract](../../behavior/gateway/orchestration.md)
owns tool execution and recovery semantics.

Named routers use `bitrouter/<id>`. Selection, defaults and ordered request
checks are separate. Policy bindings select literal names by exact match.

The closed `policy` mapping accepts an optional `path` relative to the
configuration file. When omitted, the conventional filename is `policy.yaml`
beside `bitrouter.yaml`. An explicit missing, invalid or unsupported source
fails. Tenant initialization explicitly submits its own source.

Policy publication requires an explicit expected head. The selected running
instance's active view is the default for inspection. The disk view must be
selected explicitly. Filesystem permissions govern local writes. Service
authentication, scope and compare-and-swap govern service writes.

A structural minimal local example is:

```yaml
server:
  listen: 127.0.0.1:4356
registry:
  enabled: false
```

This example only illustrates fields; it does not supply provider credentials
or guarantee a runnable inference route.

### Explicit native compatibility

A configured model's `compatibility` object is namespaced by wire protocol:
`chat_completions`, `messages` and `responses`. Registry interfaces instead carry
the flat compatibility members for their own `protocol`; selection projects
only that interface into the matching model namespace. Neither a provider name
nor an API hostname grants a dialect, prefix completion, media capability or
tool-loading support. The [registry interface contract](../registry/README.md#53-interface-defaults-and-expansion)
defines these fields and their feature guards.

Chat `supports_prefix_completion` defaults to false. Set it only on an explicit
prefix-capable API base; the gateway never appends `/beta` or rewrites an
operator's URL because a request carries a prefix. Chat `file_format` defaults
to `openai_nested`; `deepseek_flat` selects DeepSeek's flat file grammar without
granting image or document processing.

Messages `unsigned_thinking` and `deferred_tool_loading`, and Responses
`stateless`, `client_tool_search`, `hosted_video` and `client_video`, all default
to false. These opt-ins preserve existing configured providers' behavior when
omitted. A stateless Responses target accepts full-history input only: ID-based
continuation is rejected, not implemented by storing or reconstructing
conversations in the gateway.
Deferred tool loading and client tool search must be enabled only where the
selected model supports them, not merely where the service accepts and ignores
their fields.

Responses `hosted_video` explicitly declares the selected target's hosted video
input contract; `client_video` separately declares its client-executed video
contract. Neither flag implies the other, grants `video_input`, or infers support
from a model or provider name. Positive video capability, tool capability and
request admission remain separate requirements. These opt-ins do not add a
client tool loop, Files API or upload storage. Writers omit each flag when false,
preserving existing serialized compatibility and retained target encodings;
true survives retained target materialization and is bound to that target's
authority. Remove or disable routes that require an opt-in before downgrading
to a reader that does not understand it.

An explicitly annotated native target must also positively declare
`capabilities: [image_input]` before receiving known image content, including
images inside tool results. This applies to the selected wire's new native
settings: Chat `file_format: deepseek_flat` or prefix support, Messages unsigned
thinking or deferred loading, and Responses statelessness, client tool search,
hosted video or client video.
Missing `image_input` excludes that candidate before send; an eligible fallback
may still serve it. An unrelated wire's settings do not opt the selected wire
into this rule. Legacy unannotated configured providers retain their existing
non-exhaustive capability behavior. Opaque file IDs with unknown media type are
not image evidence; they retain their separate file capability and affinity
requirements. The same native opt-ins require positive `file_input` for those
unknown-media references; an `image_input` declaration alone cannot authorize
them.

The registry's [DeepSeek declarations](../registry/README.md#54-deepseek-native-generation-interfaces)
provide the three native bases and the Flash/Pro distinctions. Local endpoint
overrides remain authoritative and must preserve the declared wire contract.
Existing file-reference affinity is unchanged; these settings expose no Files
API endpoints or upload storage. Earlier configuration readers may ignore
unrecognized nested compatibility settings; successful parsing does not prove
that they preserve the required target semantics. To downgrade to a reader
without these settings, first remove or disable the affected routes rather than
dropping a required compatibility restriction.

Retained execution targets omit default compatibility to preserve existing
encodings and identities. Nondefault native compatibility is part of the
authenticated retained target and survives materialization; runtime candidate
changes cannot reuse that target's authority. Unknown fields, malformed or
noncanonical encodings, and ciphertext changed without fresh authentication
remain rejected. Acceptance uses the authenticated retained projection, not
re-resolution of a newer routing graph.

## Stateful orchestration

The optional closed `orchestrator` mapping configures the server-owned
[Responses orchestrator](../../behavior/gateway/orchestration.md). Omission
enables the transport with local tools disabled. State storage opens lazily
on an authorized orchestration request; ordinary native inference does not
create a state directory. The entire mapping is startup-only: changing an
effective setting requires restart and is rejected by every reload entry point.

The schema defines dispatch, agent and byte budgets. All counts must be positive;
model concurrency is at most 128 and snapshot capacity is at least 4096 bytes.
Budgets apply across stored continuations. Relative `state_dir` paths resolve
against the configuration directory. The directory must have a single process
owner and be outside any granted local-tool or ACP workspace. Native public
history starts a new request's task budgets.

An omitted/null `local_tools` grants no deployment-local tools. A configured
grant requires an absolute workspace. Read tools are the default; writing and
shell require explicit booleans, and shell additionally requires writing.
Exact `api_key_ids` grant authenticated callers. Unauthenticated local callers
require a loopback listener. Model prompts cannot widen these grants.

`experimental.acp` defaults false. `harnesses`, `agents` and `teams` default to
empty maps. `native` is a reserved built-in harness name. A configured harness
has `type: acp`, absolute `command` and `workspace`, optional `args`/`env`, an
exact `models` map from request/gateway model IDs to adapter model IDs, and
`allow_unmetered_inference` (default false). Both ACP and unmetered inference
must be explicitly enabled before a selected ACP team can run. There is no
remote URL, Sandbox or persistent-session setting. Only the reviewed
`@agentclientprotocol/codex-acp` version `2.17.0` with ACP v2 is supported.

Each named `agent` declares `harness` and optional `model`. A team declares
`root`, distinct `members`, `local` (default false) and `api_key_ids` (default
empty). Every referenced definition/harness must exist. Members require a
configured model. Root uses the request's actual model even when its definition
contains one. `bitrouter.team` selects the team. The current caller requires
the explicit synthetic-local or exact authenticated-key grant. Model-supplied
execution overrides are rejected. Member instances retain their definition
and stored Runs bind the team configuration fingerprint. Drift or revoked
grants stop continuation.

A team containing ACP requires storage for the whole Run. Omitted `store`
means true, and explicit false fails before process launch. Adapter inference is
unmetered, with unknown token usage. Prompts consume the dispatch budget but
do not prove gateway routing, internal call counts or spend. Tenant routes,
request access programs and keys with policy/spend/rate restrictions are not
eligible. Local stdio retains the operator process's privileges and provides
no process isolation. An unauthenticated harness-enabled deployment requires loopback.
Each Response owns its temporary sessions and closes/reaps them at its end.
Logical agent identity may outlive the session. This does not grant Native
workspace tools or import the retired BRO launcher configuration.

See the [user guide](../../../docs/orchestration.md) for YAML, exact capability
gates, storage-mode migration and the scope of retained authority.

## Tenancy and routing

The `TenancyConfig` and `ProviderModel` definitions in the
[generated schema](../../../dist/schema/bitrouter.config.schema.json)
define accepted fields. The [tenancy validator](../../../apps/bitrouter/src/config/tenancy.rs)
also checks deployment, bounds and references.

### Opt-in and startup ownership

Omitting `tenancy` or supplying an empty mapping preserves the disabled default.
Tenancy requires explicit enablement, authenticated inference, an enabled control
listener and an explicit `control:tenancy` operator credential. The supported
profile is one process with `gateway_state.mode: local`, exclusively owning
either a file-backed SQLite database on Unix or, with `db-postgres`, a PostgreSQL
database through one session-affine connection. PostgreSQL ownership uses a
database-scoped session advisory lock; losing that session fences dispatch until
restart. Transaction-pooling endpoints cannot retain this ownership.
These settings do not enable distributed tenant authority or distributed quotas.

The entire `tenancy` object is startup-only. A reload with changed effective
tenancy settings reports `restart_required` and MUST NOT publish those changes
into the running service. Editing a manifest or environment secret is not a
hot-reload protocol. Restart retains durable resources, revocations and execution
records; it does not erase them merely because a startup option is omitted.
The [tenant service guide](../../behavior/tenancy/README.md) describes
assembly, lifetime and storage ownership.

### File-configured catalog

`tenancy.catalog` exposes selected ordinary configured roots through one shared,
tenant-neutral graph. `pool_id` names its reserved operator pool; `routes` maps
public resource IDs to actual configured selectors. `profiles` maps exact
`provider/account/canonical-model` source IDs to the current
`AdmissionProfile` with `schema_version: 1`, explicit rate, health/group and
fallback rules. The generated schema defines its fields. Selected routing
Policies and request checks are not eligible static catalog roots.

This option requires enabled tenancy and its explicit wrapping key. Configuration
and startup own the graph; it is not published into tenant configurations or
managed resource rows. A retained DB resource in the same operator-pool
namespace fails startup before import. Generic tenant resources and independent
operator pools keep their existing authority and lifecycle rules. The entire
catalog is startup-only, including key and admission membership changes.
When a tenant has no active configuration, its native API lists and serves
catalog routes permitted by its current grants. Dispatch uses the configured
candidate order, admission profiles and attempt limit.

### Process capacity

`tenancy.capacity` contains startup-only operator resource budgets. Omission
preserves finite defaults; an empty nested mapping preserves that group's
defaults. Unknown fields, null numeric values, fractions, negative values,
arithmetic overflow and values outside the consumer's representable range are
rejected. These settings do not impose limits on the number of persisted tenants,
principals, bindings, credentials, resource revisions or retained history rows.

| Group | Default fields and units |
| --- | --- |
| `execution` | `instance_active: 128`, `tenant_active: 16`, `instance_queue: 256`, `tenant_queue: 32`, `queue_wait_ms: 5000` |
| `ingress` | `requests: 128`, `bytes: 67108864` |
| `management` | `queue: 16`, `safety_queue: 8`, `reads: 8` |
| `caches` | `execution_entries: 64`, `execution_bytes: 134217728`, `credential_entries: 256`, `credential_bytes: 8388608` |
| `authority_views` | `entries: 512`, `bytes: 67108864`, including publication staging headroom |
| `routing` | `entries: 2048`, `bytes: 67108864` |
| `receipts` | `high_water_bytes: 8589934592`, `admission_free_bytes: 805306368`, `maintenance_free_bytes: 268435456`, `unknown_instance: 1000`, `unknown_tenant: 100` |
| `transport` | `connections: 256`, `header_timeout_ms: 30000` |

Only execution queue counts accept zero, meaning no waiting. Other resource
counts, byte budgets and durations are positive. Tenant execution and unknown
budgets MUST NOT exceed their corresponding instance budgets. Admission free
space MUST exceed the maintenance reserve. Count/byte products and sums MUST be
checked before allocation or permit construction. Runtime implementation limits,
such as the semaphore's representable permit count, are checked explicitly;
there is no additional product ceiling on operator counts.

Runtime budgets and public per-object limits are independent. A request can only
narrow its host budget, and increasing host capacity cannot bypass the tenancy
API's configuration, body, attempt or evidence constraints. Increasing directory
size does not increase queues, active slots, connection pools or caches. Cache
and authority-view budgets retain live ownership until its actual consumers
finish; reducing a startup budget does not delete durable authority or evidence.
CPU, allocator overhead and transient codec storage are not interchangeable with
cache payload bytes; the implementation guide describes allocation ownership.

`authority_views.bytes` includes publication headroom: one third is available
for leased and optionally retained facts and two thirds for staged replacements
and construction overlap. The storage is allocated lazily; directory entries are
not preallocated. `authority_views.entries` bounds simultaneously retained views,
not stored identities. Pressure releases optional retention before refusing new
allocation; active leases keep their ownership. Routing send ownership derives from
`execution.instance_active`; there is no separate routing-in-flight setting.

With tenancy enabled, the local inference listener uses
`transport.connections` and `transport.header_timeout_ms`, with an aggregate
request/HTTP/2-stream budget of `ingress.requests` across connections. HTTP/1
connections can use keep-alive. Each request remains subject to its wire limit.

Tenant startup reads durable receipt policy quantities. Supported format upgrades
backfill them once, and source transactions maintain subsequent changes.
Explicit offline audit compares these quantities with the complete source history.

Receipt unknown budgets govern new admission. Retained obligations above a
lowered budget remain valid evidence and MUST NOT be deleted or treated as
corruption merely to meet that budget. Storage probes and maintenance reserves
remain independent admission conditions.

`receipts.high_water_bytes` bounds accounted live receipt bytes plus outstanding
completion reservations. It is not a database-file, retained-history or total
filesystem size cap. Archived history and retained OAuth storage have separate
accounting estimates. Relocation MUST NOT be credited as physical free space.
Free-space floors are checked against the actual database volume together with
outstanding write estimates; they cannot guarantee successful allocation on a
shared filesystem. The [storage guide](../../behavior/tenancy/README.md#receipt-archive-and-physical-storage)
describes ownership, maintenance and failure boundaries.

Changing effective capacity requires a restart under the same rules as the
rest of `tenancy`.

### Absence, nullability and admission limits

The optional import path, wrapping-key environment name and execution timeout accept omission or explicit null as
absence. Boolean, list and required numeric settings do not accept null in
place of their defaults. In particular, an omitted origin list is empty, and an
omitted weight is unknown, not zero. Unknown fields within `tenancy` are rejected.

Submission and stream-idle durations default to 60 and 120 seconds respectively;
an omitted or null total execution timeout imposes no total deadline. All
configured durations are integer seconds in 1–31,536,000: zero, negatives,
fractions, overflow and larger values are rejected, even where schema validation
alone would admit zero. Submission bounds upload and admission. The total
execution duration begins at capacity admission; idle duration independently
bounds a provider read or blocked output handoff and renews with progress.
Expiration does not authorize inference replay or imply that cleanup, rollback
or durable completion succeeded.

Startup-only `tenancy.ordered_attempt_limit` is an integer from 1 through 64
with default 8. It bounds explicit Executions targets and the number of funded,
authorized candidates selected for a native request to the file catalog. An
explicit target list above the limit is rejected before provider work. See the
[Executions contract](../executions/README.md#submit-and-return-native-output).

### Provisioning authority and retained settings

Import, wrapping-key configuration and nonempty origin lists require enabled
tenancy. Import additionally requires an
explicit wrapping-key environment name. The name identifies an operator-owned
environment variable containing a stable base64-encoded 32-byte key, not the
key itself; no replacement key is generated implicitly. A missing or wrong key
cannot reopen retained encrypted resources. Setting a different key value is
not an in-place re-encryption or migration procedure.

Resource import is privileged startup input, read before listeners open. A
relative import path is resolved against the process working directory, not the
configuration directory or a tenant-selected directory. Omitting it does not
delete imported revisions. Resource mutations and evidence use the
[Control API](../control/README.md#tenant-administration).

Origin approval is a bounded list of at most 256 unique exact HTTP(S) origins,
compared after origin normalization. It is not a URL-prefix or wildcard list:
userinfo, non-root paths, queries, fragments and duplicate normalized origins
are rejected. The empty default permits no tenant-authored route origin;
installation operators retain their explicit upstream authority. The operator
owns DNS and network reachability for approved origins. Approval is checked
when a route revision is provisioned. Removing an origin, including on restart,
does not invalidate a retained revision; withdrawal requires explicit resource
revocation. No compatibility fallback may widen this allowlist.

### Technical routing weights

Per-model `routing_weight` is an optional unsigned 64-bit integer used by the
tenant runtime for `routing.sort: cost`. Lower known weights sort first;
omission or null sorts after known weights, and equal or jointly missing values
preserve retained candidate order. Zero is a valid known weight. Writers MUST
preserve exact integers rather than round through floating-point values.
The weight has no currency, tariff, discount or payable-usage unit; published
prices do not provide its default. It orders only the already authorized
candidate set and cannot add an endpoint or grant credential use.

Changing configuration does not rewrite an immutable tenant route. Publish
and explicitly select a new resource/configuration revision for new weights.
The [tenant routing guide](../../behavior/tenancy/tenant-routing.md) describes
dispatch ordering, rate limits, health and fallback.

## Service policy source

Local files and managed requests use the [Policy contract](../policy/README.md).

## Persistent dataset selection

The [service store contract](../service-api/README.md#resource-and-evidence-migration-and-rollback)
selects the current tenant format independently of YAML and Policy
SemVer. Old datasets are refused even with Policy-free active heads. Validation
does not authorize migration or adding a current marker to old data. New data
locations/installation identity are explicit; failed opens never clear, rewrite
or replace old data. Binary rollback uses the old binary and its own consistent
data/configuration/key copy, never a downgraded new store.

## Compatibility cases

- Parse the ordinary local example and reject an unknown root key. Check nested
  openness against the corresponding schema rather than applying one rule to
  all objects. Missing values retain declared defaults and units.
- Reject unknown keys and duplicate mapping fields where the schema requires
  unique keys. Preserve source files on validation failure.
- Reject the retired shared process configuration before starting the service.
- Load Policy from the conventional file or an explicit path. Reject invalid
  references, unsupported versions and missing explicitly selected files.
- Verify exact route, unknown-family fallback and default. Compilation preserves
  active source; explicit stale CAS blocks publication.
- A document without tenancy settings leaves tenancy disabled. Omitted and null
  optional values retain their absence semantics; reject null required values,
  unknown tenancy keys and invalid timeout bounds, including schema-valid zero.
- Enabled tenancy rejects anonymous ingress, absent operator authority, shared
  mode, in-memory SQLite, unsupported database backends and non-Unix SQLite
  ownership. PostgreSQL requires `db-postgres` and a session-affine endpoint.
  Changed effective tenancy settings reject reload before publishing a candidate.
- Omitted capacity groups and partial nested mappings preserve the defaults of
  omitted fields. Reject null, negative and fractional numeric budgets, overflow,
  invalid tenant/instance relationships and nonrepresentable runtime permits.
  Zero execution queue counts disable waiting; zero active/byte budgets fail.
  Counts above the defaults are accepted when representation and relationships
  permit them. A lowered unknown budget preserves retained obligations.
- Empty origins deny tenant route provisioning. Normalized duplicates, paths
  and userinfo fail validation; origin comparison never expands wildcards or
  matches URL prefixes. Removing an approved origin leaves retained revisions
  intact until explicit revocation.
- `tenancy.secret_env` maps at most 256 environment variable names to
  `{origins: [...]}`, with 1 to 256 exact origins each, using the
  `resource_origins` origin rules. It requires enabled tenancy. Names follow the
  Control `secret_env` grammar and must not equal `wrapping_key_env` or a
  Control credential's `token_env`, ignoring ASCII case. Only listed
  variables can back operator-pool credentials, and only for routes to their
  listed origins. Core checks the current list before every send, so removing
  a name or an origin fails later sends without revoking revisions. Changing
  the list requires a restart.
- A valid restart preserves imported and managed resources when the import
  path is omitted. Retained encrypted resources fail
  closed with a missing or wrong wrapping key; restart does not generate one.
- Weights 0 and larger exact unsigned integers sort ascending, unknown weights
  sort last and ties retain order. Omitted/null weights never inherit prices.
  Verify exact ordering after restart.
- Reject old/unmarked/partially initialized/foreign/future stores and forged
  markers before authority or recovery writes. Preserve records, source bytes
  and provider counts. Current restart preserves receipts and cumulative budgets.

Project ID: `configuration`

Coverage: [Rust contract checks](../../../apps/bitrouter/src/config/schema.rs).

## Version compatibility

Beta.9 adds the optional top-level `orchestrator` mapping. A beta.8 reader
rejects that new key; remove the mapping before downgrade. Stored Responses
and local grants require the beta.9 implementation even when an earlier reader
can parse the remaining YAML. Do not replay new snapshots with an old binary;
keep the old binary, configuration and matching state together. Without the
mapping, ordinary native inference retains its previous behavior; explicit
stored or Multi-agent requests now select server-owned orchestration by default.

The orchestration revision adds closed `experimental`, `harnesses`, `agents`
and `teams` mappings. Existing Native-only configurations keep their execution
path. Earlier readers reject these new keys. Remove them before downgrade.
The new runtime no longer produces or accepts `enc_br_` whole-Run checkpoints.
Clients use complete supported public history while preserving genuine
`enc_msg_br_` messages. A stored parent cannot switch directly to `store:false`.
Keep binaries, client continuation formats, configuration and private state
matched. No silent snapshot conversion or durable ACP fallback is provided.

Beta.8 adds the optional tenancy mapping `secret_env` for operator-pool
credentials read from the Core environment. Omission keeps it empty, so no
credential can name a variable. Remove the key, and the environment credentials
and routes that depend on it, before starting a beta.7 binary, whose closed
reader rejects it.

Beta.7 adds the optional tenancy setting `progress_floor_secs` for streaming
Executions. Omission or null keeps the floor disabled. An integer from 1 through
31,536,000 sets the maximum seconds without native output. Beta.6 configurations
retain their behavior on beta.7. Remove the key before starting a beta.6
binary, whose closed reader rejects it.

Existing YAML uses its established unversioned entry point. Keep omitted-field behavior and reject unknown configuration keys at load. The generated schema annotation identifies this closed grammar. See the [shared compatibility rules](../README.md#compatibility-over-a-supported-major).
