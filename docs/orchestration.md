# Stateful agent orchestration

BitRouter owns agent execution inside the gateway process. BRO is retired in
this revision. Clients use Responses HTTP JSON or SSE, including the
OpenAI beta Responses client's `base_url` setting. Provider credentials stay
in BitRouter; local tools execute on the deployment host.

## Create and continue

Send `POST /v1/responses` with your ordinary gateway credential:

```json
{
  "model": "provider/model",
  "input": "Use two agents to inspect independent parts of this project.",
  "multi_agent": {"enabled": true, "max_concurrent_subagents": 3},
  "store": true,
  "stream": true
}
```

Include `OpenAI-Beta: responses_multi_agent=v1`. The model must support function
tools; it does not need a provider-hosted multi-agent implementation. BitRouter
implements one agent lifecycle for the root and every child, with separate
contexts, mailboxes, task state and budgets. The six collaboration actions are
`spawn_agent`, `send_message`, `followup_task`, `wait_agent`, `interrupt_agent`
and `list_agents`. A spawned agent persists for follow-up turns; delegation,
consultation and multi-model work use this same lifecycle.
Include the beta header on every continuation as well, including when
`multi_agent` is inherited from a stored response or an opaque replay checkpoint.

Only execute items with `type: function_call` using your application's own
function implementations. Submit their results in a new request:

```json
{
  "model": "provider/model",
  "previous_response_id": "resp_br_REPLACE_WITH_RETURNED_ID",
  "input": [
    {"type": "function_call_output", "call_id": "REPLACE_WITH_RETURNED_CALL_ID", "output": "result"}
  ]
}
```

Call IDs route results to their issuing agents. Never execute or supply results
for `multi_agent_call` items: these are hosted collaboration actions. Items
carry `agent.agent_name`; `/root` identifies the root agent. A completed API
response can still contain function calls awaiting client execution.

`GET /v1/responses/{id}` reads a stored response, `DELETE` removes it, and
`POST /v1/responses/{id}/cancel` requests cancellation of an active response.
Every operation authenticates the current credential and checks response
ownership. With `store: false`, preserve the complete returned output array,
including opaque `agent_message` items, and replay it before new tool results.
Opaque replay state is authenticated and encrypted for its original owner.
Replaying the checkpoint selects orchestration without repeating `multi_agent`.

Disable automatic retries for agent-producing requests. This profile does not
implement request idempotency: a new POST creates a new response. After uncertain
delivery, inspect a known stored response ID and reconcile effects before
submitting the task again. The BitRouter SDK does not automatically retry.

Ordinary requests without Multi-agent, explicit `store: true` or compaction
selection continue to use the existing native gateway path. `orchestrator.enabled: false` disables the
orchestration transport. Do not infer hosted provider capabilities from this
server's collaboration support.

## Tool execution

| Tool category | Executor | Result handling |
| --- | --- | --- |
| Server-hosted collaboration, granted local tools, configured MCP, `bitrouter:web_search` and `bitrouter:web_fetch` | BitRouter orchestrator | Executes and resumes the issuing agent |
| Client `function` tools | Your application | Return `function_call_output` for the outstanding call |
| Provider-native tools, such as a provider's bare `web_search` | Selected provider | Provider supplies its native result |

Chat Completions, Messages and Responses accept explicit `bitrouter:web_search`
and `bitrouter:web_fetch` declarations, including their `bitrouter.` spellings.
An ordinary client function named `web_search` stays client-executed. Native
provider tools remain provider-hosted. MCP and web tools use the same bounded
scheduler and whole-task budgets as local tools and collaboration. Native web
search may perform a single metered model step; it does not create a second
agent lifecycle.

## Streaming and agent messages

SSE publishes upstream text and function argument deltas while model work is
still running. Output-item and content-part events delimit those deltas;
terminal events retain the final output, usage, incomplete details and
`agent.agent_name` attribution. Check the terminal status even when partial
text was already received: `response.incomplete` preserves partial output and
does not imply successful completion. Native Responses fields are preserved
within the supported codec profile; foreign provider formats retain their
existing conversion limits.

Actual inter-agent messages are emitted as `agent_message` items with explicit
`author` and `recipient`. Their `encrypted_content` payload is encrypted for the
response owner. Public collaboration outputs seal message, answer and task
text too. These directional messages are distinct from the opaque whole-run
checkpoint used for stateless continuation. Preserve both when replaying
output; do not treat an ordinary message as a replacement checkpoint.

