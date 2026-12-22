# Responses context compaction

This is the gateway project's initial compaction profile, following
[the Responses compaction guide](https://developers.openai.com/api/docs/guides/compaction).
The consumer is a single-conversation Responses client or an orchestrated
Multi-agent task. The existing BitRouter application owns the implementation;
compaction does not introduce a package, a model-callable tool or a transcript
service. Without native compaction, BitRouter generates text continuation
memory through its authenticated inference gateway. Explicitly qualified
Anthropic Messages routes can instead use native on-demand and threshold
compaction through these same three Responses entry points.

## Entry points

| Entry | Admission and completion |
| --- | --- |
| `POST /v1/responses`, `context_management: [{"type":"compaction"}]` | Opt in for a single conversation. Compact before a model step when its input reaches the threshold, emit a compaction item and continue inference. JSON and SSE use the same runtime. |
| Final `{"type":"compaction_trigger"}` in create input | Exactly one final trigger, with optional nonempty `id`. Compact immediately and finish the ordinary Response without generating a task answer. It does not enable future automatic compaction. |
| `POST /v1/responses/compact` | Return JSON `response.compaction` with the complete next input window and this operation's complete observed usage. No task generation, executable tools or readable Run snapshot. |

Multi-agent implicitly enables automatic compaction for root and descendants.
Explicit threshold controls apply independently to each agent. Omission on a
continuation inherits policy; null/empty resets Multi-agent to its implicit
default and disables single-conversation automatic compaction. An empty/null
ordinary request without another selector retains native routing.

`compact_threshold` is a positive integer. Unknown/duplicate policy fields and
thresholds above the selected target's safe input budget fail. A trigger takes
precedence over automatic scheduling, so it causes one forced operation.
Multi-agent explicit triggers, agent-targeted triggers and standalone
Multi-agent sources/checkpoints are not qualified and MUST fail.

Compaction-only selection grants no local tools. For an otherwise ordinary
request, omitted/null `store` resolves to false; explicit true opts into storage.
Existing stored/Multi-agent/whole-Run replay profiles keep their persistence
defaults and currently authorized tool eligibility. Summary jobs inject no
executable tools, even when their caller has deployment-local grants.

The standalone request has its own strict DTO: `model`, `input`, optional
`previous_response_id`, `instructions`, `reasoning` and `tools`. Arbitrary create
fields, including `stream`, `store`, `context_management` and `conversation`,
are rejected. Forced summary output currently supports plain text; incompatible
effective structured output formats fail before summary inference.

## Qualified targets and admission

The generic summary backend requires a static native Responses route with declared
`input_token_counting: responses`, a positive `token_limits.context_window`,
and a bounded output allowance. A configured maximum output limit is enforced
on the actual outbound body when the caller omits one. An independently
declared input limit also applies. The route's
[`/responses/input_tokens` contract](https://developers.openai.com/api/reference/resources/responses/subresources/input_tokens/methods/count)
counts the fully rendered input, including instructions and injected tools.
Count responses are bounded and validated; missing evidence fails before
inference. BitRouter does not substitute character/byte estimates.

Route policies/request checks, dynamic body shaping, remote Executions,
tenant-managed execution, native video, imported provider continuation and
other undeclared wire/counting combinations are not qualified.
They fail visibly, rather than falling through to unchecked
inference. This is a compatibility change for Multi-agent routes that formerly
worked without explicit limit/accounting declarations. Ordinary unselected
native requests retain existing routing and fallback.

With exact count `C`, combined window `W` and enforced output allowance `O`,
safe input is `B = min(max_input_tokens when declared, W - O)`. It must be
positive. Automatic threshold `T` defaults to `floor(0.70 * B)`.
The planner aims for half of `T` in automatic mode or 35% of `B` in forced
mode, preserving protected context even when that desired size is impossible.
The summary output allowance is bounded by that desired size, the admitted
output allowance and 4096 tokens. These are initial calibration defaults,
not a claim of evaluated recall quality.

Every compaction and normal compaction-aware JSON/SSE model step binds its
actual rendered body, physical target, credential/account headers, limits,
output allowance and source identity. After acquiring its model slot it
revalidates before inference. A changed binding is not dispatched. The gateway
does not create inference ledger or trajectory-capture records for counting
preflight; actual child sends retain their ordinary accounting and evidence.
The gateway disables inference fallback, auth-refresh retries and HTTP client retries for
these steps. A checked target A cannot silently send a task to target B after
compaction. Nested model work also uses prepared single-attempt dispatch.

The typed outcome distinguishes:

- `NotDispatched`: no inference send; release only its unused reservation.
- `Observed`: authoritative terminal or definitive rejection, retaining
  available status, usage and gateway request/receipt evidence.
- `Unconfirmed`: execution may have started; keep intent, charge its allowance
  and fence continuation/retry. A timeout, malformed reply or ambiguous 5xx is
  not turned into a definitive rejection by the internal HTTP bridge.

Actual token reduction is asserted only for comparable exact counts here.
Future upper-bound backends must distinguish decreasing a bound from proving
actual token reduction and qualify their framing uncertainty separately.

### Anthropic native profile

An operator can opt a static Messages model into one of these native backends:

```yaml
input_token_counting: messages
compaction_backend: anthropic_on_demand # or anthropic_threshold
token_limits:
  context_window: 100000
  max_output_tokens: 4096
```

Limits above are illustrative. Verify the actual model/account's limits and
support for both native betas before enabling either preference. Omission of
`compaction_backend` retains generic qualification; provider names and counting
flags alone do not enable native compaction. Version `2026-10-21` and betas
`compact-2026-09-04,compact-2026-01-12` are bound to this initial profile;
conflicting provider beta headers fail before inference.

| Backend preference | Automatic create | Trigger and standalone |
| --- | --- | --- |
| `anthropic_on_demand` | BitRouter compares the count estimate with its threshold, then requests native `compaction: {"type":"summarize"}` before task inference. | Native on-demand; no task inference. |
| `anthropic_threshold` | At thresholds of at least 50,000, send native `compact_20260112` with `pause_after_compaction:true`. If the API compacts, install its memory atomically, restore the retained tail and continue the task. If it does not compact, its response is already the task result. | Native on-demand; no task inference. |

Thresholds below Anthropic's 50,000 minimum use on-demand. A request carrying
a signed on-demand block cannot use native threshold compaction, so automatic
continuations of that memory also use on-demand, regardless of the configured
preference. There is no speculative threshold send followed by a fallback.
Each paused summary and task continuation consumes its own cumulative model
call allowance and observed usage.

`/messages/count_tokens` returns an **estimate**, not an exact count or a bound
on error. The same `B` and `T` arithmetic supplies scheduling limits, but local
admission and measured progress are explicitly labeled estimated. Provider
context rejection remains authoritative. Revalidation permits estimate variance
only for the identical authenticated physical target, body, output allowance
and declared limits, and still rejects estimates above `B`. No safety margin or
claim of actual token reduction is inferred. Original context remains intact
if the candidate does not reduce this estimate, fit `B` and fall below `T` in
automatic mode. There are no paid retries to improve an estimate or summary.

Native on-demand sends the same system prompt and tool definitions with the
closed old prefix selected by the planner. Native threshold summarizes its
ordinary request and pauses; BitRouter retains protected/recent turns when
publishing its replacement window. A valid summary has exactly one nonempty
`compaction` block and stop reason `compaction`. On-demand additionally requires
its signature. Replay preserves signed content and signature exactly, first in
Messages, and pins its physical authority. Native blocks are private history
inside authenticated context capsules; caller-authored private markers reject.
Preserve the complete native block, including opaque `encrypted_content`,
without inspecting or rewriting that metadata. A streamed `compaction_delta`
replaces the summary snapshot rather than appending text. Its omitted metadata
retains the previous value; explicit null clears it, matching the
[official streaming accumulator](https://github.com/anthropics/anthropic-sdk-typescript/blob/main/src/lib/BetaMessageStream.ts).
Unsigned threshold summaries remain native blocks for threshold requests.
For an ordinary task or an on-demand transition, their readable text is
materialized as ordinary assistant history, without inventing a signature.

This initial native profile supports text and client function definitions and
results, top-level instructions, and disabled thinking. Omitted reasoning is
disabled on the actual outbound request; explicit non-`none` effort fails.
Caching, thinking/opaque blocks, media, provider server tools/MCP, and input
system/developer messages are not qualified. Use top-level `instructions`.
These restrictions apply to both summary and task requests under this profile.
On-demand summary output is capped at 4096 tokens; native threshold uses the
task's admitted output allowance. Models needing longer summaries can fail
safely as incomplete; no recall or completeness guarantee follows from the cap.

Native usage sums `usage.iterations`, including summary and message work,
without adding the overlapping root counters. Cache counters must be observed;
missing totals/details stay unknown. The disabled-thinking request justifies a
zero reasoning counter. JSON and SSE require authoritative terminal evidence;
partial or malformed streams retain uncertain intent and fence continuation.
Signed blocks are not copied into public child-dispatch evidence.
Native single-conversation output does not synthesize Responses message
`phase`, which has no Messages replay form. Caller-authored phase metadata
still receives ordinary conversion admission; it is not silently stripped.

Provider contracts: [on-demand](https://platform.claude.com/docs/en/build-with-claude/compaction-on-demand),
[threshold](https://platform.claude.com/docs/en/build-with-claude/compaction-threshold),
and [estimated token counting](https://platform.claude.com/docs/en/build-with-claude/token-counting).

## Planning, state and commit

Agent histories remain independent. V2 records generated group identities and
native/public call mappings, including completed exchanges. Retain the latest
two complete tracked groups, high-priority instructions, unresolved exchanges
and unsupported media/opaque units. Imported histories use conservative closed
exchange units; they do not acquire guessed exact step boundaries. An ambiguous
or indivisible segment can prevent progress. Public call IDs must be
unambiguous; native IDs can repeat in different tracked steps.

Summaries contain visible historical data only, labeled as assistant history.
They never become system/developer authority or recreate a tree, mailbox,
pending map, budget or tool grant. Previous memory is summarized once and
replaced. Summary inference has no executable tools, recursive compaction or
accidentally inherited business output schema. An incomplete, empty, oversized,
tool-proposing or non-progressing candidate MUST NOT replace history.

Before committing, recheck the source history/generation/control identity,
current parent status and cancellation. The candidate must fit `B`, reduce the
same target/count's input and, in automatic mode, fall below `T`. Commit the
candidate, retained metadata, accepted-child marker, output and usage against
the latest locked Run. Forced completion is in that same atomic publication.
A stale clone cannot overwrite another agent's successful context or intent.

Each response has an admission mode/completion phase. Each summary or normal
model step has a unique child identity, parent/agent/source binding, independent
phase, reservation, dispatch evidence and accepted generation when applicable.
Repeated same-agent compactions do not share a scalar accepted marker.
Recovery checks every unresolved child and effect. An admitted forced response
without an accepted committed terminal fails as interrupted; it cannot recover
as an empty completed response merely because no uncertain intent exists.

Automatic mode can continue unchanged after an observed/discarded failure only
when the unchanged original source/target still fits its qualified count
(estimated for native Messages). Native threshold failures do not switch to an
on-demand retry. It suppresses another paid
attempt for the same failed source/rendered plan. Unknown work always fences
the parent. Forced failure never runs the task or returns an unchanged window
as successful compaction.

Model-call budgets are cumulative within one continuation branch, across its
agents and nested work. Forked stored successors and repeated old checkpoints
inherit the consumed prefix and are separately charged; there is no global
lineage budget or new idempotency promise. Standalone has its own bounded
request allowance and never debits its source Run. Gateway quotas remain the
shared spending control.

## Controls, canonical windows and replay

Normalize supported `configuration_update` records into typed effort/format
state, consuming the raw records. Latest effort and format merge independently.
Automatic compaction emits one fresh merged update immediately after its
compaction item. Neither override is hidden in the capsule. Supported
`additional_tools` function declarations have a separate normalized snapshot;
automatic capsules carry it once. Declarations never enlarge host grants.

Forced trigger summaries use the effective settings, then clear historical
overrides and dynamic declarations from both stored and replay state. They emit
no fresh update. Standalone rejects visible configuration updates and active
stored overrides, consumes declarations and omits their active snapshot from
the returned window. Request-level tools are request-scoped on v2 and must be
supplied again. Stripping visible updates from an input-only automatic window
does not leave secret effort/format authority to resurrect.

Single-conversation create capsules contain effective context and passive
group/call metadata, not a Run or hidden scheduler state. They support full
history replay and replay starting at the latest create compaction boundary.
Standalone capsules contain only their memory component: preserve the entire
returned canonical window, including retained input messages/calls/results.
Its object ID is not a stored Response ID. Canonical stored call/result export
uses matching public call IDs, never guessed native mappings.
Opaque context combined with native/public call-ID translation is not yet
qualified for standalone export.

Capsules are versioned, deployment/owner/model-bound opaque data. Retained
provider-private reasoning, files and native references additionally require
the verified physical affinity captured by their owning step. Unknown imported
affinity fails rather than translating or replaying the blob elsewhere.
Finalized Multi-agent `store:false` replay still requires the whole-Run
checkpoint and beta header; a context capsule alone does not restore its tree.

A standalone stored source is read through immutable `Store::load`, not a
mutating recovery helper. It must be completed, single-conversation, authorized
and free of pending calls, waits, mailbox work and unresolved effects. Unresolved
sources reject even if the new body supplies results. Success/failure never
writes source history, status, counters, usage or recovery metadata.

Missing required usage totals/details remain unknown. Standalone succeeds only
with complete observed totals and cached/cache-write/reasoning counters; no
missing counter becomes zero. An incomplete create aggregate is `usage:null`.
The standalone DTO preserves heterogeneous input/output items without a text
conversion. Retained messages use structured content, identity and status.

## Compatibility and verification

New readers import v1 conservatively and retain v2 compatibility. Generic
compaction writes `bitrouter-orchestrator/2`; native work writes
`bitrouter-orchestrator/3` and native capsules use `bitrouter-context/2` instead
of the generic `/1`. Older readers reject the new versions rather than silently
dropping provider memory. Downgrades require the
matching binary/state expectations; compaction does not reconstruct deleted
transcripts, rotate keys, remove snapshots or migrate BRO data.

New costs are summary inference and counting traffic. No live-provider recall
or latency guarantee follows from deterministic tests. Additional native
providers and counting/profile combinations need separate qualification.
WebSocket, background work and Conversations remain outside this profile.

Verification: [planner/lifecycle/replay tests](../../../apps/bitrouter/src/orchestrator/compaction/tests.rs),
[HTTP/SSE transport](../../../apps/bitrouter/src/orchestrator/http_tests.rs),
[prepared target changes and fallback fencing](../../../apps/bitrouter/src/gateway/pipeline/tests_compaction.rs),
[shipped server and SDK process tests](../../../apps/bitrouter/tests/orchestrator_process.rs)
and [wire DTO/schema tests](../../../crates/bitrouter-ai/src/protocol/schema_tests.rs).
