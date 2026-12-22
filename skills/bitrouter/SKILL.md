---
name: bitrouter
description: >
  Use when installing, configuring, running, or troubleshooting BitRouter from
  its CLI — a self-hosted LLM proxy on 127.0.0.1:4356 routing OpenAI- or
  Anthropic-shaped traffic to any provider, via a coding-agent subscription,
  hosted BitRouter, or your own keys. Covers gateway setup, provider
  credentials, native API calls, MCP configuration, multi-agent Responses, configured teams, experimental local ACP, local workspace tools,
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

## Run an agent task

Use `POST /v1/responses` with `multi_agent.enabled: true` and `OpenAI-Beta: responses_multi_agent=v1`. The server owns one agent lifecycle and collaboration actions. Return only client `function_call_output` items; never execute `multi_agent_call` items yourself. Continue retained state with `previous_response_id`.
Server-hosted local/MCP/web tools share the scheduler with collaboration. Client function tools run in the application; native provider tools run at the provider. Defaults allow four model calls and 16 safe hosted tools concurrently; exclusive effects serialize. WebSocket is deferred, as is compaction (#1153).
Keep the beta header on every continuation. Native `store: false` requires complete supported public input/output history, original attribution/IDs and genuine encrypted agent messages. Repeat `multi_agent.enabled`, model and current tools. The old `enc_br_` whole-Run checkpoint is rejected. A stored parent cannot continue with `store:false`. Public history creates a new Run under current budgets. Stored mode retains task limits and intent. Hosted-tool timeouts require reconciliation.

Select a preconfigured team with `bitrouter.team`. `model` remains Root's actual model and members use server-configured models. A named-team `spawn_agent` selects an admitted `agent` definition and names its instance with `task_name`. Never supply model, harness, command or environment overrides. Stored continuation inherits its team binding and stops on configuration drift or revoked grants.

Experimental local ACP is off by default. It supports only the reviewed `@agentclientprotocol/codex-acp` 2.17.0 with ACP v2 and requires explicit caller/executable/workspace grants, exact model mapping and `allow_unmetered_inference:true`. Any team containing ACP requires storage. Sessions last at most one Response. Adapter inference is unmetered, usage unknown, and keys with policy/spend/rate constraints or tenant routes are rejected. Local processes retain host operating-system privileges. Read [team and ACP setup](references/orchestration.md) before configuring it.

Configure deployment-local tools with an absolute `orchestrator.local_tools.workspace`. Reads are the default; writing and sandboxed shell require separate explicit configuration grants. Tools run on the server host. No workspace path supplied by a model grants access.

See [orchestration setup and continuation](references/orchestration.md) and the [full guide](../../docs/orchestration.md). The private local-tool worker and ACP MCP relay are service IPC. Public callers use Responses.
