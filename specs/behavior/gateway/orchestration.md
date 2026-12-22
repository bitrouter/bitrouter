# Server-owned Responses orchestration

BitRouter owns one logical agent lifecycle and shared scheduler for Root and
children. Agents have separate histories, mailboxes, pending calls and task
state. Native inference executes agents through this lifecycle. Ordinary inference, the
Conversations API, background work, compaction, ACP and WebSocket are
outside this profile.

The transport authenticates the current caller before create/read/delete/
continue operations. An opaque ID, agent name or client-supplied attribution
grants no authority. Every Multi-agent request MUST carry
`OpenAI-Beta: responses_multi_agent=v1`. The profile follows the upstream
[Multi-agent guide](https://developers.openai.com/api/docs/guides/responses-multi-agent)
for hosted calls/results, attribution and client function handoff within these
stated limits. Ordinary Native requests retain their existing storage defaults
and 48 MiB admission ceiling. Orchestration's byte limit applies only after its
transport is selected. Recognizable agent history and `bitrouter.team` select
that transport and MUST NOT silently fall through to ordinary inference.

## State selection and continuation

After orchestration is selected, omitted `store` means true. Stored requests
retain a Run and response ID. Native `store:false` reconstructs a new Run from
complete supported public history. It MUST NOT emit or retain a private
whole-Run checkpoint. Both initialization paths enter the same scheduler.
Encrypted directed messages remain owner-bound and use the deployment's private
key service. Both storage modes require that key for encrypted messages.

A stored `previous_response_id` requires current ownership and a recoverable
completed parent. Unknown or unauthorized parents have one unavailable-parent
outcome. Reads of those IDs, including non-stored response IDs, return 404.
Stored continuation inherits consumed task budgets, team and Multi-agent
policy. Root model must match. `previous_response_id` with explicit
`store:false` is rejected with `unsupported_value`, `param=store`. Clients may
instead submit complete Native public history without a parent ID. That creates
a new Run under current grants and budgets, with either storage choice.
Historical budgets and execution intent remain outside the new Run.

A response can complete while waiting for client function outputs. Only an
outstanding client `call_id` authorizes a `function_call_output`. Unknown,
duplicate or mismatched results fail before model dispatch. Client results
require a stored parent or complete attributed public history. Fresh
Multi-agent requests MUST reject orphaned calls/results as `invalid_history`.
Results may arrive in separate requests and in any order. All pending functions
for an agent must settle before its next model step. New user input MUST NOT bypass pending
functions. A late result does not resume an interrupted agent. An explicit
`followup_task` is required. An unresolved hosted wait is a valid waiting state.

## Native public-history reconstruction

Every public-history request MUST explicitly repeat `multi_agent.enabled:true`,
the beta header, Root model, available tools and any current team selector.
Input includes the initial user input, supported final output from each prior
completed response exactly once, and new input at the tail. Original ordering,
item/call IDs, agent attribution and ciphertext must be retained. For SSE, the
authoritative output is `response.completed.response.output`. Clients MUST
append that final array exactly once. Failed, incomplete and partial streams
require reconciliation before continuation.

Reconstruction MUST be pure data processing. Historical collaboration and tool
records MUST NOT dispatch work, run tools, repeat writes or ask a model to fill
in missing facts. The implementation validates bounded bytes, agent counts,
call/result identities, parent relationships, ownership and order. Only
successful spawn records recover children. `fork_turns:all`
inherits only context reconstructable at dispatch, while `none` receives the
assignment. Attributed interleaved outputs MUST NOT be concatenated into Root's
context. Call/result IDs may be paired for model context without recovering
provider-private IDs.

Supported records are `multi_agent_call`, `multi_agent_call_output`, directed
`agent_message`, client function call/result pairs, and attributed `message`,
`reasoning`, `mcp_call`, `web_search_call`, `file_search_call` and
`code_interpreter_call` output. Output status must be omitted or `completed`.
Unsupported output kinds fail. A directed message MUST identify
`author` and `recipient`, with `agent.agent_name` naming the recipient. Its
`enc_msg_br_` content is authenticated for owner and direction. Public
collaboration arguments/results seal message, answer and task text too.
Dispatch/wait/message records describing the same delivery are applied once.
Invalid ciphertext MUST fail. Unsupported or ambiguous
history, duplicate IDs, invalid ownership, unknown results and missing necessary
context return `invalid_history`. The transport MUST NOT downgrade them to
ordinary inference. Only new tail input can schedule new work. History without
new work is rejected.

Private hosted-tool results and hidden reasoning may be absent. Public
observations supply context. New effects require current authority and
confirmed execution evidence. An authorized new read may obtain missing detail,
but a summary cannot
settle an unconfirmed old operation. The server cannot prove that a client
retained every earlier item. Current caller, tool, workspace, team and resource
limits are revalidated. A new public-history Run resets request task counters.
Reconstruction itself adds no model usage, charges or historical tool effects.
Cross-request hard task budgets and execution intent require stored mode.

## Configured teams and execution bindings

`model` is Root's actual model. The sole supported `bitrouter` request member
is `team`, naming an operator-configured team. It is consumed by the gateway and
removed from upstream Native requests. `orchestrator.agents` binds definitions
to `harness: native` and configured models. Other harnesses are unsupported.
`orchestrator.teams` declares Root,
allowed member definitions and explicit local/API-key-ID grants.
Members require configured models. Root uses
the request model regardless of a model in its definition. Native model steps
retain current inference authorization, routing and settlement through the
existing router. A host-only Rust request extension prevents recursive loops.

Within a named team, `spawn_agent` requires `agent`, `task_name`, `message` and
optional `fork_turns`. `agent` MUST name an admitted member. `task_name` names
the logical instance. Repeated use of one definition can create distinct
instances. Models MUST NOT supply command, credential, environment, model or
harness overrides. Without a named team, Native children inherit Root's model
and do not accept a configured-agent selector.

All logical agents can spawn, send, follow up, wait, interrupt and list through
the six hosted collaboration actions. Operating-system permissions are separate.
Follow-up cannot target Root. Self-interruption is rejected. Messages to active
agents enter their next turn, and messages to idle/interrupted agents remain
queued until resumed. A child's completed turn updates its parent once, without
a client-authored follow-up. Resolving mail/wait does not bypass pending tools.

Stored Runs persist the team name, resolved configuration fingerprint and
per-instance definition. Continuation MUST inherit that binding and revalidate
current grants. Explicit team replacement, member/configuration drift
or revoked authority MUST stop before new dispatch. Configuration is startup
only. Native public-history requests establish new current bindings.
History identifying a configured member MUST repeat `bitrouter.team` and fails
with `invalid_history` when that selector is missing.
Earlier configuration and permission remain unverified.

## Scheduler, storage and delivery

Stored snapshots have one process owner, an explicit format discriminator and
atomic publication. Model/hosted-effect intent precedes dispatch. An unresolved
model reply or effect cannot continue automatically after restart. Recovery
reads synchronize with scheduler completion. Observed remote errors are
confirmed results. Timeouts and lost replies can hide completed effects and
require reconciliation. A snapshot alone provides no global idempotency or
exactly-once guarantee across retries/forks from one parent.

Defaults independently bound four concurrent model calls and 16 hosted-tool
jobs. Read-only Native hosted tools may overlap. Exclusive writes, shell and
conservatively classified MCP effects serialize. Ready model work MUST NOT wait
for unrelated tool I/O. Nested Native-search model work shares budgets and
slots. `parallel_tool_calls:false` limits a Native model step's tool admission.
Independent agents retain their concurrency. Stored task budgets and each
Native agent's
`server_tools.max_iterations` survive continuation. Parallel calls in one model
step use one hosted-tool round. Zero prevents dispatch. Observed hosted-tool
error-text/error-JSON results count toward the consecutive-error budget.

Native local tools require an explicit deployment workspace/caller grant.
Read-only is default. Writes and sandboxed shell require separate operator
permission. Prompt/project instructions cannot enlarge it. Current caller
authorization precedes hosted effects. Tenant credentials retain execution
permission on a current binding. Revocation fences Native hosted tools.
Client functions stay client-executed and provider-native tools stay
provider-hosted. A matching client tool name never grants hosted authority.

SSE preserves supported item/content lifecycle, identities and attribution.
Valid partial text and incomplete details MUST NOT be turned into successful
completion. Usage counts this response's observed model work. Any unknown
fragment makes aggregate usage unknown.

Admission uses `invalid_history`, `legacy_checkpoint_unsupported`,
`unsupported_value` (`param=store` for a stored parent with `store:false`).
Streaming failures after
headers are failed terminals. Headers cannot change after delivery starts.
Unknown effects use `recovery_required`.
The [user guide](../../../docs/orchestration.md) provides configuration, client
examples and error handling.

## Compatibility and migration

Old `enc_br_` whole-Run ciphertext is rejected before replay or model dispatch
with `legacy_checkpoint_unsupported`. New clients retain complete supported
public history and genuine `enc_msg_br_` messages instead. The two ciphertext
formats are distinct. Missing old public history cannot be recovered by
passing the legacy snapshot to the new API. Stored Run continuation remains
subject to current authority, supported format and recovery checks.

Older configuration readers reject new team configuration fields.
Remove them before downgrade and keep binary, configuration and state matched.
Clients consuming the new output must support public-history continuation.
The SDK adds
the beta header for recognized Multi-agent/public-history/stored-parent
requests. Clients still supply required controls, tools and complete history.
No automatic retry or history accumulation is promised.

BRO and its CLI/ACP launcher, legacy advisor/subagent/Fusion paths, automatic
skill selection and verification-command workflow remain retired. Old BRO data
is untouched and not imported or replayed. WebSocket, Conversations, background
Responses and compaction remain unsupported. Compaction is tracked by
[#1153](https://github.com/bitrouter/bitrouter/issues/1153).

Verification: [HTTP/SSE delivery](../../../apps/bitrouter/src/orchestrator/http_tests.rs),
[pure Native reconstruction](../../../apps/bitrouter/src/orchestrator/replay.rs),
[team binding and selection](../../../apps/bitrouter/src/orchestrator/team.rs),
[configuration validation](../../../apps/bitrouter/src/config/orchestrator.rs),
[stream projection](../../../apps/bitrouter/src/orchestrator/streaming.rs),
[task continuation/recovery](../../../apps/bitrouter/src/orchestrator/tests.rs),
[local tool tests](../../../apps/bitrouter/src/main/local/tools/tests.rs),
[packaged execution](../../../apps/bitrouter/tests/orchestrator_process.rs)
and [SDK beta-header selection](../../../crates/bitrouter-sdk/tests/gateway_http.rs).
