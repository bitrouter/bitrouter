# Streaming tool loop

Pi and the AI SDK complete three streaming generations. In the deterministic
suite the first two generations ask the client to read different files. The
fixture sends its final reply only after it receives both results under their
original call IDs. All four combinations of Responses and Messages on the
client and provider sides run for each client.

The two-Core suites run `bitrouter serve` twice. The inner Core hosts a
Control-published deployment. Pi reaches it through a file-configured outer
provider, and the AI SDK through a Control-published outer provider. Each outer
provider owns its remote tenant key. Each generation creates a distinct PUT
with one inner provider attempt. The suites compare tool definitions, call
IDs, arguments, results, delivered text, terminal status and token usage across
the two HTTP boundaries. They check the client credential cannot read the
inner receipt in the deterministic suite. Both suites
then compare the inline receipt with a later authorized read. Repeating a mock
submission returns the original location. Changing its input or submitting to a
fenced ID returns a conflict. The optional feed returns the same receipt revisions
or the specified `501 feed_unavailable` response.
The first two receipts record `tool_calls`; the final receipt records `stop`.
The mock and live suites run each client with streaming Responses and Messages.
In the live suite a client must read a fresh marker and write it back in a
separate tool step. The prompt does not contain the marker.

The [hosted sandbox suite](sandbox-executions.test.ts) gives only the
file-configured outer Core a Docker `server_tools.sandbox`; the inner Core
hosts the tenant deployment. A raw HTTP client declares the hosted tool:
Responses `shell` with `container_auto`, or Messages
`code_execution_20260120`. Each protocol runs streamed and as JSON, with the
same protocol on the provider side. It runs once with the function dialect
and once with the outer model flagged `client_shell` or `client_bash_editor`,
whose target gets the vendor's native client tools. The scripted upstream
calls the injected tools. On Responses it calls `shell` twice, as function
calls or native `shell_call` items. On Messages it calls `bash`, then the
`str_replace_based_edit_tool` `view` command. The first command writes a
kernel-generated UUID to a file and prints the container's host name; the
second reads the file back. The client must see the hosted rendering in one
container. On Responses that is a completed `shell_call` with a
`container_reference` and its `shell_call_output`, numbered densely across
the turns of a stream. On Messages it is `server_tool_use` blocks with their
results and the response `container` with its expiry. The host name must
match the only container carrying the run's label. A second request replays
the first response with a new message in the same container and reads the
file again. Every upstream request carries only the injected client tools,
never the hosted tool, the Messages `container` or the gateway container id.
Each result reaches the upstream as an ordinary client tool result of its
original call. The replay rebuilds exactly the calls, arguments and results
the upstream produced and saw. All five turns are admitted executions with
their own succeeded receipts, finishing with `tool_calls` after each call.
A mixed case declares the client's own `lookup` function too, and its
scripted upstream calls the sandbox and `lookup` in one turn. The client
must see the hosted call and its result beside its own call, as the only
call to answer. It replays the response with its result, and the upstream's
second request must hold the turn the gateway would have built: both calls
in their order in one assistant turn, then the sandbox's result, then the
client's. The two turns' receipts finish with `tool_calls` and `stop`.
Docker is an optional prerequisite: without a usable `docker` or the image
(`BITROUTER_TEST_SANDBOX_IMAGE`, default `debian:bookworm-slim`) the cases
report skipped, not passed. The suite never pulls images; the gateway CI job
pulls the default image before the behavior tests. The suite removes the
containers it labeled.

The [SDK client suite](sandbox-clients.test.ts) runs the vendors' own
clients on the same arrangement, streamed and as JSON. The JS Agents SDK
runs an agent with a `container_auto` `shellTool` against a target flagged
`client_shell`. Its upstream calls `shell`, then `apply_patch` to create a
file. Each run must finish with one HTTP request and execute nothing locally.
The SDK sees both calls as completed hosted `shell_call` items in one
container; the patch is shown as an `apply_patch` heredoc. The agent then
replays its run history with a `container_reference` `shellTool`, and the
replayed command reads the marker and the patched file. The Anthropic SDK
sends `code_execution_20260120` to a function-dialect target, whose upstream
calls `bash`, then the editor's `create` command. It reads the hosted blocks
and the container from `messages.create` or from the stream's final message.
It sends them back with the container, and the replayed command reads both
files. The client pins `anthropic-version: 2023-06-01`: the outer Core
forwards the client's version through Executions, and the inner Core admits
only that version, not the SDK's default `2026-10-21`. For both clients,
the upstream sees only the injected client tools, and the replay reaches it
as exactly the calls and results it produced and saw. Every turn leaves its
own receipt. Docker is required as above.

