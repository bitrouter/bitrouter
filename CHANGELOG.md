# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- **Native Responses extension fidelity.** The shared codec preserves persistent
  configuration, ordered timing/clock items, input configuration updates and
  native incomplete details across JSON and SSE. Nonportable extensions are
  refused on foreign wires. This adds no persistent runtime or background
  retrieval/cancellation service; provider and replay-authority checks remain.

### Changed

- Canonical Rust content and stream unions gain `ResponsesItem`; the Responses
  terminal stream part gains optional `incomplete_details`. Update exhaustive
  matches and terminal struct literals when upgrading. Historical serialized
  parts without the optional field retain their representation.
- Public conversion diagnostics add `ResponsesExtensionUnrepresentable` and
  `ResponseExtension`; update exhaustive `ConversionReason` and
  `ConversionLocation` matches as well.

### Fixed

- **Responses extension audit.** Enforce source termination consistency, ordered
  cross-kind SSE slots, stable clock correlations, unique post-hook output IDs
  and canonical input roles. JSON and SSE share incomplete-reason portability.
  The streaming router-tool stitcher refuses native-context tool combinations
  before effects. Explicit null effort is retained, and debug redaction is
  scoped to actual native payloads rather than arbitrary JSON `item` keys.
- **Second Responses audit.** Bind visible SSE content to open owners and
  matching close/terminal snapshots, remembering unsupported content before
  extensions. Reject unrepresentable phased/multi-part/annotated mixed streams.
  Reserve opening IDs before live-state changes so rejected items do not leak
  into failure snapshots. Validate final synthesized extension objects, retain
  checked usage on low-level projection errors, and enforce persistent-option
  refusal independently of clock/history in shared Executions and direct
  GenerateContent request rendering.

## [1.0.0-beta.4](https://github.com/bitrouter/bitrouter/compare/v1.0.0-beta.3...v1.0.0-beta.4)


### ⛰️ Features

