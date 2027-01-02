# Providers and configuration

Keep provider credentials in the service environment, or save them with
`bitrouter providers login`. `bitrouter models` is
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

To save a key instead, pass it on standard input and restart a running gateway:

```sh
printf %s "$KEY" | bitrouter providers login openai --key-stdin
```

The provider is enabled without editing the configuration. A saved key takes
precedence over the environment variable; `providers logout` removes it.

These are examples, not a frozen full catalog. An environment credential only
enables an API-key provider when its endpoint is usable. Subscriptions use
provider-specific login and account handling, not interchangeable API keys.
See the [provider reference](../skills/bitrouter/references/providers.md).

## Retired upstream

The built-in `bitrouter` provider has been retired. Remove its entry from
`providers`, configure a supported upstream with its own credential and
replace any selectors pinned to the old provider. Check the result with
`bitrouter providers list` and `bitrouter models`. Named routers such as
`bitrouter/auto` keep their existing meaning.

A key-only `providers.bitrouter` entry that relied on the built-in address
now fails validation. To keep this local name, specify a different endpoint.
Neither a saved BitRouter account nor `BITROUTER_API_KEY` enables the retired
upstream. Existing account files stay in place. Native client
commands still accept `BITROUTER_ENDPOINT` and `BITROUTER_API_KEY` for the
gateway you select.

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

BitRouter follows the [Registry v1 catalog](https://raw.githubusercontent.com/bitrouter/bitrouter/registry-v1/dist/registry/v1/registry.json).
Beta and stable updates share this URL. If you set a custom URL containing a
beta revision, switch it to the major URL to keep receiving updates or use an
immutable Git commit URL to pin content. A compatible update preserves unknown
optional data. When a required feature or version is unsupported, BitRouter
keeps its last valid same-source document and reports the problem.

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

For vLLM or SGLang, add
`compatibility: { chat_completions: { continuous_usage_stats: true } }` to the
model. The server then reports usage on every streamed chunk, so interrupted or
cancelled streams keep the counts reached so far.

DeepSeek refuses tool calls that come back without reasoning, for example after a
conversation moves to it from another model, or when a client continues a
Responses conversation. Add
`compatibility: { chat_completions: { reasoning_placeholder: true } }` to the
model, and the gateway sends blank reasoning with those calls. Use `messages` or
`responses` instead for a model reached through that protocol.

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
