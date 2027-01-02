# Workspace architecture

The workspace builds two independent applications. The gateway owns inference,
protocol adaptation, tenant resource revisions, model Policy, Eval and usage
receipts. BRO owns its workspace, agent lifecycle, thread checkpoints, approvals
and tool effects. BRO uses the public SDK with an endpoint and a client
credential for local and hosted gateways.

| Component | Responsibility |
| --- | --- |
| `apps/bitrouter` | `bitrouter` executable, native API client commands, service configuration, gateway, native request-check registration, server-side MCP and Skills relay, tenant storage, telemetry and operator CLI |
| `apps/bro` | `bro` executable, local harness, local Agent Skills, external ACP adapters and local data |
| `crates/bitrouter-ai` | Shared model and native wire types, BitRouter service contracts, and optional protocol conversion |
| `crates/bitrouter-sdk` | HTTP/SSE clients for inference, control, tenancy and Eval |
| `crates/bitrouter-registry` | Registry reader: validation, model selectors and exact pricing |
| `crates/bitrouter-update` | Product-owned release updates |
| `helpers/behavior-upstream` | Scripted upstream for cross-client behavior tests |
| `helpers/dist-helper` | Contributor registry synchronization, schema and distribution tools |
| `apps/bitrouter/tests/fixtures/sdk_consumer` | Independent SDK consumer for packaged gateway acceptance |
| `docs/` | Plain Markdown user guides, read directly on GitHub |
| `website/` | Static BitRouter Labs website; no commercial backend or hosted docs |

## Rust package boundaries

Keep the gateway and BRO as the primary products. The crates.io inventory
covers both applications and the four published libraries. Publishing another
package adds release coordination and a downstream compatibility commitment.
Follow the [Cargo package policy](specs/repository/README.md#cargo-packages)
before proposing a new publication. Private build tools, the behavior upstream
and the independent SDK consumer declare `publish = false` and stay outside it.

BRO owns local discovery, frontmatter parsing, file access and thread snapshots.
The gateway owns MCP metadata validation and URI rewriting. Both applications
test their private name validators against the same cases. Each Cargo archive
includes its own fixture. [Repository tests](specs/repository/release.test.ts)
keep the two copies in sync.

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

## Upstream API watch

[The workflow](.github/workflows/upstream-api.yml) compares the OpenAI and
Anthropic wire contracts every day and opens issues labeled `upstream-api`. It
never pushes code or opens pull requests.

1. A script compares the last handled upstream revision with the current one. It
   covers the operations that BitRouter parses, and ignores prose and model names.
   OpenAI's contract is its OpenAPI document. Anthropic publishes none, so the
   types and default API version in its TypeScript SDK stand in.
2. If something changed, an agent reads the diff, this repository and the official
   documentation. It has no shell and no credential that can write to GitHub.
3. A separate job checks that each finding cites existing code, skips findings that
   already have an issue and opens the rest. It then records the handled revisions
   in the `upstream-api-state` artifact. After a failure, the next run compares the
   same range again.

The analysis needs the `UPSTREAM_API_ANTHROPIC_API_KEY` Actions secret. A manual run
defaults to a dry run that writes the proposed issues to its summary; `since` and
`until` replay an earlier period. The first run on `main` only records a baseline,
as does the first run after the artifact expires. A behavior change that leaves the
types and the API version alone is not detected.

## Hosted inference and account boundary

Standalone OSS `bitrouter` owns gateway operation and the native inference
commands, not a Cloud management CLI. It has no `cloud` command tree or root
`login`/`logout`/`whoami`/`api` commands. Provider login/logout remain for upstream
providers, but not as aliases for the hosted `bitrouter` account. `init` has no
Cloud sign-in step or `--cloud-login`/`--api-key` acquisition flags.

Provider defaults come from the selected registry. A saved account or gateway
client key no longer activates an upstream. The
[account store](apps/bitrouter/src/cloud/account) remains available for
[account-attributed telemetry](apps/bitrouter/src/cloud/mod.rs) and
[origin-bound authentication](apps/bitrouter/src/gateway/providers/hosted)
on explicitly configured endpoints. See the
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
