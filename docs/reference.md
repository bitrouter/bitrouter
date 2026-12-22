# Reference

These sources are maintained in this repository. They are not generated from
the commercial service's OpenAPI document or from a separately deployed website.

## CLI and configuration

- [Gateway and BRO command reference](../skills/bitrouter/references/cli.md).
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

Named Executions can retain validated output for recovery. Submit with
`bitrouter-retain-output: execution-output-ndjson-v1`, or use the SDK's
`put_execution_retained`, then read the same execution's `/output` endpoint
with `execution_output`. This supports Messages, Chat Completions and Responses,
including compatible conversions and buffered requests. Read within 15 minutes;
retention is bounded to 4 MiB and requires a successful, complete presentation.
Keep the same execution ID after an uncertain submission. See the
[retention contract](../specs/protocol/executions/README.md#retained-caller-format-output)
for authorization, checksums and the older Responses format.

Converted output keeps the submitted model name in both delivery modes;
internal router selectors are not exposed. Native same-protocol responses keep
their original provider fields.
Converted buffered Responses receive missing output item IDs, message status and
text annotations before publication and retention; existing native fields stay intact.

## Coding-agent integrations

Use the agent's supported gateway/proxy configuration, a compatible model and
an authorized gateway client credential. These references describe client-specific
requirements; not every client accepts every model.

- [Claude Code](../skills/bitrouter/references/harness-claude-code.md).
- [Codex](../skills/bitrouter/references/harness-codex.md).
- [Hermes Agent](../skills/bitrouter/references/harness-hermes-agent.md).
- [OpenClaw](../skills/bitrouter/references/harness-openclaw.md).

BRO is optional. Its task, thread and ACP operations are documented in the
[shipped Agent Skill](../skills/bitrouter/SKILL.md) and CLI reference.
Use `bro skills list` to inspect local directories. Pass `--skill NAME` when
creating a task or thread to retain the selected instructions for that thread.
[Gateway MCP Skills](../specs/behavior/gateway/README.md#negotiation-and-skills)
are served by configured upstreams and do not select local BRO skills.
