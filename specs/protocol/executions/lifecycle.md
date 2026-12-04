# Execution lifecycle evidence

Status: proposed, `executions-lifecycle/1.0.0-beta.1` and
`executions-lifecycle/1.0.0-beta.2`. This document owns both versions of an additive
read interface to [caller-addressed executions](README.md). It uses the same
installation, tenant, principal, execution ID, and current read authority.
An ordinary execution view and the SSE receipt keep their existing schema.

`GET /v1beta/executions/{id}/lifecycle` returns `200 application/json`.
Without a version query it returns `beta.1`. The `beta.1` object contains
exactly these required fields. [`beta.2`](#output-progress-and-failure-attribution-beta2)
adds optional fields and is selected explicitly.

| Field | Meaning |
| --- | --- |
| `spec_version` | The exact string `executions-lifecycle/1.0.0-beta.1`. |
| `execution` | The full `executions/1.0.0-beta.1` view for the same ID. |
| `owner` | Authenticated namespace with exactly `installation_id`, `tenant_id`, and the stable `principal_id`. |
| `accepted_at` | UTC RFC 3339 timestamp of Core's first admission decision, or null when a fence prevented admission. |
| `first_output_at` | UTC RFC 3339 time Core first observed valid native output, or null if this milestone is unavailable. It proves that work had begun by that time. |
| `ended_at` | UTC RFC 3339 timestamp when Core prepared the terminal observation, or null while work is pending, fenced, or unknown. |
| `fenced_at` | UTC RFC 3339 timestamp of the successful first-admission fence decision, or null for admitted work. |

Core records admission at the decision before any provider send. It commits its
precise output and terminal observation timestamps in the same transaction as the
terminal receipt. These times describe Core's observations. Provider wall-clock
time and external client delivery require their own evidence. Core can return an
end timestamp for failed work with qualified terminal evidence. An unknown
outcome leaves upstream termination unproven.

The path uses the same error envelope and access rules as the execution view.
A deployment that supports the base API can omit this additional read, in which
case the read is unavailable.

On first admission, a supporting service also sends
`BitRouter-Execution-Accepted-At` on the `201` response. It contains the same
original decision time so a trusted relay can account for acceptance without
a second request on the output path. Replays recover the time by the lifecycle
read.

## Output progress and failure attribution (`beta.2`)

Status: proposed, `executions-lifecycle/1.0.0-beta.2`. A reader selects it
explicitly with
`GET /v1beta/executions/{id}/lifecycle?spec_version=executions-lifecycle/1.0.0-beta.2`.
Omitting the query keeps `beta.1`, whose object is byte-for-byte unchanged.
`spec_version` is the only accepted query parameter, and only on this path.
An unsupported version, an extra parameter or a query on another execution
path fails with `400 invalid_request`. The execution view, receipt and
submission keep their `executions/1.0.0-beta.1` schema.

A `beta.2` object has the `beta.1` fields with `spec_version` set to
`executions-lifecycle/1.0.0-beta.2`, plus two optional fields. Each is omitted
when it does not apply or was not recorded. Explicit null is invalid.

| Field | Meaning |
| --- | --- |
| `output` | Valid native output Core observed from the upstream before the terminal. Present only with an `ended_at`. |
| `failure` | Attribution of a `failed` or `cancelled` execution. Absent for other states. |

`output` contains exactly:

| Field | Meaning |
| --- | --- |
| `events` | Count of valid native output events, including a non-streaming response object. A non-streaming execution that failed has `0`. |
| `bytes` | UTF-8 bytes of those events' native `data` payloads. |
| `last_output_at` | UTC RFC 3339 time Core observed the last of those events, or null when there was none. |

Core counts output as it reads it from the upstream. If the caller stops
reading or disconnects, Core keeps reading and counting. Neither delivery to
the caller nor the caller's consumption is part of this count.

`failure` contains exactly:

| Field | Meaning |
| --- | --- |
| `party` | `upstream`, `caller`, `platform` or `request`. |
| `class` | The classified cause, from the table below. |
| `upstream_status` | Final HTTP status of the last upstream attempt, or null if none was observed. |
| `observed_at` | UTC RFC 3339 time Core observed the cause, at or before `ended_at`. |
| `progress_floor_secs` | The floor that expired, for `upstream_stall` only; otherwise null. |

| `class` | `party` | Cause |
| --- | --- | --- |
| `upstream_error` | `upstream` | The upstream answered with a non-success status other than 400, 413 or 422. |
| `upstream_disconnect` | `upstream` | The upstream connection broke, or an accepted response ended without a valid native terminal. |
| `upstream_timeout` | `upstream` | The upstream transport read timed out. |
| `upstream_stall` | `upstream` | The upstream sent no valid native output for the progress floor (see below). |
| `request_rejected` | `request` | Core, or the upstream with 400, 413, 422 or a content-policy refusal, rejected the request. |
| `caller_cancelled` | `caller` | The caller cancelled the work. |
| `platform_fault` | `platform` | Core refused or could not finish admitted work: authority, storage, lifetime, shutdown or an internal fault. Core also reports this when it has no more specific evidence. |

Attribution prefers the attempt's own facts: the observed status and the
attempt outcome in the receipt. Causes those facts cannot show come from Core's
own observation: Core's refusal, caller cancellation, request rejection,
transport timeout and a stall. Attribution never adds an attempt: a
singleton `routing.targets` execution makes exactly one upstream attempt. A
caller that wants a replacement after an upstream failure submits a new
execution ID.

Core records `output` and `failure` in the same transaction as the terminal
receipt, beside its private disposition. Receipts committed before this
version have neither, so a `beta.2` read omits both for them.

### Progress floor

The operator setting `tenancy.progress_floor_secs` (default 300 seconds) is the
progress floor of a streaming caller-addressed execution. Core ends the
execution as `failed`, with class `upstream_stall`, when no valid native output
arrives within the floor of acceptance or of the previous output. Time Core
spends blocked on a caller that does not read does not count against the
upstream. A non-streaming execution produces no intermediate output. It is
bounded by the transport idle timeout, `tenancy.stream_idle_timeout_secs`, and
a timeout is reported as `upstream_timeout`. A per-execution floor needs a new
submission version.

### Broken and abandoned streams

When an accepted upstream stream breaks, or Core abandons it at the progress
floor, the attempt and the execution are `failed`. They are not `unknown`:
Core observed that the generation did not complete, and it closed the
connection. The attempt's usage evidence is incomplete. A crash or restart with
an unresolved send still yields `unknown`.
