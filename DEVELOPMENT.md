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
