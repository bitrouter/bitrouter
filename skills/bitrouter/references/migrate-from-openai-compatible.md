# Migrate from an OpenAI-compatible source

Use this when your current setup speaks **OpenAI Chat Completions** (or Responses) on the wire — directly against `api.openai.com`, against Azure OpenAI, or against any third-party that exposes that surface (Together, Groq, Perplexity, Fireworks, DeepInfra, vLLM, Ollama, LM Studio, …).

Generic move: point the client at `http://localhost:4356/v1` instead of the upstream, let BitRouter hold the credential, and the rest of the SDK keeps working.

> **Cloud alternative:** the same generic move works for BitRouter Cloud — point the client at `https://api.bitrouter.ai/v1` with a `brk_*` key. No daemon, no provider keys to manage. See `references/cloud-setup.md`. The rest of this file is the self-hosted path.

## A) Direct OpenAI (raw API key, no proxy)

The simplest case. If `OPENAI_API_KEY` is in your environment, no config file is needed.

```bash
export OPENAI_API_KEY=sk-...
bitrouter start
```

```python
# old
client = OpenAI(api_key=os.environ["OPENAI_API_KEY"])

# new
client = OpenAI(base_url="http://localhost:4356/v1", api_key="unused")
client.chat.completions.create(model="openai/gpt-4o", messages=[...])
```

That's it — the registry-backed `openai` provider auto-enabled when the env var was set.

## B) Azure OpenAI

Use Azure's OpenAI-compatible `/openai/v1` endpoint. Explicit model entries map
canonical IDs to your deployment names with `provider_model_id`:

```yaml
providers:
  azure:
    api_base: "https://YOUR_RESOURCE.openai.azure.com/openai/v1"
    api_key: "${AZURE_OPENAI_API_KEY}"
    api_protocol: [{ "*": chat_completions }]
    models:
      - { id: "openai/gpt-4o", provider_model_id: "gpt4-deployment" }
      - { id: "openai/gpt-4o-mini", provider_model_id: "gpt4-mini-deployment" }
```

Then:

```python
client = OpenAI(base_url="http://localhost:4356/v1", api_key="unused")
client.chat.completions.create(model="azure:openai/gpt-4o", messages=[...])
```

Use the endpoint and deployment name from your Azure resource. The explicit
provider pin keeps this request on Azure. BitRouter's generation endpoints do
not expose embeddings.

## C) Together / Groq / Fireworks / Perplexity / DeepInfra

All of these are OpenAI-shaped behind their own host. Pattern:

```yaml
providers:
  together:
    api_base: "https://api.together.xyz/v1"
    api_key: "${TOGETHER_API_KEY}"
    auto_discover: true            # pull /v1/models at startup + reload

  groq:
    api_base: "https://api.groq.com/openai/v1"
    api_key: "${GROQ_API_KEY}"
    auto_discover: true

  perplexity:
    api_base: "https://api.perplexity.ai"
    api_key: "${PERPLEXITY_API_KEY}"
    models:
      - { id: "llama-3.1-sonar-large-128k-online" }
```

`auto_discover: true` lets BitRouter learn the model catalog from `/v1/models` at startup and on reload — useful for providers that ship new models frequently.

Client side, nothing changes vs. raw OpenAI — only the model identifier changes:

```python
client.chat.completions.create(model="groq:<model-id-from-bitrouter-models>", messages=[...])
```

## D) Local: Ollama / LM Studio / vLLM

No credential needed (these are usually unauthenticated on localhost). Add as a custom provider and either list models explicitly or let auto-discovery fill them in.

```yaml
providers:
  ollama:
    api_base: "http://localhost:11434/v1"
    models:
      - { id: "llama3.1:70b" }
      - { id: "codellama:34b" }
      - { id: "qwen2.5:32b" }
    tags: [local, free]

  lmstudio:
    api_base: "http://localhost:1234/v1"
    auto_discover: true
    tags: [local, free]
```

Tags help with use-case routing — `RoutingPrefs.require_tags: [local]` keeps requests off the cloud.

## E) Anything else OpenAI-shaped

Same recipe: add a custom provider with `api_base` + `api_key` (or omit for
unauthenticated local endpoints), then list models or set `auto_discover: true`.
`api_protocol` selects an implemented adapter; it cannot implement a new wire
format. Request adapter support at <https://github.com/bitrouter/bitrouter/issues>
when an endpoint needs an unsupported protocol.

## Client switch (universal)

