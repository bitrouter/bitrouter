# Harness: OpenClaw

Configure an OpenClaw custom model provider using the official
[custom-provider guide](https://docs.openclaw.ai/gateway/config-tools/custom-providers).
This recipe uses the compatible HTTP API and requires no separate BitRouter
plugin.

1. Start BitRouter and select a permitted model from `bitrouter models`.
2. In OpenClaw, configure `models.providers.<provider-id>` with
   `baseUrl: "http://127.0.0.1:4356/v1"`, `api: "openai-completions"` and the
   gateway's client credential as `apiKey`. A loopback gateway with
   authentication disabled can use `unused`.
3. Add the exact gateway selector to that provider's `models` list. Set
   `agents.defaults.model.primary` to `<provider-id>/<gateway-model-id>`.
   For example, `bitrouter-gateway/bitrouter/auto` selects the local
   `bitrouter/auto` router when that router is configured.

Preserve unrelated OpenClaw settings. Configure context and output limits for
the selected model according to its actual capabilities.

For hosted inference, use `https://api.bitrouter.ai/v1`, a `brk_*` credential
and a hosted catalog model ID. Local router selectors and provider pins do not
carry over. See [Cloud setup](cloud-setup.md).

Run a small prompt, then inspect `bitrouter requests` on the local gateway.
OpenClaw owns its tools, workspace permissions and agent lifecycle.
