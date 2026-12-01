# Execution lifecycle evidence

Status: proposed, `executions-lifecycle/1.0.0-beta.1`. This is an additive
read interface to [caller-addressed executions](README.md). It uses the same
installation, tenant, principal, execution ID, and current read authority.
An ordinary execution view and the SSE receipt keep their existing schema.

`GET /v1beta/executions/{id}/lifecycle` returns `200 application/json`.
The object contains exactly these required fields.

| Field | Meaning |
| --- | --- |
| `spec_version` | The exact string `executions-lifecycle/1.0.0-beta.1`. |
| `execution` | The full `executions/1.0.0-beta.1` view for the same ID. |
| `owner` | Authenticated namespace with exactly `installation_id`, `tenant_id`, and the stable `principal_id`. |
| `accepted_at` | UTC RFC 3339 timestamp of Core's first admission decision, or null when a fence prevented admission. |
| `first_output_at` | UTC RFC 3339 time Core first observed valid native output, or null if this milestone is unavailable. It proves that work had begun by that time. |
| `ended_at` | UTC RFC 3339 timestamp when Core prepared the terminal observation, or null while work is pending, fenced, or unknown. |
| `fenced_at` | UTC RFC 3339 timestamp of the successful first-admission fence decision, or null for admitted work. |

A successful read only returns already committed decisions and the observation
timestamp covered by the committed receipt. The admission timestamp is taken at
the decision before any provider send. The end timestamp records Core's
observation. It does not give the provider's wall clock time, the first response
time, or proof of delivery to the external client. Core can return this timestamp
for failed work with qualified terminal evidence. An unknown outcome does not
prove upstream termination.

The path uses the same error envelope and access rules as the execution view.
A deployment that supports the base API can omit this additional read, in which
case the read is unavailable.

On first admission, a supporting service also sends
`BitRouter-Execution-Accepted-At` on the `201` response. It contains the same
original decision time so a trusted relay can account for acceptance without
a second request on the output path. Replays recover the time by the lifecycle
read.
