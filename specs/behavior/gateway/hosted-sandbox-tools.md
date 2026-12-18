# Hosted sandbox tools

This page applies only when `server_tools.sandbox` is configured. Without
it, the gateway only round-trips these tools' items between a client and the
same vendor; see
[OpenAI shell tool items](protocol-codecs.md#openai-shell-tool-items) and
[Anthropic server tool results](protocol-codecs.md#anthropic-server-tool-results-block-attributes-and-containers).
Those sections add no container affinity or gateway-hosted execution; this
page adds exactly that.

## Summary

A client asks for a vendor-hosted sandbox tool. The gateway runs it in a
sandbox the operator supplies (bring your own sandbox, BYO) instead of the
vendor's container. To the client the tool still looks hosted: it sees native
hosted items and a container id it can reuse. To the upstream model the tool
looks client-executed. The gateway runs the tool loop between them.

Why: the executor, not the model vendor, decides where a hosted tool can run.
An OpenAI container has no exec API (`/v1/containers` offers CRUD and files
only), so only OpenAI models can drive it. An Anthropic container likewise
only serves Claude. With a BYO executor, any routable model can serve a hosted
tool request, and the gateway can schedule inference and execution together.
Sandbox time is not spent while inference or the harness is pending.

## Scope

The first version emulates two client-facing tools:

| Client protocol | Client declares | Sub-tools the client sees |
| --- | --- | --- |
| Responses | `shell` with `environment.type` `container_auto` or `container_reference` | `shell_call`, `shell_call_output` |
| Messages | `code_execution_20260120` or later | `bash_code_execution`, `text_editor_code_execution` |

Out of scope for the first version, each refused as listed under
[Refusals](#refusals):

- `code_interpreter` (needs a stateful kernel and the container files API).
- Files: `container_upload`, `file_id` outputs, `/mnt/data` artifacts, container
  file endpoints and the Files API. These are planned next.
- Hosted shell `skills`, `network_policy` allowlists, `domain_secrets`,
  `file_ids` and `memory_limit`.
- Client-facing hosted `apply_patch`. A client that declares `apply_patch`
  owns it as a client tool (see [Rendering](#rendering)).
- Programmatic tool calling, `multi_agent`, `background` and WebSocket mode.
- Sharing one container between the two client protocols.

### Deployment scope

The first version serves a single-owner deployment. One operator owns the
configuration, the sandbox, the upstream credentials and the cost. Such a
deployment can still have many callers, virtual keys and the users they were
issued to, and containers are isolated between them (see
[Container identity](#container-identity)).

A hosted multi-tenant service does not offer these tools to its tenants. The
tenant pipeline installs no server tool loop, and the
[Executions contract](../../protocol/executions/README.md#submit-and-return-native-output)
keeps refusing Responses container `shell`, Messages `code_execution_*` and
`bitrouter:` server tools with `422 unsupported_input`. This feature does not
change that contract.

A tenant that wants hosted sandbox tools runs its own BitRouter as the outer
Core of the [two-Core arrangement](../streaming-tool-loop/README.md). The outer
Core owns the sandbox and the tool loop. It reaches the hosted service as a
provider through Executions, with one execution for each upstream turn. Every
tool the outer Core injects (see [Upstream dialects](#upstream-dialects)) is a
client tool that Executions forwards: function tools, Responses `shell` with
`environment: local` and `apply_patch`, and Messages `bash_<date>` and
`text_editor_<date>`. Each turn is therefore an ordinary execution with its
own receipt.

Serving hosted sandbox tools directly to tenants is a separate feature. It
needs all of the following, reviewed together:

- A tenant-published sandbox resource on the Control plane, so that the tenant
  rather than the operator owns the sandbox, its cost and its risk.
- An Executions revision whose receipt records several upstream turns and
  sandbox seconds for one execution.
- For every other tool the router orchestrates (web search, web fetch, MCP,
  Fusion, advisor), an answer to the same three questions: whose resource it
  uses, how its cost is receipted, and how its state is isolated between
  tenants.

Enabling tenancy in the outer Core does not by itself answer them.

## State ownership

The gateway owns exactly the server-side state the native API owns. The
harness owns everything else: the workspace, `environment: local` shells,
client function tools, approvals and memory.

| State | Owner | Lifetime |
| --- | --- | --- |
| Container record: id, owner, client protocol, driver handle, lifecycle state, expiry | Gateway, durable | Until destroyed |
| Sandbox contents: files, processes, shell sessions | Sandbox driver | Container lifetime |
| Stored responses (`store: true`, `previous_response_id`) | Gateway, as for any Responses call | Existing retention |
| Upstream-side transcript | Not stored; rebuilt from client history (see [Reversible rendering](#reversible-rendering)) | None |
| In-flight loop checkpoint: which calls ran and their results | Gateway, in memory | One request |

A `store: false` request stores no conversation content. The container record
is metadata, not content.

A Responses client may continue with `previous_response_id` instead of
replaying its history. The gateway keeps no transcript for it: as for any
Responses call, the continuation registry maps the gateway's response id to
the native response id of the final upstream round, and only a Responses
target publishes one. Each loop turn sends the whole history so far, so that
upstream response holds the complete upstream-side transcript in the
target's own dialect. The continuation pins that exact target, so the
dialect cannot change. The continuation also records the gateway container
the request used, which a later `container_auto` request that continues it
reuses (see [Lifecycle](#lifecycle)). `conversation` is refused (see
[Refusals](#refusals)): a stored conversation would append each turn's resent
history again.

## Executor selection

For each request that declares an in-scope hosted tool, the gateway decides
before dispatch:

1. A sandbox is configured for the caller: **emulate**. The client tool is
   replaced by upstream dialect tools and the gateway executes the calls. This
   applies even when the target's vendor could host the tool, so routing stays
   free.
2. Otherwise: **delegate** through the existing passthrough. Admission sends
   the declaration only to targets of the same protocol (Responses for
   `shell`, Messages for `code_execution`) and refuses with 400 when none
   remains. The first version adds no vendor check: a compatible third-party
   API on that protocol still receives the declaration, as it does today.

A container reference pins the executor. A gateway container id (see
[Container identity](#container-identity)) can only continue through
emulation. Any other id can only continue through delegation.
Routing and fallback exclude targets that cannot honor the pinned executor
instead of failing over to a different executor.

## Container identity

- Gateway container ids keep the native shape and carry a gateway marker:
  `cntr_br…` for Responses and `container_br…` for Messages. The remainder is
  at least 128 random bits.
- A container is bound to its owner and to one client protocol. The owner is
  the creating caller's user, the user a virtual key was issued to
  (`bitrouter key sign --user`). The record stores a keyed HMAC of the user id,
  made with the per-home continuation key under a domain of its own. Responses
  continuations bind their owner the same way, so a request that carries both
  `previous_response_id` and a container reference resolves both under one
  owner.
- Every key of the owner can reach the container, so rotating a key keeps it.
  The vendors scope containers the same way, to a group of keys rather than
  one key: Anthropic to the API key's workspace, OpenAI apparently to the
  project (its documentation does not say).
- The `bro launch` attribution tag is never used for ownership. It is
  attribution, not authentication.
- With `server.skip_auth`, every request is the synthesized `local` caller.
  All local callers therefore share one owner, and one `bro launch` session can
  reach another's container if it knows the id. Ids are unguessable, but this
  is not an isolation boundary. An operator who needs isolation between
  callers turns `skip_auth` off.
- A referenced gateway id that does not exist, belongs to another scope,
  belongs to the other protocol or was destroyed is refused at admission,
  before routing, with the same `404 not_found` error (`container <id>`).
  The response does not reveal which case applies. A container that stops
  resolving later in the request, for example because the reaper destroyed
  it, fails each sandbox call on it with this error as its result (see
  [Upstream results](#upstream-results)).

## Lifecycle

| State | Processes | Files | Cost while in state |
| --- | --- | --- | --- |
| Running | Kept | Kept | Full |
| Suspended (memory snapshot) | Kept | Kept | Driver-dependent, low |
| Archived (filesystem snapshot) | **Lost** | Kept | Very low |
| Destroyed | Lost | Lost | None |

- A Responses request with `container_auto` continues in the container of
  the latest sandbox call in its context, as OpenAI documents for the `auto`
  container of `code_interpreter`; its `shell` guide does not say. The last
  replayed gateway-rendered `shell_call` names that container. Without one,
  the response that `previous_response_id` continues records the container
  its request used (see [State ownership](#state-ownership)). The container
  is reused when it resolves for the caller as a reference would. Otherwise,
  and when the context has no sandbox call, the gateway mints a new
  container's id at admission, without an error.
- A Messages request without `container` always mints a new container's id
  at admission: Anthropic keeps a `code_execution` container only for a
  request that names it.
- A minted container is created when the request's first sandbox call runs.
  A request that never calls a sandbox tool creates no container.
- Every container counts toward the limits until it is destroyed: its
  owner may have `max_containers_per_user` containers (default 8) and the
  gateway `max_containers` (default 32). A new container beyond a limit
  makes room by evicting the least recently used container (by last use)
  that is idle: no call leases it, no request holds it and no lifecycle
  operation holds it. The per-user limit evicts the owner's containers,
  the gateway limit anyone's. An evicted container is destroyed as an
  expired one is, once the new container exists, and a later reference to
  it gets the same `404` (see [Container registry](#container-registry)).
  Only when no container that counts toward the limit is idle does the
  call that needed the new one fail, with a result that names the limit,
  as any call that cannot run does (see
  [Upstream results](#upstream-results)); the request is not refused.
  Clients cannot delete containers, and a client that starts a new one for
  every request would otherwise reach the per-user limit within minutes
  and keep it for the idle TTL; with `server.skip_auth` every local caller
  is one owner.
- A request holds its container, whether it created or referenced it,
  from the start of its tool loop until the request ends: the
  non-streaming loop returns, or its stream ends or is dropped, as when
  the client disconnects. So a container whose request is still running,
  for example while the model works between two of its calls, is in use
  and never evicted. A hold lapses 31 minutes after it began, the round
  budget and a minute, by when its request can start no further sandbox
  call (see [Tool loop](#tool-loop) item 7), so a hold that outlives its
  request cannot keep a container forever.
- An admission over a limit evicts as many idle containers as it takes
  for the new one to fit, so the count shrinks after a limit is lowered.
  When fewer are idle, it evicts those, and the count does not grow.
- Each sandbox call leases its container while it runs. When the last lease
  ends, suspend the container, or archive it if the driver cannot suspend
  it. A container is therefore suspended between the calls of one request
  too, while the upstream model or the harness is working.
- A call is abandoned when the loop's limit for the call expires (see
  [Timeouts](#execution-semantics)) or when the client of a streaming
  request disconnects. An abandoned call still ends its lease, and the
  commands it started are killed before the container is suspended. A
  suspend would freeze them, and the next resume would let them run on
  with no timeout.
- A non-streaming request runs to completion even if its client
  disconnects, as every non-streaming request does, so that its upstream
  cost is settled. Its commands run on within their timeouts, and the loop
  goes on with further model rounds and calls within its iteration cap and
  budget. Its containers are suspended when it ends, as usual.
- A call on a dormant container resumes it first. Concurrent calls share one
  resume. Resuming starts from the state the container is actually in, which
  can differ from its record: a host or Docker restart stops a suspended
  container, which then resumes from its files like an archived one. A
  container recorded as running can also be paused or stopped, when a
  suspend or archive timed out after the driver acted, its record could not
  be updated, or someone changed it behind the gateway's back. The driver
  then refuses to start the next script in it. Once the driver also reads
  the container as suspended or stopped from outside it, the refusal
  proves that script never started: the gateway resumes the container
  from that state and runs that script once more. A failure that does not
  prove this is never retried (see
  [Execution semantics](#execution-semantics)).
- Destroy after an idle TTL that is refreshed on each use. Defaults follow the
  measured vendor behavior: 20 minutes for Responses and 1 hour for Messages.
  Messages responses report `container.expires_at` from the TTL.
- Archiving loses background processes. A driver that lacks suspend must state
  this in its documentation.
- The Docker driver maps Suspended to `docker pause`: processes are frozen and
  stop using CPU, but their memory stays in RAM and does not survive a host
  restart. Archived maps to `docker stop` and Destroyed to container removal.
  The driver does not use the experimental CRIU `docker checkpoint`.

Anthropic appears to snapshot its own hosted VMs between calls (see
[Evidence](#evidence)). Suspend is a first-tier driver capability, not an
optimization.

### Container registry

Container records live in the `sandbox_containers` gateway table on SQLite,
PostgreSQL and MySQL, added with a store-format bump. The existing
`gateway_request_records` key-value store does not fit: it has no delete, no
expiry index and no query across owners, and the reaper needs all three. Each
record keeps the container id, owner HMAC, client protocol, driver and its
handle, lifecycle state with the time it was entered, last use, expiry and
the seconds spent in each state (see [Metering](#metering)).

Each container has a lock of its own. Its lifecycle operations (create,
resume, suspend, archive and destroy) hold it, so they never wait for
another container. Every driver lifecycle operation has a timeout: 10
minutes to create a container, which may pull its image, and 60 seconds for
the others. Creating, resuming and releasing run to completion even when the
call that started them is abandoned, so an abandoned call cannot leave a
record out of step with its container.

A sandbox call holds a lease on its container while it runs; concurrent calls
share the lease count. A request's hold (see [Lifecycle](#lifecycle)) is a
count of its own, kept in memory beside the lease count. The first call of
a request with a minted id creates the container and its record under the
container's lock, so concurrent calls create one container. A
client-referenced id is only looked up. The limit check, the choice of the
containers to evict and the new record happen under one registry-wide lock,
which no driver operation holds, so concurrent creations claim different
containers. An admission claims a container by taking its lock without
waiting, skipping a container whose lock is held, that a call leases or
that a request holds, and keeps the lock until the container is destroyed,
so no call can lease it meanwhile; a call that references it waits and
then finds it destroyed. A claimed container no longer counts toward the
limits, so a concurrent creation does not evict another container in its
place. Once the registry-wide lock is released, the creating call creates
its own container, and only once that succeeded destroys the claimed ones
through the reaper's path: each one's expiry moves to now, so the reaper
treats it as due if the process stops before destroying it, and it is
destroyed. A claimed container that a request began to hold meanwhile is
kept. If the creation fails, the claimed containers stay as they were,
unexpired and usable, and the call fails with the driver's error. If a
destroy fails, the new container still serves its call, and the claimed
one stays expired for a later sweep. So Docker can briefly hold more
containers than a limit, by the creations in flight. A restart between a
creation and the destroys after it leaves the count over the limit until
the next creation evicts more or the idle TTL ends; no step leaves a
container unrecorded or destroys one for a creation that failed.

The record is written before the driver creates the container, under a
handle the registry chooses: `bitrouter-` and the container id, the Docker
container's name. A creation that fails or times out removes whatever it
made by that handle, and its record, so a later call can create the
container again; if the removal fails as well, the record stays until the
reaper destroys the container. A creation cut short by a restart leaves a
recorded container, which the next process treats like any other. The
gateway therefore never has to find unrecorded containers, and it never
removes a container it did not record, such as another gateway's on the same
Docker daemon.

Releasing the last lease first waits for the kills of abandoned commands,
then suspends the container and restarts its idle clock. If the suspend
fails, the registry ends the persistent session and archives the container;
if that fails too, the container stays running with the restarted clock. A
destroyed container keeps its record, as a tombstone with its accumulated
seconds, for 30 days.

A background reaper runs every minute. It destroys containers whose idle time
ran out and that no request leases, and deletes expired tombstones. A
container whose lock is held is in use and waits for a later sweep.
Destroying a container that is already gone counts as success. When it
starts, the reaper first suspends, or else archives, containers a previous
process left running, since no request can be using them. Startup does not
wait for this: a request may use such a container first, and resuming it
starts from its actual state. The reaper is owned by the assembled
application and stopped in its shared shutdown path, so custom hosts stop it
too; stopping abandons a recovery or sweep in progress, and containers stay
suspended for the next process. One gateway process owns a database's
containers. Configuration rejects a sandbox when tenancy is enabled.

## Request flow

1. Admit the request. After authentication and before routing, select the
   executor and check the [refusals](#refusals), including replayed history
   that cannot be inverted.
2. Look up the referenced gateway id and check its scope, protocol and
   liveness. Without a reference, reuse the container of the request's
   context or mint the id of a new container (see [Lifecycle](#lifecycle)).
   A new container is created when the first sandbox call runs.
3. Rebuild the upstream-side history from the client history (see
   [Reversible rendering](#reversible-rendering)).
4. Enter the existing server tool loop. It advertises the function form of
   every dialect tool, which removes the client's hosted `shell` declaration.
   Each fallback candidate of a turn gets the target's upstream dialect tools
   in their place, without any remaining hosted declaration or the Messages
   `container` (see [Upstream dialects](#upstream-dialects)).
5. For each upstream call: lease the container, execute the call in it,
   release the lease, stream the rendered native client items, and feed the
   result back upstream.
6. When the model stops calling sandbox tools, or calls the client's own
   tools (see [Tool loop](#tool-loop) item 10), finish the client response
   with summed usage, the container id and, for Messages,
   `container.expires_at`. The container is already suspended.

### Tool loop

The loop reuses `server_tools::loop_controller` (iteration cap, consecutive
error cap, usage summing). It was built for router-owned function tools; these
behaviors let a toolset serve native tools, in the streaming and non-streaming
paths alike:

1. **Ownership decides execution.** A toolset decides which calls it
   executes. By default a native-typed call belongs to the client and is
   handed back: an OpenAI typed item (such as `custom_tool_call`), a
   namespaced or program-made call, or an Anthropic typed block or one with
   extra fields other than a direct caller. Annotations such as a Gemini
   thought signature or a cache breakpoint do not make a call native. Before
   this, the streaming loop handed back every call with any provider metadata,
   which also handed back Gemini router calls that carry thought signatures,
   and the non-streaming loop ignored metadata.
2. **Continuation keeps the whole assistant turn.** The streaming loop appends
   the upstream turn as received, with reasoning, signatures and native call
   metadata, as the non-streaming path does. It used to rebuild the turn from
   text and metadata-free calls, dropping signed thinking.
3. **Results carry their native kind.** A toolset's result can carry provider
   metadata, such as `shell_call_output`, so the upstream encoder replays it
   natively. A toolset also shapes results the loop produces itself
   (timeouts, errors and approval denials).
4. **Caller-visible parts render natively.** A toolset can render a call and
   its result as items in the client's protocol; the encoders then emit hosted
   items. Calls without a rendering keep the default router (MCP) items.
5. **Non-streaming responses keep rendered rounds.** A round in which every
   call renders natively reaches the client in order, as a stream shows it:
   each call replaced by its rendered calls, then every rendered result in
   call order. Other earlier rounds stay out, as before, so a client never
   receives a default router call without its result. A response the loop
   truncates (`max_tool_iterations` or `tool_errors`) ends as the stream
   does: the last turn's other content follows the kept rounds once, and a
   call of that turn that has no result is dropped. Before, the error cap
   repeated the last rendered round raw after its rendering, and the
   iteration cap returned the unanswered raw call, which a client replaying
   the response sent upstream without a result.
6. **Dialect injection depends on the candidate.** The loop advertises a
   toolset's tools once per request. Before each fallback candidate of a turn
   is admitted, a toolset may adapt that candidate's copy of the turn's prompt
   to the target, for example by replacing the advertised tools with the
   target's dialect, or exclude the target. Admission and dispatch both use
   the adapted copy; the turn's prompt and the other candidates are
   unchanged. An excluded target is skipped like a target that admission
   refuses, so a chain that excludes every target ends in the same 400. The
   compatibility flags tell a vendor's own model from a compatible third-party
   API on the same protocol (see [Upstream dialects](#upstream-dialects)).
7. **Limits and concurrency.** The tool context carries the client protocol,
   which selects the rendering, and the request id, from which rendered
   Responses item ids derive. A toolset can set its own call timeout and round
   budget; the loop's 30 s and 120 s would kill sandbox commands. The budget
   is measured from the start of the request, and the one that applies to a
   round is the largest that any round of the request has used so far,
   including the round about to start. A round of other router tools after
   sandbox work therefore keeps the sandbox's budget. Before, each round's
   own calls chose the budget, so after two minutes of sandbox commands a
   round with only an MCP call ended the loop. The calls of one turn run
   concurrently, and results keep call order. A toolset can mark a call
   exclusive: it runs after every earlier call of the turn has finished and
   before any later one starts, which keeps edits in order relative to the
   commands around them. In a stream, a round's calls are surfaced first and
   their results after it finishes.
8. **Toolsets add response metadata.** When the loop finishes, each toolset
   may add provider-namespaced response metadata, such as the Messages
   `container`. The non-streaming loop merges it into the final result field
   by field within each namespace; the streaming loop sends it as one
   response metadata part before the terminal part.
9. **A forced tool choice holds for the first round.** A forced
   `tool_choice` (Messages `any` or `tool`, Responses or Chat Completions
   `required` or a named function) is met once the loop has run a round of
   router calls. Every later upstream turn of the request gets `auto` in
   place of `required` or of a named router tool, so the model can answer.
   This applies to every router toolset. A choice that names one of the
   client's tools stays, as does `none`. A forced choice of the hosted tool
   itself is adapted to each target (see
   [Upstream dialects](#upstream-dialects)). Before, the loop resent the
   forced choice on every turn, so a compliant model could only call tools
   until the iteration cap truncated the response.
10. **Mixed turns run the rendered calls first.** A turn that calls the
    client's own tools beside router calls that all render natively, such as
    sandbox calls, runs those router calls, as a round does: under the
    approval policy, the iteration cap and the budget. The turn then returns
    to the client with each router call replaced by its rendered calls, the
    client's calls unchanged and in place, then every rendered result in
    call order; a denied or failed call shows its failed result. The
    client's calls are the response's only calls to answer: Messages
    `stop_reason: tool_use`, Responses `function_call` items, and through
    Executions a receipt that finishes `tool_calls`. A stream shows the same
    items in the same order, numbered densely. When the iteration cap or
    the budget stops such a turn, nothing runs and the response is
    truncated without the turn's calls, as item 5 describes. A mixed turn
    with any router call that has no rendering (MCP and the other default
    router items) returns whole and runs nothing, as before. Before, every
    mixed turn returned whole, so the client received a raw `bash` or
    `shell` call it never declared.
11. **A turn that cannot run returns without the router's calls.** A turn
    whose finish forbids running tools, such as `length` or a content
    filter, runs nothing. It returns with its text, its other content and
    the client's own calls, without the calls the loop's toolsets own,
    which the client never declared, in the streaming and non-streaming
    paths alike. Before, the non-streaming loop returned such a turn whole,
    with a raw `bash` or `shell` call or a default router (MCP) call, while
    a stream dropped those calls unless the turn also called a client
    tool, in which case it handed them back too.

The stitcher's refusal of native Responses context (see
[protocol codecs](protocol-codecs.md#native-responses-persistent-reasoning-extensions))
covers only timing and persistent-reasoning items. It is not the blocker.

## Upstream dialects

The gateway gives each upstream model the tools it was trained on.

| Target | Injected tools | Shell semantics |
| --- | --- | --- |
| Responses target with `client_shell` | Native `shell` with `environment: local`, and native `apply_patch` | Fresh shell per command; the commands in one call run concurrently |
| Messages target with `client_bash_editor` | Native `bash_20250124` and `text_editor_20250728` | Persistent shell session per container, with `restart` |
| Other Responses target | Function tool `shell` with the native `action` schema | As for the native `shell` |
| Other Messages target | Function tools `bash` and `str_replace_based_edit_tool` with the Anthropic input schemas | As for Claude |
| Chat Completions or custom-protocol target | As for another Messages target | As for Claude |

Native tool types are expanded by the vendor's API and were trained into the
vendor's own models, so only those models receive them. Which targets those
are is declared, never inferred from a provider name or host: the per-model
compatibility flags `responses.client_shell` and `messages.client_bash_editor`
(see the [configuration](../../protocol/configuration/README.md) and
[registry](../../protocol/registry/README.md) specifications). The published
registry does not set them yet, because earlier readers would drop the flagged
interfaces; until it does, registry targets receive function tools and
configured providers opt in. Every other target receives function tools that
copy a native shape. OpenAI's shell guide states
that `shell` is not available on Chat Completions and names no substitute.
Chat Completions targets are mostly open models trained for Claude Code-style
`bash` and editor tools, hence the Messages shape. A per-model choice of the
`shell` form for Chat Completions is not part of the first version.

A client tool whose name collides with an injected tool name is refused with
400.

A forced `tool_choice` that names the hosted tool forces the tool of the
target's dialect that serves it, in the target's own form. Messages
`{"type":"tool","name":"code_execution"}` and Responses `{"type":"shell"}`
force the native `{"type":"shell"}` on a `client_shell` target, the `shell`
function on another Responses target and `bash` elsewhere. Responses
`{"type":"apply_patch"}` forces the native `{"type":"apply_patch"}`, the
`shell` function or `str_replace_based_edit_tool` in the same way. Once a
sandbox call of the request has run, such a choice becomes `auto`, as for
any router tool (see [Tool loop](#tool-loop) item 9). `required` and Messages
`any` pass through unchanged on the first turn. Before, a Messages choice of
`code_execution` reached the upstream, which had no tool of that name, and
a Responses selector reached only Responses targets, unchanged.

The dialect is chosen per fallback candidate and pinned within a request
without stored state. A turn's sandbox calls stay in the history the next
turn sends upstream, and only a target of the same dialect can replay them.
So before adapting a candidate, the gateway scans the history for earlier
sandbox calls: a native `shell_call` or `apply_patch_call` requires the native
OpenAI dialect, a function `shell` or `apply_patch` call the function `shell`
dialect, and a `bash` or `str_replace_based_edit_tool` call one of the two
`bash` dialects. Native Anthropic and function `bash` calls look the same in
history, so either dialect continues the other. A `shell_call` that names a
container ran in a hosted container and pins nothing. A target of another
dialect is excluded (see [Tool loop](#tool-loop) item 6).

## Execution semantics

**Commands.** Each Responses command and each `bash_code_execution`-rendered
call runs in a fresh shell, in its own process group. The process group is
killed when the command finishes. Processes that detach (for example with
`setsid`) survive until the container is archived or destroyed. When the group
outlives the command, the kill waits 0.3 seconds, so a job the command started
just before it exited can finish detaching; without the wait, no such job
survived in testing. Both vendors behave this way (see
[Evidence](#evidence)). The working directory matches the client protocol's
vendor: `/mnt/data` for Responses and `/` for Messages. A new Responses
container gets `/mnt/data` with `mkdir -p`; an image whose user may not
create it must provide it, or its commands fail to enter it. The command
reaches the sandbox on the wrapper's stdin and is written to a script file
under `/tmp/.bitrouter/run`, removed when the command ends, so its length is
not bound by the kernel's limit on one argument (128 KiB on Linux) and its
text is never interpolated into a script. The wrapper also receives the
command's length in bytes and runs the command only when that many bytes
arrived. Stopping the driver's client mid-transfer, as for an abandoned
call, closes the wrapper's stdin early while the wrapper runs on, which
would otherwise run the command as far as it arrived; a command cut short
runs nothing, its script file is removed, and the call fails with a sandbox
error. The shell, `bash` when the image has it and `sh` otherwise, runs
that file, so `$0` and bash's error messages name the file where OpenAI's
`bash -c` says `bash`. Stdin is `/dev/null`,
and each stream goes to a file under `/tmp/.bitrouter/out`, named after the
upstream call id, with the command index for the commands of a `shell` call
(`<call id>-<index>`). The gateway enforces the timeout by killing the group
from a second `exec`, because stopping the driver's client does not stop a
command inside the sandbox. The command of an abandoned call (see
[Lifecycle](#lifecycle)), such as one whose streaming client disconnected
mid-command, gets the same kill, and so does the persistent shell of an
abandoned `bash` call; the container is not suspended until those kills
have finished. The client of a non-streaming request abandons nothing by
disconnecting.

**Persistent session.** For the Claude `bash` dialect, the driver keeps one
long-lived shell per container. Each command is written to a script file and
sourced, so the working directory, environment, traps and background jobs
persist. Its streams go to files as for a one-shot command, and a marker line
on the shell's stdout reports completion. A small wrapper runs the shell and,
when the shell ends, prints its exit status on that stdout. Commands in one
session run one at a time. A timeout kills the shell with its jobs (processes
detached with `setsid` survive), and the next command starts a new shell. A
command that ends the shell, with `exit`, `exec`, a failure under `set -e` or
its own `EXIT` trap, ran: it reports the shell's exit status and the output
captured, its jobs are killed, and the next command starts a new shell in the
call's working directory. Only a shell that disappears without a status, as
when its process group is killed, fails the call. `restart` replaces the
shell. A suspend keeps the session; an archive loses it, and the next call
starts a new one. The command's script file is written as a file edit is
(see Edits), so it exists only whole, and the line that sources it is one
brace group, so a shell that reads part of the line before its input ends
runs none of it. A call that stops waiting drops its session, which kills
the shell with its jobs, so a command cut short never reaches a shell that
lives on.

**Concurrency.** Parallel tool calls in one upstream turn run concurrently.
Within one `shell_call`, the commands run concurrently and each has its own
outcome. At most `max_concurrent_commands` one-shot commands (default 8) run
at once in one container, across all its calls; the others wait for a slot.
A command's timeout starts when it starts. A call's commands stop 30 seconds
before the loop's limit for the call (see Timeouts), so a call with more
long commands than slots still reports every command: one still waiting for
a slot does not start and reports a timeout with no stdout and the stderr
`[never started: the call ran out of time waiting for a command slot]`, and
one still running is killed and reports a timeout with its partial output.
A `bash` command still waiting then for the container's session, which
another call holds, reports a timeout with `[never started: the call ran
out of time waiting for the bash session]`. `apply_patch` and `text_editor`
calls run in item order relative to the shell calls around them.

Edits and patches build structures with an entry per line of a whole file
in gateway memory (see Edits), and calls in different containers run in
parallel. So at most two of them work on file text at once across the
gateway, whichever toolset or container they come from. A call takes one
of these two slots after it has read its file and gives it back before it
writes, so no slot waits for a sandbox; each update of a patch takes one
anew. A call waits for a slot until its deadline (see Timeouts), then
fails with a sandbox error, having written nothing since its last write;
a patch's earlier hunks stay applied, as when the sandbox fails. A patch
whose call is abandoned keeps its slot until its search ends.

**Timeouts.** A null `timeout_ms` uses `command_timeout_secs` (default 120 s).
A model-supplied `timeout_ms` is capped by a configured maximum, as OpenAI's
shell guide advises executors to enforce their own timeout. A `timeout_ms`
of 0 is invalid input: the call fails before it runs, with a result the
model reads, and the model can resend it with null or a positive value.
OpenAI defines `timeout_ms` only as an optional timeout in milliseconds, and
the guide's example executors apply their default only when the value is
missing, so zero is not a request for the default; taken literally it would
kill every command before it starts. A `bash` command uses the default. The
loop gives a sandbox call the maximum plus 60 seconds: room to wait for a
command slot or the session, and to kill a timed-out command and read its
output. The call's commands stop 30 seconds before that limit (see
Concurrency), so only a sandbox that stops answering keeps a call past it;
past it the call is abandoned. Once a round of sandbox calls has run, no
round of any router tool starts after 30 minutes from the start of the
request (see [Tool loop](#tool-loop) item 7).
On expiry, the command is killed and its outcome is `{"type":"timeout"}`,
with the output captured so far. `bash_code_execution` has no timeout
outcome, so a timed-out call reports `return_code` 124, the partial output
and a stderr note. A non-zero exit keeps its full output. When the upstream
call carries `max_output_length`, the `shell_call_output` echoes it, as the
shell guide requires.

**Output caps.** An upstream call that sets `max_output_length` uses it.
Otherwise `output_cap` applies (default 30,000 characters per stream).
Over the cap, the gateway keeps the first half and the last half of the
budget, like Codex's `HeadTailBuffer`, and replaces the middle with one marker
line. The full output is written to `/tmp/.bitrouter/out/<name>.<stream>`
inside the sandbox, with the name above, and the marker names the omitted
size and that path, so the model can read the middle with `grep` or `sed`.
The path is derived from the call id, so rendering stays reversible. The
file lives as long as the container. Capture keeps at most 1 MiB in gateway
memory per stream; the file receives everything. A text editor `view` keeps
`output_cap` too (see Edits).

**Output bounds.** Code in the sandbox can also write to the driver's own
streams, for example to `/proc/$PPID/fd/1` from a command or to the
persistent shell's stdout, which the gateway reads. Every read from the
driver is therefore bounded per stream: 64 KiB beyond the bytes a script
fetches, which is up to 2 MiB of command output, a file of up to 10 MiB for
an edit, or a directory listing of up to 1 MiB, and 64 KiB for a command's
wrapper, which fetches nothing. The persistent shell's stdout is read up to
64 KiB per command; the gateway's own marker line takes under 64 bytes.
Past a bound, the driver's client is killed and the call fails with a
sandbox protocol error the model reads. A one-shot command is then killed
like an abandoned one, and a session is killed with its jobs, so the next
command starts a new shell.

Anthropic does not truncate: a 2 MB stdout cost 905k input tokens in testing.
Diverging from vendor behavior here is deliberate, because the operator pays
for both the sandbox and the tokens.

**Edits.** `text_editor` commands (`view`, `create`, `str_replace`, `insert`)
and V4A `apply_patch` operations run in the gateway through the sandbox's file
operations (read, write, delete, path kind and a two-level directory listing).
The sandbox image needs nothing installed for them. Files over 10 MiB or not
UTF-8 are refused. So are files over 1,000,000 lines, for a file `view`,
`str_replace` and `insert` and for each file a patch updates: the editor
and the patch build structures with an entry per line of the whole file,
and the lines are counted, without building anything, before they are.
At the limit, a patch takes about 130 MB in a debug build; a 10 MiB file
of ten million empty lines took nearly 1 GB. Every 10 MiB file whose lines
average ten bytes or more is within it. The editor counts the pieces
between `\n`, as `view` does, and fails with `invalid_tool_input` (`PATH
has N lines, more than the 1000000 lines the editor reads`); a patch
counts lines ended by `\n`, `\r\n` or `\r`, as it splits them, and fails
the hunk like a file it cannot read (`Failed to read file to update PATH:
the file has N lines, more than the 1000000 a patch updates`). The
editor follows the measured hosted results: `view`
returns the text with its line counts, where lines are the pieces between
`\n`; `str_replace` and `insert` return one unified diff hunk with three lines
of context; `create` reports whether it overwrote a file. Failures use the
hosted codes `file_not_found` and `invalid_tool_input`, and unknown input
fields are ignored. Relative paths resolve against the working directory. A
`str_replace` whose `old_str` occurs more than once fails, naming the first
ten lines it occurs on and how many more (`Multiple occurrences of old_str in
lines 1, 2, …, 10 and 3990 more.`); the lines are counted in one pass over
the file, however many occurrences it has.

A write sends the new contents and their length in bytes to a script that
stores them in a temporary file under `/tmp/.bitrouter/run` and copies them
over the file, creating its directory, only when that many bytes arrived;
the temporary file is removed either way. So a write cut short, as for an
abandoned call, leaves the file as it was, never empty or partly written,
and fails with a sandbox error. Copying keeps an existing file's inode,
mode, owner and links, and writes through a symbolic link to where it
points.

A `view` keeps at most `output_cap` characters of its content. Anthropic's
reference editor, whose text the editor follows, keeps the start of a long
view, and so does the gateway: whole lines from the first one shown, or only
the start of the first line when that alone is longer, then one marker line,
`[... N bytes omitted; use view_range to see more ...]` for a file or `[... N
bytes omitted; view a subdirectory to see more ...]` for a directory, where N
counts the bytes after the kept text. `num_lines` counts the kept lines, not
the marker, and `total_lines` stays the whole file's or listing's count, so
the model can view the rest by range. The line numbers stay right because
the end of the view, not its middle, is left out; shell output's head and
tail halves would misnumber the tail. A directory listing is fetched up to
the bytes the cap can take, at most 1 MiB, with the whole listing's entry
and byte counts.

The V4A parser is copied from Codex's `codex-rs/apply-patch`: `parser.rs`
from the last revision before its streaming parser (`7b3de63`), which is
self-contained, and `seek_sequence.rs`, the line-ending-preserving
`text_file.rs` and the replacement logic from `dea51a3`, with their tests.
Codex and BitRouter are both Apache-2.0; each copied file names its source
and notes the changes. Marker lines ignore trailing whitespace, as in Codex
today. `apply_patch` behaves like Codex's: the patch may be wrapped in a
heredoc; relative paths resolve against the working directory; hunks apply
in order and keep each file's line endings; the first failing hunk stops the
patch with exit 1 and its message on stderr, and earlier hunks stay applied;
success is exit 0 with Codex's summary (`Success. Updated the following
files:`, then `A`, `M` and `D` lines). Three differences: the `***
Environment ID:` preamble, which selects among several execution
environments, is refused; a move onto its own path keeps the file instead
of deleting it; and the search for a patch's lines is bounded.

A move whose destination is the source's own path once `.` and repeated
slashes are removed, such as `./a.txt` for `a.txt`, updates the source in
place. Otherwise the gateway writes the destination, then removes the
source unless the sandbox's `test -ef` reports that both are the same
file: a symbolic or hard link to the source, or a path through `..` that
leads back to it, such as `sub/../a.txt`. `..` is resolved as the file
system resolves it: when `dir` is a symbolic link, `dir/../a.txt` lies in
the parent of the directory `dir` points to, so the file moves there. A hard
link to the source keeps both names, where Codex removed the source. When
the sandbox's shell cannot answer (its `test` has no `-ef`), the patch
fails after writing the destination and the source stays, so a move never
deletes the file it wrote.

Codex's matcher tries every position of a file in four passes, comparing
each line of the chunk until one differs, and the last pass allocates for
every comparison. A file of 80,000 equal lines and a chunk that repeats
8,000 of them before a line the file lacks took over four minutes in a
debug build. The gateway keys each line once per pass, compares hashes of
the keys and checks a window whose hashes all match against the keys
themselves, so each pass finds what Codex's finds. One patch may make 100
million line comparisons in all, about 0.6 seconds in a debug build; a hunk
whose search would make more fails like one whose lines are not found, with
`Failed to find expected lines in PATH: the search gave up after 100000000
line comparisons; use fewer or more distinctive context lines`. A chunk that
the last pass finds after the first three scanned a whole 10 MiB file of
five-byte lines needs about 6 million. With the work that grows with the
file, such as splitting it into lines and keying them, the worst case for
a 10 MiB file ends within 3 seconds in a debug build. The search runs on a
blocking thread, so it never holds up the gateway's other requests.

Codex's crate is not on crates.io, and a Git dependency would pull in its
exec server and tree-sitter, which the gateway does not need. The gateway
installs no `apply_patch` or `str_replace_based_edit_tool` command in the
sandbox, so a rendered heredoc command runs there as typed only if the
image provides one. Rendering does not depend on it.

**No re-execution.** A command that started is never run again. If the
upstream fails after an execution, the loop keeps its in-memory checkpoint. A
retry or fallback continues from the recorded results instead of repeating
side effects. The only script the gateway runs twice is one the driver
reports the sandbox refused to start because it is suspended or stopped
(see [Lifecycle](#lifecycle)): it never started. Each script the gateway
runs, a command's wrapper or a control script, is retried on its own, once,
after the sandbox is resumed; a refusal after a command started repeats
only the refused control script, such as the read of its outputs, never the
command. A command whose sandbox is resumed only after the command's stop
time does not start, and its call reports the failure.

Code inside the sandbox can print the refusal itself, for example through
a replaced `sh` that runs the command and then prints it. So before a
script runs again, the driver reads the container's state from outside it
(Docker's `inspect`). Only a container it reads as suspended or stopped
is resumed, from that state, and the script runs again. Scripts refused
at once share that one resume: a refused script that started before
another one's confirmed resume runs again without reading the state, since
the container was dormant then. A container read as neither suspended
nor stopped, as while it runs, was not refused; nothing is resumed, the
script does not run again, and the call fails with a sandbox error. This
leaves one narrow exception: a printed refusal believed because the
container really was suspended or stopped at about the same time, as when
another call of it was refused and resumed it then, runs that container's
own script once more. It repeats only what code in that container could
run anyway, inside that container, so it does not cross an isolation
boundary.

### Upstream results

The upstream receives each result in its call's dialect, from a fixed,
deterministic formatter over the outcome: each command's stdout, stderr and
exit status, a patch's result, or an editor outcome (see
[Reversible rendering](#reversible-rendering)). Changing a format changes the
rendering version.

| Upstream call | Result |
| --- | --- |
| Native `shell_call` | `shell_call_output` with status `completed`, one `{stdout, stderr, outcome}` per command, where `outcome` is `{"type":"exit","exit_code":N}` or `{"type":"timeout"}`, and the call's `max_output_length` when it set one |
| Native `apply_patch_call` | `apply_patch_call_output` with status `completed` or `failed` and the patch's stdout and stderr as `output` |
| Function `shell`, native or function `bash` | Command text |
| Function `apply_patch` | The command text of the patch's stdout, stderr and exit code |
| Native or function `str_replace_based_edit_tool` | Editor text, or an error result with the failure's message |

A native `apply_patch_call` names one file operation. Its `diff` is the body
of a V4A file section, so the gateway runs `*** Begin Patch`, an `*** Add
File:`, `*** Update File:` or `*** Delete File:` line with the path, the
`diff` and `*** End Patch`. A path that spans lines is refused.

The command text of one command is its stdout; then, when stderr is not
empty, a `[stderr]` line and stderr; then, unless it exited 0, an
`[exit code N]` or `[timed out]` line. Each added line starts on a new line.
A command without output that exited 0 reads `[no output]`. The commands of
one function `shell` call with several commands each get a `[command N]`
line (1-based) before their text. A `bash` restart reads
`[session restarted]`.

The editor text follows Anthropic's reference editor. A file `view` reads
``Here's the result of running `cat -n` on PATH:`` and the shown lines, each
as its line number right-aligned in six columns, a tab and the line; the
marker line of a capped view follows them unnumbered. A directory `view`
reads `Here's the files and directories up to 2 levels deep in PATH,
excluding hidden items:` and the listing. `create` reads `File created
successfully at: PATH`, or `overwritten` for an existing file. `str_replace`
and `insert` read `The file PATH has been edited:` and the unified diff
hunk. PATH is resolved against the working directory.

A call the loop cannot run, because its input is invalid, its container is
not found, a new container would exceed a limit, the sandbox fails, it times
out or the approval policy denies it, still gets a well-formed result: for a
native `shell_call` a `shell_call_output` with one command that exited 1 with
the reason on stderr, for a native `apply_patch_call` a `failed`
`apply_patch_call_output`, and for the other dialects an error result with
the loop's error text, a denial's reason included. Only a Messages target
receives an error result's status. Other targets receive the same text
without it: Chat Completions and Responses would send the text alone, and
GenerateContent cannot send an error result at all, so a failed call never
excludes a target of its dialect. This holds as well for a failed call the
client replays, and in a request with `tool_choice` `none`, which gives the
upstream no tools. An editor input that does not parse is the hosted
`invalid_tool_input` failure. An input that does not fit the call's schema
fails before its container is created or resumed.

Each result also carries the structured outcome, which the loop never sends
upstream, for rendering the call to the client.

## Rendering

Rendered items follow the vendor's hosted shapes exactly, as measured.

### Responses clients

Each upstream call becomes one provider-executed `shell_call` with
`status: completed` and `environment:
{"type":"container_reference","container_id":…}` naming the request's
container, then one `shell_call_output` with `status: completed` and one
`{stdout, stderr, outcome}` for each of the call's commands. `outcome` is
`{"type":"exit","exit_code":N}` or `{"type":"timeout"}`. The action always
carries `commands`, `timeout_ms` and `max_output_length`, the limits as null
unless the upstream call set them.

| Upstream call | `shell_call` commands | `shell_call_output` |
| --- | --- | --- |
| GPT `shell_call` (local) or function `shell` | The same commands, `timeout_ms` and `max_output_length` | One entry per command, and the call's `max_output_length` when it set one |
| GPT `apply_patch_call` or function `apply_patch` | `apply_patch <<'EOF'`, the V4A patch and `EOF` | The patch's stdout and stderr, exit 0 (success) or 1 (failure) |
| Native or function `bash` | `[command]`; a `restart` runs the restart marker (see [Messages clients](#messages-clients)) | The command's outcome; a restart prints nothing and exits 0 |
| Native or function `str_replace_based_edit_tool` | `str_replace_based_edit_tool <<'EOF'`, the input as compact JSON in its original key order, and `EOF` | The editor text (see [Upstream results](#upstream-results)) on stdout with exit 0, or the failure's message on stderr with exit 1 |

A call the loop could not run shows one entry that exited 1, with the
reason, a new line and `[not run]` on stderr, whatever its command count.
The last line tells it apart from a command that exited 1 with the same
stderr, which the upstream saw as a different result; a command that really
exits 1 with no stdout and that last stderr line reads back as a call that
did not run. A call whose input the rendering cannot show shows an empty
command, as for Messages clients.

The calls of a round come first, then their outputs. In a mixed turn the
client's `function_call` items keep their place among the calls, before the
outputs. Responses has no response-level container field, so the response
itself names no container.

The gateway never emits a hosted `apply_patch_call`. Both Agents SDKs fail on
one: without a client `ApplyPatchTool` the run raises `ModelBehaviorError`,
and with one the SDK applies the patch locally a second time (see
[Evidence](#evidence)). The heredoc form works in both.

A finished response never contains a `shell_call_output` with status
`in_progress`. The JS Agents SDK treats one as pending and sends another
request.

Item ids carry the gateway marker after OpenAI's prefix: `sh_br` for a
`shell_call` and `sho_br` for its output, then 32 hex digits of a SHA-256
digest of the request id and the rendered call id. They are unique within a
response whenever the call ids are, which pairing a call with its output
needs anyway, and across responses because request ids are. The inverse
never reads them.

Rendering keys on the client's protocol: a request that does not come from a
client of its hosted tool's protocol keeps the default router items.

### Messages clients

| Upstream call | Client sees |
| --- | --- |
| Native or function `bash` | `server_tool_use` `bash_code_execution` with `{command}`, then `bash_code_execution_tool_result` with `{type: bash_code_execution_result, stdout, stderr, return_code, content: []}` |
| Native or function `str_replace_based_edit_tool` | `server_tool_use` `text_editor_code_execution` with the same input, then `text_editor_code_execution_tool_result` with the measured result type (`text_editor_code_execution_create_result {is_file_update}`, `…_view_result {file_type, content, num_lines, start_line, total_lines}`, `…_str_replace_result {old_start, old_lines, new_start, new_lines, lines}` for `str_replace` and `insert`, or `text_editor_code_execution_tool_result_error {error_code, error_message}`) |
| Native or function `shell` with *n* commands | *n* `bash_code_execution` calls, then their *n* results |
| Native or function `apply_patch` | `bash_code_execution` running `apply_patch <<'EOF'`, the V4A patch and `EOF`, then a result with the patch's stdout, stderr and exit code |

`server_tool_use` carries `caller: {"type":"direct"}`. A `bash` `restart` is
rendered as the command `# bitrouter: restart the bash session`, and its
result is empty with `return_code` 0. A timed-out command reports
`return_code` 124 and its partial output, and its stderr ends with a
`[timed out]` line. A call the loop could not run reports
`bash_code_execution_tool_result_error` or
`text_editor_code_execution_tool_result_error` with `error_code`
`unavailable` and the reason as `error_message`; the measured bash error has
no `error_message`, which the gateway adds. A call whose input the rendering
cannot show (a restart, or an input it could not run with) shows an empty
command or input. The calls of a round come first, then their results, as
the vendor emits parallel calls. In a mixed turn the client's `tool_use`
blocks keep their place among the calls, before the results.

### Rejected alternative

Decomposing a V4A patch into `text_editor_code_execution` blocks (create, one
`str_replace` per hunk, delete as `rm`) looks more native to Messages clients.
It is lossy, though: hunk anchors and `move_to` cannot be recovered from
`old_str`/`new_str`. Replay would need the original patch stored somewhere.
The heredoc form is lossless and matches the Responses rendering.

### Streaming

- A call is emitted when its upstream call completes. Its result is emitted
  whole, like the vendor does for hosted results.
- A Responses stream emits each `shell_call` and `shell_call_output` as one
  `response.output_item.added`, whose copy of the item has `status:
  in_progress` as the vendor's stream opens items, and one
  `response.output_item.done` with the finished item. The terminal
  `response.completed` lists the finished items; none is `in_progress`.
- While a command runs, the gateway's existing SSE comment keepalive keeps
  the stream open for both protocols.
- A Messages response carries the container as `{id, expires_at}`, with
  `expires_at` in RFC 3339, once the container exists: when a call created
  it or the request referenced it. A minted id that no call created is not
  reported. A Messages stream carries it in its terminal `message_delta`
  (`delta.container`), as measured; the gateway's `message_start` omits the
  `container: null` the vendor sends.

## Reversible rendering

Clients replay what they saw. The upstream must receive exactly what it
originally produced, or thinking-block history checks, prompt caching and
encrypted reasoning all break. The gateway does this without storing
transcripts. Rendering is a pure, versioned function, and every rendered item
can be mapped back:

- **Call ids** are self-contained. A rendered call id is the vendor's call id
  shape with the gateway marker, then compact JSON, base64url-encoded without
  padding: `srvtoolu_br1_` for a Messages `server_tool_use` and `call_br1_`
  for a Responses `shell_call`'s `call_id`. `br1` is the rendering version,
  shared by both protocols. Neither prefix collides with a vendor id:
  Anthropic's continue `srvtoolu_01`, and OpenAI's have no `_` after
  `call_`. An id rendered for one protocol does not decode for the other. The
  JSON carries everything the inverse needs that the client does not see:

  | Field | Carries | Present |
  | --- | --- | --- |
  | `c` | The upstream call id | Always |
  | `k` | The upstream dialect: `native_shell`, `function_shell`, `native_apply_patch`, `function_apply_patch`, `bash` (native or function) or `editor` | Always |
  | `i`, `n` | The command index and count | For a Messages rendering of a `shell` call with several commands; a Responses `shell_call` shows every command |
  | `a` | The raw arguments | When the rendering cannot show the input: a restart, or an input the call could not run with |
  | `x` | The input with each shown value it has replaced by `null` in place | When the shown values alone, in their usual order, do not rebuild the input, such as a `shell` call's `timeout_ms` and `max_output_length` for a Messages client, or a limit a Responses client sees as null that the input left out |
  | `e` | The line ending a heredoc dropped from a function patch or a native diff | When it is not `\n` |
  | `m` | The upstream call's provider metadata, such as a native `shell_call`'s `status` and `environment` or a thought signature, without the OpenAI item `id` | When not empty |

- **Inputs** are carried verbatim, or in a framing (the heredoc) that the
  inverse parses exactly. A native `apply_patch_call` shows as the
  one-operation V4A patch of its operation. The rebuilt arguments are the
  input object serialized compactly, with the original key order.
- **Tool results** the upstream saw are produced by the fixed formatter of
  [Upstream results](#upstream-results) from the values the client sees:
  stdout, stderr and the exit status, a timeout (`return_code` 124 with the
  `[timed out]` stderr line for a Messages client, the `timeout` outcome for
  a Responses client), a patch's result, an editor outcome or its text, or a
  failure's message (an `unavailable` error, or the `[not run]` stderr line).
  A Messages command that really exits 124 with that last stderr line reads
  back as a timeout.
- **Turn structure.** Messages collapses the upstream's alternating
  assistant and tool turns into one assistant message. The inverse splits it
  after each run of rendered result blocks: the blocks before the run, with
  each upstream call in place of its first rendered call, form the assistant
  turn, and the results form the tool turn. Every rendered call needs its
  result in the same run. A Responses client replays each item as an input
  item of its own instead. The inverse joins each run of assistant items
  that holds rendered calls, such as reasoning, text and the calls, into one
  assistant turn, and the run of tool items right after it into its tool
  turn: the upstream results in call order, then any other tool item. Every
  rendered call needs its output in that run.
- **Mixed turns** (see [Tool loop](#tool-loop) item 10) replay as the turn
  the gateway would have sent had it continued the loop with the client's
  results: one assistant turn with every call in its original order, the
  sandbox's in the target's dialect and the client's unchanged, then one
  tool turn with the sandbox's results in call order and then the client's
  results. The client's calls sit before the rendered results, so they fall
  in the same run as the rendered calls. A Messages client answers them in
  its next user message, whose `tool_result` blocks join that tool turn:
  the upstream receives one user message that answers every `tool_use` of
  the assistant message, as Anthropic requires, followed by any other
  content of the client's message. A Responses client's
  `function_call_output` items follow in the run of tool items already.
- **Thinking and reasoning** blocks pass through untouched. A `store: false`
  Responses client must request `reasoning.encrypted_content`, as with
  OpenAI directly.

The inverse runs for each fallback candidate before its admission. When the
candidate speaks the original dialect (by the history dialects of
[Upstream dialects](#upstream-dialects)), it receives exactly the call id,
name, input object, provider metadata and result the upstream produced and
saw. Otherwise the call is converted to the candidate's dialect: its
commands (a `shell` call's commands, a `bash` command, the `apply_patch`
heredoc, the restart marker, or a `str_replace_based_edit_tool` heredoc of
an editor input) become one native or function `shell` call, or one `bash`
call each with the ids `<id>_<index>` when there are several. Their results
come from the same formatter; an editor command reads as a command that
printed its text or failed with its message. A `shell` call keeps its
`timeout_ms` and `max_output_length`. The in-request dialect pinning applies
only to calls the upstream made in the current request.

The gateway refuses, with 400, replayed history with an unknown rendering
version, an id that does not decode, an item rendered for the other client
protocol, a rendered call without its result and any other history it
cannot invert. It never guesses. Property tests check that inverting a
rendering returns the original for every upstream dialect and both client
protocols, and that both protocols convert a call alike.

## Refusals

Refused with 400 before dispatch:

- An in-scope hosted tool with no sandbox configured and no target of its
  protocol.
- An allowlist `network_policy`, any `domain_secrets`, `skills`, `file_ids`
  or `memory_limit`.
- A request that expects no network when the sandbox declares
  `network: open`, unless `allow_network_mismatch` is set (see
  [Network](#network)).
- `container_upload` blocks, and file inputs addressed to the container.
- `code_interpreter`; `background: true`, `multi_agent` or `conversation`
  with an emulated tool; programmatic tool calling against an emulated tool.
  A `previous_response_id` is not refused (see
  [State ownership](#state-ownership)).
- A client tool whose name collides with an injected dialect tool.
- Replayed gateway-rendered items in a request that does not emulate a
  hosted sandbox tool: one without the declaration, or one whose container
  reference the gateway did not issue.
- Replayed history that cannot be inverted (see
  [Reversible rendering](#reversible-rendering)).

Unknown, foreign-scope, wrong-protocol and destroyed gateway container ids
are refused before routing with `404 not_found`, after the 400 refusals (see
[Container identity](#container-identity)). A gateway id of the other
protocol's shape, such as `container_br…` in a Responses
`container_reference`, is such a reference rather than a vendor id to
delegate.

## Sandbox drivers

| Capability | Required | Used for |
| --- | --- | --- |
| `exec`: command to stdout, stderr and exit status, with timeout and process-group kill | Yes | All shells |
| File read and write | Yes | Edits, `apply_patch` |
| Interactive process with stdin | Yes | Claude persistent `bash` session |
| State read from outside the sandbox | Yes | Confirming a refusal before a script runs again |
| Memory suspend and resume | No | Pausing during inference and between requests |
| Filesystem snapshot | No | Archive |

Docker ships first: it is local and runs in CI. A cloud driver with
memory-preserving suspend follows. A fake driver backs the unit tests. The
driver interface is also the base for the isolation tier in
[issue #735](https://github.com/bitrouter/bitrouter/issues/735).

A driver provides the lifecycle operations and two shell primitives: run a
POSIX `sh` script to completion, and keep one running with piped stdin and
stdout. A run takes a limit on the bytes read of each output stream; past
it, the driver kills its client at once and fails with a protocol error
(see Output bounds). The caller of a kept-running script bounds what it
reads. Process groups, timeouts, output capture, the persistent session and
file access are POSIX shell scripts built on those primitives, so every
driver shares them. The sandbox image needs `/bin/sh`, `setsid`, `cat`,
`head`, `tail`, `wc`, `mkdir`, `dirname`, `rm`, `sleep`, `find` and `sort`,
which Debian, Ubuntu and Alpine base images include. An image without
`setsid` is refused when a command runs.

A driver creates a sandbox under the handle the registry chose and recorded,
and destroys one by handle, counting a missing sandbox as destroyed. Resume
receives the recorded dormant state but must start from the sandbox's actual
state, which a restart or an interrupted operation can change, and succeed
if the sandbox already runs. A run that the sandbox refuses to start because
it is suspended or stopped fails with a distinct not-running error. The
driver reports it only for a refusal that proves the script never started,
and classifies it in one place. It also reads the state the sandbox is
actually in from outside the sandbox, suspended, stopped or neither, which
the gateway checks before it believes a refusal (see No re-execution).

The Docker driver runs the `docker` command-line client as a child process
that is killed when dropped, and adds no dependency. `exec`, `pause`,
`unpause`, `stop`, `start` and `rm` map to client commands, and the
persistent session is `docker exec -i` with a shell. Containers start with
`--init`, the handle as `--name`, the label `bitrouter.sandbox=1` and a
`/bin/sh` idle loop as entrypoint, so the owner's image needs no
long-running entrypoint of its own. When `unpause` or `start` fails, resume
reads the container's status with `docker inspect` and unpauses a paused
container, starts a stopped one (Docker's `created` and `exited`, Podman's
`configured`, `created`, `stopped` and `exited`), and accepts a running one.
The same status is the state the driver reads: `paused` is suspended, the
statuses that `start` brings back are stopped, and any other is neither.
`docker exec` refuses a paused or stopped container before starting
anything: Docker exits 1 with the single line `Error response from daemon:
Container NAME is paused, unpause the container before exec` or `... is not
running`, Podman exits 125 with `Error: can only create exec sessions on
running containers: container state improper`. Only that exit status with
that one line on stderr and nothing on stdout is the not-running error; a
script's own failure never is, and one that prints that line itself is
caught by the status.
The owner's `docker run` options pass through unchanged. A Docker-compatible
client such as Podman's also works. The driver lives in the gateway
application, not a new package.

## Sandbox ownership

The sandbox belongs to its owner, the operator who brings it. The owner
configures the image, the user commands run as, resources, isolation and
egress. The gateway passes those settings to the driver and does not choose
them. For example, whether commands run as root is the owner's decision.

The gateway is responsible only for what it adds as a router:

- Caller isolation. Container ids are unguessable and bound to their owner, so
  one user cannot reach another user's sandbox (see
  [Container identity](#container-identity) for the `skip_auth` case).
- No escalation. The gateway never adds privileges, devices or host mounts
  that the owner did not configure.
- Credentials. Sandbox provider credentials stay in the gateway and are never
  exposed inside the sandbox.
- Audit. Each operation the gateway runs in a container emits a span event
  whose content follows the telemetry content capture setting, which is
  off by default, and an opt-in JSONL recorder, like the routing decision
  log, records full commands (see [Audit](#audit)).
- Contract fidelity. When the client API exposes an environment property as a
  request field, the gateway must not claim to honor it unless the configured
  sandbox does (see [Network](#network)).

### Network

Network access is the one environment property both client APIs expose.
OpenAI disables container networking unless the client sends an allowlist
`network_policy`. Anthropic containers have no internet. A request therefore
expects no network when it declares `code_execution`, or `shell` with no
`network_policy` or with `{"type":"disabled"}`.

The owner must declare the sandbox's actual egress as `network: none` or
`network: open`. The field has no default. When the owner declares `open`, a
request that expects no network is refused with 400 before dispatch, naming
the setting. The owner can accept these requests anyway by setting
`allow_network_mismatch: true`; the gateway then serves them on the open
network. Allowlist policies stay refused (see [Refusals](#refusals)).

### Audit

An operation is one command of a `shell` call, a command or restart of the
persistent `bash` session, a text editor command or an `apply_patch`. Each
operation the gateway runs in a container emits one `tracing` event,
`sandbox operation`, at `info` in the request's span. With an OpenTelemetry
exporter it is a span event; it also reaches the gateway's log, and a log
filter that hides `info` drops it from both. The operation of an abandoned
call (see [Lifecycle](#lifecycle)) emits it too, in the span it started in.
A call that runs nothing in a container, because its input is invalid or it
gets no container, emits nothing.

The event carries the `request_id`, `container_id` and `call_id`, the
`kind` (`shell`, `bash`, `bash_restart`, `text_editor` or `apply_patch`), a
`shell` command's `index` and the `outcome`: `exit` with its `exit_code`,
`timeout`, `done`, `failed` with the editor's `error_code`, `error` with the
sandbox failure's `error_kind` (`unavailable`, `refused`, `protocol` or
`io`), or `abandoned`. It also carries `duration_ms`, `stdout_bytes`,
`stderr_bytes` and `truncated`, as in the table below. Only when telemetry
content capture is `full`, the setting that also exports prompts and
responses (`plugins.bitrouter-telemetry.otel.content_capture: full`,
`plugins.bitrouter-telemetry.telemetry.level: full` or
`BITROUTER_TELEMETRY_CONTENT_CAPTURE=full`), does it carry content: the
`command` of a `shell` or `bash` command, the `patch`, the editor command's
name as `edit` and its `path`, and a sandbox failure's message as `error`,
each cut to the content attribute limit (128 KiB unless
`BITROUTER_TELEMETRY_CONTENT_ATTR_MAX_BYTES` sets it). Without an exporter,
capture is off. The event never names the container's owner, not even by
the owner's HMAC.

When `BITROUTER_SANDBOX_COMMAND_JSONL` names a file at startup, the gateway
appends one JSON line per operation to it, whatever the capture setting. A
file it cannot open for appending fails startup. The file is created with
its directory, readable only by its owner on Unix, and opened again for
each line, so a rotated file is followed. A thread of its own writes the
lines in order, so no request waits for the file. A line it cannot write is
logged as a warning and dropped, and the call goes on. At most 4096 lines
wait for the thread, so a stalled file cannot fill the gateway's memory with
commands: while the queue is full, further lines are dropped and counted,
and the call goes on. The first line dropped after the thread last reported
is logged as a warning, and the thread logs the count once the queue drains
or at a flush. Shutdown waits up to 5 seconds for the lines already queued,
retrying a full queue rather than blocking on it. The file holds whole
commands, which can contain secrets, and never the outputs.

| Field | Value |
| --- | --- |
| `started_at` | When the call asked for the operation, in RFC 3339 with milliseconds; a `shell` command may then wait for a command slot, and one that gets none before its call's deadline ends as a `timeout` without running |
| `request_id`, `container_id`, `call_id` | The gateway request id, the container id and the upstream call id |
| `kind`, `index` | As in the span event; `index` only for `shell` |
| `command` | The whole command line of a `shell` or `bash` command |
| `patch` | The whole V4A patch, for a native `apply_patch_call` the one-operation patch the gateway runs |
| `edit` | The whole editor input: `command`, `path` and the fields of that command |
| `cwd` | The call's working directory |
| `outcome` | `{"type":"exit","exit_code":N}`, `{"type":"timeout"}`, `{"type":"done"}`, `{"type":"failed","error_code":C}`, `{"type":"error","error_kind":K,"message":M}` or `{"type":"abandoned"}` |
| `duration_ms` | Milliseconds from `started_at` until the operation ended |
| `stdout_bytes`, `stderr_bytes` | A command's whole streams, as kept in the sandbox; a patch's output; an editor's text or failure message. Absent when the operation ended without output: a restart, an error or an abandoned call |
| `truncated` | Whether the result the model reads leaves output out |

## Metering

Token usage is summed across loop iterations, as the server tool loop already
does. The gateway records no non-token cost today. Sandbox time is
accumulated per container state on the container record, which leaves the
request metering table unchanged. The native usage fields carry no sandbox
time.

## Configuration

The [configuration specification](../../protocol/configuration/README.md) and
its generated schema are normative (`configuration/1.0.0-beta.9`). An example:

```yaml
server_tools:
  sandbox:
    driver:
      kind: docker            # the only driver so far
      image: debian:bookworm-slim
      cli: docker             # or podman
      run_args: [--network, none, --memory, 2g]   # the owner's docker run options
    responses_idle_ttl_secs: 1200
    messages_idle_ttl_secs: 3600
    command_timeout_secs: 120
    command_timeout_max_secs: 600
    output_cap: 30000         # characters per stream, and per editor view, when the call sets none
    max_containers: 32        # containers at once, until destroyed
    max_containers_per_user: 8
    max_concurrent_commands: 8   # one-shot commands at once in one container
    network: none             # required: none | open, the sandbox's real egress
    allow_network_mismatch: false
```

The image, user, resources, isolation and egress are the owner's settings,
passed through to the driver unchanged; `network` declares the resulting
egress. Durations use integer `*_secs` fields, like the rest of the
configuration. The limits bound what one deployment's callers can make the
gateway host hold: containers, whose memory a suspend keeps, and `docker
exec` client processes. The mapping and its driver reject unknown fields.
`server_tools` itself stays open, so an older binary starts without the
sandbox and then refuses or delegates. `run_args` must not set
`--entrypoint`, `--rm` or `--name`, which the driver needs for its container
lifecycle. `server_tools` changes need a restart; `bitrouter reload` does
not apply them.

The [BitRouter skill](../../../skills/bitrouter/SKILL.md) is updated in the same
change as the CLI and configuration surface.

## Evidence

The measurements behind this design are below. Raw captures are not
committed, following repository policy.

**OpenAI hosted `shell`** (2026-12-15, gpt-5.4-mini):

- Each command runs in a fresh `/bin/bash -c` with cwd `/mnt/data`. `cd`,
  environment and functions do not carry over.
- Commands in one call run concurrently. A failure does not stop the others.
- Files and detached processes persist across calls and requests.
- The model sends `timeout_ms: null`.
- One completed response had a `shell_call_output` with status `in_progress`.

**Anthropic `code_execution_20260521`** (2026-12-16, claude-haiku-5-5):

- Each `bash_code_execution` call runs in a fresh bash with cwd `/`,
  `HOME=/root`, as root.
- Parallel calls run concurrently.
- The call's process group is killed when it ends. `setsid` processes survive
  across requests.
- There is no output truncation.
- `expires_at` is about one hour after the last use.
- The kernel is Firecracker. After a gap, uptime read 0 min and process
  elapsed times were frozen, which is consistent with memory snapshot and
  restore.
- One `text_editor` `view` returned a spurious `unavailable` error.

**Agents SDKs** (2026-12-16, openai-agents 0.27.0 and @openai/agents 0.23.2,
against a fake Responses server):

- Hosted `shell_call` plus `shell_call_output`: no client execution and no
  extra request.
- `apply_patch_call` without a client tool: `ModelBehaviorError`.
- `apply_patch_call` with a client tool: applied locally, the gateway's output
  discarded, and another request sent.
- The heredoc `shell_call` was accepted in every case.
- An `in_progress` output caused the JS SDK to send another request.

## Verification plan

- Rendering: property tests check that inverting a rendering returns the
  original, for every cell of the client × upstream matrix. Ingress tests cover
  every refusal.
- Execution: the fake driver covers the loop, concurrency, a flooded
  session stdout and the no-re-execution rule: a pipeline test runs a
  sandbox command in one turn, fails the next turn's first candidate and
  checks that the fallback candidate receives the recorded result while
  the command ran once, streamed and as JSON. Timeouts are covered where
  they arise: lifecycle operations of a driver that never returns time out
  under the fake driver (see Lifecycle), a unit test checks the dialect
  shape of the failed result a call past the loop's limit gets, fake-driver
  tests on a paused clock run 32 commands of 25 seconds through 8 slots and
  two `bash` calls against one session past a call's deadline and check
  every outcome, and the Docker tests below time out real commands.
  Rendering and history property tests include commands that never
  started. Unit tests also cover output caps, a capped file `view`, the
  bounded driver read, the `str_replace` line listing, a zero `timeout_ms`,
  patch moves onto aliases of the source, the patch search's passes and
  budget, and a search past the budget, which fails within seconds while
  the runtime's only worker keeps serving other tasks. They also cover
  files over the line limit, refused by `view`, `str_replace`, `insert`
  and a patch for each kind of line ending, a file at the limit shown, and
  the edit slots: an edit and a patch waiting for a slot past their
  deadline fail and change nothing, and a patch whose sandbox is slow to
  read its file holds no slot meanwhile. Docker integration
  tests cover process groups, detached processes, command timeouts, output
  spill with the stream sizes the audit trail records, persistent sessions
  and commands that end them, commands past the argument length limit,
  output past the driver's read bounds, capped file and directory views,
  patch moves onto links and through a linked directory, file access, input
  cut short (a driver that delivers part of stdin, and calls abandoned at
  many points of their transfer: files end whole or as they were, commands
  run whole or not at all), suspend and archive. They are ignored in
  ordinary test runs; the gateway CI job runs them against
  `debian:bookworm-slim`.
- Audit: unit tests check that the recorder appends one line per operation
  with its whole command, patch or editor input, outcome and sizes, that a
  line it cannot write is dropped while recording goes on, that lines past
  the queue of a stalled file are dropped and counted while a flush still
  returns, and that span
  events carry no content by default and content cut to its limit under
  `full` capture, in the span the operation started in. Fake-driver tests
  check that each command of a `shell` call reaches the recorder through
  the toolset, and that a command whose call is abandoned is recorded as
  abandoned.
- Lifecycle: the fake driver covers abandoned calls, releases and
  creations, the kill of abandoned commands before a suspend, driver calls
  that never return, background recovery, containers a previous process left
  running, failed creations, and the container and command limits, including
  concurrent creations at a limit: eviction of the least recently used idle
  container, never one in use, the limit when every container is in use,
  the gateway limit across owners, an evicted id found by no later call, an
  eviction whose destroy fails, which leaves the new container serving and
  the evicted one due, and a creation that fails, which leaves the
  container claimed for it as it was, unexpired and usable. A container
  whose request holds it is never evicted, a hold lapses at its latest
  time, and a count over a lowered limit shrinks by as many idle
  containers as it takes. Through the loops, a request's container is in
  use between its rounds, and its hold ends when the non-streaming loop
  returns, when the stream ends and when the stream is dropped. They also
  cover a container paused while its record says running, whose refused
  command runs once after a resume, commands refused at once, which share
  one resume and each run once, a refusal after a command started, which
  repeats no command, a refusal printed by code in a running container,
  which resumes nothing and runs the command no second time, and a
  container resumed after a command's stop time, which starts nothing.
  Unit tests cover the Docker driver's refusal classification and its
  resume statuses. Docker integration tests cover abandoned commands and
  creations, the state `inspect` reads of a running, paused and stopped
  container, and containers stopped, paused or resumed behind the
  registry's back.
- Clients: the
  [SDK client suite](../streaming-tool-loop/sandbox-clients.test.ts) runs
  the JS Agents SDK (`@openai/agents`, a `container_auto` `shellTool`) and
  the Anthropic SDK (`code_execution_20260120`) on the two-Core setup below,
  streamed and as JSON. The Agents SDK finishes each run with one request
  and executes nothing locally. It takes the rendered `apply_patch` heredoc
  as a hosted `shell_call`, and replays its run history into the same
  container through a `container_reference` `shellTool`. The Anthropic SDK
  reads the hosted blocks and the container and sends both back for the next
  turn, with the SDK's default `anthropic-version` (`2026-10-21`), which
  the outer Core forwards through Executions. Each replay reaches the
  upstream as exactly the calls and results it produced and saw. The Python
  Agents SDK is covered only by the evidence above.
- Loop: unit tests run each script through the streaming and the
  non-streaming loop and check that the response holds what the stream
  shows: truncation at the iteration and error caps, mixed turns in either
  call order, with a denied call and with a default router call that returns
  the turn whole, the `auto` choice of the turn after a forced one, and a
  later round under the budget of an earlier sandbox round. Codec tests show
  mixed turns to Messages and Responses clients, streamed and as JSON, with
  dense block and output numbering, and replay them with the client's
  result: every target gets one assistant turn and one tool turn, and the
  target of the upstream's dialect gets exactly the loop's own
  continuation, with the client's results after the sandbox's. Each
  target's wire form of a forced hosted choice is checked too.
- Ownership: tests check that another user's key, the other client protocol
  and an unknown id all get the same not-found error, and that a rotated key
  of the owner still reaches the container.
- Context container: selection tests check that a `container_auto` request
  reuses the container the last replayed `shell_call` names, else the one a
  continued response recorded, that replay takes precedence, and that a
  foreign, unknown or other-protocol container, a context without one and a
  Messages request get a new container, which the request's own
  continuation records. A continuation test checks that a published
  response carries its request's container to the next request, and an
  assembly test that the continuation runtime runs before sandbox selection.
- Two-Core: the
  [two-Core sandbox suite](../streaming-tool-loop/sandbox-executions.test.ts)
  runs an outer Core with an emulated Docker container against an inner Core
  through Executions, for Responses and Messages clients, streamed and as
  JSON, with the function dialects and with the native dialects of
  `client_shell` and `client_bash_editor` targets. Every turn is admitted
  with no `422 unsupported_input` and leaves its own receipt. The upstream
  receives only the injected client tools, and a replayed response reaches
  it as the original calls and results. This checks the
  [Deployment scope](#deployment-scope) claim that the injected tools are all
  forwarded client tools; the native `apply_patch` is declared to the
  upstream but not called. A mixed turn, in which the upstream calls the
  sandbox and the client's own function, shows the client the hosted call
  and result beside its own call; after the client replays it with its
  result, the upstream's second request holds both calls in their order in
  one assistant turn, then the sandbox's result, then the client's.
  Without Docker the cases report skipped.