Run `bun run test:behavior` for deterministic coverage. Run
`bun run test:behavior:live` only with the explicit live consent, dedicated
credential and finite command-wide limits described below.
The [harness](harness.ts) selects the gateway, fixture and Node binaries.

## Native DeepSeek compatibility

The [public HTTP suite](deepseek-http.test.ts) uses explicit, synthetic local
provider/model configurations rather than freezing registry model counts. The
[native fixtures](deepseek-http-fixtures.ts) are served by the same
[Rust fixture](../../../helpers/behavior-upstream/src/script.rs) as the existing
client-loop framework. Every request still traverses the gateway's codecs,
conversion checks, routing and downstream rendering; there is no raw JSON
gateway bypass.

The suite checks these approved feature obligations:

| Boundary | Observable check |
| --- | --- |
| Chat Completions | Three generations replay assistant reasoning and tool IDs/results, strict function schemas, JSON mode and image input. Explicit final-assistant `prefix:true` selects a configured supporting Beta route; ordinary Chat retains its route. Invalid placement and unsupported targets fail before send. |
| Messages | Unsigned DeepSeek thinking, deferred definitions, `tool_reference` results, mid-history `tool_addition` and image-bearing results survive complete-history replay. Strict Anthropic targets reject unsigned thinking. JSON and SSE fallback rendering uses the actual serving target's dialect. |
| Responses | Full inline `reasoning_text`, client `tool_search_call`/`tool_search_output`, custom `apply_patch` literal input and matching output, image results and strict JSON schema survive. Unproven reasoning IDs are removed from full-inline upstream replay, not granted replay authority. Stateless targets reject ID-only `previous_response_id` and `conversation` before send, including returned public IDs. Stateful providers retain real server-executed tool-search calls/results, following text and mapped native continuation. |
| All three streams | Gateway-generated public response/message IDs and named native events remain coherent, without assuming they equal private upstream IDs. A valid terminal appears once and EOF never fabricates success. Chat may close an explicit error with `[DONE]`, but must not emit a successful `finish_reason`. Cache usage counters survive JSON replies; optional zero-valued counters may normalize to absence. |
| Model capabilities | Synthetic Flash targets explicitly advertise `image_input`/`file_input`. Pro-like native targets without `image_input` reject user and tool-result images before send; opaque uploaded IDs retain their distinct file capability and affinity rules. |
| Uploaded references | An existing provider file ID cannot cross provider affinity, survives a provider-qualified route and does not introduce a gateway Files API. |
| HTTP request size | Ordinary inference bodies between 16 and 48 MiB reach protocol validation; bodies above 48 MiB are rejected before provider dispatch. |

These cases are executable acceptance tests, not evidence that optional live
clients or upstream features have been run successfully. A feature branch may
remain red until its matching production implementation is integrated. Normalized
usage accounting also has Rust codec/pipeline coverage; this HTTP suite checks
semantic fields and counters rather than blanket JSON equality or treating cache
counters as extra tokens. Native stateful provider continuations and uploaded
file references use the existing explicit `provider:model` route selector.

Focused deterministic entry points (no provider credential or global client
installation):

```sh
bun install --frozen-lockfile
cargo build --locked -p bitrouter -p bitrouter-behavior-upstream
BITROUTER_TEST_NODE="$(command -v node)" bun run test:behavior specs/behavior/streaming-tool-loop/deepseek-http.test.ts specs/behavior/streaming-tool-loop/real-client-harness.test.ts specs/behavior/streaming-tool-loop/real-client-evidence.test.ts
cargo test --locked -p bitrouter-behavior-upstream
```

## Controlled live verification

The [native API live matrix](native-api.live.test.ts) compares a direct official
DeepSeek request with the same obligation through the real gateway. Both lanes
cross the same [bounded provider boundary](live-provider.ts); "direct" means
without gateway conversion, not without budget enforcement. The initial model
is **`deepseek-flash`**, with thinking explicitly disabled:

