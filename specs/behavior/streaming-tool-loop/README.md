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

Run `bun run test:behavior` for deterministic coverage. Run
`bun run test:behavior:live` with `DEEPSEEK_BEHAVIOR_API_KEY` for DeepSeek.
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
keys into the clients. Only the gateway receives the live credential. Clients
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
has explicitly approved live use and supplied `DEEPSEEK_BEHAVIOR_API_KEY` through
the environment (never a tracked file or command-line argument):

```sh
BITROUTER_BEHAVIOR_REAL_CLIENTS=1 BITROUTER_TEST_NODE="$(command -v node)" bun run test:behavior:live specs/behavior/streaming-tool-loop/real-clients.live.test.ts
```

Without explicit opt-in, credentials, Node or local packages, these new cases are
reported as **skipped, not passed**. Their launcher `--help` output or the local
self-check is not a live compatibility claim. The existing Pi/AI SDK live entry
points retain their credential requirements.

Project ID: `streaming-tool-loop`

Coverage: [native matrix](streaming-tool-loop.test.ts), [DeepSeek public HTTP compatibility](deepseek-http.test.ts), [real-client harness self-check](real-client-harness.test.ts), [structured client evidence checks](real-client-evidence.test.ts), [optional pinned real clients](real-clients.live.test.ts), [live native cases](real-upstream.live.test.ts), [two-Core mock cases](executions-tool-loop.test.ts), and [two-Core live cases](executions-tool-loop.live.test.ts).
