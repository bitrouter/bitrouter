# Stateful agent orchestration

BitRouter owns agent execution inside the gateway process. BRO is retired in
this revision. Clients use Responses HTTP/SSE or WebSocket, including the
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
implements the collaboration actions and keeps separate agent contexts.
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

Ordinary requests without Multi-agent or explicit `store: true` continue to use
the existing native gateway path. `orchestrator.enabled: false` disables the
orchestration transport. Do not infer hosted provider capabilities from this
server's collaboration support.

## WebSocket

Connect to `/v1/responses` with the same authorization and beta headers. Send
`response.create` events with the normal request members. While a response is
active, return function results using:

```json
{
  "type": "response.inject",
  "response_id": "resp_br_REPLACE_WITH_RETURNED_ID",
  "input": [{"type":"function_call_output","call_id":"CALL_ID","output":"result"}]
}
```

Wait for `response.inject.created`. If `response.inject.failed` reports
`response_already_completed`, continue the completed response in another
`response.create` using the returned `input`. A response ID from another
connection cannot authorize an injection. Disconnecting an observer does not
turn an unfinished model call into a successful response.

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

`state_dir` is relative to the configuration directory. Its private files hold
agent histories, mailboxes, pending functions and checkpoints. Only one process
may own a state directory. Back it up while the service is stopped. Do not
point several replicas at this directory.

Defaults cap a task at 32 agents, 128 model dispatches, 256 tool calls and four
simultaneous model calls. `max_concurrent_subagents` limits active child turns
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
replay, HTTP JSON/SSE, WebSocket function-result injection, and native/client
function tools. Background execution, Conversations and context compaction
are not supported by this profile. Explicit requests for them are rejected.
Streaming output is emitted at completed model-step boundaries. This is a
wire-compatible subset of the evolving upstream beta, not a claim of complete
OpenAI-hosted feature parity.

## Migrating from BRO

This revision no longer builds or publishes `bro`. The `bro task`, `thread`,
`agent`, `skills`, `core` and ACP command trees are retired. Use the Responses
API and configure workspace tools on the server. Skill files can be read by
workspace tools; BRO's automatic skill selection and verification-command
workflow are not exposed by this profile. Verification commands may be run by
an explicitly authorized shell tool or by the client.

Existing `~/.bro` data is left untouched. Its checkpoint format is not imported
or automatically replayed. Use an older release and its matching guide to
inspect old data, especially pending approvals and uncertain effects.