## Deployment-local tools

Local tools are disabled until the operator grants an absolute workspace. Keep `state_dir` outside that workspace:

```yaml
server:
  listen: 127.0.0.1:4356
  skip_auth: true
orchestrator:
  state_dir: .bitrouter-orchestrator
  local_tools:
    workspace: /absolute/project
    allow_write: false
    allow_shell: false
```

This grants the local single-user caller `local__read`, `local__glob` and
`local__grep`. Authenticated deployments must list exact allowed API-key or
tenant-credential IDs under `api_key_ids`. An unauthenticated tool-enabled
server must bind to a loopback address. Models cannot choose a different
workspace or enlarge the operator's grant.

`allow_write: true` adds `local__write` and `local__edit`. Shell requires both
`allow_write: true` and `allow_shell: true`, plus a successfully probed platform
sandbox. The private worker preserves handle-relative file access, workspace
identity checks, bounded output, sandboxed shell execution and uncertain-effect
reporting. Shell is unavailable when its sandbox cannot be established.
These settings authorize the tools; BRO's former interactive approval commands
are not a server API. Keep tools client-executed when your application needs
its own per-call human approval flow.

The service's private `--internal-local-tool` entry carries structured IPC; it
is not an agent command or a way to grant tools from prompt text.

## Persistence and limits

Stored and stateless continuation use the same internal Run and scheduler.
`store: true` retains the Run on the server; `store: false` carries an encrypted,
owner-bound checkpoint in the client's output history instead of retaining a
readable response snapshot.

`state_dir` is relative to the configuration directory. Its private files hold
agent histories, mailboxes, pending functions and checkpoints. Only one process
may own a state directory. Back it up while the service is stopped. Do not
point several replicas at this directory.

Defaults cap a task at 32 agents, 128 model dispatches, 256 tool calls, four
simultaneous model calls and 16 simultaneous hosted tools.
`max_concurrent_models` and `max_concurrent_tools` are separate deployment
limits. Read-only tools may overlap; local writes, shell commands and MCP
tools serialize against other hosted effects. Model work can continue while
independent tools are awaiting results. `max_concurrent_subagents` limits active child turns
across the entire tree. `max_state_bytes` defaults to 16 MiB. These deployment
limits also apply across stored continuations. Opaque stateless replay additionally
limits the compressed checkpoint to 1 MiB; use stored mode for larger tasks.
Changing orchestrator configuration requires restart. Model usage is reported per
response; the task's dispatch budget is not replenished by continuation.
`server_tools.max_iterations` additionally caps each agent's hosted-tool rounds
across the task and continuations. Parallel calls from one model step use one
round; zero disables hosted-tool execution. Ordinary native Responses requests
keep their separate 48 MiB request allowance.

A model dispatch or tool intent is persisted before its I/O. Restarting cannot
authorize replay of an unresolved effect. A failed response with
`recovery_required` needs operator reconciliation; submitting it as
`previous_response_id` is rejected. Cancellation cannot undo completed effects.
Hosted-tool timeouts and lost transport replies retain unknown effects even if
the remote operation may have finished. A received remote error remains an
observed tool result.
Ordinary server-tool loops count observed error results toward their
consecutive-error budget.

This profile supports the six hosted collaboration actions, stored and opaque
replay, HTTP JSON/SSE and native/client function tools. WebSocket transport is
reserved for a future session and is not mounted. Background execution and
Conversations are unsupported. Context compaction supports the qualified
profile described below. The profile follows the evolving
upstream beta within these stated limits.

## Context compaction

BitRouter generates continuation summaries internally when the provider has no
native compaction. Clients do not execute a compaction tool. The generic summary
backend requires static native Responses routes with declared token counting and
context/output limits, for example these fields on an operator-verified model:

```yaml
token_limits:
  context_window: 100000
  max_output_tokens: 4096
input_token_counting: responses
```

These numbers are illustrative, not the limits of a real model. Verify limits
and `/responses/input_tokens` support for the exact provider/account before
configuring them. Other wires, tenant-managed/remote execution, route policies,
request checks and dynamic body shaping are not yet qualified for this backend.
Unavailable accounting fails before inference. Existing Multi-agent routes now
need these declarations, including for short requests.

