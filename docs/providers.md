# Providers and configuration

Keep provider credentials in the service environment. `bitrouter models` is
authoritative for selectors available to the running instance.

## Catalog providers

Common provider IDs and credential variables include:

| Provider | Environment variable |
| --- | --- |
| `openai` | `OPENAI_API_KEY` |
| `anthropic` | `ANTHROPIC_API_KEY` |
| `google` | `GEMINI_API_KEY` |
| `openrouter` | `OPENROUTER_API_KEY` |
| `opencode-zen`, `opencode-go` | `OPENCODE_ZEN_API_KEY` |

These are examples, not a frozen full catalog. An environment credential only
enables an API-key provider when its endpoint is usable. Subscriptions use
provider-specific login and account handling, not interchangeable API keys.
See the [provider reference](../skills/bitrouter/references/providers.md).

## Hosted BitRouter credentials

The hosted `bitrouter` provider remains supported. Obtain new API keys outside
the OSS executable and supply `BITROUTER_API_KEY`, or use
`api_key: "${BITROUTER_API_KEY}"` in the provider configuration. A nonempty
configured key takes precedence over saved account credentials.

Existing saved hosted credentials remain readable, with origin-confined OAuth
refresh and zero-config activation. `init --reset` leaves that account file
untouched. The OSS executable does not ship `bitrouter cloud`,
`providers login/logout bitrouter`, or Cloud credential-acquisition flags in
`init`; general upstream-provider and local gateway administration remain.
See the [hosted credential reference](../skills/bitrouter/references/cloud-setup.md)
for paths, precedence and telemetry behavior.

Native client commands separately accept `--endpoint` / `BITROUTER_ENDPOINT`
and `--api-key` / `BITROUTER_API_KEY`; they do not use the saved account as a
credential fallback or start a daemon. For hosted inference, select
`https://api.bitrouter.ai/v1` and a model ID from its catalog.

## Configuration file

A minimal loopback-only configuration can enable catalog providers:

```yaml
inherit_defaults: true
server:
  listen: "127.0.0.1:4356"
  skip_auth: true
providers:
  openai: {}
  anthropic: {}
```

The empty provider entries inherit endpoint and protocol metadata from the
registry. They do not supply credentials or guarantee model access.

Run an explicitly selected configuration with:

```sh
bitrouter serve --config bitrouter.yaml
```

The [generated schema](../dist/schema/bitrouter.config.schema.json) is the field
catalog. The [configuration specification](../specs/protocol/configuration/README.md)
owns the contract; do not infer runtime activation rules from schema alone.

## Custom and local endpoints

For a local OpenAI-compatible server:

```yaml
providers:
  local:
    api_base: "http://127.0.0.1:11434/v1"
    api_protocol: [{ "*": chat_completions }]
    models:
      - { id: "my-local-model" }
```

Replace `my-local-model` with an actual model installed on that server.
For an authenticated upstream, add `api_key: "${LOCAL_MODEL_API_KEY}"` and set
that variable on the gateway host. Use `auto_discover: true` instead of an
explicit model inventory when the server supports compatible model discovery.

`api_protocol` chooses an implemented adapter; a URL or protocol label does not
implement an arbitrary new wire format.

## Inspect and apply changes

```sh
bitrouter providers list
bitrouter models
bitrouter status
```

Provider activation is configuration evidence, not a connectivity probe.
`bitrouter providers check` probes a provider's model endpoint; it does not run
an inference request. Inspect its help for the required provider argument.

Saving YAML does not modify a live instance. See
[operations](operations.md#configuration-activation) for reload/restart behavior.
