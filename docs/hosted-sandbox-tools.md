# Hosted sandbox tools

OpenAI's Responses `shell` tool with a container environment and Anthropic's
Messages `code_execution` tool run commands in a container the vendor hosts.
With a sandbox configured, BitRouter runs these tools in a sandbox you bring
instead. Clients keep sending the hosted tool and see hosted items, but any
routed model can serve the request: BitRouter gives the model ordinary client
tools, runs each call in your sandbox and loops until the model answers.

The [specification](../specs/behavior/gateway/hosted-sandbox-tools.md)
defines the full behavior.

## What clients see

| Client | Declares | Sees |
| --- | --- | --- |
| Responses | `{"type": "shell", "environment": {"type": "container_auto"}}`, or `container_reference` with a container id | `shell_call` items naming the container, each followed by a completed `shell_call_output` |
| Messages | `{"type": "code_execution_20260120", "name": "code_execution"}` or a later version | `bash_code_execution` and `text_editor_code_execution` blocks, and `container` with `expires_at` in the response |

Gateway container ids look like the vendor's with a marker: `cntr_br…` for
Responses and `container_br…` for Messages. Reuse the id to keep working in
the same container, as with the vendor. A Responses request that declares
`container_auto` also continues in the container of its context: the one the
last replayed `shell_call` names, or, with `previous_response_id`, the one the
continued response used. When that container is gone, or the context has
none, it gets a new container. A Messages request without `container` always
gets a new one. A file edit or patch the model makes
shows as a command, such as `apply_patch <<'EOF'` with the patch, so the
client never has to apply anything itself.

Your own tools work beside the hosted one. When the model calls both in one
turn, BitRouter runs the sandbox calls first and shows them as above, then
returns the turn with your tool calls as the only calls to answer
(`stop_reason: tool_use`, or `function_call` items). Send your results back
with the response as history, as usual. A `tool_choice` that forces the
hosted tool forces the model's own shell or `bash` tool instead. Like any
forced choice in BitRouter's tool loop, it holds only until the first
round of server-side calls has run, so the model can then answer.

Clients can replay the response as history. BitRouter turns the replayed
items back into what the model originally produced, so a later turn may be
served by the same model or another one. Responses clients may also continue
with `previous_response_id`; the next turn then stays on the model that
served the last one.

Without a sandbox configured, BitRouter forwards these tools to targets of
the same protocol, as before.

## Configure a Docker sandbox

```yaml
server_tools:
  sandbox:
    driver:
      kind: docker            # the only driver so far
      image: debian:bookworm-slim
      cli: docker             # or podman
      run_args: [--network, none, --memory, 2g, --user, "1000:1000"]
    network: none             # required: none | open, the sandbox's real egress
    allow_network_mismatch: false
    responses_idle_ttl_secs: 1200
    messages_idle_ttl_secs: 3600
    command_timeout_secs: 120
    command_timeout_max_secs: 600
    output_cap: 30000
    max_containers: 32
    max_containers_per_user: 8
    max_concurrent_commands: 8
```

| Field | Default | Meaning |
| --- | --- | --- |
| `driver.kind` | — | `docker`, any Docker-compatible command-line client. |
| `driver.image` | — | The image containers start from. It needs `/bin/sh`, `setsid`, `cat`, `head`, `tail`, `wc`, `mkdir`, `dirname`, `rm`, `sleep`, `find` and `sort`; Debian, Ubuntu and Alpine base images have them. |
| `driver.cli` | `docker` | The client to run, such as `podman`. |
| `driver.run_args` | none | Your `docker run` options: user, resources, network and isolation. They pass through unchanged; `--entrypoint`, `--rm` and `--name` are reserved. |
| `network` | — | The egress your `run_args` give the sandbox. Required. |
| `allow_network_mismatch` | `false` | Serve requests that expect no network on an `open` sandbox anyway. |
| `responses_idle_ttl_secs` | `1200` | Idle seconds before a Responses container is destroyed. |
| `messages_idle_ttl_secs` | `3600` | Idle seconds before a Messages container is destroyed. |
| `command_timeout_secs` | `120` | A command's timeout when the model sets none (`timeout_ms: null`). A `timeout_ms` of 0 fails the call as invalid input. |
| `command_timeout_max_secs` | `600` | The longest timeout a model may set. |
| `output_cap` | `30000` | Characters kept of each output stream when the model sets no limit. Longer output keeps its first and last halves; the whole output stays in the sandbox under `/tmp/.bitrouter/out`. A text editor `view` keeps this many characters from its start and says how much it left out. |
| `max_containers` | `32` | Containers that may exist at once, suspended and archived ones included, until they are destroyed. A new container beyond it destroys the least recently used idle container, whoever owns it, once the new one exists. A container whose request is still running is not idle. |
| `max_containers_per_user` | `8` | Containers one user may have at once. A new container beyond it destroys the user's own least recently used idle container. |
| `max_concurrent_commands` | `8` | `shell` commands that run at once in one container. Further commands wait for a slot; each one's timeout starts when it starts. A call's commands stop 30 seconds before the tool loop gives up on the call (`command_timeout_max_secs` plus 60 seconds): one still waiting reports a timeout that says it never started, and one still running is killed and reports a timeout with its output so far. `bash` commands run one at a time in the container's shell. |

