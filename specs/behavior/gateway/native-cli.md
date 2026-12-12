# Composable native API commands

The gateway behavior project owns client-side native API command composition
because these commands are consumers of its existing inference and SDK
contracts, not a new service protocol or a new CLI product.

`bitrouter-cli` provides composable Clap subcommands, request construction,
asynchronous execution, stream rendering and safe errors. Hosts own the root
command, executable name, argv, runtime, environment, I/O and process exit.
They may add unrelated commands or inject an already configured SDK client.
The library has no dependencies on gateway host, database, harness or Cloud.
It reads no process environment or credential/configuration files.

The `bitrouter` executable hosts the three generation command families through
the shared definitions and executor. Existing `bro` harness,
gateway lifecycle/administration commands and installation behavior remain
unchanged. Cloud sign-in and management are not shipped by the standalone OSS
executable; their removal does not alter native inference. See the
[hosted credential boundary](README.md#hosted-provider-credentials).
The independent consumer fixture is not a released application or a replacement
Cloud CLI.

## Native commands and inputs

The shared tree contains `responses create`, `messages create`,
`chat completions create` and `models list`. Create commands send exactly one
request through the matching SDK reply method. The gateway owns inference
routing, provider selection, policy and upstream fallback. The CLI does not
execute tools, continue generations, schedule agents, start a daemon, fall back
to local execution or retry uncertain inference.

`--body FILE` reads a complete native JSON object; `--body -` reads the
caller-supplied input stream. Both are bounded at 16 MiB. Without `--body`,
standard input is not read. A body conflicts with every construction flag,
including `--stream`; no precedence or merge is inferred. Native DTO decoding
preserves extensions and absence/null distinctions supported by those DTOs,
not exact original bytes.

Flag-built requests require `--model` and `--input`; optional `--system`
maps to Responses instructions, Messages system or a Chat system message.
`--max-tokens` maps to Responses `max_output_tokens`, Messages `max_tokens`
or Chat `max_completion_tokens`. Messages flag-built requests require this
positive limit. `--temperature` must be finite; other native validation is
performed by the serving gateway. Complex native inputs use a complete body.

## Target and authorization

The shared `TargetArgs` accepts `--endpoint`, `--api-key` and `--anonymous`.
Explicit values override host-injected defaults. There is no library default
endpoint or credential. Missing endpoint and empty explicit values fail; they
never trigger discovery or fallback. `--anonymous` suppresses the injected
bearer and conflicts with `--api-key`. Anonymous calls remain subject to gateway
authorization. Inference target selection does not use Control contexts.

The independent fixture chooses `BITROUTER_ENDPOINT` / `BITROUTER_API_KEY`
as its host defaults and has no implicit endpoint. A host can instead inject
a `GatewayClient` with its own explicit transport options.

## BitRouter executable host

`bitrouter responses create`, `bitrouter messages create` and
`bitrouter chat completions create` are native API client commands even though
the same executable can separately serve a gateway. Each family accepts the
shared target flags before or after its nested action; target flags are not
root-global administration options.

Endpoint precedence is explicit `--endpoint`, then `BITROUTER_ENDPOINT`, then
`http://127.0.0.1:4356`. Bearer precedence is explicit `--api-key`, then
`BITROUTER_API_KEY`, with no account-store fallback. Prefer the environment to
a secret command-line argument. `--anonymous` suppresses both sources. An
explicit empty value is invalid rather than falling back. Environment values
are read only when needed; an overridden environment value cannot replace
the selected target or credential.

These commands require no local daemon, configuration or saved account.
They do not read gateway YAML, provider credentials, Control contexts,
Cloud account state, local databases or a daemon locator. A remote error is not
retried against the default local endpoint. An unavailable local endpoint fails
without starting a daemon. Bare invocation remains a separate gateway
onboarding/lifecycle path; native inference never invokes it.

`--context` (including `local`) is rejected before context resolution.
Administration `--json`, `--human` and `-H` are rejected; native output is
selected with `--output` and defaults as described below. Runtime failures
write exactly the shared safe diagnostic to stderr and exit nonzero; stdout
contains only a native response or stream output, including any partial output
emitted before failure. Clap usage errors likewise exit nonzero on stderr.

The executable does not mount shared `models list`: existing `bitrouter models`
retains its operational selector listing and live/config fallback semantics.
No existing operation is silently reinterpreted as inference.

## Output and failure

Non-streaming generation and discovery emit one native JSON response and a
newline. Streaming emits JSONL by default. Event objects contain `type=event`,
the SSE `event` name and last `id`, and typed `data`. A separate `type=end`
object names `chat_done`, `messages_stop`, `responses_completed`,
`responses_incomplete` or `responses_failed`. Native terminal payloads precede
the end object. Extensions, usage and tool calls are not executed or discarded.

Explicit `--output json` requires a non-streaming request. `jsonl` and `raw`
require streaming. Raw emits text deltas only, without a synthetic newline.
It is not an HTTP/SSE byte stream, and omits tools, reasoning, usage and terminal
metadata. Raw callers must inspect process success/failure; partial text is not
proof of successful termination.
Raw Chat requests with `n > 1` fail before dispatch; a nonzero choice index
in raw output is a response error rather than silently interleaving choices.

The SDK supplies bounded typed SSE decoding and explicit terminal detection.
Malformed/error/truncated streams return errors, never a synthetic successful
end. EOF, a finish reason or a successful HTTP status alone is insufficient.
Responses failed/incomplete terminals are rendered and then fail.
Non-streaming Responses statuses other than completed likewise return errors.
Chat/Message native stop reasons remain visible without interpreting tool-use
or token-limit stops as completed user tasks.

The library returns structured errors and never exits. Shared diagnostic
rendering writes JSON only to an explicit writer. It exposes safe category,
message and available HTTP status, not credentials, endpoint URLs, private
service bodies or underlying filesystem errors. SDK error details remain
available to programmatic hosts. Hosts choose exit codes and diagnostic policy.
Output is flushed per JSON response/event or raw delta; a broken writer stops
consumption without redispatch. Dropping consumption is not proof of upstream
cancellation.

## Verification

The [independent Rust consumer manifest](../../../crates/bitrouter-cli/tests/consumer/Cargo.toml)
depends only on `bitrouter-cli`, Clap and Tokio. It adds a fixture-owned command
beside the shared tree and owns its name, environment, runtime and exit.
The [integration tests](../../../crates/bitrouter-cli/tests/commands.rs)
reuse that exact root with injected I/O and loopback HTTP, asserting native
requests, target precedence, full bodies, output modes, terminal failures,
safe diagnostics and no replay. The [crate README](../../../crates/bitrouter-cli/README.md)
contains buildable composition and command examples.
The independent consumer's [process tests](../../../crates/bitrouter-cli/tests/consumer/tests/process.rs)
also launch the actual executable, checking host-owned help and commands,
environment credential injection, stdin and nonzero exit after partial raw
text followed by an unterminated stream.
The executable's [native CLI process tests](../../../apps/bitrouter/tests/native_cli.rs)
exercise all three JSON/SSE generation families, explicit target/bearer precedence,
file/stdin bodies, anonymous calls, failed/incomplete Responses, safe failures,
and rejection of Control/administration flags. Invalid local gateway/account
files do not prevent a selected HTTP call; no daemon or harness is started.
`oss_cli_rejects_cloud_root_and_exclusive_aliases_without_touching_credentials`
in that same test source verifies that removed Cloud commands, exclusive root
aliases, hosted-provider login/logout and Cloud init flags fail without changing
saved credentials. `native_commands_send_one_request_without_loading_local_service_state`
keeps the retained native inference boundary executable.
