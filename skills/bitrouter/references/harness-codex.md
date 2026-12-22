# Client: Codex

Use the client's supported OpenAI- or Anthropic-compatible endpoint configuration to connect to BitRouter. Select a model listed by `bitrouter models` and provide an authorized gateway client credential. Keep upstream provider credentials on the gateway host.

BRO's ACP launcher is retired. The Responses service can optionally execute a configured local `@agentclientprotocol/codex-acp` 2.17.0 adapter using ACP v2 ephemeral sessions. Install the adapter separately and follow [team and ACP setup](orchestration.md). It requires explicit grants, stored mode and acceptance of unknown inference usage. This is independent of connecting Codex as an API client. See [sessions and authority](sessions.md) and [client setup](../../../docs/clients.md).

Provider subscription authentication, when available for your account, remains managed with `bitrouter providers login openai-codex`. Read the installed command's help before choosing an import or interactive method.
