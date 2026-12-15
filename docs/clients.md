# Connect OpenAI and Anthropic clients

Start the gateway using the [Quickstart](quickstart.md), then use a model
selector from `bitrouter models`. The client protocol and upstream provider
protocol need not be the same: BitRouter adapts supported cross-protocol
requests. This is not a promise that every provider-specific feature translates.

| API | Endpoint | SDK base URL |
| --- | --- | --- |
| OpenAI Chat Completions | `/v1/chat/completions` | `http://127.0.0.1:4356/v1` |
| OpenAI Responses | `/v1/responses` | `http://127.0.0.1:4356/v1` |
| OpenAI Decisions | `/v1/decisions` | `http://127.0.0.1:4356/v1` |
| Anthropic Messages | `/v1/messages` | `http://127.0.0.1:4356` |

The Anthropic SDK appends `/v1/messages` itself. Do not append `/v1` to its
base URL. OpenAI clients generally expect the `/v1` suffix.

For a caller-assigned execution ID and durable receipt, submit the original
native request with `PUT /v1beta/executions/{id}`. If you have already chosen
a deployment, pass its immutable reference as the only entry in
`routing.targets`. Core checks compatibility on that submission and presents
the output in the caller's protocol. See the [Executions contract](../specs/protocol/executions/README.md).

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

## Existing client and harness configuration

See the [OpenAI migration reference](../skills/bitrouter/references/migrate-from-openai-compatible.md)
and [Anthropic migration reference](../skills/bitrouter/references/migrate-from-anthropic-compatible.md)
for SDK details. For coding agents, use the
[integration reference](reference.md#coding-agent-integrations) and verify that
the selected client supports the model and protocol you intend to use.
