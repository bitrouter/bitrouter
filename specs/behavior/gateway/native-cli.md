# Native inference commands

The BitRouter executable owns the native command tree, request construction,
output and safe diagnostics. These commands use the HTTP SDK to send inference
requests. Other applications use the SDK for inference and define their own
commands. The [hosted credential boundary](README.md#hosted-provider-credentials)
governs credentials used by the gateway itself.

## Native commands and inputs

The native inference tree contains `responses create`, `messages create`
and `chat completions create`. Each command sends exactly one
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

`bitrouter models` lists operational selectors using the live/config fallback.

## Output and failure

Non-streaming generation emits one native JSON response and a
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

The command writes a JSON diagnostic with a safe category, message and available
HTTP status. Credentials, endpoint URLs, private service bodies and filesystem
diagnostics are excluded. SDK callers can inspect their typed errors.
Output is flushed per JSON response/event or raw delta; a broken writer stops
consumption without redispatch. Dropping consumption is not proof of upstream
cancellation.

## Verification

The [executor tests](../../../apps/bitrouter/src/main/inference/tests.rs)
exercise injected I/O, native payloads, streams, target precedence, safe
diagnostics and broken writers without replay.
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
