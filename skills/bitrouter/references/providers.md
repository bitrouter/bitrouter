# Providers & routing

Configure gateway `providers:`, `models:` and `mcp_servers:` in `bitrouter.yaml`.
The [generated schema](../../../dist/schema/bitrouter.config.schema.json) is the
complete field catalog; this guide covers common settings. BRO configures direct
ACP adapters separately, as described below.

Credential priority for a selected account is: an explicit per-call key override,
then the selected stored credential, then an application-permitted environment
fallback when that slot is absent. A wrong-kind or failed stored credential does
not switch to an environment key or another account. `CLAUDE_CODE_OAUTH_TOKEN`
is a non-refreshable fallback for headless Claude Code use; an adopted live CLI
session or stored OAuth credential takes priority. Model calls never open login.

The former `bitrouter` upstream is retired. Replace any pinned routes with
a supported provider. Use `BITROUTER_API_KEY` for gateway client requests.

## Known providers

BitRouter already knows how to talk to these providers — their `api_base`,
`api_protocol`, and credential env var come from the public provider catalog
(below), so listing one with an empty body in `bitrouter.yaml` enables it and the
catalog fills the rest. The application loads source-bound cached data or its
committed offline baseline without waiting for HTTP, then refreshes in the background.

| Provider id | Env var | Auth | Notes |
|---|---|---|---|
| `openai` | `OPENAI_API_KEY` | Bearer | Chat Completions default; Responses API also live |
| `anthropic` | `ANTHROPIC_API_KEY` | Header `x-api-key` | Messages API |
| `deepseek` | `DEEPSEEK_API_KEY` | Bearer | Native Chat, Messages and Responses interfaces; Flash supports image/file inputs and client tool loading |
| `google` | `GEMINI_API_KEY` | Bearer | Gemini OpenAI-compatible Chat endpoint; `GEMINI_API_KEY` remains the env var |
| `aws-bedrock` | `AWS_BEARER_TOKEN_BEDROCK` | Bearer | Bedrock `bedrock-mantle` OpenAI-compatible endpoints; the catalog endpoint is `us-east-1`; configure a concrete `api_base` for another region. Native Converse features (cross-region profiles, Guardrails) not served |
| `azure` | `AZURE_OPENAI_API_KEY` | Bearer | Azure OpenAI `/openai/v1` surface; configure your resource’s concrete `api_base` ending in `/openai/v1`. Entra ID tokens also work as the bearer |
| `openrouter` | `OPENROUTER_API_KEY` | Bearer | Routes catalog offers with a supported, verified interface |
| `claude-code` | `CLAUDE_CODE_OAUTH_TOKEN` or local OAuth | Claude Code subscription | `bitrouter providers login claude-code`, or a long-lived `claude setup-token` value for headless use; distinct from `anthropic` API-key billing |
| `github-copilot` | — (local OAuth) | Device flow | `bitrouter providers login github-copilot`; per-model protocol map (Claude → Anthropic, gpt-5.x-codex → Responses, rest → Chat) |
| `openai-codex` | — (local PKCE) | ChatGPT subscription | `bitrouter providers login openai-codex` |
| `supergrok` | — (local OAuth) | SuperGrok subscription | `bitrouter providers login supergrok`; imports the Grok CLI session (`~/.grok/auth.json`), distinct from `xai` API-key billing |
| `opencode-zen` | `OPENCODE_ZEN_API_KEY` | Bearer | Per-family protocol routing |
| `opencode-go` | `OPENCODE_ZEN_API_KEY` (shared) | Bearer | Low-cost subscription tier — same credential as Zen |

Zero-config mode auto-enables API-key providers with a usable concrete endpoint
and a credential from their declared environment variable or `bitrouter providers login`;
an API-key provider without either gets `active: false` and falls out of
the routing table. Local-OAuth/PKCE providers (`claude-code`, `github-copilot`,
`openai-codex`, `supergrok`) are enabled by `bitrouter providers login`, not an env var. **First run with no network
and no cache**: the default public registry uses its bundled baseline, so
known-provider shorthand, login metadata and credential-variable hints remain
available. Custom or disabled registries do not receive that baseline. Credentials
and configured activation still decide which routes can actually run.

