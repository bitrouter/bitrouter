# BitRouter

[![Build status](https://github.com/bitrouter/bitrouter/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/bitrouter/bitrouter/actions)
[![Crates.io](https://img.shields.io/crates/v/bitrouter)](https://crates.io/crates/bitrouter)
[![License: Apache-2.0](https://img.shields.io/badge/License-Apache_2.0-blue.svg)](LICENSE)
[![Docs](https://img.shields.io/badge/Docs-GitHub-green)](docs/README.md)

**OpenAI- and Anthropic-compatible inference gateway & router.**

Run one gateway for your models and providers. Connect existing clients through
OpenAI Chat Completions, Responses, or Anthropic Messages, with cross-protocol
routing, provider fallback, and inspectable routing policies.

An open-source project by [BitRouter Labs](https://bitrouter.ai).
Read the [user guides](docs/README.md) on GitHub.

## Quickstart

### 1. Install the CLI

Get the standalone **`bitrouter` service** from
[GitHub Releases](https://github.com/bitrouter/bitrouter/releases).
Use the selected release's shell installer on macOS/Linux, PowerShell installer
on Windows, or a matching platform archive. Add the installed executable's
directory to your `PATH` if needed, then verify the installation:

```sh
bitrouter --version
bitrouter build-info
```

Choose a release that includes the standalone service assets. Older releases
may provide `bitrouter` as an alias for `bro`; that is not the gateway described
here. If a release has no service assets yet, use the [source build](#development).

Official service builds support Apple Silicon macOS, ARM64 and x86-64 GNU/Linux,
and x86-64 Windows. See [installation receipts and updates](skills/bitrouter/references/updating.md)
for package ownership and updates.

### 2. Configure and start the gateway

On the machine that will hold your provider credentials, set at least one
provider API key. For example, replace the placeholder below with your OpenAI
key in your shell, not in a configuration file:

```sh
export OPENAI_API_KEY='your-provider-api-key'
bitrouter init --yes --use-detected --after exit
bitrouter serve
```

You can use `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`, or another supported
[provider credential](skills/bitrouter/references/providers.md) instead.
Initialization saves the configuration; `serve` starts the gateway in the
foreground at `127.0.0.1:4356`.

For a fresh local setup, the generated configuration skips client authentication.
Keep it on loopback. Configure an explicit authentication policy before exposing
the gateway to another machine, and keep provider credentials on the gateway host.

### 3. Send your first request

Leave the gateway running and open another terminal:

```sh
bitrouter models
```

Copy a routable selector from the output, replace `REPLACE_WITH_A_MODEL_SELECTOR`,
and send an OpenAI-compatible Chat Completions request:

```sh
MODEL='REPLACE_WITH_A_MODEL_SELECTOR'
curl --fail-with-body http://127.0.0.1:4356/v1/chat/completions \
  -H 'Content-Type: application/json' \
  --data @- <<JSON
{
  "model": "$MODEL",
  "messages": [{"role": "user", "content": "Say hello in one sentence."}]
}
JSON
```

A successful response contains the model's reply in `choices[0].message.content`.
This uses the local setup above; an authenticated gateway also requires an
authorized client credential.

### Set up with your coding agent

Prefer agent-assisted setup? Install the existing `/bitrouter` Agent Skill:

```sh
npx skills add bitrouter/bitrouter
```

Ask your coding agent to install the standalone gateway, configure a provider,
start it, and verify a request. The [skill](skills/bitrouter/SKILL.md) covers the
same CLI workflow, client migration, and troubleshooting.

## Why BitRouter

- **OpenAI and Anthropic compatibility** — expose Chat Completions, Responses,
  and Messages through one gateway for existing SDKs, agents, and tools.
- **Cross-protocol routing** — route supported requests between client and
  provider protocols without changing client libraries.
- **Provider fallback** — order eligible providers by configured priority and
  fall back on retryable failures.
- **Inspectable routing policies** — keep policy source in files you own,
  review diffs, and explicitly publish changes rather than silently activating
  evaluation results.

## Connect your clients

Point your client at the local gateway and use a model selector from
`bitrouter models`. SDK base URLs differ:

| Client API | Endpoint | SDK base URL |
| --- | --- | --- |
| OpenAI Chat Completions | `/v1/chat/completions` | `http://127.0.0.1:4356/v1` |
| OpenAI Responses | `/v1/responses` | `http://127.0.0.1:4356/v1` |
| Anthropic Messages | `/v1/messages` | `http://127.0.0.1:4356` |

The Anthropic SDK appends `/v1/messages` itself; do not add `/v1` to its base URL.
For the fresh local setup, SDKs that require an API key can use `unused`.
For an authenticated gateway, supply its client credential instead, not an
upstream provider key.

See [client setup](docs/clients.md) for request examples and links to
client-specific migration references.

### Native CLI requests

Call an already running gateway using the same executable. Replace the model
placeholder with a selector from `bitrouter models`:

```sh
export BITROUTER_ENDPOINT=http://127.0.0.1:4356
# Set BITROUTER_API_KEY to the gateway client credential when required.
MODEL='REPLACE_WITH_A_MODEL_SELECTOR'
bitrouter responses create --model "$MODEL" --input 'Hello'
bitrouter messages create --model "$MODEL" --input 'Hello' --max-tokens 128
bitrouter chat completions create --model "$MODEL" --input 'Hello' --stream
```

These commands use the shared `bitrouter-cli` library. They need no local
gateway configuration, saved account credentials or daemon. For hosted inference,
set `BITROUTER_ENDPOINT=https://api.bitrouter.ai/v1` and supply a Console API key
through `BITROUTER_API_KEY`. Explicit `--endpoint` and `--api-key` flags remain
available. JSON is the default;
streaming emits JSONL. See [native inference inputs and output](skills/bitrouter/references/cli.md#native-inference-client)
for full JSON bodies, text output and explicit endpoint selection.

## Models & providers

Select a model from the catalog and let BitRouter resolve its eligible providers,
or explicitly pin a provider. `bitrouter models` lists the selectors available to
your configuration, including provider-pinned selectors for subscription logins.

File-configured provider cascades use configured provider priority and can fall
back on retryable failures. Their cost and latency sort options use that same
deterministic priority order. The opt-in [tenant routing runtime](specs/behavior/tenancy/tenant-routing.md)
instead supports technical cost weights and observed latency/throughput ordering
within its retained authorized candidates.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://raw.githubusercontent.com/bitrouter/bitrouter/charts/dist/charts/registry-by-lab-dark.svg" />
    <source media="(prefers-color-scheme: light)" srcset="https://raw.githubusercontent.com/bitrouter/bitrouter/charts/dist/charts/registry-by-lab.svg" />
    <img alt="BitRouter model catalog grouped by lab; bar length is the number of providers routing each model" src="https://raw.githubusercontent.com/bitrouter/bitrouter/charts/dist/charts/registry-by-lab.svg" />
  </picture>
</p>

Bring your own provider keys or use supported subscription sign-ins. See
[provider setup](skills/bitrouter/references/providers.md) for credential options.
Metered Gemini uses Google's OpenAI-compatible Chat endpoint.

The hosted `bitrouter` provider retains existing saved credentials, OAuth refresh
and zero-config discovery. New keys are acquired outside the OSS executable;
Cloud sign-in and account management are not shipped. See
[hosted credentials](docs/providers.md#hosted-bitrouter-credentials).

The chart is generated from [`dist/registry/`](dist/registry) on catalog changes;
bar length is the number of providers serving a model. Full catalog source is
in [`registry/`](registry).

## Routing

Start with an explicit model selector, then add a named router when you want
policy-based model selection. `bitrouter/auto` addresses a router named `auto`;
it is not a built-in route that works without configuration.

Use the [routing guide](skills/bitrouter/references/adaptive-routing.md) to create
the router and policy, inspect the saved source, and explicitly load it into the
running gateway before sending requests. `bitrouter route` previews route
configuration; it does not execute a dynamic policy decision.

An evaluator can submit outcome evidence through the SDK. Publishing and
activating a policy revision remains an explicit operator action. See
[evaluation and policy updates](skills/bitrouter/references/workflow-optimization.md).

## Benchmarks

On **Terminal-Bench 2.1**, BitRouter cut API cost by **40.9%** while achieving nearly the same reward as using `gpt-5.6-sol` alone.

| Configuration | Reward | Cost / trial | Cost savings |
| --- | ---: | ---: | ---: |
| `gpt-5.6-sol` only | **81.56%** | $0.830 | — |
| **BitRouter** | **81.25%** | **$0.490** | **40.9%** |
| Random model mix | 76.50% | $0.553 | 33.4% |

BitRouter dynamically routed between **GPT-5.6, Kimi K3, and DeepSeek V4 Flash**, retaining nearly all of GPT-5.6’s task performance while substantially reducing model cost.

The random baseline used the same model mix, showing that the savings come from **routing decisions—not simply using cheaper models**.

Results use the strict 80-task common-valid set and frozen API prices. This is a research benchmark, not an official Terminal-Bench submission.

The [frozen study dataset](https://huggingface.co/datasets/BitRouterAI/benchmarks/tree/a9ea4fe7a120a4ab1d2b3af99c665ef3f815ad00/terminal-bench-2.1/router-random-study) contains the evaluation protocol, results and limitations.

## Optional integrations

- **Server tools** — configure upstream MCP servers through `bitrouter mcp`.
  Tools run only on routes configured to expose them.
- **BRO** — a separate local harness for workspace tools, headless tasks,
  local agent delegation, thread history, and supported external ACP adapters.
  It connects with a gateway endpoint and client credential; it is not required
  to use the inference gateway. See the [gateway and BRO command reference](skills/bitrouter/references/cli.md).

## Development

To build the gateway from a checkout of this revision:

```sh
cargo install --locked --path apps/bitrouter
```

The optional BRO harness is built separately with
`cargo install --locked --path apps/bro`.

- [Specifications](specs/README.md) — protocol, behavior and repository rules
- [Development guide](DEVELOPMENT.md) — workspace architecture and source map
- [User guides](docs/README.md) — GitHub-only OSS documentation
- [`CONTRIBUTING.md`](CONTRIBUTING.md) — contribution workflow, issue reporting, and provider updates
- [`CLAUDE.md`](CLAUDE.md) — guidance for AI coding agents working in this repository
- [`skills/`](skills) — the `/bitrouter` Agent Skill (source of truth)

## License

Licensed under the [Apache License 2.0](LICENSE).
