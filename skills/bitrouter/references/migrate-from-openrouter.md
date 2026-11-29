# Migrate from OpenRouter

OpenRouter is a cloud aggregator; BitRouter is a local proxy. You don't have to choose — BitRouter has a registry-backed `openrouter` provider, so the cleanest migration runs both side-by-side and lets you decide later whether to keep OpenRouter for the long tail or rip it out.

> **Cloud-for-cloud alternative:** if the user wants to swap one managed service for another (skip local hosting entirely), point them at `https://api.bitrouter.ai/v1` with a `brk_*` key — see `references/cloud-setup.md`. The rest of this file covers self-hosted (local daemon) migration.

## Path A: keep OpenRouter as a fallback (recommended)

Configure direct providers alongside OpenRouter. Canonical requests use the
configured provider order and retry rules; an explicit alias pins a provider.

```yaml
server:
  listen: "127.0.0.1:4356"
  skip_auth: true

providers:
  openai: {}         # uses OPENAI_API_KEY
  anthropic: {}      # uses ANTHROPIC_API_KEY
  google: {}         # uses GEMINI_API_KEY
  openrouter: {}     # uses OPENROUTER_API_KEY — registry-backed

models:
  # alias OpenRouter-only models so client code stays clean
  llama-70b:
    endpoints:
      - { provider: openrouter, service_id: meta-llama/llama-3.1-70b-instruct }
  qwen-72b:
    endpoints:
      - { provider: openrouter, service_id: qwen/qwen-2.5-72b-instruct }

inherit_defaults: true
```

The `llama-70b` and `qwen-72b` aliases explicitly select OpenRouter. Use a
canonical model ID to allow configured fallback, or a `provider:model` pin to
select a direct provider. Copy current IDs from `bitrouter models`.

## Path B: replace OpenRouter entirely

If you only used OpenRouter for first-party models (OpenAI, Anthropic, Google), set `providers.openrouter.active: false` and credential the direct providers instead. Removing an empty stub alone does not disable an environment-enabled registry provider. Code-side, swap the model identifiers:

```python
# old: OpenRouter prefixes everything with the upstream
model="openai/gpt-4o"
model="anthropic/claude-3.5-sonnet"

# new: same form, but routed locally and only billed once
model="openai/gpt-4o"
model="anthropic/claude-sonnet-4.5"
```

## Client switch

```python
# old
client = OpenAI(
    base_url="https://openrouter.ai/api/v1",
    api_key=os.environ["OPENROUTER_API_KEY"],
)

# new — credential lives in the daemon, not the client
client = OpenAI(
    base_url="http://localhost:4356/v1",
    api_key="unused",
)
```

For OpenRouter attribution headers such as `HTTP-Referer` and `X-Title`,
configure explicit provider header defaults or permitted passthrough rules.
The gateway does not forward arbitrary inbound headers unchanged.

## Verify

```bash
bitrouter start
bitrouter providers list                  # openrouter should show active: yes
bitrouter route openrouter:meta-llama/llama-3.1-70b-instruct
bitrouter route openai:gpt-4o             # explicit direct-provider pin

curl http://localhost:4356/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{"model":"llama-70b","messages":[{"role":"user","content":"ping"}],"max_tokens":5}'
```

## Direct-provider aliasing

To keep a client-facing alias while explicitly selecting a direct provider:

```yaml
models:
  # client asks for "gpt-4o" — bitrouter hits openai directly,
  # not openrouter/openai/gpt-4o
  gpt-4o:
    endpoints:
      - { provider: openai, service_id: gpt-4o }
  claude-sonnet:
    endpoints:
      - { provider: anthropic, service_id: claude-sonnet-4-5 }
```

Then your application code keeps requesting `gpt-4o` / `claude-sonnet`, and you've stripped the cloud aggregator off the path without touching the client.

If anything fails verification, see `diagnose.md`.
