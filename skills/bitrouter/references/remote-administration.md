# Remote router administration

Use `--context NAME` to select the router host before choosing an action.
BRO inference endpoints (`bro --endpoint`) do not select a control host or move agents.
The client needs only a named endpoint and its control-token environment variable.
Provider credentials, router config, and metering stay on the server.

## Inference concurrency

The gateway applies no default count limit to active executions, HTTP requests,
connections or WebSocket sessions. Storage, upload and session byte budgets still
apply. To bound execution at startup set `tenancy.capacity.execution.instance_active`
and optionally `tenant_active`. A managed configuration requires the
`limits.active_executions` key. Use `null` for no extra limit, a positive integer
for a finite limit, or zero to disable execution. Upgrade the gateway before
sending null to older installations. Explicit host limits still apply.

## Host credentials

Keep the listener on loopback behind an existing private tunnel or TLS proxy:

```yaml
control:
  enabled: true
  listen: 127.0.0.1:4358
  credentials:
    - id: observer
      token_env: ROUTER_OBSERVER_TOKEN
      scopes: [control:read]
    - id: operator
      token_env: ROUTER_OPERATOR_TOKEN
      scopes: [control:read, control:reload]
    - id: tenant-manager
      token_env: ROUTER_TENANCY_TOKEN
      scopes: [control:tenancy]
```

Set distinct bearer tokens of at least 32 bytes in the host environment before
starting the service. Config stores variable names, never token values. Changing
control credentials or listener configuration requires a daemon restart.

With no explicit credentials, `BITROUTER_CONTROL_TOKEN` remains the required
legacy credential and receives only `control:read`. With explicit entries,
only those entries authenticate; the legacy variable is not an extra credential.
Read authority includes host-wide spend, request metadata, and policy rules.
It is not a personal usage scope. Inference `server.skip_auth` has no effect.

`control:tenancy` is a separate installation-management grant. It does not imply
`control:read` or `control:reload`; use a dedicated credential when only tenant
management is needed. The optional `tenancy.enabled: true` service requires
authenticated ingress, this explicit operator grant and local gateway state.
Storage defaults to a literal SQLite file on Unix. With `db-postgres`, an
explicit PostgreSQL URL supports one owning process using a database-scoped
session advisory lock. Connect directly to PostgreSQL or through a session-affine
endpoint, since transaction or statement pooling cannot retain a session lock.
All tenancy transactions use that physical session. A slow reply only logs a
warning; an error or 15 seconds without a reply fences dispatch and the process
exits non-zero, so run it under a supervisor that restarts it. SQLite memory
databases and encoded paths are rejected. The host coding-task API is unavailable.
Set `tenancy.expected_installation_id` to require an existing installation before
schema changes or recovery. `tenancy.expected_wrapping_key_sha256` optionally
pins the lowercase hex SHA256 of the exact wrapping-key environment string.
A missing installation, identity mismatch or key mismatch refuses startup.
The PostgreSQL storage baseline is
`m20270101_000020_gateway_postgres_conversations`. Upgrading from
`m20261222_000018_gateway_postgres_files` adds the table for stored
conversations, which tenancy does not use. Upgrading from
`m20261220_000016_gateway_postgres_execution_outputs` also adds managed-file tables;
the `m20261209_000014_gateway_postgres_reasoning_provenance` predecessor also
gains retained execution-output storage. Supported older execution and capacity
formats additionally gain the missing named-execution and reasoning-provenance
indexes. Each upgrade installs the current schema and advances its ledger marker
in the same transaction. Managed-file tables are installed even when the
[Files service](files.md) is disabled.
The recognized `m20261124_000008_gateway_postgres` predecessor upgrades atomically
under the owning session, verifying receipt sources and backfilling admission
accounting once. Preserve a consistent backup before upgrading; an older binary
cannot open the upgraded store. The generic `m20261118_000007_gateway_server`
and `m20261124_000009_gateway_server_capacity` formats are refused before writes;
retain that database and its original binary, and initialize the current format
in a separate empty database before moving data. Enabling or disabling tenancy requires restart. Once provisioned,
the store cannot be reopened by ordinary local database commands with tenancy
disabled; use protected HTTP administration. Read-only host reports remain
available. Stop all old writers before first enabling tenancy, especially older
binaries that predate ownership leases. Current writable pools retain a shared
file lease, and the authority owner requires an exclusive lease until its
transactions and connections have settled. `mode=rw` never creates a missing
database.

