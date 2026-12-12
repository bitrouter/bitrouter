# Quickstart

Start with a fresh local configuration and a
[standalone gateway installation](installation.md). The examples below use a
POSIX shell and `curl`; they do not install BRO or require a Cloud account.
Requests to a real provider may incur that provider's inference charges.

## Configure and start

Set a provider credential in the gateway's environment. Replace the placeholder
in your shell; never commit the actual key:

```sh
export OPENAI_API_KEY='your-provider-api-key'
bitrouter init --yes --use-detected --after exit
bitrouter serve
```

`ANTHROPIC_API_KEY` or `GEMINI_API_KEY` can be used instead. See
[providers](providers.md) for other credential and endpoint options.

`init` saves configuration; it does not activate a running service. `serve`
runs in the foreground. The fresh starter configuration listens at
`127.0.0.1:4356` and skips client authentication. Leave it on loopback; do not
expose this unauthenticated setup to a network. Existing configurations are not
reset by this example and may require an authorized client credential.

## First request

Leave the gateway running and open another terminal:

```sh
bitrouter providers list
bitrouter models
```

Copy a selector shown by `bitrouter models` into `MODEL` below. This avoids
assuming your credentials can access a particular model:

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

The response's `choices[0].message.content` contains the model's reply. Provider
credentials stay on the gateway host; a remote client uses a gateway client
credential, not your upstream provider key.

## Agent-assisted setup

```sh
npx skills add bitrouter/bitrouter
```

Ask your coding agent to install the standalone service, configure a provider,
start the gateway and verify one request. The
[shipped skill](../skills/bitrouter/SKILL.md) uses the same CLI workflow.

## Next steps

- [Connect existing clients](clients.md).
- [Choose models and configure routing](routing.md).
- [Inspect and troubleshoot the service](operations.md).
