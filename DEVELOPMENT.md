# Workspace architecture

The workspace builds two independent applications. The gateway owns inference,
protocol adaptation, tenant resource revisions, model Policy, Eval and usage
receipts. BRO owns its workspace, agent lifecycle, thread checkpoints, approvals
and tool effects. BRO uses the public SDK with an endpoint and a client
credential for local and hosted gateways.

| Component | Responsibility |
| --- | --- |
| `apps/bitrouter` | `bitrouter` executable, native API client commands, service configuration, gateway, server-side MCP, tenant storage, telemetry and operator CLI |
| `apps/bro` | `bro` executable, local harness, external ACP adapters and local data |
| `crates/bitrouter-ai` | Shared public model, routing, Policy, Eval, control and tenancy DTOs |
| `crates/bitrouter-protocol` | Embeddable Chat Completions, Responses and Messages codecs, conversion checks and stream state machines shared with the gateway |
| `crates/bitrouter-sdk` | HTTP/SSE clients for inference, control, tenancy and Eval |
| `crates/bitrouter-cli` | Composable native API commands and execution used by `bitrouter`; independently reusable without the gateway host, not yet connected to `bro` |
| `crates/bitrouter-registry` | Registry types and source-bound catalog handling |
| `extensions/regex-checker` | Separately selectable request-check implementation |
| `crates/bitrouter-update` | Product-owned release updates |
| `helpers/bitrouter-skills` | Shared Agent Skills frontmatter and bounded inspection used by gateway MCP and local BRO |
| `helpers/dist-helper` | Contributor registry, schema and distribution tools |
| `docs/` | Plain Markdown user guides, read directly on GitHub |
| `website/` | Static BitRouter Labs website; no commercial backend or hosted docs |

## Labs website

The Labs website is an independent Astro workspace. It needs Node.js 22.12+
and the repository's Bun version, not Cargo or provider credentials:

```sh
bun install --frozen-lockfile --ignore-scripts
bun run dev:website
bun run test:website
```

`test:website` type-checks and builds the site, then checks its initial HTML,
Markdown, discovery, indexing policy and redirect targets. Static output is in
`website/dist/` (ignored). The site has no React components, client scripts,
Cloud requests, accounts, documentation renderer or MCP endpoint. Add research
articles only when actual publishable content exists; do not restore the old
commercial portal to populate an empty section.

Builds default to **noindex**. Set `SITE_URL` to a preview origin when building
a preview so canonical/discovery links stay on that origin. An explicitly
authorized production build uses the default Labs origin and
`SITE_INDEXABLE=true`. These flags do not deploy anything.

The output includes `_redirects` and `_headers` for static hosts supporting
those formats. Other hosts must translate the same policies into actual HTTP
responses; Astro's preview server does not apply these files. Check real 301
responses, MIME types, 404s, noindex and security headers on the selected staging
host before switching the domain.

Only legacy OSS guide URLs with an exact GitHub replacement are mapped so far.
Before cutover, audit the remaining URL history, verify commercial destinations
on SpareInference, preserve applicable legal commitments and explicitly retire
the old docs MCP/discovery endpoints. Do not redirect API clients to HTML or send
every old commercial page to an unrelated homepage. The existing site remains
untouched until an authorized deployment; this change neither archives its
repository nor changes production routing.

## Follow a BRO turn

| Follow a request | Source |
| --- | --- |
| Parse the CLI, select a workspace and load a local thread | [main.rs](apps/bro/src/main.rs) |
| Construct the model context and decode one streaming model step | [gateway.rs](apps/bro/src/gateway.rs) |
| Drive turns, record approvals, execute accepted tools and resume | [runner.rs](apps/bro/src/runner.rs) |
| Inspect or update checkpoints, locks and workspace admissions | [checkpoint.rs](apps/bro/src/checkpoint.rs) |
| Schedule local agents and reconcile parent/child state | [orchestration.rs](apps/bro/src/orchestration.rs) |
| Validate tool arguments, restrict filesystem access and supervise commands | [tools.rs](apps/bro/src/tools.rs) and [tool implementations](apps/bro/src/tools) |
| Read and pin a selected skill | [skills.rs](apps/bro/src/skills.rs) |
| Start a gateway-bound adapter or supervise an explicit stdio adapter | [acp.rs](apps/bro/src/acp.rs) and [serve.rs](apps/bro/src/acp/serve.rs) |

See the [protocol index](specs/protocol/README.md) and [repository rules](specs/repository/README.md).