Tenancy operator credential IDs are limited to 119 bytes. Their stable principal
ID is exactly `operator.<configured ID>`; use
`PrincipalId::for_control_credential` to derive the management owner for binding
updates. Token rotation preserves this identity; renaming the configured ID
changes it. Ordinary principals cannot use the reserved `operator.` prefix.

Execution lifetime is configured by the host at startup. This tenancy fragment
requires the control configuration above and `server.skip_auth: false`:

```yaml
tenancy:
  enabled: true
  ordered_attempt_limit: 8
  submission_timeout_secs: 60
  execution_timeout_secs: null
  stream_idle_timeout_secs: 120
  progress_floor_secs: null
  upstream_websocket: false
  resource_origins: []
  egress_private_hosts: []
```

Configuration beta.7 accepts `progress_floor_secs` from 1 to 31,536,000 seconds.
Omission or `null` disables it. For example, `300` fails a caller-addressed
stream as an upstream stall after 300 seconds without native output. SSE
keepalives do not count as output. Remove this key before using a beta.6 binary.

`upstream_websocket: true` lets turns of a Responses WebSocket session also use
WebSocket mode upstream, for `openai` and for models that set
`compatibility: {responses: {websocket: true}}`. It speeds up long tool loops.
Receipts, revocation and egress rules are unchanged, except that a WebSocket
attempt has no `observed_http_status`. `capacity.sessions` limits these
connections (`tenant_upstream_connections: 32`,
`instance_upstream_connections: 256`); at a limit, turns use HTTP.

`tenancy.capacity` selects finite process budgets independently of stored tenant
and key counts. Omission preserves the lightweight defaults. For example, a
single-instance operator can select an active execution budget without changing
cache or upload bytes:

```yaml
tenancy:
  enabled: true
  capacity:
    execution:
      instance_active: 512
      tenant_active: 32
      instance_queue: 1024
      tenant_queue: 64
```

This requires the same authenticated control and exclusive ownership profile as
other tenancy settings. Increasing a budget does not override a request's
permissions or public protocol limits. Queues may be zero to disable waiting;
other counts and bytes must be positive. Capacity changes require restart.
Choose budgets using the deployment's measured memory, disk and latency, and
keep explicit room for maintenance. See the canonical configuration specification
for all fields and the distinction between runtime and retained directory size.