`CLAUDE_CODE_OAUTH_TOKEN` is the local-OAuth exception: a non-empty value
auto-enables `claude-code` and is captured as a process-local, non-refreshable
Bearer when the daemon constructs the provider. Set it before `start` (or use a
reload path that reconstructs provider auth), keep it out of YAML and command
arguments, and route standard Anthropic clients explicitly to
`claude-code:<model>`. BitRouter adds the subscription upstream's required
OAuth/Claude-Code headers and prepends the current Claude Agent SDK identity
system block without dropping the downstream client's system instructions. It
also unwraps LiteLLM `extra_body` extensions and drops its harness-only
`session_id`, which remains available through BitRouter's workflow headers.
Bare Claude models still do not auto-cascade onto a subscription provider.

## Provider registry (catalog + priority)

BitRouter consumes one complete Registry v1 document. The default URL is
`https://raw.githubusercontent.com/bitrouter/bitrouter/registry-v1/dist/registry/v1/registry.json`.
Compatible revisions share one path. Earlier revision-specific URLs are
retired. Preserve explicit overrides unless asked to migrate them.
Startup and ordinary reload use local data immediately: that exact source's
valid cache, the source-bound packaged default, or an empty registry. Startup
never waits for HTTP. A host-owned worker downloads compatible updates after
readiness and every 24 hours after success, retrying failures after one hour.
Updates atomically change subsequent routes; requests already running retain
their selected interface and tariff. Pending edits to configuration files are
applied only by ordinary reload.

The platform user cache uses `bitrouter/registry-v1` (`$XDG_CACHE_HOME` takes
precedence). Each file is bound to the exact URL and wire major and preserves
unknown metadata. Failed downloads retain the prior view. A failed cache write
retains the old file while the newly admitted in-memory view stays active.
Custom sources never borrow the packaged default or another source's cache.
Unsupported registry data produces ordinary errors with upgrade guidance.
The merge routes a model id
(e.g. `anthropic/claude-sonnet-4-6`) to a provider that serves it, translating
to that provider's own upstream id. Providers may serve models beyond the
curated `registry/models` catalog (BYOK / BYO-subscription extras); those route
the same way — the curated catalog is the blessed default set, not a routing
gate. Canonical names follow models.dev. Earlier names (e.g.
`anthropic/claude-sonnet-4.6`, `z-ai/glm-5.2`) remain aliases in
`data.model_aliases`. An alias routes like the canonical name; an exactly
configured name wins over it, so a provider that you declare with an old name
serves that name alone. Use the canonical name to join the other providers.
`bitrouter models` lists only canonical names.

Rules:

- **Public providers by default.** Private entries require explicit local
  provider configuration. The
  registry classifies each provider by how a caller obtains
  access: `api_key` (a portable key), `local_oauth` / `local_pkce` (a local
  interactive login — e.g. `github-copilot`, `openai-codex`), or `private`.
- **Credential-gated.** An `api_key` provider becomes routable only when its key
  is present: a saved `bitrouter providers login <provider>` first, else the
  registry's explicitly declared env var. No key means not enabled. Declare the
  provider explicitly with `api_key: ${MY_VAR}` to override both (`anthropic`
  still prefers a saved login). Login needs no `providers` entry with the default
  registry; a custom registry only uses saved keys for providers you declare.
  A login saved with `--label <name>` is used by an `accounts` entry with that
  `label` and no `api_key`. `active: false` keeps a provider with a key disabled. A
  `local_oauth` / `local_pkce` provider is not env-gated — it activates after
  `bitrouter providers login <provider>`.
- **Editorial sync stays in build tooling.** Registry sync feeds update the
  published catalog through `dist-helper`; model calls do not interpret an
  `auto_sync` field or implicitly refresh the provider registry.
- **Local overrides.** A nonempty local `models` list is a complete explicit
  inventory. Its protocols, constraints and prices remain authoritative. An
  empty provider stub uses the registry inventory. `registry_endpoint_profile`
  can explicitly attest a deployment profile required by a registry tariff;
  a hostname alone never proves project-level pricing eligibility.

```yaml
registry:
  enabled: true            # default; set false (or inherit_defaults: false) to disable the merge
  auto_refresh: true       # false keeps local cache/bundle without HTTP
  # url: "https://mirror.example/registry.json"  # exact complete document URL
  provider_priority:       # default ladder, highest first
    - first-party-subscription
    - gateway-subscription
    - first-party-api
    - bitrouter-cloud
    - third-party-api
```

When several active providers serve the same canonical model, the auto-cascade
orders them by this `provider_priority` ladder (a provider's class comes from
the registry or explicit provider config). Override per provider with `class:` or a numeric
`priority:` (lower = preferred) under `providers.<id>`.