The image, user, resources, isolation and egress are yours to choose.
BitRouter adds no privileges, devices or mounts. Whether commands run as
root, for example, is your decision. `network` must state the egress you
actually configured: both vendors' hosted containers have no network, so on
an `open` sandbox BitRouter refuses these requests unless you set
`allow_network_mismatch: true`.

`server_tools` changes need a restart; `bitrouter reload` does not apply
them. Container records live in the gateway database.

BitRouter bounds what it reads from the sandbox: at most 1 MiB of each
output stream, a 10 MiB file for an edit and 1 MiB of a directory listing,
plus 64 KiB. Code that writes more into BitRouter's own streams, for example
to its parent shell's stdout, fails the call with a sandbox error and is
killed; its output files in the sandbox are unaffected. An `apply_patch`
may make 100 million line comparisons to find its lines, well under a
second of work; a patch that needs more fails like one whose lines are not
found. The text editor and `apply_patch` refuse a file of more than a
million lines, and at most two edits or patches work on file text at once
across the gateway; the others wait for a turn and fail if their call runs
out of time first.

A sandbox is for a single-owner deployment. Configuration with a sandbox is
rejected when `tenancy.enabled` is true; a tenant that wants hosted sandbox
tools runs its own BitRouter in front of the tenant service.

## Choose the tools each model gets

Each model receives the tools it was trained on. Two per-model compatibility
flags declare the native ones:

- `responses.client_shell`: a Responses model with OpenAI's native `shell`
  (local environment) and `apply_patch`, such as GPT models on OpenAI.
- `messages.client_bash_editor`: a Messages model with Anthropic's native
  `bash_20250124` and `text_editor_20250728`, such as Claude models on
  Anthropic.

Every other model receives function tools with the same input shapes: a
`shell` function on Responses targets, and `bash` and
`str_replace_based_edit_tool` functions elsewhere. The published registry
does not set these flags yet, so catalog models get the function tools. Set
a flag on a model you configure yourself, and only where that model really
implements the native tool:

```yaml
providers:
  openai:
    models:
      - id: gpt-5.4-mini
        compatibility:
          responses:
            client_shell: true
```

A request's later turns stay on models with the same tools as its earlier
ones, so its history remains valid.

## Container lifecycle

- A new container is created by the request's first sandbox call. A request
  that never calls one creates none.
- Between calls, including while the model is thinking, the container is
  suspended (`docker pause`): processes are frozen and keep their memory. If
  it cannot be suspended, it is archived (`docker stop`), which keeps files
  but ends processes.
- Each use restarts the idle clock. A reaper destroys containers idle for
  their TTL, and keeps a record of each destroyed container for 30 days.
  Messages responses report the expiry as `container.expires_at`.
- When a user already has `max_containers_per_user` containers, or the
  gateway has `max_containers`, a call that needs a new container makes
  room: once the new container exists, BitRouter destroys the least
  recently used idle container (the user's own for the per-user limit,
  anyone's for the gateway's), as if its idle time had run out, and a
  later reference to it gets the same 404 as an expired container. A
  container is in use, not idle, while a call runs in it and until the
  request that uses it ends, so a request never loses its container while
  the model works between calls. Only when no container is idle does the
  call fail, with a tool result that names the limit. The model reads it
  like any other failed call; the request itself goes on. Clients that
  start a new container for every request therefore keep the most recent
  ones; have them reuse the container id to keep one longer. After you
  lower a limit, new containers make room with as many idle containers as
  it takes to get back within it.
