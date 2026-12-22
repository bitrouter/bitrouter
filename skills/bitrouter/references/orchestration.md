# Responses teams and temporary ACP execution

Use `POST /v1/responses` with an authorized gateway credential,
`multi_agent.enabled:true` and `OpenAI-Beta: responses_multi_agent=v1`.
A completed response may still wait for client `function_call_output` results.
Match original call IDs. Do not execute hosted `multi_agent_call` items.

## Storage and Native history

Omitted `store` means true only after orchestration is selected. Stored
continuation repeats Root's model and beta header, supplies
`previous_response_id` and incremental input, and inherits the team, task budget
and pending intent. An unauthorized or unavailable parent cannot be continued.
A stored parent with `store:false` fails. Submit complete public history without
a parent ID to establish a new Native Run.

For Native `store:false`, retain initial input and every completed response's
final `output` once, in order, then append new input. Repeat the model,
`multi_agent.enabled:true`, beta header, current tools and any named team on
each request. Preserve item/call IDs, agent attribution, collaboration results
and directed `agent_message` ciphertext. SSE clients use the terminal
`response.completed.response.output`. Never append deltas and the same output.
A partial, failed or incomplete response requires reconciliation before continuation.

Reconstruction never runs historical tools or collaboration actions. It
recovers only supported public context under current grants, with a new
request's budgets. Hidden reasoning/private tool content may be missing. New
user messages cannot bypass pending functions. An agent waits for all its
outstanding calls. Late results do not revive an interrupted agent.
`invalid_history` stops malformed/ambiguous history. Genuine `enc_msg_br_`
messages remain required. Old `enc_br_` whole-Run checkpoints fail with
`legacy_checkpoint_unsupported` and cannot supply missing public history.

No stored response/Run is retained for `store:false`. The deployment's private
key is still needed for owner-bound messages. Workspace changes and adapter/
provider retention are independent. Use stored mode for cumulative task
budgets and recoverable execution intent. Neither mode provides global
idempotency or exactly-once effects across retries/forks. Disable automatic
retries and reconcile uncertain effects before submitting new work.

## A Native team

```yaml
orchestrator:
  agents:
    lead: {harness: native}
    reviewer: {harness: native, model: provider/review-model}
  teams:
    engineering:
      root: lead
      members: [reviewer]
      local: true
      api_key_ids: []
```

`local:true` grants the synthetic local caller. Otherwise list exact
API-key IDs under `api_key_ids`. Omission grants neither. Requests use
`model: provider/root-model` and `bitrouter: {team: engineering}`.
Root always uses the request model, even if its definition contains a model.
Members use host-configured models. Without a team, Native children inherit
Root's model.

A model may call `spawn_agent` with `agent:"reviewer"`, `task_name:"review_api"`,
`message` and optional `fork_turns` (`all` by default, or `none`). This creates
`/root/review_api`. Another instance may use the same definition. Member
selection is restricted to the team. Model/command/env/harness overrides are
rejected. All logical agents have the same six collaboration actions.
Operating-system permissions are separate. Follow-up cannot target Root and an
agent cannot interrupt itself.

Stored continuation inherits its selected team and configuration fingerprint.
Changed configuration, an explicit team replacement or revoked grant stops new
dispatch. These settings require restart. A new Native public-history request
selects current bindings under current authority.

## Experimental local Codex ACP

Only reviewed `@agentclientprotocol/codex-acp` version `2.17.0` with ACP v2 is
supported. Install it separately. The paths and models below are placeholders.
Do not invent executable paths, credentials or adapter model IDs.

```yaml
server:
  listen: 127.0.0.1:4356
  skip_auth: true
orchestrator:
  state_dir: /absolute/private/bitrouter-state
  experimental: {acp: true}
  harnesses:
    codex:
      type: acp
      command: /absolute/bin/codex-acp
      args: []
      env: {}
      workspace: /absolute/project
      models: {provider/review-model: adapter-review-model-id}
      allow_unmetered_inference: true
  agents:
    lead: {harness: native}
    reviewer: {harness: codex, model: provider/review-model}
  teams:
    engineering:
      root: lead
      members: [reviewer]
      local: true
      api_key_ids: []
```

Keep state outside all tool/ACP workspaces. Unauthenticated local execution
requires loopback. ACP is trusted stdio on the BitRouter host with the
operator's OS privileges. It provides no process isolation. The adapter receives
a small platform PATH/home/temp environment plus configured `env`. Home may
expose existing local adapter credentials. Codex controls permissions for its
own tools independently of Native `local_tools` grants. BitRouter discards
adapter stderr. Adapter and provider retention policies still apply.

Any team containing ACP requires stored mode even if ACP is never scheduled.
Explicit `store:false` fails before process launch. All selected ACP definitions
are checked before any team prompt. Exact adapter identity/version, ACP v2,
ephemeral capability, model options and MCP stdio are required. The driver
previews the mapped model, requests it at session creation, verifies the actual
selection and sets `_meta.codex.ephemeral:true`. Failure never falls back to a
durable session or default model. ACP Root is allowed only when the request's
actual model has an exact configured mapping.

Each logical instance gets an independent temporary session, reused only within
one Response and closed with process cleanup at its end. Later Responses use a
new session and authorized history. Recovery uses logical state and authorized history.
The response-local MCP bridge exposes the six collaboration actions with host-
bound caller/agent identity. Codex native delegation is disabled and announced
unmanaged subagents are rejected. Native agents remain the client-function and
BitRouter toolset handoff path. The bridge exports its six collaboration actions.
Waiting for mail releases the model slot so child work can run.

Unmetered inference requires explicit operator acceptance. ACP prompts count
toward the dispatch budget. Internal model calls, routing, tokens and spend
cannot be verified. ACP inference makes aggregate response usage unknown.
Tenant routes, request access programs and keys with policy/spend/rate limits
are rejected. Use Native execution for enforced gateway routing and metering.
Host collaboration checks tool budgets before dispatch. The adapter's own tools
are counted when reported. A tool may already have executed when BitRouter
receives that notification.

Completion requires more than prompt acknowledgement. Background or unresolved work,
interactive permission/elicitation, unmanaged delegation, blocked/unknown state,
cancellation, lost transport or uncertain cleanup can require reconciliation.
A `failed` response with `recovery_required` must not be resumed by inventing a
summary or retrying effects. `unsupported_harness_capability` means the adapter
or caller cannot meet required guarantees. An ACP wait that needs client tool
results from a later Response fails with `recovery_required`. There is no public ACP launcher,
remote/Sandbox execution, cross-response live session or WebSocket interface.

See the [full user guide](../../../docs/orchestration.md) for JSON/SSE examples,
Native local-tool grants, error handling and migration from BRO.