Authority-view memory is allocated lazily: one third of its byte budget holds
leased and optionally retained facts and two thirds cover publication staging.
Directory entries are not preallocated. Pressure releases optional retention
before refusing allocation; active leases keep their ownership. Raising directory counts
does not enlarge caches, queues or connection pools. Retained unknown obligations
remain valid when admission budgets are lowered; new work must fit the new
budgets. There is no fixed tenant/key-count ceiling. The
[process-capacity contract](../../../specs/protocol/configuration/README.md#process-capacity)
lists defaults and machine/budget validation rules; public request limits still
apply when host budgets are raised.

`receipts.high_water_bytes` covers live receipt accounting and pending completion
reservations, not all retained history or the SQLite file. Eligible terminal
payloads move to the database's internal archive while IDs and authorized reads
remain available. Unknown obligations and live owners cannot be archived away.
History/OAuth byte estimates and actual volume free space are separate facts;
archive compression does not prove space was returned to the filesystem.
Monitor real disk/WAL growth and maintain headroom: other filesystem users and
SQLite write amplification can still cause ENOSPC after an admission probe.

Normal tenant startup checks the installation header, key epoch, schema and
durable admission accounting, then recovers unfinished dispatch intents before
serving. Request reads authenticate the selected authority and resources.
Offline restore authenticates retained history. Supported format upgrades verify
receipt accounting sources before their initial backfill. Keep a matching binary and consistent stopped-writer
backup of the database and its external credentials for rollback.

Submission bounds upload and admission, not the lifetime of an admitted stream.
Submit the original request directly with `PUT /v1beta/executions/{id}`.
Core checks compatibility before claiming the ID or sending to the provider. To
retain native-only routing on an installation upgrading to Executions beta.4,
publish the configuration with `protocol_policy: {"mode":"same_protocol"}`.
An omitted policy allows any supported, representable protocol pair. See the
[routing policy and wire contract](../../../specs/protocol/executions/protocol-conversion.md).

For bounded output recovery, opt in on the first PUT with
`bitrouter-retain-output: execution-output-ndjson-v1`. Read `/output` on the same
execution within 15 minutes and verify its execution ID and checksum. The SDK
offers `put_execution_retained` and `execution_output`. The complete caller-format
log supports all three protocols and compatible conversions, independently of
the original subscriber; absent output never authorizes a second execution.
Converted JSON and SSE use the submitted model name, not an internal selector.
Native same-protocol output is unchanged; historical logs keep their original bytes.
Converted buffered Responses receive missing output item IDs, message status and
text annotations before publication and retention; existing native fields stay intact.
See the [retention contract](../../../specs/protocol/executions/README.md#retained-caller-format-output).

`ordered_attempt_limit` bounds explicit Executions target lists to 1–64 candidates
(default 8). Hosts serving longer reviewed fallback chains can opt into 64;
ordinary submissions keep their eight-attempt bound. This work budget does
not limit the number of tenants or retained routes. An oversized selection is
rejected before dispatch rather than truncated.

Profiled targets use the retained admission profile. Installation authority
provisions profiles and routes through the resource API. Profiles define
rate and health rules, and zero RPM explicitly denies admission. A profiled
route protects its key across retained revisions. For shared health, use an
explicit `health_group_id` on eligible members. Group rules and membership are
immutable. Read the capabilities endpoint before provisioning and consult the
[Control resource contract](../../../specs/protocol/control/README.md#tenant-administration)
for exact fields and semantics.

The current SQLite tenant baseline uses a format-6 authority header and a
persistent admission index. Publication and import record the index witnesses
with the resource revisions. Startup authenticates all retained definitions
and checks their witnesses through read-only validation before readiness. A
missing or inconsistent witness prevents startup.

Use `observe_rate_group_id` only for an explicit same-owner read-only association.
It can expose a measured shared count while `rate:null` remains uncharged;
absence is unavailable, never an assumed zero. Read observations through `POST /v1beta/control/diagnostics/admission-profiles`
and retain the instance identity with the sample.
The optional execution total starts at admission; `null` or omission permits
ongoing active work. The idle setting bounds each provider read and blocked
output delivery, preventing silent upstreams or unread response bodies from
indefinitely retaining reservations. These lifetime durations are positive integer seconds
up to 31,536,000. Preparation callbacks follow the execution's optional total;
per-part callbacks use the idle budget and storage keeps its shorter limits.
A disconnected preparation waiter cancels its owned call. Receipt settlement
has a fixed 30-second budget; cancellation/shutdown has a separate 30-second
producer-join budget so unread output does not spend cleanup time in advance.
Repeated cancellation does not renew either budget. Late confirmed joins can
release capacity, but genuine cleanup failure keeps admission fenced. Unknown
effects remain unknown and inference is never replayed. Successful delivery
still waits for durable receipt acknowledgement.

With exclusive startup custody, the gateway settles retained ordered intents as
unknown before dispatch becomes available. An interrupted startup leaves
uncommitted intents for the next startup. Committed receipts keep their
execution identities.

`resource_origins` defaults to empty, which keeps tenant-managed route
provisioning disabled. Installation operators remain trusted. An enabled host
may list up to 256 distinct HTTP(S) origins (for example,
`https://api.example.com`); a trailing slash is accepted. Userinfo, paths,
queries, fragments and duplicate normalized origins are rejected. This is a
host-controlled allowlist, not a field in a tenant draft.

To keep operator provider keys out of every Control client, list them in
`tenancy.secret_env`, each with the exact origins its value may reach. Merge
this fragment into the enabled tenancy configuration described above; it also
requires `server.skip_auth: false` and the explicit `control:tenancy` credential:

```yaml
tenancy:
  secret_env:
    ANTHROPIC_API_KEY:
      origins: ["https://api.anthropic.com"]
```

An installation administrator then writes a pool upstream credential with
`"secret_env": "ANTHROPIC_API_KEY"` in place of `"secret"`
(`PUT /v1beta/control/pools/{pool}/upstream-credentials/{id}`) and binds its
revision in pool routes as usual. Core reads the variable on each send and
returns neither the name nor the value in any read. To rotate, change the
variable and restart; the revision stays valid. Tenant credentials, unlisted
names and routes to unlisted origins are refused, and a missing variable fails
the execution before any send.

Tenant-managed upstream requests may reach only public addresses: every DNS
answer must be public, IP literals are checked before sending, and redirects
and environment proxies are not used. The operator's provider and account
`api_base`s, `resource_origins` and `secret_env` origins stay reachable on
their exact origin, even when private. `egress_private_hosts` lists up to 256
further hostnames or IP addresses that tenant-managed requests may reach on any
port, for example an on-premises inference server. Local mode is unaffected.

`tenancy.resource_import` optionally imports an operator JSON resource manifest
at startup; relative paths use the server process working directory. Set
`tenancy.wrapping_key_env` to an environment variable holding a stable base64
32-byte key. Import requires that key, and retained resources require the same
key on later restarts even after removing the import path. These settings are
restart-only. Never treat a replacement key as automatic rotation. The importer
accepts explicit route/policy definitions, static API-key credential slots,
operator-pool `environment_credential` slots under the same `tenancy.secret_env`
rules, and explicit Claude Code OAuth seeds pinned to the known Anthropic registration
under the [owned OAuth profile](../../../specs/behavior/tenancy/tenancy-auxiliary.md).
Ambient credential backends and native request checks remain unsupported. Definitions
are retained as authenticated ciphertext, and a changed definition requires a
new qualified resource revision. Importing resources does not grant tenant access
or activate a configuration. Never put resource-import definitions or secret key
values into a tenant draft; drafts contain resource references only.

Use `bitrouter_sdk::control::ControlClient` or the `bitrouter tenancy` CLI
for tenant administration. Discover the installation ID at
`GET /v1beta/control/capabilities`. Attach it as `Bitrouter-Installation-Id`
to tenant resource reads and writes. Recover a write using
`GET /v1beta/control/operations/{operation_id}` with the original installation
header and current authority. Issued access credentials return their secret once.

Native inference uses the tenant's active configuration and the issued
tenant credential through the ordinary generation endpoints. The control
credential is scoped to management. For revision-pinned inference, publish a
deployment with Control and pass the returned references as `routing.targets`
to `PUT /v1beta/executions/{execution_id}`. Use the route ID as the native
`model` and the tenant execution credential as the Bearer token.
See [Control deployment publication](../../../specs/protocol/control/README.md#deployments).

For opted-in native streaming Responses, add
`Bitrouter-Retain-Output: responses-ndjson-v1` on the original execution PUT.
Read the successful result from `GET /v1beta/executions/{execution_id}/output`
with execution read and submit permissions. Verify its ID and SHA-256.
See [retained output](../../../specs/protocol/executions/README.md#retained-responses-output)
for retention, size and failure handling.

## File-configured catalog

For an installation-wide static catalog, set `tenancy.catalog.pool_id`, map
public route IDs to actual configured selectors in `routes`, and declare each
exact `provider/account/canonical-model` membership in `profiles`. Profiles use
the current `AdmissionProfile` schema version 1, including explicit nullable
rate, health and health-group fields and the fallback rule. Tenancy, control
authority and a stable wrapping key must already be configured.

The file owns this operator-pool namespace. Startup rejects retained DB
resources in that pool before import; public management cannot create, rotate,
import or revoke its entries. Independent generic resource pools and tenant
CaC keep their existing permissions and lifecycle. Catalog changes require
restart, and no tenant configuration or activation is published automatically.

## Tenant configuration commands

Create a dedicated named context using the selected installation operator or
tenant credential's environment variable. A tenancy-only operator token does not
need `control:read` for these commands. Each remote command can instead take an
explicit `--endpoint URL --token-env NAME` pair. Targets cannot be mixed, and
there is no `--context local` or implicit local discovery.

```console
bitrouter context add resource-admin --endpoint https://router.example/v1beta/control --token-env RESOURCE_ADMIN_TOKEN
bitrouter --context resource-admin tenancy capabilities
bitrouter tenancy configuration validate --input draft.json
bitrouter --context resource-admin tenancy configuration apply --tenant tenant-a --input draft.json
bitrouter --context resource-admin tenancy configuration read --installation-id install-a --tenant tenant-a --revision config-r1
bitrouter --context resource-admin tenancy configuration active --installation-id install-a --tenant tenant-a
bitrouter --context resource-admin tenancy configuration activate --tenant tenant-a --input activation.json
bitrouter --context resource-admin tenancy operation --installation-id install-a --operation-id prepare-1
```

`draft.json` must be the complete `ConfigurationPut` request: a caller-chosen
stable `operation_id`, actual `installation_id`, observed
`expected_authority_revision`, and typed `document`. The same file is used for
local validation and apply. `activation.json` is a complete `Activation` request
with a separate stable operation ID, installation, observed authority revision,
`expected_active_revision`, and retained target `revision_id`. The active CAS
field is required even when its value is `null`. Resource definitions must
already be provisioned; apply sends references and framework settings only.

Validation is explicitly local shape/bounds checking. It reads no context or
credential and cannot confirm authorization, resource existence, compilation,
CAS, or dispatch readiness. Files are literal JSON, bounded to 2 MiB with a
1 MiB configuration limit. They do not expand environment variables. Apply
prepares a revision; activation is always explicit. Active-pointer reads require
tenant-wide resource.read or installation-operator authority.

The adapter performs one SDK request per remote action, without a host-read
handshake, automatic retry, identity generation, or CAS substitution. After an
uncertain mutation, query its original installation/operation using the same
principal and current read authority. Lookup absence is not proof of rollback.
When an applied configuration operation returns its retained revision, explicitly
read that revision. Never create a replacement operation ID just to resolve a
lost response. Non-applied operation reports exit nonzero but retain their single
JSON result; `--human` provides the corresponding human view.

Discovery reports this caller's management capabilities and installation ID.
It does not grant inference authority. Use an issued tenant execution credential
and an authorized active configuration or explicit deployment targets for inference.

## Client context

Set the selected token in the client's environment, then save its variable name:

```console
bitrouter context add workstation \
  --endpoint https://router.example/v1beta/control \
  --token-env WORKSTATION_CONTROL_TOKEN
bitrouter --context workstation status
bitrouter --context workstation models
```

Plain HTTP is accepted only for a loopback URL, such as an SSH port-forward.
Redirects are rejected. Do not combine a remote context with local `--config`
or `--socket`. Authentication, capability, and transport errors never fall back
to the client's router configuration or database.

Capabilities determine what the selected server can answer. The client requires
the supported `control/1.0.0-beta.3` discovery version and validates action shapes;
an older unversioned Control server requires a matching client or a server upgrade.
Upgrading a client does not enable actions the server does not advertise. Remote ACP and native harness execution remain
unavailable. Agent checks, MCP diagnostics, login, config editing, and service
start/stop/restart continue to require host-local execution.

## Inspect the host

```console
bitrouter --context workstation providers list
bitrouter --context workstation observe status
bitrouter --context workstation agents list
bitrouter --context workstation policy status
bitrouter --context workstation policy show production --view active
bitrouter --context workstation policy status --view disk
bitrouter --context workstation requests --limit 50 --provider openai \
  --since 2026-09-07T00:00:00Z --until 2026-09-08T00:00:00Z
```

Policy reads default to `active` for every target. Select `--disk` or
`--view disk` explicitly for host files waiting to be applied. `show` returns
the complete resubmittable document in `source`; `source_digest`, view,
availability and router bindings remain separate report metadata. Agent listing is a passive
catalog read. BRO launches adapters locally.

Request intervals require both RFC3339 bounds, span at most seven days, and use
an inclusive start and exclusive end. Limits are 1–500 rows. Summary filters
apply before the row limit; `truncated` describes omitted matching rows. Metering
availability distinguishes missing storage from an available empty report.
Rate counters remain host-wide and report that scope explicitly.

## Reload and recover

Prepare configuration using the host's existing deployment workflow, inspect
its disk policy, then use a credential with `control:reload`:

```console
bitrouter --context workstation reload
bitrouter --context workstation operations show REQUEST_UUID --instance BOOT_UUID
```

Reload reads only server-owned files and does not forward client environment
values. Preparation has a 60-second deadline; a live commit is never interrupted
to meet a client timeout. Listener, credentials, and other startup-only changes return explicit
restart-required fields before applying any change. Each result identifies the
participants that applied, failed, remained unchanged, or were not attempted.
A partially applied result is not a rollback; inspect the active policy and
runtime state before deciding the next host-side change.

The client submits one operation and waits up to 30 seconds for its result. If
it reports `running` or loses the connection, retain the request and boot IDs
and query `operations show`; never blindly issue another reload. The daemon
continues an admitted operation after HTTP disconnect. Lookup requires the same
credential, and results remain in memory for at least 24 hours after completion,
with a maximum of 1,024 retained operations. A restart or expired/missing result
means the outcome is unknown, not that the earlier reload did not happen.

## Update the host

On the service host, use `bitrouter update` to install the new executable.
Then run `bitrouter restart` or use the owning service manager for a foreground
gateway. Shutdown drains in-flight requests before the replacement
starts. Inspect the running version or the server's reported artifact after
restart.

## Saved versus running configuration

`status.config_state` is computed by the target daemon, including independently
loaded model-policy source and access-policy evidence. Missing/invalid files, unknown
older-daemon capabilities, partial reloads, and restart-only changes are explicit;
clients never substitute local config or credentials. Local IPC, SIGHUP, and
remote reload now share startup-field rejection rules. Read `running` and the
safe changed-field categories before choosing reload or restart; file writes
alone do not establish activation.
