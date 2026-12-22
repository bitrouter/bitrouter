# Agent orchestration

BitRouter owns logical agents, mailboxes and scheduling inside the gateway.
Clients use `POST /v1/responses` over HTTP JSON or SSE. Each agent runs through
Native inference and can survive several Responses.

## Create and continue

Send your ordinary gateway credential and
`OpenAI-Beta: responses_multi_agent=v1` on every Multi-agent request.

```json
{
  "model": "provider/model",
  "input": "Use two agents to inspect independent parts of this project.",
  "multi_agent": {"enabled": true, "max_concurrent_subagents": 3},
  "store": true,
  "stream": true
}
```

BitRouter supplies multi-agent support for Native models that support function
tools. The six hosted actions are `spawn_agent`, `send_message`,
`followup_task`, `wait_agent`, `interrupt_agent` and `list_agents`. Root and
children have separate contexts and share scheduling and task limits.

A `completed` response can still await client function results. Execute only
`function_call` items using your application's implementations, then return
`function_call_output` items with their original `call_id`. BitRouter executes
`multi_agent_call` items and supplies their results.
`agent.agent_name` identifies the issuing agent. `/root` is Root. Results from
several outstanding calls can arrive over separate requests in any order.
An agent waits for all its pending calls before another model turn. A new user
message cannot skip pending calls. A late result settles an interrupted agent's
call without restarting it. `followup_task` is required to resume that agent.
Multi-agent function calls/results require a stored parent or complete
attributed public history. Orphaned calls/results fail with `invalid_history`.

| Storage choice | Submit next | Retained authority |
| --- | --- | --- |
| Omitted `store` or `true`, after orchestration is selected | `previous_response_id` and incremental input | Server Run, consumed task budgets and pending intents |
| Native `store: false` | Complete public history followed by new input | Current request's grants and budgets. No retained Run |

Stored continuation repeats the Root `model` and beta header.

```json
{
  "model": "provider/model",
  "previous_response_id": "resp_br_REPLACE_WITH_RETURNED_ID",
  "input": [
    {"type": "function_call_output", "call_id": "REPLACE_WITH_RETURNED_CALL_ID", "output": "result"}
  ]
}
```

The stored Multi-agent policy and team are inherited. An explicit model or
team change is rejected. `previous_response_id` with `store: false` is also
rejected. Submit complete public history as a new Native Run to change storage
mode. Complete supported Native history without a parent ID can use
`store: true`. Storage begins with that request under new budgets and current
grants.

`GET /v1/responses/{id}` reads a stored response, `DELETE` removes it, and
`POST /v1/responses/{id}/cancel` requests cancellation. All operations require
current ownership. Unknown, unauthorized and non-stored response IDs return
404 on reads. Continuation reports an unavailable parent without revealing
another caller's records.

Ordinary inference without Multi-agent, explicit `store: true`, a team or
recognizable orchestration history retains the existing gateway path and
storage defaults. `orchestrator.enabled: false` disables this transport.

## Native history without storage

Every request using public Multi-agent history must explicitly repeat
`multi_agent.enabled: true`, the beta header, Root model and currently available
tools. Preserve original input and each completed response's final `output`
once, in order, including item IDs, call IDs, attribution and encrypted agent
messages. Append new tool results or a new user message at the end.

```js
const base = {
  model: "provider/model",
  multi_agent: { enabled: true },
  tools: [{ type: "function", name: "read_diff", parameters: { type: "object" } }],
  store: false
}
const history = [{ role: "user", content: "Ask a reviewer to call read_diff." }]
const first = await post({ ...base, input: history }) // post includes the beta header
const call = first.output.find(item => item.type === "function_call" && item.name === "read_diff")
if (!call) throw new Error("Expected read_diff call")
const result = { type: "function_call_output", call_id: call.call_id, output: diffText }
const nextHistory = [...history, ...first.output, result]
const next = await post({ ...base, input: nextHistory })
// Next time use [...nextHistory, ...next.output, ...newInput].
```

For SSE, take the authoritative array from
`response.completed.response.output`. Append this final output once. Reconcile
a truncated stream, `failed` or `incomplete` response before attempting
continuation.

