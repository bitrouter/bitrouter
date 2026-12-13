# Connect OpenAI and Anthropic clients

Start the gateway using the [Quickstart](quickstart.md), then use a model
selector from `bitrouter models`. The client protocol and upstream provider
protocol need not be the same: BitRouter adapts supported cross-protocol
requests. This is not a promise that every provider-specific feature translates.

| API | Endpoint | SDK base URL |
| --- | --- | --- |
| OpenAI Chat Completions | `/v1/chat/completions` | `http://127.0.0.1:4356/v1` |
| OpenAI Responses | `/v1/responses` | `http://127.0.0.1:4356/v1` |
| Anthropic Messages | `/v1/messages` | `http://127.0.0.1:4356` |

The Anthropic SDK appends `/v1/messages` itself. Do not append `/v1` to its
base URL. OpenAI clients generally expect the `/v1` suffix.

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

### Native extension fidelity is not background task support

The [embedded Responses codec](../crates/bitrouter-protocol/README.md#native-responses-extensions)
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

Messages requires an output token limit and returns native content blocks.

## Existing client and harness configuration

See the [OpenAI migration reference](../skills/bitrouter/references/migrate-from-openai-compatible.md)
and [Anthropic migration reference](../skills/bitrouter/references/migrate-from-anthropic-compatible.md)
for SDK details. For coding agents, use the
[integration reference](reference.md#coding-agent-integrations) and verify that
the selected client supports the model and protocol you intend to use.