The API baseline uses `temperature: 0` and eight fresh hexadecimal characters
for ordinary replies and Prefix continuation. The Prefix prompt gives the
complete one-field target object and starts the assistant message inside the
marker string. Both lanes must reconstruct that exact object. A malformed, changed or missing marker fails; the fixture never
accepts only a prefix. Long-string transport fidelity remains covered offline,
and the tool workflow retains its longer, unprompted marker. Earlier live
32-character echo failures remain failures, not retroactive passes. The
`nonce8-t0` evidence case names distinguish the revised baseline; zero
temperature reduces sampling variability but does not guarantee determinism.

| Case | Obligation | Upstream requests without retries |
| --- | --- | --- |
| Each of Chat, Messages and Responses, JSON and SSE | A fresh marker arrives in valid JSON; streaming text and native completion agree; input/output usage is observed | 2 per case, one per lane |
| Chat tool workflow, JSON | Three generations read an unprompted marker, write it through a distinct tool/result ID and return the exact value | 6 across both lanes |
| Chat Prefix | The final `prefix:true` assistant message actually continues into valid marker JSON; the gateway retains the native returned-prefix convention | 2 |

All Chat calls use the official `/beta/chat/completions` target. These tests
do not certify mixed ordinary/Beta routing, thinking-enabled replay, streaming
Chat tool arguments, images, tool search or every failure shape. The existing
Pi/AI SDK cases exercise streaming Messages/Responses tools; optional coding
clients additionally exercise real edits and session resume.

Budget enforcement is **not filesystem isolation**. The legacy Pi live CLI
exposes built-in `read`/`write` with `--no-approve`; a temporary cwd and sanitized
environment do not confine those tools to that directory. Do not select its
live cases on a workstation holding unrelated code or credentials. They need a
separately isolated disposable environment before live acceptance; adding
fixture-only tool enforcement remains follow-up work. The first paid comparison
below uses only host-controlled synthetic requests, not a coding agent.

The [launcher](run-live.ts) creates a private, fresh [shared ledger](live-budget.ts)
for **the entire command**, including every case, lane, Core, client invocation
and resume. It cannot replenish a case's quota. Configure:

| Variable | Meaning |
| --- | --- |
| `BITROUTER_BEHAVIOR_LIVE=1` | Explicit consent; a credential alone never enables calls |
| `DEEPSEEK_BEHAVIOR_API_KEY` | Dedicated live credential, supplied securely through the test process environment |
| `BITROUTER_BEHAVIOR_MAX_REQUESTS` | Total upstream attempts, 1–64, including ambiguous network failures |
| `BITROUTER_BEHAVIOR_MAX_TOOL_TURNS` | Total requests replaying any native tool output, 0–request limit |
| `BITROUTER_BEHAVIOR_MAX_OUTPUT_TOKENS` | Maximum output allowance for one upstream request, 1–32768 |
| `BITROUTER_BEHAVIOR_MAX_RESERVED_OUTPUT_TOKENS` | Sum of admitted output allowances, 1–1048576; never refunded or replaced by actual usage |
| `BITROUTER_BEHAVIOR_LIVE_TIMEOUT_MS` | Optional command-wide admission/in-flight deadline; default 600000, maximum 900000 |

Tool-turn counting is deliberately conservative: a resumed user request that
still includes old tool results also consumes a tool turn. Input is bounded by
**UTF-8 request bytes, not an invented token estimate**: 256 KiB per request and
the lesser of 4 MiB or `request limit × 256 KiB` in total. Responses are bounded
to 4 MiB; each provider request has at most 60 seconds, within the global deadline.

The provider boundary rejects an excessive explicit output cap. When a client
omits one, it visibly injects the operator's per-request cap and records
`capApplied: true`. This is an intentional **test policy**, not production
gateway behavior or evidence that the stock client sent that cap. Raw API cases
require their explicit caps and Prefix flags to survive; safety defaults cannot
hide their loss. Multiple completions, background generation, provider-executed
tools, media/uploaded references, stateful Responses and different models/targets are outside this initial
bounded suite. There are no relay retries or followed redirects. A failed case,
upstream failure or exhausted limit stops subsequent provider calls across files.
Client/library retry attempts cannot obtain another paid upstream attempt.
The live runner also stops test execution after its first failure; remaining
cases are unverified, not implicitly successful.

The Pi live fixture explicitly sets its model's `maxTokens` to the approved
per-request output allowance, instead of inheriting Pi's larger default. This
is fixture configuration, not a provider-side rewrite of an excessive client
request. The provider boundary still rejects every explicit cap above the
allowance. [Offline cap regressions](live-provider.test.ts) cover both
Messages and Responses without paid calls.

