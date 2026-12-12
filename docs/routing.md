# Routing

## Select a model

Start with the exact selector emitted by `bitrouter models`.
Canonical model IDs use a slash form such as `lab/model`; an explicit
`provider:lab/model` selector pins a provider. Subscription-backed providers are
explicit-route-only and appear with provider-pinned selectors.

For a canonical model, BitRouter orders eligible providers by configured
priority and may fall back on retryable failures. The catalog is not a guarantee
of credentials, capacity or access. Current cost and latency sort options use
deterministic provider priority, not live price or latency scoring.

## Inspect a route

```sh
MODEL='REPLACE_WITH_A_MODEL_SELECTOR'
bitrouter route "$MODEL"
```

This previews resolution using the live daemon when available, otherwise local
configuration. It does not send an inference request or execute a dynamic
policy decision. Discovery can still query provider model-list endpoints.

## Named model-routing policies

`bitrouter/auto` is a selector for a configured router named `auto`, not a
preconfigured default that works on a fresh installation.

Use [the policy setup reference](../skills/bitrouter/references/adaptive-routing.md)
to select real strong/economy candidates, initialize a policy and router binding,
check the saved source and explicitly load it into the gateway. Other router
names use `bitrouter/<id>`.

Policy source is inspectable and diffable. Outcome evidence and candidate
revisions do not silently become live policy. Publication and activation are
explicit authorized operations. See the
[evaluation workflow](../skills/bitrouter/references/workflow-optimization.md)
and [Policy specification](../specs/protocol/policy/README.md).

## Configuration and limits

Provider ordering, eligibility, protocol conversion and per-call overrides are
different mechanisms; selecting a policy does not grant access to a provider.
Follow the [provider configuration reference](../skills/bitrouter/references/providers.md)
for explicit inventories and priorities, and
[operations](operations.md) to distinguish saved configuration from live state.