- *(cli)* Expose native inference in bitrouter ([#1122](https://github.com/bitrouter/bitrouter/pull/1122)) - ([8e2d707](https://github.com/bitrouter/bitrouter/commit/8e2d707e304b08ade9bfd8a09a2cad3d177c0059))
- *(cli)* Add composable gateway API commands ([#1121](https://github.com/bitrouter/bitrouter/pull/1121)) - ([0f6d199](https://github.com/bitrouter/bitrouter/commit/0f6d19995133e38af5c20f52c7ded974d5df6ca1))
- *(protocol)* Add DeepSeek native agent APIs ([#1124](https://github.com/bitrouter/bitrouter/pull/1124)) - ([a884cb7](https://github.com/bitrouter/bitrouter/commit/a884cb72e98fb1b50b8ae271f456ca544e9f9bf9))

### 🐛 Bug Fixes

- *(release)* Gate publication and sync SDK lockfile ([#1128](https://github.com/bitrouter/bitrouter/pull/1128)) - ([f645b45](https://github.com/bitrouter/bitrouter/commit/f645b45c313d7d993856284bf6099decc2cfc63e))

### 🚜 Refactor

- *(cli)* [**breaking**] Remove Cloud commands from OSS ([#1123](https://github.com/bitrouter/bitrouter/pull/1123)) - ([a1c7445](https://github.com/bitrouter/bitrouter/commit/a1c7445c52695b4f09b8fa96baab9418f76b80ff))


### Added

- `bitrouter-cli`: host-composable Responses, Messages and Chat Completions
  commands plus model discovery, reusing the public SDK for native JSON/SSE
  transport. Includes bounded file/stdin bodies, injected target/authorization
  and I/O, JSON/JSONL/text output and explicit terminal failure handling.
  Existing `bro` harness behavior is unchanged; no server loops
  are introduced.
- `bitrouter responses create`, `bitrouter messages create` and
  `bitrouter chat completions create`: native gateway calls through the shared
  CLI library, with endpoint/bearer environment defaults, file/stdin bodies,
  JSON/JSONL/text output and safe stderr failures. Calls neither load service
  configuration nor start a local daemon. Existing `models`, Control contexts,
  BRO and installation behavior remain unchanged.
- **DeepSeek native agent interfaces.** The official Flash and Pro catalog offers
  declare Chat Completions, Messages and Responses independently. Chat uses the
  configured Beta endpoint for explicit prefix completion and strict tools;
  Flash additionally declares image/file inputs and client tool loading.
- **Explicit Chat prefix completion.** A final assistant message can carry
  `prefix: true`. Routing requires positive selected-interface support, and
  neither retries nor cross-protocol conversion silently remove the constraint.
- **Native agent history.** Messages supports explicitly selected unsigned
  thinking and ordered tool-loading history. Responses preserves client tool
  search and arbitrary `apply_patch` input. Stateless targets require complete
  history; this adds no conversation store, ID-only reconstruction or Files API.

### Changed

- **Bounded DeepSeek live verification.** Optional behavior checks require
  explicit consent and command-wide request/tool/output reservations. Native
  three-protocol API comparisons, Chat tools and Prefix cases share a protected
  provider boundary and sanitized evidence; offline checks do not certify live use.
- **Live smoke stability.** Basic native API and Prefix probes use short fresh
  nonces and explicit zero temperature without relaxing exact matching. Offline
  regressions retain long-string transport and incorrect-content rejection.
- **Native inference body limit.** Ordinary Chat Completions, Messages and
  Responses endpoints accept bounded request bodies up to 48 MiB. MCP, Decisions
  and tenant-service request limits remain unchanged.
- **Rust protocol types.** Canonical messages gain optional `prefix`, generation
  parameters gain typed Chat thinking controls, and native tool/history types
  gain the fields needed for loading and media attributes. `Role::Developer`
  remains distinct from `System` on native OpenAI-family wires; projections that
  cannot retain that distinction fail before dispatch.
- **Technical usage evidence readers.** New observations carrying DeepSeek's
  original cache-hit/miss counters use extractor version 3. Upgrade evidence
  readers before consuming those observations; readers supporting only versions
  1 and 2 cannot interpret the new dimensions. Historical evidence is not
  rewritten, and its byte stability does not imply that older binaries can read
  newly stored version-3 records.

### Fixed

- Set the Pi live-test model's output cap from the approved per-request budget,
  without relaxing provider-boundary rejection of excessive client requests.
- Explicitly disable thinking in Pi Responses live-test requests, including
  tool followups; the client capability flag alone did not send that policy.
  Unproven reasoning replay remains rejected rather than silently discarded.
- Refresh the independently resolved packaged SDK consumer lockfile and generate
  fresh canonicalization test keys instead of embedding a cryptographic constant.
- Preserve DeepSeek flat file blocks, image detail and newly supported tool-media
  attributes without weakening provider-file account affinity.
- Normalize DeepSeek cache-hit/miss usage without treating misses as cache
  writes. Malformed or contradictory reported counters cannot reuse an earlier
  successful stream snapshot. New technical observations retain their source
  counters without rewriting historical receipts.
- Select downstream Messages thinking and Responses storage presentation from the
  actual serving target, including fallback and tenant streaming. Stateless
  Responses output does not publish a usable provider-continuation mapping.
- Keep GitHub releases in draft until verified distribution assets are uploaded,
  and classify prereleases from their SemVer version.
- Synchronize the independent SDK and CLI consumer lockfiles alongside the
  generated configuration schema when preparing a release PR, including
  lockfile-only changes. Local fixture dependencies use path-only requirements
  so a stale manifest version cannot block the next release.
- Test both independent consumers with their committed lockfiles in the required
  release PR packaging job, before any release tag or publication.

### Removed

- **Standalone OSS Cloud CLI.** Removed the `bitrouter cloud` login/logout,
  identity, raw API and namespace/key/usage/request/billing/policy/budget/preset/
  BYOK management commands, hosted `providers login/logout bitrouter` aliases,
  and `init --cloud-login`/`init --api-key` and its interactive
  Cloud sign-in step. No replacement Cloud executable is shipped or integrated
  here; Git history is the downstream migration source. Obtain new API keys in
  the Console and supply `BITROUTER_API_KEY` or env-interpolated
  `providers.bitrouter.api_key`. Existing saved gateway account credentials,
  OAuth refresh, origin confinement, zero-config hosted-provider support and
  telemetry attribution remain. Native `responses create`, `messages create`
  and `chat completions create` keep their endpoint/key flags and environment
  defaults, independently of local configuration, account state or a daemon.
  General upstream-provider commands and gateway-local policy, requests, keys
  and tenancy administration remain.

## [1.0.0-beta.3](https://github.com/bitrouter/bitrouter/compare/v1.0.0-beta.2...v1.0.0-beta.3)


### ⛰️ Features

- *(control)* Read pool credentials from Core env ([#1117](https://github.com/bitrouter/bitrouter/pull/1117)) - ([8f101e9](https://github.com/bitrouter/bitrouter/commit/8f101e9d02686d3fd069cbfb99c10129b877148d))
- *(control)* Return candidate descriptors with deployments ([#1104](https://github.com/bitrouter/bitrouter/pull/1104)) - ([c44dfeb](https://github.com/bitrouter/bitrouter/commit/c44dfeba7ae4c658593417a4f3d313f8c957dc42))
- *(control)* Allow configurations without generation defaults ([#1103](https://github.com/bitrouter/bitrouter/pull/1103)) - ([11d4f7a](https://github.com/bitrouter/bitrouter/commit/11d4f7aedc9d69a8fe1944e659ea668a486bbd1d))
- *(executions)* Replay reasoning to its credential ([#1118](https://github.com/bitrouter/bitrouter/pull/1118)) - ([2d9b678](https://github.com/bitrouter/bitrouter/commit/2d9b678a32ba70de5b982f419ca201797444716e))
- *(executions)* Let audit readers fence for recovery ([#1100](https://github.com/bitrouter/bitrouter/pull/1100)) - ([7a60f2c](https://github.com/bitrouter/bitrouter/commit/7a60f2c76d4932857eea6e0ed89dcf507448422e))
- *(executions)* Add caller cancel with partial usage ([#1102](https://github.com/bitrouter/bitrouter/pull/1102)) - ([e7434c4](https://github.com/bitrouter/bitrouter/commit/e7434c45fa501e941f2003f6f9f08143f2b7e54a))
- *(executions)* Keep receipt input total without a split ([#1105](https://github.com/bitrouter/bitrouter/pull/1105)) - ([6fb7e7c](https://github.com/bitrouter/bitrouter/commit/6fb7e7ccb6e9a2fc73ce5a4cfec41c4a8723207a))
- *(executions)* Forward client tools to providers ([#1099](https://github.com/bitrouter/bitrouter/pull/1099)) - ([50e713f](https://github.com/bitrouter/bitrouter/commit/50e713f34a8d33b3856de3c2fef95479156bc2f5))
- *(executions)* [**breaking**] Add receipt usage counts in beta.3 ([#1101](https://github.com/bitrouter/bitrouter/pull/1101)) - ([ac7a71a](https://github.com/bitrouter/bitrouter/commit/ac7a71a1eb0fab818c8ecd800276d6ca70261561))
- *(protocol)* Extract shared model codecs ([#1115](https://github.com/bitrouter/bitrouter/pull/1115)) - ([e57988d](https://github.com/bitrouter/bitrouter/commit/e57988d4825b6981357a5bf833fb85006600bded))
- *(registry)* Serve Gemini 4 Carbon on Google at Standard rates ([#1114](https://github.com/bitrouter/bitrouter/pull/1114)) - ([563f24a](https://github.com/bitrouter/bitrouter/commit/563f24ae055793da989db1f7a8e98ddce2fd0b3d))
- Route inference through Executions upstreams ([#1108](https://github.com/bitrouter/bitrouter/pull/1108)) - ([873fb60](https://github.com/bitrouter/bitrouter/commit/873fb6010ec5fd303cab29f8f7494b05569de8c2))

### 🐛 Bug Fixes

- *(ci)* Scope Cargo checks and bound release history ([#1107](https://github.com/bitrouter/bitrouter/pull/1107)) - ([ad18a82](https://github.com/bitrouter/bitrouter/commit/ad18a82ec424203f2db8f5a03f986370867f06ff))
- *(executions)* Refuse provider-executed tools ([#1112](https://github.com/bitrouter/bitrouter/pull/1112)) - ([887b8d2](https://github.com/bitrouter/bitrouter/commit/887b8d2eff9ee10bc5f57463cc80fd2ddc462f9a))
- *(protocol)* Replay inline Responses reasoning ([#1120](https://github.com/bitrouter/bitrouter/pull/1120)) - ([bd3acc7](https://github.com/bitrouter/bitrouter/commit/bd3acc7e89fc76ff9305973f6e2c9e51ebd40e82))

### ⚙️ Miscellaneous Tasks

- Review registry identity repairs ([#1089](https://github.com/bitrouter/bitrouter/pull/1089)) - ([d60e2b3](https://github.com/bitrouter/bitrouter/commit/d60e2b3f15ea3c0ef564be5b7f62e4863eee51c1))


### Added

- **Operator-pool keys from Core's environment.** An installation administrator
  can write a pool upstream credential that carries `secret_env`, the name of a
  Core environment variable, instead of `secret`. Core reads the value when an
  execution needs it and stores only the name; no Control read returns either
  one. The new
  `tenancy.secret_env` setting lists the allowed variables, each with the exact
  upstream origins its value may reach. To rotate a key, change the variable and
  restart; the credential revision and the routes that pin it stay valid.
  Tenant-owned credentials refuse `secret_env`. A missing variable fails the
  execution as a `platform_fault` before any send. In `bitrouter-ai`,
  `CredentialPut.secret` becomes `source: CredentialSource`
  (`Secret` or `SecretEnv`), `tenancy::resources::Definition` gains
  `EnvironmentCredential` and `tenancy::validation::environment_name` checks
  a variable name. [Control](specs/protocol/control/README.md#upstream-credential-revisions)
- **Embeddable protocol codecs.** `bitrouter-protocol` exposes the gateway's
  Chat Completions, Responses and Messages request/response conversion,
  rendering, admission diagnostics and streaming state machines. Core uses
  the same implementation. HTTP transport, authentication, routing and billing
  remain outside the protocol crate; existing wire behavior is preserved.

### Changed

- **Registry: Gemini 4 Carbon on Google.** Google's `gemini-4-carbon` offer is
  now bound to `google/gemini-4-carbon` and served through the OpenAI-compatible
  endpoint at Google's Standard rates ($4 input, $20 output, $0.20 cached input
  per 1M tokens). Google's `gemini-4-argon` offer moves to the same Standard
  rates: Google deprecates Argon on 2026-12-15 and routes its requests to Carbon
  at Carbon rates.
- **Registry: Gemini 4 Carbon on OpenRouter and OpenCode Zen.** OpenRouter's
  `google/gemini-4-carbon` chat offer is priced at $4 input, $20 output, $0.20
  cached input and $0.375 cache write per 1M tokens, and OpenCode Zen's
  `gemini-4-carbon` offer is bound to `google/gemini-4-carbon` and priced at $4
  input, $20 output and $0.20 cached input, the rates both publish, so Carbon can
  fall back to them.
- **Control `beta.2`.** The Control contract moves to `control/1.0.0-beta.2`
  because its closed configuration grammar now accepts null generation
  defaults, a deployment publication returns `candidates`, and an upstream
  credential write may carry `secret_env` instead of `secret`. Clients and the
  gateway check the exact beta at discovery, so a beta.1 client stops before
  any action instead of failing to decode a response. Upgrade the SDK, the
  `bitrouter` CLI and any Control client with the gateway. Stored
  configurations, operations and their IDs carry over; the version is not part
  of stored data or operation replay.
  [Control](specs/protocol/control/README.md)
- **Breaking Rust API: `Configuration.generation_defaults` is optional.** In
  `bitrouter-ai`, `tenancy::configuration::Configuration::generation_defaults`
  changes from `GenerationDefaults` to `Option<GenerationDefaults>`. Wrap an
  existing value in `Some(..)`; `None` serializes as `null`.
- **No downgrade after publishing without defaults.** At startup the gateway
  decodes every retained configuration revision and operation response,
  including inactive history, and revisions are immutable. Once a
  configuration with `"generation_defaults": null` or a retained publication
  result with `candidates` exists, an older binary refuses to start. To roll
  back, restore a database backup taken before the upgrade.
- **Executions forward client tools.** A submission may carry native `tools`
  and `tool_choice`. Core forwards them to the provider, runs no tool loop and
  records the tool call as the attempt's `tool_calls` finish. Only tools the
  caller executes are forwarded, including Responses `local_shell`,
  `apply_patch`, `computer`, `computer_use_preview`, a `shell` with a `local`
  environment and a `namespace` of such tools, and dated Messages `bash_*`,
  `text_editor_*`, `computer_*`, `computer_toolset_*`, `memory_*` and
  `browser_toolset_*` versions. Refused before dispatch, with a message that
  the request needs a tenant-owned (BYOK) provider credential:
  provider-executed tools (web search, code execution, a hosted shell
  container, file search, MCP, `tool_search` and other provider-defined
  tools, also inside a `namespace`), top-level members outside each API's
  documented, non-provider-side set (such as `plugins`, `enable_search`,
  `service_tier`, `prompt`, `container`, `mcp_servers`,
  `web_search_options`), provider file references, and Responses reasoning
  items that name a stored ID without their encrypted content. Any
  `background` other than false or null is also refused; false or null is
  admitted on every protocol. `anthropic-beta`
  values outside a short allowlist are dropped rather than forwarded, so a
  Claude Code request is admitted.
  [Executions](specs/protocol/executions/README.md)
- **Executions `beta.3` receipt usage.** The Executions contract moves to
  `executions/1.0.0-beta.3`. Each attempt's `usage` adds `input_tokens`
  (all input: the sum of the two buckets when the cache split is known, and
  still reported when it is not), `cache_write_tokens` (part of
  `uncached_input_tokens`), `reasoning_tokens` (part of `output_tokens`),
  `web_search_requests`, `media_input_tokens` and `media_output_tokens`, each null
  when the provider does not report it or reports it inconsistently, never
  clamped. Beta.2 requests are refused, and strict beta.2 readers cannot
  decode beta.3 receipts, so upgrade clients and the gateway together. Stored executions and their IDs carry over.
  [Executions](specs/protocol/executions/README.md#usage-counts)
- **Executions replay reasoning to its producing credential.** A stateless
  Codex turn that replays encrypted Responses `reasoning` items no longer fails
  after admission. Core records which upstream credential and model produced
  each encrypted reasoning item when a successful attempt's receipt commits,
  for 30 days and per tenant, and a next turn waits briefly for a producing
  turn that is still committing. It sends a replayed item to that credential and
  model and drops it, with the item IDs paired with it, for any other target,
  including Chat Completions and Messages fallbacks, instead of failing the
  execution. The receipt and the request identity are unchanged.
  The SQLite and PostgreSQL store formats move to
  `m20261209_000013_gateway_sqlite_reasoning_provenance` and
  `m20261209_000014_gateway_postgres_reasoning_provenance`; the previous
  formats upgrade in place, and an older binary cannot open an upgraded store.
  [Executions](specs/protocol/executions/README.md#submit-and-return-native-output)

### Added

- `bitrouter serve` can route Responses, Messages and Chat Completions through
  another Core's Executions API. A file-configured or Control-published provider
  uses its own remote tenant credential and can pin an immutable deployment.
  [Gateway behavior](specs/behavior/gateway/README.md#executions-upstream)

- **Configurations without generation defaults.** A tenant configuration,
  including a Control deployment publication, may set
  `"generation_defaults": null`. Core then fills no omitted output limit or
  temperature, so a deployment forwards the caller's native body as sent. A
  Messages provider still receives Core's `max_tokens: 4096` fallback when the
  request has no output limit, because that protocol requires one.
  [Control](specs/protocol/control/README.md#deployments)
- **Deployment candidates.** A Control deployment publication, its operation
  recovery and its replay now return `candidates`: for each `deployment_refs`
  entry, at the same position, the provider, upstream model, configured
  account, upstream credential and exact credential revision it names.
  Tenants see these references, including operator-pool credentials and
  admission profiles of fallback candidates, so they can price each attempt;
  they carry IDs, never secrets. Part of the unreleased `control/1.0.0-beta.2`.
  [Control](specs/protocol/control/README.md#deployments)
- **Executions caller cancel.** `PUT /v1beta/executions/{id}/cancel` stops the
  caller's running execution: Core makes no further send, stops reading the
  provider and settles it `cancelled` with `caller_cancelled` failure evidence
  and the provider usage reported so far. Cancelling settled work returns its
  state, and a provider terminal validated just after the cancel still wins.
  Cancel is best effort on the instance running the execution. Part of the
  unreleased `executions/1.0.0-beta.3`: a cancellation Core starts itself is now
  `platform_fault`, never `caller_cancelled`, and receipts committed before
  this change, which recorded Core-side cancels as `caller_cancelled`, read as
  `platform_fault`. [Executions](specs/protocol/executions/README.md#caller-cancel)
- **Delegated Executions recovery.** An audit reader issued for the submitting
  principal with `"recovery": true` can fence that principal's executions as
  well as read them, including after the submitting credential is revoked or
  the tenant is suspended or deleting. Readers issued without it, the default,
  only read, and no reader submits. A recovery reader holds the new
  `execution.recover` permission. Its fences are not capped, so issue it only
  to the service that settles the owner's work. A gateway that has stored a
  recovery reader cannot be downgraded to a binary that predates it.
  [Executions](specs/protocol/executions/README.md#operations-and-authority)

## [1.0.0-beta.2]

### Gateway core and BRO

Beta.1 split BitRouter into two independently installable programs. The gateway
(`bitrouter`) holds provider credentials, routes inference and records tenant
usage. The `bitrouter-bro` package installs `bro`, which runs agents where
the workspace lives. BRO keeps thread
checkpoints, tool results and approvals on that machine, so an operator can
inspect a pending action or resume a thread. Use `bro core install` to install
a local gateway, or set `BITROUTER_ENDPOINT` to use an existing one. Each
executable has its own update command. [Installation and updates](skills/bitrouter/references/updating.md)

### Protocols and specifications

The specifications now separate wire contracts, observable gateway and BRO
behavior, and repository rules. Each protocol names its own revision,
independently of the package version. [Specification index](specs/README.md)

- **Control.** Installation administration moves to `/v1beta/control` on a
  separate listener with management credentials. Clients can discover which
  operations they may perform. Existing shared-gateway installations need to
  migrate their configuration and database layout before starting the
  single-instance gateway. [Control API](specs/protocol/control/README.md)
- **Executions.** A caller can assign an ID before submitting a generation. If
  the stream drops, it can use that ID to retrieve the outcome without issuing
  a second generation. The `executions/1.0.0-beta.2` receipt records the
  provider's finish reason for each attempt when one was observed. A Chat
  completion with an error finish is recorded as failed even if the provider
  returned HTTP 200. [Executions](specs/protocol/executions/README.md)
- **Policy and Eval.** An evaluator can test a specific routing revision and
  retain a snapshot of its results. Changing live routing requires an operator
  to publish and activate a policy revision. [Policy](specs/protocol/policy/README.md) · [Eval](specs/protocol/eval/README.md)

### Client compatibility

The gateway accepts Messages text documents and titles, Responses file URLs,
and provider file IDs. Requests with a provider file ID stay on one eligible
target without fallback. A conversion that would lose file data fails before
dispatch. [File inputs](specs/behavior/gateway/file-inputs.md)

PostgreSQL tenancy now tolerates a slow ownership check. If the gateway loses
its database lock, it stops dispatching and exits so its supervisor can restart it.

Upgrade the Rust `bitrouter-ai` and `bitrouter-sdk` crates together. Move
administration code from `OperatorClient` to `ControlClient` and handle
`DataContent::ProviderFile` in exhaustive matches. For registry readers,
remove `stable_v1` and `beta_revisions` from `ReaderPolicy`. The installed
reader selects the wire revision it supports.

## [1.0.0-beta.1]

### Changed

- Install `bitrouter` for gateway inference, model-only routing, tenant
  resources and Eval. Install `bro` for local threads, workspace approvals,
  agent delegation and ACP. Both packages ship as `1.0.0-beta.1`.
- `bitrouter update` replaces the executable. Run `bitrouter restart` to drain
  in-flight requests and start the updated gateway. BRO updates independently.
- Configure named model routers with `policy/1.0.0-beta.1` source documents.
  Policy publication requires an expected digest. Access-control policies use
  their own namespace.
- Eval subjects, results and frozen snapshots use `eval/1.0.0-beta.1`. Tenant
  model-Policy evidence binds the installation, tenant, configuration revision,
  immutable Policy revision and selected name. An authorized operator
  explicitly activates a Policy revision.
- The gateway serves current-format SQLite, PostgreSQL and MySQL datasets
  using the selected backend. Offline snapshot, verify and restore operate
  on current-format SQLite gateway data.

## [1.0.0-alpha.36]

### Added

- Publish lightweight AI contracts and the service SDK with optional Axum and
  HTTP/2 support, protected tenancy APIs, and ordered generation evidence.

### Fixed

- Qualify redundant Chat token details and narrowly supported usage metadata
  without changing billing quantities, pricing inputs, or retained receipts.

### Changed

- **Breaking (Rust APIs, next alpha release):** add the private ordered
  `GenerationProtocol::GenerateContent` and `ProtocolEnd::GenerateContentFinished`
  variants. Consumers with exhaustive matches must handle them when upgrading
  `bitrouter-ai` and `bitrouter-sdk` together. Technical usage also adds
  `Protocol::GenerateContent` and `Source::GenerateContentChunk`; resource
  dispatch adds `ResourcePutRequest::V3`. These are closed-enum source changes.
  The existing three protocol wire
  values are unchanged. This separate, discovered tenancy operation does not
  restore the retired public Google routes or provider registrations.

- **Breaking (Rust APIs):** `StreamPart::ToolCallEnd` explicitly seals complete
  tool arguments. Consumers must preserve it through conversion and handle it
  in exhaustive matches; partial arguments cannot become executable tools.

- **Breaking (macOS):** officially release and test Apple Silicon (`arm64`)
  only. Retire Intel macOS artifacts across full, gateway and shared gateway
  distributions.

## [1.0.0-alpha.35]

### Added

- Publish `bitrouter-registry`, the shared Registry v1 validation, feed sync,
  identity reconciliation, native selector, and exact pricing library.
- Support Registry v1 source selection, complete source-bound caches, background
  refresh, and atomic routing updates with recoverable compatibility errors.
- Add opt-in PostgreSQL coordination for shared gateway authority, admission,
  idempotency, budgets, leases, recovery, and settlement across `bro` processes.

- Native BRO ACP v1 and draft v2 via bare `bro acp serve --model MODEL`, backed
  by the daemon's existing ThreadService. Unexpected disconnect preserves work
  and pending approval; cancel retains a paused queue, while close durably
  cancels every accepted input and waits for native cleanup. Runtime format 7
  preserves 2/3/4/5/6 reads. Explicit external-agent proxy commands retain their path.

### Fixed

- Update the locked TLS dependencies to rustls 0.23.46 and the internal archive
  helper to ZIP 9.0.5 for published security fixes. Replace the yanked
  chacha20 0.10.1 dependency with 0.10.2.

### Changed

- Upgrade ACP schema to 1.10.2 with the matching SDK and Conductor 3.0.0,
  retaining stable v1 and draft v2 support.

- **Breaking (Rust APIs):** Consolidate gateway, core, harness, TUI and telemetry
  implementations in `bitrouter`; retire the `bitrouter-orchestrator`,
  `bitrouter-tui` and `bitrouter-telemetry` packages. `bitrouter-ai` now contains
  lightweight public contracts, and `bitrouter-sdk` is the HTTP/streaming service
  client. ACP host consumers use `bitrouter::harness::acp` under `harness`;
  agent configuration lives in `bitrouter::config::agent`. Existing YAML, wire
  behavior and full-product CLI commands are preserved. See
  [the AI contract guide](crates/bitrouter-ai/README.md)
  and [SDK guide](crates/bitrouter-sdk/README.md) for replacement imports and
  the independent gateway profile.

- **Breaking:** remove native Gemini Generate Content HTTP endpoints, upstream codec, and Rust protocol variant. Metered `google` now uses the official Chat Completions endpoint with bearer `GEMINI_API_KEY`.
- Retire `google-ai` subscription inference, Vertex Express, and bundled Gemini CLI routing. Active native configs fail with migration guidance; older catalogs quarantine retired entries. Saved credentials and historical records remain intact, with unsupported replay rejected. No automatic subscription-to-metered billing migration occurs.
- Google Chat tool signatures carry credential-bound replay proof; clients must preserve each tool call’s `extra_content` in subsequent requests. Explicit cache references and unverified constraints are rejected.

## [1.0.0-alpha.33](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.32...v1.0.0-alpha.33)


### ⛰️ Features

- *(code)* Make slash launcher the primary control ([#935](https://github.com/bitrouter/bitrouter/pull/935)) - ([343d8f9](https://github.com/bitrouter/bitrouter/commit/343d8f984838d0eee3699910ad9a4a5cc4012f1b))
- *(extensions)* [**breaking**] Add native request-check host ([#923](https://github.com/bitrouter/bitrouter/pull/923)) - ([750d618](https://github.com/bitrouter/bitrouter/commit/750d618ad4235adefaaa33e4d864ef61169440fd))

### ⚙️ Miscellaneous Tasks

- Sync registry catalog ([#937](https://github.com/bitrouter/bitrouter/pull/937)) - ([27574c5](https://github.com/bitrouter/bitrouter/commit/27574c5fea312035cacea5ad2db6a5081bc007ec))


## [1.0.0-alpha.32](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.31...v1.0.0-alpha.32)


### ⛰️ Features

- *(router)* Add named routers and preset migration ([#916](https://github.com/bitrouter/bitrouter/pull/916)) - ([022f8aa](https://github.com/bitrouter/bitrouter/commit/022f8aa3de2d75d6567b55e08fee405f41ba93a5))
- *(tui)* Add supervised background agent control deck ([#927](https://github.com/bitrouter/bitrouter/pull/927)) - ([4ac3d62](https://github.com/bitrouter/bitrouter/commit/4ac3d620a0ac0ae7377095cde742b1e60b4a32b3))
- Add router request checks and receipts ([#919](https://github.com/bitrouter/bitrouter/pull/919)) - ([2b01d2e](https://github.com/bitrouter/bitrouter/commit/2b01d2e6eab72274fb4b3571534fb5c9e656746b))

### 🐛 Bug Fixes

- *(tui)* Cancel deck jobs before exit cleanup ([#928](https://github.com/bitrouter/bitrouter/pull/928)) - ([6c94e60](https://github.com/bitrouter/bitrouter/commit/6c94e6013f3a5699232a4aaad544d49fb9c9472a))
- Make saved and running config state explicit ([#918](https://github.com/bitrouter/bitrouter/pull/918)) - ([78b6911](https://github.com/bitrouter/bitrouter/commit/78b69112c70bf9fe1f78cb4104790f7faba115ec))

### ⚙️ Miscellaneous Tasks

- Sync registry catalog ([#929](https://github.com/bitrouter/bitrouter/pull/929)) - ([cea232d](https://github.com/bitrouter/bitrouter/commit/cea232dc73b3f676f06f2e9800d59642633cc352))
- Sync registry catalog ([#920](https://github.com/bitrouter/bitrouter/pull/920)) - ([9dabc10](https://github.com/bitrouter/bitrouter/commit/9dabc10e6d414db9698ee3a7561ead9482bfc1e9))
- Sync registry catalog ([#915](https://github.com/bitrouter/bitrouter/pull/915)) - ([1521a60](https://github.com/bitrouter/bitrouter/commit/1521a6063afc79ef8ca534f6dec82936ac943196))


## [1.0.0-alpha.31](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.30...v1.0.0-alpha.31)


### ⛰️ Features

- *(acp)* Add checkpoints and assessment revisions ([#903](https://github.com/bitrouter/bitrouter/pull/903)) - ([ad2bab7](https://github.com/bitrouter/bitrouter/commit/ad2bab71968e40752fe175433b23fd2098307c81))
- *(acp)* Persist canonical session trajectories ([#902](https://github.com/bitrouter/bitrouter/pull/902)) - ([17116a2](https://github.com/bitrouter/bitrouter/commit/17116a25e58c15f5965e2072be80de9436e36748))
- *(cli)* [**breaking**] Rename the invocation to `bro` - ([23cc164](https://github.com/bitrouter/bitrouter/commit/23cc164452fe844b04919aeb93e05a83286d775c))
- *(config)* Add provider header policies ([#910](https://github.com/bitrouter/bitrouter/pull/910)) - ([9691d84](https://github.com/bitrouter/bitrouter/commit/9691d849f4bf9813d412491e20d6c97419e7d600))
- *(control)* Add remote router administration ([#901](https://github.com/bitrouter/bitrouter/pull/901)) - ([a88ce8e](https://github.com/bitrouter/bitrouter/commit/a88ce8e2d6fba3e2c4359287d22e046224eb9616))
- *(evolution)* Add checkpoint TS routing ([#907](https://github.com/bitrouter/bitrouter/pull/907)) - ([94a3fb3](https://github.com/bitrouter/bitrouter/commit/94a3fb3d7103ad96cfdb2a43a2d8c68a9def68d7))
- *(mcp)* Add native skills gateway support ([#912](https://github.com/bitrouter/bitrouter/pull/912)) - ([b1cd8f3](https://github.com/bitrouter/bitrouter/commit/b1cd8f334b68999df7354071327afcc4c8188592))
- *(registry)* Automate canonical model lifecycle ([#876](https://github.com/bitrouter/bitrouter/pull/876)) - ([34fb604](https://github.com/bitrouter/bitrouter/commit/34fb60465975a99c8c4d28822cbefb88ec52d4f1))
- *(tui)* Adopt native scrollback ([#904](https://github.com/bitrouter/bitrouter/pull/904)) - ([b8ed285](https://github.com/bitrouter/bitrouter/commit/b8ed2854197a4a3d3dfb8ea4b20ff110420828bb))
- *(tui)* Replace dashboard with conversation - ([6589188](https://github.com/bitrouter/bitrouter/commit/65891881df6b4584a154955bb05c80cc29427351))
- *(tui)* Improve scrollback and transcript rendering ([#899](https://github.com/bitrouter/bitrouter/pull/899)) - ([a59bd6b](https://github.com/bitrouter/bitrouter/commit/a59bd6b3fe1537138d1ae88ddda1839b3673dfa9))

### 🐛 Bug Fixes

- *(codex)* Preserve ACP tools through Responses ([#892](https://github.com/bitrouter/bitrouter/pull/892)) - ([6f10d52](https://github.com/bitrouter/bitrouter/commit/6f10d52808ebf95ba98969f2652a998b13841c5e))
- *(update)* Delegate managed installs ([#898](https://github.com/bitrouter/bitrouter/pull/898)) - ([72384d2](https://github.com/bitrouter/bitrouter/commit/72384d2926b3c573eb5c4f380fa3e458430d074a))

### 🚜 Refactor

- *(mcp)* Remove OSS origin server ([#913](https://github.com/bitrouter/bitrouter/pull/913)) - ([862a398](https://github.com/bitrouter/bitrouter/commit/862a398018309f79852c1395d75e0224c5b46047))

### 📚 Documentation

- Correct MCP spend report command ([#911](https://github.com/bitrouter/bitrouter/pull/911)) - ([9b5e581](https://github.com/bitrouter/bitrouter/commit/9b5e581dbb95f0cd3b888303433d722b87f0bc01))

### ⚙️ Miscellaneous Tasks

- Sync registry catalog ([#914](https://github.com/bitrouter/bitrouter/pull/914)) - ([f1f29db](https://github.com/bitrouter/bitrouter/commit/f1f29db0d78bcd20669558f304c30a28e1c34a80))


- **Breaking (MCP): remove the OSS first-party origin server.** The
  `bitrouter-mcp` crate, `bro mcp serve`, `bro mcp install`, daemon
  `/mcp-control` endpoint, and automatic `bitrouter_skills` injection are
  removed. Local agents operate BitRouter through the shipped Agent Skill and
  structured `bro` CLI. The upstream MCP client/gateway, aggregate `/mcp`,
  Skills-over-MCP relay/cache, server-side tool loop, and `bro mcp check`
  remain.

- **Breaking (CLI): the invocation is now `bro`.** `bitrouter <cmd>` becomes
  `bro <cmd>`. Only the invocation changed — the product, crate, npm package,
  Homebrew tap, `bitrouter.yaml`, `~/.bitrouter`, `BITROUTER_*` environment
  variables, `brk_` key prefix, and telemetry identifiers keep their names.
  Shell, PowerShell, npm, and Homebrew installers additionally create a
  deprecated `bitrouter` alias; invoking it prints one migration note on
  stderr while preserving structured stdout. The alias is installer-only,
  release archives contain `bro`, and the alias is removed in 1.0.0.

## [1.0.0-alpha.30](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.29...v1.0.0-alpha.30)


### ⛰️ Features

- *(cli)* Unify ACP lifecycle surfaces ([#885](https://github.com/bitrouter/bitrouter/pull/885)) - ([63b05b8](https://github.com/bitrouter/bitrouter/commit/63b05b874db10ba29fb73d3c923e99a5c329757d))

### 🐛 Bug Fixes

- *(sdk)* Deduplicate server-tool stream usage ([#895](https://github.com/bitrouter/bitrouter/pull/895)) - ([4c01593](https://github.com/bitrouter/bitrouter/commit/4c01593e82aada654e024079026797da93bce7fb))


## [1.0.0-alpha.29](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.28...v1.0.0-alpha.29)


### ⛰️ Features

- *(cli)* Complete searchable ACP onboarding ([#888](https://github.com/bitrouter/bitrouter/pull/888)) - ([ef2c13a](https://github.com/bitrouter/bitrouter/commit/ef2c13a8185cc736f86c7837d86e2ed9bc22325a))

### 🐛 Bug Fixes

- *(sdk)* Preserve routed cache usage ([#893](https://github.com/bitrouter/bitrouter/pull/893)) - ([94a5ee9](https://github.com/bitrouter/bitrouter/commit/94a5ee9855be917b1a9d839cee24d8ee41271483))


## [1.0.0-alpha.28](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.27...v1.0.0-alpha.28)


### ⛰️ Features

- *(acp)* Headless permission policy and output formats ([#866](https://github.com/bitrouter/bitrouter/pull/866)) - ([878178a](https://github.com/bitrouter/bitrouter/commit/878178a45d84a805d0ae1a489ecf60f79f575a6a))
- *(acp)* Read harness authentication from the protocol ([#860](https://github.com/bitrouter/bitrouter/pull/860)) - ([205f5d1](https://github.com/bitrouter/bitrouter/commit/205f5d149bb01bd5b601aa20d7064209fe5b379f))
- *(acp)* Harden v1 controller routing ([#853](https://github.com/bitrouter/bitrouter/pull/853)) - ([d97924e](https://github.com/bitrouter/bitrouter/commit/d97924e78c7dab7c6fdf93c779014583e079b97e))
- *(acp)* Add controller identity and session routing ([#852](https://github.com/bitrouter/bitrouter/pull/852)) - ([d392008](https://github.com/bitrouter/bitrouter/commit/d3920084d0f8ddc8ac0d9ef1d1994e2b2d2b9908))
- *(acp)* Add multi-session controller ([#849](https://github.com/bitrouter/bitrouter/pull/849)) - ([d6e9327](https://github.com/bitrouter/bitrouter/commit/d6e93272a70a3ecc6b807848a4447188296f6513))
- *(acp)* Rebuild the ACP agent surface and add the chat TUI ([#816](https://github.com/bitrouter/bitrouter/pull/816)) - ([f3f86ab](https://github.com/bitrouter/bitrouter/commit/f3f86ab2d47bf560a85a0ca57055458958512914))
- *(actions)* [**breaking**] One table for status, list_models, route ([#869](https://github.com/bitrouter/bitrouter/pull/869)) - ([956f394](https://github.com/bitrouter/bitrouter/commit/956f39489456dec937393b204d44c039157fc68d))
- *(chat)* Resolve slash commands against the actions table ([#880](https://github.com/bitrouter/bitrouter/pull/880)) - ([61dd773](https://github.com/bitrouter/bitrouter/commit/61dd77333a91f7aab01647b0ae7d8625d3039ffe))
- *(cli)* Operate trajectory history - ([87695fb](https://github.com/bitrouter/bitrouter/commit/87695fb5a60715cfbc657b58a4b960155c49065d))
- *(eval)* Publish trajectory operations - ([3c250db](https://github.com/bitrouter/bitrouter/commit/3c250db59629e95b365bcdbe3f3877a165ddfabc))
- *(eval)* Add generic route evaluation workflow ([#763](https://github.com/bitrouter/bitrouter/pull/763)) - ([4b86a51](https://github.com/bitrouter/bitrouter/commit/4b86a5134d5c5e239c5b4ae8097f9da243ec2de7))
- *(eval)* Make policy locks the routing source ([#762](https://github.com/bitrouter/bitrouter/pull/762)) - ([ef3fb69](https://github.com/bitrouter/bitrouter/commit/ef3fb6993605351dabc635e5a7bab89ca4937907))
- *(launch)* Route every catalog harness ([#781](https://github.com/bitrouter/bitrouter/pull/781)) - ([5cefa6d](https://github.com/bitrouter/bitrouter/commit/5cefa6da240cddbd5763f6eb04ec3b4750125798))
- *(mcp)* [**breaking**] Drop the complete tool from the origin server ([#875](https://github.com/bitrouter/bitrouter/pull/875)) - ([be7e21c](https://github.com/bitrouter/bitrouter/commit/be7e21c8209040ec4b866e0a7d1c23181bd6d5b8))
- *(mcp)* Upgrade to stable rmcp 3.1 for MCP 2026-07-28 ([#760](https://github.com/bitrouter/bitrouter/pull/760)) - ([5536fe5](https://github.com/bitrouter/bitrouter/commit/5536fe525829ec51d373ac611ae89d1fed449dfc))
- *(observability)* [**breaking**] Live router view and hosted launch ([#803](https://github.com/bitrouter/bitrouter/pull/803)) - ([25f69b7](https://github.com/bitrouter/bitrouter/commit/25f69b71f5660253c7ee46874b460370e954060d))
- *(optimize)* Add agentic workflow loop ([#777](https://github.com/bitrouter/bitrouter/pull/777)) - ([6b0e73e](https://github.com/bitrouter/bitrouter/commit/6b0e73e5c68992eda45d755a799b24cfde2a3351))
- *(policy)* Route models by reasoning effort ([#804](https://github.com/bitrouter/bitrouter/pull/804)) - ([fa402d4](https://github.com/bitrouter/bitrouter/commit/fa402d489ace1ecd7d7f5ac5bc01577b35ea8958))
- *(policy)* Route agent workflows by predicted role ([#790](https://github.com/bitrouter/bitrouter/pull/790)) - ([05fedf9](https://github.com/bitrouter/bitrouter/commit/05fedf9437a0d3c7beacd517b69c5fc590d47777))
- *(policy)* Add trajectory progress guard - ([8f03e48](https://github.com/bitrouter/bitrouter/commit/8f03e4801caa74d2dbb7fe40161b2c71baa91733))
- *(policy)* Harden cost-aware workflow routing ([#768](https://github.com/bitrouter/bitrouter/pull/768)) - ([185c5a1](https://github.com/bitrouter/bitrouter/commit/185c5a1aa792c63990e5bba78e462104e1e42fe6))
- *(policy)* Generalize agent trace routing ([#757](https://github.com/bitrouter/bitrouter/pull/757)) - ([2722d77](https://github.com/bitrouter/bitrouter/commit/2722d77bc9f6d184e6dd37e5cd769ac48de93b70))
- *(registry)* Add agents and runtimes as a primitive pair ([#879](https://github.com/bitrouter/bitrouter/pull/879)) - ([f8c09b1](https://github.com/bitrouter/bitrouter/commit/f8c09b154256b704082aa20d89de1380b07e74f1))
- *(router)* Add shadow classifier bakeoff ([#865](https://github.com/bitrouter/bitrouter/pull/865)) - ([d77d52d](https://github.com/bitrouter/bitrouter/commit/d77d52d50969f8a6a6c4d9961827601b4782620a))
- *(router)* Freeze routing measurement ([#862](https://github.com/bitrouter/bitrouter/pull/862)) - ([c2f7c78](https://github.com/bitrouter/bitrouter/commit/c2f7c783122b3f70b02f797622ca0fef09784bce))
- *(skills)* [**breaking**] Unify discovery and conform to SEP-2640 ([#870](https://github.com/bitrouter/bitrouter/pull/870)) - ([7ee79ea](https://github.com/bitrouter/bitrouter/commit/7ee79eab35700d02bd3b6e795b0f5aafab36a64d))
- *(skills)* [**breaking**] Serve over MCP (SEP-2640), cut installer ([#770](https://github.com/bitrouter/bitrouter/pull/770)) - ([afeb3ab](https://github.com/bitrouter/bitrouter/commit/afeb3ab50d663199843cc1984fbfc0bf4de02814))
- *(substrate)* Detach/reattach session robustness ([#743](https://github.com/bitrouter/bitrouter/pull/743)) - ([9fb7f92](https://github.com/bitrouter/bitrouter/commit/9fb7f92a588608c424e73ee5dea28d1475244fc9))
- *(trajectory)* Reduce replayable health - ([53114b4](https://github.com/bitrouter/bitrouter/commit/53114b404e66202aa35340db4a547cd4c5e75bdd))
- *(trajectory)* Add durable event ledger - ([41ef9ad](https://github.com/bitrouter/bitrouter/commit/41ef9ad3a892df40c5ebf47e6b38555b98318171))
- Optimize routes from observed history ([#833](https://github.com/bitrouter/bitrouter/pull/833)) - ([9fa7a4c](https://github.com/bitrouter/bitrouter/commit/9fa7a4c9973164bf2cb9b5f7339476b365888254))
- Publish bitrouter/auto as the router slug ([#788](https://github.com/bitrouter/bitrouter/pull/788)) - ([8b702eb](https://github.com/bitrouter/bitrouter/commit/8b702eb9376ea10025e5d4f1643a23e14f9e4565))
- Guide @auto workflow optimization ([#779](https://github.com/bitrouter/bitrouter/pull/779)) - ([bbca8ec](https://github.com/bitrouter/bitrouter/commit/bbca8eca2185bc036fb3d6ab3974dc1f07cfca59))
- Add MCP registry discovery (mcp search/list/add) ([#759](https://github.com/bitrouter/bitrouter/pull/759)) - ([6096874](https://github.com/bitrouter/bitrouter/commit/60968740e275e2ee84cc42f94dd184a775592d64))
- Add cache-aware routing, Terminus 2 identity, and Claude bridge ([#717](https://github.com/bitrouter/bitrouter/pull/717)) - ([0a4f3ee](https://github.com/bitrouter/bitrouter/commit/0a4f3ee9b93958a3f6fc9725c1dbad334545a8f7))

### 🐛 Bug Fixes

- *(auth)* Preserve fallback semantics - ([6f6185d](https://github.com/bitrouter/bitrouter/commit/6f6185d13522d3f496c9d54e7b72d7a035e5f657))
- *(auth)* Redact extension failures - ([1a41c85](https://github.com/bitrouter/bitrouter/commit/1a41c85206327c76982e479880e393bf67cc14e4))
- *(chat)* Show the session log when a launch fails ([#857](https://github.com/bitrouter/bitrouter/pull/857)) - ([6ca6e60](https://github.com/bitrouter/bitrouter/commit/6ca6e60066c1e0bb8955b3a65a544bb49cb650b8))
- *(cli)* Onboard into the default ACP TUI ([#886](https://github.com/bitrouter/bitrouter/pull/886)) - ([d357ee9](https://github.com/bitrouter/bitrouter/commit/d357ee9a0370238ceb0ad4a6b6ba006a966b30da))
- *(cli)* Harden trajectory operations - ([9ea8d4a](https://github.com/bitrouter/bitrouter/commit/9ea8d4a314880cdbef4eeafbe87a1de48b18b9cc))
- *(config)* Make server.log_level set the log filter ([#806](https://github.com/bitrouter/bitrouter/pull/806)) - ([6c90156](https://github.com/bitrouter/bitrouter/commit/6c9015690342fbae8d661aa8676fea149d7cb0a9))
- *(daemon)* Authenticate restart kill target - ([ba3a5a4](https://github.com/bitrouter/bitrouter/commit/ba3a5a45c4d86b2c275a6bde1c7ba52aac5695cf))
- *(daemon)* Await restart process exit - ([159270e](https://github.com/bitrouter/bitrouter/commit/159270e0d3f5dd5670d6972c66e61c997461eb16))
- *(db)* Normalize anchored SQLite URLs on Windows - ([7193cd9](https://github.com/bitrouter/bitrouter/commit/7193cd92c403034a1e1c5d9f78b4f77a4b124358))
- *(eval)* Preserve unguarded policy subjects - ([2fffd8f](https://github.com/bitrouter/bitrouter/commit/2fffd8f7d311e97c33017b1eb5e06eab63010a85))
- *(eval)* Scope trajectory decision credit - ([9bb038f](https://github.com/bitrouter/bitrouter/commit/9bb038fcf77607f1dec3eb4f733ac4c129462ff3))
- *(launch)* Say `launch:` not `spawn:` in console output ([#798](https://github.com/bitrouter/bitrouter/pull/798)) - ([ea92378](https://github.com/bitrouter/bitrouter/commit/ea923785ad598dd853fd95778f74a4cc296fbf74))
- *(pipeline)* Settle routing failures - ([3db74eb](https://github.com/bitrouter/bitrouter/commit/3db74ebabb75c545c868adcfaedc69923edfe1df))
- *(policy)* Bind progress guard evidence - ([fcbbacc](https://github.com/bitrouter/bitrouter/commit/fcbbacc1bbb792b798773a5d169420a95dbfaa79))
- *(policy)* Make runtime mode authoritative ([#761](https://github.com/bitrouter/bitrouter/pull/761)) - ([a44a6c8](https://github.com/bitrouter/bitrouter/commit/a44a6c87f0a9da357d44eb5cca57e70914c8381c))
- *(protocol)* Preserve Anthropic tool extension fields ([#774](https://github.com/bitrouter/bitrouter/pull/774)) - ([119cd0f](https://github.com/bitrouter/bitrouter/commit/119cd0f0935d9d77beeae9d8671b14c817bb1a96))
- *(responses)* Budget shutdown drain per batch - ([5b13538](https://github.com/bitrouter/bitrouter/commit/5b13538fe66c3894c59120bbcb5f111c7fb89f6e))
- *(responses)* Drain after slow reconciler shutdown - ([06b25fa](https://github.com/bitrouter/bitrouter/commit/06b25fad4b1012ee17dce6ec96a150f28a49b523))
- *(responses)* Close continuation safety gaps - ([8028ef2](https://github.com/bitrouter/bitrouter/commit/8028ef24d2a0a732b25b1d619dc0b99114eebeb8))
- *(responses)* Require graceful reconciliation - ([82ed064](https://github.com/bitrouter/bitrouter/commit/82ed064f6f532304185fe4b49db637a6911cbc07))
- *(responses)* Fence continuation reconciliation - ([e964467](https://github.com/bitrouter/bitrouter/commit/e964467fc72104711f26fc7313025c2b7c391da3))
- *(responses)* Bound continuation ownership state - ([3a044ce](https://github.com/bitrouter/bitrouter/commit/3a044ce11b76dbbcb2dd74e8efd2447c227d9316))
- *(responses)* Close continuation publication races - ([b8c96d4](https://github.com/bitrouter/bitrouter/commit/b8c96d4f547a10c2c4a89a9b10cc715bf9fa279c))
- *(responses)* Harden continuation publication - ([c3c35b3](https://github.com/bitrouter/bitrouter/commit/c3c35b38f26f546733827fb8abdc5bda0d5f5d96))
- *(responses)* Authorize continuation on delivery - ([2b2a5e1](https://github.com/bitrouter/bitrouter/commit/2b2a5e156e72c16a18c5b5564596a1390c80cba4))
- *(responses)* Harden continuation delivery - ([371aeb2](https://github.com/bitrouter/bitrouter/commit/371aeb24f3205b755c9393cd717c5cb7f1f07dab))
- *(responses)* Bind completed continuation - ([5d1b662](https://github.com/bitrouter/bitrouter/commit/5d1b66266d1b83bb496b4d6c6e8f9cd3cb9bd7f9))
- *(responses)* Persist gateway continuation - ([7623a0f](https://github.com/bitrouter/bitrouter/commit/7623a0f846b344798ef54c5d18b16416a7452607))
- *(responses)* Preserve native continuation - ([c297c29](https://github.com/bitrouter/bitrouter/commit/c297c29c799a4f2c3035e42eaa370827cc9c5a03))
- *(responses)* Stabilize stream identity - ([f05add8](https://github.com/bitrouter/bitrouter/commit/f05add8c89c90f6d5542033c983e99cb4ce37a9b))
- *(responses)* Include response creation time - ([e84ec0d](https://github.com/bitrouter/bitrouter/commit/e84ec0d8b04d109985d123474cf39ac516180467))
- *(router)* Correct research measurement reports ([#874](https://github.com/bitrouter/bitrouter/pull/874)) - ([4fcd801](https://github.com/bitrouter/bitrouter/commit/4fcd8018d8c6141a2e08105bad894d33c8298900))
- *(sdk)* Normalize routed stream usage ([#887](https://github.com/bitrouter/bitrouter/pull/887)) - ([b26635b](https://github.com/bitrouter/bitrouter/commit/b26635b5909e1d69a59a193aa520a9832e21726f))
- *(tests)* Escape Windows database URLs in YAML - ([1b5a29f](https://github.com/bitrouter/bitrouter/commit/1b5a29f07441292ed4b48e2a587121df742bc877))
- *(tests)* Drain settlements before restart assertions - ([a621140](https://github.com/bitrouter/bitrouter/commit/a621140dbefa8521b89a9c8ba74cbb1362e21036))
- *(trajectory)* Hold continuation starts at episode head ([#829](https://github.com/bitrouter/bitrouter/pull/829)) - ([01d8892](https://github.com/bitrouter/bitrouter/commit/01d88924a38e07b1e4511c344421b036bbd0b741))
- *(trajectory)* Align start and settlement clocks - ([8c63b43](https://github.com/bitrouter/bitrouter/commit/8c63b439d77df5c371ac67cfef70cc95e1cb839b))
- *(trajectory)* Count recovery transitions - ([8738aaa](https://github.com/bitrouter/bitrouter/commit/8738aaacde94b4ef7799b107154d5f60180edcb8))
- *(trajectory)* Preserve truncated ancestry honesty - ([4677b61](https://github.com/bitrouter/bitrouter/commit/4677b61cb6789fae2ab4d0f13ee57dcf659f31f0))
- *(trajectory)* Correct outbox delivery audit - ([f582224](https://github.com/bitrouter/bitrouter/commit/f58222498ba8325807234faa4aba5e20d3750ba5))
- *(trajectory)* Bind reused evaluation - ([970952d](https://github.com/bitrouter/bitrouter/commit/970952d68cdeefc3d5ca27d884fa3deb0d1e088a))
- *(trajectory)* Stabilize failed retries - ([9bff7c7](https://github.com/bitrouter/bitrouter/commit/9bff7c7fbe7445f1cf9f4408401649be761c491d))
- *(trajectory)* Expose ancestry conflicts - ([2dc8559](https://github.com/bitrouter/bitrouter/commit/2dc8559fa525eb1da1e57557fe92ceac6d872189))
- *(trajectory)* Separate hold from tier selection - ([3625eb4](https://github.com/bitrouter/bitrouter/commit/3625eb4d6713da9b78720906106465b40aa4160f))
- *(trajectory)* Validate initial episode start - ([e5c8b71](https://github.com/bitrouter/bitrouter/commit/e5c8b715f84d08def66eb7b1e5a5ad7af2330b7b))
- *(trajectory)* Enforce replay lifecycle - ([8f57f0a](https://github.com/bitrouter/bitrouter/commit/8f57f0a2bb6143bc263b830d7e79d10c03641535))
- *(trajectory)* Bind native evidence key - ([779aa83](https://github.com/bitrouter/bitrouter/commit/779aa83ad1f6c2db14efa4819a972f3d9313920f))
- *(trajectory)* Close correlation edge cases - ([d0bc7ff](https://github.com/bitrouter/bitrouter/commit/d0bc7ff27df03db0391d0ce018dc71f75c1aed6d))
- *(trajectory)* Harden correlation runtime - ([d6700ca](https://github.com/bitrouter/bitrouter/commit/d6700cad3d787b7740d1abe595ce05dc1a6d190a))
- *(trajectory)* Harden ledger persistence - ([1316b40](https://github.com/bitrouter/bitrouter/commit/1316b403ab8242f97e9793ec95222e235b2e15bc))
- Point stale surfaces at commands that exist ([#799](https://github.com/bitrouter/bitrouter/pull/799)) - ([4eccfe9](https://github.com/bitrouter/bitrouter/commit/4eccfe9b08cb2d607cb16c482d61c24ab48bc999))
- Harden provider fallback errors ([#755](https://github.com/bitrouter/bitrouter/pull/755)) - ([0b03e2a](https://github.com/bitrouter/bitrouter/commit/0b03e2a3ed7d0abbf0ddd3755b36f22def30aa38))

### 🚜 Refactor

- *(acp)* [**breaking**] One ACP stack, from the engine to a flat chat loop ([#848](https://github.com/bitrouter/bitrouter/pull/848)) - ([4aa89a7](https://github.com/bitrouter/bitrouter/commit/4aa89a7a69e16ab4a3c20983198583bda5a68be0))
- *(acp)* Move the ACP proxy engine into bitrouter-sdk ([#793](https://github.com/bitrouter/bitrouter/pull/793)) - ([72636a2](https://github.com/bitrouter/bitrouter/commit/72636a2a011068d5f45c9e63c9665c209543a22f))
- *(docs)* Consolidate internal specs under docs/ ([#750](https://github.com/bitrouter/bitrouter/pull/750)) - ([b83775d](https://github.com/bitrouter/bitrouter/commit/b83775da9b67d0029bc6c17be76901e8effca823))
- *(policy)* Make selection trajectory-aware - ([a27548c](https://github.com/bitrouter/bitrouter/commit/a27548cecbe753d962ee668ee14c26c0152b94c5))
- *(sdk)* [**breaking**] Move the OTLP renderer out of the SDK ([#851](https://github.com/bitrouter/bitrouter/pull/851)) - ([28fe8ef](https://github.com/bitrouter/bitrouter/commit/28fe8efd788b9070cbbc11ddddf4e59728f74a5f))
- *(substrate)* Drop detach/reattach + fleet machinery ([#751](https://github.com/bitrouter/bitrouter/pull/751)) - ([641d384](https://github.com/bitrouter/bitrouter/commit/641d3844be54a8b24d37958480134ad383004d10))
- *(tui)* [**breaking**] Move all drawing into bitrouter-tui ([#830](https://github.com/bitrouter/bitrouter/pull/830)) - ([afd3b5a](https://github.com/bitrouter/bitrouter/commit/afd3b5a3610754d0e8205629d9def2dda81701ff))
- Consolidate BitRouter Cloud SDK ownership ([#846](https://github.com/bitrouter/bitrouter/pull/846)) - ([85bf264](https://github.com/bitrouter/bitrouter/commit/85bf264c27f53cec1bf5c56b7f3763475562d2da))
- Unify task-aware routing on agent_route/v1 ([#828](https://github.com/bitrouter/bitrouter/pull/828)) - ([ee4dbb2](https://github.com/bitrouter/bitrouter/commit/ee4dbb2e3930b5187828da6849af290d4e71882a))

### 📚 Documentation

- Sync status and launch docs ([#840](https://github.com/bitrouter/bitrouter/pull/840)) - ([5775cbc](https://github.com/bitrouter/bitrouter/commit/5775cbc0eea6ec4501fe7462ce4b44299b9cf3cb))
- Harden Harbor EC2 network preflight ([#838](https://github.com/bitrouter/bitrouter/pull/838)) - ([9e05f3b](https://github.com/bitrouter/bitrouter/commit/9e05f3ba21fd2f802cdb96764ce0a188ce69b298))
- Align docs with current CLI surfaces ([#802](https://github.com/bitrouter/bitrouter/pull/802)) - ([109f3ec](https://github.com/bitrouter/bitrouter/commit/109f3ece91cde14d0a248ec2141355014a63c36b))
- Correct routing surface docs ([#741](https://github.com/bitrouter/bitrouter/pull/741)) - ([735b316](https://github.com/bitrouter/bitrouter/commit/735b3162dd29264ced65d2e655fa4b47d68f188f))

### ⚡ Performance

- *(trajectory)* Bound prefix lookup cardinality - ([af531e1](https://github.com/bitrouter/bitrouter/commit/af531e188ef6954f623d950699962a3d086f9668))
- *(trajectory)* Bound prefix correlation - ([ae6baac](https://github.com/bitrouter/bitrouter/commit/ae6baaca9785c33cd50de3252127796649b9ae23))

### 🧪 Testing

- *(trajectory)* Prove progress control - ([2cf82f1](https://github.com/bitrouter/bitrouter/commit/2cf82f1f8e82453138c61d34c25bad5d3c72bdda))


- **Headless permissions and formats for `acp prompt` / `spawn -p`.** A
  headless run used to deny every `session/request_permission`; now the caller
  states the rule: `--deny-all` (still the default), `--approve-reads` (the ACP
  tool kind is `read` or `search`), `--approve-all`, and a per-tool
  `--permission-policy '{"autoApprove":[…],"autoDeny":[…],"defaultAction":…}'`
  (or `@path`). Each answer is a new NDJSON line,
  `{"type":"permission","decision":"approved"|"denied","title":…,"kind":…}`,
  and the process exits **5** when at least one request was denied and none
  approved. `--format text` prints the transcript exactly as `bitrouter chat`
  prints it to a pipe; `--format quiet` prints the assistant's text only;
  `json` (the default) is the unchanged NDJSON. The decision is made by
  `bitrouter_tui::permission::Policy` and reaches the agent through one shared
  interpreter (`chat/effects.rs`) that the interactive TUI, the piped `chat`,
  and `acp prompt` all run — the first session-verb parity between the
  terminal and the headless CLI.

- **Breaking (MCP):** the origin MCP server's `complete` tool is **removed**.
  MCP is BitRouter's control and introspection surface; running a completion is
  what the daemon's HTTP inference API is for. Use it instead — it is the
  transport built for inference, and it always had the surface the tool did
  not: streaming, the full parameter set, and the metering path.

  ```jsonc
  // before — MCP tools/call
  { "name": "complete",
    "arguments": { "model": "openai/gpt-4o",
                   "messages": [{ "role": "user", "content": "hi" }] } }
  ```

  ```bash
  # after — the daemon's HTTP API (OpenAI-shaped; /v1/messages is the
  # Anthropic-shaped twin)
  curl http://127.0.0.1:4356/v1/chat/completions \
    -H 'content-type: application/json' \
    -d '{"model":"openai/gpt-4o","messages":[{"role":"user","content":"hi"}]}'
  ```

  What remains on `bitrouter mcp serve` is `list_models`, `status`,
  `route_preview` and the skills pair: what is routable, where it would go, and
  what it has cost. The stdio profile is now `list_models` + `status` +
  `route_preview` + `skills_search` + `skills_get`; the HTTP profile is
  `list_models`, plus `status` where the backend can answer it.

  The one-line spend footer went with it. It only ever rode successful
  `complete` results; `status` reports the same figure as typed structured
  content under `spend`, from the same metering database, with `unpriced` and
  the remaining cap a footer had no room for.

  **Breaking (Rust API):** `bitrouter_mcp::backend::Backend::complete` and the
  `CompleteRequest` / `CompleteResponse` / `Usage` types are gone; `Backend` is
  now a pure port-handover trait (`status_port` + `models_port`). Also removed:
  `server::Builder::completion`, `server::CostFooter`,
  `BitrouterMcp::with_cost_footer`, `server::CompleteArgs`, and
  `ServeOptions::cost_footer`. `server::serve_stdio` loses its `cost_footer`
  parameter and now takes the handler alone. `serve_http_on`, `CloudBackend`
  and `CloudAuth` are unchanged.

- **Breaking (MCP wire, SEP-2640):** the skills extension's `resources` field
  now matches the specification the MCP Core Maintainers **accepted on
  2026-09-03**. BitRouter previously implemented an earlier draft and emitted
  entries a conforming host must refuse. Three changes:

  ```jsonc
  // before — a skill entry BitRouter published
  {
    "uri": "skill://pdf-processing/SKILL.md",
    "frontmatter": { "name": "pdf-processing", "description": "…" },
    "resources": [
      { "uri": "skill://pdf-processing/SKILL.md", "digest": "sha256:…" }
    ]
  }

  // after
  {
    "uri": "skill://pdf-processing/SKILL.md",
    "frontmatter": { "name": "pdf-processing", "description": "…" },
    "resources": [
      { "uri": "skill://pdf-processing/SKILL.md", "digest": "sha256:…",
        "size": 5120 }                 // new, REQUIRED on every entry
    ]
  }
  ```

  1. **`size` is required** on every `resources` entry — the file's raw byte
     length. It lets a host budget a skill from the listing alone, and a read
     whose length differs from `size` is now a verification failure *equivalent
     to a digest mismatch*, whether or not the digest is computed.
  2. **`resources` is required, and "dynamic" is a string marker.** The draft
     let the key be omitted to mean "generated dynamically"; the accepted
     specification requires the key and takes either the complete array or the
     literal string `"dynamic"`. An entry with neither "is invalid, and hosts
     MUST NOT load it". The gateway therefore no longer republishes an upstream
     entry that omits `resources`; it skips it, as it already skipped other
     malformed entries.
  3. **Per-skill limits are fixed**: 512 `resources` entries and 16 MiB
     (16,777,216 bytes) summed over `size`. BitRouter will not serve or
     re-publish a skill exceeding either.

  **Breaking (Rust API):** `bitrouter_sdk::mcp::skills::SkillResource` gains
  `size: u64`, and `SkillEntry::resources` changes from
  `Option<Vec<SkillResource>>` to the new `SkillResources` enum
  (`Enumerated(Vec<SkillResource>)` | `Dynamic`).

- **Breaking (CLI):** `bitrouter skills list --json` changes shape, and the
  command sees more skills than it used to. `bitrouter skills list` and the MCP
  `skills_search` tool are now one action over one report type.

  ```jsonc
  // before
  { "skills": [{ "name": "alpha", "path": "/p/.claude/skills/alpha" }] }

  // after
  { "skills": [{
      "name": "alpha",
      "description": "What alpha does",          // new
      "dir": "/p/.claude/skills/alpha",          // was `path`
      "skill_md": "/p/.claude/skills/alpha/SKILL.md",  // new
      "valid": true,                             // new
      "problem": "…"                             // new, omitted when valid
  }] }
  ```

  `path` meant the skill *directory* to the CLI and the *`SKILL.md` file* to the
  MCP tool. Neither was wrong; sharing one key for both was, so both surfaces
  now carry `dir` and `skill_md`.

  Three behaviour fixes ride along, all from collapsing three discovery rules
  over two roots into one:

  - **All three conventional layouts are listed.** `bitrouter skills list` read
    only `<root>/.claude/skills`, so a `./skills/foo` skill was invisible to it
    while the agent could see it.
  - **A skill that cannot be loaded is listed and explained**, with
    `valid: false` and a `problem`, instead of being listed unmarked by the CLI
    and dropped silently by the agent's surface. SEP-2640's `skills/list` still
    publishes only the loadable ones, which the specification requires.
  - **The MCP surfaces read the user-global root**, which only `-g` used to
    reach. An agent no longer misses a skill because of where it was installed.

- **Fixed (MCP):** a `bitrouter mcp install`-ed client now sees the skills
  tools. `mcp install` writes `["mcp", "serve"]`, but the skills and SEP-2640
  surfaces were wired only under `mcp serve --backend skills`, so an installed
  client never saw a skill. Every **stdio** profile now carries them — the
  identity argument that makes `--backend skills` stdio-only (the server is a
  subprocess of the caller whose machine it is) holds identically for stdio
  `mcp serve`. The multi-tenant HTTP profile is unchanged and still carries
  neither.

- **Breaking (CLI):** `bitrouter route --json` changes shape. `bitrouter route`
  and the MCP `route_preview` tool are now one action over one report type, and
  the report keeps `route_preview`'s richer vocabulary — it was the superset,
  and it is the one an agent reads. Duplicated keys for one fact are exactly the
  drift the unification exists to remove, so the old names are gone rather than
  deprecated.

  ```jsonc
  // before — `bitrouter route gpt-5 --json`
  {
    "model": "gpt-5",
    "resolved_via": "config",
    "chain": [{ "provider": "openai", "service_id": "gpt-5", "protocol": "openai" }]
  }

  // after
  {
    "requested_model": "gpt-5",          // was `model`
    "effective_model": "gpt-5-codex",    // new: what the policy table selects
    "effective_effort": "high",          // new, omitted when policy selects none
    "resolved_via": "config",            // now live | config | zero_config
                                         // (was live daemon | config | zero-config)
    "policy_decision": { … },            // new, omitted on the live-daemon path
    "provider_chain": [                  // was `chain`
      { "provider": "openai", "service_id": "gpt-5-codex", "api_protocol": "openai" }
                                         // `protocol` → `api_protocol`
    ],
    "estimated_cost": { … }              // new, omitted when the registry prices nothing
  }
  ```

  Migration is mechanical: `.model` → `.requested_model` (read
  `.effective_model` if you want what would actually run), `.chain` →
  `.provider_chain`, `.chain[].protocol` → `.provider_chain[].api_protocol`,
  and `.resolved_via == "live daemon"` → `"live"` / `"zero-config"` →
  `"zero_config"`. The `resolved_via` values are now the same words
  `bitrouter models --json` uses for the same fact (`live` / `config`), instead
  of two spellings that almost matched.

  Two behaviour fixes ride along. `bitrouter route` now runs the **policy
  table** in its config fallback, as `route_preview` always did — it could
  previously name a model the daemon would never pick, which is why
  `effective_model` is a separate field from `requested_model`. (The
  live-daemon path is unchanged on both surfaces: the daemon's `route` verb
  resolves the model as given, so a `live` answer reports
  `effective_model == requested_model` and no `policy_decision`.) And
  `route_preview` now resolves config **per call** instead of snapshotting it at
  `bitrouter mcp serve` start, so an edited `bitrouter.yaml` is visible to a
  long-lived MCP server, as it always was to the CLI.

- **Breaking (Rust API):** `bitrouter_mcp::capabilities::routing` is gone. The
  routing port moved to `bitrouter_mcp::actions::route` and is now typed:
  `RoutingQuery::preview(RoutePreviewArgs) -> serde_json::Value` becomes
  `RouteQuery::route(RouteInput) -> RouteReport`. `ServeOptions::routing` takes
  the new trait object.

- **Breaking (MCP tools):** the origin server's `status` and `list_models`
  tools return the same report types as `bitrouter status` and
  `bitrouter models`, and advertise them as `output_schema`.
  - `list_models` was a bare `[{ id, provider }]` that kept only the **first**
    provider of each model. It is now
    `{ models: [{ id, providers: [...] }], resolved_via: "live" | "config" }`
    — the whole fallback chain per model — with an optional `provider`
    argument (the same filter as `bitrouter models --provider`). On
    stdio + local it reads the daemon's live routing table over the control
    socket and falls back to a config parse, so it **answers with no daemon
    running**; `resolved_via` says which view it is.
  - `status` was a `GET /v1/models` in disguise (`{ listen, models, providers }`
    locally, the raw balance on cloud). It is now
    `{ running, pid?, listen?, models?, providers, socket?, spend? }`: a
    stopped daemon is `running: false`, **not a tool error**, and `spend`
    carries two independent halves — `spent` (today's locally metered
    estimate, with `unpriced` saying how partial it is) and `limit` (a
    metered account's remaining credit). It is no longer served on HTTP +
    local — nothing on that transport can read the daemon's control socket —
    and no longer carries the free-text spend footer, which is now the typed
    `spend` block (the footer is gone from the server entirely — see the
    `complete` removal above).

- `bitrouter status --json` gains `providers[]` (the distinct providers
  behind the routable models) and `spend`; `bitrouter models --json` gains
  `resolved_via`. Both are additive — every pre-existing key is unchanged.
  `bitrouter models` now prefers the running daemon's catalog, like
  `bitrouter route`, and falls back to the config parse it always used;
  standalone answers (`models`, `route`, `spawn`'s Codex preflight) now
  resolve a config the way the daemon does, so a subscription-backed
  provider (`claude-code`, `google-ai`) is no longer missing from them.

- **Breaking (Rust API):** `bitrouter_mcp::backend::{ModelInfo, StatusInfo,
  ProviderStatus}` and `Backend::{list_models, status}` are gone; `Backend`
  gains `status_port` / `models_port` (`Option<Arc<dyn StatusQuery>>` /
  `Option<Arc<dyn ModelsQuery>>`), `Builder::completion_local` is gone (its
  `models(...)` half is what survives — see the `complete` removal above), and
  `ServeOptions` gains
  `status` and `models`. `bitrouter_sdk::language_model::routing::ModelInfo`
  is the element type of the shared report and now derives `JsonSchema`,
  `PartialEq` and `Eq`.

- **Breaking (CLI):** `bitrouter skills add`, `remove`, `find`, and `update` are
  removed, along with the `bitrouter-skills` crate that backed them. Installing
  skills is the ecosystem's job — `npx skills add`, or the Claude Code / Codex
  plugin marketplaces (this repo ships as one). BitRouter **reads** the
  installed-skills directory and serves it over MCP; it does not populate it.
  That is the same line as "server, not host" applied to content lifecycle:
  BitRouter handles transport, not distribution.

  `bitrouter skills list` and `bitrouter skills init` remain. `SKILL.md` format
  support moved into the binary (`apps/bitrouter/src/skills/`), where its only
  consumers live; the git-clone, source-resolution, install-to-disk, and
  registry-client code is gone. The `--registry` / `--namespace` flags and the
  `api.bitrouter.ai` skills-hub client went with them.

- **Skills over MCP (SEP-2640).** BitRouter now serves Agent Skills as an MCP
  server and proxies them as a gateway, over stdio and Streamable HTTP alike.
  `bitrouter mcp serve --backend skills` answers `skills/list`, `skills/get`,
  `resources/list`, and `resources/read` over the installed-skills root, with
  complete `sha256:` digests per file; the existing `skills_search` /
  `skills_get` tools are unchanged and still served. The daemon's aggregate
  `POST /mcp` merges upstream skill catalogs, namespacing each under its
  configured server name (`skill://<server>/<skill-path>/SKILL.md`) so two
  upstreams publishing the same URI cannot shadow one another. BitRouter is a
  skills server and gateway, never a host: no daemon path installs skills, and
  gateway-sourced content never touches a filesystem skill-discovery path.
  The gateway is not a security boundary, and remote catalogs are daemon-scoped
  rather than caller-scoped.

- **Breaking (behaviour):** aggregate `resources/read` (`POST /mcp`) no longer
  tries each member and returns the first success. It resolves exactly one
  owning member — by skill-URI label, else by which member enumerates the URI —
  and errors when zero or several match, naming the candidates. First-success
  scanning let configuration order silently decide which upstream answered a
  URI two members both served, which is a cross-origin misroute (and the
  impersonation surface SEP-2640 names for skills). A URI that no member
  enumerates is now an error on the aggregate endpoint; read it from that
  server's direct route (`POST /mcp/{server}`) instead.

- The gateway's `initialize` now advertises the `resources` capability and
  declares the `io.modelcontextprotocol/skills` extension. Skills are read
  through `resources/read`, so a compliant client that saw no `resources`
  capability would never issue one. The extension is declared optimistically —
  upstream capabilities are discovered lazily, so the gateway cannot know at
  handshake time whether any member serves skills.

- **Breaking (Rust API):** `BenchmarkOutcomeRecord` has a new `request_id`
  field and strict reward feedback joins it to the persisted
  `CapturedIngressTrace.id`. Migrate Rust struct literals to
  `BenchmarkOutcomeRecord::new(session_key, task_id, reward)` followed by
  `.with_request_id(trace_id)` when producing reward-feedback artifacts. Older
  outcome JSONL remains serde-compatible (`request_id` defaults to absent),
  but it is analytical-only and strict feedback rejects it.

- **Breaking (policy routes):** active `policy_table` routing now uses one
  predictive route contract:
  `agent_route/v1|<task-family>|<role>|<risk>`. Exact task-family routes fall
  back to the corresponding `unknown`-family role/risk baseline, then to the
  policy default. Observed `agent_trace/v2` keys remain telemetry only. Static
  `agent_trace` routes, three-segment predictive v1 routes, and all v2
  predictive routes are rejected during config and lock validation. Regenerate
  policy locks and certificates with the current predictor contract.

  `key_strategy: agent_trace` selects this deterministic predictor; the retired
  `workflow_state` and `legacy_fingerprint` spellings are rejected.
  `adequacy.max_downgraded_requests_per_session` is rejected: session identity
  is diagnostic-only and no longer affects routing. `adequacy.explore_opening`
  is honored for source-neutral opening projections.

- **Rust API:** `PolicyKeyStrategy` now exposes only the canonical `AgentTrace`
  variant. `PolicyDecision` keeps
  `workflow_state_kind` and `workflow_identity`; `PolicyDecisionRecord` keeps
  `workflow_state` and `workflow_identity`; and `PolicyDecisionSummary` keeps
  `by_workflow_state`. Their JSON output uses canonical `trace_state`,
  `trace_identity`, and `by_trace_state` names while accepting the old JSON
  spellings on input. The matching `trace_*` accessors are available for new
  Rust callers.

## [1.0.0-alpha.27](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.26...v1.0.0-alpha.27)


### ⛰️ Features

- *(sdk)* Clarify request timing metrics ([#738](https://github.com/bitrouter/bitrouter/pull/738)) - ([a5b0730](https://github.com/bitrouter/bitrouter/commit/a5b073078c38c4d449b872cd1fb43fed9cc0bd78))
- *(tui)* Scrollable PTY panes (host scrollback + mouse forwarding) ([#734](https://github.com/bitrouter/bitrouter/pull/734)) - ([9eb1186](https://github.com/bitrouter/bitrouter/commit/9eb1186a011dd2f5036d3c9964572ee6604fabe2))
- *(tui)* Wire MCP and skills gateways into harnesses ([#732](https://github.com/bitrouter/bitrouter/pull/732)) - ([b199653](https://github.com/bitrouter/bitrouter/commit/b1996539706991407a1e5f1dc67ab59bf951f80a))
- *(tui)* Composite manager  ([#715](https://github.com/bitrouter/bitrouter/pull/715)) - ([7a72dff](https://github.com/bitrouter/bitrouter/commit/7a72dfffc997d9b7becc1cf2f77fc57573674f23))

### 🐛 Bug Fixes

- *(fleet)* Non-blocking spawn/prompt so long turns don't time out ([#737](https://github.com/bitrouter/bitrouter/pull/737)) - ([84c1e99](https://github.com/bitrouter/bitrouter/commit/84c1e992fdebf7b9379caaeecfc6cfb19c581023))
- *(sdk)* Isolate protocol request extras ([#733](https://github.com/bitrouter/bitrouter/pull/733)) - ([dffc9a9](https://github.com/bitrouter/bitrouter/commit/dffc9a9efdd872e2e69605ccfae6f27b11d8bcd4))

### 🚜 Refactor

- *(tui)* Split state.rs into a state/ module ([#730](https://github.com/bitrouter/bitrouter/pull/730)) - ([d730e8e](https://github.com/bitrouter/bitrouter/commit/d730e8e9b1e6ad17dc452c27d6816c8dc053ee3f))


## [1.0.0-alpha.26](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.25...v1.0.0-alpha.26)


### ⛰️ Features

- *(acp)* Route spawn sub-agents through daemon by default ([#705](https://github.com/bitrouter/bitrouter/pull/705)) - ([e069c8c](https://github.com/bitrouter/bitrouter/commit/e069c8cded12add2aa3d9a26f64394919e5cb562))
- *(cli)* Add cloud API command ([#718](https://github.com/bitrouter/bitrouter/pull/718)) - ([26cea96](https://github.com/bitrouter/bitrouter/commit/26cea96221250ceec0892ab2a7e71e890c675141))
- *(routing)* Adaptive, self-optimizing policy-table routing ([#710](https://github.com/bitrouter/bitrouter/pull/710)) - ([0828e7e](https://github.com/bitrouter/bitrouter/commit/0828e7ed40104272da4b6e429b05cb3e5f03079d))

### 🐛 Bug Fixes

- *(sdk)* Preserve upstream bad requests ([#716](https://github.com/bitrouter/bitrouter/pull/716)) - ([d6872ba](https://github.com/bitrouter/bitrouter/commit/d6872ba1ed73fd6d600b99c6c1a5adab063b699d))

### 🚜 Refactor

- Remove attestation, fold plugins/ into crates/ ([#701](https://github.com/bitrouter/bitrouter/pull/701)) - ([e9896fa](https://github.com/bitrouter/bitrouter/commit/e9896fa321c29f753db3b76e4bd6d684d0307cf4))
- Relocate bitrouter-mcp crate under crates/ ([#704](https://github.com/bitrouter/bitrouter/pull/704)) - ([a01a118](https://github.com/bitrouter/bitrouter/commit/a01a1184bf7ebaf352c082897bdd1b6d0be3fd30))


## [1.0.0-alpha.25](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.24...v1.0.0-alpha.25)


### ⚙️ Miscellaneous Tasks

- Refresh Rust dependencies and MSRV ([#699](https://github.com/bitrouter/bitrouter/pull/699)) - ([f7ad755](https://github.com/bitrouter/bitrouter/commit/f7ad75509b5a7195f279f93dbcad0e66c52e0a60))


## [1.0.0-alpha.24](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.23...v1.0.0-alpha.24)


### 🐛 Bug Fixes

- *(sdk)* Preserve streaming preflight errors ([#696](https://github.com/bitrouter/bitrouter/pull/696)) - ([24d9ecf](https://github.com/bitrouter/bitrouter/commit/24d9ecf51ce4343c9d97e33a00dedf4e82cffbaf))
- *(update)* Detect npm installs in self-updater ([#689](https://github.com/bitrouter/bitrouter/pull/689)) - ([0cb6ce2](https://github.com/bitrouter/bitrouter/commit/0cb6ce2f40284d169e16114bb2e0c59f577b07aa))
- Record canonical stream timing and OTEL latency ([#697](https://github.com/bitrouter/bitrouter/pull/697)) - ([639ec9b](https://github.com/bitrouter/bitrouter/commit/639ec9b3ed9f0548102108d49699d99a34cb2740))


## [1.0.0-alpha.23](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.22...v1.0.0-alpha.23)


### ⛰️ Features

- *(agents)* Add pi-acp to the ACP catalog ([#685](https://github.com/bitrouter/bitrouter/pull/685)) - ([c12f5d8](https://github.com/bitrouter/bitrouter/commit/c12f5d842932d1fb843dc218fbdf81662d6e3248))
- *(providers)* Add SuperGrok BYO subscription ([#676](https://github.com/bitrouter/bitrouter/pull/676)) - ([ad266c7](https://github.com/bitrouter/bitrouter/commit/ad266c7bf13aa480e9f02ea46e7f9716f88fc4cf))
- Ship Claude Code and Codex agent plugins ([#683](https://github.com/bitrouter/bitrouter/pull/683)) - ([6ea6458](https://github.com/bitrouter/bitrouter/commit/6ea6458926e0bde62ffd55415d4cd2460c7af34a))
- Add AWS Bedrock, Azure, Vertex built-in providers ([#647](https://github.com/bitrouter/bitrouter/pull/647)) - ([6b92fcf](https://github.com/bitrouter/bitrouter/commit/6b92fcf612ee5eff54e426f7ba8b50a023002caa))

### 🐛 Bug Fixes

- *(sdk)* Preserve token limits and upstream errors ([#692](https://github.com/bitrouter/bitrouter/pull/692)) - ([495b1e9](https://github.com/bitrouter/bitrouter/commit/495b1e9aa4de4e79f877ca2d7fda0cf88bffad65))


## [1.0.0-alpha.22](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.21...v1.0.0-alpha.22)


### ⛰️ Features

- Configurable upstream HTTP timeouts ([#662](https://github.com/bitrouter/bitrouter/pull/662)) - ([88d1e4d](https://github.com/bitrouter/bitrouter/commit/88d1e4da5a774bf44a7e569be2fda3e60dd47c7a))

### 🐛 Bug Fixes

- *(messages)* Drop unsigned reasoning on Anthropic wire ([#669](https://github.com/bitrouter/bitrouter/pull/669)) - ([d78ddec](https://github.com/bitrouter/bitrouter/commit/d78ddec4a3bc05e11c60e00f64874387fbdccb38))


## [1.0.0-alpha.21](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.20...v1.0.0-alpha.21)


### ⛰️ Features

- Make registry dist runtime-only ([#641](https://github.com/bitrouter/bitrouter/pull/641)) - ([733bf7f](https://github.com/bitrouter/bitrouter/commit/733bf7f576607dd5e47ca0853e241df531e3468e))
- Refactor registry provider variants ([#639](https://github.com/bitrouter/bitrouter/pull/639)) - ([0436241](https://github.com/bitrouter/bitrouter/commit/04362417b9821b715d9c858789083534cf302a3b))

### 🐛 Bug Fixes

- Preserve stream error settlement ([#656](https://github.com/bitrouter/bitrouter/pull/656)) - ([4e1df77](https://github.com/bitrouter/bitrouter/commit/4e1df77805a6f91a1607d44035ab1fea2e82d988))


## [1.0.0-alpha.20](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.19...v1.0.0-alpha.20)


### ⛰️ Features

- *(cli)* Spawn codex agent ([#631](https://github.com/bitrouter/bitrouter/pull/631)) - ([27b5bae](https://github.com/bitrouter/bitrouter/commit/27b5baecccd20ace3cf3bb211ff5a577a7cbc4a7))
- *(cli)* Route `update` through the JSON output layer ([#620](https://github.com/bitrouter/bitrouter/pull/620)) - ([a2edc3f](https://github.com/bitrouter/bitrouter/commit/a2edc3f409627cd595ffe9429196ec4648ad40ae))
- *(cli)* JSON output layer with a uniform error envelope ([#610](https://github.com/bitrouter/bitrouter/pull/610)) - ([df6e3cc](https://github.com/bitrouter/bitrouter/commit/df6e3cc487bba9e60461828c86a028656a619e21))
- *(server-tools)* Built-in web_fetch tool (BYOK) ([#612](https://github.com/bitrouter/bitrouter/pull/612)) - ([ba5308d](https://github.com/bitrouter/bitrouter/commit/ba5308df77cf8457812b93af6ff557a8c8f24728))
- *(server-tools)* Add Tavily web_search backend, drop Perplexity ([#608](https://github.com/bitrouter/bitrouter/pull/608)) - ([6579faa](https://github.com/bitrouter/bitrouter/commit/6579faa122381208b5b4902b8c59b1429fd640e6))
- *(server-tools)* Built-in web_search with BYOK backends ([#603](https://github.com/bitrouter/bitrouter/pull/603)) - ([7ebc572](https://github.com/bitrouter/bitrouter/commit/7ebc572ef33cb902a8a1ecea2b7d351a1300c4c1))
- *(update)* Add bitrouter update self-updater ([#607](https://github.com/bitrouter/bitrouter/pull/607)) - ([2b95d0c](https://github.com/bitrouter/bitrouter/commit/2b95d0c941930c8a7b10c58e33b5c66e2db16e4d))

### 🐛 Bug Fixes

- *(codex)* Harden Codex spawn checks ([#632](https://github.com/bitrouter/bitrouter/pull/632)) - ([e2264d6](https://github.com/bitrouter/bitrouter/commit/e2264d636e35689a4ac4366c421836cf4c43ed72))
- *(config)* Don't expand ${VAR} inside YAML comments ([#609](https://github.com/bitrouter/bitrouter/pull/609)) - ([7628d98](https://github.com/bitrouter/bitrouter/commit/7628d9855412da2a51e07ac11fe31a8b3510850e))
- *(observe)* Stop the settle span double-counting as a telemetry event ([#605](https://github.com/bitrouter/bitrouter/pull/605)) - ([2453112](https://github.com/bitrouter/bitrouter/commit/2453112f6e7703186c67cb1ae1f8578a5548084f))

### 📚 Documentation

- Align docs with current CLI ([#637](https://github.com/bitrouter/bitrouter/pull/637)) - ([29a693d](https://github.com/bitrouter/bitrouter/commit/29a693d9e97913b516449f9cfe11908d35c6af82))

### ⚙️ Miscellaneous Tasks

- Migrate registry into OSS dist ([#636](https://github.com/bitrouter/bitrouter/pull/636)) - ([afdb4b7](https://github.com/bitrouter/bitrouter/commit/afdb4b7f68723456efa804e1d2760ed103a59a84))


## [1.0.0-alpha.19](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.18...v1.0.0-alpha.19)


### ⛰️ Features

- *(cli)* Wait for daemon readiness on start; auto-start it on spawn ([#597](https://github.com/bitrouter/bitrouter/pull/597)) - ([7d6c85d](https://github.com/bitrouter/bitrouter/commit/7d6c85d5f06ce718dbe63c68f0a9c0ff5d7d1f2f))
- *(telemetry)* Live account-bearer refresh + $lib/$screen_name attributes ([#598](https://github.com/bitrouter/bitrouter/pull/598)) - ([b0f45e8](https://github.com/bitrouter/bitrouter/commit/b0f45e827e787d031d92d8f61770f636a1136475))


## [1.0.0-alpha.18](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.17...v1.0.0-alpha.18)


### ⛰️ Features

- *(claude-code)* Route Claude Code traffic to a dedicated subscription provider ([#593](https://github.com/bitrouter/bitrouter/pull/593)) - ([15fde63](https://github.com/bitrouter/bitrouter/commit/15fde6346c209e4f864d0b35e573006588765022))
- *(messages)* Preserve thinking-block signature through the streaming round-trip ([#592](https://github.com/bitrouter/bitrouter/pull/592)) - ([4d76676](https://github.com/bitrouter/bitrouter/commit/4d766767a29cc90149c919a3197e24d47bebad4a))
- *(observe)* Opt-in first-party telemetry export ([#588](https://github.com/bitrouter/bitrouter/pull/588)) - ([e95977f](https://github.com/bitrouter/bitrouter/commit/e95977f4fc4e484aa1311d17510a97ae26a67dca))
- *(providers)* Source built-ins from the registry snapshot ([#591](https://github.com/bitrouter/bitrouter/pull/591)) - ([e58c623](https://github.com/bitrouter/bitrouter/commit/e58c62332d74e402553ebba78939634dc5212f9b))
- *(registry)* Registry-backed model resolution ([#589](https://github.com/bitrouter/bitrouter/pull/589)) - ([fa4083e](https://github.com/bitrouter/bitrouter/commit/fa4083ec5789cb970a5e291786609ef9f8005e00))
- *(spawn)* Launch coding agents through BitRouter via `bitrouter spawn` ([#584](https://github.com/bitrouter/bitrouter/pull/584)) - ([5ca7ac8](https://github.com/bitrouter/bitrouter/commit/5ca7ac8c823d0b5d7f85f89d8d18b1dbcdc0cef0))
- *(telemetry)* Account-authenticated exports + anonymous opt-out ([#596](https://github.com/bitrouter/bitrouter/pull/596)) - ([d6406dd](https://github.com/bitrouter/bitrouter/commit/d6406ddfbb939beddb9e5cb9f4b504eb7f62f4ab))
- Read the existing Claude Code session for Claude subscription auth ([#590](https://github.com/bitrouter/bitrouter/pull/590)) - ([a720eb2](https://github.com/bitrouter/bitrouter/commit/a720eb231faab462de5c9b8929f67323772b0d3f))

### 🐛 Bug Fixes

- *(claude-code)* Detect subscription traffic by the agent-profile beta ([#594](https://github.com/bitrouter/bitrouter/pull/594)) - ([d528b47](https://github.com/bitrouter/bitrouter/commit/d528b47420dc941e77484cb1f8f8c9155a680858))


## [1.0.0-alpha.17](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.15...v1.0.0-alpha.17)


### ⛰️ Features

- *(attestation)* NEAR confidential-inference verification (L1 + L1.5) ([#563](https://github.com/bitrouter/bitrouter/pull/563)) - ([9dc0a1d](https://github.com/bitrouter/bitrouter/commit/9dc0a1d9cea18b74f7ee112c85e5968545957103))
- *(config)* JSON Schema + config validate for IaC ([#575](https://github.com/bitrouter/bitrouter/pull/575)) - ([8ab2382](https://github.com/bitrouter/bitrouter/commit/8ab2382240964dbbdb7804c808d4c22eead3b672))
- *(fusion)* Multi-model deliberation server tool + alias ([#574](https://github.com/bitrouter/bitrouter/pull/574)) - ([c7bfac9](https://github.com/bitrouter/bitrouter/commit/c7bfac9482d86287e8c44d789f532edc16516e62))
- *(mcp)* Answer the MCP initialize/ping handshake at the gateway ([#561](https://github.com/bitrouter/bitrouter/pull/561)) - ([43d1365](https://github.com/bitrouter/bitrouter/commit/43d1365fce758f4fb2b4ea528d01ef55fdd92d82))
- *(sdk)* Expose server-tool usage for observability ([#568](https://github.com/bitrouter/bitrouter/pull/568)) - ([5eaf1c3](https://github.com/bitrouter/bitrouter/commit/5eaf1c35d399d6e84f8fd0cd9c644a0f6d1cf17b))

### 🐛 Bug Fixes

- *(attestation)* [**breaking**] Pin & assert TDX base MRs ([#567](https://github.com/bitrouter/bitrouter/pull/567)) ([#578](https://github.com/bitrouter/bitrouter/pull/578)) - ([62e412c](https://github.com/bitrouter/bitrouter/commit/62e412cd5b035b7b4e379cb14829f9d4c599bfec))
- *(attestation)* Enforce DCAP TCB status floor ([#573](https://github.com/bitrouter/bitrouter/pull/573)) - ([5193bf9](https://github.com/bitrouter/bitrouter/commit/5193bf9cece32e1ae006e876e180d73d0c8e7356))
- *(chat)* Buffer streamed tool call until name arrives ([#577](https://github.com/bitrouter/bitrouter/pull/577)) - ([ab02eb6](https://github.com/bitrouter/bitrouter/commit/ab02eb6ddc4fd56110f5d7038b5b19830bb588ea))

### 🚜 Refactor

- *(server-tools)* Move advisor/sub-agent into the SDK ([#576](https://github.com/bitrouter/bitrouter/pull/576)) - ([5ffe7b1](https://github.com/bitrouter/bitrouter/commit/5ffe7b13b0d808f45b82a70cc73f8450e5965114))


## [1.0.0-alpha.15](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.14...v1.0.0-alpha.15)


### ⛰️ Features

- *(server-tools)* Router-executed server-side tool loop ([#555](https://github.com/bitrouter/bitrouter/pull/555)) - ([e41e1ce](https://github.com/bitrouter/bitrouter/commit/e41e1cef6481929918f001ca1ec4e54e95d99988))
- *(server-tools)* Replace owned provider-defined tools on inject ([#559](https://github.com/bitrouter/bitrouter/pull/559)) - ([df70e12](https://github.com/bitrouter/bitrouter/commit/df70e1260891f1694c802d32b319a66686bd2c17))
- *(server-tools)* Pass ToolContext to RouterToolset ([#558](https://github.com/bitrouter/bitrouter/pull/558)) - ([bffff57](https://github.com/bitrouter/bitrouter/commit/bffff57506fec640f6aa8e25d48094fd78a01127))
- Protocol-native routing ([#554](https://github.com/bitrouter/bitrouter/pull/554)) - ([197f812](https://github.com/bitrouter/bitrouter/commit/197f8126a108abd30a2b9f02cb59d9b0028b54d4))


## [1.0.0-alpha.14](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.13...v1.0.0-alpha.14)


### 🐛 Bug Fixes

- *(chat)* Drop provider-defined tools (no chat wire form) ([#553](https://github.com/bitrouter/bitrouter/pull/553)) - ([b0b4ef3](https://github.com/bitrouter/bitrouter/commit/b0b4ef365d83d9a5f2ee380067320ff5303d9f2c))


## [1.0.0-alpha.13](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.12...v1.0.0-alpha.13)


### ⛰️ Features

- *(language-model)* LanguageModelV3 parity for the canonical IR ([#548](https://github.com/bitrouter/bitrouter/pull/548)) - ([610ee27](https://github.com/bitrouter/bitrouter/commit/610ee2788f0496cf7268dd5244b7676543de9303))
- *(metering)* Context-tier ("staged") pricing ([#551](https://github.com/bitrouter/bitrouter/pull/551)) - ([0464703](https://github.com/bitrouter/bitrouter/commit/04647033f11f3e908178b354482bd1333ee289eb))

### 🐛 Bug Fixes

- *(protocol)* Don't fragment streamed tool calls ([#552](https://github.com/bitrouter/bitrouter/pull/552)) - ([e140b2f](https://github.com/bitrouter/bitrouter/commit/e140b2fb105de59b600104ed0f1019cad66d1cc9))


## [1.0.0-alpha.12](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.11...v1.0.0-alpha.12)


### ⛰️ Features

- *(mcp)* Origin MCP server for BitRouter ([#526](https://github.com/bitrouter/bitrouter/pull/526)) ([#530](https://github.com/bitrouter/bitrouter/pull/530)) - ([aa71d4c](https://github.com/bitrouter/bitrouter/commit/aa71d4c3bf571cae64c2a50ed1bf54603328f8f2))

### 🐛 Bug Fixes

- *(protocol)* Translate tool_choice across protocols ([#549](https://github.com/bitrouter/bitrouter/pull/549)) - ([8e60ce5](https://github.com/bitrouter/bitrouter/commit/8e60ce5e9e855d13f9d82e1381bafd4fcd0564bf))


## [1.0.0-alpha.11](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.10...v1.0.0-alpha.11)


### ⛰️ Features

- *(capabilities)* Extend Capability vocabulary (tools, reasoning, web_search, logprobs) ([#536](https://github.com/bitrouter/bitrouter/pull/536)) - ([e369f2e](https://github.com/bitrouter/bitrouter/commit/e369f2e184832c877f42bbb7b0673b9f38f3ef06))

### 🐛 Bug Fixes

- *(pipeline)* Run non-streaming requests to completion ([#538](https://github.com/bitrouter/bitrouter/pull/538)) - ([5528e3e](https://github.com/bitrouter/bitrouter/commit/5528e3e33fff495ee17ab41d1dc35962f5a6f2e8))
- *(stream)* Bill prompt tokens on client disconnect ([#537](https://github.com/bitrouter/bitrouter/pull/537)) - ([f0dc0f0](https://github.com/bitrouter/bitrouter/commit/f0dc0f0cddd55e79ff8304287ab5593f2fb8ccbd))


## [1.0.0-alpha.10](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.9...v1.0.0-alpha.10)


### ⛰️ Features

- *(capabilities)* Capability-aware routing primitives + typed structured-output fields (B4) ([#528](https://github.com/bitrouter/bitrouter/pull/528)) - ([e4fee7c](https://github.com/bitrouter/bitrouter/commit/e4fee7c85b9a7e134152cce3cf412d958183e419))
- *(observe)* [**breaking**] Forward cloud span attrs + content capture ([#535](https://github.com/bitrouter/bitrouter/pull/535)) - ([2c7edd3](https://github.com/bitrouter/bitrouter/commit/2c7edd3a54014d59c5048424ae828f9011b68a3e))
- *(sdk)* Surface MCP upstream 401/403 auth challenges (UpstreamAuth) ([#534](https://github.com/bitrouter/bitrouter/pull/534)) - ([f81a322](https://github.com/bitrouter/bitrouter/commit/f81a3221fa1918bf750612cb2c615bc4d59e67b4))
- *(sdk)* Implement VirtualModel priority/cascade strategy ([#521](https://github.com/bitrouter/bitrouter/pull/521)) - ([6b06d94](https://github.com/bitrouter/bitrouter/commit/6b06d94ac1d0a1f47cd463fd6d76b41b4c44732f))

### 🐛 Bug Fixes

- [**breaking**] Pre-1.0 security audit fixes + dead-code cleanup ([#523](https://github.com/bitrouter/bitrouter/pull/523)) - ([44ec022](https://github.com/bitrouter/bitrouter/commit/44ec02299a8df495ba4dbbb19408a39da9e3e55d))

### 🚜 Refactor

- *(cli)* [**breaking**] Subcommand cleanup (placeholders + auth) ([#524](https://github.com/bitrouter/bitrouter/pull/524)) - ([c2f5fef](https://github.com/bitrouter/bitrouter/commit/c2f5fefbcf91315b117a4739c2e3a912088a3331))


## [1.0.0-alpha.9](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.8...v1.0.0-alpha.9)


### ⛰️ Features

- *(providers)* Claude & Codex OAuth subscriptions ([#519](https://github.com/bitrouter/bitrouter/pull/519)) - ([6983051](https://github.com/bitrouter/bitrouter/commit/6983051e5dc93b4b9bfb9ddcf1e26a2f1c29f8d7))


## [1.0.0-alpha.8](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.7...v1.0.0-alpha.8)


### ⛰️ Features

- *(sdk)* [**breaking**] Per-target Messages auth scheme (x-api-key | Bearer) ([#516](https://github.com/bitrouter/bitrouter/pull/516)) - ([da10012](https://github.com/bitrouter/bitrouter/commit/da10012e4db97db650ccd69c8ac243ef2172e511))


## [1.0.0-alpha.7](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.6...v1.0.0-alpha.7)


### ⛰️ Features

- *(skills)* [**breaking**] Converge marketplace.json on Claude Code native schema ([#512](https://github.com/bitrouter/bitrouter/pull/512)) - ([0f83a39](https://github.com/bitrouter/bitrouter/commit/0f83a399fa21c414a4c55c6c0e4e93001aac6d43))

### 🐛 Bug Fixes

- *(cli)* Correct auth login --scope help to namespace-read ([#513](https://github.com/bitrouter/bitrouter/pull/513)) - ([b420fc1](https://github.com/bitrouter/bitrouter/commit/b420fc1d347a73e97558d5c4133d2c318bbc17e4))


## [1.0.0-alpha.6](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.5...v1.0.0-alpha.6)


### ⛰️ Features

- *(cloud-sdk)* Namespace-scoped management client + CLI ([#508](https://github.com/bitrouter/bitrouter/pull/508)) - ([f4ff599](https://github.com/bitrouter/bitrouter/commit/f4ff599cd2927d56c163b5281162b92b62fdfdcb))
- *(messages)* Integrate Opus 4.8 Messages API parameters ([#509](https://github.com/bitrouter/bitrouter/pull/509)) - ([c768b50](https://github.com/bitrouter/bitrouter/commit/c768b508f6374e861566ab1ba94e546a0ed1a30d))
- *(observe)* [**breaking**] Split otel feature into transport sub-features ([#506](https://github.com/bitrouter/bitrouter/pull/506)) - ([dcb3830](https://github.com/bitrouter/bitrouter/commit/dcb3830a1612b8284a092798ec0247543b4c622b))
- *(skills)* Skills gateway client — bitrouter-skills crate + CLI ([#511](https://github.com/bitrouter/bitrouter/pull/511)) - ([5de0786](https://github.com/bitrouter/bitrouter/commit/5de0786a811a0eedaf77ba981fd64f418350cee7))


## [1.0.0-alpha.5](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.4...v1.0.0-alpha.5)


### ⛰️ Features

- *(guardrails)* [**breaking**] Plugin + per-account rule resolution ([#503](https://github.com/bitrouter/bitrouter/pull/503)) - ([ee06962](https://github.com/bitrouter/bitrouter/commit/ee069621f1b56eaecc45d54b9409b69ce3383d92))
- *(observe)* [**breaking**] GenAI-semconv trace hierarchy + outbound traceparent ([#495](https://github.com/bitrouter/bitrouter/pull/495)) - ([d05fd5c](https://github.com/bitrouter/bitrouter/commit/d05fd5cbd155f3d798ac70c0b341b00176ff9c55))
- *(sdk)* [**breaking**] Streaming gen_ai.response.id via StreamPart::ResponseStarted ([#500](https://github.com/bitrouter/bitrouter/pull/500)) - ([4432941](https://github.com/bitrouter/bitrouter/commit/44329412689e41aca16b743f452b689c8e22d998))

### 🚜 Refactor

- *(sdk)* [**breaking**] Rename API protocols to spec names ([#504](https://github.com/bitrouter/bitrouter/pull/504)) - ([820ec67](https://github.com/bitrouter/bitrouter/commit/820ec675f56b7ae4b537829b4297fbee65c5274f))


## [1.0.0-alpha.4](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.3...v1.0.0-alpha.4)


### ⛰️ Features

- *(bitrouter)* Windows support for the daemon control surface ([#490](https://github.com/bitrouter/bitrouter/pull/490)) - ([9a960df](https://github.com/bitrouter/bitrouter/commit/9a960df6e8e65555e62db979fb1cfd19e5330609))
- *(sdk/mcp)* Expose headers, set_caller, evict for auth ([#494](https://github.com/bitrouter/bitrouter/pull/494)) - ([7bf6e76](https://github.com/bitrouter/bitrouter/commit/7bf6e76efc9ceecfcaf3da80efc5bedfb0a184f8))

### 🐛 Bug Fixes

- *(sdk/anthropic)* Fold cache buckets into prompt_tokens (Usage subset contract) ([#492](https://github.com/bitrouter/bitrouter/pull/492)) - ([5ee6921](https://github.com/bitrouter/bitrouter/commit/5ee6921a3125f6d2245338f23bff98640b71d1cc))


## [1.0.0-alpha.3](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.2...v1.0.0-alpha.3)


### ⛰️ Features

- *(cli)* Bitrouter cloud subcommand for /v1/* management ([#489](https://github.com/bitrouter/bitrouter/pull/489)) - ([c0dc761](https://github.com/bitrouter/bitrouter/commit/c0dc761b824777c8b3e36483a3328746e525c824))
- *(cli)* OAuth 2.0 device-flow auth subcommand ([#480](https://github.com/bitrouter/bitrouter/pull/480)) - ([f5cba27](https://github.com/bitrouter/bitrouter/commit/f5cba270795ace61eec682eee449c60fe2e11c7b))
- *(mcp)* Aggregation + caching + SSE + sampling-deny ([#484](https://github.com/bitrouter/bitrouter/pull/484)) - ([f1ab313](https://github.com/bitrouter/bitrouter/commit/f1ab313582bc92655c9eec9c27524a0622e3e063))
- *(observe)* Migrate to OpenTelemetry with multi-tenant attribution ([#475](https://github.com/bitrouter/bitrouter/pull/475)) - ([be513cf](https://github.com/bitrouter/bitrouter/commit/be513cf631b121a86fe57decc4ef89509802e73f))
- Bitrouter-cloud SDK + LLM provider with OAuth or API-key onboarding ([#486](https://github.com/bitrouter/bitrouter/pull/486)) - ([35e8894](https://github.com/bitrouter/bitrouter/commit/35e8894a461088a78540b7536c50137a1703d414))
- PKCE OAuth login for Anthropic and OpenAI Codex ([#481](https://github.com/bitrouter/bitrouter/pull/481)) - ([62d3b29](https://github.com/bitrouter/bitrouter/commit/62d3b29855039c51828a35e003a454cac457df18))

### 🐛 Bug Fixes

- *(bitrouter)* Drop duplicate reqwest dep entry ([#485](https://github.com/bitrouter/bitrouter/pull/485)) - ([d65fd1b](https://github.com/bitrouter/bitrouter/commit/d65fd1b6a2a3389f4707676de658c8a40a8488fb))


## [1.0.0-alpha.2](https://github.com/bitrouter/bitrouter/compare/v1.0.0-alpha.1...v1.0.0-alpha.2)


### ⛰️ Features

- *(routing)* Multiple accounts per provider — failover + load-balance ([#473](https://github.com/bitrouter/bitrouter/pull/473)) - ([a248fd3](https://github.com/bitrouter/bitrouter/commit/a248fd3644b08aebbde8b64f24bfe05716a536e0))
- *(sdk)* Structured outputs (response_format) for all 4 protocols ([#472](https://github.com/bitrouter/bitrouter/pull/472)) - ([8d4dc54](https://github.com/bitrouter/bitrouter/commit/8d4dc542e65f28ab751b38c1633839d8e9e4c243))
- *(sdk)* Add RouterOptions to opt out of built-in routes ([#478](https://github.com/bitrouter/bitrouter/pull/478)) - ([c548527](https://github.com/bitrouter/bitrouter/commit/c5485279531f351d4ebd2422435c4fb968bc9bb1))
- *(sdk)* Derive JsonSchema on wire types ([#467](https://github.com/bitrouter/bitrouter/pull/467)) ([#469](https://github.com/bitrouter/bitrouter/pull/469)) - ([901ec3e](https://github.com/bitrouter/bitrouter/commit/901ec3e83fdbbe689f3943cee46de2a3c0f46cdb))

### 🐛 Bug Fixes

- *(daemon)* Re-apply built-in provider catalog on file reload ([#476](https://github.com/bitrouter/bitrouter/pull/476)) - ([0bd11aa](https://github.com/bitrouter/bitrouter/commit/0bd11aaf84bf115fd6e9bfd4315400b33dfff166))

### 🚜 Refactor

- *(db)* Sea-orm migrations + all backends, no concrete driver ([#474](https://github.com/bitrouter/bitrouter/pull/474)) - ([f6a28dd](https://github.com/bitrouter/bitrouter/commit/f6a28dd78b52f1d038de2538b2a699e82d388888))
