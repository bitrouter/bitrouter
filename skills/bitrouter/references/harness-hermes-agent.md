# Harness: Hermes Agent

Use Hermes' custom OpenAI-compatible endpoint configuration. See the official
[provider guide](https://hermes-agent.nousresearch.com/docs/integrations/providers)
and [environment reference](https://hermes-agent.nousresearch.com/docs/reference/environment-variables).

Start the local gateway and choose a selector from `bitrouter models`:

```sh
export OPENAI_BASE_URL=http://127.0.0.1:4356/v1
export OPENAI_API_KEY=unused
hermes model
```

In Hermes' model setup, select the custom endpoint and the exact gateway model
ID. Use the gateway's client credential instead of `unused` when authentication
is enabled. `bitrouter/auto` requires a configured local `auto` router.

For hosted inference, use `https://api.bitrouter.ai/v1`, a `brk_*` credential
and a model from the hosted catalog. See [Cloud setup](cloud-setup.md).

Run a small prompt, then inspect `bitrouter requests` on the local gateway to
confirm the actual provider/model. Hermes owns its workspace tools and approvals.
Endpoint configuration alone does not establish compatibility with every model
or tool feature.
