# Client: Claude Code

Use the client's supported OpenAI- or Anthropic-compatible endpoint configuration to connect to BitRouter. Select a model listed by `bitrouter models` and provide an authorized gateway client credential. Keep upstream provider credentials on the gateway host.

BRO's ACP launcher is retired. Experimental server-owned local ACP supports only the reviewed Codex adapter. See [team and ACP setup](orchestration.md). For server-owned agent execution, use the [Multi-agent Responses API](../../../docs/orchestration.md). See [sessions and authority](sessions.md) and [client setup](../../../docs/clients.md) for ownership boundaries.

Provider subscription authentication, when available for your account, remains managed with `bitrouter providers login anthropic-claude-code`. Read the installed command's help before choosing an import or interactive method.
