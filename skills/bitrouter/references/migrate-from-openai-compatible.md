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