Reconstruction reads historical tools and collaboration calls as data.
Successful spawn records recover child identities.
Function results recover their issuing agent. Directed `agent_message` items
have an `author`, `recipient` and owner-bound `enc_msg_br_` payload. Preserve
them unchanged. Decryption failure, duplicate identities, incorrect ownership,
unknown results, unsupported items and ambiguous history fail with
`invalid_history`. History must include the initial user input and new work.
Reposting only old output is rejected. Unresolved hosted `wait_agent` records
can describe a valid waiting agent.

Supported history covers collaboration calls/results, directed agent messages,
client function calls/results and supported attributed assistant output. A
historical hosted-tool observation supplies context. New effects require current
authorization. Hidden reasoning, private tool results and external process
state may be absent. Obtain missing details through a new authorized read.
A summary cannot reconstruct a missing result. Structurally valid history
cannot prove
that a client retained every earlier item. Use stored mode for cumulative
budgets and recoverable execution intent.

`store: false` creates no queryable Run or private whole-Run replay item.
Encrypted messages still require the deployment's private key material and the
same caller identity. Workspace changes, adapter logs and upstream provider
retention follow their respective systems' policies.

## Choose a configured team

`model` selects Root's actual model. `bitrouter.team` selects a server-defined
team. This extension is consumed by BitRouter and removed from upstream Native
requests. Without a team, Native children inherit Root's model. Named teams
assign member models in server configuration.

```yaml
orchestrator:
  agents:
    lead:
      harness: native
    reviewer:
      harness: native
      model: provider/review-model
  teams:
    engineering:
      root: lead
      members: [reviewer]
      local: true
      api_key_ids: []
```

`local: true` grants the synthetic local caller. Authenticated callers require
an exact API-key ID in `api_key_ids`. Keep the secret in client authentication.
Neither grant is enabled by omission. Native model calls retain the gateway's
current inference authorization and routing checks.

Select this team in a new Multi-agent request.

```json
{
  "model": "provider/root-model",
  "input": "Have reviewer inspect the API and tests separately.",
  "multi_agent": {"enabled": true},
  "bitrouter": {"team": "engineering"}
}
```

The model can request
`spawn_agent({agent:"reviewer", task_name:"review_api", message:"Inspect the API", fork_turns:"none"})`.
The configured definition `reviewer` can also create a separate instance such
as `/root/review_tests`. The logical instance path is independent of the
configuration name. `fork_turns` is `all` by default or `none` for just the
assignment. All team agents have the six collaboration actions. Selection is
limited to team members. `followup_task` cannot target Root, and an agent cannot
interrupt itself. Tool permissions and operating-system isolation remain
separate from these collaboration rules.
A model cannot override models, commands, environments, credentials or harnesses.

Stored continuation inherits the selected team and verifies its configuration
fingerprint and current caller grant before dispatch. A different team, changed
member configuration or revoked grant stops continuation. Restart to
apply configuration changes. Reconcile existing work before starting a fresh
Run under a changed team. Native public-history requests are new Runs and must
select their team again under current grants.
History identifying a configured member fails with `invalid_history` when
`bitrouter.team` is missing.

## Native tool execution

| Tool category | Executor | Result handling |
| --- | --- | --- |
| Hosted collaboration, granted Native local tools, configured MCP, explicit `bitrouter:web_search`/`bitrouter:web_fetch` | BitRouter | Resume the issuing agent after an observed result |
| Client `function` tools | Application | Return the outstanding call's `function_call_output` |
| Provider-native tools | Selected provider | Provider supplies its native result |

An ordinary client function named `web_search` remains client-executed.
MCP/web/local hosted tools share the scheduler. Read-only tools may overlap,
while writes, shell and conservatively classified MCP effects serialize.
Native web search may use one nested model step under the same task budget.

Local tools are disabled until the operator grants an absolute workspace.

```yaml
orchestrator:
  state_dir: /absolute/private/bitrouter-state
  local_tools:
    workspace: /absolute/project
    allow_write: false
    allow_shell: false
    api_key_ids: []
```