## Minimal config

```yaml
# bitrouter.yaml — the smallest file that does useful work
server:
  listen: "127.0.0.1:4356"
  skip_auth: true

providers:
  openai: {}        # uses OPENAI_API_KEY
  anthropic: {}     # uses ANTHROPIC_API_KEY
  google: {}        # uses GEMINI_API_KEY

inherit_defaults: true
```

`inherit_defaults: true` (the workspace default) is what makes `openai: {}` work — it fills `api_base`, `api_protocol`, the model catalog, and the env-resolved `api_key` from the registry entry. Set it to `false` only when you want to override everything explicitly.

## DeepSeek native routes

Use the official provider-qualified model selector printed by `bitrouter models`
when an upstream-specific feature or uploaded file reference requires the
DeepSeek account. A third-party provider serving a similarly named model does
not inherit the official endpoint's capabilities.

- Clients keep using the gateway's `/v1/chat/completions`, `/v1/messages` or
  `/v1/responses` entrypoint. The catalog supplies separate native upstream
  interfaces; Chat uses the configured `/beta` base, not client URL rewriting.
- Prefix completion is explicit: set `prefix: true` on the final assistant
  message. Only targets declaring `supports_prefix_completion` are eligible;
  ordinary requests do not acquire a prefix automatically.
- For DeepSeek Responses over HTTP, send the complete `input` history on every
  request. The upstream does not support `previous_response_id`, `conversation`
  or `store: true`. In gateway [WebSocket mode](../../../docs/clients.md#websocket-mode),
  a same-connection public `previous_response_id` is expanded to full history
  before the HTTP upstream request; it does not enable provider-side storage.
- Keep complete thinking/tool history. Flash supports client tool discovery;
  Pro must not be selected for workflows requiring images or deferred loading.
- URL/Base64 images and already-uploaded DeepSeek file references are supported
  where the selected interface permits them. Upload provider files directly to
  the issuing account; those IDs cannot move across accounts. The separate
  [managed Files API](../../../docs/files.md) expands gateway originals into
  supported inline inputs; DeepSeek PDFs requiring upstream parsing remain
  outside that feature.

For custom providers, declare compatibility only for verified interfaces.
An OpenAI-compatible wire alone does not establish prefix, unsigned thinking
or client tool-search support.

For a vLLM or SGLang Chat endpoint, set
`compatibility: {chat_completions: {continuous_usage_stats: true}}` on the model
to receive cumulative usage on every streamed chunk. Interrupted or cancelled
streams can then report the usage reached so far. Services without this option
may reject it.

If DeepSeek answers 400 "must be passed back" to history whose tool calls came
from another provider, or to a continued Responses conversation, set `reasoning_placeholder: true` in the model's
`compatibility` for the protocol it is reached through (`chat_completions`,
`messages` or `responses`). The gateway then sends blank reasoning with tool
calls that have none. Leave it off for other providers.

Offline protocol checks are not real-client certification. Before a billable
acceptance run, obtain approval for the model and a finite, command-wide
request/output allowance, and use a dedicated test credential rather than the
production `DEEPSEEK_API_KEY` or a personal client login. Live verification is
explicitly opt-in and uses synthetic temporary projects; skipped checks remain
unverified. Output-token reservations are not monetary spend controls, and
client sandboxing must not be disabled to make a workflow pass.
Basic live checks use short fresh nonces and fixed temperature while still
requiring exact content. A successful basic API check does not certify arbitrary
long-string copying, thinking-enabled replay or a complete coding-client session.

## Custom OpenAI-compatible providers

Anything that speaks OpenAI Chat Completions on a known base URL fits here. No registry entry needed.

```yaml
providers:
  ollama:
    api_base: "http://localhost:11434/v1"
    api_protocol: [{ "*": chat_completions }]     # default; can be omitted
    models:
      - { id: "llama3.1:70b" }
      - { id: "codellama:34b" }

  groq:
    api_base: "https://api.groq.com/openai/v1"
    api_key: "${GROQ_API_KEY}"
    auto_discover: true               # pull /v1/models at startup + reload

  vllm:
    api_base: "https://llm.internal.example.com/v1"
    api_key: "${VLLM_API_KEY}"
    models:
      - { id: "my-org/mixtral-8x22b" }
```

Azure requires a local provider entry with its concrete resource endpoint;
see the [Azure example](migrate-from-openai-compatible.md#b-azure-openai).
Bedrock uses the catalog's concrete `us-east-1` endpoint when enabled by its key.
For another endpoint, override `providers.aws-bedrock.api_base` explicitly.
`AZURE_OPENAI_RESOURCE` and `AWS_REGION` do not substitute registry URLs.

`api_protocol` accepts an ordered glob-prefix pattern map: `[{ "claude-*": messages }, { "gpt-5.5-codex": responses }, { "*": chat_completions }]` is valid and matches most-specific-first.

For Messages-compatible endpoints, `providers.<id>.auth_scheme` accepts
`x-api-key` or `bearer`. An omitted/null value inherits an explicit parent value
through `derives`; otherwise Messages uses `x-api-key`. A child override wins,
and both default and named account slots use that scheme. It selects one
credential header, not both. Other protocol transports retain their own auth
behavior; do not infer their wire headers from this setting.

## Multi-account (failover or balance)

When you hold two subscriptions to the same upstream, expand the provider into accounts:

```yaml
providers:
  opencode-go:
    account_strategy: failover        # or "balance"
    accounts:
      - { api_key: "${OPENCODE_GO_KEY_A}", label: primary }
      - { api_key: "${OPENCODE_GO_KEY_B}", label: backup }
```

- `failover` (default): try `primary` first; drop to `backup` on retryable failure (5xx / 429 / timeout / credit-exhaustion).
- `balance`: round-robin rotation so each account shares the first-choice load; the remaining accounts still act as failover targets for that request.

A request that carries a provider file reference or an Anthropic resumption token works only at the account that issued it. It goes to the first `failover` account without fallback, and `balance` refuses it.

Per-account `api_base` is allowed for multi-region setups — empty inherits the provider's.

## Rate limits

```yaml
providers:
  openai:
    rate_limits:
      - "gpt-4*":      { requests_per_minute: 60,  tokens_per_minute: 90000 }
      - "gpt-4o-mini": { requests_per_minute: 200, tokens_per_minute: 200000 }
```

Glob-prefix patterns, same precedence as `api_protocol`. Each `(provider, pattern)` bucket gets an independent window.

The hosted tenant profile enforces provider-pattern and model RPM together at
actual send. Tenant routing accepts `cost`, `latency`, and `throughput` sorting:
`cost` uses an optional per-model `routing_weight` (an unsigned technical relative
weight, not a monetary price); latency and throughput require fresh observations.
Missing scores and ties preserve the retained candidate order. These controls
do not enable ambient credentials or retry an unknown execution outcome.

## Upstream timeouts

Global defaults for the outbound client that calls providers live under the
top-level `upstream.timeouts` block; any provider overrides them under
`providers.<id>.timeouts`. All fields are seconds and optional — an unset
provider field inherits the resolved global value, and an unset global inherits
the built-in default.

```yaml
upstream:
  timeouts:
    connect_secs: 10          # TCP connect (default 10)
    read_secs: 120            # idle/per-read: fires when the upstream goes
                              #   silent this long, INCLUDING mid-stream
                              #   (the stream-idle guard). Default 120.
    pool_idle_secs: 90        # idle pooled-connection eviction (default 90)
    tcp_keepalive_secs: 60    # TCP keepalive probe interval (default 60)
    # total_secs:            # overall wall-clock cap for the whole
                              #   request/stream. Opt-in, OFF by default —
                              #   setting it bounds total stream duration, so
                              #   keep it generous for reasoning/agentic models.
providers:
  slow-reasoner:
    timeouts:
      read_secs: 300          # this provider tolerates longer silences
      total_secs: 1800        # and gets its own 30-min wall-clock cap
```

Notes:
- `read_secs` is a per-read (idle) timeout — it resets on every chunk, so it is
  what catches an upstream that stalls mid-SSE-stream. A mid-stream fire maps to
  a `504` upstream-timeout (and triggers fallback only if it happens before the
  first byte; once bytes are streaming the request can't fall back).
- `total_secs` is unset by default on purpose: an overall cap would kill
  legitimately long agentic/reasoning streams.
- Timeouts are **not** inherited via a provider's `derives:` chain, only from
  the built-in global default.

## Tags & routing

Routing prefs filter providers by tag — `require_tags: [cheap]` keeps only tagged providers in scope:

```yaml
providers:
  openai:
    tags: [cloud, paid]
  ollama:
    tags: [local, free, cheap]
```

## Derives (provider inheritance)

```yaml
providers:
  openai:
    api_key: "${OPENAI_API_KEY}"
  openai-dev:
    derives: openai
    api_key: "${OPENAI_DEV_KEY}"     # only the credential differs
```

`derives` flows `api_protocol`, `rate_limits`, `models`, `tags`, and `auto_discover` from the named provider into empty fields of this one.

## Virtual models

The top-level `models:` block defines named models that don't map 1:1 to a single provider. The full schema is broader than this skill covers — see `apps/bitrouter/src/config/mod.rs::VirtualModel`. A single endpoint creates an explicit provider alias:

```yaml
models:
  fast:
    endpoints:
      - { provider: anthropic, service_id: claude-haiku-4-5 }
  cheap-coder:
    endpoints:
      - { provider: openai, service_id: gpt-4o-mini }
```

Copy provider and service IDs from your configured catalog. `strategy: priority`
(the default) preserves endpoint order for fallback; `cascade` applies the
request's provider filters and ordering. See [adaptive routing](adaptive-routing.md)
for policy examples. Validate the configuration with `bitrouter config validate`.

## MCP servers

```yaml
mcp_servers:
  ctx7:
    name: ctx7
    transport:
      type: http
      url: https://mcp.context7.com/mcp
      headers:
        Authorization: "Bearer ${CTX7_TOKEN}"

  git:
    name: git
    transport:
      type: stdio
      command: uvx
      args: ["mcp-server-git"]
```

Once configured, `POST /mcp/<name>` proxies JSON-RPC through. Inspect one server or all of them with `bitrouter mcp check [name]`; it reports transport, reachability, latency, capability negotiation, and advertised tool names.

## MCP servers in model requests

`POST /v1/responses` and `POST /v1/messages` accept MCP servers in the vendors' own formats. BitRouter runs the tools itself for every model; the provider never sees a server URL or token. No setting enables this. Chat Completions and tenant routes do not support it.

| | Responses | Messages |
| --- | --- | --- |
| Declare | tool `{"type":"mcp","server_label":"docs","server_url":"…","authorization":"…"}` | `mcp_servers: [{"type":"url","name":"docs","url":"…","authorization_token":"…"}]` and tool `{"type":"mcp_toolset","mcp_server_name":"docs"}` |
| Approval | on by default; `require_approval: "never"` turns it off | off by default; `default_config.permission_policy.type: "always_ask"` turns it on (BitRouter extension) |
| Answer | `mcp_approval_response` with `approval_request_id`, `approve` | `mcp_tool_confirmation` with `tool_use_id`, `result: allow\|deny` |
| Continue | `previous_response_id` or full history | `thread` or full history |

Send the declaration with its token again in every request. `bitrouter:<name>` as the URL uses a server from `mcp_servers:` above, stdio included, with its configured credentials:

```yaml
server_tools:
  mcp_private_hosts: [mcp.lan]   # other URLs must be HTTPS with a public address
  max_iterations: 10             # optional; max tool rounds per request (default 10)
```

An access policy with `allowed_tools` must list `bitrouter:<name>` or the server URL. The former `server_tools.mcp_servers` (tools in every request) was removed; a configuration that has it fails to load.

## Server tools (router-executed)

### Model-backed server tools (advisor / sub-agent / fusion)

BitRouter can also expose server tools backed by *nested model completions*. Each is advertised only when the caller declares it (a provider-defined tool in the request `tools`, e.g. `{"type":"bitrouter:advisor"}`) and runs on a loop-less sub-pipeline metered to the caller.

```yaml
server_tools:
  advisor: true               # bitrouter:advisor — consult a stronger model mid-task
  subagent: true              # bitrouter:subagent — delegate a task to a worker model
  fusion:                     # bitrouter:fusion — multi-model panel + judge deliberation
    panel: [anthropic/claude-opus-4-8, openai/gpt-latest, google/gemini-pro]
    judge: anthropic/claude-opus-4-8
    # optional: outer_model, alias (default bitrouter/fusion), synthesizer, web_tools
```

Setting `fusion:` also enables the `bitrouter/fusion` model alias, which expands a request to the configured panel + judge. The judge *compares* the panel's answers (consensus / contradictions / partial coverage / unique insights / blind spots); the calling model writes the final answer from that analysis.

A custom Fusion `alias` may use an ordinary model name, but it cannot start
with `@` or `bitrouter:` and cannot claim the reserved `bitrouter/` namespace.
Use the default `bitrouter/fusion` spelling when the alias should live in that
namespace; conflicting aliases are rejected at startup.

### Built-in web search (BYOK)

The `web_search` server tool gives *any* model routed through BitRouter a web search, served by a search backend you bring keys for. Advertised only when the caller declares `{"type":"bitrouter:web_search"}` (optionally with `backend` / `max_results` overrides). The model calls `web_search` with a `query`; BitRouter runs it and returns `{backend, answer?, results:[{url,title?,snippet?,content?,published?,score?}]}` — `answer` is present only for the answer-engine `native` backend.

```yaml
server_tools:
  web_search:
    max_results: 5             # optional default cap (caller may lower it)
    backends:                  # preference + failover order; first that resolves a key is default
      - kind: parallel         # HTTP, key from api_key or PARALLEL_API_KEY
      - kind: exa              # HTTP, key from api_key or EXA_API_KEY
      - kind: firecrawl        # HTTP, key from api_key or FIRECRAWL_API_KEY
      - kind: tavily           # HTTP, key from api_key or TAVILY_API_KEY
      - kind: native           # reuse a provider's NATIVE search for every model
        name: native           # backend id a caller pins (default "native")
        model: anthropic/claude-opus-4-8
        tool: { type: "anthropic:web_search_20250305" }
```

HTTP backends (`parallel` / `exa` / `firecrawl` / `tavily`) take an optional `api_key` (supports `${VAR}`) and `api_base`; a backend with no resolvable key is skipped. The `native` backend runs a nested completion (so it needs a routable model) — it forwards a provider's own search tool, making one provider's native web search usable from models that lack it.

### Built-in web fetch (BYOK)

The `web_fetch` server tool gives any model routed through BitRouter the ability to fetch and read a specific URL's full content, served by a BYOK extraction backend. Advertised only when the caller declares `{"type":"bitrouter:web_fetch"}` (optionally with `backend` / `max_content_tokens` overrides). The model calls `web_fetch` with a `url`; BitRouter fetches it and returns `{status, backend, url, title?, content, published?}`.

```yaml
server_tools:
  web_fetch:
    max_content_tokens: 25000   # default per-fetch content cap (caller may lower)
    backends:                   # preference / failover order
      - kind: exa               # POST /contents, key from api_key or EXA_API_KEY
      - kind: firecrawl         # POST /v2/scrape, key from api_key or FIRECRAWL_API_KEY
      - kind: tavily            # POST /extract, key from api_key or TAVILY_API_KEY
```

BYOK extraction happens on the provider's infrastructure (BitRouter does not dereference the URL itself), so the backends own the fetch safety surface.

## ACP agents

Run `bro acp list` to list the included adapters and their gateway routing support.
To supervise an adapter with the selected gateway credentials, use
`bro acp serve AGENT`. To run a single prompt, use
`bro acp --workspace PATH prompt --agent AGENT PROMPT`.

For an explicitly configured direct adapter, point
`bro acp serve --agent NAME --direct --config agents.yaml` at a local file
with `agents.NAME.transport`. Use `type: stdio` and provide the local command,
arguments and environment there. The operator selects that executable and owns
its authentication. See [ACP controller and native sessions](sessions.md).

## Apply changes

```bash
bitrouter reload                      # hot-reload running daemon
# SIGHUP also reloads daemon-side config, but does not forward new shell env vars
# or `bitrouter restart` for a clean cycle
```

`reload` also re-pushes the current shell's provider env vars into the daemon, so an `export OPENAI_API_KEY=new...; bitrouter reload` sequence rotates the key live.

## What's not supported (don't suggest these)

Older versions of this skill mentioned features that **do not exist** in the v1 schema:

- `cost_limits` (daily/monthly USD caps per provider) — not parsed.
- `strategy: conditional` with `prompt_tokens` rules — not parsed.
- `strategy: least_cost` — not parsed.
- `safety_settings`, `features.computer_use`, `features.json_mode` provider blocks — not parsed.
- `bitrouter providers add/remove/use/test/stats/export/import` subcommands — use `providers list`, `providers check`, `providers login`, and `providers logout`. `providers check` only reads a configured endpoint's model list.
- `bitrouter config reload/show` — `config validate` exists for CI-safe validation; use `bitrouter reload` for the daemon.


Native Gemini Generate Content, `google-ai` subscription inference, and Vertex Express are retired. Active configs must explicitly select a supported protocol and endpoint; saved credentials and history remain preserved. `gemini-cli` is no longer a bundled routed client. Antigravity SDK clients may use `LocalOpenAIAgentConfig` against `/v1/chat/completions`.
