# Hosted inference and credentials

BitRouter Cloud is a hosted inference endpoint at `https://api.bitrouter.ai/v1`.
Standalone OSS `bitrouter` can call it with the native API commands or use it as
an upstream provider for a local gateway. It does not ship Cloud sign-in,
identity, raw API or account-management commands, nor an integrated replacement
Cloud executable. Obtain new credentials outside the OSS executable through
Console API keys. Do not suggest a downstream CLI command.

## Acquire and supply a key

Use the Console's API Keys interface to acquire a key. Keep it in a private
environment or secret manager, not a committed YAML file, shell history or
process argument. Rotate/revoke it outside the OSS executable and update each
client or gateway that uses it.

For direct native inference, supply the hosted endpoint and key in the client
environment:

```sh
export BITROUTER_ENDPOINT=https://api.bitrouter.ai/v1
# Supply BITROUTER_API_KEY securely in this environment.
bitrouter responses create --model openai/gpt-5.6-sol --input 'Hello'
bitrouter messages create --model anthropic/claude-sonnet-4.5 \
  --input 'Hello' --max-tokens 128
bitrouter chat completions create --model openai/gpt-5.6-sol --input 'Hello' --stream
```

Choose model IDs supported by the selected endpoint and account; example IDs
are not an availability guarantee. These three commands use shared
`bitrouter-cli` execution, not the gateway's saved account store. They need no
local daemon, YAML configuration or account state. Explicit `--endpoint` and
`--api-key` flags still take precedence over `BITROUTER_ENDPOINT` and
`BITROUTER_API_KEY`; prefer the environment for the key. See
[native inference](cli.md#native-inference-client) for body and output flags.

Compatible SDKs can use the same external API key: an OpenAI client uses
`https://api.bitrouter.ai/v1`, while an Anthropic client uses
`https://api.bitrouter.ai` (the SDK adds `/v1/messages`). A local router name or
provider pin is not a hosted catalog model ID.

## Use hosted inference through a local gateway

Supply `BITROUTER_API_KEY` in the **gateway process** environment to enable
the built-in hosted `bitrouter` provider in zero-config mode. Alternatively,
configure an env-interpolated credential:

```yaml
providers:
  bitrouter:
    api_key: ${HOSTED_BITROUTER_KEY}
    auto_discover: true
```

The built-in provider supplies the hosted endpoint defaults. Model discovery
determines the usable catalog; a registry entry alone is not proof of hosted
availability. Inspect `bitrouter providers list` and `bitrouter models`.
`bitrouter:<catalog-model-id>` pins a **local** request to the hosted provider;
an unpinned catalog ID lets normal local route selection choose among configured
providers. Direct-provider keys and subscription providers can coexist with it.
Gateway-local `policy`, `requests`, `key` and `tenancy` commands remain available.

## Existing saved account credentials

The gateway still reads `account-credentials.json` from its platform data
directory. The resolution order is:

1. Nonempty `XDG_DATA_HOME`: `$XDG_DATA_HOME/bitrouter/account-credentials.json`.
2. On Windows, nonempty `LOCALAPPDATA`:
   `%LOCALAPPDATA%\bitrouter\data\account-credentials.json`.
3. Otherwise, nonempty `HOME`:
   `$HOME/.local/share/bitrouter/account-credentials.json`.

This includes macOS: without `XDG_DATA_HOME` it uses `~/.local/share/bitrouter`,
not `~/Library/Application Support/bitrouter`. This is separate from gateway
configuration and runtime state under `~/.bitrouter`. Refresh writes preserve
owner-only credential-file permissions (mode 0600 on Unix).

Existing saved API-key and OAuth credentials, including legacy OAuth files,
remain readable. A saved account file can still activate the hosted provider
in zero-config mode without a new login step. For hosted inference, an explicit
nonempty provider target key (from environment or configuration) wins and
bypasses the saved account read and refresh. Without that key, the gateway uses
the saved credential only for its bound origin. OAuth access tokens refresh
near expiry (within 60 seconds); rotated credentials are durably retained before
use, and identity/origin mismatches do not silently fall back to another account.

Account-attributed telemetry remains separate from the inference key. When
enabled, it can resolve and refresh the saved account bearer for an allowed
exporter origin; an inference key does not replace the saved telemetry identity.
The first-party telemetry origin has an explicit mapping to the hosted account
origin. A custom exporter does not gain that credential automatically. Anonymous
attribution does not read the account store; best-effort credential failures
degrade telemetry attribution to anonymous.

If refresh fails, inspect connectivity and the selected origin without printing
tokens. Acquire a new API key outside OSS and supply it through the supported
environment/config path. There is no `providers login/logout bitrouter` alias,
`init --cloud-login`/`init --api-key`, or interactive Cloud sign-in step.
