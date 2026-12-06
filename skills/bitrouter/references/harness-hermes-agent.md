# Harness: Hermes Agent

Inspect the installed BRO catalog before selecting an integration:

```sh
bro acp list
```

The bundled `hermes-acp` entry currently reports `headless routing unavailable`.
BRO has no verified gateway-bound launch for this adapter, so `bro acp prompt`
cannot configure it to use BitRouter. Catalog presence alone does not establish
model routing support.

An ACP manager can supervise an operator-configured stdio adapter with
`bro acp serve --agent NAME --direct --config agents.yaml`. The operator owns
that adapter's endpoint and authentication configuration. BRO runs it in an
isolated environment and temporary home; specify required environment values
explicitly in the local adapter configuration. See [ACP sessions](sessions.md).

For a supported gateway-bound path, choose an adapter marked `gateway-bound`
by `bro acp list`, or run a native `bro task run --model MODEL` task. Choose
`MODEL` from the selected gateway's catalog. These paths support a local or
hosted gateway endpoint and its authorized client credential.
