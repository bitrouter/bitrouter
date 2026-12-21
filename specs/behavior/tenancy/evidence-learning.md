# Request evidence and model Policy evaluation

Gateway admission and settlement own request identity and usage. Optional
[trajectory capture](../../../skills/bitrouter/references/cli.md#durable-trajectory-operations) records structural request
evidence. The [Responses orchestrator](../gateway/orchestration.md) retains
agent context and tool state separately from inference settlement.

## Evaluation and policy publication

External evaluators run inference against a specific configuration and submit
subjects and results. The gateway validates evidence and authority, retains
evidence and can freeze it into a snapshot. An HTTP success or reported usage
does not establish task quality.

Subjects, results and frozen snapshots carry `spec_version: eval/1.0.0-beta.1`.
Tenant model-policy evidence binds the installation, tenant, configuration
revision, exact Policy resource and selected name. Generic tenant and gateway
subjects have separate scopes. Preserve the identities returned by the
gateway when attributing outcomes, including unavailable usage.

An operator uses frozen evidence to author [model Policy](../../protocol/policy/README.md)
and publishes it with compare-and-swap. A tenant configuration operation
selects the exact immutable revision to activate. See [Eval CLI](../../../skills/bitrouter/references/cli.md#generic-eval-exchange)
and [tenant service ownership](README.md#model-only-policy-boundary).
