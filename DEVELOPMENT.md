# Workspace architecture

The workspace ships one application. BitRouter owns inference, protocol adaptation, tenant resources, model Policy, Eval, usage receipts and stateful agent orchestration. The Responses server owns agent trees, mailboxes, tool checkpoints and execution recovery. Deployment-local workspace tools run through a private worker in the same executable.

| Component | Responsibility |
| --- | --- |
| `apps/bitrouter` | `bitrouter` executable, native API client commands, service configuration, gateway, native request-check registration, server-side MCP and Skills relay, tenant storage, telemetry and operator CLI |
| `crates/bitrouter-ai` | Shared model and native wire types, BitRouter service contracts, and optional protocol conversion |
| `crates/bitrouter-sdk` | HTTP/SSE clients for inference, control, tenancy and Eval |
| `crates/bitrouter-registry` | Registry types and source-bound catalog handling |
| `crates/bitrouter-update` | Product-owned release updates |
| `helpers/behavior-upstream` | Scripted upstream for cross-client behavior tests |
| `helpers/dist-helper` | Contributor registry, schema and distribution tools |
| `apps/bitrouter/tests/fixtures/sdk_consumer` | Independent SDK consumer for packaged gateway acceptance |
| `docs/` | Plain Markdown user guides, read directly on GitHub |
| `website/` | Static BitRouter Labs website; no commercial backend or hosted docs |

## Rust package boundaries

