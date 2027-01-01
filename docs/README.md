# BitRouter documentation

BitRouter is an OpenAI- and Anthropic-compatible inference gateway and router.
Run it on the host that owns your provider credentials, then connect existing
clients to its local API.

These user guides are plain Markdown, read on GitHub. BitRouter Labs' website
does not host a second copy. Guides on `main` describe that development revision;
select your binary's release tag in GitHub when following a released version.
Not every release has the same CLI surface or standalone service assets.

## Get started

1. [Installation](installation.md) — identify and install the standalone gateway.
2. [Quickstart](quickstart.md) — configure a provider and send your first request.
3. [Connect clients](clients.md) — OpenAI and Anthropic endpoints and examples.

## Configure and operate

- [Managed files](files.md) — optional persisted originals and native Files API clients.
- [Providers and configuration](providers.md) — credentials, catalog providers,
  custom endpoints and local models.
- [Routing](routing.md) — model selectors, provider fallback and named policies.
- [Hosted sandbox tools](hosted-sandbox-tools.md) — serve Responses `shell`
  and Messages `code_execution` from a sandbox you bring, with any model.
- [Operations and troubleshooting](operations.md) — lifecycle, configuration
  activation, access policies, telemetry, updates and safe deployment.
- [Reference](reference.md) — CLI, schema, protocol and integration sources.

## Related material

- [Agent Skill](../skills/bitrouter/SKILL.md) — install with
  `npx skills add bitrouter/bitrouter` for agent-assisted setup and diagnostics.
- [Specifications](../specs/README.md) — normative formats and behavior.
- [Development](../DEVELOPMENT.md) and [contributing](../CONTRIBUTING.md) —
  working on the codebase.
- [Routing benchmark](../README.md#benchmarks) — evidence and limitations.

BRO is an optional, separately installed local harness. It is not needed to
call the gateway. Commercial product information belongs to
[SpareInference](https://spareinference.ai), not these OSS guides.
