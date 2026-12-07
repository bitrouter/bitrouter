# Cloud setup

The user chose **BitRouter Cloud** (managed proxy at `api.bitrouter.ai`, one bill, no per-provider keys). This file covers the three entry points and the operational details for each: web playground (A), dashboard-minted API key in code (B), and headless CLI sign-in (C — recommended for terminal-first users).

## A. Web playground (no install, no code)

Fastest demo path. Send the user here:

1. Open the [Cloud console](https://cloud.bitrouter.ai).
2. Sign up or sign in to the console.
3. Top up credits via Stripe checkout on the console's billing page.
4. Open the workspace playground and choose an available model. Playground
   availability and model selection depend on the hosted configuration; a
   public catalog entry does not guarantee playground access.

No SDK, no local daemon, no API key. Stop here if the user just wants to evaluate or run one-off prompts.

## B. API key (`brk_*`) for SDK use — the production path

This is the path agents should default to for any "I want to call BitRouter from my code" question.

### Mint a key

1. Open the [Cloud console](https://cloud.bitrouter.ai) → Workspace → API Keys.
2. Click "Create key", give it a device name (e.g. `laptop`, `prod-worker`).
3. Copy the `brk_…` string immediately — it is shown once and only a server-side verifier is retained.

### Use it in code

```python
from openai import OpenAI

client = OpenAI(
    base_url="https://api.bitrouter.ai/v1",
    api_key="brk_...",
)
client.chat.completions.create(
    model="openai/gpt-4o",
    messages=[{"role": "user", "content": "hi"}],
)
```

Anthropic SDK:

```python
from anthropic import Anthropic

client = Anthropic(
    base_url="https://api.bitrouter.ai",   # no /v1
    api_key="brk_...",
)
client.messages.create(
    model="anthropic/claude-sonnet-4.5",
    max_tokens=256,
    messages=[{"role": "user", "content": "hi"}],
)
```

Choose a model ID returned by `GET /v1/models` for the selected account and
deployment. The examples illustrate the two SDK request shapes.

### Operate the key

- **Rotation / revocation:** Dashboard → API Keys → revoke the relevant key, then update every client that used it.
- **Billing:** usage is settled against the account's prepaid credit balance. Top up through Stripe checkout in the console.
- **Capacity:** top up before running large batches so available credit does not block a request.

## C. Headless CLI (`bitrouter cloud login`) — recommended for terminal-first users

This is the seam between Local and Cloud, closed by `bitrouter cloud login` (see also `references/cli.md`).

### Sign in

```bash
bitrouter cloud login
# Open this URL in your browser:
#   https://cloud.bitrouter.ai/oauth/device?user_code=ABCD-EFGH
# Waiting for authorization (the code expires in 600s)…
```

For CI or another non-interactive environment, store an existing BitRouter key without discovery or browser approval:

```bash
printf %s "$BITROUTER_API_KEY" | bitrouter cloud login --api-key-stdin
bitrouter cloud whoami
```

`--api-key` conflicts with `--client-id` and `--scope`. It accepts `--oauth-as` for a self-hosted origin. Both OAuth and API-key credentials use the same mode-0600 file; API keys are never printed. API-key logout removes only the local file.

Mechanism: RFC 8628 device-authorization grant against the AS advertised at `https://api.bitrouter.ai/.well-known/oauth-authorization-server`. The CLI polls the token endpoint, exchanges the device code for an access + refresh token pair, and persists both to `$XDG_DATA_HOME/bitrouter/account-credentials.json` (mode 0600 on Unix). Every subsequent call auto-refreshes within 60 s of access-token expiry — sign in once per machine.

Override the AS for a self-hosted deployment: `bitrouter cloud login --oauth-as https://my-self-hosted.example.com`.

Sensitive scopes are off the default grant set — opt in at login time:

```bash
# To use `bitrouter cloud billing checkout`:
bitrouter cloud login --scope "inference:invoke usage:read keys:read keys:write \
                              billing:read billing:write \
                              policy:read policy:write byok:read byok:write \
                              namespace:read"
```

### Auto-enable for the local daemon

When the credentials file is present, the local `bitrouter` daemon auto-adds the `bitrouter` provider to the in-memory zero-config providers map (see `apps/bitrouter/src/cloud/mod.rs::enable_in_zero_config`). Every model the account is entitled to becomes routable as `bitrouter:<model-id>` against `http://localhost:4356` — no `bitrouter.yaml` changes, no `BITROUTER_API_KEY` env var.

Inference credential precedence is explicit: when a target carries a key populated from `BITROUTER_API_KEY` (or an explicit config/override), that key is authoritative and the daemon does not read, refresh, or send requests for the stored OAuth credential. The stored login is the inference fallback only when the target has no key. Management commands under `bitrouter cloud …` continue to use the stored account login independently; their identity does not override provider inference auth.

```python
client = OpenAI(base_url="http://localhost:4356/v1", api_key="unused")
client.chat.completions.create(
    model="bitrouter:openai/gpt-5.6-sol",  # pin the signed-in hosted provider
    messages=[{"role": "user", "content": "hi"}],
)
```

`bitrouter:<catalog-model-id>` pins a local request to the signed-in hosted
provider. Use the unpinned catalog ID, such as `openai/gpt-5.6-sol`, when the
normal local route-selection order should choose among all configured providers.

Cloud and BYOK coexist — providers with `${PROVIDER_API_KEY}` in the environment stay configured alongside the cloud provider.

### Manage the account from the terminal

After sign-in, typed `bitrouter cloud …` subcommands cover common management operations:

```bash
bitrouter cloud whoami                 # cloud base URL + local subject/scope
bitrouter cloud usage                  # last 30 days of spend (micro-USD)
bitrouter cloud keys list              # provisioned brk_… API keys
bitrouter cloud keys mint --name laptop --scope "policy:read"
bitrouter cloud billing balance        # credit balance
bitrouter cloud policy list            # account-bound policies
bitrouter cloud byok list              # BYOK provider keys
```

Every typed leaf accepts `--json` for raw response output. Use `bitrouter cloud api <relative-endpoint>` for the rest of the Cloud `/v1/*` API surface, including public provider and usage discovery, settlement receipts, routing presets, OAuth clients, billing ledgers, checkout status, namespace lifecycle, and other account endpoints. See `references/cli.md` for the full subcommand index.

### Call Cloud APIs directly

The same stored credential drives a `gh api`-style raw client; the local daemon is not involved:

```bash
bitrouter cloud api /v1/models
bitrouter cloud api /v1/chat/completions --input request.json
bitrouter cloud api /v1/responses -f model=openai/gpt-5 -F stream=true
```

Use `-X` for the method, repeated `-H` headers, `-f` string fields, `-F` typed/nested fields, and `--input FILE|-` for exact body bytes. `--include`, `--silent`, and `--verbose` control output. Non-TTY/SSE bytes stream unchanged. Endpoints must be relative to the login origin and redirects are never followed.

### Sign out

```bash
bitrouter cloud logout
```

Runs an RFC 7009 best-effort revoke at the AS, then deletes the local credentials file. Idempotent — re-running with no credentials present is a no-op.

## What Cloud does for the user that Local doesn't

- **No provider keys to manage.** One `brk_*` instead of `OPENAI_API_KEY` + `ANTHROPIC_API_KEY` + `GEMINI_API_KEY` + …
- **One bill.** A prepaid account balance with centralized billing instead of reconciling upstream invoices.
- **Managed catalog.** Discover the hosted model catalog with `GET /v1/models`
  and provider metadata with `GET /v1/providers`. Availability and permissions
  are checked for each request.
- **No daemon to keep alive.** No `bitrouter status`, no `~/.bitrouter/`, no log rotation.

## What Local does for the user that Cloud doesn't

- **Gateway ownership.** Run the gateway and keep its configuration and usage
  history on your own host. Remote model providers still receive requests
  routed to them.
- **Custom providers.** Configure Ollama, Azure OpenAI deployments or internal
  endpoints on a self-managed gateway. Hosted BYOK operates within its supported
  provider catalog; it does not accept arbitrary local endpoints.
- **MCP and local agents.** Configure upstream `mcp_servers:` on your gateway.
  BRO runs ACP adapters and workspace tools separately; the gateway does not
  load an `agents:` block from `bitrouter.yaml`.
- **Direct upstream billing.** A self-managed gateway uses your provider accounts.
  Hosted usage and BYOK follow the service's pricing and billing terms.

## Switching between Local and Cloud

Set the base URL and credential for the selected gateway, then choose a model
from that gateway's catalog. A local named router or provider pin is not a
hosted model ID:

```python
# Local
client = OpenAI(base_url="http://localhost:4356/v1", api_key="unused")

# Cloud
client = OpenAI(base_url="https://api.bitrouter.ai/v1", api_key="brk_...")

# both:
client.chat.completions.create(model="openai/gpt-4o", messages=[...])
```

A user can run both side-by-side with different base URLs in different environments.
Self-managed development still needs network access when using remote providers.
