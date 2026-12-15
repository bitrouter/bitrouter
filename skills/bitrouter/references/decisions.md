# Native Decisions API

`POST http://127.0.0.1:4356/v1/decisions` accepts native evidence and typed
predicate, choice and score questions. It returns native answers, including
refusals, with provider-reported usage. Choose a model whose provider metadata
explicitly lists `decisions`; discovery or generic OpenAI compatibility alone
does not establish support.

Use the API-key `openai` provider with `OPENAI_API_KEY` for the upstream hop.
ChatGPT subscription authentication through `openai-codex` does not advertise
Decisions. With `server.skip_auth: false`, authenticate to the local gateway
using the usual BitRouter virtual key; upstream OpenAI credentials and downstream
BitRouter credentials serve different hops.

```bash
curl http://127.0.0.1:4356/v1/decisions \
  -H "Authorization: Bearer $BITROUTER_VIRTUAL_KEY" \
  -H 'Content-Type: application/json' \
  -d '{
    "model": "<configured-decisions-model>",
    "input": "The submitted change includes a failing regression test.",
    "questions": [{
      "type": "predicate", "name": "has_regression_test",
      "instructions": "Does the evidence describe a regression test?"
    }]
  }'
```

The placeholder selects an explicitly configured native target. There is no new
CLI command, listen port or default model. The `bitrouter route` preview continues to
describe generation routing; confirm the actual native hop in settled requests.

Native input supports text or ordered conversation history: user, developer,
system and assistant messages, function/custom tool calls and matching outputs.
User messages accept text, images and `input_json`; developer/system messages
accept input text, assistant messages output text/refusals, and tool outputs
text/images. Calls and outputs are evidence, never executed by Decisions.

Images may be base64 data URLs or HTTP(S) URLs, passed to the upstream provider
without a local fetch. Instructions accept text or text/image/JSON parts. JSON
parts contain an object or an array of objects, bounded to 32 container levels,
10,000 values and 256 KiB compact JSON. A request has 1–400 questions and at most
128 images across evidence and questions. Choices have 2–255 distinct typed
values; score rubrics have 2–10 levels. The HTTP body ceiling remains 16 MiB.
JSON numbers retain arbitrary precision through forwarding and textual checks.
For SDK callers, decode raw JSON into `DecisionRequest` or build
`bitrouter_ai::decisions::json::JsonData::from_json` directly. Do not first parse
precise evidence into ordinary `serde_json::Value`, which may already round it.
Empty response extension maps do not count toward the additive-field budget.
Native usage counters outside 0–2,147,483,647 are unknown, not billing evidence.

`prompt_cache_key`, `prompt_cache_options` (`mode: implicit|explicit`, `ttl: 30m`)
and explicit `prompt_cache_breakpoint` markers on shared text/images are forwarded.
Question parts cannot mark cache boundaries. Cache controls, `safety_identifier`
and image URLs are excluded from request-check text; JSON, historical tool
content and assistant evidence are included. Questions retain order and typed
values, including boolean choices. Streaming, files/audio, server-managed
continuation and generation tool-execution options remain unsupported.

System One is no longer supported. The internal Policy classifier also uses
Decisions, not a second wire; see [model-only routing](adaptive-routing.md) for
configuration and migration.

The router filters by operation before selecting a wire. Generation uses the
existing generation protocols; Decisions requires an explicitly advertised
Decisions target. A provider pin cannot bypass this check. Generation's outbound
preference remains the inbound protocol when supported, otherwise the first
compatible configured protocol.

## Independent tariffs and cost evidence

Runtime models accept `pricing_by_protocol`; each entry is a complete independent
tariff, expressed in micro-USD per token like ordinary `pricing`. For example,
this synthetic provider configuration sets a global input rate of $0.10 per
million tokens. Replace its endpoint and model with a verified native target:

```yaml
providers:
  native-example:
    api_base: https://api.openai.com/v1
    api_key: ${NATIVE_API_KEY}
    api_protocol: [{ "*": decisions }]
    models:
      - id: native-test
        api_protocol: [decisions]
        pricing_by_protocol:
          decisions:
            endpoint_profile: openai_global
            input_micro_usd_per_token: 0.10
            cache_read_micro_usd_per_token: 0
            cache_write_micro_usd_per_token: 0
            output_micro_usd_per_token: 0
```

Exact protocol tariffs win. Generation can fall back to ordinary `pricing`;
Decisions requires its own entry. Missing override buckets stay missing. Rates
and context tiers are captured after all route mutations and shared by metering,
evaluation and stream usage selection. Changing tariffs, configured endpoint
profiles or `server.require_known_pricing` requires a daemon restart.

`server.require_known_pricing` defaults to `false`. Setting it to `true` rejects
routes without guaranteed price coverage before dispatch. Decisions is currently
rejected under that requirement because upstream cache billing is unverified.
Ordinary spend/rate/auth policy checks still apply when this option is false.

For Decisions, nonzero cache-read or cache-write counters retain their raw and
canonical usage but make the estimated cost unavailable. A zero-cache response
may be priced from its independent tariff. Regional processing requires a
matching configured endpoint and tariff; a cross-profile endpoint override makes
cost unavailable. No premium is inferred for custom endpoints.

`bitrouter requests` and usage exports retain frozen protocol/profile/tariff evidence.
Unavailable costs remain unknown. A completed malformed native response fails
delivery, retains usable usage, settles once and cannot retry. Pre-completion
transport/status fallback follows the existing policy. Old rows without frozen
protocol evidence retain their legacy status.

Published tariffs may declare `endpoint_profile: openai_global`, `openai_us`, or
`openai_europe`. Such prices keep their declared processing scope when you change
`api_base` or `protocol_endpoints`; inherited global catalog prices become
unavailable on a regional host. Provide that region's complete native tariff and
matching profile explicitly. An omitted profile binds custom/legacy tariffs to
the configured endpoint. This metadata change also requires restart.
