# Control HTTP API

Status: **proposed, `control/1.0.0-beta.1`**.

Control is the authenticated management interface of a BitRouter installation.
It uses a separate listener and explicit management credentials. Inference and
execution requests use the inference listener. The URL prefix is
`/v1beta/control`. The contract version is independent of the server build,
process instance, configuration generation, and individual resource revisions.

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
| GET | `/diagnostics/models`, `/diagnostics/providers`, `/diagnostics/requests`, `/diagnostics/telemetry`, `/diagnostics/agents` | Typed diagnostic reports |
| GET | `/diagnostics/policies/status`, `/diagnostics/policies/show` | Policy inventory or named policy report |
| POST | `/diagnostics/route-preview` | Read-only route preview |
| POST | `/reload` | Submit a guarded host reload |
| GET | `/operations/{request_id}?instance={instance}` | Read a reload result within the original credential and process scope |

Discovery returns `spec_version: "control/1.0.0-beta.1"`. Clients MUST reject
discovery with a missing or unsupported version before dispatching a control
action. An action descriptor supplies its HTTP method, absolute path, input/output
JSON schemas and required scope. A descriptor is informative. The server rechecks the current
scope on every request. Availability also depends on whether the host has the
corresponding administration or reload service.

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
  "spec_version": "control/1.0.0-beta.1",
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
| `agents_list` | 1 | `control:read` |
| `reload` | 2 | `control:reload` |

`PolicyReport` includes `view`, `availability`, nullable `source_digest`,
`policies`, router-to-literal-name `bindings` and nullable typed
`source: policy::Document`. Show validates a supplied selected name and
returns the complete resubmittable document. The digest covers that whole
source. Active is the default view and disk must be requested explicitly.
Unavailable source fails without substitution. The associated tenant API
reads `status`, `document` and the literal `name` for an exact resource
reference.