Keep BitRouter as the primary product. The crates.io inventory covers the application and four published libraries. Publishing another
package adds release coordination and a downstream compatibility commitment.
Follow the [Cargo package policy](specs/repository/README.md#cargo-packages)
before proposing a new publication. Private build tools, the behavior upstream
and the independent SDK consumer declare `publish = false` and stay outside it.

The application owns local workspace access and MCP metadata validation. The gateway skill-name fixtures remain package-local.

Use `bitrouter-ai/contracts` for shared service types and opt in to
`bitrouter-ai/conversion` for in-process model protocol conversion. Applications
use `bitrouter-sdk` for HTTP access and own their command trees. A second CLI
can reuse the client without making command parsing part of the SDK.

## Labs website

The Labs website is an independent Astro workspace. It needs Node.js 22.12+
and the repository's Bun version, not Cargo or provider credentials:

```sh
bun install --frozen-lockfile --ignore-scripts
bun run dev:website
bun run test:website
```

`test:website` type-checks and builds the site, then checks its initial HTML,
Markdown, discovery, indexing policy and Pages workflow safeguards. Static output is in
`website/dist/` (ignored). The site has no React components, analytics,
Cloud requests, accounts, documentation renderer or MCP endpoint. A local canvas animates the homepage.
Cal.com loads when a visitor clicks the booking link. Add research
articles only when actual publishable content exists; do not restore the old
commercial portal to populate an empty section.

Builds default to **noindex**. Set `SITE_URL` to a preview origin when building
a preview so canonical/discovery links stay on that origin. An explicitly
authorized production build uses the default Labs origin and
`SITE_INDEXABLE=true`. These flags do not deploy anything.

### GitHub Pages

[The Pages workflow](.github/workflows/pages.yml) independently builds and tests
the website when website files, the root dependency manifest/lockfile or the
workflow change on `main`. It can also be run manually on `main`. It publishes
`website/dist/` through GitHub's Pages artifact/deployment actions; no generated
branch, committed build output, PAT or Rust build is needed.

The build opts into production indexing and uses the canonical origin from
`website/astro.config.mjs`. Its hostname is passed to the deployment job so
domain configuration has one source of truth. Deployment refuses a different
host or a project-site path prefix. This site is intended for its custom domain
at `/`, not the default GitHub project URL.

**First publication is disabled by default.** The workflow builds an artifact
without enabling Pages or deploying while the repository Actions variable
`PAGES_DEPLOY_ENABLED` is absent or not exactly `true`. This also applies to
manual runs. Build jobs have read-only repository access; only the deployment
job receives Pages/OIDC write permissions. Runs are serialized without cancelling
an in-flight publication.

After explicit approval for the first release, an operator must:

1. Verify domain ownership with GitHub, then enable Pages with **GitHub Actions**
   as its publishing source and configure the canonical Labs custom domain.
   Do not select the repository's `/docs` folder. Actions-based publishing does
   not require a `CNAME` file.
2. Set `PAGES_DEPLOY_ENABLED=true`, then manually run **Deploy Labs website** on
   `main`. Future relevant main-branch changes deploy automatically.
3. Separately approve and perform the DNS cutover, preserving the existing DNS
   configuration for rollback. Confirm HTTPS provisioning and enforce HTTPS.
4. Verify the deployed commit, HTTPS, CSS/favicon, initial HTML, `/index.md`,
   `/llms.txt`, robots/sitemap and genuine 404s. Check actual Pages MIME types
   rather than assuming endpoint source headers are preserved by static hosting.

Legacy documentation/commercial URLs are intentionally not retained. There are
no old-route redirect pages, `_redirects` or `_headers`; GitHub Pages does not
interpret those host-specific files. The authored 404 page points readers to
GitHub documentation and SpareInference without pretending to be a successful
API or MCP response. Custom CSP, response headers and cache policy are not
implemented by these files or promised by this deployment.

The former standalone website repository is archived. That did not deploy the
Labs website, change DNS or stop the old hosting service. Retire old hosting
only after the new domain is verified; commercial/legal content remains owned
by its service, not republished as Labs policy.

## Hosted inference and account boundary

Standalone OSS `bitrouter` owns gateway operation and the native inference
commands, not a Cloud management CLI. It has no `cloud` command tree or root
`login`/`logout`/`whoami`/`api` commands. Provider login/logout remain for upstream
providers, but not as aliases for the hosted `bitrouter` account. `init` has no
Cloud sign-in step or `--cloud-login`/`--api-key` acquisition flags.

The gateway still reads existing hosted account credentials and refreshes OAuth
tokens through [account storage and assembly](apps/bitrouter/src/cloud/account).
[Hosted provider authentication](apps/bitrouter/src/gateway/providers/hosted)
retains explicit-key precedence and saved-credential origin confinement;
[gateway integration](apps/bitrouter/src/cloud/mod.rs) retains zero-config hosted
provider activation and account-attributed telemetry. New keys come from outside
the OSS executable (Console API keys) and enter through `BITROUTER_API_KEY` or
env-interpolated `providers.bitrouter.api_key`. See the
[gateway contract](specs/behavior/gateway/README.md#hosted-provider-credentials)
for exact credential locations.

The three native inference command families use the HTTP SDK with their
endpoint/key flags or `BITROUTER_ENDPOINT`/`BITROUTER_API_KEY` defaults; no local
daemon, configuration or account state is required. Their
[process tests](apps/bitrouter/tests/native_cli.rs) exercise the executable.
There is no separately shipped or integrated Cloud CLI replacement in this
checkout. Removed management implementation is available only in Git history
as a downstream migration source; no downstream checkout or command is an OSS
dependency.

## Follow an orchestrated response

| Boundary | Source |
| --- | --- |
| HTTP and SSE; authenticated native model steps | [transport](apps/bitrouter/src/orchestrator/http.rs) |
| Incremental SSE item and delta projection | [streaming](apps/bitrouter/src/orchestrator/streaming.rs) |
| Shared bounded model and hosted-tool jobs | [scheduler](apps/bitrouter/src/orchestrator/scheduler.rs) |
| Encrypted directional agent messages | [messages](apps/bitrouter/src/orchestrator/messages.rs) |
| Pure Native public-history reconstruction | [replay](apps/bitrouter/src/orchestrator/replay.rs) |
| Team admission, configured members and execution bindings | [team](apps/bitrouter/src/orchestrator/team.rs) |
| Experimental local ACP v2 session lifecycle | [ACP](apps/bitrouter/src/orchestrator/acp.rs) |
| Response-local collaboration MCP and process cleanup | [bridge](apps/bitrouter/src/orchestrator/acp_bridge.rs), [process](apps/bitrouter/src/orchestrator/acp_process.rs) |
| Durable scheduling and task budgets | [runtime](apps/bitrouter/src/orchestrator/runtime.rs) |
| Agent tree and pending tools | [state](apps/bitrouter/src/orchestrator/state.rs) |
| Hosted collaboration actions | [collaboration](apps/bitrouter/src/orchestrator/collaboration.rs) |
| Private snapshots and process ownership | [store](apps/bitrouter/src/orchestrator/store.rs) |
| Deployment-local worker and sandbox | [worker](apps/bitrouter/src/main/local/mod.rs) |
| Server-hosted MCP and Web tools | [toolsets](apps/bitrouter/src/orchestrator/server_tools/mod.rs) |

BRO is retired. Its local checkpoint format is not an orchestrator snapshot. Old releases and their guides remain available through Git tags; there is no automatic import or replay of unresolved BRO effects.

Native `store:false` reconstructs context from public history without replaying
effects or restoring a whole Run. Stored continuation retains task budgets and
pending intent. Named teams bind server-owned member models/harnesses. Root
always uses the request model. Experimental ACP requires stored Runs and an
explicit unmetered-inference grant, owns sessions per Response and cannot
enforce gateway routing or metered credential policies. See the
[orchestration contract](specs/behavior/gateway/orchestration.md).

See the [protocol index](specs/protocol/README.md) and [repository rules](specs/repository/README.md).
