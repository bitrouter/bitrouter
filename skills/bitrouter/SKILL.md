---
name: bitrouter
description: >
  Use when installing, configuring, running, or troubleshooting BitRouter from
  its CLI — a self-hosted LLM proxy on 127.0.0.1:4356 routing OpenAI- or
  Anthropic-shaped traffic to any provider, via a coding-agent subscription,
  hosted BitRouter, or your own keys. Covers gateway setup, provider
  credentials, native API calls, MCP configuration, stateful multi-agent Responses, local workspace tools,
  routing, and local spend. Cloud sign-in and account management are not shipped.
  Trigger on bitrouter.yaml, port 4356, brk_ keys, "replace litellm", or
  pointing a coding agent at a proxy.
license: Apache-2.0
metadata:
  author: BitRouterAI
  tags: [llm, proxy, routing, cli, ai-gateway, claude-code, codex]
---

# BitRouter

Use `bitrouter` to manage the service or call its native APIs. Agent orchestration runs inside the same service; BRO is retired. Use `bitrouter build-info` to identify the installation and `bitrouter update` to update it. Restart manually after updating. See [release channels and updates](references/updating.md).

## Configure the gateway

1. In a source checkout install the service with `cargo install --locked --path apps/bitrouter`. The minimal service uses `--no-default-features`. Use the release installer or archive for the service package when available.
2. Set provider credentials in the service environment. Examples include `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, `OPENROUTER_API_KEY`, and `OPENCODE_ZEN_API_KEY`. For hosted BitRouter obtain a Console API key outside this executable and supply `BITROUTER_API_KEY` or env-interpolated `providers.bitrouter.api_key`; existing saved credentials remain supported. See [hosted credentials](references/cloud-setup.md). Use `bitrouter providers list` to see the actual configuration.
3. Run `bitrouter serve` directly for zero-config setup, including hosted `BITROUTER_API_KEY`. For a file-based setup, run `bitrouter init --yes --use-detected --after exit` to scaffold a configuration; add an explicit hosted provider entry as shown in [hosted credentials](references/cloud-setup.md#use-hosted-inference-through-a-local-gateway) when needed. Select a file with `bitrouter serve --config PATH`. The default address is `127.0.0.1:4356`.
4. For authenticated access mint a tenant-scoped virtual key or use the operator's existing client credentials. Configure an explicit authentication policy before exposing a listener outside loopback.
5. Point a compatible model client at `http://127.0.0.1:4356/v1`. Use `bitrouter/auto` after configuring an `auto` router and Policy, or select a permitted model from `bitrouter models`.

Use `bitrouter policy` for routing-policy source and publication. Use `bitrouter access-policy` for access control. An evaluator may submit outcomes and freeze evidence through the SDK. Activation of a new tenant revision requires an authorized, explicit operation. See [remote administration](references/remote-administration.md) and [provider setup](references/providers.md).

OSS has no `cloud` or root `login`/`logout`/`whoami`/`api` commands, no hosted `providers login/logout bitrouter` aliases, and no `init --cloud-login`/`init --api-key` or interactive Cloud sign-in step. General upstream-provider login/logout and gateway-local policy, requests, keys and tenancy commands remain. Do not invent a downstream replacement command.

Only custom hosts can register [native request checks](references/request-checks.md). The official binary does not ship a regex checker.

## Call a gateway API

Set `BITROUTER_ENDPOINT` and `BITROUTER_API_KEY` for the selected gateway. For hosted inference use `https://api.bitrouter.ai/v1` and a Console API key. The endpoint defaults to `http://127.0.0.1:4356`; an unavailable target fails without starting a daemon or falling back. Calls require no local gateway config or saved account credentials and do not read them.

```sh
bitrouter responses create --model provider/model --input 'Hello'
bitrouter messages create --model provider/model --input 'Hello' --max-tokens 128
bitrouter chat completions create --model provider/model --input 'Hello' --stream
```

Use `--body FILE|-` for a complete native JSON request, without construction flags. Streaming defaults to JSONL; `--output raw` emits text only. Always check exit status: partial text is not success. Use `--endpoint`, not Control `--context`; use `--output`, not administration `--json`/`--human`. See [native inference](references/cli.md#native-inference-client).

## Run a stateful agent task

Use `POST /v1/responses` with `multi_agent.enabled: true` and `OpenAI-Beta: responses_multi_agent=v1`. The server owns one agent lifecycle and collaboration actions. Return only client `function_call_output` items; never execute `multi_agent_call` items yourself. Continue retained state with `previous_response_id`.
Server-hosted local/MCP/web tools share the scheduler with collaboration. Client function tools run in the application; native provider tools run at the provider. Defaults allow four model calls and 16 safe hosted tools concurrently; exclusive effects serialize. WebSocket is deferred.
Multi-agent enables per-agent automatic compaction; single conversations opt in with `context_management`. A final `compaction_trigger` finishes after compaction. `POST /v1/responses/compact` returns a complete single-conversation window; replay the entire window. BitRouter generates summaries internally, without a client-executable compaction tool. Generic summaries require static native Responses, `input_token_counting: responses` and verified context/output limits. Qualified Anthropic Messages models instead opt into `input_token_counting: messages` and `compaction_backend: anthropic_on_demand` or `anthropic_threshold`; counting is estimated, thinking is disabled, and the initial native profile supports text/client functions. Forced operations, thresholds below 50,000 and signed-memory continuations use on-demand. Native state requires a v3 reader. Compaction-aware task/summary steps pin one target with no hidden inference retries. Compaction-only omitted `store` means false and adds no local tools. See [compaction and replay](../../docs/orchestration.md#context-compaction).
Keep the beta header on stored and opaque continuations, even when `multi_agent` is inherited. For `store: false`, replay the complete output including the encrypted checkpoint before new tool results. Hosted-tool timeouts require reconciliation; do not resubmit an uncertain effect.

Configure deployment-local tools with an absolute `orchestrator.local_tools.workspace`. Reads are the default; writing and sandboxed shell require separate explicit configuration grants. Tools run on the server host. No workspace path supplied by a model grants access.

See [stateful orchestration](../../docs/orchestration.md) for HTTP/SSE, incremental streaming, persistence, limits and recovery. The private `--internal-local-tool` worker entry is service IPC, not an agent-facing CLI command.
