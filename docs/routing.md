# Routing

## Select a model

Start with the exact selector emitted by `bitrouter models`.
Canonical model IDs use a slash form such as `lab/model`; an explicit
`provider:lab/model` selector pins a provider. Subscription-backed providers are
explicit-route-only and appear with provider-pinned selectors.

Canonical IDs follow [models.dev](https://models.dev). A model that had another
ID keeps it as an alias, such as `anthropic/claude-sonnet-4.5` for
`anthropic/claude-sonnet-4-5` or `z-ai/glm-5.3` for `zhipuai/glm-5.3`. An alias
selects the same providers, alone or after `provider:`. Listings show only the
canonical ID, and usage is recorded as for that ID.

A name that you configure yourself wins over an alias. If you declare an old ID
under `providers.<name>.models`, requests for it reach only that provider. Use
the canonical ID there to share the model with your other providers. Under
`models`, an old ID still overrides requests for that ID only.
In an [access policy](operations.md#limit-what-a-key-can-use), `allowed_models`
and `denied_models` treat both names as the same model.

For a canonical model in file-configured provider cascades, BitRouter orders
eligible providers by configured priority and may fall back on retryable failures.
The catalog is not a guarantee of credentials, capacity or access. These cascades'
cost and latency sort options use deterministic provider priority.

The opt-in [tenant routing runtime](../specs/behavior/tenancy/tenant-routing.md)
has separate ordering: `cost` uses explicit technical `routing_weight` values,
while latency and throughput use fresh observations. These weights are not
monetary prices, and ordering cannot widen the retained authorized candidate set.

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

The [auto-router template](../templates/auto-router/bitrouter.yaml) and the
bundled policy use OpenAI Codex for the default `strong` tier. The optional
`balanced` and `economy` tiers pin Kimi K3 and DeepSeek V4 Pro to OpenRouter.
Supply `OPENROUTER_API_KEY` before selecting those tiers, or change the
selectors to providers you use. Existing policy files are unchanged.

Policy source is inspectable and diffable. Outcome evidence and candidate
revisions do not silently become live policy. Publication and activation are
explicit authorized operations. See the
[evaluation workflow](../skills/bitrouter/references/workflow-optimization.md)
and [Policy specification](../specs/protocol/policy/README.md).

## Optional Decisions classifier

Model Policy's semantic classifier uses OpenAI Decisions, independently of
the generation provider:

```yaml
decision_model:
  model: gpt-6-luna
```

Omitting both connection fields selects `https://api.openai.com/v1` together
with `OPENAI_API_KEY`. To override either, explicitly set **both** `base_url`
and `api_key_env`; a partial override is rejected at startup, even if the supplied
value equals the default. This prevents legacy URLs and keys from being
silently paired with a different provider during migration. A custom base must
include its API prefix; the executor appends `/decisions`. Historical tool
evidence cannot execute tools or grant authority.

System One/TypeSafe support has been removed. Replace old classifier model,
base URL and credential settings, update policies pinning the old classifier
digest to the current version-2 contract, explicitly activate the updated
source, and restart. This migration is not automatic. Failed, refused or
low-confidence assessments abstain rather than inventing a classification.

## Configuration and limits

Provider ordering, eligibility, protocol conversion and per-call overrides are
different mechanisms; selecting a policy does not grant access to a provider.
Follow the [provider configuration reference](../skills/bitrouter/references/providers.md)
for explicit inventories and priorities, and
[operations](operations.md) to distinguish saved configuration from live state.