The Pi Responses model also sets `samplingParams.reasoning.effort` to `none`.
Pi's model capability flag `reasoning: false` alone does not serialize that wire
policy. The [pinned Pi serializer checks](live-pi-config.test.ts) capture initial
and tool-followup payloads before transport and block all network calls.
If an upstream nevertheless returns unproven summary-only reasoning, its
third-turn replay still fails before another upstream send; complete inline
reasoning remains replayable. The [three-turn gateway regressions](responses-live-history.test.ts)
verify both outcomes with synthetic local replies. No client or gateway silently
discards reasoning to make a tool loop pass. Thinking-enabled Pi workflows are
outside this thinking-disabled fixture's certification.

**These are resource limits, not a hard monetary cap.** Input, reasoning,
provider tariffs and potentially continued work after disconnect still matter.
Use a dedicated low-balance account or provider-enforced spend controls where
available. Cancellation is best effort and does not refund a reservation.

Prepare the binaries/dependencies as above. After the operator approves the
model and allowance and securely supplies the dedicated key, this smallest
JSON comparison permits **two requests and 512 reserved output tokens total**:

```sh
BITROUTER_BEHAVIOR_LIVE=1 \
BITROUTER_BEHAVIOR_MAX_REQUESTS=2 \
BITROUTER_BEHAVIOR_MAX_TOOL_TURNS=0 \
BITROUTER_BEHAVIOR_MAX_OUTPUT_TOKENS=256 \
BITROUTER_BEHAVIOR_MAX_RESERVED_OUTPUT_TOKENS=512 \
bun run test:behavior:live specs/behavior/streaming-tool-loop/native-api.live.test.ts \
  -t 'native live chat_completions JSON:'
```

Increase allowances deliberately before selecting another case; do not start the
whole matrix with that two-request allowance. Use the package command, not
Vitest directly: it owns the global ledger and always writes sanitized JSON to
`target/live-evidence/<run-id>.json`, including disabled/failed runs. Evidence
contains limits, source counters, completion/status metadata, cap injection,
verification results, runtime/build identity and pinned client versions.
It contains **no authorization, prompt/response text, tool arguments or raw
provider error messages**. The runner deletes its private ledger afterward;
fixture/gateway/client homes are also temporary. A transport success alone
cannot produce a verified pass, nor can a zero-call or all-skipped active run.

The [shared assertions](native-live-cases.ts) are exercised through the real
gateway and an injected local transport in the
[offline oracle tests](native-live-cases.test.ts). The
[budget tests](live-budget.test.ts) and
[provider-boundary tests](live-provider.test.ts) check cross-case quotas,
fail-stop behavior, streaming, cap policy and credential canaries without paid
calls. Passing those is **not** a live DeepSeek certification.

The release PR workflow uses repository variables with the consent and four
required limit names above and its existing dedicated secret. Maintainers must explicitly configure
them; no allowance or paid consent is silently assigned by the workflow. Missing
consent/configuration fails the release live job, rather than accepting skips.
Its only uploaded live evidence is the sanitized JSON artifact.

## Optional pinned real clients

The [real-client harness](real-client-harness.ts) launches the workspace-pinned
Claude Code (`2.1.331`, Messages) and Codex (`0.172.0`, Responses) packages, never
whichever global executables happen to be installed. The Claude npm fallback
launcher works without running its postinstall copy step. Native platform
packages must be present. The [local self-check](real-client-harness.test.ts)
checks environment isolation and the deliberately broken repair fixture without
running either client or making network requests.

The [opt-in live cases](real-clients.live.test.ts) create a fresh synthetic temp
project and empty client homes. They do not send this repository's code, reuse
personal OAuth/client settings, enable plugins/MCP/subagents or inherit upstream
keys into the clients. Only the trusted test provider boundary receives the
live credential; even the gateway uses an ephemeral local credential. Clients
receive a gateway-local placeholder credential and a local endpoint. Claude uses
restricted file tools and an explicit test-command permission; Codex uses
workspace-write sandboxing. Neither harness disables client sandboxing.

Each client must observe a deliberate failing Node test, read an unprompted
random marker, edit/apply a patch to **`answer.json` data**, rerun until green,
then resume the same client session for a fresh-marker followup. The supplied
tests parse JSON rather than importing client-edited JavaScript, and run only
inside the sanitized client tool environment/sandbox. The host harness **never
executes a client-created answer, test, command or returned program**, even after
an integrity check. Its independent verifier reads bounded regular files without
following client-created symlinks, compares immutable fixture bytes with its
original in-memory copies, and checks the JSON strings against the fresh markers.
Deterministic regressions cover tampered executable data/tests and symlinks.