- If the client of a streaming request disconnects while a command runs,
  BitRouter kills the command before it suspends the container. A command
  or file write cut short on its way into the sandbox runs nothing and
  leaves the file as it was. A
  non-streaming request runs to completion even if its client disconnects,
  as BitRouter's non-streaming requests always do: its commands run on
  within their timeouts and the model keeps going within the tool loop's
  limits. Its containers are then suspended as usual.
- At startup BitRouter suspends, in the background, containers a previous
  run left running. Containers are named `bitrouter-` and their id, and
  BitRouter only ever removes containers it recorded, so several gateways
  can share one Docker daemon. Give each gateway its own database.
- After a host or Docker restart, a suspended container has stopped. Its
  next call starts it again: files are kept, processes are not. A
  container that was paused or stopped behind BitRouter's back while a
  call used it, or whose last suspend timed out after it took effect, is
  resumed the same way once Docker refuses to run a command in it and
  `docker inspect` shows it paused or stopped, and the refused command
  then runs once; nothing that may have run is repeated. A refusal that
  code inside a running container prints itself resumes nothing, and the
  call fails.

A container belongs to the user that created it, and to one client protocol.
Every key of that user can reach it. Any other user, the other protocol or a
destroyed container gets `404 not_found`.

With `server.skip_auth: true`, every request is the same local caller, so all
callers share one owner: anyone who knows a container id can use it. Ids are
unguessable, but this is not isolation. Turn `skip_auth` off when callers must
not reach each other's containers.

## Audit

Each command BitRouter runs in a container, and each text editor command,
`bash` restart and patch, logs a `sandbox operation` event at `info` in the
request's trace, a span event when OpenTelemetry export is on. It records
the request, container and call ids, the kind of operation, how it ended,
how long it took and how much output it wrote. It includes the command,
patch or edited path only when telemetry content capture is `full`, which
also exports prompts and responses and is off by default. It never names
the container's owner.

For a full record, set `BITROUTER_SANDBOX_COMMAND_JSONL` to a file path when
you start the gateway:

```sh
BITROUTER_SANDBOX_COMMAND_JSONL=/var/log/bitrouter/sandbox.jsonl bitrouter serve
```

BitRouter appends one JSON line per operation, with the whole command,
patch or editor input, its working directory, outcome, duration and output
sizes, but not the output itself:

```json
{"started_at":"2026-12-17T09:30:00.123Z","request_id":"…","container_id":"cntr_br…","call_id":"call_…","kind":"shell","index":0,"command":"pytest -q","cwd":"/mnt/data","outcome":{"type":"exit","exit_code":0},"duration_ms":5120,"stdout_bytes":812,"stderr_bytes":0,"truncated":false}
```

The gateway refuses to start if it cannot open the file. On Unix it creates
the file readable only by its owner. It opens the file again for each line,
so log rotation works. A line that cannot be written is logged as a warning
and dropped; the request goes on. Up to 4096 lines wait to be written; if
the file's disk stalls longer than that, further lines are dropped and
counted, with a warning when dropping starts and one with the count once
the writer catches up. The file holds whole commands, which can
contain secrets. The
[specification](../specs/behavior/gateway/hosted-sandbox-tools.md#audit)
lists every field.

## Refusals

Requests with an emulated tool are refused with `400` before any model runs
when they use:

- an allowlist `network_policy`, `domain_secrets`, `skills`, `file_ids` or
  `memory_limit` on the shell environment, or container `skills`;
- a request that expects no network on a `network: open` sandbox, unless
  `allow_network_mismatch` is set;
- `container_upload` blocks or files addressed to the container;
- `code_interpreter`, `background: true`, `multi_agent` or `conversation`,
  or programmatic tool calling;
- a client tool named `shell`, `apply_patch`, `bash` or
  `str_replace_based_edit_tool`;
- replayed sandbox items without the hosted tool declared with a gateway
  container, or history that has been changed so it cannot be turned back
  into what the model produced.

Use the full history or `previous_response_id` instead of `conversation`.
