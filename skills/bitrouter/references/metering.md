# Cache-aware metering

BitRouter records provider usage in four non-overlapping billing buckets:

- uncached input tokens
- cache-read input tokens
- cache-write input tokens, split by lifetime when Messages reports it
- output tokens, with reasoning tokens retained as a separate output subtype

The recorded charge is computed only when every non-zero bucket has a known
rate. A missing rate is different from an explicit zero price: missing data
produces `charge_status: unknown`, never a fabricated zero-dollar charge.

## Configure prices

Hand-written provider models use micro-USD per token:

```yaml
providers:
  custom:
    api_base: https://provider.example/v1
    api_key: ${CUSTOM_API_KEY}
    api_protocol: [{ "*": messages }]
    models:
      - id: example-model
        pricing:
          input_micro_usd_per_token: 1.0
          cache_read_micro_usd_per_token: 0.1
          cache_write_micro_usd_per_token: 1.25
          cache_write_1h_micro_usd_per_token: 2.0
          output_micro_usd_per_token: 6.0
          context_tiers:
            - above_input_tokens: 128000
              input_micro_usd_per_token: 2.0
              cache_read_micro_usd_per_token: 0.2
              cache_write_micro_usd_per_token: 2.5
              cache_write_1h_micro_usd_per_token: 4.0
              output_micro_usd_per_token: 9.0
```

Use `cache_write_micro_usd_per_token` for five-minute writes and for responses
that report only an aggregate. For a Messages response with
[`usage.cache_creation`](https://platform.claude.com/docs/en/build-with-claude/prompt-caching),
check that the five-minute and one-hour counts sum to
`cache_creation_input_tokens`. The one-hour subset uses its own rate. If that
subset is positive and its rate is missing, the charge is unknown. Do not
infer the split from the request's cache settings.

An omitted context-tier rate inherits the base rate. Registry models use the
registry's per-million-token `input_tokens.no_cache`, `cache_read`,
`cache_write`, optional `cache_write_1h`, and `output_tokens.text` fields.
Registry v1 amounts stay exact
decimal rationals through calculation; evidence retains numerator/denominator
and scope, while integer micro-USD is a rounded operational estimate. Rates
are frozen with the selected protocol, operation and endpoint. Unknown tariff
kinds, meters, eligibility, usage origins or unproven retry totals produce
unavailable pricing rather than a zero or a price borrowed from another wire.

## What is persisted

Each new metering row retains:

- the provider's raw usage object
- usage origin (`provider_reported`, `estimated`, or `unknown`)
- normalized uncached/cache-read/cache-write/output/reasoning buckets
- effective rates and whether they came from config or an explicit override
- a deterministic SHA-256 pricing version
- charge status, final charge, and any unknown reason


## Inspect request usage

Use `bitrouter requests` to inspect settled gateway rows and available
charge evidence. Filter by time, model or provider. On an authorized
tenant service, retrieve execution receipts with the SDK. Keep missing usage
and uncertain charges explicit when joining results. See [Eval workflow](workflow-optimization.md)
for submitting evidence against a pinned configuration.

## Chat streaming usage

Set `server.chat_stream_usage.capture` to `force` (default) to request usage
from compatible Chat providers, or `passthrough` to preserve the caller's
`stream_options.include_usage` preference. Providers that do not support
stream options receive none.

Set `server.chat_stream_usage.exposure` to `always` (default), `respect_client`
(only when requested), or `suppress` (no usage-only chunk). Restart the
gateway after editing these settings. For client compatibility with internal
accounting, use `force` and `respect_client` together. No setting can recover
missing provider counts after an interruption. For vLLM and SGLang targets,
[`continuous_usage_stats`](providers.md) reports counts while streaming.