The [structured event verifier](real-client-evidence.ts) independently requires,
**in each invocation**, an ordered completed failing test, a successful read
returning that invocation's fresh marker, a successful `answer.json` edit, and a
green rerun. Followup must emit the same resumed session ID as the first invocation
and must pass both fixture tests. A single green run or failure somewhere across
the combined sessions is insufficient. The fixture tests throw fixed
`MARKER_MISMATCH`/`FOLLOWUP_MISMATCH` labels, never an assertion diagnostic containing
the expected marker. A failed test that leaks the expected marker is also rejected.

Only these narrowly defined action equivalents count:

- Claude stream-json `assistant.tool_use` paired by ID with completed
  `user.tool_result`: `Read` of the exact marker file, successful `Edit`/`Write` of
  `answer.json`, and `Bash` running the exact configured Node fixture command.
- Codex `item.completed`: a successful `command_execution` running `cat [--]` on
  the exact marker file, a completed one-file `file_change` adding/updating
  `answer.json`, and exact configured Node test commands with structured exit codes.
- Command parsing accepts quoting and one POSIX `sh`/`bash`/`zsh` `-c`/`-lc`
  wrapper, not compound commands, substitutions, redirections, command aliases or
  setup prefixes. Green runs require zero exit/error status and Node TAP/spec
  pass/fail summaries for the expected test count. In-progress, failed edits,
  assistant prose, mere command mentions and HTTP history aggregates are not
  action evidence. Unsupported event/command shapes fail verification rather than
  being silently treated as a pass.

The Codex event schema is pinned to upstream
[items](https://github.com/openai/codex/blob/rust-v0.172.0/sdk/typescript/src/items.ts)
and [events](https://github.com/openai/codex/blob/rust-v0.172.0/sdk/typescript/src/events.ts).
The [synthetic event tests](real-client-evidence.test.ts) cover both clients and
both phases: fail-only, wrong order/session, stale or unobserved reads, leaked
markers, failed edits, narrative-only success, and edits lacking a later green run.
These tests do not launch real clients.

Native HTTP tool call/result ID pairing is checked separately. Responses requests
must carry full history, with no ID-only continuation. Client-side session
persistence in this temp project does not add a gateway history store or Files API.

**This command makes billable upstream calls.** Run it only after the operator
has approved live use, configured the command-wide limits above and supplied
`DEEPSEEK_BEHAVIOR_API_KEY` through the environment (never a tracked file or
command-line argument). Select one client first:

```sh
BITROUTER_BEHAVIOR_REAL_CLIENTS=1 BITROUTER_TEST_NODE="$(command -v node)" \
bun run test:behavior:live specs/behavior/streaming-tool-loop/real-clients.live.test.ts \
  -t '^claude-code:'
```

Without live opt-in or optional client prerequisites, cases are reported as
**skipped, not passed**. An explicitly enabled run with a missing credential or
invalid budget fails configuration before dispatch. An enabled all-skipped run
exits unsuccessfully and records `not_run`. Launcher `--help` output and local
self-checks are not live compatibility claims. Pi/AI SDK and two-Core entry
points use the same global consent/limits. Some coding clients send larger
explicit caps than a small SDK smoke allowance; approve an appropriate allowance
instead of silently clamping them or disabling their sandbox.

Project ID: `streaming-tool-loop`

Coverage: [native matrix](streaming-tool-loop.test.ts), [DeepSeek public HTTP compatibility](deepseek-http.test.ts), [live budgets](live-budget.test.ts), [bounded provider safety](live-provider.test.ts), [offline live oracles](native-live-cases.test.ts), [three-protocol API live matrix](native-api.live.test.ts), [real-client harness self-check](real-client-harness.test.ts), [structured client evidence checks](real-client-evidence.test.ts), [optional pinned real clients](real-clients.live.test.ts), [live native cases](real-upstream.live.test.ts), [two-Core mock cases](executions-tool-loop.test.ts), [two-Core hosted sandbox cases](sandbox-executions.test.ts), [hosted sandbox SDK clients](sandbox-clients.test.ts), and [two-Core live cases](executions-tool-loop.live.test.ts).