For a verified Anthropic Messages model, use `input_token_counting: messages`
and `compaction_backend: anthropic_on_demand` or `anthropic_threshold` alongside
the verified limits. Both preferences expose the same three Responses entry
points. On-demand asks Anthropic for a signed summary; threshold uses native
automatic compaction with a pause so BitRouter can commit the summary and
retain recent turns before continuing. Forced operations always use on-demand.
Thresholds below 50,000 and signed-summary continuations also use on-demand,
because native threshold cannot accept a signed block. The preference is an
explicit model setting, not inferred from the provider name.

Messages token counts are estimates. BitRouter labels their progress as
estimated; provider context admission remains authoritative. This initial
native profile binds API version `2026-10-21` and both compaction betas, supports
text/client functions and top-level `instructions`, and disables omitted
thinking. Explicit effort other than `none`, input system/developer messages,
media, caching and provider server tools/MCP fail before inference. Native
memory uses v3 Run state and version 2 capsules; older binaries reject these
versions. Native usage includes compaction iterations without counting root
usage twice. See [native qualification](../specs/behavior/gateway/compaction.md#anthropic-native-profile).

For one conversation, opt in with
`context_management: [{"type":"compaction","compact_threshold":60000}]` in a
normal create request. Omit the threshold to use 70% of the selected safe input
budget. Multi-agent enables automatic compaction independently for each agent.
Automatic mode emits a `compaction` item and continues inference; summary work
adds tokens, latency and counting traffic. The initial summarizer allowance is
at most 4096 output tokens. Summaries preserve visible information on a
best-effort basis and can lose useful detail.

To compact immediately, append `{"type":"compaction_trigger"}` as the last
input item. This finishes after compaction without a task answer. With
`store:true`, continue its ordinary response ID. Multi-agent explicit triggers
are not supported. Failed/no-progress forced compaction reports failure.

For a client-managed window, send `POST /v1/responses/compact` with `model` and
your full `input` history. The SDK exposes `GatewayClient::compact_responses`.
The JSON `response.compaction` contains the complete replacement `output` array
and observed usage. Replace your window with that entire array, then append
new input. Its object ID is not a stored Response ID. The endpoint accepts no
`stream`, `store`, trigger or Multi-agent controls. An optional authorized
`previous_response_id` is a read-only source; resolve its outstanding tools
through ordinary continuation first.

Single-conversation create compaction capsules support full output replay or
replay from the latest create compaction boundary. Keep subsequent output
items, including a fresh `configuration_update` when present, in order.
Effort and format updates remain explicit replay authority. Automatic
compaction retains supported dynamic function declarations; a forced trigger
or standalone operation clears their active snapshot. Supply request-level
tools again on turns that need them. Standalone rejects configuration updates,
including active overrides in a stored source. Forced summaries currently
support plain text; incompatible structured formats fail explicitly.

Compaction-only selection defaults to `store:false` and grants no deployment
local tools. Existing stored/Multi-agent profiles keep their own defaults and
grants. A single-conversation capsule is context, not a whole-Run checkpoint.
Opaque reasoning/file references additionally require their verified source
affinity; unknown imported affinity is rejected. Capsules work only with the
issuing deployment, original owner and matching logical model.

Compaction-aware summary and task steps each use one pinned physical target.
There are no hidden inference retries/fallback after preflight, for JSON or
SSE. An uncertain reply preserves intent and requires recovery. Counters are
cumulative within a continuation branch; forked successors/replayed checkpoints
are separately charged and have no aggregate lineage allowance. Missing usage
details are not invented: create aggregation becomes null and standalone
compaction fails. See the [complete contract](../specs/behavior/gateway/compaction.md).

## Migrating from BRO

The legacy `server_tools.advisor`, `server_tools.subagent` and
`server_tools.fusion` settings are removed, including the Fusion model alias.
Old settings are rejected even when set to false or null. Remove them and use
Multi-agent Responses with `spawn_agent` and follow-up actions. Older binaries
do not support the new scheduler limits; remove new keys before downgrading
and use their matching release guides. Previously written orchestration
checkpoints are local implementation state, not a portable migration format.

This revision no longer builds or publishes `bro`. The `bro task`, `thread`,
`agent`, `skills`, `core` and ACP command trees are retired. Use the Responses
API and configure workspace tools on the server. Skill files can be read by
workspace tools; BRO's automatic skill selection and verification-command
workflow are not exposed by this profile. Verification commands may be run by
an explicitly authorized shell tool or by the client.

Existing `~/.bro` data is left untouched. Its checkpoint format is not imported
or automatically replayed. Use an older release and its matching guide to
inspect old data, especially pending approvals and uncertain effects.
