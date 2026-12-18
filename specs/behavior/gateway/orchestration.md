# Server-owned Responses orchestration

The BitRouter application owns the agent tree, histories, mailboxes, model
intents and hosted tool intents. Its transport authenticates a current caller
before creating, reading, deleting, continuing or injecting into a response.
An opaque response ID, agent name or client-supplied agent field grants no
access. Native model steps traverse the existing inference authorization,
routing and settlement path; a host-only Rust request extension prevents a
second server loop from executing those steps' tool calls.

Multi-agent requests require `OpenAI-Beta: responses_multi_agent=v1`. The
implemented profile follows the upstream [Multi-agent guide](https://developers.openai.com/api/docs/guides/responses-multi-agent)
for hosted calls, call outputs, agent attribution and client function-result
handoff. Ordinary native requests without Multi-agent or explicit stored
orchestration retain their existing behavior.
Native Responses requests retain their 48 MiB admission ceiling; the configured
orchestration byte limit applies only after the transport selects orchestration.
Opaque replay checkpoints select orchestration even when the request omits
`multi_agent`. Stored and opaque continuations inherit that policy and require
the beta header before accepting new input when Multi-agent is enabled.

A response completes when runnable work is exhausted or agents need client
function outputs. This terminal does not by itself mean the entire task is
finished. Function results match an outstanding call ID and resume its issuing
agent; unknown or duplicate results fail before model dispatch. A new user
turn cannot skip outstanding functions. The model and multi-agent policy are
inherited when continuing stored state.
Resolving a hosted wait does not release an agent's pending client or hosted
functions. All outstanding results must arrive before another model turn starts.

The scheduler owns `spawn_agent`, `send_message`, `followup_task`, `wait_agent`,
`interrupt_agent` and `list_agents`. Root and child contexts remain separate.
An interrupted dispatch releases its agent before a follow-up starts. Returning
a late client function result does not by itself resume an interrupted agent.
A child's completed turn wakes its idle parent or queues a turn-boundary update
for a running parent, so HTTP tool handoff can resume root synthesis without a
client-authored follow-up prompt.
Messages to an active agent enter its next model step. Messages to an idle or
interrupted agent remain queued until a turn is started or resumed.
Client-visible hosted items are not client-executable functions. Agent-marked
output items and SSE events retain their attribution. Final response output
is authoritative for hosted replay items. `store: false` emits encrypted,
owner-bound replay state instead of retaining a readable response snapshot.

Snapshots have one process owner, an explicit local format discriminator and
atomic publication. Model and hosted-effect intent precede dispatch. A lost
model reply or unconfirmed hosted effect cannot be replayed through
`previous_response_id`. Budgets span the whole tree and its continuations;
usage covers the current response's observed model work. A missing upstream
usage fragment makes aggregate usage unavailable rather than claiming zero.
Recovery reads synchronize with scheduler completion, so polling cannot replace
a terminal snapshot with a stale in-progress projection. Hosted-tool timeouts
and transport failures retain unconfirmed intent and require reconciliation;
an observed remote error response is a confirmed result.
Ordinary native server-tool loops count returned error-text and error-JSON
results toward their existing consecutive-error budget.
Each agent also honors `server_tools.max_iterations` for hosted-tool rounds,
counting parallel calls from one model step as one round. This allowance survives
continuation alongside the task budgets; zero prevents hosted-tool dispatch.

Local tools require a deployment-configured workspace and caller grant. They
use the migrated bounded, handle-relative tool implementation and sandboxed
shell. Read-only is the default; writing and shell require explicit operator
authorization. Request bodies and project instructions cannot change this
grant. Current caller authorization is checked before hosted effects.
Tenant credentials must retain execution permission on a current binding;
reducing that grant fences orchestration and hosted tools.

WebSocket `response.inject` accepts only pending function outputs for a
response created by that connection. The server acknowledges committed input
with `response.inject.created`. If completion wins the race, the failure
returns the input for a subsequent continuation. An observer's disconnect or
failure to consume events does not prove successful execution.

Background execution, Conversations and compaction remain unsupported in this
profile. Explicit requests fail before dispatch. SSE is emitted at model-step
boundaries. These limitations are part of the advertised compatibility scope.
See the [user guide](../../../docs/orchestration.md) for configuration and examples.

BRO is retired by this change. Its local tools move into the BitRouter
executable and its former client/workspace ownership is replaced by this
server-owned interface. The old CLI, ACP adapters, automatic skill selection
and verification-command workflow are not shipped. Old checkpoints are not
silently converted. Earlier release tags retain their matching implementation
and documentation; no old data is removed or replayed by this migration.

Verification: [task continuation and recovery](../../../apps/bitrouter/src/orchestrator/tests.rs),
[migrated local tool tests](../../../apps/bitrouter/src/main/local/tools/tests.rs)
and [packaged server execution](../../../apps/bitrouter/tests/orchestrator_process.rs).