Responses codec fidelity includes persistent configuration, ordered timing/clock
items, input configuration updates and native incomplete reasons. It does not
add background retrieve/cancel endpoints, a persistent task runtime or steering.
Streaming router-tool calls combined with native extension context are refused
before execution rather than replayed with incomplete history.
The mixed extension SSE path rejects unrepresentable phases, annotations,
refusals and multi-part text rather than dropping them. Persistent settings
still require BYOK at the shared-credential Executions boundary, even without
a clock declaration.
Do not infer end-to-end background support from accepted request fields; see
[the client guide](../../../docs/clients.md#native-extension-fidelity-is-not-background-task-support).

```python
# whatever you were using before, the new line is:
client = OpenAI(base_url="http://localhost:4356/v1", api_key="unused")
```

The Anthropic SDK works too if you happen to call Claude models — point it at `http://localhost:4356` (no `/v1`) and BitRouter cross-protocol-routes for you.

### Responses WebSocket mode

`GET /v1/responses` accepts OpenAI's
[WebSocket mode](https://developers.openai.com/api/docs/guides/websocket-mode):
`response.create` events, `stream_id` lanes,
`previous_response_id` with only new items, and `generate: false`. Any generation
provider works. `openai` and `openai-codex` also use a WebSocket upstream; set
`compatibility: {responses: {websocket: false}}` on a configured model to keep
HTTP, or `true` for another provider that implements the protocol.

- SDKs: keep the gateway `base_url` and use `client.responses.connect()`.
- Codex: set `supports_websockets = true` with `wire_api = "responses"` on the
  custom provider in `~/.codex/config.toml`.
- With `store: false`, include `reasoning.encrypted_content`. On
  `previous_response_not_found` or a closed connection, reconnect and send the
  full input without `previous_response_id`.
- `response.steer` and background responses are not supported.
- With tenancy enabled, connect with a tenant credential. Each response is a
  separate execution and always uses HTTP upstream. A 429 handshake means that
  `tenancy.capacity.sessions` is exhausted.

### Native Responses audio

Responses user messages can carry `{"type":"input_audio","file_id":"file-recording"}`
or an exclusive inline `"audio_url":"data:audio/mpeg;base64,..."`.
Use a genuinely audio-capable Responses interface with positive `audio_input`;
manually configured models must declare that capability explicitly. Neither a
model name nor a Responses-shaped endpoint grants it. Keep provider file IDs
on the issuing provider/account, uploading directly through its Files API.

WAV, MP3, M4A, WebM, Ogg and raw PCM are supported native forms. PCM requires
mono signed s16le plus `format: {type:"audio/pcm", sample_rate:16000}` with the
actual integer rate in 8,000–48,000 Hz. Remote audio URLs are refused. The
gateway's 48 MiB total request limit includes base64 and JSON; provider limits
still apply. Explicit `prompt_cache_options` and per-part
`prompt_cache_breakpoint` survive native requests. Do not substitute
`input_file`, Chat audio or another model's transcript as an approximation.
No audio decoder, ASR fallback or Files proxy is implied. Audio capability alone
does not grant hosted video support.
See the [client guide](../../../docs/clients.md#native-audio-understanding).

### Native hosted Responses video

Use a user-message
`{"type":"input_video_reference","execution":"server","file_id":"file-video"}`
with exactly one `{"type":"video_read","execution":"server"}` tool. Select a
genuinely supported Responses target with both positive `video_input` and
`compatibility.responses.hosted_video: true` (default false). Generic tools/video
capabilities are insufficient; do not hardcode model-name assumptions.

Upload directly to the provider under the route's issuing account. Keep file
affinity; no upload proxy or account fallback is added. Native JSON/SSE preserves
metadata/read items rather than returning file/image approximations. A returned
item is not automatically replayable: missing details or media URLs must not be
invented. Use pinned stored continuation when supported, or complete paired
native replay under the existing reasoning-provenance requirements.

Hosted mode adds no gateway tool loop, decoder, ASR or multi-model composition.
Its tool declarations are limited to `video_read` and server `tool_search`;
other built-in combinations are rejected rather than silently omitted.
Client handoffs, background, compaction, Conversations and multi-agent video are
not supported. Existing managed Executions hosted-file/tool refusals remain.
The 48 MiB request bound remains; gateway/SDK output defaults can be lower than
upstream inline-media limits (16 MiB JSON, 8 MiB SSE frame/event).
Preserve `audio_too_large` parameter errors rather than automatically retrying or
summarizing away their cause.
See the [hosted video client guide](../../../docs/clients.md#native-hosted-video-understanding).

### Client-owned video protocol

Enable `compatibility.responses.client_video: true` and positive `tools` plus
`video_input` on a supported Responses target. Send one explicit
`video_read` client tool and user `input_video_reference` with client execution
and a 1–64-byte application `video_id`, never a provider file ID.

The caller handles metadata/read calls and sends matching results in new HTTP
requests. Each submission invokes one generation; a completed response may be
a pending client handoff. For stored public Responses, use the returned public
`previous_response_id` and new results only. Public unstored encrypted history
remains unproven/refused. Managed Executions can reuse existing producing-model/
credential encrypted-reasoning provenance with full ordered history, new IDs
and consumed receipts, without granting hosted file/tool or conversation access.

Client metadata needs source FPS; frame/audio results use inline JPEG/PNG and
WAV/M4A, or brief diagnostics. No decoder, subprocess, download, tool loop or
automatic continuation is added. Preserve request/event bounds and native
errors; never rewrite to image/file approximations or strip opaque reasoning.
See [client-owned video](../../../docs/clients.md#client-owned-video-reads).

## Verify

```bash
bitrouter start
bitrouter providers list                  # all the providers you added should be active
bitrouter models                          # routable surface
bitrouter route azure:openai/gpt-4o       # the configured Azure deployment

curl http://localhost:4356/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{"model":"azure:openai/gpt-4o","messages":[{"role":"user","content":"ping"}],"max_tokens":5}'
```

If anything fails verification, see `diagnose.md`.
