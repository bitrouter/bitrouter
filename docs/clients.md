# Connect OpenAI and Anthropic clients

Start the gateway using the [Quickstart](quickstart.md), then use a model
selector from `bitrouter models`. The client protocol and upstream provider
protocol need not be the same: BitRouter adapts supported cross-protocol
requests. This is not a promise that every provider-specific feature translates.

| API | Endpoint | SDK base URL |
| --- | --- | --- |
| OpenAI Chat Completions | `/v1/chat/completions` | `http://127.0.0.1:4356/v1` |
| OpenAI Responses | `/v1/responses` | `http://127.0.0.1:4356/v1` |
| OpenAI input counting | `/v1/responses/input_tokens` | `http://127.0.0.1:4356/v1` |
| Anthropic input counting | `/v1/messages/count_tokens` | `http://127.0.0.1:4356` |
| OpenAI Decisions | `/v1/decisions` | `http://127.0.0.1:4356/v1` |
| Anthropic Messages | `/v1/messages` | `http://127.0.0.1:4356` |

The Anthropic SDK appends `/v1/messages` itself. Do not append `/v1` to its
base URL. OpenAI clients generally expect the `/v1` suffix.

For a caller-assigned execution ID and durable receipt, submit the original
native request with `PUT /v1beta/executions/{id}`. If you have already chosen
a deployment, pass its immutable reference as the only entry in
`routing.targets`. Core checks compatibility on that submission and presents
the output in the caller's protocol. See the [Executions contract](../specs/protocol/executions/README.md).

