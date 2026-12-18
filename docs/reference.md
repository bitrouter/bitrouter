# Reference

These sources are maintained in this repository. They are not generated from
the commercial service's OpenAPI document or from a separately deployed website.

## CLI and configuration

- [BitRouter command reference](../skills/bitrouter/references/cli.md).
- [Configuration JSON Schema](../dist/schema/bitrouter.config.schema.json).
- [Configuration contract](../specs/protocol/configuration/README.md).
- [Provider and routing configuration](../skills/bitrouter/references/providers.md).

Run the installed binary's `--help` when checking its available commands.
Documentation on `main` can be newer than your released binary.

## Protocols and APIs

- [OpenAI and Anthropic client setup](clients.md).
- [Protocol specifications](../specs/protocol/README.md).
- [Gateway behavior](../specs/behavior/gateway/README.md).
- [Native request checks for custom hosts](../skills/bitrouter/references/request-checks.md).
- [Public Rust SDK](../crates/bitrouter-sdk/README.md).

## Coding-agent integrations

Use the agent's supported gateway/proxy configuration, a compatible model and
an authorized gateway client credential. These references describe client-specific
requirements; not every client accepts every model.

- [Claude Code](../skills/bitrouter/references/harness-claude-code.md).
- [Codex](../skills/bitrouter/references/harness-codex.md).
- [Hermes Agent](../skills/bitrouter/references/harness-hermes-agent.md).
- [OpenClaw](../skills/bitrouter/references/harness-openclaw.md).

BRO is retired. Use [stateful orchestration](orchestration.md) for server-owned agent tasks and configured local tools. [Gateway MCP Skills](../specs/behavior/gateway/README.md#negotiation-and-skills) remain served by configured upstreams.
