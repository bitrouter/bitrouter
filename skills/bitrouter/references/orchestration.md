# Responses teams and continuation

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
key is still needed for owner-bound messages. Workspace changes and provider retention are independent. Use stored mode for cumulative task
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

See the [full user guide](../../../docs/orchestration.md) for JSON/SSE examples,
Native local-tool grants, error handling and migration from BRO.