For short-term recovery of a native streaming Responses execution, include
`Bitrouter-Retain-Output: responses-ndjson-v1` on the initial PUT. After a
successful receipt, use the same execution credential to GET
`/v1beta/executions/{id}/output` within 15 minutes. Check the execution ID and
SHA-256 header against the exact response bytes before decoding NDJSON. HEAD
can verify a locally saved copy after the body expires. See the
[output limits and storage policy](../specs/protocol/executions/README.md#retained-responses-output).
An absent result gives no permission to resubmit inference.

## Count input tokens

Use an OpenAI API-key provider and an explicit selector from `bitrouter models`:

```ts
import OpenAI from "openai";

const client = new OpenAI({
  baseURL: "http://127.0.0.1:4356/v1",
  apiKey: "unused", // Use an authorized gateway key when authentication is enabled.
});
const count = await client.responses.inputTokens.count({
  model: "REPLACE_WITH_AN_EXPLICIT_MODEL_SELECTOR",
  instructions: "Be brief.",
  input: "Hello",
});
console.log(count.input_tokens);
```

Include the same instructions, tools, schemas and media inputs you will use for
generation. The gateway prepares the supported native Responses input and
calls that target's `/responses/input_tokens`. The provider must support this
operation. Unsupported targets fail without generating a response or inventing
an estimate. Counts do not predict output length, cache hits or final charges.

This first version requires one fixed Responses target with static credentials.
Policies, fallback chains, rotating accounts, configured model overrides,
gateway-managed tools and subscription providers are unsupported. Use inline
history; non-null `previous_response_id` and `conversation` are refused. Keep
`max_output_tokens`, `store` and `stream` on generation requests only. Media
files and IDs must already belong to the selected provider account. Counting
does not upload files or fetch URLs in the gateway.

The Rust SDK method is `GatewayClient::count_response_input_tokens`, taking a
`bitrouter_ai::protocol::responses::input_tokens::CountRequest`. Counting does
not create an execution or usage receipt. See the
[gateway contract](../specs/behavior/gateway/README.md#explicit-input-counting).

### Model input profile pins

Both count paths preserve an optional `bitrouter-input-profile` header from
upstreams such as a Cloud build supporting registered Spare model counts. Read
it through `.withResponse()`, then send it in the count call's request headers
to require the same immutable input profile. Values use
`sha256:<64 lowercase hex>`. Invalid/duplicate headers return 400; a missing
or mismatched upstream echo for a requested pin returns 502. The native JSON
shape is unchanged. Counting remains one fixed native target; the OSS gateway
does not load local model tokenizers. Profile pins on generation are a separate
direct Cloud capability, without automatic OSS generation header forwarding.

### Anthropic Messages counting

Use the official Anthropic SDK with the gateway origin, an authorized gateway
key and one explicit Messages target with static credentials:

```ts
import Anthropic from "@anthropic-ai/sdk";

const client = new Anthropic({
  baseURL: "http://127.0.0.1:4356",
  apiKey: "REPLACE_WITH_YOUR_GATEWAY_KEY",
});
const count = await client.messages.countTokens({
  model: "REPLACE_WITH_AN_EXPLICIT_MESSAGES_SELECTOR",
  system: "Be brief.",
  messages: [{ role: "user", content: "Hello" }],
});
console.log(count.input_tokens);
```

Do not append `/v1` to this SDK's base URL. The count response contains only
`input_tokens`; it has no Responses `object` discriminator. The Rust SDK
method is `GatewayClient::count_message_tokens`, using
`bitrouter_ai::protocol::messages::count_tokens::CountRequest`.

Include native client tools, tool history, thinking blocks/signatures,
`thinking`, `output_config`, `resumption` and cache-control fields used for
generation.
Counts retain the existing Messages version rules and beta headers. Native
system arrays retain each block's cache boundary and TTL. Omit
generation controls such as `max_tokens`, sampling, `stream` and background
options. A tenant credential can be sent as `x-api-key`; do not combine it
with `Authorization` on the owned path.

Images and PDFs must use supported inline/base64 sources. URL and Files API
sources, MCP connectors/history, server-tool history, web search/fetch, code execution and tool search
server tools are refused. Native client-side bash/editor/computer tool
definitions and the native advisor tool remain subject to upstream support.
The gateway never downloads media or executes tools to obtain a count.

Anthropic describes its count as an estimate that may differ slightly from
generated input usage. Counting does not warm prompt caches or predict cache
hits, output length or the final charge. See
[Anthropic's token-counting guide](https://platform.claude.com/docs/en/build-with-claude/token-counting).
Cross-protocol counting and subscription authentication are unsupported by the
OSS count path. A hosted endpoint can supply native counts for its registered
local models, as described under [model input profile pins](#model-input-profile-pins).

Static upstream authentication includes explicitly configured no-auth targets.
Gateway and tenant authorization still apply. Count targets cannot use provider
base URLs containing query strings or fragments.

## Credentials

For the fresh loopback setup with `server.skip_auth: true`, SDKs that require
a key may use `unused`. For an authenticated gateway, use an authorized gateway
credential. Do not reuse an upstream provider key as a client credential.

The examples below assume that fresh local setup. Add the gateway's required
authentication headers when using an authenticated deployment.

## Chat Completions

Use the [first-request example](quickstart.md#first-request).
The request carries `model` and `messages`; replies use
`choices[0].message`. Enable `stream: true` when your client consumes SSE.

### Streaming usage

To request totals, include `"stream_options": {"include_usage": true}`.
When available, the final usage chunk has an empty `choices` array and
precedes `[DONE]`. An interrupted stream may have no final usage chunk.
Treat missing totals as unknown.

Gateway operators can keep metering enabled while sending this chunk only
to clients that requested it. Set the following in `bitrouter.yaml` and
restart the gateway.

```yaml
server:
  chat_stream_usage:
    capture: force
    exposure: respect_client
```

- `capture` controls requests to Chat providers. The default `force` asks
  for usage even when a client opts out. `passthrough` preserves the client's
  setting, including omission. Targets without stream option support receive
  no `stream_options`.
- `exposure` controls delivery to Chat clients. The default `always` sends
  available usage. `respect_client` requires an explicit opt-in.
  `suppress` hides the usage-only chunk while keeping reported usage
  available for internal metering.

## Responses

Set `MODEL` to a permitted selector from `bitrouter models`:

```sh
MODEL='REPLACE_WITH_A_MODEL_SELECTOR'
curl --fail-with-body http://127.0.0.1:4356/v1/responses \
  -H 'Content-Type: application/json' \
  --data @- <<JSON
{
  "model": "$MODEL",
  "input": "Say hello in one sentence."
}
JSON
```

Responses uses its native `input` and `output` shapes, not the Chat Completions
`messages` and `choices` response shape.

### WebSocket mode

For long tool loops, connect a WebSocket to `ws://127.0.0.1:4356/v1/responses`
and send `response.create` events, as in OpenAI's
[WebSocket mode](https://developers.openai.com/api/docs/guides/websocket-mode).
Continue with `previous_response_id` and only the new input items. This works
with every generation provider, also with `store: false`. With `openai` and
`openai-codex`, BitRouter also uses a WebSocket upstream and sends only the new
items there. Other providers receive the full input over HTTP.

OpenAI SDKs connect with `client.responses.connect()` or `ResponsesWS` and the
gateway's base URL. For Codex, enable it on your custom provider in
`~/.codex/config.toml`:

```toml
[model_providers.bitrouter]
name = "BitRouter"
base_url = "http://127.0.0.1:4356/v1"
wire_api = "responses"
supports_websockets = true
```

Request `include: ["reasoning.encrypted_content"]` when using `store: false`, so
a conversation can move to another connection or provider. On
`previous_response_not_found`, send the full input without
`previous_response_id`. Steering (`response.steer`) and background responses are
not supported. The
[gateway specification](../specs/behavior/gateway/README.md#responses-websocket-mode)
lists limits and errors.

A gateway with tenancy enabled accepts the same connections with a tenant
credential. It checks the credential again for every response and issues one
receipt per response. It uses HTTP upstream unless the operator sets
`tenancy.upstream_websocket: true`, which lets `openai` turns and models with
`compatibility.responses.websocket` keep a WebSocket upstream too. See
[tenant sessions](../specs/behavior/tenancy/README.md#responses-websocket-sessions).

### Native audio understanding

Use a Responses model/interface with verified `audio_input` capability. An API
accepting Responses requests does not by itself prove native audio support.
For a manually configured supported model, select `api_protocol: responses`
and declare `capabilities: [audio_input]`; do not add that capability to models
that cannot actually process native audio.

The user message can contain a recording and a question:

```json
{
  "model": "REPLACE_WITH_A_SUPPORTED_PROVIDER_MODEL_SELECTOR",
  "input": [{
    "role": "user",
    "content": [
      {"type": "input_audio", "file_id": "file-recording"},
      {"type": "input_text", "text": "What interrupted the speaker?"}
    ]
  }]
}
```

Upload through the provider's Files API with the issuing account's credential,
not through BitRouter. Use a single-provider route; file IDs do not move across
providers/accounts, and an upstream failure is not retried on another account.
Alternatively replace `file_id` with
`"audio_url": "data:audio/mpeg;base64,COMPLETE_BASE64_RECORDING"`.
Supply only one source. Remote audio URLs are not supported.

Supported types are WAV (`audio/wav`), MP3 (`audio/mpeg`), M4A (`audio/mp4`),
WebM (`audio/webm`), Ogg (`audio/ogg`) and PCM (`audio/pcm`). Raw PCM must be mono
signed s16le and requires `"format":{"type":"audio/pcm","sample_rate":16000}`
with the actual integer sample rate in 8,000–48,000 Hz. Other formats may omit
`format`; their container carries the sample rate.

For explicit caching, set request
`"prompt_cache_options":{"mode":"explicit"}` and add
`"prompt_cache_breakpoint":{"mode":"explicit"}` to the audio part. Put changing
questions after the recording. Existing `store`, continuation and JSON/SSE
response/error handling still apply; responses normally contain text.

The total gateway request remains limited to **48 MiB including base64 and
JSON**, below the provider's 50 MiB inline-data-URL ceiling. Upstream recording,
decoded-size and retained-context limits still apply. See
[audio understanding](https://developers.openai.com/api/docs/guides/audio-understanding.md)
and the [gateway audio contract](../specs/behavior/gateway/file-inputs.md#native-responses-audio-understanding).
There is no decoder, ASR fallback, Files API proxy or cross-protocol audio
approximation. Existing `input_file` never becomes `input_audio` just because it
contains an audio MIME type.

## Native hosted video understanding

Use a native Responses interface that genuinely supports hosted video, declares
positive `video_input`, and has `compatibility.responses.hosted_video: true`.
The flag defaults to false; a Responses endpoint or generic tool/video support
does not enable it. For a manually configured model, keep the opt-in and
capabilities on the actual selected target:

```yaml
compatibility:
  responses:
    hosted_video: true
capabilities: [tools, video_input]
```

Upload the video directly through the provider's Files API using the same
account/credential the route will use. Then send this body to
`http://127.0.0.1:4356/v1/responses`, replacing the model selector and file ID:

```json
{
  "model": "REPLACE_WITH_A_SUPPORTED_MODEL_SELECTOR",
  "tools": [{"type": "video_read", "execution": "server"}],
  "input": [{
    "role": "user",
    "content": [
      {"type": "input_video_reference", "execution": "server", "file_id": "file-video"},
      {"type": "input_text", "text": "Describe the rally and any audible reactions."}
    ]
  }]
}
```

Use one explicit server-mode tool declaration and a user-message reference.
Do not substitute `input_file`, image frames, remote URLs or client-mode
`video_id`. File affinity and single-dispatch/no-account-fallback rules apply.
There is no BitRouter upload proxy, decoder, ASR fallback or server tool loop.

JSON/SSE normally returns text plus native metadata/read call/result items.
Their IDs, parameters, statuses and media remain distinct, including missing
fields. Source output is **not automatically valid replay input**: hosted
results may omit details or media URLs. Prefer existing authority-pinned
`previous_response_id` continuation where available; do not invent missing
parameters, frames or audio. Full replay requires the original reference and
complete paired items. The Rust `ResponsesVideoContent::replay` helper and
`ResponsesVideoReplay` contract validate supported normalization/suitability.
Opaque reasoning still needs the existing replay proof.

Client handoffs, background requests, compaction, Conversations and multi-agent
mode are refused in this hosted profile. Tool declarations are limited to
native `video_read` and server `tool_search`; other built-in combinations are
refused before dispatch until their work can be retained faithfully.
Managed caller-addressed Executions
retains its hosted tool/file refusals.

The gateway request limit remains **48 MiB total**. Gateway output and SDK
defaults are **16 MiB JSON / 8 MiB per SSE frame/event**; extracted inline media
can exceed those bounds even when the input is a small file reference. Upstream
decoded-audio/context budgets are not validated by a local decoder.
`audio_too_large` remains a structured parameter error; start a new conversation
or change the upstream workload rather than expecting automatic trimming,
summarization or retry.
See [video understanding](https://developers.openai.com/api/docs/guides/tools-video-understanding.md)
and the [exact hosted contract](../specs/behavior/gateway/file-inputs.md#native-hosted-responses-video).

## Client-owned video reads

To keep video in your application, opt the selected native Responses model into
`compatibility.responses.client_video: true` and declare
`capabilities: [tools, video_input]`. This is separate from hosted support.
Send one client tool and a user reference:

```json
{
  "model": "REPLACE_WITH_A_SUPPORTED_MODEL_SELECTOR",
  "store": true,
  "tools": [{"type": "video_read", "execution": "client"}],
  "input": [{"role": "user", "content": [
    {"type": "input_video_reference", "execution": "client", "video_id": "checkout"},
    {"type": "input_text", "text": "Explain the rally."}
  ]}]
}
```

The application supplies metadata or media when requested. Copy `call_id`, not
the item's `id`. Metadata must include duration, width, height, source FPS and
whether audio exists. Read results use inline JPEG/PNG frames and WAV/M4A audio,
or a short diagnostic if unavailable. Your application performs all reading,
sampling/cropping/resizing and duration checks.

With stored public Responses, set the next request's `previous_response_id` to
the returned public ID and send only new matching results, with the same model
and client tool. With unstored requests, send full ordered history. Public
requests cannot replay unproven encrypted reasoning; do not strip ciphertext
and claim equivalent reasoning support. Caller-addressed Executions can use
their existing producing-credential/model provenance for full-history encrypted
replay, with a new execution ID and receipt each turn.

Each request causes exactly one generation. A native completed response can
contain pending client calls, so repeat explicitly until an answer arrives.
BitRouter does not execute video tools, continue automatically or decode media.
Background, compaction, Conversations, hosted files in managed execution and
cross-protocol approximations remain unsupported.
Replay accumulation still counts toward the 48 MiB gateway body limit and the
JSON/SSE transport bounds. See the
[client video contract](../specs/behavior/gateway/file-inputs.md#native-client-responses-video)
for authority and media obligations.

## Native extension fidelity is not background task support

The [embedded Responses codec](../crates/bitrouter-ai/README.md#native-responses-extensions)
preserves persistent-reasoning configuration, timing/clock items, input
configuration updates and native incomplete reasons on the Responses wire.
These extensions cannot silently translate to Chat Completions or Messages.
This is not an end-to-end persistent-mode or background-mode service:
BitRouter adds no task scheduler, deadline renewal, response retrieval/cancel
routes or WebSocket steering. Do not submit a background task expecting this
change to provide its query lifecycle. Upstream support, hosted-tool permissions
and encrypted-reasoning replay authority remain separate requirements.
The existing streaming router-tool loop refuses tool calls combined with native
extension context instead of silently reordering or dropping that history.
Extension-bearing SSE currently requires attributable, closed, single-part
plain-text/reasoning lanes with matching snapshots. Phases, annotations,
refusals and unsupported overlap are rejected in that mixed path, not silently
removed. Shared-credential Executions reject persistent settings independently
of clock declarations; codec fidelity does not authorize upstream work.

Video and timing/clock extensions remain separate profiles: their combined
history/output and video with persistent reasoning are refused rather than
silently dropping or reordering native items.

## Decisions

Choose a permitted native Decisions selector, such as `openai/gpt-6-luna` when
the API-key OpenAI provider is enabled with `OPENAI_API_KEY`. The ChatGPT
subscription provider does not advertise this operation.

```sh
MODEL='openai/gpt-6-luna'
curl --fail-with-body http://127.0.0.1:4356/v1/decisions \
  -H 'Content-Type: application/json' \
  --data @- <<JSON
{
  "model": "$MODEL",
  "input": [{"role": "user", "content": [
    {"type": "input_json", "data": {"charges": [49, 49]}}
  ]}],
  "questions": [{
    "type": "predicate",
    "name": "duplicate_charge",
    "instructions": "Does the evidence show a duplicate charge?"
  }]
}
JSON
```

Replies contain ordered `answers` and usage, not generated messages. Predicate,
choice and score questions accept text or multimodal instructions. Evidence
supports role-specific conversation history, matching tool calls/outputs,
JSON, inline base64 images and HTTP(S) images; remote images are fetched by the
provider, not the gateway. Cache controls are forwarded, but the existing
conservative cache-pricing gate remains: nonzero cache usage makes estimated
cost unavailable, and `require_known_pricing: true` excludes Decisions.
Streaming and server-managed continuation are not supported.
See [limits, caching and pricing](../skills/bitrouter/references/decisions.md).
System One requests and `/v1/systemone` are not supported.

## Messages

```sh
MODEL='REPLACE_WITH_A_MODEL_SELECTOR'
curl --fail-with-body http://127.0.0.1:4356/v1/messages \
  -H 'Content-Type: application/json' \
  -H 'anthropic-version: 2023-06-01' \
  --data @- <<JSON
{
  "model": "$MODEL",
  "max_tokens": 128,
  "messages": [{"role": "user", "content": "Say hello in one sentence."}]
}
JSON
```

The example sets `max_tokens` explicitly and returns native content blocks.
If the client omits the limit, the gateway applies configured defaults. A
Messages upstream still lacking a limit receives the protocol fallback of
4096 tokens. Native `bitrouter messages create` construction instead requires
`--max-tokens`; a complete `--body` uses the gateway's request semantics.

### Message threads

The gateway supports Anthropic's
[message threads](https://platform.claude.com/docs/en/build-with-claude/message-threads)
for every model and provider. Start with `"thread": {"type": "create"}`. Then send
only your new messages with the `id` of the last reply:

```json
{
  "model": "anthropic/claude-sonnet-4-5",
  "max_tokens": 1024,
  "thread": {"type": "continue", "previous_message_id": "<id of the last reply>"},
  "messages": [{"role": "user", "content": "And in winter?"}]
}
```

The thread helper and the tool runner of the Anthropic SDK work unchanged.

The gateway sends the provider the full conversation on each turn, so you save
upload size but not input tokens. Use `cache_control` for prompt caching as usual.

The conversation is encrypted in the gateway's database and deleted one hour after
its last use. Keep your own copy. If a request fails with HTTP 404 and
`error.details.error_code: "thread_not_found"`, send the full conversation in a
new `create` request. The SDK helpers do this for you. To store nothing, leave out
`thread`, or pass `thread: false` (Python: `thread=False`) to the tool runner.

Threads do not work on tenant routes or together with `resumption`. Those requests
fail with HTTP 400 and `thread_unsupported_request`. The tool runner then
continues without a thread. The thread helper does so if you create it with
`unsupportedRequestBehavior: "continue_unthreaded"` (Python:
`unsupported_request_behavior="continue_unthreaded"`).

### Resume a paused turn

The gateway passes through Anthropic's
[Resumable Messages](https://platform.claude.com/docs/en/build-with-claude/resumption)
beta when both sides speak Messages. Send the
`anthropic-beta: resumption-2026-10-08` header and
`"resumption": {"type": "enabled"}` as you would directly.

A token works only with the model and account that issued it. For turns you
may resume:

- Use an explicit `provider:model` selector for every request of the turn.
  Policies and routes across several models or providers are refused once a
  request carries a token.
- Use a provider with one account. With `account_strategy: failover` the token
  goes to the first account, and Anthropic rejects it if another account
  served the paused request. `balance` is refused.

The gateway sends a token once, without fallback. Retry a 429 or 5xx yourself
with the same token. It does not resume turns for you. See the
[full contract](../specs/behavior/gateway/resumable-messages.md), including
turns that cannot be resumed.

## MCP servers

Declare MCP servers in a Responses or Messages request in the format of
[OpenAI](https://developers.openai.com/api/docs/guides/tools-connectors-mcp) or
[Anthropic](https://platform.claude.com/docs/en/agents-and-tools/mcp-connector).
The gateway connects to them, runs the tools and returns the results to the model.
This works with every model and provider that supports tools. Providers never see the
URLs or tokens of your servers.

**Responses.** Calls need your approval unless you set `require_approval: "never"`:

```json
{
  "model": "REPLACE_WITH_A_MODEL_SELECTOR",
  "input": "What changed in the last release?",
  "tools": [{
    "type": "mcp",
    "server_label": "docs",
    "server_url": "https://mcp.example.com/mcp",
    "authorization": "<token for this server>"
  }]
}
```

The reply ends with an `mcp_approval_request`. Answer it with the same `tools`:

```json
{
  "model": "REPLACE_WITH_A_MODEL_SELECTOR",
  "previous_response_id": "<id of the reply>",
  "input": [{"type": "mcp_approval_response", "approval_request_id": "<id of the request>", "approve": true}],
  "tools": ["<as before>"]
}
```

**Messages.** Name each server in `mcp_servers` and in a toolset. Calls run without
approval by default:

```json
{
  "model": "REPLACE_WITH_A_MODEL_SELECTOR",
  "max_tokens": 1024,
  "messages": [{"role": "user", "content": "What changed in the last release?"}],
  "mcp_servers": [{"type": "url", "name": "docs", "url": "https://mcp.example.com/mcp",
                   "authorization_token": "<token for this server>"}],
  "tools": [{"type": "mcp_toolset", "mcp_server_name": "docs"}]
}
```

Send `anthropic-beta: mcp-client-2026-11-21` and return the `mcp_tool_listing`
blocks with your history. The gateway then does not ask for the tools again in every request.

Anthropic's API has no approval, so BitRouter adds it. Put
`"default_config": {"permission_policy": {"type": "always_ask"}}` in the toolset. The
reply then stops with `tool_use` and contains `mcp_tool_use` blocks with
`evaluated_permission: "ask"`. Send the reply back with a `user` message that has one
of these for each block:

```json
{"type": "mcp_tool_confirmation", "tool_use_id": "<id of the block>", "result": "allow"}
```

With `"result": "deny"` you can add a `deny_message` for the model.

To continue, either send the full history, or use `previous_response_id` in Responses
and a [thread](#message-threads) in Messages. Send the servers with their tokens again each
time, because the gateway does not store them. It keeps a response with MCP
encrypted in its database for `continuation.retention_days` (default 30). Set
`store: false` to keep nothing.

### Local and private servers

Use the URL `bitrouter:<name>` for a server under `mcp_servers` in `bitrouter.yaml`.
It can be a local program:

```yaml
mcp_servers:
  git:
    name: git
    transport:
      type: stdio
      command: uvx
      args: ["mcp-server-git"]
```

Everyone who can use the gateway can use these servers with their configured
credentials. An [access policy](operations.md) can limit them for each key.

Other URLs must use HTTPS and a public address. List the hosts that requests may
use on your own network:

```yaml
server_tools:
  mcp_private_hosts: [mcp.lan, 127.0.0.1]
  max_iterations: 10   # rounds of tool calls in one request
```

### Limits

Chat Completions and tenant routes do not support MCP servers. The gateway sends each
call only once. If a request fails after a call, its error has `x-should-retry: false`, and the
official SDKs do not repeat it. Check what the tool did before you send it again. See the
[full contract](../specs/behavior/gateway/request-mcp.md).

Before, `server_tools.mcp_servers` added MCP tools to every request. That setting was
removed, and a configuration that uses it does not load. Declare the servers in
your requests, with `bitrouter:<name>` and, for the former behavior,
`require_approval: "never"`.

## Existing client and harness configuration

See the [OpenAI migration reference](../skills/bitrouter/references/migrate-from-openai-compatible.md)
and [Anthropic migration reference](../skills/bitrouter/references/migrate-from-anthropic-compatible.md)
for SDK details. For coding agents, use the
[integration reference](reference.md#coding-agent-integrations) and verify that
the selected client supports the model and protocol you intend to use.
