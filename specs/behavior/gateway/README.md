# Gateway adaptation

## Endpoints and upstream contracts

| Method/path | Inbound protocol |
| --- | --- |
| POST `/v1/chat/completions` | [Chat Completions](https://platform.openai.com/docs/api-reference/chat) |
| POST `/v1/messages` | [Messages](https://platform.claude.com/docs/en/api/messages) |
| POST `/v1/responses` | [Responses](https://platform.openai.com/docs/api-reference/responses) |
| GET `/v1/responses` with a WebSocket upgrade | [Responses WebSocket mode](#responses-websocket-mode) |
| POST `/v1/responses/input_tokens` | [Responses input counting](https://developers.openai.com/api/docs/guides/token-counting) |
| POST `/v1/messages/count_tokens` | [Messages input counting](https://platform.claude.com/docs/en/api/messages/count_tokens) |
| POST `/v1/decisions` | Decisions, using the [public DTOs](../../../crates/bitrouter-ai/src/decisions.rs) |
| GET `/v1/models` | Available only when model listing is enabled |
| GET `/health`, `/metrics` | Host health and metrics; not inference protocols |

MCP endpoints are described in the [MCP gateway profile](README.md#mcp-adaptation),
and MCP servers that a model request declares in [their own contract](request-mcp.md).
Provider/model configuration and auth determine which operation can actually
run. A listed model or catalog record is not proof of adapter availability,
authorization, pricing or support for every operation. Requests requiring an
unsupported conversion or operation must fail rather than silently claim faithful
execution. The current set of accepted fields, extension handling and failure
behavior is described by the relevant public DTO and adapter; callers should
consult the corresponding vendor specification for the base protocol.

### Explicit input counting

The standalone gateway exposes OpenAI's and Anthropic's native count operations independently
of generation. Clients require an explicit model or a fixed alias resolving to
exactly one target in the count endpoint's native protocol. Dynamic policies, multiple candidates/accounts,
account rotation, model overrides, configured request checks, gateway tool
expansion and subscription-specific authentication are unsupported. Native
provider availability is established by the count call, never inferred from
support for response generation. No local estimate or generation fallback runs.

The count request admits the native `input`, `instructions`, `tools`,
`tool_choice`, `parallel_tool_calls`, `personality`, `reasoning`, `text` and
`truncation` parameters. `previous_response_id` and `conversation` must be absent
or null; send inline history. Generation controls including `max_output_tokens`,
`stream` and `store` fail before provider dispatch. Supported native input and
tools use the same Responses codec and selected model mapping as generation;
only count parameters reach `/responses/input_tokens`. Instruction/tool-only
counts do not acquire a synthetic empty input. Images/files remain provider
inputs; the gateway does not download media or proxy uploads.

Local authentication and API-key model/tool policy remain enforced. Tenant
counts require current route and CredentialUse grants and a static retained
credential; revocation and destination egress checks cover the actual send.
Tenancy may also accept a `deploy1_` reference as `model`: it must name the
caller's installation/tenant, a root in the same native protocol and exactly one immutable
candidate. This reuses the existing deployment grammar and confers no grants.
Counting creates no execution ID, receipt, attempt or inference usage charge.
It does not consume generation admission profiles or prove future cache hits.

Both count endpoints admit concurrent calls without a fixed request count.
Each request is bounded at 16 MiB and has a 60-second local deadline
(tenant submission bounds apply on the owned path). Successful upstream JSON
is bounded at 64 KiB and must contain `object: "response.input_tokens"` and a
nonnegative integer `input_tokens`; zero is valid. Unknown or malformed counts
are errors. Upstream requests do not follow redirects or automatically retry.
The SDK exposes `GatewayClient::count_response_input_tokens` with public types
in `bitrouter_ai::protocol::responses::input_tokens`.

Static upstream authentication includes explicitly configured no-auth targets;
caller authorization and retained-credential grants remain required on owned
paths. Provider URLs with query strings or fragments are refused before send,
and the final native count path is checked. Malformed tool declarations that
the codec cannot retain are refused, including `additional_tools` declarations.

`POST /v1/messages/count_tokens` accepts required `model`/`messages` and optional
`system`, `tools`, `tool_choice`, `thinking`, `output_config`, `cache_control`,
`speed` and `resumption`. Every other top-level parameter is refused, including generation
controls such as `max_tokens`, sampling and `stream`. Native blocks use the same
Messages codec, target mapping and admission as generation; automatic output
defaults never enter the provider's count body. Client tool inputs are ordinary
JSON, not media blocks to inspect or rewrite.
Native system block arrays retain their order, individual cache boundaries and
TTLs in both counting and generation. Canonical system edits do not replay
stale original block text.

The count path shares Messages version admission with Executions: absent,
`2023-06-01` and `2026-10-21` are admitted once; unsupported/repeated versions
or version-invalid native bodies fail before provider dispatch. Provider-bound
version normalization and Messages beta forwarding match generation. The owned
path accepts `x-api-key` or Bearer and rejects ambiguous credentials. Provider
authentication uses the selected target credential, never the client's key.

Count-specific admission refuses URL/file image/document sources (including
inside tool results), MCP connectors, gateway-expanded tools and the server
tool families web search/fetch, code execution and tool search. Server-tool and
MCP history blocks are also refused. Inline/base64
media, client tools and native advisor definitions remain subject to codec and
upstream support. No media fetch or tool execution occurs. Unsupported contents
are errors, never silently removed to obtain a partial count.

Successful Messages JSON is bounded at 64 KiB and contains a nonnegative integer
`input_tokens`, with zero allowed and no required object discriminator. The
gateway returns only the native response fields. Anthropic's result is a native
estimate, not a promise about generated usage, billing or cache realization;
counting does not warm prompt caches. The Rust method is
`GatewayClient::count_message_tokens`, with public DTOs under
`bitrouter_ai::protocol::messages::count_tokens`.

Both count operations accept and return the optional HTTP header
`bitrouter-input-profile` with exactly one `sha256:` plus 64 lowercase hex
digits. A request pin reaches the native target; the reply must echo the same
profile. Malformed/repeated caller headers fail with 400, malformed upstream
headers or a missing/mismatched requested echo fail as invalid upstream (502).
Without a request pin, absent upstream profile headers remain compatible.
Native response JSON is unchanged. Profile transparency supports an explicitly
configured Cloud local-model count target without adding an OSS tokenizer or
automatic profile-pin forwarding on generation.

### Native hosted video

`/v1/responses` supports explicit hosted video references and the native
server-executed `video_read` tool on positively video-capable interfaces declaring
`compatibility.responses.hosted_video: true`. The default is false; generic
tools/video support is insufficient. Source uploads remain the provider's Files
API/account responsibility. Native metadata/read JSON/SSE items, ordering and
authority-pinned stored continuation are preserved without a gateway media
decoder or orchestration loop. Background and compaction remain unsupported.
Client-owned video uses the separate default-false `client_video` capability
contract and caller-driven one-generation turns, including narrowly admitted
managed client replay under existing encrypted-reasoning provenance.
See [client video](file-inputs.md#native-client-responses-video) and
[hosted video](file-inputs.md#native-hosted-responses-video)
for the exact grammar, limits, replay and file-affinity obligations.

### Native Decisions

The gateway and internal `decision_model` classifier use only the
[OpenAI Decisions contract](https://developers.openai.com/api/reference/resources/decisions/methods/create).
System One/TypeSafe execution and its `state`/ID-keyed question wire are retired;
there is no `/v1/systemone` ingress or implicit translation. Existing ordinary
text and base64 image Decisions requests remain compatible. Unknown request fields
are rejected before dispatch; additive response fields retain their bounded
same-wire behavior.

`input` accepts text or ordered user, developer, system and assistant messages,
function/custom tool calls and matching outputs. System messages retain their
native role (the provider treats them as developer messages). Developer/system
content is input text only; assistant content is output text or refusal, with
optional `commentary`/`final_answer` phase. User content accepts input text,
images and `input_json`. Tool outputs accept text/images and must follow a call
of the same kind with the matching `call_id`; duplicate calls/outputs fail.
Historical tools are evidence, never executed or granted authority.

Questions are an ordered array of 1–400 predicate, choice or score objects.
Instructions accept text or 1–16,384 text/image/JSON parts; choices have 2–255
distinct typed values, and score rubrics have 2–10 ordered levels. A string and
boolean with the same spelling remain distinct. Answers preserve order, names,
refusals, probabilities, confidence and raw validated usage.

Images accept inline base64 data URLs or HTTP(S) URLs; the gateway passes URLs to
the provider without fetching them. The combined input/question image budget
is 128. JSON evidence must be an object or an array of objects, with at most
32 container levels, 10,000 values and 256 KiB compact UTF-8 JSON per part.
JSON numbers retain arbitrary precision from initial HTTP parsing through
forwarding and request-check evidence; distinct large integers or precise
decimals must not collapse through an intermediate binary64 representation.
Evidence uses an immutable validated `JsonData` document and raw JSON wire
serialization, without enabling arbitrary-precision features on ordinary JSON.
SDK callers must decode the original JSON into `DecisionRequest`, or construct
`JsonData` from JSON text; an already rounded ordinary `Value` cannot be repaired.
Authentication body-shaping receives an opaque JSON-data projection and cannot
change evidence or questions. The final exact bytes are installed before
authentication and tenant attempt binding, so signatures and receipts cover
the actual native request.
Input admits at most 131,072 items and content arrays at most 16,384 parts.
The gateway's existing 16 MiB Decisions HTTP request ceiling still applies.
Files, audio, item references, streaming and server-managed continuation
remain unsupported.

`prompt_cache_key`, nullable `prompt_cache_options` (`mode: implicit|explicit`,
`ttl: 30m`) and nullable explicit `prompt_cache_breakpoint` on shared input
text/images are preserved. Question parts cannot mark cache boundaries.
All JSON evidence, tool arguments/input/output, assistant text/refusals and
question instructions participate in request-check text and size estimates;
image URLs, cache identities and `safety_identifier` do not become check text.
Cache controls do not bypass existing conservative cache-pricing admission.
Native response fields do not consume the 64 KiB additive-field budget:
empty extension projections contribute zero bytes, regardless of batch size.
Every native usage counter must be an integer in 0–2,147,483,647 and satisfy
the existing total/subset relationships before it becomes billing evidence.
Malformed counters are unknown usage even when other response fields fail.

For internal routing assessment, omitting both `decision_model.base_url` and
`api_key_env` selects the bound pair `https://api.openai.com/v1` (including the
API prefix) and `OPENAI_API_KEY`. Any override must set both fields, including
when one equals its default. Null is treated as unset. Partial bindings fail at
startup before credential lookup or network dispatch, so a legacy endpoint
cannot silently inherit an OpenAI key or vice versa. Set `model: gpt-6-luna`
for OpenAI. Existing TypeSafe connection settings must be replaced, not pointed
at the old endpoint. The internal classifier disables redirects and HTTP-client
retries, including protocol-level negative acknowledgements. The classifier uses
the same native DTO and codec as public Decisions, with JSON evidence and named
choice questions. Its rubric commitment advances to version 2; policies pinning
the prior classifier digest require an explicit source update and activation.
Changes require restart. Rollback requires the old binary and its matching
configuration/policy; no runtime protocol fallback is provided.

### Explicit Chat prefix completion

An ordinary `/v1/chat/completions` request may explicitly set `prefix: true`
on its final `assistant` message. The gateway retains this typed message state,
the prefix content, stop sequences and generation controls; it never infers or
adds prefix completion from an assistant-ending history. A true prefix on another
role or an earlier message is invalid. Absence and explicit false remain distinct
on the native Chat wire.

The selected Chat target must declare
`compatibility.chat_completions.supports_prefix_completion: true` (default false).
Unsupported explicit targets fail before dispatch; automatic routing and fallback
exclude unsupported targets rather than stripping the prefix or approximating it
through Messages or Responses. Hooks and transforms still run through the normal
pipeline. The upstream base is server configuration, not a client-controlled
endpoint override: DeepSeek documents `https://api.deepseek.com/beta` for
[Chat Prefix Completion](https://api-docs.deepseek.com/guides/chat_prefix_completion/).

Native Chat also retains `thinking: {"type":"enabled"|"disabled"}`,
`reasoning_content` throughout ordinary multi-round tool history,
`response_format: {"type":"json_object"}` and explicit function `strict` flags.
The Chat-only `reasoning_effort: "ultra"` alias normalizes to `"max"`.
Thinking controls have no implicit cross-wire approximation. Blank JSON output is
returned as received: the gateway neither retries it automatically nor inserts
prompt instructions. These deterministic compatibility checks do not establish
live DeepSeek Beta acceptance; that requires credentials and upstream validation.

Explicit native compatibility does not prove vision support. For manually
configured targets opting into the new selected-wire native settings, known
images in messages or tool results additionally require a positive `image_input`
capability. A target lacking it is excluded before any provider send, including
on streaming requests; a supported fallback may still serve the request.
Unannotated generic providers keep their prior capability behavior. An opaque
file reference is not inferred to be an image, and its account affinity remains
required. On these native targets it needs positive `file_input`, not an invented
image type or a vision grant. See [native configuration admission](../../protocol/configuration/README.md#explicit-native-compatibility)
and [configured media admission checks](../../../apps/bitrouter/src/gateway/catalog/tests_native_media.rs).

## Chat streaming usage

For ordinary streaming inference, including tenant-backed requests, the
[gateway configuration](../../protocol/configuration/README.md#application-yaml)
controls the two sides independently. Snapshot the client's Chat Completions
`stream_options.include_usage` before applying route defaults, transforms or
provider compatibility. Other inbound protocols have no Chat preference.

- **Capture** applies per Chat Completions upstream attempt. `force` requests
  usage even if the caller omitted the flag or sent `false`. `passthrough`
  preserves the original `true`, `false` or omission. Preserve unrelated
  options in both modes. A target declaring `supports_stream_options: false`
  receives no `stream_options` in either mode. A target declaring
  [`continuous_usage_stats`](../../protocol/configuration/README.md#explicit-native-compatibility)
  also receives that option whenever this policy requests usage.
- **Exposure** applies to Chat Completions clients regardless of the chosen
  upstream protocol. `always` sends available usage, `respect_client` sends
  it only for an explicit `true`, and `suppress` omits it. Deliver at most one
  [usage-only chunk](https://platform.openai.com/docs/api-reference/chat/create#chat-create-stream_options)
  with `choices: []` after the finish chunk and before `[DONE]`. Preserve
  other frames, usage observations and internal metering. Missing provider
  usage or interruption must never generate a zero or estimated usage chunk.

Other protocols retain their native usage behavior on their respective side.
These policies do not change nonstreaming output or the separate
[named Executions contract](../../protocol/executions/README.md).

## Message threads

Anthropic's [message threads](https://platform.claude.com/docs/en/build-with-claude/message-threads)
keep a conversation on the server, and a continued request carries only its new
messages. On `POST /v1/messages` the gateway keeps the conversation itself. It
sends the upstream the whole conversation without `thread` and without the
`message-threads-2026-08-12` beta, so any account, model and protocol can answer
each turn. Routing, limits and charges are those of the full request.

- **Create.** `{"type": "create"}` stores the request's `system`, `tools` and
  `messages` with the reply, under the reply's `id`.
- **Continue.** `{"type": "continue", "previous_message_id": "…"}` adds
  `messages` to the stored conversation. `messages` may be empty, for example to
  resume a `pause_turn`, but cannot start with an `assistant` message. `system`
  and `tools` cannot be present, not even as null. All other fields, including
  `model`, apply to their own request and are not compared with earlier ones.
- **Branches.** A reply may be continued more than once, also at the same time.
- **Cache markers.** `cache_control` in a message applies to the request that sent
  it and is not stored. Markers in `system` and `tools` are kept.

A reply is stored before the client gets its end: the JSON response or the
`message_stop` event. The gateway does not store an incomplete stream, a
`refusal`, a `max_tokens` stop inside a tool call, or a conversation larger than
the 48 MiB request limit. A failure to store does not fail the reply. As in the
public API, the client learns on its next request that the thread is gone.

These requests call no upstream and are not charged:

| Request | HTTP | `error.type` | `details.error_code` |
| --- | --- | --- | --- |
| Unknown, expired or unreadable reply, or one of another owner | 404 | `not_found_error` | `thread_not_found` |
| `thread` with `resumption` (`details.unsupported: ["resumption"]`) | 400 | `invalid_request_error` | `thread_unsupported_request` |
| Any `thread` on a tenant route | 400 | `invalid_request_error` | `thread_unsupported_request` |
| Other invalid use of `thread` | 400 | `invalid_request_error` | absent |

The official SDKs recognize both codes. They replay the full conversation in a
new thread, or continue without `thread`. Input counting and the
[named Executions contract](../../protocol/executions/README.md) refuse `thread`
with their own errors for unsupported members.

**Storage.** The gateway database holds each turn encrypted with AES-256-GCM under
the continuation key, the file `continuation.key` next to the gateway's
configuration file. Without that key the conversations cannot be read or
continued. Reply IDs and owners are stored only as keyed hashes. MCP server
credentials, headers and all other request fields are not stored. The owner is
the same as for [files](managed-files.md): the user of the virtual key, or the one
local owner with `skip_auth`. Every turn of a conversation expires one hour after
any of them was last used, and a background task deletes expired rows within
about a minute.

## Responses WebSocket mode

The gateway implements the `response.create` part of OpenAI's
[WebSocket mode](https://developers.openai.com/api/docs/guides/websocket-mode)
on HTTP/1.1. Each event has the same body as `POST /v1/responses`; `stream` is
implied and `background: true` is refused. Every event is a separate request
with its own ID, authorization, routing, limits and settlement. Server events
are the SSE data objects, one per text message.

- **Lanes.** `stream_id` (1–256 characters of `A-Z a-z 0-9 . _ -`) names a
  first-in, first-out lane. Lanes run concurrently, up to 16 active responses.
  A connection accepts 32 named lanes. Events of a named lane carry its
  `stream_id`; those of the default lane carry none.
- **Continuation.** The connection keeps each lane's latest successful response
  in memory: up to 48 MiB per lane and 128 MiB in total. A
  `previous_response_id` found there continues with any upstream protocol, also
  with `store: false`. Otherwise a response with MCP comes from
  [the gateway's own store](request-mcp.md#continuation), any other stored
  response uses the ordinary continuation registry, and `store: false` fails with
  `previous_response_not_found`. A failed continuation drops its parent from the
  lane that owns it; a failed fork from another lane keeps the parent.
- **Reasoning.** Encrypted reasoning returns only to the provider account and
  model that produced it in this session. It is dropped for every other target,
  also when the client replays it, so a full replay on a new connection succeeds
  without it. Reasoning of other protocols is not replayed. Native reasoning
  without encrypted content or text cannot be replayed: with `store: false` it
  continues only on the upstream connection that produced it, otherwise the turn
  fails with `previous_response_not_found`.
- **`generate: false`** prepares a response without output. It reaches the
  provider only over an upstream WebSocket; otherwise the gateway answers with an
  empty response and zero usage.
- **Errors.** A failure before the response starts is an `error` event with
  `status`, the HTTP `error` object and, when present, its response headers in
  `error.headers`. A later failure is `response.failed`, as with SSE; a provider
  rate limit then has the code `upstream_rate_limited` and no retry time. Unsupported
  events, including `response.steer`, are errors. The connection stays open.
- **Lifetime.** After 60 minutes, or when the server shuts down, active responses
  finish, queued and new ones fail with `websocket_connection_limit_reached`, and
  the connection closes. Closing the connection cancels its active responses.

A handshake with an `Origin` other than a loopback host is refused with 403,
because browsers do not apply CORS to WebSockets.

With tenancy enabled, a turn is the tenant's `POST /v1/responses` with the
conversation as its input. [Tenant sessions](../tenancy/README.md#responses-websocket-sessions)
define its authority, receipts, reasoning rules and limits, which replace those
above. HTTP/2 requests cannot open a session.

### Upstream WebSocket

A session's turn also uses WebSocket mode upstream when the selected target is `openai` at `api.openai.com` or `openai-codex` at `chatgpt.com`.
[`compatibility.responses.websocket`](../../protocol/configuration/README.md#explicit-native-compatibility)
enables or disables it for a model. HTTP requests and Executions targets always
use HTTP upstream. So do tenant sessions unless the operator
[enables it for them](../tenancy/README.md#upstream-websocket-for-tenants), which
adds rules for authority, receipts and limits.

Each lane owns at most one upstream connection. Sessions never share one, and a
changed URL, credential or static header opens another. The gateway sends only
new input items with the provider's `previous_response_id` when the rendered
input exactly extends the input and output that connection last processed.
Any difference sends the full input. Provider response IDs are never exposed.

A target that does not accept the handshake uses HTTP for the rest of the session;
401 and 429 are handled like the equivalent HTTP response. A turn is sent again,
in full on a new connection, only after the provider rejects a reused connection
with `previous_response_not_found` or `websocket_connection_limit_reached`, or
when a reused connection ended before any of the request was written. If a
connection fails later, the turn fails, because the provider may have accepted
it.

## Executions upstream

A normal `bitrouter serve` instance can route a generation hop to another Core.
The provider's `api_protocol` selects the native body (Responses, Messages or
Chat Completions). The map form of `api_base` selects the Executions transport.
For example, this file declares a model served by the remote Core:

```yaml
providers:
  remote:
    api_base:
      executions: https://inner.example
      deployment: "dep_B@7"
    api_key: ${REMOTE_CORE_TENANT_KEY}
    api_protocol:
      - "*": responses
    models:
      - id: example/text
```

Use a deployment reference returned by the inner Core's Control API to pin
`routing.targets` to that one immutable deployment. Omit `deployment` to use
the inner Core's active route. Each published deployment has one native protocol.
Use that protocol for the pinned provider. A Control-published outer route accepts the
same provider shape under `routing.providers` and binds its own credential slot.
The client authenticates to the outer gateway. The outer gateway authorizes
the remote PUT and recovery GET with its configured upstream tenant key.

Each native request to this provider sends one named PUT with the rendered
native body. Client-side tool results return in a new generation with a new ID.
A Messages PUT carries the client's `anthropic-version`, or `2023-06-01` when
the client sends none. The inner Core applies that version's
[request rules](../../protocol/executions/README.md#submit-and-return-native-output)
to the rendered body. So on `2026-10-21`, a `temperature`, `top_p` or `top_k`
that this gateway adds, for example from route defaults, fails the hop with
`422 invalid_native_input`.
The adapter extracts native data, event names and IDs, and hands them to the
ordinary inference pipeline for accounting and downstream rendering. The
client's message IDs and chunk boundaries can therefore differ from the
provider's. The response header `bitrouter-execution-id` identifies the
remote execution for an authorized reader on the inner Core. Native output
ends at the native terminal. The adapter continues reading the receipt, and
queries the original ID if delivery or receipt validation is interrupted.
A pinned hop or an uncertain admission stops fallback. A definitive
pre-admission refusal on an unpinned hop follows the normal fallback policy.
See the [Executions contract](../../protocol/executions/README.md#submit-and-return-native-output).

## Streaming and termination

Streaming uses server-sent events where supported. Chat Completions ends with
`[DONE]`; Messages uses `message_stop`; Responses has a completed, incomplete or
failed terminal event. Decisions is JSON. A finish reason, successful HTTP
status, EOF, keepalive or a decoded ordinary event does not by itself prove a
successful protocol end. An upstream/transport error after HTTP headers cannot
change the already committed HTTP status. An implementation must not present a
truncated or mismatched stream as successful completion, and must not synthesize
a successful terminal from a transport error. The application may send its Chat
error-then-DONE trailer; that trailer is not proof of success.

Same-protocol transport preserves supported extension fields and absent/null
distinctions where represented by the public wire types. Cross-protocol
conversions can be lossy or unsupported; client applications requiring exact
fidelity should use a compatible native protocol and verify required features.
A client must tolerate unknown response fields, but must not interpret an
unknown terminal event as success. The SDK does not automatically replay a request after uncertain delivery;
the gateway may apply configured upstream retry or fallback policy. No
provider-side exactly-once execution is promised, and a disconnect may leave
the upstream outcome unknown.

Native DeepSeek Messages thinking is retained without fabricating an Anthropic
signature; only an explicitly selected compatible dialect renders it as
Messages thinking. Chat and Responses callers receive its text. Responses
client tool search uses `response.output_item.added` / `done` with
`tool_search_call` items and object-valued arguments. A client supplies discovered
definitions later through full-history `tool_search_output` input, not as
provider-executed work. Custom `apply_patch` input remains arbitrary text on its
own `response.custom_tool_call_input.delta` / `done` lane. Search, custom and
function calls retain call/item relationships and chronology in terminal output;
an incomplete or failed terminal must not claim the call completed successfully.
No `[DONE]` sentinel is added to Responses. The
[offline agent fixtures](../../../crates/bitrouter-ai/tests/deepseek_agents.rs)
exercise these representations without live-provider claims.

## Owned tenant service

The opt-in [tenant service](../tenancy/README.md) uses an exclusively owned
file-backed SQLite database on Unix or, with `db-postgres`, a PostgreSQL database
under a session advisory lock. It uses a protected control listener and supports
immutable resource publication, revision-bound SDK dispatch and durable
execution receipts with separate native usage evidence.
[Tenant routing](../tenancy/tenant-routing.md) describes the actual-send limits and health
state inside the authorized retained candidate set.

## Model Policy and Eval

Gateway model Policy selects a model and optional effort while preserving
admitted context. Semantic classification yields a `policy::RouteClass`.
Policy source files and tenant resources use the same typed document. The
runtime binds the immutable resource revision and literal policy name, and
validates dependencies and live authority before dispatch. Operator-configured
server tools and provider continuation have separate permissions.

The minimum gateway includes model Policy and tenant Eval exchange. External
evaluators submit facts about the exact configuration and can freeze the
evidence. An authorized operator publishes an immutable Policy revision and
activates it with an explicit compare-and-swap operation.

Before startup, storage validates the current schema and retained authority
under single-process ownership. Shared gateway mode is retired. An uncertain upstream outcome remains
unknown during reconciliation. See [tenant service](../tenancy/README.md) for
receipt and configuration ownership.

## Adapter validation

Authentication, routes and model availability are deployment-specific. Unknown
fields and validation are governed by each protocol and its selected adapter;
this contract does not promise that an arbitrary unknown request field is
forwarded. The [wire DTOs](../../../crates/bitrouter-ai/src/protocol),
[protocol codecs](../../../crates/bitrouter-ai/src/conversion/protocol) and their
consuming tests define the supported conversion shapes.

## Hosted provider credentials

The default registry and bundled snapshot omit the retired `bitrouter`
upstream. Startup and reload must not enable it from `BITROUTER_API_KEY`, a
saved account file or an older cached listing. The cache retains the original
document for provenance. An active `bitrouter` configuration targeting
`api.bitrouter.ai` fails validation, including account and protocol
overrides. A key-only entry relying on the former default endpoint also
fails validation. An operator may still use the same local name with a
different, explicit endpoint.

The `cloud` tree and root `login`/`logout`/`whoami`/`api` commands remain
absent. `providers login bitrouter` and `providers logout bitrouter` are
not account aliases. `init` accepts neither `--cloud-login` nor a Cloud
`--api-key` and offers no interactive Cloud sign-in step. General upstream
commands and gateway-local policy, requests, keys and tenancy remain.

The three [native inference command families](native-cli.md) retain their
endpoint/key flags and `BITROUTER_ENDPOINT`/`BITROUTER_API_KEY` defaults.
They require no local configuration, account state or daemon, and do not use
the saved account credential as a fallback.

The gateway continues to read existing `account-credentials.json` using
[the application path policy](../../../apps/bitrouter/src/cloud/account/credentials.rs):
nonempty `XDG_DATA_HOME` selects `$XDG_DATA_HOME/bitrouter/`; otherwise Windows
uses nonempty `%LOCALAPPDATA%\bitrouter\data\`; otherwise nonempty `HOME`
selects `$HOME/.local/share/bitrouter/`. The last path also applies on macOS.
Existing tagged API-key/OAuth and legacy untagged OAuth credentials remain
readable. Refresh writes use owner-only mode 0600 on Unix.

For explicitly configured account endpoints, a nonempty configured key wins
without reading or refreshing the saved account. Otherwise saved credentials
are confined to their bound origin. OAuth refresh within 60 seconds of expiry
persists rotated credentials before use. Identity contradictions and origin
mismatches prevent fallback to another account.

Account-attributed telemetry retains its separate saved-bearer resolution and
refresh. Custom exporters must match the credential origin; the explicit
first-party mapping permits the default hosted account credential for
`https://telemetry.bitrouter.ai`. Anonymous attribution does not read the account
store. Best-effort resolution failures degrade attribution to anonymous rather
than blocking startup or exporting credentials to another origin.

### Compatibility and migration

Replace the former provider entry and pinned selectors with a supported
upstream and its own credentials. No credentials are moved or deleted.
The bundled auto policy and template keep the strong tier as default.
Their optional balanced and economy tiers use OpenRouter with its own
credential. Existing policies on disk are not rewritten.
Rolling back to a build with the former defaults can re-enable automatic
activation from existing credentials. Client endpoint and key flags work
across both versions. Removed management commands return usage errors.

The [native executable regression suite](../../../apps/bitrouter/tests/native_cli.rs)
includes `oss_cli_rejects_cloud_root_and_exclusive_aliases_without_touching_credentials`
for rejected Cloud commands, aliases and init flags with unchanged credential
files, alongside `native_commands_send_one_request_without_loading_local_service_state`
for retained inference without local service/account state.

There is no shipped or integrated replacement Cloud CLI in this checkout.
Git history is the sole source for downstream migration of the removed
management implementation; no downstream checkout, command or service change
is an OSS build requirement. Restoring an older executable restores its old CLI
surface, not any guarantee that remote account services still support it.

## MCP adaptation

When configured, the gateway accepts JSON-RPC requests at `POST /mcp/{server}`
and an aggregate path (normally `/mcp`, configurable). Direct requests select
one named upstream; the aggregate merges eligible upstreams and namespaces
items. The gateway is not an arbitrary JSON-RPC tunnel: it relays supported
standard methods and an explicit extension allowlist. Unsupported methods fail
rather than being forwarded. Downstream connection identity and request context
are not forwarded as the upstream's own identity.

When `Accept: text/event-stream` is requested, gateway frames contain JSON-RPC
messages in SSE `data:` events. The stream ends after its final result or first
error. Without streaming, the response is JSON. Protocol failures use JSON-RPC
error objects, and HTTP status can also reflect a transport or pipeline failure.
A client must handle both layers and must not infer execution success solely
from an HTTP status.

## Negotiation and skills

The upstream configuration `mcp.upstream_protocol` selects lifecycle:
`auto` (default) and `2026-07-28` use modern discovery with classified legacy
fallback; `latest` selects the legacy initialize path. Discovery timeout or a
correlated legacy-classified JSON-RPC error can trigger fallback. Transport,
malformed or uncorrelated replies and modern security/metadata rejections do
not authorize fallback. Upstream tasks or input-required tool results that the
gateway cannot represent are errors, not synthesized successful tool output.

The supported skills extension methods are `skills/list`, `skills/get` and,
when advertised, `resources/directory/read`. On aggregate routes `skill://`
URIs are namespaced by upstream and reversed on dispatch. Unsupported URI
schemes are not silently converted into a different upstream's identity.
Frontmatter is relayed in full, including fields the gateway does not know, and
so is `_meta`. Other members that the skills extension does not define, on a
result, a skill entry or a resource entry, may be dropped; clients must not
depend on them. Source permission and per-skill consent are independent of the
existence of cached content; listing a skill does not authorize execution.
Upstream connections use configured server credentials, not a downstream user's
inference credential. Connection sharing does not confer tenant isolation.

One upstream message, either a stdio line, an HTTP JSON body or an SSE event, is
limited to 16 MiB; a larger one fails the request it answers. Upstream HTTP
connections follow only `307` and `308` redirects within the configured origin.
Any other redirect is an error, so configured headers never reach another origin.

The gateway validates upstream skill names using the same
[name cases](../../../apps/bitrouter/tests/fixtures/skill-names.json) as BRO. Local file discovery and
thread selection belong to BRO. The gateway only needs upstream metadata
to validate and namespace a skill listing.

Schemas and bounded skills representations are in the [wire types](../../../apps/bitrouter/src/skills/wire.rs).
The protocol is evolving; callers must use discovered capabilities, tolerate
unknown optional response fields, reject unsupported required behavior and
handle errors.

## MCP connection ownership

These rules cover `/mcp`. A model request with MCP servers has
[connections of its own](request-mcp.md#reachable-servers).

The gateway retains configured upstream clients, aggregation and skill relay; it does not ship a separate first-party local
control-origin MCP server. Shell-capable local agents use structured CLI and the
BitRouter skill. The upstream connection pool is keyed by configured server
name and uses daemon-scoped credentials. Deriving per-request headers alone
cannot isolate callers sharing that connection: a future per-caller credential
model would need an appropriate pool identity and authorization design.

A native harness uses its own explicit source grants and execution ownership.
Gateway cache membership, upstream metadata and downloaded skill bytes do not
confer native consent or workspace authority. Keep those boundaries with
[harness resource loading](../bro/harness-resources.md).

## Related behavior

- [Composable native API commands](native-cli.md)
- [Embedded protocol codecs](protocol-codecs.md)
- [File inputs](file-inputs.md)
- [Resumable Messages](resumable-messages.md)
- [MCP servers in a request](request-mcp.md) — tool execution, approval and continuation in both APIs.
- [Managed file resources](managed-files.md) — persisted originals, native inline inputs and tenant Executions.
- [Managed files design proposal](managed-files-proposal.md) — design decisions and acceptance scope.
- [Configuration-state comparison](configuration-state.md)
- [Compiled extensions and request checks](extensions.md)
- [Observation and export](observability.md)
- [Remote administration](remote-administration.md)

Project ID: `gateway`

The [streaming tool loop](../streaming-tool-loop/README.md) exercises native extraction between two Core processes. Comparing saved and active state after a rejected remote reload still needs coverage.

Coverage: [terminal delivery and attachment recovery](../../../apps/bitrouter/src/gateway/pipeline/executor/executions/tests.rs), [official OpenAI SDK input counting](input-tokens.test.ts), [official Anthropic SDK native counting](messages-count.test.ts), [official Anthropic SDK threads](message-threads.test.ts), [thread requests and errors](../../../apps/bitrouter/src/gateway/http/message_threads/tests.rs), [encrypted conversation storage](../../../apps/bitrouter/src/continuation/conversation/tests.rs), [native Messages system boundaries](../../../crates/bitrouter-ai/tests/messages_system.rs), [tenant count authorization and receipt isolation](../../../apps/bitrouter/src/tenancy/tests/execution/input_tokens.rs), [input profile forwarding](../../../apps/bitrouter/src/gateway/input_tokens/tests.rs),
[Chat streaming usage and metering](../../../apps/bitrouter/src/tests/e2e/chat_stream_usage.rs),
[Responses WebSocket sessions](../../../apps/bitrouter/src/tests/responses_websocket.rs),
[upstream WebSocket continuation](../../../apps/bitrouter/src/gateway/pipeline/executor/responses_ws/tests.rs),
[explicit Chat prefix target admission and fallback](../../../apps/bitrouter/src/gateway/pipeline/tests_deepseek_prefix.rs),
[native Chat prefix/control fidelity](../../../crates/bitrouter-ai/tests/deepseek_chat.rs),
[MCP skill relay](../../../apps/bitrouter/src/tests/mcp_skills_gateway.rs),
[native request checks](../../../apps/bitrouter/src/tests/request_checks.rs),
[native CLI execution](../../../apps/bitrouter/tests/native_cli.rs),
[native executable calls and removed-Cloud-command rejection](../../../apps/bitrouter/tests/native_cli.rs),
[hosted credential storage and origins](../../../apps/bitrouter/src/cloud/account/manager.rs),
[refresh durability](../../../apps/bitrouter/src/cloud/account/manager/transaction_tests.rs),
[client key isolation](../../../apps/bitrouter/src/providers/apply.rs),
[cached provider retirement](../../../apps/bitrouter/src/providers/registry/apply.rs),
[retired endpoint validation](../../../apps/bitrouter/src/config/tests.rs),
[explicit endpoint reload](../../../apps/bitrouter/src/tests/daemon.rs)
and [telemetry confinement](../../../apps/bitrouter/src/cloud/mod.rs).