This grants the local caller `local__read`, `local__glob` and `local__grep`.
Authenticated callers require listed API-key/tenant-credential IDs.
`allow_write: true` adds `local__write` and `local__edit`. Shell requires both
write and shell permission and a successfully probed platform sandbox. Models
and project instructions cannot enlarge the grant. The private worker preserves
handle-relative access, workspace identity, bounded output and uncertain-effect
reporting. Keep tools client-executed for an application-owned human approval
flow. `--internal-local-tool` is private service IPC.

## Persistence, streaming and errors

Native stored and public-history requests use the same scheduler after state
initialization. `state_dir` is relative to the configuration directory, has one
process owner, and holds private key material plus stored Runs. Back it up while
the service is stopped. Do not share it between replicas. Public-history
messages require the same decryption capability across authorized instances.

Defaults allow 32 agents, 128 model dispatches, 256 tool calls, four concurrent
model calls and 16 concurrent hosted tools. `max_state_bytes` defaults to
16 MiB. Stored continuations retain consumed task limits. Native public history
starts a new request's budgets. Replay itself adds no model usage or tool
execution. `max_concurrent_subagents` limits active children across the tree.
`server_tools.max_iterations` separately limits each Native agent's hosted-tool
rounds. Parallel calls in a model step use one round. Zero prevents hosted-tool
dispatch. Ordinary native inference retains its separate 48 MiB body ceiling.

SSE projects attributed output incrementally. Use the terminal response as the
authoritative status/output and check its terminal status. Usage describes
this response's observed work, and missing model usage makes the aggregate
unknown. A model/tool intent is recorded before dispatch in stored mode.
Unconfirmed effects fence continuation. A received remote error is an observed
result. A timeout or lost reply may hide a completed effect.

| Condition | Error/outcome | Next action |
| --- | --- | --- |
| Invalid or ambiguous public history | 400 `invalid_history` | Repair complete history. Do not fall back to plain inference |
| Old `enc_br_` whole-Run checkpoint | 400 `legacy_checkpoint_unsupported` | Upgrade the client and submit supported public history |
| Stored parent with `store:false` | 400 `unsupported_value`, `param: store` | Use storage or start a Native Run from full history |
| Unknown/unauthorized team or changed binding | 400 `unsupported_value` | Check current deployment grants/configuration |
| Unknown effect or incomplete handoff | Response `failed`, `recovery_required` | Reconcile external state before new work |

Disable automatic retries for agent-producing requests. A new POST may create
new paid work or repeat side effects. A stored snapshot does not implement
global idempotency or exactly-once execution across forks from the same parent.
The BitRouter SDK does not automatically retry. Background Responses,
Conversations and context compaction remain unsupported. Compaction is tracked
in [#1153](https://github.com/bitrouter/bitrouter/issues/1153).

## Client SDKs and migration

The BitRouter Rust `GatewayClient::responses` and `stream_responses` methods add
the beta header for explicit Multi-agent requests, BitRouter stored parents and
recognized public agent history. The caller supplies the required
`multi_agent.enabled` declaration for public-history requests, accumulates
history, executes client tools and handles retries. Construct the ordinary
`ResponsesRequest`
with `bitrouter: {team: ...}` when selecting a team. With an OpenAI client,
configure the gateway `base_url`, pass the beta header on every request and
pass `bitrouter.team` through that client's extra-body facility.

The old owner-bound `enc_br_` whole-Run checkpoint is no longer produced or
accepted. Genuine directed `enc_msg_br_` messages remain supported and must be
preserved. Older clients must retain
the full public input/output sequence. If that sequence is unavailable, start a
new task. The old ciphertext cannot supply it. Existing stored Runs retain their
stored continuation path subject to current grants and recovery checks. New
team configuration keys require this implementation. Older readers
reject them. Remove those keys before downgrading and keep each binary with
its matching configuration and state. Do not replay new public-history output
through an older checkpoint-only client.

BRO's CLI, legacy advisor/subagent/Fusion settings and automatic skill workflow
remain retired. Removed settings fail even when false or null.
Existing `~/.bro` data is untouched and is not imported or
replayed. Use its matching release to inspect old state and unresolved effects.
