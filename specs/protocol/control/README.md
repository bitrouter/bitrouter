# Control HTTP API

Status: **proposed, `control/1.0.0-beta.4`**.

Control is the authenticated management interface of a BitRouter installation.
It uses a separate listener and explicit management credentials. Inference and
execution requests use the inference listener. The URL prefix is
`/v1beta/control`. The contract version is independent of the server build,
process instance, configuration generation, and individual resource revisions.

Beta.4 removes the `agents_list` action, its `/diagnostics/agents` route and the
agents report. The gateway has no agent configuration to report. BRO owns agent
inventory through `bro acp list`. Other actions keep their shapes. Discovery
requires an exact version, so upgrade control clients and the server together.
A beta.3 client refuses a beta.4 server, and a beta.4 client refuses a beta.3
server. Stored credentials and grants do not change.

Beta.3 extends the closed tenant credential permission grammar with
`files.read` and `files.write`. Old beta.2 requests/discovery are not accepted
as beta.3. Upgrade consumers with the server after draining active operations.
Stored credentials retain exactly their previous permissions; none gain Files
access implicitly. See [tenant Files](../service-api/README.md#managed-files).

## Host management

The following paths are relative to `/v1beta/control`. The listener accepts a
Bearer credential. `control:read` grants host inspection. Reload and lookup of
reload operations require both `control:read` and `control:reload`. Responses
carry `Cache-Control: no-store`.

| Method | Path | Result |
| --- | --- | --- |
| GET | `/capabilities` | Caller-scoped action descriptors, resources, limits and server identity |
| GET | `/status` | Host status and routing summary |
| GET | `/diagnostics/configuration` | Live configuration state and reload generation |
| GET | `/diagnostics/models`, `/diagnostics/providers`, `/diagnostics/requests`, `/diagnostics/telemetry` | Typed diagnostic reports |
| GET | `/diagnostics/policies/status`, `/diagnostics/policies/show` | Policy inventory or named policy report |
| POST | `/diagnostics/route-preview` | Read-only route preview |
| POST | `/reload` | Submit a guarded host reload |
| GET | `/operations/{request_id}?instance={instance}` | Read a reload result within the original credential and process scope |

Discovery returns `spec_version: "control/1.0.0-beta.4"`. Clients MUST reject
discovery with a missing or unsupported version before dispatching a control
action. An action descriptor supplies its HTTP method, absolute path, input/output
JSON schemas and required scope. Its integer version identifies the installed
shape of that action. The SDK checks the shape before dispatch. Discovery never
selects an alternate action decoder. A descriptor is informative. The server rechecks the current
scope on every request. Availability also depends on whether the host has the
corresponding administration or reload service. When tenant management is
available to the authenticated credential, discovery includes its persistent
installation ID and whether upstream credential provisioning is configured.
A tenant credential receives only the tenancy capability and cannot inspect
host state. Installation managers may discover and manage tenancy with the
`control:tenancy` grant alone.

## Reload

The request body carries a caller-generated UUID `request_id`, the
`expected_server_instance_id`, and the `expected_generation` observed on the
same server. The running server reloads its own saved configuration. An
identical submission by the same credential returns the existing operation.
An incompatible replay is a conflict. A running operation returns 202. A
completed operation returns 200. The possible statuses are `running`,
`succeeded`, `failed`, `partially_applied` and `unknown`. An acknowledged
operation may have different outcomes for different subsystems.

```json
{
  "request_id": "7b2bb8ba-d421-4cff-ab0a-a9e311e3f834",
  "expected_server_instance_id": "81ba8ac5-d17b-4b41-8fca-1d30e8802a46",
  "expected_generation": 12
}
```

When a reply is lost, use the original operation ID, instance and credential.
An absent result after process replacement or retention expiry leaves the
outcome unknown. A lost connection does not roll back accepted work. Operation
results are boot-local. The discovery limits describe the available retention
duration and capacity. Follow a relative lookup URL only on the same origin.

## Errors

JSON errors use this envelope.

```json
{
  "spec_version": "control/1.0.0-beta.4",
  "error": {
    "code": "scope_denied",
    "message": "required control scope is not granted"
  }
}
```

Consumers use the HTTP status and stable error code, and treat unknown codes
as failures. The message is diagnostic. It must not contain credential
material. A credential without the required grant receives 403. Malformed
requests receive 400 or an applicable HTTP request-format status. A stale
instance or generation receives 409. Expired reload results receive 410.

## Host action descriptors

| Descriptor ID | Version | Required scope |
| --- | --- | --- |
| `status` | 1 | `control:read` |
| `list_models` | 2 | `control:read` |
| `route` | 2 | `control:read` |
| `requests` | 1 | `control:read` |
| `providers_list` | 1 | `control:read` |
| `observe_status` | 1 | `control:read` |
| `policy_status` | 2 | `control:read` |
| `policy_show` | 2 | `control:read` |
| `reload` | 2 | `control:reload` |

`PolicyReport` includes `view`, `availability`, nullable `source_digest`,
`policies`, router-to-literal-name `bindings` and nullable typed
`source: policy::Document`. Show validates a supplied selected name and
returns the complete resubmittable document. The digest covers that whole
source. Active is the default view and disk must be requested explicitly.
Unavailable source fails without substitution. The associated tenant API
reads `status`, `document` and the literal `name` for an exact resource
reference.

## Upstream credential revisions

| Method | Path | Result |
| --- | --- | --- |
| PUT | `/tenants/{tenant_id}/upstream-credentials/{credential_id}` | Create or rotate the managed head |
| GET | `/tenants/{tenant_id}/upstream-credentials/{credential_id}` | Read the current managed head |
| GET | `/tenants/{tenant_id}/upstream-credentials/{credential_id}/revisions/{revision_id}` | Read nonsecret status for one immutable revision |
| DELETE | `/tenants/{tenant_id}/upstream-credentials/{credential_id}/revisions/{revision_id}` | Revoke the named revision for subsequent sends |

These paths are relative to `/v1beta/control`. Each request requires the
`Bitrouter-Installation-Id` header. Writes also carry the installation, the
exact `spec_version` and a caller-generated `operation_id` in the JSON body.
PUT carries a required nullable `expected_revision` and exactly one source:
a write-only `secret`, or `secret_env`, the name of an environment variable of
the Core process. DELETE compares `expected_authority_revision`.
Replay uses the original authenticated identity and identical input. The
service assigns an immutable revision and preserves prior revisions until
explicitly revoked. Status reports and operation results omit the secret.

### Environment-sourced pool credentials

Only an operator pool can hold a `secret_env` credential. A tenant-owned write
with `secret_env` fails with 400 `invalid_request`, even when the variable is
allowed, because a tenant must never name a variable of the Core process.
A name matches `^[A-Za-z_][A-Za-z0-9_]{0,127}$`. Sending both sources, neither
one, or a null source is also 400 `invalid_request`.

```json
{
  "spec_version": "control/1.0.0-beta.4",
  "installation_id": "inst-1",
  "operation_id": "platform-anthropic-1",
  "expected_revision": null,
  "secret_env": "ANTHROPIC_API_KEY"
}
```

The operator lists the allowed variables in `tenancy.secret_env`, each with
the exact HTTP(S) origins its value may reach. This is a fragment of an enabled
tenant host configuration, which also requires authenticated inference and an
enabled Control listener with an explicit `control:tenancy` credential:

```yaml
tenancy:
  secret_env:
    ANTHROPIC_API_KEY:
      origins: ["https://api.anthropic.com"]
```

A write naming any other variable fails with 403 `forbidden`. A route binds
the credential's exact revision through `credentials`, like a stored
credential. A route write that binds it to a target whose `api_base` origin is
not listed for that variable also fails with 403 `forbidden`, whoever writes the
route. A Control client can therefore choose which allowed key a route uses,
but not where that key is sent. A privileged resource import follows the same
two rules.

Core retains only the variable name. The revision and its content digest cover
the name, not the value. Control reads return neither the name nor the value.
Core reads the variable when an execution needs the key and never keeps the
value in its shared credential cache or beyond that execution. To rotate a key,
change the variable and restart Core: the credential revision
stays the same, so routes and deployments that pin it need no change. To point
the credential at another variable, write a new revision with
`expected_revision`.

Before each send, Core checks the variable against the current
`tenancy.secret_env` and the target's origin, then reads it. If the variable is
no longer allowed for that origin, or is missing, empty or not UTF-8, Core
refuses the execution with `capability_mismatch` before that send, as for any
other credential it cannot use, so it never makes an unauthenticated upstream
request. Later fallback candidates are not tried. A named execution settles as
`failed` with `failure.class` `platform_fault` and a null `attempt_id`: an
operator configuration fault, not an upstream one.

Recover a tenant write from `GET /operations/{operation_id}` with the
installation header and original caller identity. The header selects an
installation-owned operation, so omit the reload-specific `instance` query.
Read and write responses carry `spec_version` and a typed `result`. Errors use the Control
error envelope and may include an authorized `operation_id`.

## Tenant administration

Tenant paths use the same protected listener. Discovery uses the installation
administrator's `control:tenancy` scope or a live tenant credential. Send the
installation ID from discovery in `Bitrouter-Installation-Id` on every tenant
resource request. The installation ID in a write must address the same store.
Tenant credentials are additionally checked against current principal, binding,
permission, resource scope and expiry.

The following paths are relative to `/v1beta/control`.
Except for upstream credential writes and exact resource revocation, tenant
writes use `{"spec_version":"control/1.0.0-beta.4","input":{...}}`. The
[wire schema](wire.schema.json) defines the envelopes and upstream credential
commands. Command inputs retain the immutable identity and comparison fields
in their underlying [tenancy DTOs](../../../crates/bitrouter-ai/src/tenancy).
Successful tenant responses use the versioned `result` envelope.

| Method | Path | Result |
| --- | --- | --- |
| GET | `/directory` | Installation-admin directory ordered by the stable entry key |
| GET | `/tenants/{tenant_id}/upstream-credentials`, `/tenants/{tenant_id}/routes`, `/tenants/{tenant_id}/policies`, `/tenants/{tenant_id}/admission-profiles` | Installation-admin page of managed heads |
| GET, PUT | `/tenants/{tenant_id}`, `/principals/{principal_id}` | Installation-admin identity read or lifecycle update |
| GET, PUT | `/tenants/{tenant_id}/bindings/{binding_id}` | Read or update a binding. Point reads require installation authority |
| DELETE | `/tenants/{tenant_id}/bindings/{binding_id}/management` | Release the managed writing authority on the observed binding revision |
| POST | `/tenants/{tenant_id}/access-credentials` | Issue against one binding, rotate its credential, or issue an installation-admin audit credential |
| GET, DELETE | `/tenants/{tenant_id}/access-credentials/{credential_id}` | Read nonsecret state or revoke the observed credential |
| PUT | `/tenants/{tenant_id}/deployments/{route_id}` | Publish an immutable configuration for an exact route and one native protocol |
| GET, PUT | `/tenants/{tenant_id}/routes/{id}`, `/tenants/{tenant_id}/policies/{id}`, `/tenants/{tenant_id}/admission-profiles/{id}` | Read the managed head or publish a conditional revision |
| GET, DELETE | Append `/revisions/{revision_id}` to a route, policy or profile path | Read one immutable revision or revoke its future use. The exact policy read includes its source document |
| POST, GET | POST `/tenants/{tenant_id}/configurations`, GET `/tenants/{tenant_id}/configurations/{revision_id}` | Draft or read an immutable configuration |
| GET, PUT | `/tenants/{tenant_id}/active-configuration` | Read or conditionally activate the tenant configuration |
| POST | `/diagnostics/admission-profiles` | Installation-admin observation of exact profile references, with the tenant request envelope, no operation ID and no capacity reservation |
| GET | `/operations/{operation_id}` | Recover a tenant operation with `Bitrouter-Installation-Id` and the original authenticated principal |

The same upstream-credential, route, policy and admission-profile collection
paths are available under `/pools/{pool_id}` for installation administrators.
A pool is a namespace of resources which may be delegated to tenants through
their bindings. Pool writes work independently of any one tenant lifecycle.
The reserved file-catalog pool serves its current route, credential and
admission-profile references through the same read endpoints. Installation
administrators can use their resource keys when creating bindings and access
credentials. Updates to this pool require editing the configuration and
restarting the process. Restart a file-pool inventory walk after a restart.
Pool resources can depend on exact pool resources. A pool publication rejects
dependencies owned by individual tenants.

Use `?limit=100` to start a directory walk. If a response includes `next_after`,
send it as `after` with the same `authority_revision`. A changed authority
revision returns a conflict and requires restarting the walk. Resource pages
use the same query fields. When policies and admission profiles share storage,
a page can contain fewer entries than its scan limit. Follow `next_after`
until it is null. The default resource scan limit is 32 and the maximum is 100.

Newly signed
access credentials disclose their secret on the first successful response.
Their request input uses `{"kind":"bound","credential":{...}}` or
`{"kind":"audit_reader","credential":{...}}`. An audit reader's optional
`recovery` member, `false` by default, also lets it fence the principal's
executions (see [Executions](../executions/README.md)). Operation recovery
includes the outcome and cannot reproduce the secret.

A tenant operation is durable across process restarts for 30 days. Recovery
returns `result.operation` and, for a successful deployment, the original
`result.deployment`. The durable operation binds the canonical command and
original principal. A conflicting replay returns `operation_conflict`.
Clients query the original operation after losing a response. An expired or
unavailable result is insufficient evidence to retry under a new ID.

## Deployments

Publish the upstream credential and route first. A route pins exact credential
revisions. The deployment write uses `input.configuration`, a configuration
draft with that exact route and expected authority revision, and
`input.protocol`, one of `chat_completions`, `messages` or `responses`.
The route ID must match the URL. The published configuration has one route,
a null configuration policy and Eval publication disabled. Profiling and
routing rules come from the retained route. Publication persists the
configuration and opaque target references in one authority transaction.

The optional `input.configuration.document.protocol_policy` caps the directed
protocol pairs a caller may use with the published revision. Omission permits
all compatible generation protocols. The policy and route are immutable.
The [Executions policy](../executions/protocol-conversion.md#routing-policy)
defines the three modes and how a caller can narrow them.

A configuration's `generation_defaults` is required and nullable, like
`policy`. An object `{max_output_tokens, temperature}` fills only the output
limit and temperature that a request omits; explicit request values win.
`null` means Core supplies neither: an omitted value stays omitted, and the
provider applies its own protocol default. One exception: the Messages
protocol requires `max_tokens`, so a request that reaches a Messages provider
without an output limit is sent with `max_tokens: 4096`, Core's protocol
fallback. Temperature stays omitted there too. A deployment that forwards a
caller's native body exactly, such as Executions targets for a service that
merges its own presets, publishes `"generation_defaults": null`. The choice is
part of the immutable configuration revision. Existing revisions keep their
object and its bytes. A reader of configuration revisions must accept `null`.

The result's `candidates` lists, at the same position as each reference, the
candidate it names. A candidate has these fields:

- `candidate_index`: the ordinal in the route's protocol root, equal to the
  reference's ordinal.
- `target`: `provider_id`, the upstream `model_id`, the opaque configured
  `account_id`, the opaque upstream `credential_id` and the exact
  `credential_version`.
- `credential`: the retained upstream credential reference with its revision.
- `admission_profile`: the pinned profile reference when the reference's
  admission mode is profiled, and `null` when it is unprofiled.

These are the same values an Executions receipt attempt reports for that
deployment. Operation recovery and an identical replay return the same list.
The publishing tenant sees every candidate's references, including
operator-pool credentials and admission profiles, and fallback candidates that
an execution may never try. They are opaque IDs and revisions, never secrets or
endpoints; a tenant needs them to price each attempt from the deployment it
named. A publication recorded before this field omits `candidates`; publish
under a new operation ID to obtain them. A present list is never empty.

Submit the returned `deployment_refs` as `routing.targets` in
`PUT /v1beta/executions/{execution_id}` with a tenant execution credential.
Set the native request's `model` to the published route ID. See the
[Executions specification](../executions/README.md) for target ordering and SSE. An opaque
reference identifies a specific installation, tenant, configuration, route,
protocol and candidate. Dispatch authority is verified at execution time.

To use a published configuration as the tenant default, read the tenant's
`active-configuration` and PUT the published revision with the observed
authority revision and previous active revision. Native requests and named
Executions that omit `routing` resolve the model against that active
configuration. A request with explicit deployment targets uses their pinned
configuration.

For rotation, publish a new credential revision, route revision and deployment.
Use the exact route or credential revision revoke endpoint to fence subsequent
use of those dependencies. A route or credential revision can be used by more
than one deployment.

## Retired HTTP routes

The installation-admin functions formerly under `/control/v1` move to this
contract. Existing tenant Eval APIs continue under
`/control/v1/tenants/{tenant_id}/evals`. The old ordered discovery, manifests,
private GenerateContent, strict request bindings, and receipt/evidence read
routes have been retired. Historical results use their original storage formats.

Tenant native inference uses the caller's credential and the server-selected
active configuration, with the file-owned catalog as the fallback when
configured. Standard generation parameters use their native protocols.
Native requests and Executions submissions carrying retired routing headers or
reserved native body fields fail before provider work. `GET /v1/models` with a tenant credential lists visible native
routes authorized by its current binding.

Project ID: `control`

Coverage: [Rust contract checks](../../../crates/bitrouter-ai/tests/control_contracts.rs), [a deployment without generation defaults](../../../apps/bitrouter/src/tenancy/tests/resources/deployment_defaults.rs), [deployment candidate alignment](../../../crates/bitrouter-ai/src/control/deployment.rs), [published deployment candidates](../../../apps/bitrouter/src/tenancy/tests/resources.rs) and [environment-sourced pool credentials](../../../apps/bitrouter/src/tenancy/tests/resources/secret_env.rs).

## Version compatibility

Check the qualified version and closed command before mutations. Compatibility preserves resource revisions, compare-and-swap preconditions, and authorization. Newly introduced mandatory controls require explicit support. See the [shared compatibility rules](../README.md#compatibility-over-a-supported-major).
