# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- **Emulated hosted sandbox tools.** With the new `server_tools.sandbox`
  section, the gateway runs Responses `shell` (container environment) and
  Messages `code_execution_20260120` or later in a sandbox the operator brings
  (Docker or a compatible CLI) instead of the vendor's container, so any
  routed model can serve them. Clients see the hosted items and a reusable
  container id, and a Responses `container_auto` request continues in the
  container of its context (the last replayed `shell_call`, else the
  response `previous_response_id` continues) when it still resolves; each
  upstream model gets the native or function tools it was trained on;
  containers are suspended between calls and destroyed after an
  idle TTL. `max_containers`, `max_containers_per_user` and
  `max_concurrent_commands` bound the containers and the commands running at
  once; a new container beyond a limit evicts the least recently used idle
  container once the new one exists, as many as it takes after a limit is
  lowered, and fails only when none is idle. A container stays in use
  until its request ends, streamed or not, so it is kept between the
  request's rounds. Every read from the sandbox is bounded, and text editor
  views keep `output_cap`. Commands of any length run, and a `bash` command
  that ends its shell reports the shell's exit status. A call's commands
  stop before the tool loop gives up on the call, so a call with more
  commands than slots reports each one, those that never started as
  timeouts. Patches bound the work of finding their lines and run it off
  the async workers. The text editor and patches refuse files over a
  million lines, and at most two of them work on file text at once across
  the gateway.
  Replayed history is inverted
  to exactly what the upstream produced, without stored transcripts. When
  the model calls the client's own tools beside sandbox tools in one turn,
  the sandbox calls run and show as hosted items, and only the client's calls
  return to be answered; the replayed turn reaches the upstream whole. A
  forced `tool_choice` of the hosted tool forces each target's own tool, and
  a round of other router tools after sandbox work keeps the sandbox's
  30-minute budget. Every command, editor operation and patch run in a
  container emits a `sandbox operation` span event, whose command text
  follows telemetry content capture (off by default), and
  `BITROUTER_SANDBOX_COMMAND_JSONL` appends one JSON line per operation with
  its full command, through a bounded queue whose overflow is dropped and
  counted. A streaming client's disconnect kills its running
  commands, and a command or file write cut short on its way into the
  sandbox runs nothing and leaves the file as it was; a non-streaming
  request runs to completion, as every one does. A container paused or
  stopped while its record says running is resumed when Docker or Podman
  refuses to run a script in it and `inspect` confirms the state, and only
  the refused script runs again.
  Configuration with a sandbox is rejected under tenancy. See the
  [guide](docs/hosted-sandbox-tools.md) and the [specification](specs/behavior/gateway/hosted-sandbox-tools.md).
- **Native client tool dialect flags.** The default-false compatibility opt-ins
  `responses.client_shell` (local-environment `shell` and `apply_patch`) and
  `messages.client_bash_editor` (`bash_20250124` and `text_editor_20250728`)
  declare which native client tools a selected target accepts, for
  [hosted sandbox tools](specs/behavior/gateway/hosted-sandbox-tools.md#upstream-dialects).
  Registry declarations require `responses.client_shell.v1` or
  `messages.client_bash_editor.v1`. The published catalog does not set them
  yet: earlier readers skip any interface that carries them, which would drop
  every Anthropic offer's only interface, so first-party offers turn them on
  after a release that reads them has shipped. Configured providers can opt in
  now. The flags grant no tool capability and change no admission or
  passthrough; writers omit them when false.
- Anthropic's Resumable Messages beta works through the gateway when client and
  upstream both speak Messages. Streams keep `incomplete` and `replayed`,
  complete responses keep `incomplete_content`, and a stream that pauses inside
  a thinking block still delivers its token. A request with a resumption token
  goes to one model, provider and account without fallback, or is refused.
  `POST /v1/messages/count_tokens` accepts `resumption`.

### Changed

- **Release archives ship a `NOTICE`.** It carries the attribution of
  OpenAI Codex (Apache-2.0), from which the hosted sandbox's `apply_patch`
  code derives. The cargo-dist archives and the manual gateway archives both
  include it beside `LICENSE`.
- **Gateway stores gain the sandbox container registry.** The new
  `sandbox_containers` table records each hosted sandbox container's owner,
  protocol, driver handle, lifecycle state, expiry and accumulated seconds per
  state for the [hosted sandbox tools](specs/behavior/gateway/hosted-sandbox-tools.md#container-registry).
  The SQLite and PostgreSQL store formats move to
  `m20261224_000019_gateway_sqlite_sandbox` and
  `m20261224_000020_gateway_postgres_sandbox`, after the managed Files
  formats; the previous formats upgrade in place, and an older binary cannot
  open an upgraded store.
- **Breaking:** replace the `plugins` section of `bitrouter.yaml` with typed
  `telemetry` and `access_policy` sections. A configuration that still contains
  `plugins` fails to load. Move `plugins.bitrouter-telemetry.telemetry` to
  `telemetry.first_party`, its `otel` and `receipt_latency` blocks to
  `telemetry.otel` and `telemetry.receipt_latency`, and
  `plugins.bitrouter-policy.policy_dir` to `access_policy.dir`. Delete other
  entries. Unknown telemetry fields are now errors, and so is enabling both
  `telemetry.first_party` and `telemetry.otel`. A relative `access_policy.dir`
  resolves from the configuration directory, not the working directory.
  Environment variables do not change. `bitrouter config validate` no longer
  returns `ignored_config`. Rust hosts use `Config::telemetry` and
  `Config::access_policy` in place of `Config::plugins`.

### Removed

- **Breaking:** remove the `skills`, `agents` and `decision_model.pricing`
  settings from `bitrouter.yaml`. The gateway checked them, and listed agent
  names, but had no other use for them. Configurations that still contain one
  now fail to load with an unknown field error, so delete these keys before
  upgrading. Move custom ACP adapters to a separate file and pass it with
  `bro acp serve --config FILE`. Rust hosts lose the `config::skills` and
  `config::agent` modules, `DecisionPricing` and the matching struct fields.
- **Breaking:** remove `bitrouter agents list` and the control API route
  `GET /v1beta/control/diagnostics/agents`. They only listed names from the
  removed `agents` setting. Use `bro acp list` to inspect ACP adapters. The
  Control contract moves to `control/1.0.0-beta.4`. Clients require an exact
  version, so upgrade remote CLIs, SDK clients and the server together. The SDK
  loses `ControlClient::agents`, `Action::Agents` and the agents report types.

### Security

- **Breaking:** an API key bound to an access policy that is not loaded is now
  refused with 403. Such keys previously ran with no restrictions, for example
  when the policy file or its directory setting was missing or misspelled.
  Before upgrading, check that every policy named by `bitrouter key sign
  --policy` exists, or sign a new key without one.
- **Breaking:** an access-policy file with an unknown field now fails to load.
  A misspelled restriction such as `allowed_model` was previously ignored.

### Fixed

- Messages requests keep the member order of each tool and of `output_config`.
  The order used to change between identical requests, which could miss the
  prompt cache.
- Messages answers from a Messages upstream keep their native stop fields.
  Streams no longer drop `stop_details` or turn a `stop_sequence` stop into
  `end_turn`. The matched `stop_sequence` is returned, and `stop_details` keeps
  every member instead of only `category` and `explanation`. Complete responses
  now always include both fields, null when there is nothing to report.
- **Streaming router tool loops number Responses output once.** A streaming
  Responses client of a router tool loop (such as hosted sandbox tools) whose
  Responses upstream assigns item ids got `response.failed`
  (`upstream_invalid_response`) on the loop's second turn, because each upstream
  turn numbers its output from zero. The loop now forwards native output
  positions only for the first turn up to its first call, so later turns and
  parallel calls are numbered densely by the client encoder.
- **Router tool loops stop forcing a tool after the first round.** A forced
  `tool_choice` (`required`, Messages `any`, or a named router tool such as
  an MCP tool) was resent on every turn of the server tool loop, so a
  compliant model could only call tools until the iteration cap truncated the
  response. After a round of router calls, later turns now get `auto`; a
  choice naming one of the client's tools is kept.
- **Router tool loop turns cut short return no router calls.** A
  non-streaming response whose turn ended without permission to run tools
  (`length`, a content filter) returned that turn whole, with raw router
  calls the client never declared, such as an MCP tool call, while a stream
  dropped them unless the turn also called a client tool. Both now return
  the turn's text and the client's own calls without the router's calls.
- **Truncated router tool loop responses hold no unanswered calls.** A
  non-streaming response cut off at the iteration cap returned the turn's
  raw router calls without results, which a client replaying it sent
  upstream unanswered; at the consecutive-error cap a natively rendered round
  appeared twice. Such responses now end as the stream does: the last turn's
  text once, without calls that did not run.
- **Executions receipts classify native client calls as `tool_calls`.** A
  completed Responses output ending in a client `shell_call`, `apply_patch_call`
  or `computer_call` was receipted with `finish_reason: stop`, unlike the
  codec's own finish; it now records `tool_calls`. `bitrouter-ai` gains
  `conversion::protocol::responses::has_client_call`.
- Messages requests with Anthropic's `thread` field now fail with HTTP 400 and
  `thread_unsupported_request` before any provider is called. Previously the
  field was forwarded or dropped. A continued thread then failed with HTTP 502,
  or was answered from its last message alone after a fallback or on another
  protocol. Tool runners in the official SDKs, which use threads by default,
  recover by sending the full conversation.

## [1.0.0-beta.9](https://github.com/bitrouter/bitrouter/compare/v1.0.0-beta.8...v1.0.0-beta.9)


### ⛰️ Features

- *(tenancy)* Allow deployments without a fixed execution count ([#1193](https://github.com/bitrouter/bitrouter/pull/1193)) - ([6af5369](https://github.com/bitrouter/bitrouter/commit/6af53695390d1425f02275d3d43a39c8c41cc58c))

### 🐛 Bug Fixes

- *(gateway)* Refuse strict Messages tools on Google ([#1187](https://github.com/bitrouter/bitrouter/pull/1187)) - ([47798c4](https://github.com/bitrouter/bitrouter/commit/47798c4617c6c2027e3ffd8ba8dbc970061e4f07))

### 📚 Documentation

- Align guides with current gateway behavior ([#1188](https://github.com/bitrouter/bitrouter/pull/1188)) - ([7dfeb10](https://github.com/bitrouter/bitrouter/commit/7dfeb107902181c2d4344e9aeaf444bd066bd641))

### ⚙️ Miscellaneous Tasks

- Sync registry catalog ([#1192](https://github.com/bitrouter/bitrouter/pull/1192)) - ([85a5e6a](https://github.com/bitrouter/bitrouter/commit/85a5e6ad6f6eff268b40b3e11be51acaeb77d2c1))
- Sync registry catalog ([#1190](https://github.com/bitrouter/bitrouter/pull/1190)) - ([1725a5e](https://github.com/bitrouter/bitrouter/commit/1725a5ed3a4be3018613f1344960c1ab5ab6a204))


### Fixed

- Messages requests with a `strict: true` tool no longer route to Gemini models
  that use Google's Chat extensions, where strict enforcement is unproven.
  Chat Completions and Responses requests already followed this rule. Routing
  uses another compatible target, or refuses the request if none exists.

## [1.0.0-beta.8](https://github.com/bitrouter/bitrouter/compare/v1.0.0-beta.7...v1.0.0-beta.8)


### ⛰️ Features

- *(ai)* Keep converted answers with native reasoning ([#1189](https://github.com/bitrouter/bitrouter/pull/1189)) - ([29ef803](https://github.com/bitrouter/bitrouter/commit/29ef80314e757c0b3d43d8390f37c3dfa5788b6c))
- *(registry)* [**breaking**] Switch to the models.dev names ([#1184](https://github.com/bitrouter/bitrouter/pull/1184)) - ([199349d](https://github.com/bitrouter/bitrouter/commit/199349d4487da94273d4aaf13f6405292e78cc13))

### ⚙️ Miscellaneous Tasks

- Sync registry catalog ([#1183](https://github.com/bitrouter/bitrouter/pull/1183)) - ([f3aefe8](https://github.com/bitrouter/bitrouter/commit/f3aefe88819a0e1e4ebe43388ebf0a9bc0c8abc8))


### Changed

- Canonical model names now follow models.dev: 255 models are renamed, such as
  `anthropic/claude-sonnet-4.5` to `anthropic/claude-sonnet-4-5`,
  `z-ai/glm-5.3` to `zhipuai/glm-5.3` and `qwen/qwen4-max` to
  `alibaba/qwen4-max`. Each old name remains an alias, so requests, virtual
  model endpoints and key policies that use it keep working. Model listings and
  new usage records show the new name. This is registry data, so 1.0.0-beta.7
  and later gateways receive it without an upgrade. If you declare a renamed
  model under `providers.<name>.models`, change its `id` to the new name;
  otherwise requests for the old name reach only that provider.
- An answer that contains signed or encrypted reasoning no longer fails when the
  caller uses another protocol. Chat and Responses callers receive the visible
  text, Messages callers receive none, and signatures and encrypted content are
  left out.

### Added

- `compatibility.<protocol>.reasoning_placeholder` sends blank reasoning with
  replayed tool calls that have none, for targets such as DeepSeek that refuse
  them otherwise. It is off by default.

### Fixed

- A finished tool call without arguments now reads as `{}` when the answer is
  converted to another protocol, instead of an empty string that is not JSON.
  Arguments that are JSON but not text are reported as an invalid response
  instead of being dropped.
- The encrypted payload of a Messages `redacted_thinking` block is no longer
  shown as reasoning text to Chat and Responses callers.

## [1.0.0-beta.7](https://github.com/bitrouter/bitrouter/compare/v1.0.0-beta.6...v1.0.0-beta.7)


### ⛰️ Features

- *(gateway)* Report usage while Chat streams run ([#1172](https://github.com/bitrouter/bitrouter/pull/1172)) - ([5baeea2](https://github.com/bitrouter/bitrouter/commit/5baeea255ce83e246af9a4b3f40d1e63a99c45a2))
- *(gateway)* Support Responses WebSocket mode ([#1164](https://github.com/bitrouter/bitrouter/pull/1164)) - ([4605c0b](https://github.com/bitrouter/bitrouter/commit/4605c0b66fd67cb869d7fb97bce5f881700f5de5))
- *(registry)* Accept models.dev names as aliases ([#1181](https://github.com/bitrouter/bitrouter/pull/1181)) - ([c4c1af0](https://github.com/bitrouter/bitrouter/commit/c4c1af096aef3792d4673446e7c1b84fa9ca4d3a))
- *(registry)* Name models from models.dev v2 ([#1180](https://github.com/bitrouter/bitrouter/pull/1180)) - ([7281280](https://github.com/bitrouter/bitrouter/commit/7281280aff5162fb167cea7bd33725eb5cf7ba53))
- *(registry)* Publish by major and add manual feeds ([#1182](https://github.com/bitrouter/bitrouter/pull/1182)) - ([d2e1909](https://github.com/bitrouter/bitrouter/commit/d2e1909ddf991e8954f1d2fc92e7858261941f1b))
- *(tenancy)* Use WebSocket mode upstream for tenants ([#1173](https://github.com/bitrouter/bitrouter/pull/1173)) - ([2d96bea](https://github.com/bitrouter/bitrouter/commit/2d96beaace786e1072d780ba0a52987f5621b5bf))

### 🐛 Bug Fixes

- *(gateway)* Report late OpenAI rate limits as 429 ([#1170](https://github.com/bitrouter/bitrouter/pull/1170)) - ([a63f269](https://github.com/bitrouter/bitrouter/commit/a63f269255cfa18fad382b69663e2bff7965bb0e))
- *(providers)* Enable and use saved provider logins ([#1176](https://github.com/bitrouter/bitrouter/pull/1176)) - ([bb88be7](https://github.com/bitrouter/bitrouter/commit/bb88be77685437ac8a0421d2c56f21242812e562))
- *(registry)* Retire hosted provider and refresh models ([#1125](https://github.com/bitrouter/bitrouter/pull/1125)) - ([2bf950a](https://github.com/bitrouter/bitrouter/commit/2bf950a45a5b56872aca1667c148d377758b8ab7))
- *(tenancy)* Release refused streams before settling ([#1177](https://github.com/bitrouter/bitrouter/pull/1177)) - ([4af122a](https://github.com/bitrouter/bitrouter/commit/4af122a6ac4c40e98058f5bdfb6eb2d3f1044c8d))
- *(tenancy)* Replay reasoning on profiled routes ([#1175](https://github.com/bitrouter/bitrouter/pull/1175)) - ([1a1dcd7](https://github.com/bitrouter/bitrouter/commit/1a1dcd7ade37c396712cd0a6a81f6d1e78000ac4))

### 🚜 Refactor

- *(gateway)* Open Responses sockets before sending ([#1171](https://github.com/bitrouter/bitrouter/pull/1171)) - ([1b096c9](https://github.com/bitrouter/bitrouter/commit/1b096c9a24dc4a89ec18b57f4cf6ceb4184edee3))
- *(registry)* [**breaking**] Move catalog sync into dist-helper ([#1179](https://github.com/bitrouter/bitrouter/pull/1179)) - ([9b05432](https://github.com/bitrouter/bitrouter/commit/9b05432723d732c9f063a5ac443897b6508fdc61))


### Added

- Responses WebSocket mode at `/v1/responses`:
  ordered `stream_id` lanes, in-memory `previous_response_id` continuation with
  any upstream protocol, and `generate: false`. Turns for `openai` and
  `openai-codex` also use WebSocket mode upstream and send only new input items.
  `compatibility.responses.websocket` overrides this for a model. Existing HTTP
  requests are unchanged. With tenancy enabled, every response authenticates
  again and has its own receipt; `tenancy.capacity.sessions` limits connections
  and retained history. Tenant turns use HTTP upstream unless
  `tenancy.upstream_websocket` is `true` (default `false`). They then use
  WebSocket mode for `openai` and for models that enable it.
- `compatibility.chat_completions.continuous_usage_stats` asks vLLM and SGLang
  targets for cumulative usage on every streamed chunk, so a cancelled execution
  can report the usage reached so far. It is off by default.
- Models can also be selected by their models.dev name where it differs from the
  registry's, such as `anthropic/claude-sonnet-4-5` for
  `anthropic/claude-sonnet-4.5` or `zhipuai/glm-5.2` for `z-ai/glm-5.2`.
  196 names have such an alias. Existing names, model listings and reported
  names are unchanged. Key policies treat both names as the same model in
  `allowed_models` and `denied_models`.

### Changed

- Registry canonical names now come from the models.dev v2 catalog instead of
  OpenRouter. Existing names and bindings are unchanged. New models get the
  catalog's name, and a model that OpenRouter delists keeps its name at other
  providers.
- Registry v1 now publishes one document per major. Compatible prerelease and
  stable revisions share the v1 URL. Migrate any explicit beta URL before its
  revision directory is retired. Provider sources now include manual reference
  pages for people and agents, separate from scheduled imports.

- Retire the built-in `bitrouter` upstream and its catalog feed. Switch pinned
  routes to a supported provider. Saved accounts and `BITROUTER_API_KEY` no
  longer enable this upstream. Native client authentication is unchanged.
  The bundled auto policy and template keep the strong tier as default and
  use OpenRouter for the optional balanced and economy tiers.
- **Breaking (Rust API):** `bitrouter-registry` now only reads registry documents:
  validation, model selectors and exact pricing. Remove uses of its `curation`,
  `feed`, `mapping`, `models_dev`, `openrouter`, `reconcile` and `source`
  modules. They moved to the repository's private `dist-helper` tool and have no
  published replacement. The gateway and registry data are unchanged.

### Fixed

- `providers login` now enables the provider without a configuration entry, and
  requests use the saved API key. Previously the key was stored but only
  `anthropic` read it, so other providers were missing or failed with HTTP 500.
  A saved key takes precedence over the provider's environment variable, and
  keys saved by earlier logins take effect on upgrade; run
  `bitrouter providers logout <provider>` to remove one.
- Keep a provider with a key and `active: false` disabled after a login.
- Registry sync shares one fresh models.dev directory across providers and
  retries interrupted downloads without retaining partial pages.

- Keep serving tenants after a provider stream event that cannot be encoded for
  the caller, such as a completed Responses reasoning item that was never
  opened. That request hung for 30 seconds without a receipt, and every later
  tenant request was refused with `capability_mismatch` until a restart. It now
  ends at once with the upstream error and a stored receipt.
- Keep the latest usage of Chat streams that report it on more than 1,024
  chunks. Receipts kept the totals of the 1,024th report, and usage evidence
  was marked truncated after 128.
- Report an OpenAI rate limit that arrives after a response has started as
  `upstream_rate_limited` instead of `upstream_bad_gateway`.
- Accept replayed encrypted reasoning on tenant routes with an admission profile,
  including every `tenancy.catalog` route. Continuing a WebSocket session after a
  reasoning turn, or replaying it to an execution, failed with 403 before any send.
- Wait for the daemon to publish its control endpoint before reporting a
  successful start. A second invocation can now reuse the running gateway
  even when the configuration file is removed immediately after startup.

## [1.0.0-beta.6](https://github.com/bitrouter/bitrouter/compare/v1.0.0-beta.4...v1.0.0-beta.6)


### ⛰️ Features

- *(acp)* Add native BRO server and migrate SDK runtime ([#963](https://github.com/bitrouter/bitrouter/pull/963)) - ([9956a42](https://github.com/bitrouter/bitrouter/commit/9956a427bd5d4316b3bf2359f88e293b158781d5))
- *(acp)* Add checkpoints and assessment revisions ([#903](https://github.com/bitrouter/bitrouter/pull/903)) - ([ad2bab7](https://github.com/bitrouter/bitrouter/commit/ad2bab71968e40752fe175433b23fd2098307c81))
- *(acp)* Persist canonical session trajectories ([#902](https://github.com/bitrouter/bitrouter/pull/902)) - ([17116a2](https://github.com/bitrouter/bitrouter/commit/17116a25e58c15f5965e2072be80de9436e36748))
- *(acp)* Headless permission policy and output formats ([#866](https://github.com/bitrouter/bitrouter/pull/866)) - ([878178a](https://github.com/bitrouter/bitrouter/commit/878178a45d84a805d0ae1a489ecf60f79f575a6a))
- *(acp)* Read harness authentication from the protocol ([#860](https://github.com/bitrouter/bitrouter/pull/860)) - ([205f5d1](https://github.com/bitrouter/bitrouter/commit/205f5d149bb01bd5b601aa20d7064209fe5b379f))
- *(acp)* Harden v1 controller routing ([#853](https://github.com/bitrouter/bitrouter/pull/853)) - ([d97924e](https://github.com/bitrouter/bitrouter/commit/d97924e78c7dab7c6fdf93c779014583e079b97e))
- *(acp)* Add controller identity and session routing ([#852](https://github.com/bitrouter/bitrouter/pull/852)) - ([d392008](https://github.com/bitrouter/bitrouter/commit/d3920084d0f8ddc8ac0d9ef1d1994e2b2d2b9908))
- *(acp)* Add multi-session controller ([#849](https://github.com/bitrouter/bitrouter/pull/849)) - ([d6e9327](https://github.com/bitrouter/bitrouter/commit/d6e93272a70a3ecc6b807848a4447188296f6513))
- *(acp)* Rebuild the ACP agent surface and add the chat TUI ([#816](https://github.com/bitrouter/bitrouter/pull/816)) - ([f3f86ab](https://github.com/bitrouter/bitrouter/commit/f3f86ab2d47bf560a85a0ca57055458958512914))
- *(acp)* Route spawn sub-agents through daemon by default ([#705](https://github.com/bitrouter/bitrouter/pull/705)) - ([e069c8c](https://github.com/bitrouter/bitrouter/commit/e069c8cded12add2aa3d9a26f64394919e5cb562))
- *(acp)* Per-session ACP substrate (acp serve|prompt) ([#613](https://github.com/bitrouter/bitrouter/pull/613)) - ([683e5de](https://github.com/bitrouter/bitrouter/commit/683e5de63beffa3be9b852b4fee2fee7372720d7))
- *(acp)* Pure-routing ACP pipeline + `bitrouter agent-proxy` stdio bridge - ([d221941](https://github.com/bitrouter/bitrouter/commit/d2219411955b7d1b61e38b86b2399c9d187dc91a))
- *(actions)* [**breaking**] One table for status, list_models, route ([#869](https://github.com/bitrouter/bitrouter/pull/869)) - ([956f394](https://github.com/bitrouter/bitrouter/commit/956f39489456dec937393b204d44c039157fc68d))
- *(agents)* Add pi-acp to the ACP catalog ([#685](https://github.com/bitrouter/bitrouter/pull/685)) - ([c12f5d8](https://github.com/bitrouter/bitrouter/commit/c12f5d842932d1fb843dc218fbdf81662d6e3248))
- *(agents)* Bundled catalog + `bitrouter agents list|check|install` - ([3a4ff62](https://github.com/bitrouter/bitrouter/commit/3a4ff6203782b9d639a2b77fe4eedcb6892fb151))
- *(ai)* [**breaking**] Add native Decisions API support ([#965](https://github.com/bitrouter/bitrouter/pull/965)) - ([d6dfc24](https://github.com/bitrouter/bitrouter/commit/d6dfc245be38c7e6d3977b0528cbcdf694fac246))
- *(app)* Wire MppState as AuthHook's MPP verifier - ([270004b](https://github.com/bitrouter/bitrouter/commit/270004bc8c0e2afcc8598ef9c63afe276cdccb44))
- *(app)* Add CLI — serve, init, key generate, models - ([f8028c5](https://github.com/bitrouter/bitrouter/commit/f8028c565a6e3db6618178f5035fc7905e9996d3))
- *(app)* Add assembly layer wiring config into App - ([6936085](https://github.com/bitrouter/bitrouter/commit/6936085a8f4b4b0a9179ee68799e550119d16377))
- *(apps)* Daemon control protocol over a Unix socket - ([dc89e44](https://github.com/bitrouter/bitrouter/commit/dc89e4468ca22ea56d524fbd76172ae7629c8af4))
- *(attestation)* NEAR confidential-inference verification (L1 + L1.5) ([#563](https://github.com/bitrouter/bitrouter/pull/563)) - ([9dc0a1d](https://github.com/bitrouter/bitrouter/commit/9dc0a1d9cea18b74f7ee112c85e5968545957103))
- *(benchmark)* Record policy decisions - ([495978a](https://github.com/bitrouter/bitrouter/commit/495978acefffe21feac0abb110086f05ef095c1a))
- *(benchmark)* Impute metering usage prices - ([9ae8e13](https://github.com/bitrouter/bitrouter/commit/9ae8e13be5833deafb32126e98adef49cb2cda95))
- *(benchmark)* Export metering usage for workflow bundles - ([eaab568](https://github.com/bitrouter/bitrouter/commit/eaab5685ad5f4df9a146b9b2ea7c80e859f12f7f))
- *(benchmark)* Export harbor outcomes - ([7df84e9](https://github.com/bitrouter/bitrouter/commit/7df84e92e19827d7bb9cb2768f95779162719a28))
- *(benchmark)* Harden workflow policy attribution - ([a4e7e3f](https://github.com/bitrouter/bitrouter/commit/a4e7e3f504fc9a0a95deaafe4d52f52ffb257244))
- *(bitrouter)* Windows support for the daemon control surface ([#490](https://github.com/bitrouter/bitrouter/pull/490)) - ([9a960df](https://github.com/bitrouter/bitrouter/commit/9a960df6e8e65555e62db979fb1cfd19e5330609))
- *(bro)* [**breaking**] Replace TUI with CLI orchestration ([#989](https://github.com/bitrouter/bitrouter/pull/989)) - ([91e5107](https://github.com/bitrouter/bitrouter/commit/91e510766e18b0b83fedaf020867f1b4929930a1))
- *(bro)* Record native workflow overlap evidence - ([7161932](https://github.com/bitrouter/bitrouter/commit/7161932069fbbc137033e247bae5cd62aaf0550a))
- *(bro)* Expose native execution evidence - ([c763127](https://github.com/bitrouter/bitrouter/commit/c763127bf332738c3c08f070cf2f155b828724f5))
- *(bro)* Retain work across worker replacement - ([842fcdb](https://github.com/bitrouter/bitrouter/commit/842fcdb58e6053b82a0118b2247d478b260d24dd))
- *(bro)* Archive superseded goal executions - ([12fb14a](https://github.com/bitrouter/bitrouter/commit/12fb14a744772a21e90ef1c8913b7f6940cc275f))
- *(bro)* Version resources and repair patch transfer - ([71448ff](https://github.com/bitrouter/bitrouter/commit/71448ff6d3f37fc698f346eb1e79ca2529b14832))
- *(bro)* Add goal-oriented workflow orchestration - ([693456c](https://github.com/bitrouter/bitrouter/commit/693456c743e73df92955ff6136ae4b44b3270ee6))
- *(bro)* Improve adaptive native task execution ([#976](https://github.com/bitrouter/bitrouter/pull/976)) - ([be71c46](https://github.com/bitrouter/bitrouter/commit/be71c46d808303aa2ab757a4206331bd3bf9ec62))
- *(bro)* Show routing status and live spinner ([#973](https://github.com/bitrouter/bitrouter/pull/973)) - ([f29be9d](https://github.com/bitrouter/bitrouter/commit/f29be9d45d6202f65f8d2aa7a50bfa2ee7a5611d))
- *(bro)* [**breaking**] Unify model and context routing ([#961](https://github.com/bitrouter/bitrouter/pull/961)) - ([4ab82de](https://github.com/bitrouter/bitrouter/commit/4ab82de94f7c6fab583fd9fea1bddb1ea42eea97))
- *(bro)* Connect native harness to routing core ([#960](https://github.com/bitrouter/bitrouter/pull/960)) - ([0a2325b](https://github.com/bitrouter/bitrouter/commit/0a2325b222a0cb71841ff5550d5f0e9d8d950fe3))
- *(bro)* Add durable conversations and native harness ([#945](https://github.com/bitrouter/bitrouter/pull/945)) - ([aa2ec34](https://github.com/bitrouter/bitrouter/commit/aa2ec3476f68b1a5a72faba2e9f97f2be767a120))
- *(chat)* Resolve slash commands against the actions table ([#880](https://github.com/bitrouter/bitrouter/pull/880)) - ([61dd773](https://github.com/bitrouter/bitrouter/commit/61dd77333a91f7aab01647b0ae7d8625d3039ffe))
- *(claude-code)* Route Claude Code traffic to a dedicated subscription provider ([#593](https://github.com/bitrouter/bitrouter/pull/593)) - ([15fde63](https://github.com/bitrouter/bitrouter/commit/15fde6346c209e4f864d0b35e573006588765022))
- *(cli)* Expose native inference in bitrouter ([#1122](https://github.com/bitrouter/bitrouter/pull/1122)) - ([8e2d707](https://github.com/bitrouter/bitrouter/commit/8e2d707e304b08ade9bfd8a09a2cad3d177c0059))
- *(cli)* [**breaking**] Rename the invocation to `bro` - ([23cc164](https://github.com/bitrouter/bitrouter/commit/23cc164452fe844b04919aeb93e05a83286d775c))
- *(cli)* Unify ACP lifecycle surfaces ([#885](https://github.com/bitrouter/bitrouter/pull/885)) - ([63b05b8](https://github.com/bitrouter/bitrouter/commit/63b05b874db10ba29fb73d3c923e99a5c329757d))
- *(cli)* Complete searchable ACP onboarding ([#888](https://github.com/bitrouter/bitrouter/pull/888)) - ([ef2c13a](https://github.com/bitrouter/bitrouter/commit/ef2c13a8185cc736f86c7837d86e2ed9bc22325a))
- *(cli)* Operate trajectory history - ([87695fb](https://github.com/bitrouter/bitrouter/commit/87695fb5a60715cfbc657b58a4b960155c49065d))
- *(cli)* Add cloud API command ([#718](https://github.com/bitrouter/bitrouter/pull/718)) - ([26cea96](https://github.com/bitrouter/bitrouter/commit/26cea96221250ceec0892ab2a7e71e890c675141))
- *(cli)* Spawn codex agent ([#631](https://github.com/bitrouter/bitrouter/pull/631)) - ([27b5bae](https://github.com/bitrouter/bitrouter/commit/27b5baecccd20ace3cf3bb211ff5a577a7cbc4a7))
- *(cli)* Route `update` through the JSON output layer ([#620](https://github.com/bitrouter/bitrouter/pull/620)) - ([a2edc3f](https://github.com/bitrouter/bitrouter/commit/a2edc3f409627cd595ffe9429196ec4648ad40ae))
- *(cli)* JSON output layer with a uniform error envelope ([#610](https://github.com/bitrouter/bitrouter/pull/610)) - ([df6e3cc](https://github.com/bitrouter/bitrouter/commit/df6e3cc487bba9e60461828c86a028656a619e21))
- *(cli)* Wait for daemon readiness on start; auto-start it on spawn ([#597](https://github.com/bitrouter/bitrouter/pull/597)) - ([7d6c85d](https://github.com/bitrouter/bitrouter/commit/7d6c85d5f06ce718dbe63c68f0a9c0ff5d7d1f2f))
- *(cli)* Bitrouter cloud subcommand for /v1/* management ([#489](https://github.com/bitrouter/bitrouter/pull/489)) - ([c0dc761](https://github.com/bitrouter/bitrouter/commit/c0dc761b824777c8b3e36483a3328746e525c824))
- *(cli)* OAuth 2.0 device-flow auth subcommand ([#480](https://github.com/bitrouter/bitrouter/pull/480)) - ([f5cba27](https://github.com/bitrouter/bitrouter/commit/f5cba270795ace61eec682eee449c60fe2e11c7b))
- *(cli)* Deliver the zero-config promise — run with no file, env-var-driven providers - ([09ab9d0](https://github.com/bitrouter/bitrouter/commit/09ab9d0161f751dc8f76079aa2bfc879e1db66bf))
- *(cli)* Pretty `status` output — systemctl-style block - ([85c6475](https://github.com/bitrouter/bitrouter/commit/85c64758b8f8d38d06ea9df0a8daca94b118a2ce))
- *(cli)* Pretty error reporter — strip HTTP prefixes, add actionable hints - ([0aaf50a](https://github.com/bitrouter/bitrouter/commit/0aaf50a8851f1fa205d86ec9d3ea4d928bf5f093))
- *(cli)* Start/stop/restart/reload/status/route + helpers - ([85ab5a5](https://github.com/bitrouter/bitrouter/commit/85ab5a577bffdbb2b1d6e419e47962968d5796fb))
- *(cloud-sdk)* Namespace-scoped management client + CLI ([#508](https://github.com/bitrouter/bitrouter/pull/508)) - ([f4ff599](https://github.com/bitrouter/bitrouter/commit/f4ff599cd2927d56c163b5281162b92b62fdfdcb))
- *(code)* Make slash launcher the primary control ([#935](https://github.com/bitrouter/bitrouter/pull/935)) - ([343d8f9](https://github.com/bitrouter/bitrouter/commit/343d8f984838d0eee3699910ad9a4a5cc4012f1b))
- *(config)* Add provider header policies ([#910](https://github.com/bitrouter/bitrouter/pull/910)) - ([9691d84](https://github.com/bitrouter/bitrouter/commit/9691d849f4bf9813d412491e20d6c97419e7d600))
- *(config)* JSON Schema + config validate for IaC ([#575](https://github.com/bitrouter/bitrouter/pull/575)) - ([8ab2382](https://github.com/bitrouter/bitrouter/commit/8ab2382240964dbbdb7804c808d4c22eead3b672))
- *(control)* Read pool credentials from Core env ([#1117](https://github.com/bitrouter/bitrouter/pull/1117)) - ([8f101e9](https://github.com/bitrouter/bitrouter/commit/8f101e9d02686d3fd069cbfb99c10129b877148d))
- *(control)* Return candidate descriptors with deployments ([#1104](https://github.com/bitrouter/bitrouter/pull/1104)) - ([c44dfeb](https://github.com/bitrouter/bitrouter/commit/c44dfeba7ae4c658593417a4f3d313f8c957dc42))
- *(control)* Allow configurations without generation defaults ([#1103](https://github.com/bitrouter/bitrouter/pull/1103)) - ([11d4f7a](https://github.com/bitrouter/bitrouter/commit/11d4f7aedc9d69a8fe1944e659ea668a486bbd1d))
- *(control)* Add remote router administration ([#901](https://github.com/bitrouter/bitrouter/pull/901)) - ([a88ce8e](https://github.com/bitrouter/bitrouter/commit/a88ce8e2d6fba3e2c4359287d22e046224eb9616))
- *(copilot)* Onboard GitHub Copilot end-to-end - ([c5e4ee3](https://github.com/bitrouter/bitrouter/commit/c5e4ee355484fa13e33691b2b89b46459fa5c515))
- *(core)* Add managed agent orchestration ([#956](https://github.com/bitrouter/bitrouter/pull/956)) - ([5679fec](https://github.com/bitrouter/bitrouter/commit/5679fec46a74820c76b94b57e857d22a3c72f715))
- *(daemon)* Hand off idle local daemon safely ([#932](https://github.com/bitrouter/bitrouter/pull/932)) - ([d8b66a9](https://github.com/bitrouter/bitrouter/commit/d8b66a9edf44b5f46afac66ce01e976c21fe6df4))
- *(decisions)* [**breaking**] Use native OpenAI protocol ([#1132](https://github.com/bitrouter/bitrouter/pull/1132)) - ([4e91e7b](https://github.com/bitrouter/bitrouter/commit/4e91e7b02f1a7451df5db1200a3e743c1797e8be))
- *(eval)* Publish trajectory operations - ([3c250db](https://github.com/bitrouter/bitrouter/commit/3c250db59629e95b365bcdbe3f3877a165ddfabc))
- *(eval)* Add generic route evaluation workflow ([#763](https://github.com/bitrouter/bitrouter/pull/763)) - ([4b86a51](https://github.com/bitrouter/bitrouter/commit/4b86a5134d5c5e239c5b4ae8097f9da243ec2de7))
- *(eval)* Make policy locks the routing source ([#762](https://github.com/bitrouter/bitrouter/pull/762)) - ([ef3fb69](https://github.com/bitrouter/bitrouter/commit/ef3fb6993605351dabc635e5a7bab89ca4937907))
- *(evolution)* Add checkpoint TS routing ([#907](https://github.com/bitrouter/bitrouter/pull/907)) - ([94a3fb3](https://github.com/bitrouter/bitrouter/commit/94a3fb3d7103ad96cfdb2a43a2d8c68a9def68d7))
- *(executions)* Retain caller protocol output ([#1154](https://github.com/bitrouter/bitrouter/pull/1154)) - ([8bbedb8](https://github.com/bitrouter/bitrouter/commit/8bbedb89afb7dd703d2e01081b4ff999b2a516ee))
- *(executions)* Support Responses continuation ([#1155](https://github.com/bitrouter/bitrouter/pull/1155)) - ([8af3f16](https://github.com/bitrouter/bitrouter/commit/8af3f161f3593374fc64fd6cddf9d1d70e8a510c))
- *(executions)* Retain and verify native Responses output ([#1151](https://github.com/bitrouter/bitrouter/pull/1151)) - ([26810fd](https://github.com/bitrouter/bitrouter/commit/26810fd3fafcade3ef7615ee9b5868bd4aa5f12d))
- *(executions)* Convert protocols on pinned deployments ([#1137](https://github.com/bitrouter/bitrouter/pull/1137)) - ([374440a](https://github.com/bitrouter/bitrouter/commit/374440a90f2930efa2c014af3fbc8aea533824a0))
- *(executions)* Replay reasoning to its credential ([#1118](https://github.com/bitrouter/bitrouter/pull/1118)) - ([2d9b678](https://github.com/bitrouter/bitrouter/commit/2d9b678a32ba70de5b982f419ca201797444716e))
- *(executions)* Let audit readers fence for recovery ([#1100](https://github.com/bitrouter/bitrouter/pull/1100)) - ([7a60f2c](https://github.com/bitrouter/bitrouter/commit/7a60f2c76d4932857eea6e0ed89dcf507448422e))
- *(executions)* Add caller cancel with partial usage ([#1102](https://github.com/bitrouter/bitrouter/pull/1102)) - ([e7434c4](https://github.com/bitrouter/bitrouter/commit/e7434c45fa501e941f2003f6f9f08143f2b7e54a))
- *(executions)* Keep receipt input total without a split ([#1105](https://github.com/bitrouter/bitrouter/pull/1105)) - ([6fb7e7c](https://github.com/bitrouter/bitrouter/commit/6fb7e7ccb6e9a2fc73ce5a4cfec41c4a8723207a))
- *(executions)* Forward client tools to providers ([#1099](https://github.com/bitrouter/bitrouter/pull/1099)) - ([50e713f](https://github.com/bitrouter/bitrouter/commit/50e713f34a8d33b3856de3c2fef95479156bc2f5))
- *(executions)* [**breaking**] Add receipt usage counts in beta.3 ([#1101](https://github.com/bitrouter/bitrouter/pull/1101)) - ([ac7a71a](https://github.com/bitrouter/bitrouter/commit/ac7a71a1eb0fab818c8ecd800276d6ca70261561))
- *(executions)* Attribute seller failures in receipts ([#1091](https://github.com/bitrouter/bitrouter/pull/1091)) - ([48dbb35](https://github.com/bitrouter/bitrouter/commit/48dbb353d857d3bdfb4eecf029caa4d0cae2c501))
- *(extensions)* [**breaking**] Add native request-check host ([#923](https://github.com/bitrouter/bitrouter/pull/923)) - ([750d618](https://github.com/bitrouter/bitrouter/commit/750d618ad4235adefaaa33e4d864ef61169440fd))
- *(files)* Add reusable managed file inputs ([#1161](https://github.com/bitrouter/bitrouter/pull/1161)) - ([35b7115](https://github.com/bitrouter/bitrouter/commit/35b7115ddc103605523f5c2655d7902425c3fe22))
- *(fusion)* Multi-model deliberation server tool + alias ([#574](https://github.com/bitrouter/bitrouter/pull/574)) - ([c7bfac9](https://github.com/bitrouter/bitrouter/commit/c7bfac9482d86287e8c44d789f532edc16516e62))
- *(gateway)* Add native input token counting ([#1157](https://github.com/bitrouter/bitrouter/pull/1157)) - ([e26982e](https://github.com/bitrouter/bitrouter/commit/e26982ee2bfd47d376653308fb1af5e295dabc55))
- *(gateway)* Pass provider file references through ([#1098](https://github.com/bitrouter/bitrouter/pull/1098)) - ([97250f7](https://github.com/bitrouter/bitrouter/commit/97250f796bb382df5782ebbd9a3e4822a2a50851))
- *(gateway)* Accept text, title and file_url inputs ([#1097](https://github.com/bitrouter/bitrouter/pull/1097)) - ([b3b4867](https://github.com/bitrouter/bitrouter/commit/b3b4867953a637e1d0e76ca74dedb303b89484eb))
- *(guardrails)* [**breaking**] Plugin + per-account rule resolution ([#503](https://github.com/bitrouter/bitrouter/pull/503)) - ([ee06962](https://github.com/bitrouter/bitrouter/commit/ee069621f1b56eaecc45d54b9409b69ce3383d92))
- *(language-model)* LanguageModelV3 parity for the canonical IR ([#548](https://github.com/bitrouter/bitrouter/pull/548)) - ([610ee27](https://github.com/bitrouter/bitrouter/commit/610ee2788f0496cf7268dd5244b7676543de9303))
- *(launch)* Route every catalog harness ([#781](https://github.com/bitrouter/bitrouter/pull/781)) - ([5cefa6d](https://github.com/bitrouter/bitrouter/commit/5cefa6da240cddbd5763f6eb04ec3b4750125798))
- *(mcp)* Add native skills gateway support ([#912](https://github.com/bitrouter/bitrouter/pull/912)) - ([b1cd8f3](https://github.com/bitrouter/bitrouter/commit/b1cd8f334b68999df7354071327afcc4c8188592))
- *(mcp)* [**breaking**] Drop the complete tool from the origin server ([#875](https://github.com/bitrouter/bitrouter/pull/875)) - ([be7e21c](https://github.com/bitrouter/bitrouter/commit/be7e21c8209040ec4b866e0a7d1c23181bd6d5b8))
- *(mcp)* Upgrade to stable rmcp 3.1 for MCP 2026-07-28 ([#760](https://github.com/bitrouter/bitrouter/pull/760)) - ([5536fe5](https://github.com/bitrouter/bitrouter/commit/5536fe525829ec51d373ac611ae89d1fed449dfc))
- *(mcp)* Answer the MCP initialize/ping handshake at the gateway ([#561](https://github.com/bitrouter/bitrouter/pull/561)) - ([43d1365](https://github.com/bitrouter/bitrouter/commit/43d1365fce758f4fb2b4ea528d01ef55fdd92d82))
- *(mcp)* Origin MCP server for BitRouter ([#526](https://github.com/bitrouter/bitrouter/pull/526)) ([#530](https://github.com/bitrouter/bitrouter/pull/530)) - ([aa71d4c](https://github.com/bitrouter/bitrouter/commit/aa71d4c3bf571cae64c2a50ed1bf54603328f8f2))
- *(mcp)* Aggregation + caching + SSE + sampling-deny ([#484](https://github.com/bitrouter/bitrouter/pull/484)) - ([f1ab313](https://github.com/bitrouter/bitrouter/commit/f1ab313582bc92655c9eec9c27524a0622e3e063))
- *(mcp)* Wire upstream MCP routing via rmcp behind sdk `mcp` feature - ([ec24538](https://github.com/bitrouter/bitrouter/commit/ec24538600d6a95ab3f228436b7b5edac1ee3099))
- *(mcp+acp)* Wire pipelines into App + mount POST /mcp/{server} - ([23618d6](https://github.com/bitrouter/bitrouter/commit/23618d6165b9ab935ad21882dfd7dac85ddaf176))
- *(metadata)* Per-part provider_metadata + cache_control - ([b9769a1](https://github.com/bitrouter/bitrouter/commit/b9769a122dfa558c05990a2b64f3e59bc67e035c))
- *(metering)* Context-tier ("staged") pricing ([#551](https://github.com/bitrouter/bitrouter/pull/551)) - ([0464703](https://github.com/bitrouter/bitrouter/commit/04647033f11f3e908178b354482bd1333ee289eb))
- *(observability)* [**breaking**] Live router view and hosted launch ([#803](https://github.com/bitrouter/bitrouter/pull/803)) - ([25f69b7](https://github.com/bitrouter/bitrouter/commit/25f69b71f5660253c7ee46874b460370e954060d))
- *(observability)* V0-style "request received" / "request finished" log lines - ([b854d90](https://github.com/bitrouter/bitrouter/commit/b854d902f3a07468b666d137d3bbb8c8b749c8f2))
- *(observe)* Opt-in first-party telemetry export ([#588](https://github.com/bitrouter/bitrouter/pull/588)) - ([e95977f](https://github.com/bitrouter/bitrouter/commit/e95977f4fc4e484aa1311d17510a97ae26a67dca))
- *(observe)* [**breaking**] Forward cloud span attrs + content capture ([#535](https://github.com/bitrouter/bitrouter/pull/535)) - ([2c7edd3](https://github.com/bitrouter/bitrouter/commit/2c7edd3a54014d59c5048424ae828f9011b68a3e))
- *(observe)* [**breaking**] Split otel feature into transport sub-features ([#506](https://github.com/bitrouter/bitrouter/pull/506)) - ([dcb3830](https://github.com/bitrouter/bitrouter/commit/dcb3830a1612b8284a092798ec0247543b4c622b))
- *(observe)* [**breaking**] GenAI-semconv trace hierarchy + outbound traceparent ([#495](https://github.com/bitrouter/bitrouter/pull/495)) - ([d05fd5c](https://github.com/bitrouter/bitrouter/commit/d05fd5cbd155f3d798ac70c0b341b00176ff9c55))
- *(observe)* Migrate to OpenTelemetry with multi-tenant attribution ([#475](https://github.com/bitrouter/bitrouter/pull/475)) - ([be513cf](https://github.com/bitrouter/bitrouter/commit/be513cf631b121a86fe57decc4ef89509802e73f))
- *(observe)* Wire OTLP exporter + bound channel and timings map - ([72fe09c](https://github.com/bitrouter/bitrouter/commit/72fe09c4e1b4e78bf172b13137a03acc3b5dbd1b))
- *(observe)* Wire Prometheus into assembly and expose /metrics - ([1fdbedc](https://github.com/bitrouter/bitrouter/commit/1fdbedcdad3f4ac11fd8fe8d3e821831f795386a))
- *(optimize)* Add agentic workflow loop ([#777](https://github.com/bitrouter/bitrouter/pull/777)) - ([6b0e73e](https://github.com/bitrouter/bitrouter/commit/6b0e73e5c68992eda45d755a799b24cfde2a3351))
- *(paths)* V0-compatible config resolution — bitrouter runs from anywhere - ([3d7f1f8](https://github.com/bitrouter/bitrouter/commit/3d7f1f89894b0327f53686b851ea5751e84bdbb5))
- *(policy)* Route models by reasoning effort ([#804](https://github.com/bitrouter/bitrouter/pull/804)) - ([fa402d4](https://github.com/bitrouter/bitrouter/commit/fa402d489ace1ecd7d7f5ac5bc01577b35ea8958))
- *(policy)* Route agent workflows by predicted role ([#790](https://github.com/bitrouter/bitrouter/pull/790)) - ([05fedf9](https://github.com/bitrouter/bitrouter/commit/05fedf9437a0d3c7beacd517b69c5fc590d47777))
- *(policy)* Add trajectory progress guard - ([8f03e48](https://github.com/bitrouter/bitrouter/commit/8f03e4801caa74d2dbb7fe40161b2c71baa91733))
- *(policy)* Harden cost-aware workflow routing ([#768](https://github.com/bitrouter/bitrouter/pull/768)) - ([185c5a1](https://github.com/bitrouter/bitrouter/commit/185c5a1aa792c63990e5bba78e462104e1e42fe6))
- *(policy)* Generalize agent trace routing ([#757](https://github.com/bitrouter/bitrouter/pull/757)) - ([2722d77](https://github.com/bitrouter/bitrouter/commit/2722d77bc9f6d184e6dd37e5cd769ac48de93b70))
- *(protocol)* Preserve native Responses extensions ([#1133](https://github.com/bitrouter/bitrouter/pull/1133)) - ([f216ab3](https://github.com/bitrouter/bitrouter/commit/f216ab31bc3d725cd2434663ad0c9acb85296417))
- *(protocol)* Add DeepSeek native agent APIs ([#1124](https://github.com/bitrouter/bitrouter/pull/1124)) - ([a884cb7](https://github.com/bitrouter/bitrouter/commit/a884cb72e98fb1b50b8ae271f456ca544e9f9bf9))
- *(protocol)* Extract shared model codecs ([#1115](https://github.com/bitrouter/bitrouter/pull/1115)) - ([e57988d](https://github.com/bitrouter/bitrouter/commit/e57988d4825b6981357a5bf833fb85006600bded))
- *(providers)* Add SuperGrok BYO subscription ([#676](https://github.com/bitrouter/bitrouter/pull/676)) - ([ad266c7](https://github.com/bitrouter/bitrouter/commit/ad266c7bf13aa480e9f02ea46e7f9716f88fc4cf))
- *(providers)* Source built-ins from the registry snapshot ([#591](https://github.com/bitrouter/bitrouter/pull/591)) - ([e58c623](https://github.com/bitrouter/bitrouter/commit/e58c62332d74e402553ebba78939634dc5212f9b))
- *(providers)* Claude & Codex OAuth subscriptions ([#519](https://github.com/bitrouter/bitrouter/pull/519)) - ([6983051](https://github.com/bitrouter/bitrouter/commit/6983051e5dc93b4b9bfb9ddcf1e26a2f1c29f8d7))
- *(providers)* Add opencode-zen + opencode-go to the built-in catalog - ([56758d8](https://github.com/bitrouter/bitrouter/commit/56758d808b98eeb0a65e8218d915455247bd1561))
- *(providers)* Wire builtin defaults into config load - ([e8850d2](https://github.com/bitrouter/bitrouter/commit/e8850d2ed01633c8690841d9a4ef85b542a15bc6))
- *(registry)* Serve Gemini 4 Carbon on Google at Standard rates ([#1114](https://github.com/bitrouter/bitrouter/pull/1114)) - ([563f24a](https://github.com/bitrouter/bitrouter/commit/563f24ae055793da989db1f7a8e98ddce2fd0b3d))
- *(registry)* Add Mistral, Groq, Together, Fireworks and Hugging Face ([#1085](https://github.com/bitrouter/bitrouter/pull/1085)) - ([5f6e554](https://github.com/bitrouter/bitrouter/commit/5f6e554c32e7c188ea8ccd7e31363a9af77ce151))
- *(registry)* Implement stateless beta 7 sync ([#1053](https://github.com/bitrouter/bitrouter/pull/1053)) - ([774f4c5](https://github.com/bitrouter/bitrouter/commit/774f4c55e74b67843e67c5581afa495d99b96f90))
- *(registry)* Expand feeds and filter mode aliases ([#1018](https://github.com/bitrouter/bitrouter/pull/1018)) - ([a4b80d4](https://github.com/bitrouter/bitrouter/commit/a4b80d4b971e2592cc706703acbff5eb376a214e))
- *(registry)* Automate canonical model lifecycle ([#876](https://github.com/bitrouter/bitrouter/pull/876)) - ([34fb604](https://github.com/bitrouter/bitrouter/commit/34fb60465975a99c8c4d28822cbefb88ec52d4f1))
- *(registry)* Add agents and runtimes as a primitive pair ([#879](https://github.com/bitrouter/bitrouter/pull/879)) - ([f8c09b1](https://github.com/bitrouter/bitrouter/commit/f8c09b154256b704082aa20d89de1380b07e74f1))
- *(registry)* Registry-backed model resolution ([#589](https://github.com/bitrouter/bitrouter/pull/589)) - ([fa4083e](https://github.com/bitrouter/bitrouter/commit/fa4083ec5789cb970a5e291786609ef9f8005e00))
- *(reload)* Propagate API-key env vars from CLI to running daemon - ([9eb46a9](https://github.com/bitrouter/bitrouter/commit/9eb46a9332b02836a4d4386ff6dacc9359f470e4))
- *(router)* Add named routers and preset migration ([#916](https://github.com/bitrouter/bitrouter/pull/916)) - ([022f8aa](https://github.com/bitrouter/bitrouter/commit/022f8aa3de2d75d6567b55e08fee405f41ba93a5))
- *(router)* Add shadow classifier bakeoff ([#865](https://github.com/bitrouter/bitrouter/pull/865)) - ([d77d52d](https://github.com/bitrouter/bitrouter/commit/d77d52d50969f8a6a6c4d9961827601b4782620a))
- *(router)* Freeze routing measurement ([#862](https://github.com/bitrouter/bitrouter/pull/862)) - ([c2f7c78](https://github.com/bitrouter/bitrouter/commit/c2f7c783122b3f70b02f797622ca0fef09784bce))
- *(routing)* Adaptive, self-optimizing policy-table routing ([#710](https://github.com/bitrouter/bitrouter/pull/710)) - ([0828e7e](https://github.com/bitrouter/bitrouter/commit/0828e7ed40104272da4b6e429b05cb3e5f03079d))
- *(routing)* Productize preset-bound policy locks - ([98516d3](https://github.com/bitrouter/bitrouter/commit/98516d3273ddb3846b7f23b1a2aef3ca4d07ef16))
- *(routing)* Gate learned downgrades on task rewards - ([ef9faf3](https://github.com/bitrouter/bitrouter/commit/ef9faf370637aecbb03bee8f511d5a1f2b1fa023))
- *(routing)* Feed benchmark failures into adequacy - ([8b9a7d8](https://github.com/bitrouter/bitrouter/commit/8b9a7d8c27dee06ed3c9116314be6115df4fb40a))
- *(routing)* Summarize policy replacements - ([263811f](https://github.com/bitrouter/bitrouter/commit/263811fdab20a827cc8ecc342dfcdcb347519e28))
- *(routing)* Route policies by workflow state - ([068bdef](https://github.com/bitrouter/bitrouter/commit/068bdeff8f2d6a1cb523b7edf62df2a7600bc22d))
- *(routing)* Aggressive downgrade discovery + convergence eval - ([26d72dc](https://github.com/bitrouter/bitrouter/commit/26d72dcf91b206ad5735180e41ba143166a6709b))
- *(routing)* Online adequacy ledger for adaptive policy-table routing - ([38e7ca8](https://github.com/bitrouter/bitrouter/commit/38e7ca8a02b7095d727d016f4084ce7356d99644))
- *(routing)* Config-driven policy-table model router - ([d377037](https://github.com/bitrouter/bitrouter/commit/d377037ae2d4c401a7e016c9b6c7e8459d08321b))
- *(routing)* Multiple accounts per provider — failover + load-balance ([#473](https://github.com/bitrouter/bitrouter/pull/473)) - ([a248fd3](https://github.com/bitrouter/bitrouter/commit/a248fd3644b08aebbde8b64f24bfe05716a536e0))
- *(sdk)* Clarify request timing metrics ([#738](https://github.com/bitrouter/bitrouter/pull/738)) - ([a5b0730](https://github.com/bitrouter/bitrouter/commit/a5b073078c38c4d449b872cd1fb43fed9cc0bd78))
- *(sdk)* Expose server-tool usage for observability ([#568](https://github.com/bitrouter/bitrouter/pull/568)) - ([5eaf1c3](https://github.com/bitrouter/bitrouter/commit/5eaf1c35d399d6e84f8fd0cd9c644a0f6d1cf17b))
- *(sdk)* Structured outputs (response_format) for all 4 protocols ([#472](https://github.com/bitrouter/bitrouter/pull/472)) - ([8d4dc54](https://github.com/bitrouter/bitrouter/commit/8d4dc542e65f28ab751b38c1633839d8e9e4c243))
- *(sdk)* Thread config path into ConfigRoutingTable for reload - ([72f21cc](https://github.com/bitrouter/bitrouter/commit/72f21cc4c87c3b0f4dc62c4f1236f77afe25fd53))
- *(server-tools)* Built-in web_fetch tool (BYOK) ([#612](https://github.com/bitrouter/bitrouter/pull/612)) - ([ba5308d](https://github.com/bitrouter/bitrouter/commit/ba5308df77cf8457812b93af6ff557a8c8f24728))
- *(server-tools)* Add Tavily web_search backend, drop Perplexity ([#608](https://github.com/bitrouter/bitrouter/pull/608)) - ([6579faa](https://github.com/bitrouter/bitrouter/commit/6579faa122381208b5b4902b8c59b1429fd640e6))
- *(server-tools)* Built-in web_search with BYOK backends ([#603](https://github.com/bitrouter/bitrouter/pull/603)) - ([7ebc572](https://github.com/bitrouter/bitrouter/commit/7ebc572ef33cb902a8a1ecea2b7d351a1300c4c1))
- *(server-tools)* Router-executed server-side tool loop ([#555](https://github.com/bitrouter/bitrouter/pull/555)) - ([e41e1ce](https://github.com/bitrouter/bitrouter/commit/e41e1cef6481929918f001ca1ec4e54e95d99988))
- *(skills)* [**breaking**] Unify discovery and conform to SEP-2640 ([#870](https://github.com/bitrouter/bitrouter/pull/870)) - ([7ee79ea](https://github.com/bitrouter/bitrouter/commit/7ee79eab35700d02bd3b6e795b0f5aafab36a64d))
- *(skills)* [**breaking**] Serve over MCP (SEP-2640), cut installer ([#770](https://github.com/bitrouter/bitrouter/pull/770)) - ([afeb3ab](https://github.com/bitrouter/bitrouter/commit/afeb3ab50d663199843cc1984fbfc0bf4de02814))
- *(skills)* [**breaking**] Converge marketplace.json on Claude Code native schema ([#512](https://github.com/bitrouter/bitrouter/pull/512)) - ([0f83a39](https://github.com/bitrouter/bitrouter/commit/0f83a399fa21c414a4c55c6c0e4e93001aac6d43))
- *(skills)* Skills gateway client — bitrouter-skills crate + CLI ([#511](https://github.com/bitrouter/bitrouter/pull/511)) - ([5de0786](https://github.com/bitrouter/bitrouter/commit/5de0786a811a0eedaf77ba981fd64f418350cee7))
- *(spawn)* Launch coding agents through BitRouter via `bitrouter spawn` ([#584](https://github.com/bitrouter/bitrouter/pull/584)) - ([5ca7ac8](https://github.com/bitrouter/bitrouter/commit/5ca7ac8c823d0b5d7f85f89d8d18b1dbcdc0cef0))
- *(start)* Surface daemon failure reason inline, not "see log file" - ([2e17e53](https://github.com/bitrouter/bitrouter/commit/2e17e53fbbca76234208e43b42d02362fc6442f1))
- *(substrate)* Detach/reattach session robustness ([#743](https://github.com/bitrouter/bitrouter/pull/743)) - ([9fb7f92](https://github.com/bitrouter/bitrouter/commit/9fb7f92a588608c424e73ee5dea28d1475244fc9))
- *(telemetry)* Live account-bearer refresh + $lib/$screen_name attributes ([#598](https://github.com/bitrouter/bitrouter/pull/598)) - ([b0f45e8](https://github.com/bitrouter/bitrouter/commit/b0f45e827e787d031d92d8f61770f636a1136475))
- *(telemetry)* Account-authenticated exports + anonymous opt-out ([#596](https://github.com/bitrouter/bitrouter/pull/596)) - ([d6406dd](https://github.com/bitrouter/bitrouter/commit/d6406ddfbb939beddb9e5cb9f4b504eb7f62f4ab))
- *(tenancy)* Connect-time egress guard for managed upstream requests ([#1086](https://github.com/bitrouter/bitrouter/pull/1086)) - ([bb1ec0f](https://github.com/bitrouter/bitrouter/commit/bb1ec0f52d3dffba44a8ecc0c94e211634a29d11))
- *(tools)* Function strict + provider-defined tools - ([0769c82](https://github.com/bitrouter/bitrouter/commit/0769c8288f01c7e7d210eb28aec9635b65b352fe))
- *(tools)* `bitrouter tools list|status|discover` over configured MCP servers - ([ea7f6a4](https://github.com/bitrouter/bitrouter/commit/ea7f6a4b49b3df96898384fc11b441fea1967882))
- *(trajectory)* Reduce replayable health - ([53114b4](https://github.com/bitrouter/bitrouter/commit/53114b404e66202aa35340db4a547cd4c5e75bdd))
- *(trajectory)* Add durable event ledger - ([41ef9ad](https://github.com/bitrouter/bitrouter/commit/41ef9ad3a892df40c5ebf47e6b38555b98318171))
- *(tui)* Add supervised background agent control deck ([#927](https://github.com/bitrouter/bitrouter/pull/927)) - ([4ac3d62](https://github.com/bitrouter/bitrouter/commit/4ac3d620a0ac0ae7377095cde742b1e60b4a32b3))
- *(tui)* Adopt native scrollback ([#904](https://github.com/bitrouter/bitrouter/pull/904)) - ([b8ed285](https://github.com/bitrouter/bitrouter/commit/b8ed2854197a4a3d3dfb8ea4b20ff110420828bb))
- *(tui)* Replace dashboard with conversation - ([6589188](https://github.com/bitrouter/bitrouter/commit/65891881df6b4584a154955bb05c80cc29427351))
- *(tui)* Improve scrollback and transcript rendering ([#899](https://github.com/bitrouter/bitrouter/pull/899)) - ([a59bd6b](https://github.com/bitrouter/bitrouter/commit/a59bd6b3fe1537138d1ae88ddda1839b3673dfa9))
- *(tui)* Scrollable PTY panes (host scrollback + mouse forwarding) ([#734](https://github.com/bitrouter/bitrouter/pull/734)) - ([9eb1186](https://github.com/bitrouter/bitrouter/commit/9eb1186a011dd2f5036d3c9964572ee6604fabe2))
- *(tui)* Wire MCP and skills gateways into harnesses ([#732](https://github.com/bitrouter/bitrouter/pull/732)) - ([b199653](https://github.com/bitrouter/bitrouter/commit/b1996539706991407a1e5f1dc67ab59bf951f80a))
- *(tui)* Composite manager  ([#715](https://github.com/bitrouter/bitrouter/pull/715)) - ([7a72dff](https://github.com/bitrouter/bitrouter/commit/7a72dfffc997d9b7becc1cf2f77fc57573674f23))
- *(update)* Add bitrouter update self-updater ([#607](https://github.com/bitrouter/bitrouter/pull/607)) - ([2b95d0c](https://github.com/bitrouter/bitrouter/commit/2b95d0c941930c8a7b10c58e33b5c66e2db16e4d))
- Support native Responses audio and video ([#1134](https://github.com/bitrouter/bitrouter/pull/1134)) - ([addb52e](https://github.com/bitrouter/bitrouter/commit/addb52e8ad94f690855987fa45be4ac0c2e397e4))
- Route inference through Executions upstreams ([#1108](https://github.com/bitrouter/bitrouter/pull/1108)) - ([873fb60](https://github.com/bitrouter/bitrouter/commit/873fb6010ec5fd303cab29f8f7494b05569de8c2))
- Expose attempt finish in executions beta.2 ([#1084](https://github.com/bitrouter/bitrouter/pull/1084)) - ([f6144ee](https://github.com/bitrouter/bitrouter/commit/f6144ee0a908309c0f7c01004caea6b657624872))
- Unify execution evidence and protocol compatibility ([#1093](https://github.com/bitrouter/bitrouter/pull/1093)) - ([3016efe](https://github.com/bitrouter/bitrouter/commit/3016efe74c37cde01bd44af5599c182d056d3e97))
- Version the standalone Control API ([#1087](https://github.com/bitrouter/bitrouter/pull/1087)) - ([08e03f5](https://github.com/bitrouter/bitrouter/commit/08e03f5f704b55842c42aa4d0a27d5756d7cde34))
- Add caller-addressed executions ([#1083](https://github.com/bitrouter/bitrouter/pull/1083)) - ([bacb024](https://github.com/bitrouter/bitrouter/commit/bacb0245f75ed389cb1df864e8fbfb166160dc9d))
- [**breaking**] Support PostgreSQL tenant authority ([#1071](https://github.com/bitrouter/bitrouter/pull/1071)) - ([566fafe](https://github.com/bitrouter/bitrouter/commit/566fafe37df3c668d045dfa2791f2dc0d5c68e3f))
- Serve configured routes under tenant authority ([#1069](https://github.com/bitrouter/bitrouter/pull/1069)) - ([2dc04a1](https://github.com/bitrouter/bitrouter/commit/2dc04a1cf7e9679ba11b92b5f3d0e7330f760a94))
- Split product CI and install the core through BRO ([#1066](https://github.com/bitrouter/bitrouter/pull/1066)) - ([551af41](https://github.com/bitrouter/bitrouter/commit/551af41341e326249c43c8aa91fd9b0b789b7c22))
- Check configured provider endpoints ([#1060](https://github.com/bitrouter/bitrouter/pull/1060)) - ([0824ebe](https://github.com/bitrouter/bitrouter/commit/0824ebe7dc8f522f84a76540e7c7bc1a120dbb6b))
- Complete native gateway execution and authority support ([#1047](https://github.com/bitrouter/bitrouter/pull/1047)) - ([a7681ac](https://github.com/bitrouter/bitrouter/commit/a7681ace38d534e20e7cdbde87697e69c4ffaf01))
- Authenticate private ordered adapter attempts ([#1031](https://github.com/bitrouter/bitrouter/pull/1031)) - ([9ea8a9f](https://github.com/bitrouter/bitrouter/commit/9ea8a9fab1d649b4ee1b2f4ff75654b9642c75ef))
- Add ordered provider-native controls ([#1029](https://github.com/bitrouter/bitrouter/pull/1029)) - ([ac113fd](https://github.com/bitrouter/bitrouter/commit/ac113fd952556bb3affe554b4b773f593df9d979))
- Observe exact retained admission profiles ([#1027](https://github.com/bitrouter/bitrouter/pull/1027)) - ([38eb495](https://github.com/bitrouter/bitrouter/commit/38eb495bc3a249e50aea90cfcd1267e72f779365))
- Share admission health across explicit groups ([#1026](https://github.com/bitrouter/bitrouter/pull/1026)) - ([59088a4](https://github.com/bitrouter/bitrouter/commit/59088a468cb90ef645e5a0c52351f0115a0ae3c1))
- Preserve absent generation defaults per request ([#1025](https://github.com/bitrouter/bitrouter/pull/1025)) - ([ac03e6f](https://github.com/bitrouter/bitrouter/commit/ac03e6f0b7d02962d184b72b55d0a31c57eb8b84))
- Bind request generation defaults envelopes ([#1024](https://github.com/bitrouter/bitrouter/pull/1024)) - ([d1bfd4a](https://github.com/bitrouter/bitrouter/commit/d1bfd4abe6fdb5414c8a38a9cb8e2767f5f42ca0))
- Add profiled dispatch and request defaults ([#1023](https://github.com/bitrouter/bitrouter/pull/1023)) - ([8b3dc49](https://github.com/bitrouter/bitrouter/commit/8b3dc491c917ccda45b1c626e0f3f3033921d0b5))
- Support ordered tenant dispatch ([#1019](https://github.com/bitrouter/bitrouter/pull/1019)) - ([dbf2cbc](https://github.com/bitrouter/bitrouter/commit/dbf2cbc2941290619c0466923c96228f2f479a5d))
- Decouple gateway capacity from directory size ([#1020](https://github.com/bitrouter/bitrouter/pull/1020)) - ([4c3a6da](https://github.com/bitrouter/bitrouter/commit/4c3a6da14387d15fc1311c0c3207a347a31edad8))
- Complete tenant gateway service APIs ([#1015](https://github.com/bitrouter/bitrouter/pull/1015)) - ([07cc1bb](https://github.com/bitrouter/bitrouter/commit/07cc1bb4812b27a40582b22298fff125dca50ec5))
- Add optional Axum protocol adapters ([#1008](https://github.com/bitrouter/bitrouter/pull/1008)) - ([80550c9](https://github.com/bitrouter/bitrouter/commit/80550c9b2079a6e23ceeeb6babf922a77e99b5bb))
- Implement resource tenancy ([#999](https://github.com/bitrouter/bitrouter/pull/999)) - ([e10665e](https://github.com/bitrouter/bitrouter/commit/e10665ecbef194395cf157cfef023e04af360bd3))
- Add default-on HTTP/2 transport ([#994](https://github.com/bitrouter/bitrouter/pull/994)) - ([1d386ae](https://github.com/bitrouter/bitrouter/commit/1d386ae457d982bed8c16ca9c3da38d5bf838a89))
- Implement registry v1 lifecycle ([#993](https://github.com/bitrouter/bitrouter/pull/993)) - ([25c8239](https://github.com/bitrouter/bitrouter/commit/25c8239049c0da80d08f3c152dc35710e62199bd))
- Add native shared gateway operation ([#990](https://github.com/bitrouter/bitrouter/pull/990)) - ([a8224a3](https://github.com/bitrouter/bitrouter/commit/a8224a3758d5fa0ca7092f7513c97704230db290))
- Add router request checks and receipts ([#919](https://github.com/bitrouter/bitrouter/pull/919)) - ([2b01d2e](https://github.com/bitrouter/bitrouter/commit/2b01d2e6eab72274fb4b3571534fb5c9e656746b))
- Optimize routes from observed history ([#833](https://github.com/bitrouter/bitrouter/pull/833)) - ([9fa7a4c](https://github.com/bitrouter/bitrouter/commit/9fa7a4c9973164bf2cb9b5f7339476b365888254))
- Publish bitrouter/auto as the router slug ([#788](https://github.com/bitrouter/bitrouter/pull/788)) - ([8b702eb](https://github.com/bitrouter/bitrouter/commit/8b702eb9376ea10025e5d4f1643a23e14f9e4565))
- Guide @auto workflow optimization ([#779](https://github.com/bitrouter/bitrouter/pull/779)) - ([bbca8ec](https://github.com/bitrouter/bitrouter/commit/bbca8eca2185bc036fb3d6ab3974dc1f07cfca59))
- Add MCP registry discovery (mcp search/list/add) ([#759](https://github.com/bitrouter/bitrouter/pull/759)) - ([6096874](https://github.com/bitrouter/bitrouter/commit/60968740e275e2ee84cc42f94dd184a775592d64))
- Add cache-aware routing, Terminus 2 identity, and Claude bridge ([#717](https://github.com/bitrouter/bitrouter/pull/717)) - ([0a4f3ee](https://github.com/bitrouter/bitrouter/commit/0a4f3ee9b93958a3f6fc9725c1dbad334545a8f7))
- Ship Claude Code and Codex agent plugins ([#683](https://github.com/bitrouter/bitrouter/pull/683)) - ([6ea6458](https://github.com/bitrouter/bitrouter/commit/6ea6458926e0bde62ffd55415d4cd2460c7af34a))
- Configurable upstream HTTP timeouts ([#662](https://github.com/bitrouter/bitrouter/pull/662)) - ([88d1e4d](https://github.com/bitrouter/bitrouter/commit/88d1e4da5a774bf44a7e569be2fda3e60dd47c7a))
- Make registry dist runtime-only ([#641](https://github.com/bitrouter/bitrouter/pull/641)) - ([733bf7f](https://github.com/bitrouter/bitrouter/commit/733bf7f576607dd5e47ca0853e241df531e3468e))
- Refactor registry provider variants ([#639](https://github.com/bitrouter/bitrouter/pull/639)) - ([0436241](https://github.com/bitrouter/bitrouter/commit/04362417b9821b715d9c858789083534cf302a3b))
- Read the existing Claude Code session for Claude subscription auth ([#590](https://github.com/bitrouter/bitrouter/pull/590)) - ([a720eb2](https://github.com/bitrouter/bitrouter/commit/a720eb231faab462de5c9b8929f67323772b0d3f))
- Bitrouter-cloud SDK + LLM provider with OAuth or API-key onboarding ([#486](https://github.com/bitrouter/bitrouter/pull/486)) - ([35e8894](https://github.com/bitrouter/bitrouter/commit/35e8894a461088a78540b7536c50137a1703d414))
- PKCE OAuth login for Anthropic and OpenAI Codex ([#481](https://github.com/bitrouter/bitrouter/pull/481)) - ([62d3b29](https://github.com/bitrouter/bitrouter/commit/62d3b29855039c51828a35e003a454cac457df18))

### 🐛 Bug Fixes

- *(agents)* Yaml_scalar must quote the empty string - ([c3493ad](https://github.com/bitrouter/bitrouter/commit/c3493adae66b58c18b1c4299f5d810f1b17a6c67))
- *(apps)* Chmod control socket to 0600 after bind - ([f374028](https://github.com/bitrouter/bitrouter/commit/f374028f0a2380211f82fd132976f240bea393e5))
- *(attestation)* [**breaking**] Pin & assert TDX base MRs ([#567](https://github.com/bitrouter/bitrouter/pull/567)) ([#578](https://github.com/bitrouter/bitrouter/pull/578)) - ([62e412c](https://github.com/bitrouter/bitrouter/commit/62e412cd5b035b7b4e379cb14829f9d4c599bfec))
- *(attestation)* Enforce DCAP TCB status floor ([#573](https://github.com/bitrouter/bitrouter/pull/573)) - ([5193bf9](https://github.com/bitrouter/bitrouter/commit/5193bf9cece32e1ae006e876e180d73d0c8e7356))
- *(auth)* Preserve fallback semantics - ([6f6185d](https://github.com/bitrouter/bitrouter/commit/6f6185d13522d3f496c9d54e7b72d7a035e5f657))
- *(auth)* Redact extension failures - ([1a41c85](https://github.com/bitrouter/bitrouter/commit/1a41c85206327c76982e479880e393bf67cc14e4))
- *(auth)* Skip_auth=true admits every request as local (claude code / litellm compat) - ([2a1c784](https://github.com/bitrouter/bitrouter/commit/2a1c784dc6764e63cbfa5758f7ae10fab4475bef))
- *(benchmark)* Inject workflow harness hints - ([970c687](https://github.com/bitrouter/bitrouter/commit/970c687dd89a1b44e89f44fc4ce792587d48ee57))
- *(benchmark)* Surface policy decisions in logs - ([c5ce372](https://github.com/bitrouter/bitrouter/commit/c5ce37270ea6e6a1e82886f3f8b760ae633c776c))
- *(bitrouter)* Drop duplicate reqwest dep entry ([#485](https://github.com/bitrouter/bitrouter/pull/485)) - ([d65fd1b](https://github.com/bitrouter/bitrouter/commit/d65fd1b6a2a3389f4707676de658c8a40a8488fb))
- *(bro)* Box permission observation events - ([c215cb7](https://github.com/bitrouter/bitrouter/commit/c215cb7ffd53d4885a3f73ed6f9d3520026c93f0))
- *(bro)* Gate checks and preserve handoff ancestry - ([2e8fbdf](https://github.com/bitrouter/bitrouter/commit/2e8fbdfd46d3dc36c41ff3fd11d0518aaadfe704))
- *(bro)* Simplify controlled input and test setup - ([1b4ddb4](https://github.com/bitrouter/bitrouter/commit/1b4ddb4b5f4338b8d2ae8ee80073a70053ce6e02))
- *(bro)* Drain Unix terminal input across resize - ([1a75fe8](https://github.com/bitrouter/bitrouter/commit/1a75fe887322836fd6422a081c92a60db5e95840))
- *(bro)* Wait for terminal continuation - ([bf51790](https://github.com/bitrouter/bitrouter/commit/bf517901528ca934ff9daea7bd71f3ef124d8d77))
- *(bro)* Preserve optional ACP boundaries - ([f3a1c28](https://github.com/bitrouter/bitrouter/commit/f3a1c288c28fab2cdc0f5922e7ee7d223338a208))
- *(bro)* Resume confirmed ACP sessions - ([56e5b7f](https://github.com/bitrouter/bitrouter/commit/56e5b7fae0fcbfefce4ff884117c5d35713c1312))
- *(bro)* Recover unopened ACP metadata - ([b2df3ff](https://github.com/bitrouter/bitrouter/commit/b2df3ff6b6ec3a40ca6aab16d403dad112d5c960))
- *(bro)* Preserve bounded native history - ([13a150b](https://github.com/bitrouter/bitrouter/commit/13a150b62092df248feac8150619f132b142f999))
- *(bro)* Coordinate native budget admission - ([8dc49a7](https://github.com/bitrouter/bitrouter/commit/8dc49a7a7a4629709c892343422b3cded946855a))
- *(bro)* Resume native Goal checkpoints safely - ([78732e1](https://github.com/bitrouter/bitrouter/commit/78732e1a3425230d5f1c6120a20b4a7da5bd58a7))
- *(bro)* Reconcile unaccepted worker dispatches - ([7f9a0c8](https://github.com/bitrouter/bitrouter/commit/7f9a0c8af7bc4e7143c2f57b16d678b838b17e33))
- *(bro)* Preserve frozen MCP configuration - ([6375a53](https://github.com/bitrouter/bitrouter/commit/6375a533abfc05736306c398202f9fdbede0ff68))
- *(bro)* Recover pending ACP admissions - ([6369b60](https://github.com/bitrouter/bitrouter/commit/6369b60c7b3ccea77ab09a245fa18b63c635f99a))
- *(bro)* Scope Unix goal test helpers - ([90e7bd0](https://github.com/bitrouter/bitrouter/commit/90e7bd0d95f33ecd9ca5084b0d793d6030369483))
- *(bro)* Verify goal execution and recovery - ([3ec5457](https://github.com/bitrouter/bitrouter/commit/3ec5457547060106b839c597652026e62778880c))
- *(bro)* Persist input resolution and confirm model work - ([ba178bf](https://github.com/bitrouter/bitrouter/commit/ba178bfe13dbf2228b7073ef81a5b225a01eb79c))
- *(bro)* Stabilize native sessions and TUI ([#970](https://github.com/bitrouter/bitrouter/pull/970)) - ([44ff972](https://github.com/bitrouter/bitrouter/commit/44ff9728f2467e81447761d94a8c63bf75d2372a))
- *(chat)* Show the session log when a launch fails ([#857](https://github.com/bitrouter/bitrouter/pull/857)) - ([6ca6e60](https://github.com/bitrouter/bitrouter/commit/6ca6e60066c1e0bb8955b3a65a544bb49cb650b8))
- *(chat)* Drop provider-defined tools (no chat wire form) ([#553](https://github.com/bitrouter/bitrouter/pull/553)) - ([aa58bac](https://github.com/bitrouter/bitrouter/commit/aa58bacad91e2558b1b3bd76786a305d3c2b0631))
- *(ci)* Scope Cargo checks and bound release history ([#1107](https://github.com/bitrouter/bitrouter/pull/1107)) - ([ad18a82](https://github.com/bitrouter/bitrouter/commit/ad18a82ec424203f2db8f5a03f986370867f06ff))
- *(ci)* Restore compatibility with Rust stable ([#955](https://github.com/bitrouter/bitrouter/pull/955)) - ([b0312a6](https://github.com/bitrouter/bitrouter/commit/b0312a667badb5bfd88833501eb03ad1a91956ad))
- *(claude-code)* Support setup-token oauth env - ([6bab1a2](https://github.com/bitrouter/bitrouter/commit/6bab1a23f63a9df90eea64f7e51ca2eff4c5279b))
- *(claude-code)* Detect subscription traffic by the agent-profile beta ([#594](https://github.com/bitrouter/bitrouter/pull/594)) - ([d528b47](https://github.com/bitrouter/bitrouter/commit/d528b47420dc941e77484cb1f8f8c9155a680858))
- *(cli)* Onboard into the default ACP TUI ([#886](https://github.com/bitrouter/bitrouter/pull/886)) - ([d357ee9](https://github.com/bitrouter/bitrouter/commit/d357ee9a0370238ceb0ad4a6b6ba006a966b30da))
- *(cli)* Harden trajectory operations - ([9ea8d4a](https://github.com/bitrouter/bitrouter/commit/9ea8d4a314880cdbef4eeafbe87a1de48b18b9cc))
- *(cli)* Correct auth login --scope help to namespace-read ([#513](https://github.com/bitrouter/bitrouter/pull/513)) - ([b420fc1](https://github.com/bitrouter/bitrouter/commit/b420fc1d347a73e97558d5c4133d2c318bbc17e4))
- *(cli)* Daemon log file lives next to config, not in launcher's CWD - ([7784912](https://github.com/bitrouter/bitrouter/commit/77849126fe0a0bafae1ba9c26ea662f4302c9ce1))
- *(cli)* Control socket lives next to config; `status` reports stopped - ([902cf12](https://github.com/bitrouter/bitrouter/commit/902cf127329a91b9e4e101cf32e03f9cf36819be))
- *(cli)* Error_report review followups — tighter sqlite hint, testable writer - ([9c44e8e](https://github.com/bitrouter/bitrouter/commit/9c44e8e376b4ef64cde869ba7d42a65385d3aaec))
- *(cli)* Detach daemon, SIGHUP reload, restart escalation - ([2eeb917](https://github.com/bitrouter/bitrouter/commit/2eeb91734019e3074617bd81d33d24049e7ddff6))
- *(codex)* Preserve ACP tools through Responses ([#892](https://github.com/bitrouter/bitrouter/pull/892)) - ([6f10d52](https://github.com/bitrouter/bitrouter/commit/6f10d52808ebf95ba98969f2652a998b13841c5e))
- *(codex)* Harden Codex spawn checks ([#632](https://github.com/bitrouter/bitrouter/pull/632)) - ([e2264d6](https://github.com/bitrouter/bitrouter/commit/e2264d636e35689a4ac4366c421836cf4c43ed72))
- *(config)* Make server.log_level set the log filter ([#806](https://github.com/bitrouter/bitrouter/pull/806)) - ([6c90156](https://github.com/bitrouter/bitrouter/commit/6c9015690342fbae8d661aa8676fea149d7cb0a9))
- *(config)* Don't expand ${VAR} inside YAML comments ([#609](https://github.com/bitrouter/bitrouter/pull/609)) - ([7628d98](https://github.com/bitrouter/bitrouter/commit/7628d9855412da2a51e07ac11fe31a8b3510850e))
- *(daemon)* Authenticate restart kill target - ([ba3a5a4](https://github.com/bitrouter/bitrouter/commit/ba3a5a45c4d86b2c275a6bde1c7ba52aac5695cf))
- *(daemon)* Await restart process exit - ([159270e](https://github.com/bitrouter/bitrouter/commit/159270e0d3f5dd5670d6972c66e61c997461eb16))
- *(daemon)* Re-apply built-in provider catalog on file reload ([#476](https://github.com/bitrouter/bitrouter/pull/476)) - ([0bd11aa](https://github.com/bitrouter/bitrouter/commit/0bd11aaf84bf115fd6e9bfd4315400b33dfff166))
- *(db)* Normalize anchored SQLite URLs on Windows - ([7193cd9](https://github.com/bitrouter/bitrouter/commit/7193cd92c403034a1e1c5d9f78b4f77a4b124358))
- *(eval)* Preserve unguarded policy subjects - ([2fffd8f](https://github.com/bitrouter/bitrouter/commit/2fffd8f7d311e97c33017b1eb5e06eab63010a85))
- *(eval)* Scope trajectory decision credit - ([9bb038f](https://github.com/bitrouter/bitrouter/commit/9bb038fcf77607f1dec3eb4f733ac4c129462ff3))
- *(executions)* Admit anthropic-version 2026-10-21 ([#1146](https://github.com/bitrouter/bitrouter/pull/1146)) - ([f7da741](https://github.com/bitrouter/bitrouter/commit/f7da741cbcec591cd1b57e2449a78ab0826c8659))
- *(executions)* Refuse provider-executed tools ([#1112](https://github.com/bitrouter/bitrouter/pull/1112)) - ([887b8d2](https://github.com/bitrouter/bitrouter/commit/887b8d2eff9ee10bc5f57463cc80fd2ddc462f9a))
- *(fleet)* Non-blocking spawn/prompt so long turns don't time out ([#737](https://github.com/bitrouter/bitrouter/pull/737)) - ([84c1e99](https://github.com/bitrouter/bitrouter/commit/84c1e992fdebf7b9379caaeecfc6cfb19c581023))
- *(gateway)* Refuse file inputs that would lose data ([#1096](https://github.com/bitrouter/bitrouter/pull/1096)) - ([6ab0d82](https://github.com/bitrouter/bitrouter/commit/6ab0d82e4bf85fcaa952c7c788138c2b193655ae))
- *(gateway)* Prevent shared credential and lease contention ([#995](https://github.com/bitrouter/bitrouter/pull/995)) - ([137aec9](https://github.com/bitrouter/bitrouter/commit/137aec9f9508a96e2e006b0d44a779cad418192b))
- *(launch)* Say `launch:` not `spawn:` in console output ([#798](https://github.com/bitrouter/bitrouter/pull/798)) - ([ea92378](https://github.com/bitrouter/bitrouter/commit/ea923785ad598dd853fd95778f74a4cc296fbf74))
- *(mcp,http)* JSON-RPC id round-trip + 401 WWW-Authenticate - ([7268291](https://github.com/bitrouter/bitrouter/commit/72682916d5e229e6fb708bd15114ba81e4f92d58))
- *(metadata)* Drop dead message slot + system caching - ([e9bdf2a](https://github.com/bitrouter/bitrouter/commit/e9bdf2afabdd0478343efc2f7869fbde18b061a6))
- *(metering)* Preserve usage across trace restarts - ([fddb958](https://github.com/bitrouter/bitrouter/commit/fddb958645d91c5b277789c8c175312e5ab81f26))
- *(metering)* Close P0/P2/P3 findings from final OSS-refactor review - ([61ce2fb](https://github.com/bitrouter/bitrouter/commit/61ce2fbe64f046a326f49f4d78b766b19966ab50))
- *(metering)* Drop dead PricingUnavailable + clean e2e settlement refs - ([3aeb4aa](https://github.com/bitrouter/bitrouter/commit/3aeb4aa201c8ce41492363119956d792cf090e17))
- *(pipeline)* Settle routing failures - ([3db74eb](https://github.com/bitrouter/bitrouter/commit/3db74ebabb75c545c868adcfaedc69923edfe1df))
- *(policy)* Bind progress guard evidence - ([fcbbacc](https://github.com/bitrouter/bitrouter/commit/fcbbacc1bbb792b798773a5d169420a95dbfaa79))
- *(policy)* Make runtime mode authoritative ([#761](https://github.com/bitrouter/bitrouter/pull/761)) - ([a44a6c8](https://github.com/bitrouter/bitrouter/commit/a44a6c87f0a9da357d44eb5cca57e70914c8381c))
- *(policy)* Compile atomic writes cleanly on Windows - ([a6be7cf](https://github.com/bitrouter/bitrouter/commit/a6be7cf10a972efc7f283a2c07f0010ae191cce5))
- *(policy)* Hot-reload the PolicyStore on bitrouter reload - ([12c9655](https://github.com/bitrouter/bitrouter/commit/12c9655400e75d2ee96eb80c8629e69e8d9fd75c))
- *(protocol)* Round-trip native tool items ([#1143](https://github.com/bitrouter/bitrouter/pull/1143)) - ([e0dbc6a](https://github.com/bitrouter/bitrouter/commit/e0dbc6a6836c233c9abe6eed758abb3028820c23))
- *(protocol)* Replay inline Responses reasoning ([#1120](https://github.com/bitrouter/bitrouter/pull/1120)) - ([bd3acc7](https://github.com/bitrouter/bitrouter/commit/bd3acc7e89fc76ff9305973f6e2c9e51ebd40e82))
- *(protocol)* Translate tool_choice across protocols ([#549](https://github.com/bitrouter/bitrouter/pull/549)) - ([8e60ce5](https://github.com/bitrouter/bitrouter/commit/8e60ce5e9e855d13f9d82e1381bafd4fcd0564bf))
- *(registry)* Correct OpenAI long-context prices ([#1166](https://github.com/bitrouter/bitrouter/pull/1166)) - ([a64b160](https://github.com/bitrouter/bitrouter/commit/a64b1608c9fdbf092b9562167b62c3e56fa7df4f))
- *(registry)* Repair stale OpenRouter bindings ([#1030](https://github.com/bitrouter/bitrouter/pull/1030)) - ([8c48ece](https://github.com/bitrouter/bitrouter/commit/8c48ece0745f3efc699024fb0eedacb7b72f387f))
- *(registry)* Exclude batch catalog variants ([#1014](https://github.com/bitrouter/bitrouter/pull/1014)) - ([db26e29](https://github.com/bitrouter/bitrouter/commit/db26e296dce70e4717eea2d4abeb19e16464daa4))
- *(registry)* Recover sync and refresh catalog ([#969](https://github.com/bitrouter/bitrouter/pull/969)) - ([f252013](https://github.com/bitrouter/bitrouter/commit/f252013cafecfb7a18ead7accb7b148f99ad41e0))
- *(release)* Omit test-only registry dependency ([#940](https://github.com/bitrouter/bitrouter/pull/940)) - ([a85e592](https://github.com/bitrouter/bitrouter/commit/a85e592915d41bb259390e9b169ae3f753a0f79e))
- *(release)* Package registry build inputs ([#889](https://github.com/bitrouter/bitrouter/pull/889)) - ([17e927a](https://github.com/bitrouter/bitrouter/commit/17e927a6b1c9fe00a7fcfe7f7728c52466a1263e))
- *(responses)* Round-trip OpenAI shell tool items ([#1141](https://github.com/bitrouter/bitrouter/pull/1141)) - ([a1c8d7f](https://github.com/bitrouter/bitrouter/commit/a1c8d7ff3f6910a799cff2225e6cd652056f1378))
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
- *(router)* Correct research measurement reports ([#874](https://github.com/bitrouter/bitrouter/pull/874)) - ([4fcd801](https://github.com/bitrouter/bitrouter/commit/4fcd8018d8c6141a2e08105bad894d33c8298900))
- *(routing)* Split failed tool followups into recovery - ([4a18679](https://github.com/bitrouter/bitrouter/commit/4a1867915b1aeb217bc58bafb2434351c5cb7c46))
- *(routing)* Learn adequacy from settlement - ([a24bb9d](https://github.com/bitrouter/bitrouter/commit/a24bb9db2ef5d71ecd46fa9cf776a9c18959c8e2))
- *(routing)* Log adequacy observation decisions - ([999ac31](https://github.com/bitrouter/bitrouter/commit/999ac31e9f618b9790377541993224874f3f5c67))
- *(routing)* Skip non-explorable opening observations - ([f0e770c](https://github.com/bitrouter/bitrouter/commit/f0e770cc752167b58c341fbe8026f02c1eb5e035))
- *(routing)* Advance exploration on stream disconnect - ([db25699](https://github.com/bitrouter/bitrouter/commit/db256996e1f94e8e4fcc0541a676148806ba63fb))
- *(routing)* Observe explicit route service ids - ([0d42938](https://github.com/bitrouter/bitrouter/commit/0d4293890165402ccf1c523edae5661cfe4c35ba))
- *(sdk)* Normalize routed stream usage ([#887](https://github.com/bitrouter/bitrouter/pull/887)) - ([b26635b](https://github.com/bitrouter/bitrouter/commit/b26635b5909e1d69a59a193aa520a9832e21726f))
- *(sdk)* Isolate protocol request extras ([#733](https://github.com/bitrouter/bitrouter/pull/733)) - ([dffc9a9](https://github.com/bitrouter/bitrouter/commit/dffc9a9efdd872e2e69605ccfae6f27b11d8bcd4))
- *(sdk)* Preserve upstream bad requests ([#716](https://github.com/bitrouter/bitrouter/pull/716)) - ([d6872ba](https://github.com/bitrouter/bitrouter/commit/d6872ba1ed73fd6d600b99c6c1a5adab063b699d))
- *(sdk)* Preserve token limits and upstream errors ([#692](https://github.com/bitrouter/bitrouter/pull/692)) - ([495b1e9](https://github.com/bitrouter/bitrouter/commit/495b1e9aa4de4e79f877ca2d7fda0cf88bffad65))
- *(serve)* Chdir to bitrouter home + create sqlite db on first run - ([623ed94](https://github.com/bitrouter/bitrouter/commit/623ed94691138a3938f48ae7e8bc47a72995bc08))
- *(server-tools)* Send router errors to any target ([#1145](https://github.com/bitrouter/bitrouter/pull/1145)) - ([4aefbec](https://github.com/bitrouter/bitrouter/commit/4aefbecbab92198d955f25543955fc884f18eae5))
- *(tenancy)* Exit on owner loss, tolerate slow pings ([#1094](https://github.com/bitrouter/bitrouter/pull/1094)) - ([54d5bf7](https://github.com/bitrouter/bitrouter/commit/54d5bf7b1ecf4341f42354e40554f6ce5a1db416))
- *(test)* Synchronize permission replies and TUI frames ([#975](https://github.com/bitrouter/bitrouter/pull/975)) - ([80b94f6](https://github.com/bitrouter/bitrouter/commit/80b94f69d4071fdc54e570ff286b37e9dffaf486))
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
- *(tui)* Cancel deck jobs before exit cleanup ([#928](https://github.com/bitrouter/bitrouter/pull/928)) - ([6c94e60](https://github.com/bitrouter/bitrouter/commit/6c94e6013f3a5699232a4aaad544d49fb9c9472a))
- *(update)* Delegate managed installs ([#898](https://github.com/bitrouter/bitrouter/pull/898)) - ([72384d2](https://github.com/bitrouter/bitrouter/commit/72384d2926b3c573eb5c4f380fa3e458430d074a))
- *(update)* Detect npm installs in self-updater ([#689](https://github.com/bitrouter/bitrouter/pull/689)) - ([0cb6ce2](https://github.com/bitrouter/bitrouter/commit/0cb6ce2f40284d169e16114bb2e0c59f577b07aa))
- *(usage)* Price cache TTLs and control Chat streams ([#1163](https://github.com/bitrouter/bitrouter/pull/1163)) - ([eada949](https://github.com/bitrouter/bitrouter/commit/eada9491557c037f306e87cc0536b6be34406a7c))
- Start tenancy without scanning completed history ([#1072](https://github.com/bitrouter/bitrouter/pull/1072)) - ([d2d34df](https://github.com/bitrouter/bitrouter/commit/d2d34dfdb5644c52616441a71487fde64275c10c))
- Index persistent admission history ([#1068](https://github.com/bitrouter/bitrouter/pull/1068)) - ([fb0919c](https://github.com/bitrouter/bitrouter/commit/fb0919c34e544de0dc5f0ae22e0564a66ec30142))
- Recover intents beyond admission limits ([#1067](https://github.com/bitrouter/bitrouter/pull/1067)) - ([5feee26](https://github.com/bitrouter/bitrouter/commit/5feee26e714bd58e9a77371d4709e4a24888d5af))
- Preserve streamed reasoning aliases ([#1059](https://github.com/bitrouter/bitrouter/pull/1059)) - ([e9a7492](https://github.com/bitrouter/bitrouter/commit/e9a74921e95a1530d4cd64029c3b62d27c7fdc28))
- Qualify compatible Chat usage evidence ([#1049](https://github.com/bitrouter/bitrouter/pull/1049)) - ([8b0bedc](https://github.com/bitrouter/bitrouter/commit/8b0bedcc02917d824c9fc9dd74ad143671024dab))
- Make saved and running config state explicit ([#918](https://github.com/bitrouter/bitrouter/pull/918)) - ([78b6911](https://github.com/bitrouter/bitrouter/commit/78b69112c70bf9fe1f78cb4104790f7faba115ec))
- Point stale surfaces at commands that exist ([#799](https://github.com/bitrouter/bitrouter/pull/799)) - ([4eccfe9](https://github.com/bitrouter/bitrouter/commit/4eccfe9b08cb2d607cb16c482d61c24ab48bc999))
- Harden provider fallback errors ([#755](https://github.com/bitrouter/bitrouter/pull/755)) - ([0b03e2a](https://github.com/bitrouter/bitrouter/commit/0b03e2a3ed7d0abbf0ddd3755b36f22def30aa38))
- Record canonical stream timing and OTEL latency ([#697](https://github.com/bitrouter/bitrouter/pull/697)) - ([639ec9b](https://github.com/bitrouter/bitrouter/commit/639ec9b3ed9f0548102108d49699d99a34cb2740))
- Openai-chat refusal + hardening pass - ([2477b6c](https://github.com/bitrouter/bitrouter/commit/2477b6c15e095148d60ea11e2a6b4d92011cea7e))
- Align with docs 004/007 — Pass on no-pricing, key sign - ([689fa6b](https://github.com/bitrouter/bitrouter/commit/689fa6b479df516ff315b4e6c30cc8dad147ef42))

### 🚜 Refactor

- *(acp)* [**breaking**] One ACP stack, from the engine to a flat chat loop ([#848](https://github.com/bitrouter/bitrouter/pull/848)) - ([4aa89a7](https://github.com/bitrouter/bitrouter/commit/4aa89a7a69e16ab4a3c20983198583bda5a68be0))
- *(acp)* Move the ACP proxy engine into bitrouter-sdk ([#793](https://github.com/bitrouter/bitrouter/pull/793)) - ([72636a2](https://github.com/bitrouter/bitrouter/commit/72636a2a011068d5f45c9e63c9665c209543a22f))
- *(ai)* [**breaking**] Extract model integration (WIP) ([#962](https://github.com/bitrouter/bitrouter/pull/962)) - ([5b63978](https://github.com/bitrouter/bitrouter/commit/5b639784a94ce35ab10c1b09a475bd112d50e1ff))
- *(auth)* Move bitrouter-auth → apps/bitrouter/src/auth/ - ([834d629](https://github.com/bitrouter/bitrouter/commit/834d629f6408172cccf1aae3e5930a553179d401))
- *(bro)* Share managed ACP execution - ([489f117](https://github.com/bitrouter/bitrouter/commit/489f1171b601431151e2a2139a8bb7524be34129))
- *(bro)* Share native goal execution - ([d8ebcbe](https://github.com/bitrouter/bitrouter/commit/d8ebcbe30a23426f4b13728dd2e8905c2e91aada))
- *(cli)* [**breaking**] Remove Cloud commands from OSS ([#1123](https://github.com/bitrouter/bitrouter/pull/1123)) - ([a1c7445](https://github.com/bitrouter/bitrouter/commit/a1c7445c52695b4f09b8fa96baab9418f76b80ff))
- *(cli)* [**breaking**] Subcommand cleanup (placeholders + auth) ([#524](https://github.com/bitrouter/bitrouter/pull/524)) - ([c2f5fef](https://github.com/bitrouter/bitrouter/commit/c2f5fefbcf91315b117a4739c2e3a912088a3331))
- *(db)* [**breaking**] Drop MySQL support ([#1160](https://github.com/bitrouter/bitrouter/pull/1160)) - ([76f6caf](https://github.com/bitrouter/bitrouter/commit/76f6caf63dd06d31aa5270c4fbcc4501bf584e37))
- *(db)* Sea-orm migrations + all backends, no concrete driver ([#474](https://github.com/bitrouter/bitrouter/pull/474)) - ([f6a28dd](https://github.com/bitrouter/bitrouter/commit/f6a28dd78b52f1d038de2538b2a699e82d388888))
- *(docs)* Consolidate internal specs under docs/ ([#750](https://github.com/bitrouter/bitrouter/pull/750)) - ([b83775d](https://github.com/bitrouter/bitrouter/commit/b83775da9b67d0029bc6c17be76901e8effca823))
- *(mcp)* Remove OSS origin server ([#913](https://github.com/bitrouter/bitrouter/pull/913)) - ([862a398](https://github.com/bitrouter/bitrouter/commit/862a398018309f79852c1395d75e0224c5b46047))
- *(metering)* Demolish bitrouter-settlement, install apps/bitrouter/src/metering/ - ([60a2e1e](https://github.com/bitrouter/bitrouter/commit/60a2e1e40d36b9fb33ae192f3ca0ec0f5c3795cb))
- *(policy)* Make selection trajectory-aware - ([a27548c](https://github.com/bitrouter/bitrouter/commit/a27548cecbe753d962ee668ee14c26c0152b94c5))
- *(policy)* Move bitrouter-policy → apps/bitrouter/src/policy/ - ([4d94915](https://github.com/bitrouter/bitrouter/commit/4d94915a872a1e217da9382b276151e8c7a7e1da))
- *(routing)* Satisfy strict workspace clippy - ([e548910](https://github.com/bitrouter/bitrouter/commit/e548910244e989162bd048aa531c19f6e9b2976f))
- *(sdk)* [**breaking**] Move the OTLP renderer out of the SDK ([#851](https://github.com/bitrouter/bitrouter/pull/851)) - ([28fe8ef](https://github.com/bitrouter/bitrouter/commit/28fe8efd788b9070cbbc11ddddf4e59728f74a5f))
- *(sdk)* [**breaking**] Rename API protocols to spec names ([#504](https://github.com/bitrouter/bitrouter/pull/504)) - ([820ec67](https://github.com/bitrouter/bitrouter/commit/820ec675f56b7ae4b537829b4297fbee65c5274f))
- *(server-tools)* Move advisor/sub-agent into the SDK ([#576](https://github.com/bitrouter/bitrouter/pull/576)) - ([5ffe7b1](https://github.com/bitrouter/bitrouter/commit/5ffe7b13b0d808f45b82a70cc73f8450e5965114))
- *(substrate)* Drop detach/reattach + fleet machinery ([#751](https://github.com/bitrouter/bitrouter/pull/751)) - ([641d384](https://github.com/bitrouter/bitrouter/commit/641d3844be54a8b24d37958480134ad383004d10))
- *(tui)* [**breaking**] Move all drawing into bitrouter-tui ([#830](https://github.com/bitrouter/bitrouter/pull/830)) - ([afd3b5a](https://github.com/bitrouter/bitrouter/commit/afd3b5a3610754d0e8205629d9def2dda81701ff))
- *(tui)* Split state.rs into a state/ module ([#730](https://github.com/bitrouter/bitrouter/pull/730)) - ([d730e8e](https://github.com/bitrouter/bitrouter/commit/d730e8e9b1e6ad17dc452c27d6816c8dc053ee3f))
- [**breaking**] Retire guardrails and skills crates ([#1144](https://github.com/bitrouter/bitrouter/pull/1144)) - ([4219396](https://github.com/bitrouter/bitrouter/commit/421939651d32e7757bf22cc8529dae5151445c06))
- [**breaking**] Consolidate BitRouter Rust packages ([#1139](https://github.com/bitrouter/bitrouter/pull/1139)) - ([6b7b690](https://github.com/bitrouter/bitrouter/commit/6b7b690911ab968a9216192f09deca07c0d07fdb))
- Organize specifications and enforce admission ([#1090](https://github.com/bitrouter/bitrouter/pull/1090)) - ([40d0af6](https://github.com/bitrouter/bitrouter/commit/40d0af669ac3d9ca1a4cd5a05d2a600e383e2f6f))
- Remove the bitrouter-build helper crate ([#1077](https://github.com/bitrouter/bitrouter/pull/1077)) - ([f1ce963](https://github.com/bitrouter/bitrouter/commit/f1ce963f0d3cfb42d57bf4ec7cff2f1066a6287c))
- [**breaking**] Split the gateway and local BRO harness ([#1063](https://github.com/bitrouter/bitrouter/pull/1063)) - ([c94a158](https://github.com/bitrouter/bitrouter/commit/c94a158d3a43d8344bb6a953a613d10ce2f6e9b2))
- [**breaking**] Unify policy and service contracts ([#1055](https://github.com/bitrouter/bitrouter/pull/1055)) - ([32a61c1](https://github.com/bitrouter/bitrouter/commit/32a61c132fcb4faa1f510e3d4d734e7ef9646f2a))
- [**breaking**] Consolidate service and client boundaries ([#984](https://github.com/bitrouter/bitrouter/pull/984)) - ([beae591](https://github.com/bitrouter/bitrouter/commit/beae591bd367af9bab7b3a1d7526d815fb83060c))
- Consolidate BitRouter Cloud SDK ownership ([#846](https://github.com/bitrouter/bitrouter/pull/846)) - ([85bf264](https://github.com/bitrouter/bitrouter/commit/85bf264c27f53cec1bf5c56b7f3763475562d2da))
- Unify task-aware routing on agent_route/v1 ([#828](https://github.com/bitrouter/bitrouter/pull/828)) - ([ee4dbb2](https://github.com/bitrouter/bitrouter/commit/ee4dbb2e3930b5187828da6849af290d4e71882a))
- Remove attestation, fold plugins/ into crates/ ([#701](https://github.com/bitrouter/bitrouter/pull/701)) - ([e9896fa](https://github.com/bitrouter/bitrouter/commit/e9896fa321c29f753db3b76e4bd6d684d0307cf4))
- Relocate bitrouter-mcp crate under crates/ ([#704](https://github.com/bitrouter/bitrouter/pull/704)) - ([a01a118](https://github.com/bitrouter/bitrouter/commit/a01a1184bf7ebaf352c082897bdd1b6d0be3fd30))

### 📚 Documentation

- Correct hosted setup guidance ([#1052](https://github.com/bitrouter/bitrouter/pull/1052)) - ([53f4931](https://github.com/bitrouter/bitrouter/commit/53f4931ced1b4fe8b03df9a26c48d9800c84853e))
- Curate specs and engineering documentation ([#1013](https://github.com/bitrouter/bitrouter/pull/1013)) - ([e80d215](https://github.com/bitrouter/bitrouter/commit/e80d215abc3cd5f5a1c0cf491c15918d1116320e))
- Correct MCP spend report command ([#911](https://github.com/bitrouter/bitrouter/pull/911)) - ([9b5e581](https://github.com/bitrouter/bitrouter/commit/9b5e581dbb95f0cd3b888303433d722b87f0bc01))
- Sync status and launch docs ([#840](https://github.com/bitrouter/bitrouter/pull/840)) - ([5775cbc](https://github.com/bitrouter/bitrouter/commit/5775cbc0eea6ec4501fe7462ce4b44299b9cf3cb))
- Harden Harbor EC2 network preflight ([#838](https://github.com/bitrouter/bitrouter/pull/838)) - ([9e05f3b](https://github.com/bitrouter/bitrouter/commit/9e05f3ba21fd2f802cdb96764ce0a188ce69b298))
- Align docs with current CLI surfaces ([#802](https://github.com/bitrouter/bitrouter/pull/802)) - ([109f3ec](https://github.com/bitrouter/bitrouter/commit/109f3ece91cde14d0a248ec2141355014a63c36b))
- Correct routing surface docs ([#741](https://github.com/bitrouter/bitrouter/pull/741)) - ([735b316](https://github.com/bitrouter/bitrouter/commit/735b3162dd29264ced65d2e655fa4b47d68f188f))
- Align docs with current CLI ([#637](https://github.com/bitrouter/bitrouter/pull/637)) - ([29a693d](https://github.com/bitrouter/bitrouter/commit/29a693d9e97913b516449f9cfe11908d35c6af82))
- Post-OSS-cut cleanup of SDK doc + release-plz + e2e comments - ([15afe2f](https://github.com/bitrouter/bitrouter/commit/15afe2fa252126cf360c86a9ceacd73aab4d5dc8))

### ⚡ Performance

- *(trajectory)* Bound prefix lookup cardinality - ([af531e1](https://github.com/bitrouter/bitrouter/commit/af531e188ef6954f623d950699962a3d086f9668))
- *(trajectory)* Bound prefix correlation - ([ae6baac](https://github.com/bitrouter/bitrouter/commit/ae6baaca9785c33cd50de3252127796649b9ae23))
- Batch SQLite writes on the streaming path ([#1081](https://github.com/bitrouter/bitrouter/pull/1081)) - ([f4e30a8](https://github.com/bitrouter/bitrouter/commit/f4e30a8d3926b3bbac8171d869db78b7335290c2))
- Reuse bounded immutable control views ([#1056](https://github.com/bitrouter/bitrouter/pull/1056)) - ([5ba47d5](https://github.com/bitrouter/bitrouter/commit/5ba47d51dec8567bdaa9f36546cb65d1a35ca99d))

### 🎨 Styling

- Collapse nested if-let into let-chains (clippy collapsible_if) - ([6b53fbe](https://github.com/bitrouter/bitrouter/commit/6b53fbe66f055479d1ac7aeded4646ceb127e9d5))

### 🧪 Testing

- *(app)* Add end-to-end integration tests - ([7d92480](https://github.com/bitrouter/bitrouter/commit/7d92480529a98abf77472f3204af480d6daac44c))
- *(apps)* Perms, concurrency, malformed input, bad yaml - ([c00176d](https://github.com/bitrouter/bitrouter/commit/c00176d4f79c1fe0e6e2ff55f81d67cba63a164c))
- *(apps)* Integration tests for daemon control surface - ([1072a5f](https://github.com/bitrouter/bitrouter/commit/1072a5f350115c21701edb8aa523622000ca32c0))
- *(bro)* Stabilize fixtures and DAG waits - ([6e4a6c6](https://github.com/bitrouter/bitrouter/commit/6e4a6c65f0ac8b32177a7c3158d1a08f39779ed6))
- *(bro)* Preserve PTY stdin across shells - ([27f6f7a](https://github.com/bitrouter/bitrouter/commit/27f6f7a4c35e4c55071065c7aa72686301b10fcd))
- *(bro)* Retain fixtures when assertions unwind - ([5492d79](https://github.com/bitrouter/bitrouter/commit/5492d79f8e6a3f0c7e26752b3dabfdc34c920a5f))
- *(bro)* Use portable goal evidence fixtures - ([0985d76](https://github.com/bitrouter/bitrouter/commit/0985d76cfde33add0287bb3beb2fad19967d4359))
- *(bro)* Migrate native evolution session scenarios - ([78d2ea8](https://github.com/bitrouter/bitrouter/commit/78d2ea88dcc8f8f9ca9b3f0de158cb2b4f68d948))
- *(e2e)* Add e2e_metering_drives_policy_spend_cap - ([40ab5eb](https://github.com/bitrouter/bitrouter/commit/40ab5ebbbac0be358944cd4680ea7ded74376a90))
- *(full_stack)* Address reviewer P2 nits — tighten + lift budgets - ([f10a880](https://github.com/bitrouter/bitrouter/commit/f10a8809d5c120df58a5e0dc056b11345f39cbec))
- *(full_stack)* Exercise every plugin + business module in one stack - ([4c8dcfb](https://github.com/bitrouter/bitrouter/commit/4c8dcfba1b1d188f5157212535e155099b2bbb09))
- *(responses)* Drop captured shell fixtures ([#1142](https://github.com/bitrouter/bitrouter/pull/1142)) - ([2b87fc9](https://github.com/bitrouter/bitrouter/commit/2b87fc9081991d4f15cfa7e1a712cbc99322c0f0))
- *(routing)* Fingerprint parity through the Chat Completions wire - ([6167b01](https://github.com/bitrouter/bitrouter/commit/6167b01e8200872e8816cbf17ab626a8d9a030d2))
- *(trajectory)* Prove progress control - ([2cf82f1](https://github.com/bitrouter/bitrouter/commit/2cf82f1f8e82453138c61d34c25bad5d3c72bdda))
- Add cross-client streaming behavior gate ([#1073](https://github.com/bitrouter/bitrouter/pull/1073)) - ([e06828f](https://github.com/bitrouter/bitrouter/commit/e06828fe010201954453226ca1e6556672978cff))
- Remove Python files and use Rust fixtures ([#979](https://github.com/bitrouter/bitrouter/pull/979)) - ([9b9a176](https://github.com/bitrouter/bitrouter/commit/9b9a176288896809040a6fce11c92d146a4f5909))

### ⚙️ Miscellaneous Tasks

- *(registry)* Refresh catalog and repair identities ([#1044](https://github.com/bitrouter/bitrouter/pull/1044)) - ([315010e](https://github.com/bitrouter/bitrouter/commit/315010e20a9695e80dd2098d7f722c7db730e829))
- Review registry identity repairs ([#1089](https://github.com/bitrouter/bitrouter/pull/1089)) - ([d60e2b3](https://github.com/bitrouter/bitrouter/commit/d60e2b3f15ea3c0ef564be5b7f62e4863eee51c1))
- Restore bounded tests from shared artifacts ([#1011](https://github.com/bitrouter/bitrouter/pull/1011)) - ([5263d1c](https://github.com/bitrouter/bitrouter/commit/5263d1c28f7cf0c1087f328835e06a2bf62c60ad))
- Fix failures found in shared-artifact tests - ([8c7c488](https://github.com/bitrouter/bitrouter/commit/8c7c4887e90525f393daaa5856b7998e56a6f4f3))
- Reuse test artifacts and narrow PR coverage - ([143b6bf](https://github.com/bitrouter/bitrouter/commit/143b6bfe2c330fd5df6c8f19b5f8c83400f9cd7a))
- Sync registry catalog ([#1000](https://github.com/bitrouter/bitrouter/pull/1000)) - ([66cd3b8](https://github.com/bitrouter/bitrouter/commit/66cd3b8d7aa33aa9828b4de3dbe9a7fbf454dbd7))
- Sync registry catalog ([#998](https://github.com/bitrouter/bitrouter/pull/998)) - ([b0e96ae](https://github.com/bitrouter/bitrouter/commit/b0e96ae552f83eadba4348c0f69b26d799e3ee60))
- Sync registry catalog ([#991](https://github.com/bitrouter/bitrouter/pull/991)) - ([a1dc3a5](https://github.com/bitrouter/bitrouter/commit/a1dc3a5beaf73c0fd90dbd5d47aa339c5aa524c3))
- Sync registry catalog ([#988](https://github.com/bitrouter/bitrouter/pull/988)) - ([47f67ea](https://github.com/bitrouter/bitrouter/commit/47f67eacf806c7e553d622159396debf49d459ad))
- Sync registry catalog ([#985](https://github.com/bitrouter/bitrouter/pull/985)) - ([6ecdce9](https://github.com/bitrouter/bitrouter/commit/6ecdce9849f913092d3eeed050be536b85223010))
- Sync registry catalog ([#983](https://github.com/bitrouter/bitrouter/pull/983)) - ([54c822a](https://github.com/bitrouter/bitrouter/commit/54c822a34d4dbfd75d484ca35e108b497048efef))
- Sync registry catalog ([#982](https://github.com/bitrouter/bitrouter/pull/982)) - ([eafa838](https://github.com/bitrouter/bitrouter/commit/eafa838383dcdfa3bd79a74a5be3d3c87c056d72))
- Sync registry catalog ([#980](https://github.com/bitrouter/bitrouter/pull/980)) - ([2fd95b1](https://github.com/bitrouter/bitrouter/commit/2fd95b16aa69977d9c4d9bcf581519b505c332fb))
- Sync registry catalog ([#972](https://github.com/bitrouter/bitrouter/pull/972)) - ([88c299e](https://github.com/bitrouter/bitrouter/commit/88c299e6c2217f34e481740b2ed8adf16d982203))
- Sync registry catalog ([#954](https://github.com/bitrouter/bitrouter/pull/954)) - ([93a4d67](https://github.com/bitrouter/bitrouter/commit/93a4d676ec928a935b79f5ed6201b7f8d26a36b7))
- Sync registry catalog ([#950](https://github.com/bitrouter/bitrouter/pull/950)) - ([d93ed73](https://github.com/bitrouter/bitrouter/commit/d93ed73be2411992cc44e3234b6e7b11df1effb2))
- Sync registry catalog ([#944](https://github.com/bitrouter/bitrouter/pull/944)) - ([7a8643c](https://github.com/bitrouter/bitrouter/commit/7a8643cde84a49f582d51c281179cef6f0ac01c4))
- Sync registry catalog ([#943](https://github.com/bitrouter/bitrouter/pull/943)) - ([d7abbb4](https://github.com/bitrouter/bitrouter/commit/d7abbb42a536fcb1a00210cc20ebb67aa455c8bd))
- Sync registry catalog ([#937](https://github.com/bitrouter/bitrouter/pull/937)) - ([27574c5](https://github.com/bitrouter/bitrouter/commit/27574c5fea312035cacea5ad2db6a5081bc007ec))
- Sync registry catalog ([#929](https://github.com/bitrouter/bitrouter/pull/929)) - ([cea232d](https://github.com/bitrouter/bitrouter/commit/cea232dc73b3f676f06f2e9800d59642633cc352))
- Sync registry catalog ([#920](https://github.com/bitrouter/bitrouter/pull/920)) - ([9dabc10](https://github.com/bitrouter/bitrouter/commit/9dabc10e6d414db9698ee3a7561ead9482bfc1e9))
- Sync registry catalog ([#915](https://github.com/bitrouter/bitrouter/pull/915)) - ([1521a60](https://github.com/bitrouter/bitrouter/commit/1521a6063afc79ef8ca534f6dec82936ac943196))
- Sync registry catalog ([#914](https://github.com/bitrouter/bitrouter/pull/914)) - ([f1f29db](https://github.com/bitrouter/bitrouter/commit/f1f29db0d78bcd20669558f304c30a28e1c34a80))
- Merge latest main - ([aa10285](https://github.com/bitrouter/bitrouter/commit/aa1028591bceadbd7f57e6627e8a4dcd3b1bb3c1))
- Refresh Rust dependencies and MSRV ([#699](https://github.com/bitrouter/bitrouter/pull/699)) - ([f7ad755](https://github.com/bitrouter/bitrouter/commit/f7ad75509b5a7195f279f93dbcad0e66c52e0a60))
- Migrate registry into OSS dist ([#636](https://github.com/bitrouter/bitrouter/pull/636)) - ([afdb4b7](https://github.com/bitrouter/bitrouter/commit/afdb4b7f68723456efa804e1d2760ed103a59a84))
- Drop internal refs + comprehensive rustdoc for the SDK - ([0fa1c42](https://github.com/bitrouter/bitrouter/commit/0fa1c426dd704ff43736deecd808349513d53fcb))
- Scaffold v1 workspace, crates, plugins, apps - ([7b84dc0](https://github.com/bitrouter/bitrouter/commit/7b84dc0dd42ae8f3ad3fe775a5191641fbfbad60))

### Hardening

- Regex size limit, body limit, wire auto_discover - ([3a4d292](https://github.com/bitrouter/bitrouter/commit/3a4d2926288ac9ed4c22e1e2bc4ea4325b4b0bbb))


### Breaking changes

- Remove MySQL database support and the `db-mysql` feature. SQLite and PostgreSQL
  remain supported. MySQL deployments must back up and transfer data to a supported
  backend before upgrading; changing `database.url` does not migrate data. There
  is no automatic cross-backend transfer command. See
  [database setup and upgrades](skills/bitrouter/references/databases.md).

### Added

- Opt-in managed original file resources on SQLite and PostgreSQL, with native
  OpenAI/Anthropic Files dialects, shared inference authentication, bounded SQL
  quotas, upload replay, expiration and Rust SDK resource operations. Reuse
  managed PDFs, text and images through Responses, Messages and Chat compatible
  inline inputs, including the Chat managed-image URI. Preserve native document
  attributes and refuse incompatible target formats before sending. Tenant Files
  use the existing fenced writer and explicit principal-scoped read/write grants.
  Executions beta.5 atomically freezes file manifests and replays original claims
  after file deletion; two Cores exchange only self-contained native input.
  Preserve native document citation output and tool media detail, bound final
  shaped requests, skip oversized targets and reserve byte-bounded cleanup.
  Pre-Files SQLite archives retain restore and capacity validation.
  Control beta.3 and service-api beta.7 add file permissions. Drain and upgrade
  consumers together; old live beta requests are rejected, old durable execution
  records remain readable. Provider uploads, MySQL Files and async are excluded.

- Configure Chat streaming usage capture and client delivery independently
  with `server.chat_stream_usage`. The gateway still requests usage by
  default and forwards available final counts to Chat clients.

- Preserve optional immutable input-profile headers on both native count APIs,
  including fixed Cloud Spare model targets. Validate requested pins and upstream
  echoes without extending native SDK response JSON or adding local tokenizers.

- Native Anthropic counting at `POST /v1/messages/count_tokens` and the Rust
  SDK's `count_message_tokens`, for one fixed Messages target. Preserves native
  blocks, credentials, version admission and beta headers while excluding
  generation parameters, unsupported media/server tools and execution receipts.
- Native Messages system arrays retain each block and cache TTL in generation
  and counting. Counts refuse ambiguous provider URL paths, malformed tool
  declarations and unsupported server-tool history before provider dispatch.

- Native OpenAI input counting at `POST /v1/responses/input_tokens` and the
  Rust SDK's `count_response_input_tokens`, for one explicit Responses target
  with static credentials. Counts use native request preparation and current
  authorization without generation, fallback estimates or execution receipts.

- Responses through Core Executions now support owner-bound
  `previous_response_id` continuation, public response IDs and pinning to the
  producing upstream credential and model in JSON and SSE. Client-supplied full
  history remains supported; Conversations objects are not introduced.
- GitHub Releases now publish a Docker image for Linux AMD64 and ARM64 to
  `ghcr.io/bitrouter/bitrouter` with the release tag.
- Native caller-driven Responses video reads with application IDs, typed
  client metadata/media results, explicit one-generation turns, pinned stored
  continuation and existing managed encrypted-reasoning provenance. Selected
  interfaces require the separate default-false `client_video` compatibility
  flag and positive video/tool capabilities. No gateway tool execution or
  decoder is added; hosted and public replay authority boundaries remain.

- Native Responses audio understanding for exclusive provider-file or inline
  WAV/MP3/M4A/WebM/Ogg/PCM input, including typed public contracts, PCM sample
  rates and explicit cache metadata. Routes require positive audio capability;
  unsupported conversions fail before dispatch. Existing file affinity and the
  bounded 48 MiB inference request ceiling remain unchanged.
- Native hosted Responses video references and server `video_read`, with typed
  metadata/read observations and stricter replay contracts, JSON/SSE ordering,
  hook-visible payloads and authority-pinned stored continuation. Selected
  interfaces require positive video capability plus the default-false
  `compatibility.responses.hosted_video` opt-in. Background and compaction remain
  unsupported in this profile; no decoder, upload proxy or tool loop is added.
- **Native Responses extension fidelity.** The shared codec preserves persistent
  configuration, ordered timing/clock items, input configuration updates and
  native incomplete details across JSON and SSE. Nonportable extensions are
  refused on foreign wires. This adds no persistent runtime or background
  retrieval/cancellation service; provider and replay-authority checks remain.

### Fixed

- **OpenAI long-context prices.** Requests above 272,000 input tokens to
  `gpt-6-astra`, `gpt-6-sol`, `gpt-6-luna` and `gpt-6.1-sol` were priced at the
  short-context rates. `gpt-5.6-luna` and `gpt-5.6-terra` had long-context rates
  above OpenAI's. All six now match the
  [published Standard prices](https://developers.openai.com/api/docs/pricing).

- Messages cost estimates now price five-minute and one-hour cache writes
  separately in JSON and streaming responses. A missing one-hour rate leaves
  a nonzero one-hour write unpriced. Aggregate-only reports keep the prior rate.

- **Executions admit `anthropic-version: 2026-10-21`.** Current Anthropic
  SDKs send this version by default. A two-Core arrangement copies it into the
  inner Core's PUT, which refused it with `422 unsupported_input`. The inner Core
  now admits it and applies the request rules that version adds. A non-null
  `temperature`, `top_p` or `top_k`, a `document` directly in an `assistant`
  message, or cited `text` in a `user` message fails before dispatch with
  `422 invalid_native_input`. An admitted request reaches the provider as
  `2023-06-01`, and the request identity keeps the submitted version. A
  two-Core route whose outer gateway adds sampling parameters, for example
  from route defaults, now fails for `2026-10-21` clients.
- **Native tool items round-trip on same-protocol routes.** Responses
  `computer_call` is now a client call keyed by `call_id` that keeps its
  actions; `computer_call_output`, `apply_patch_call(_output)`, `program`,
  `program_output` and the `caller` on function items are admitted and
  re-rendered natively instead of being dropped or refused with 400. Hosted
  `web_search_call`, `file_search_call`, `image_generation_call` and
  `code_interpreter_call` keep every native field (results, outputs, images) in
  JSON and SSE, and annotations such as `container_file_citation` re-render
  exactly, including on phased messages and in the final streamed snapshot.
  Messages server tool results (code execution, bash, text editor,
  web fetch, tool search), streamed `server_tool_use` calls, `caller` /
  `toolset_name` block fields and the response `container` (JSON and SSE, for
  `pause_turn` continuation) survive. Foreign targets still refuse them.
  `StreamPart::Source` gains `provider_metadata` and `StreamPart` gains
  `ResponseMetadata`; downstream exhaustive matches must handle them.
- Retain native code-only `audio_too_large` parameter errors in JSON/SSE instead
  of classifying them as retryable server failures. Preserve native failed-response
  attribution, usage evidence, privacy scrubbing and callback error identity.
- Omit the absent/null `ResponsesTool.parameters` sentinel during serialization,
  so typed native tools do not acquire an unsupported `parameters: null` field.
- **A failed router tool call no longer ends the server tool loop.** After an
  MCP or other router tool call failed, the next turn refused every Chat
  Completions, Responses and GenerateContent candidate with
  `model_conversion_incompatible`, because only Messages sends the error status
  of a tool result. Those candidates now receive the router tool's result as
  the same text or JSON without the status. Messages keeps it, and results of
  the caller's own tools keep theirs.

### Changed

- **Breaking for Rust hosts.** Retire `bitrouter-guardrails`, the gateway's
  `guardrails` feature and the regex checker example. Register a host-owned
  callback through [native request checks](specs/behavior/gateway/extensions.md).
  The official gateway continues to reject `plugins.bitrouter-guardrails`.
- Retire `bitrouter-skills`. BRO keeps local skill discovery, editing and
  frozen thread selections. Gateway MCP Skills relay and the distributed
  Agent Skills remain available. Neither application exposes a replacement
  Rust helper API.
- **Rust package migration.** Move embedded protocol conversion to the optional
  `bitrouter-ai/conversion` feature. Service types remain available by default
  through `bitrouter-ai/contracts` for compatibility with existing SDK releases.
  Native inference commands ship in the `bitrouter` executable. Rust CLI hosts
  can use `bitrouter-sdk` for gateway requests and define their own commands.
  See the [Rust migration notes](crates/bitrouter-ai/README.md#migrating-rust-callers).
- Canonical Rust content and stream unions gain `ResponsesItem`; the Responses
  terminal stream part gains optional `incomplete_details`. Update exhaustive
  matches and terminal struct literals when upgrading. Historical serialized
  parts without the optional field retain their representation.
- Public conversion diagnostics add `ResponsesExtensionUnrepresentable` and
  `ResponseExtension`; update exhaustive `ConversionReason` and
  `ConversionLocation` matches as well.
- Bind internal Decisions endpoint and credential overrides as an explicit pair;
  reject partial legacy configurations before reading or sending credentials.
- Preserve arbitrary-precision JSON evidence, exclude empty native extension
  projections from the additive-response budget, validate native usage counter
  bounds, and disable internal classifier HTTP protocol retries explicitly.
- **Breaking: Decisions-only decision models.** Retire the System One/TypeSafe
  executor and wire types. Internal routing assessment now shares the public
  OpenAI Decisions DTO and codec. `decision_model` defaults to
  `https://api.openai.com/v1` and `OPENAI_API_KEY`; migrate existing connections
  and policies pinned to the prior classifier digest explicitly, then restart.
- Update Decisions to the current official contract: JSON evidence, HTTP(S)
  images, multimodal question instructions, role-specific conversation and
  function/custom tool history, cache controls, and 1–400 questions. Preserve
  native answer/refusal and usage semantics and conservative cache-cost gates.

### Fixed

- **OpenAI `shell` tool items round-trip.** Responses `shell_call` and
  `shell_call_output` items were silently dropped from responses and streams,
  and refused as input. They now pass through as native items in both
  directions, verified against live OpenAI traffic: local and hosted shell
  (JSON and SSE), `previous_response_id` continuation, and stateless replay.
  A call's `environment` decides whether the provider executed it. Replayed
  shell items omit the provider item ID, which OpenAI refuses without its
  reasoning item. `local_shell_call_output` input is admitted and re-rendered
  natively instead of degrading to `function_call_output`. Other wires refuse
  these items rather than degrading them. `network_policy.domain_secrets` values
  are scrubbed from upstream error diagnostics and captured telemetry content.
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
- Preserve the current gateway's tool-call/content-filter finish classification
  alongside native incomplete details, including missing/null distinctions,
  when collecting or stitching Responses streams.

## [1.0.0-beta.5](https://github.com/bitrouter/bitrouter/compare/v1.0.0-beta.3...v1.0.0-beta.5)


### ⛰️ Features

- *(acp)* Add native BRO server and migrate SDK runtime ([#963](https://github.com/bitrouter/bitrouter/pull/963)) - ([9956a42](https://github.com/bitrouter/bitrouter/commit/9956a427bd5d4316b3bf2359f88e293b158781d5))
- *(acp)* Add checkpoints and assessment revisions ([#903](https://github.com/bitrouter/bitrouter/pull/903)) - ([ad2bab7](https://github.com/bitrouter/bitrouter/commit/ad2bab71968e40752fe175433b23fd2098307c81))
- *(acp)* Persist canonical session trajectories ([#902](https://github.com/bitrouter/bitrouter/pull/902)) - ([17116a2](https://github.com/bitrouter/bitrouter/commit/17116a25e58c15f5965e2072be80de9436e36748))
- *(acp)* Headless permission policy and output formats ([#866](https://github.com/bitrouter/bitrouter/pull/866)) - ([878178a](https://github.com/bitrouter/bitrouter/commit/878178a45d84a805d0ae1a489ecf60f79f575a6a))
- *(acp)* Read harness authentication from the protocol ([#860](https://github.com/bitrouter/bitrouter/pull/860)) - ([205f5d1](https://github.com/bitrouter/bitrouter/commit/205f5d149bb01bd5b601aa20d7064209fe5b379f))
- *(acp)* Harden v1 controller routing ([#853](https://github.com/bitrouter/bitrouter/pull/853)) - ([d97924e](https://github.com/bitrouter/bitrouter/commit/d97924e78c7dab7c6fdf93c779014583e079b97e))
- *(acp)* Add controller identity and session routing ([#852](https://github.com/bitrouter/bitrouter/pull/852)) - ([d392008](https://github.com/bitrouter/bitrouter/commit/d3920084d0f8ddc8ac0d9ef1d1994e2b2d2b9908))
- *(acp)* Add multi-session controller ([#849](https://github.com/bitrouter/bitrouter/pull/849)) - ([d6e9327](https://github.com/bitrouter/bitrouter/commit/d6e93272a70a3ecc6b807848a4447188296f6513))
- *(acp)* Rebuild the ACP agent surface and add the chat TUI ([#816](https://github.com/bitrouter/bitrouter/pull/816)) - ([f3f86ab](https://github.com/bitrouter/bitrouter/commit/f3f86ab2d47bf560a85a0ca57055458958512914))
- *(acp)* Route spawn sub-agents through daemon by default ([#705](https://github.com/bitrouter/bitrouter/pull/705)) - ([e069c8c](https://github.com/bitrouter/bitrouter/commit/e069c8cded12add2aa3d9a26f64394919e5cb562))
- *(acp)* Per-session ACP substrate (acp serve|prompt) ([#613](https://github.com/bitrouter/bitrouter/pull/613)) - ([683e5de](https://github.com/bitrouter/bitrouter/commit/683e5de63beffa3be9b852b4fee2fee7372720d7))
- *(acp)* Pure-routing ACP pipeline + `bitrouter agent-proxy` stdio bridge - ([d221941](https://github.com/bitrouter/bitrouter/commit/d2219411955b7d1b61e38b86b2399c9d187dc91a))
- *(actions)* [**breaking**] One table for status, list_models, route ([#869](https://github.com/bitrouter/bitrouter/pull/869)) - ([956f394](https://github.com/bitrouter/bitrouter/commit/956f39489456dec937393b204d44c039157fc68d))
- *(agents)* Add pi-acp to the ACP catalog ([#685](https://github.com/bitrouter/bitrouter/pull/685)) - ([c12f5d8](https://github.com/bitrouter/bitrouter/commit/c12f5d842932d1fb843dc218fbdf81662d6e3248))
- *(agents)* Bundled catalog + `bitrouter agents list|check|install` - ([3a4ff62](https://github.com/bitrouter/bitrouter/commit/3a4ff6203782b9d639a2b77fe4eedcb6892fb151))
- *(ai)* [**breaking**] Add native Decisions API support ([#965](https://github.com/bitrouter/bitrouter/pull/965)) - ([d6dfc24](https://github.com/bitrouter/bitrouter/commit/d6dfc245be38c7e6d3977b0528cbcdf694fac246))
- *(app)* Wire MppState as AuthHook's MPP verifier - ([270004b](https://github.com/bitrouter/bitrouter/commit/270004bc8c0e2afcc8598ef9c63afe276cdccb44))
- *(app)* Add CLI — serve, init, key generate, models - ([f8028c5](https://github.com/bitrouter/bitrouter/commit/f8028c565a6e3db6618178f5035fc7905e9996d3))
- *(app)* Add assembly layer wiring config into App - ([6936085](https://github.com/bitrouter/bitrouter/commit/6936085a8f4b4b0a9179ee68799e550119d16377))
- *(apps)* Daemon control protocol over a Unix socket - ([dc89e44](https://github.com/bitrouter/bitrouter/commit/dc89e4468ca22ea56d524fbd76172ae7629c8af4))
- *(attestation)* NEAR confidential-inference verification (L1 + L1.5) ([#563](https://github.com/bitrouter/bitrouter/pull/563)) - ([9dc0a1d](https://github.com/bitrouter/bitrouter/commit/9dc0a1d9cea18b74f7ee112c85e5968545957103))
- *(benchmark)* Record policy decisions - ([495978a](https://github.com/bitrouter/bitrouter/commit/495978acefffe21feac0abb110086f05ef095c1a))
- *(benchmark)* Impute metering usage prices - ([9ae8e13](https://github.com/bitrouter/bitrouter/commit/9ae8e13be5833deafb32126e98adef49cb2cda95))
- *(benchmark)* Export metering usage for workflow bundles - ([eaab568](https://github.com/bitrouter/bitrouter/commit/eaab5685ad5f4df9a146b9b2ea7c80e859f12f7f))
- *(benchmark)* Export harbor outcomes - ([7df84e9](https://github.com/bitrouter/bitrouter/commit/7df84e92e19827d7bb9cb2768f95779162719a28))
- *(benchmark)* Harden workflow policy attribution - ([a4e7e3f](https://github.com/bitrouter/bitrouter/commit/a4e7e3f504fc9a0a95deaafe4d52f52ffb257244))
- *(bitrouter)* Windows support for the daemon control surface ([#490](https://github.com/bitrouter/bitrouter/pull/490)) - ([9a960df](https://github.com/bitrouter/bitrouter/commit/9a960df6e8e65555e62db979fb1cfd19e5330609))
- *(bro)* [**breaking**] Replace TUI with CLI orchestration ([#989](https://github.com/bitrouter/bitrouter/pull/989)) - ([91e5107](https://github.com/bitrouter/bitrouter/commit/91e510766e18b0b83fedaf020867f1b4929930a1))
- *(bro)* Record native workflow overlap evidence - ([7161932](https://github.com/bitrouter/bitrouter/commit/7161932069fbbc137033e247bae5cd62aaf0550a))
- *(bro)* Expose native execution evidence - ([c763127](https://github.com/bitrouter/bitrouter/commit/c763127bf332738c3c08f070cf2f155b828724f5))
- *(bro)* Retain work across worker replacement - ([842fcdb](https://github.com/bitrouter/bitrouter/commit/842fcdb58e6053b82a0118b2247d478b260d24dd))
- *(bro)* Archive superseded goal executions - ([12fb14a](https://github.com/bitrouter/bitrouter/commit/12fb14a744772a21e90ef1c8913b7f6940cc275f))
- *(bro)* Version resources and repair patch transfer - ([71448ff](https://github.com/bitrouter/bitrouter/commit/71448ff6d3f37fc698f346eb1e79ca2529b14832))
- *(bro)* Add goal-oriented workflow orchestration - ([693456c](https://github.com/bitrouter/bitrouter/commit/693456c743e73df92955ff6136ae4b44b3270ee6))
- *(bro)* Improve adaptive native task execution ([#976](https://github.com/bitrouter/bitrouter/pull/976)) - ([be71c46](https://github.com/bitrouter/bitrouter/commit/be71c46d808303aa2ab757a4206331bd3bf9ec62))
- *(bro)* Show routing status and live spinner ([#973](https://github.com/bitrouter/bitrouter/pull/973)) - ([f29be9d](https://github.com/bitrouter/bitrouter/commit/f29be9d45d6202f65f8d2aa7a50bfa2ee7a5611d))
- *(bro)* [**breaking**] Unify model and context routing ([#961](https://github.com/bitrouter/bitrouter/pull/961)) - ([4ab82de](https://github.com/bitrouter/bitrouter/commit/4ab82de94f7c6fab583fd9fea1bddb1ea42eea97))
- *(bro)* Connect native harness to routing core ([#960](https://github.com/bitrouter/bitrouter/pull/960)) - ([0a2325b](https://github.com/bitrouter/bitrouter/commit/0a2325b222a0cb71841ff5550d5f0e9d8d950fe3))
- *(bro)* Add durable conversations and native harness ([#945](https://github.com/bitrouter/bitrouter/pull/945)) - ([aa2ec34](https://github.com/bitrouter/bitrouter/commit/aa2ec3476f68b1a5a72faba2e9f97f2be767a120))
- *(chat)* Resolve slash commands against the actions table ([#880](https://github.com/bitrouter/bitrouter/pull/880)) - ([61dd773](https://github.com/bitrouter/bitrouter/commit/61dd77333a91f7aab01647b0ae7d8625d3039ffe))
- *(claude-code)* Route Claude Code traffic to a dedicated subscription provider ([#593](https://github.com/bitrouter/bitrouter/pull/593)) - ([15fde63](https://github.com/bitrouter/bitrouter/commit/15fde6346c209e4f864d0b35e573006588765022))
- *(cli)* Expose native inference in bitrouter ([#1122](https://github.com/bitrouter/bitrouter/pull/1122)) - ([8e2d707](https://github.com/bitrouter/bitrouter/commit/8e2d707e304b08ade9bfd8a09a2cad3d177c0059))
- *(cli)* [**breaking**] Rename the invocation to `bro` - ([23cc164](https://github.com/bitrouter/bitrouter/commit/23cc164452fe844b04919aeb93e05a83286d775c))
- *(cli)* Unify ACP lifecycle surfaces ([#885](https://github.com/bitrouter/bitrouter/pull/885)) - ([63b05b8](https://github.com/bitrouter/bitrouter/commit/63b05b874db10ba29fb73d3c923e99a5c329757d))
- *(cli)* Complete searchable ACP onboarding ([#888](https://github.com/bitrouter/bitrouter/pull/888)) - ([ef2c13a](https://github.com/bitrouter/bitrouter/commit/ef2c13a8185cc736f86c7837d86e2ed9bc22325a))
- *(cli)* Operate trajectory history - ([87695fb](https://github.com/bitrouter/bitrouter/commit/87695fb5a60715cfbc657b58a4b960155c49065d))
- *(cli)* Add cloud API command ([#718](https://github.com/bitrouter/bitrouter/pull/718)) - ([26cea96](https://github.com/bitrouter/bitrouter/commit/26cea96221250ceec0892ab2a7e71e890c675141))
- *(cli)* Spawn codex agent ([#631](https://github.com/bitrouter/bitrouter/pull/631)) - ([27b5bae](https://github.com/bitrouter/bitrouter/commit/27b5baecccd20ace3cf3bb211ff5a577a7cbc4a7))
- *(cli)* Route `update` through the JSON output layer ([#620](https://github.com/bitrouter/bitrouter/pull/620)) - ([a2edc3f](https://github.com/bitrouter/bitrouter/commit/a2edc3f409627cd595ffe9429196ec4648ad40ae))
- *(cli)* JSON output layer with a uniform error envelope ([#610](https://github.com/bitrouter/bitrouter/pull/610)) - ([df6e3cc](https://github.com/bitrouter/bitrouter/commit/df6e3cc487bba9e60461828c86a028656a619e21))
- *(cli)* Wait for daemon readiness on start; auto-start it on spawn ([#597](https://github.com/bitrouter/bitrouter/pull/597)) - ([7d6c85d](https://github.com/bitrouter/bitrouter/commit/7d6c85d5f06ce718dbe63c68f0a9c0ff5d7d1f2f))
- *(cli)* Bitrouter cloud subcommand for /v1/* management ([#489](https://github.com/bitrouter/bitrouter/pull/489)) - ([c0dc761](https://github.com/bitrouter/bitrouter/commit/c0dc761b824777c8b3e36483a3328746e525c824))
- *(cli)* OAuth 2.0 device-flow auth subcommand ([#480](https://github.com/bitrouter/bitrouter/pull/480)) - ([f5cba27](https://github.com/bitrouter/bitrouter/commit/f5cba270795ace61eec682eee449c60fe2e11c7b))
- *(cli)* Deliver the zero-config promise — run with no file, env-var-driven providers - ([09ab9d0](https://github.com/bitrouter/bitrouter/commit/09ab9d0161f751dc8f76079aa2bfc879e1db66bf))
- *(cli)* Pretty `status` output — systemctl-style block - ([85c6475](https://github.com/bitrouter/bitrouter/commit/85c64758b8f8d38d06ea9df0a8daca94b118a2ce))
- *(cli)* Pretty error reporter — strip HTTP prefixes, add actionable hints - ([0aaf50a](https://github.com/bitrouter/bitrouter/commit/0aaf50a8851f1fa205d86ec9d3ea4d928bf5f093))
- *(cli)* Start/stop/restart/reload/status/route + helpers - ([85ab5a5](https://github.com/bitrouter/bitrouter/commit/85ab5a577bffdbb2b1d6e419e47962968d5796fb))
- *(cli)* Add composable gateway API commands ([#1121](https://github.com/bitrouter/bitrouter/pull/1121)) - ([0f6d199](https://github.com/bitrouter/bitrouter/commit/0f6d19995133e38af5c20f52c7ded974d5df6ca1))
- *(cloud-sdk)* Namespace-scoped management client + CLI ([#508](https://github.com/bitrouter/bitrouter/pull/508)) - ([f4ff599](https://github.com/bitrouter/bitrouter/commit/f4ff599cd2927d56c163b5281162b92b62fdfdcb))
- *(code)* Make slash launcher the primary control ([#935](https://github.com/bitrouter/bitrouter/pull/935)) - ([343d8f9](https://github.com/bitrouter/bitrouter/commit/343d8f984838d0eee3699910ad9a4a5cc4012f1b))
- *(config)* Add provider header policies ([#910](https://github.com/bitrouter/bitrouter/pull/910)) - ([9691d84](https://github.com/bitrouter/bitrouter/commit/9691d849f4bf9813d412491e20d6c97419e7d600))
- *(config)* JSON Schema + config validate for IaC ([#575](https://github.com/bitrouter/bitrouter/pull/575)) - ([8ab2382](https://github.com/bitrouter/bitrouter/commit/8ab2382240964dbbdb7804c808d4c22eead3b672))
- *(control)* Read pool credentials from Core env ([#1117](https://github.com/bitrouter/bitrouter/pull/1117)) - ([8f101e9](https://github.com/bitrouter/bitrouter/commit/8f101e9d02686d3fd069cbfb99c10129b877148d))
- *(control)* Return candidate descriptors with deployments ([#1104](https://github.com/bitrouter/bitrouter/pull/1104)) - ([c44dfeb](https://github.com/bitrouter/bitrouter/commit/c44dfeba7ae4c658593417a4f3d313f8c957dc42))
- *(control)* Allow configurations without generation defaults ([#1103](https://github.com/bitrouter/bitrouter/pull/1103)) - ([11d4f7a](https://github.com/bitrouter/bitrouter/commit/11d4f7aedc9d69a8fe1944e659ea668a486bbd1d))
- *(control)* Add remote router administration ([#901](https://github.com/bitrouter/bitrouter/pull/901)) - ([a88ce8e](https://github.com/bitrouter/bitrouter/commit/a88ce8e2d6fba3e2c4359287d22e046224eb9616))
- *(copilot)* Onboard GitHub Copilot end-to-end - ([c5e4ee3](https://github.com/bitrouter/bitrouter/commit/c5e4ee355484fa13e33691b2b89b46459fa5c515))
- *(core)* Add managed agent orchestration ([#956](https://github.com/bitrouter/bitrouter/pull/956)) - ([5679fec](https://github.com/bitrouter/bitrouter/commit/5679fec46a74820c76b94b57e857d22a3c72f715))
- *(daemon)* Hand off idle local daemon safely ([#932](https://github.com/bitrouter/bitrouter/pull/932)) - ([d8b66a9](https://github.com/bitrouter/bitrouter/commit/d8b66a9edf44b5f46afac66ce01e976c21fe6df4))
- *(eval)* Publish trajectory operations - ([3c250db](https://github.com/bitrouter/bitrouter/commit/3c250db59629e95b365bcdbe3f3877a165ddfabc))
- *(eval)* Add generic route evaluation workflow ([#763](https://github.com/bitrouter/bitrouter/pull/763)) - ([4b86a51](https://github.com/bitrouter/bitrouter/commit/4b86a5134d5c5e239c5b4ae8097f9da243ec2de7))
- *(eval)* Make policy locks the routing source ([#762](https://github.com/bitrouter/bitrouter/pull/762)) - ([ef3fb69](https://github.com/bitrouter/bitrouter/commit/ef3fb6993605351dabc635e5a7bab89ca4937907))
- *(evolution)* Add checkpoint TS routing ([#907](https://github.com/bitrouter/bitrouter/pull/907)) - ([94a3fb3](https://github.com/bitrouter/bitrouter/commit/94a3fb3d7103ad96cfdb2a43a2d8c68a9def68d7))
- *(executions)* Convert protocols on pinned deployments ([#1137](https://github.com/bitrouter/bitrouter/pull/1137)) - ([374440a](https://github.com/bitrouter/bitrouter/commit/374440a90f2930efa2c014af3fbc8aea533824a0))
- *(executions)* Replay reasoning to its credential ([#1118](https://github.com/bitrouter/bitrouter/pull/1118)) - ([2d9b678](https://github.com/bitrouter/bitrouter/commit/2d9b678a32ba70de5b982f419ca201797444716e))
- *(executions)* Let audit readers fence for recovery ([#1100](https://github.com/bitrouter/bitrouter/pull/1100)) - ([7a60f2c](https://github.com/bitrouter/bitrouter/commit/7a60f2c76d4932857eea6e0ed89dcf507448422e))
- *(executions)* Add caller cancel with partial usage ([#1102](https://github.com/bitrouter/bitrouter/pull/1102)) - ([e7434c4](https://github.com/bitrouter/bitrouter/commit/e7434c45fa501e941f2003f6f9f08143f2b7e54a))
- *(executions)* Keep receipt input total without a split ([#1105](https://github.com/bitrouter/bitrouter/pull/1105)) - ([6fb7e7c](https://github.com/bitrouter/bitrouter/commit/6fb7e7ccb6e9a2fc73ce5a4cfec41c4a8723207a))
- *(executions)* Forward client tools to providers ([#1099](https://github.com/bitrouter/bitrouter/pull/1099)) - ([50e713f](https://github.com/bitrouter/bitrouter/commit/50e713f34a8d33b3856de3c2fef95479156bc2f5))
- *(executions)* [**breaking**] Add receipt usage counts in beta.3 ([#1101](https://github.com/bitrouter/bitrouter/pull/1101)) - ([ac7a71a](https://github.com/bitrouter/bitrouter/commit/ac7a71a1eb0fab818c8ecd800276d6ca70261561))
- *(executions)* Attribute seller failures in receipts ([#1091](https://github.com/bitrouter/bitrouter/pull/1091)) - ([48dbb35](https://github.com/bitrouter/bitrouter/commit/48dbb353d857d3bdfb4eecf029caa4d0cae2c501))
- *(extensions)* [**breaking**] Add native request-check host ([#923](https://github.com/bitrouter/bitrouter/pull/923)) - ([750d618](https://github.com/bitrouter/bitrouter/commit/750d618ad4235adefaaa33e4d864ef61169440fd))
- *(fusion)* Multi-model deliberation server tool + alias ([#574](https://github.com/bitrouter/bitrouter/pull/574)) - ([c7bfac9](https://github.com/bitrouter/bitrouter/commit/c7bfac9482d86287e8c44d789f532edc16516e62))
- *(gateway)* Pass provider file references through ([#1098](https://github.com/bitrouter/bitrouter/pull/1098)) - ([97250f7](https://github.com/bitrouter/bitrouter/commit/97250f796bb382df5782ebbd9a3e4822a2a50851))
- *(gateway)* Accept text, title and file_url inputs ([#1097](https://github.com/bitrouter/bitrouter/pull/1097)) - ([b3b4867](https://github.com/bitrouter/bitrouter/commit/b3b4867953a637e1d0e76ca74dedb303b89484eb))
- *(guardrails)* [**breaking**] Plugin + per-account rule resolution ([#503](https://github.com/bitrouter/bitrouter/pull/503)) - ([ee06962](https://github.com/bitrouter/bitrouter/commit/ee069621f1b56eaecc45d54b9409b69ce3383d92))
- *(language-model)* LanguageModelV3 parity for the canonical IR ([#548](https://github.com/bitrouter/bitrouter/pull/548)) - ([610ee27](https://github.com/bitrouter/bitrouter/commit/610ee2788f0496cf7268dd5244b7676543de9303))
- *(launch)* Route every catalog harness ([#781](https://github.com/bitrouter/bitrouter/pull/781)) - ([5cefa6d](https://github.com/bitrouter/bitrouter/commit/5cefa6da240cddbd5763f6eb04ec3b4750125798))
- *(mcp)* Add native skills gateway support ([#912](https://github.com/bitrouter/bitrouter/pull/912)) - ([b1cd8f3](https://github.com/bitrouter/bitrouter/commit/b1cd8f334b68999df7354071327afcc4c8188592))
- *(mcp)* [**breaking**] Drop the complete tool from the origin server ([#875](https://github.com/bitrouter/bitrouter/pull/875)) - ([be7e21c](https://github.com/bitrouter/bitrouter/commit/be7e21c8209040ec4b866e0a7d1c23181bd6d5b8))
- *(mcp)* Upgrade to stable rmcp 3.1 for MCP 2026-07-28 ([#760](https://github.com/bitrouter/bitrouter/pull/760)) - ([5536fe5](https://github.com/bitrouter/bitrouter/commit/5536fe525829ec51d373ac611ae89d1fed449dfc))
- *(mcp)* Answer the MCP initialize/ping handshake at the gateway ([#561](https://github.com/bitrouter/bitrouter/pull/561)) - ([43d1365](https://github.com/bitrouter/bitrouter/commit/43d1365fce758f4fb2b4ea528d01ef55fdd92d82))
- *(mcp)* Origin MCP server for BitRouter ([#526](https://github.com/bitrouter/bitrouter/pull/526)) ([#530](https://github.com/bitrouter/bitrouter/pull/530)) - ([aa71d4c](https://github.com/bitrouter/bitrouter/commit/aa71d4c3bf571cae64c2a50ed1bf54603328f8f2))
- *(mcp)* Aggregation + caching + SSE + sampling-deny ([#484](https://github.com/bitrouter/bitrouter/pull/484)) - ([f1ab313](https://github.com/bitrouter/bitrouter/commit/f1ab313582bc92655c9eec9c27524a0622e3e063))
- *(mcp)* Wire upstream MCP routing via rmcp behind sdk `mcp` feature - ([ec24538](https://github.com/bitrouter/bitrouter/commit/ec24538600d6a95ab3f228436b7b5edac1ee3099))
- *(mcp+acp)* Wire pipelines into App + mount POST /mcp/{server} - ([23618d6](https://github.com/bitrouter/bitrouter/commit/23618d6165b9ab935ad21882dfd7dac85ddaf176))
- *(metadata)* Per-part provider_metadata + cache_control - ([b9769a1](https://github.com/bitrouter/bitrouter/commit/b9769a122dfa558c05990a2b64f3e59bc67e035c))
- *(metering)* Context-tier ("staged") pricing ([#551](https://github.com/bitrouter/bitrouter/pull/551)) - ([0464703](https://github.com/bitrouter/bitrouter/commit/04647033f11f3e908178b354482bd1333ee289eb))
- *(observability)* [**breaking**] Live router view and hosted launch ([#803](https://github.com/bitrouter/bitrouter/pull/803)) - ([25f69b7](https://github.com/bitrouter/bitrouter/commit/25f69b71f5660253c7ee46874b460370e954060d))
- *(observability)* V0-style "request received" / "request finished" log lines - ([b854d90](https://github.com/bitrouter/bitrouter/commit/b854d902f3a07468b666d137d3bbb8c8b749c8f2))
- *(observe)* Opt-in first-party telemetry export ([#588](https://github.com/bitrouter/bitrouter/pull/588)) - ([e95977f](https://github.com/bitrouter/bitrouter/commit/e95977f4fc4e484aa1311d17510a97ae26a67dca))
- *(observe)* [**breaking**] Forward cloud span attrs + content capture ([#535](https://github.com/bitrouter/bitrouter/pull/535)) - ([2c7edd3](https://github.com/bitrouter/bitrouter/commit/2c7edd3a54014d59c5048424ae828f9011b68a3e))
- *(observe)* [**breaking**] Split otel feature into transport sub-features ([#506](https://github.com/bitrouter/bitrouter/pull/506)) - ([dcb3830](https://github.com/bitrouter/bitrouter/commit/dcb3830a1612b8284a092798ec0247543b4c622b))
- *(observe)* [**breaking**] GenAI-semconv trace hierarchy + outbound traceparent ([#495](https://github.com/bitrouter/bitrouter/pull/495)) - ([d05fd5c](https://github.com/bitrouter/bitrouter/commit/d05fd5cbd155f3d798ac70c0b341b00176ff9c55))
- *(observe)* Migrate to OpenTelemetry with multi-tenant attribution ([#475](https://github.com/bitrouter/bitrouter/pull/475)) - ([be513cf](https://github.com/bitrouter/bitrouter/commit/be513cf631b121a86fe57decc4ef89509802e73f))
- *(observe)* Wire OTLP exporter + bound channel and timings map - ([72fe09c](https://github.com/bitrouter/bitrouter/commit/72fe09c4e1b4e78bf172b13137a03acc3b5dbd1b))
- *(observe)* Wire Prometheus into assembly and expose /metrics - ([1fdbedc](https://github.com/bitrouter/bitrouter/commit/1fdbedcdad3f4ac11fd8fe8d3e821831f795386a))
- *(optimize)* Add agentic workflow loop ([#777](https://github.com/bitrouter/bitrouter/pull/777)) - ([6b0e73e](https://github.com/bitrouter/bitrouter/commit/6b0e73e5c68992eda45d755a799b24cfde2a3351))
- *(paths)* V0-compatible config resolution — bitrouter runs from anywhere - ([3d7f1f8](https://github.com/bitrouter/bitrouter/commit/3d7f1f89894b0327f53686b851ea5751e84bdbb5))
- *(policy)* Route models by reasoning effort ([#804](https://github.com/bitrouter/bitrouter/pull/804)) - ([fa402d4](https://github.com/bitrouter/bitrouter/commit/fa402d489ace1ecd7d7f5ac5bc01577b35ea8958))
- *(policy)* Route agent workflows by predicted role ([#790](https://github.com/bitrouter/bitrouter/pull/790)) - ([05fedf9](https://github.com/bitrouter/bitrouter/commit/05fedf9437a0d3c7beacd517b69c5fc590d47777))
- *(policy)* Add trajectory progress guard - ([8f03e48](https://github.com/bitrouter/bitrouter/commit/8f03e4801caa74d2dbb7fe40161b2c71baa91733))
- *(policy)* Harden cost-aware workflow routing ([#768](https://github.com/bitrouter/bitrouter/pull/768)) - ([185c5a1](https://github.com/bitrouter/bitrouter/commit/185c5a1aa792c63990e5bba78e462104e1e42fe6))
- *(policy)* Generalize agent trace routing ([#757](https://github.com/bitrouter/bitrouter/pull/757)) - ([2722d77](https://github.com/bitrouter/bitrouter/commit/2722d77bc9f6d184e6dd37e5cd769ac48de93b70))
- *(protocol)* Add DeepSeek native agent APIs ([#1124](https://github.com/bitrouter/bitrouter/pull/1124)) - ([a884cb7](https://github.com/bitrouter/bitrouter/commit/a884cb72e98fb1b50b8ae271f456ca544e9f9bf9))
- *(protocol)* Extract shared model codecs ([#1115](https://github.com/bitrouter/bitrouter/pull/1115)) - ([e57988d](https://github.com/bitrouter/bitrouter/commit/e57988d4825b6981357a5bf833fb85006600bded))
- *(providers)* Add SuperGrok BYO subscription ([#676](https://github.com/bitrouter/bitrouter/pull/676)) - ([ad266c7](https://github.com/bitrouter/bitrouter/commit/ad266c7bf13aa480e9f02ea46e7f9716f88fc4cf))
- *(providers)* Source built-ins from the registry snapshot ([#591](https://github.com/bitrouter/bitrouter/pull/591)) - ([e58c623](https://github.com/bitrouter/bitrouter/commit/e58c62332d74e402553ebba78939634dc5212f9b))
- *(providers)* Claude & Codex OAuth subscriptions ([#519](https://github.com/bitrouter/bitrouter/pull/519)) - ([6983051](https://github.com/bitrouter/bitrouter/commit/6983051e5dc93b4b9bfb9ddcf1e26a2f1c29f8d7))
- *(providers)* Add opencode-zen + opencode-go to the built-in catalog - ([56758d8](https://github.com/bitrouter/bitrouter/commit/56758d808b98eeb0a65e8218d915455247bd1561))
- *(providers)* Wire builtin defaults into config load - ([e8850d2](https://github.com/bitrouter/bitrouter/commit/e8850d2ed01633c8690841d9a4ef85b542a15bc6))
- *(registry)* Serve Gemini 4 Carbon on Google at Standard rates ([#1114](https://github.com/bitrouter/bitrouter/pull/1114)) - ([563f24a](https://github.com/bitrouter/bitrouter/commit/563f24ae055793da989db1f7a8e98ddce2fd0b3d))
- *(registry)* Add Mistral, Groq, Together, Fireworks and Hugging Face ([#1085](https://github.com/bitrouter/bitrouter/pull/1085)) - ([5f6e554](https://github.com/bitrouter/bitrouter/commit/5f6e554c32e7c188ea8ccd7e31363a9af77ce151))
- *(registry)* Implement stateless beta 7 sync ([#1053](https://github.com/bitrouter/bitrouter/pull/1053)) - ([774f4c5](https://github.com/bitrouter/bitrouter/commit/774f4c55e74b67843e67c5581afa495d99b96f90))
- *(registry)* Expand feeds and filter mode aliases ([#1018](https://github.com/bitrouter/bitrouter/pull/1018)) - ([a4b80d4](https://github.com/bitrouter/bitrouter/commit/a4b80d4b971e2592cc706703acbff5eb376a214e))
- *(registry)* Automate canonical model lifecycle ([#876](https://github.com/bitrouter/bitrouter/pull/876)) - ([34fb604](https://github.com/bitrouter/bitrouter/commit/34fb60465975a99c8c4d28822cbefb88ec52d4f1))
- *(registry)* Add agents and runtimes as a primitive pair ([#879](https://github.com/bitrouter/bitrouter/pull/879)) - ([f8c09b1](https://github.com/bitrouter/bitrouter/commit/f8c09b154256b704082aa20d89de1380b07e74f1))
- *(registry)* Registry-backed model resolution ([#589](https://github.com/bitrouter/bitrouter/pull/589)) - ([fa4083e](https://github.com/bitrouter/bitrouter/commit/fa4083ec5789cb970a5e291786609ef9f8005e00))
- *(reload)* Propagate API-key env vars from CLI to running daemon - ([9eb46a9](https://github.com/bitrouter/bitrouter/commit/9eb46a9332b02836a4d4386ff6dacc9359f470e4))
- *(router)* Add named routers and preset migration ([#916](https://github.com/bitrouter/bitrouter/pull/916)) - ([022f8aa](https://github.com/bitrouter/bitrouter/commit/022f8aa3de2d75d6567b55e08fee405f41ba93a5))
- *(router)* Add shadow classifier bakeoff ([#865](https://github.com/bitrouter/bitrouter/pull/865)) - ([d77d52d](https://github.com/bitrouter/bitrouter/commit/d77d52d50969f8a6a6c4d9961827601b4782620a))
- *(router)* Freeze routing measurement ([#862](https://github.com/bitrouter/bitrouter/pull/862)) - ([c2f7c78](https://github.com/bitrouter/bitrouter/commit/c2f7c783122b3f70b02f797622ca0fef09784bce))
- *(routing)* Adaptive, self-optimizing policy-table routing ([#710](https://github.com/bitrouter/bitrouter/pull/710)) - ([0828e7e](https://github.com/bitrouter/bitrouter/commit/0828e7ed40104272da4b6e429b05cb3e5f03079d))
- *(routing)* Productize preset-bound policy locks - ([98516d3](https://github.com/bitrouter/bitrouter/commit/98516d3273ddb3846b7f23b1a2aef3ca4d07ef16))
- *(routing)* Gate learned downgrades on task rewards - ([ef9faf3](https://github.com/bitrouter/bitrouter/commit/ef9faf370637aecbb03bee8f511d5a1f2b1fa023))
- *(routing)* Feed benchmark failures into adequacy - ([8b9a7d8](https://github.com/bitrouter/bitrouter/commit/8b9a7d8c27dee06ed3c9116314be6115df4fb40a))
- *(routing)* Summarize policy replacements - ([263811f](https://github.com/bitrouter/bitrouter/commit/263811fdab20a827cc8ecc342dfcdcb347519e28))
- *(routing)* Route policies by workflow state - ([068bdef](https://github.com/bitrouter/bitrouter/commit/068bdeff8f2d6a1cb523b7edf62df2a7600bc22d))
- *(routing)* Aggressive downgrade discovery + convergence eval - ([26d72dc](https://github.com/bitrouter/bitrouter/commit/26d72dcf91b206ad5735180e41ba143166a6709b))
- *(routing)* Online adequacy ledger for adaptive policy-table routing - ([38e7ca8](https://github.com/bitrouter/bitrouter/commit/38e7ca8a02b7095d727d016f4084ce7356d99644))
- *(routing)* Config-driven policy-table model router - ([d377037](https://github.com/bitrouter/bitrouter/commit/d377037ae2d4c401a7e016c9b6c7e8459d08321b))
- *(routing)* Multiple accounts per provider — failover + load-balance ([#473](https://github.com/bitrouter/bitrouter/pull/473)) - ([a248fd3](https://github.com/bitrouter/bitrouter/commit/a248fd3644b08aebbde8b64f24bfe05716a536e0))
- *(sdk)* Clarify request timing metrics ([#738](https://github.com/bitrouter/bitrouter/pull/738)) - ([a5b0730](https://github.com/bitrouter/bitrouter/commit/a5b073078c38c4d449b872cd1fb43fed9cc0bd78))
- *(sdk)* Expose server-tool usage for observability ([#568](https://github.com/bitrouter/bitrouter/pull/568)) - ([5eaf1c3](https://github.com/bitrouter/bitrouter/commit/5eaf1c35d399d6e84f8fd0cd9c644a0f6d1cf17b))
- *(sdk)* Structured outputs (response_format) for all 4 protocols ([#472](https://github.com/bitrouter/bitrouter/pull/472)) - ([8d4dc54](https://github.com/bitrouter/bitrouter/commit/8d4dc542e65f28ab751b38c1633839d8e9e4c243))
- *(sdk)* Thread config path into ConfigRoutingTable for reload - ([72f21cc](https://github.com/bitrouter/bitrouter/commit/72f21cc4c87c3b0f4dc62c4f1236f77afe25fd53))
- *(server-tools)* Built-in web_fetch tool (BYOK) ([#612](https://github.com/bitrouter/bitrouter/pull/612)) - ([ba5308d](https://github.com/bitrouter/bitrouter/commit/ba5308df77cf8457812b93af6ff557a8c8f24728))
- *(server-tools)* Add Tavily web_search backend, drop Perplexity ([#608](https://github.com/bitrouter/bitrouter/pull/608)) - ([6579faa](https://github.com/bitrouter/bitrouter/commit/6579faa122381208b5b4902b8c59b1429fd640e6))
- *(server-tools)* Built-in web_search with BYOK backends ([#603](https://github.com/bitrouter/bitrouter/pull/603)) - ([7ebc572](https://github.com/bitrouter/bitrouter/commit/7ebc572ef33cb902a8a1ecea2b7d351a1300c4c1))
- *(server-tools)* Router-executed server-side tool loop ([#555](https://github.com/bitrouter/bitrouter/pull/555)) - ([e41e1ce](https://github.com/bitrouter/bitrouter/commit/e41e1cef6481929918f001ca1ec4e54e95d99988))
- *(skills)* [**breaking**] Unify discovery and conform to SEP-2640 ([#870](https://github.com/bitrouter/bitrouter/pull/870)) - ([7ee79ea](https://github.com/bitrouter/bitrouter/commit/7ee79eab35700d02bd3b6e795b0f5aafab36a64d))
- *(skills)* [**breaking**] Serve over MCP (SEP-2640), cut installer ([#770](https://github.com/bitrouter/bitrouter/pull/770)) - ([afeb3ab](https://github.com/bitrouter/bitrouter/commit/afeb3ab50d663199843cc1984fbfc0bf4de02814))
- *(skills)* [**breaking**] Converge marketplace.json on Claude Code native schema ([#512](https://github.com/bitrouter/bitrouter/pull/512)) - ([0f83a39](https://github.com/bitrouter/bitrouter/commit/0f83a399fa21c414a4c55c6c0e4e93001aac6d43))
- *(skills)* Skills gateway client — bitrouter-skills crate + CLI ([#511](https://github.com/bitrouter/bitrouter/pull/511)) - ([5de0786](https://github.com/bitrouter/bitrouter/commit/5de0786a811a0eedaf77ba981fd64f418350cee7))
- *(spawn)* Launch coding agents through BitRouter via `bitrouter spawn` ([#584](https://github.com/bitrouter/bitrouter/pull/584)) - ([5ca7ac8](https://github.com/bitrouter/bitrouter/commit/5ca7ac8c823d0b5d7f85f89d8d18b1dbcdc0cef0))
- *(start)* Surface daemon failure reason inline, not "see log file" - ([2e17e53](https://github.com/bitrouter/bitrouter/commit/2e17e53fbbca76234208e43b42d02362fc6442f1))
- *(substrate)* Detach/reattach session robustness ([#743](https://github.com/bitrouter/bitrouter/pull/743)) - ([9fb7f92](https://github.com/bitrouter/bitrouter/commit/9fb7f92a588608c424e73ee5dea28d1475244fc9))
- *(telemetry)* Live account-bearer refresh + $lib/$screen_name attributes ([#598](https://github.com/bitrouter/bitrouter/pull/598)) - ([b0f45e8](https://github.com/bitrouter/bitrouter/commit/b0f45e827e787d031d92d8f61770f636a1136475))
- *(telemetry)* Account-authenticated exports + anonymous opt-out ([#596](https://github.com/bitrouter/bitrouter/pull/596)) - ([d6406dd](https://github.com/bitrouter/bitrouter/commit/d6406ddfbb939beddb9e5cb9f4b504eb7f62f4ab))
- *(tenancy)* Connect-time egress guard for managed upstream requests ([#1086](https://github.com/bitrouter/bitrouter/pull/1086)) - ([bb1ec0f](https://github.com/bitrouter/bitrouter/commit/bb1ec0f52d3dffba44a8ecc0c94e211634a29d11))
- *(tools)* Function strict + provider-defined tools - ([0769c82](https://github.com/bitrouter/bitrouter/commit/0769c8288f01c7e7d210eb28aec9635b65b352fe))
- *(tools)* `bitrouter tools list|status|discover` over configured MCP servers - ([ea7f6a4](https://github.com/bitrouter/bitrouter/commit/ea7f6a4b49b3df96898384fc11b441fea1967882))
- *(trajectory)* Reduce replayable health - ([53114b4](https://github.com/bitrouter/bitrouter/commit/53114b404e66202aa35340db4a547cd4c5e75bdd))
- *(trajectory)* Add durable event ledger - ([41ef9ad](https://github.com/bitrouter/bitrouter/commit/41ef9ad3a892df40c5ebf47e6b38555b98318171))
- *(tui)* Add supervised background agent control deck ([#927](https://github.com/bitrouter/bitrouter/pull/927)) - ([4ac3d62](https://github.com/bitrouter/bitrouter/commit/4ac3d620a0ac0ae7377095cde742b1e60b4a32b3))
- *(tui)* Adopt native scrollback ([#904](https://github.com/bitrouter/bitrouter/pull/904)) - ([b8ed285](https://github.com/bitrouter/bitrouter/commit/b8ed2854197a4a3d3dfb8ea4b20ff110420828bb))
- *(tui)* Replace dashboard with conversation - ([6589188](https://github.com/bitrouter/bitrouter/commit/65891881df6b4584a154955bb05c80cc29427351))
- *(tui)* Improve scrollback and transcript rendering ([#899](https://github.com/bitrouter/bitrouter/pull/899)) - ([a59bd6b](https://github.com/bitrouter/bitrouter/commit/a59bd6b3fe1537138d1ae88ddda1839b3673dfa9))
- *(tui)* Scrollable PTY panes (host scrollback + mouse forwarding) ([#734](https://github.com/bitrouter/bitrouter/pull/734)) - ([9eb1186](https://github.com/bitrouter/bitrouter/commit/9eb1186a011dd2f5036d3c9964572ee6604fabe2))
- *(tui)* Wire MCP and skills gateways into harnesses ([#732](https://github.com/bitrouter/bitrouter/pull/732)) - ([b199653](https://github.com/bitrouter/bitrouter/commit/b1996539706991407a1e5f1dc67ab59bf951f80a))
- *(tui)* Composite manager  ([#715](https://github.com/bitrouter/bitrouter/pull/715)) - ([7a72dff](https://github.com/bitrouter/bitrouter/commit/7a72dfffc997d9b7becc1cf2f77fc57573674f23))
- *(update)* Add bitrouter update self-updater ([#607](https://github.com/bitrouter/bitrouter/pull/607)) - ([2b95d0c](https://github.com/bitrouter/bitrouter/commit/2b95d0c941930c8a7b10c58e33b5c66e2db16e4d))
- Route inference through Executions upstreams ([#1108](https://github.com/bitrouter/bitrouter/pull/1108)) - ([873fb60](https://github.com/bitrouter/bitrouter/commit/873fb6010ec5fd303cab29f8f7494b05569de8c2))
- Expose attempt finish in executions beta.2 ([#1084](https://github.com/bitrouter/bitrouter/pull/1084)) - ([f6144ee](https://github.com/bitrouter/bitrouter/commit/f6144ee0a908309c0f7c01004caea6b657624872))
- Unify execution evidence and protocol compatibility ([#1093](https://github.com/bitrouter/bitrouter/pull/1093)) - ([3016efe](https://github.com/bitrouter/bitrouter/commit/3016efe74c37cde01bd44af5599c182d056d3e97))
- Version the standalone Control API ([#1087](https://github.com/bitrouter/bitrouter/pull/1087)) - ([08e03f5](https://github.com/bitrouter/bitrouter/commit/08e03f5f704b55842c42aa4d0a27d5756d7cde34))
- Add caller-addressed executions ([#1083](https://github.com/bitrouter/bitrouter/pull/1083)) - ([bacb024](https://github.com/bitrouter/bitrouter/commit/bacb0245f75ed389cb1df864e8fbfb166160dc9d))
- [**breaking**] Support PostgreSQL tenant authority ([#1071](https://github.com/bitrouter/bitrouter/pull/1071)) - ([566fafe](https://github.com/bitrouter/bitrouter/commit/566fafe37df3c668d045dfa2791f2dc0d5c68e3f))
- Serve configured routes under tenant authority ([#1069](https://github.com/bitrouter/bitrouter/pull/1069)) - ([2dc04a1](https://github.com/bitrouter/bitrouter/commit/2dc04a1cf7e9679ba11b92b5f3d0e7330f760a94))
- Split product CI and install the core through BRO ([#1066](https://github.com/bitrouter/bitrouter/pull/1066)) - ([551af41](https://github.com/bitrouter/bitrouter/commit/551af41341e326249c43c8aa91fd9b0b789b7c22))
- Check configured provider endpoints ([#1060](https://github.com/bitrouter/bitrouter/pull/1060)) - ([0824ebe](https://github.com/bitrouter/bitrouter/commit/0824ebe7dc8f522f84a76540e7c7bc1a120dbb6b))
- Complete native gateway execution and authority support ([#1047](https://github.com/bitrouter/bitrouter/pull/1047)) - ([a7681ac](https://github.com/bitrouter/bitrouter/commit/a7681ace38d534e20e7cdbde87697e69c4ffaf01))
- Authenticate private ordered adapter attempts ([#1031](https://github.com/bitrouter/bitrouter/pull/1031)) - ([9ea8a9f](https://github.com/bitrouter/bitrouter/commit/9ea8a9fab1d649b4ee1b2f4ff75654b9642c75ef))
- Add ordered provider-native controls ([#1029](https://github.com/bitrouter/bitrouter/pull/1029)) - ([ac113fd](https://github.com/bitrouter/bitrouter/commit/ac113fd952556bb3affe554b4b773f593df9d979))
- Observe exact retained admission profiles ([#1027](https://github.com/bitrouter/bitrouter/pull/1027)) - ([38eb495](https://github.com/bitrouter/bitrouter/commit/38eb495bc3a249e50aea90cfcd1267e72f779365))
- Share admission health across explicit groups ([#1026](https://github.com/bitrouter/bitrouter/pull/1026)) - ([59088a4](https://github.com/bitrouter/bitrouter/commit/59088a468cb90ef645e5a0c52351f0115a0ae3c1))
- Preserve absent generation defaults per request ([#1025](https://github.com/bitrouter/bitrouter/pull/1025)) - ([ac03e6f](https://github.com/bitrouter/bitrouter/commit/ac03e6f0b7d02962d184b72b55d0a31c57eb8b84))
- Bind request generation defaults envelopes ([#1024](https://github.com/bitrouter/bitrouter/pull/1024)) - ([d1bfd4a](https://github.com/bitrouter/bitrouter/commit/d1bfd4abe6fdb5414c8a38a9cb8e2767f5f42ca0))
- Add profiled dispatch and request defaults ([#1023](https://github.com/bitrouter/bitrouter/pull/1023)) - ([8b3dc49](https://github.com/bitrouter/bitrouter/commit/8b3dc491c917ccda45b1c626e0f3f3033921d0b5))
- Support ordered tenant dispatch ([#1019](https://github.com/bitrouter/bitrouter/pull/1019)) - ([dbf2cbc](https://github.com/bitrouter/bitrouter/commit/dbf2cbc2941290619c0466923c96228f2f479a5d))
- Decouple gateway capacity from directory size ([#1020](https://github.com/bitrouter/bitrouter/pull/1020)) - ([4c3a6da](https://github.com/bitrouter/bitrouter/commit/4c3a6da14387d15fc1311c0c3207a347a31edad8))
- Complete tenant gateway service APIs ([#1015](https://github.com/bitrouter/bitrouter/pull/1015)) - ([07cc1bb](https://github.com/bitrouter/bitrouter/commit/07cc1bb4812b27a40582b22298fff125dca50ec5))
- Add optional Axum protocol adapters ([#1008](https://github.com/bitrouter/bitrouter/pull/1008)) - ([80550c9](https://github.com/bitrouter/bitrouter/commit/80550c9b2079a6e23ceeeb6babf922a77e99b5bb))
- Implement resource tenancy ([#999](https://github.com/bitrouter/bitrouter/pull/999)) - ([e10665e](https://github.com/bitrouter/bitrouter/commit/e10665ecbef194395cf157cfef023e04af360bd3))
- Add default-on HTTP/2 transport ([#994](https://github.com/bitrouter/bitrouter/pull/994)) - ([1d386ae](https://github.com/bitrouter/bitrouter/commit/1d386ae457d982bed8c16ca9c3da38d5bf838a89))
- Implement registry v1 lifecycle ([#993](https://github.com/bitrouter/bitrouter/pull/993)) - ([25c8239](https://github.com/bitrouter/bitrouter/commit/25c8239049c0da80d08f3c152dc35710e62199bd))
- Add native shared gateway operation ([#990](https://github.com/bitrouter/bitrouter/pull/990)) - ([a8224a3](https://github.com/bitrouter/bitrouter/commit/a8224a3758d5fa0ca7092f7513c97704230db290))
- Add router request checks and receipts ([#919](https://github.com/bitrouter/bitrouter/pull/919)) - ([2b01d2e](https://github.com/bitrouter/bitrouter/commit/2b01d2e6eab72274fb4b3571534fb5c9e656746b))
- Optimize routes from observed history ([#833](https://github.com/bitrouter/bitrouter/pull/833)) - ([9fa7a4c](https://github.com/bitrouter/bitrouter/commit/9fa7a4c9973164bf2cb9b5f7339476b365888254))
- Publish bitrouter/auto as the router slug ([#788](https://github.com/bitrouter/bitrouter/pull/788)) - ([8b702eb](https://github.com/bitrouter/bitrouter/commit/8b702eb9376ea10025e5d4f1643a23e14f9e4565))
- Guide @auto workflow optimization ([#779](https://github.com/bitrouter/bitrouter/pull/779)) - ([bbca8ec](https://github.com/bitrouter/bitrouter/commit/bbca8eca2185bc036fb3d6ab3974dc1f07cfca59))
- Add MCP registry discovery (mcp search/list/add) ([#759](https://github.com/bitrouter/bitrouter/pull/759)) - ([6096874](https://github.com/bitrouter/bitrouter/commit/60968740e275e2ee84cc42f94dd184a775592d64))
- Add cache-aware routing, Terminus 2 identity, and Claude bridge ([#717](https://github.com/bitrouter/bitrouter/pull/717)) - ([0a4f3ee](https://github.com/bitrouter/bitrouter/commit/0a4f3ee9b93958a3f6fc9725c1dbad334545a8f7))
- Ship Claude Code and Codex agent plugins ([#683](https://github.com/bitrouter/bitrouter/pull/683)) - ([6ea6458](https://github.com/bitrouter/bitrouter/commit/6ea6458926e0bde62ffd55415d4cd2460c7af34a))
- Configurable upstream HTTP timeouts ([#662](https://github.com/bitrouter/bitrouter/pull/662)) - ([88d1e4d](https://github.com/bitrouter/bitrouter/commit/88d1e4da5a774bf44a7e569be2fda3e60dd47c7a))
- Make registry dist runtime-only ([#641](https://github.com/bitrouter/bitrouter/pull/641)) - ([733bf7f](https://github.com/bitrouter/bitrouter/commit/733bf7f576607dd5e47ca0853e241df531e3468e))
- Refactor registry provider variants ([#639](https://github.com/bitrouter/bitrouter/pull/639)) - ([0436241](https://github.com/bitrouter/bitrouter/commit/04362417b9821b715d9c858789083534cf302a3b))
- Read the existing Claude Code session for Claude subscription auth ([#590](https://github.com/bitrouter/bitrouter/pull/590)) - ([a720eb2](https://github.com/bitrouter/bitrouter/commit/a720eb231faab462de5c9b8929f67323772b0d3f))
- Bitrouter-cloud SDK + LLM provider with OAuth or API-key onboarding ([#486](https://github.com/bitrouter/bitrouter/pull/486)) - ([35e8894](https://github.com/bitrouter/bitrouter/commit/35e8894a461088a78540b7536c50137a1703d414))
- PKCE OAuth login for Anthropic and OpenAI Codex ([#481](https://github.com/bitrouter/bitrouter/pull/481)) - ([62d3b29](https://github.com/bitrouter/bitrouter/commit/62d3b29855039c51828a35e003a454cac457df18))

### 🐛 Bug Fixes

- *(agents)* Yaml_scalar must quote the empty string - ([c3493ad](https://github.com/bitrouter/bitrouter/commit/c3493adae66b58c18b1c4299f5d810f1b17a6c67))
- *(apps)* Chmod control socket to 0600 after bind - ([f374028](https://github.com/bitrouter/bitrouter/commit/f374028f0a2380211f82fd132976f240bea393e5))
- *(attestation)* [**breaking**] Pin & assert TDX base MRs ([#567](https://github.com/bitrouter/bitrouter/pull/567)) ([#578](https://github.com/bitrouter/bitrouter/pull/578)) - ([62e412c](https://github.com/bitrouter/bitrouter/commit/62e412cd5b035b7b4e379cb14829f9d4c599bfec))
- *(attestation)* Enforce DCAP TCB status floor ([#573](https://github.com/bitrouter/bitrouter/pull/573)) - ([5193bf9](https://github.com/bitrouter/bitrouter/commit/5193bf9cece32e1ae006e876e180d73d0c8e7356))
- *(auth)* Preserve fallback semantics - ([6f6185d](https://github.com/bitrouter/bitrouter/commit/6f6185d13522d3f496c9d54e7b72d7a035e5f657))
- *(auth)* Redact extension failures - ([1a41c85](https://github.com/bitrouter/bitrouter/commit/1a41c85206327c76982e479880e393bf67cc14e4))
- *(auth)* Skip_auth=true admits every request as local (claude code / litellm compat) - ([2a1c784](https://github.com/bitrouter/bitrouter/commit/2a1c784dc6764e63cbfa5758f7ae10fab4475bef))
- *(benchmark)* Inject workflow harness hints - ([970c687](https://github.com/bitrouter/bitrouter/commit/970c687dd89a1b44e89f44fc4ce792587d48ee57))
- *(benchmark)* Surface policy decisions in logs - ([c5ce372](https://github.com/bitrouter/bitrouter/commit/c5ce37270ea6e6a1e82886f3f8b760ae633c776c))
- *(bitrouter)* Drop duplicate reqwest dep entry ([#485](https://github.com/bitrouter/bitrouter/pull/485)) - ([d65fd1b](https://github.com/bitrouter/bitrouter/commit/d65fd1b6a2a3389f4707676de658c8a40a8488fb))
- *(bro)* Box permission observation events - ([c215cb7](https://github.com/bitrouter/bitrouter/commit/c215cb7ffd53d4885a3f73ed6f9d3520026c93f0))
- *(bro)* Gate checks and preserve handoff ancestry - ([2e8fbdf](https://github.com/bitrouter/bitrouter/commit/2e8fbdfd46d3dc36c41ff3fd11d0518aaadfe704))
- *(bro)* Simplify controlled input and test setup - ([1b4ddb4](https://github.com/bitrouter/bitrouter/commit/1b4ddb4b5f4338b8d2ae8ee80073a70053ce6e02))
- *(bro)* Drain Unix terminal input across resize - ([1a75fe8](https://github.com/bitrouter/bitrouter/commit/1a75fe887322836fd6422a081c92a60db5e95840))
- *(bro)* Wait for terminal continuation - ([bf51790](https://github.com/bitrouter/bitrouter/commit/bf517901528ca934ff9daea7bd71f3ef124d8d77))
- *(bro)* Preserve optional ACP boundaries - ([f3a1c28](https://github.com/bitrouter/bitrouter/commit/f3a1c288c28fab2cdc0f5922e7ee7d223338a208))
- *(bro)* Resume confirmed ACP sessions - ([56e5b7f](https://github.com/bitrouter/bitrouter/commit/56e5b7fae0fcbfefce4ff884117c5d35713c1312))
- *(bro)* Recover unopened ACP metadata - ([b2df3ff](https://github.com/bitrouter/bitrouter/commit/b2df3ff6b6ec3a40ca6aab16d403dad112d5c960))
- *(bro)* Preserve bounded native history - ([13a150b](https://github.com/bitrouter/bitrouter/commit/13a150b62092df248feac8150619f132b142f999))
- *(bro)* Coordinate native budget admission - ([8dc49a7](https://github.com/bitrouter/bitrouter/commit/8dc49a7a7a4629709c892343422b3cded946855a))
- *(bro)* Resume native Goal checkpoints safely - ([78732e1](https://github.com/bitrouter/bitrouter/commit/78732e1a3425230d5f1c6120a20b4a7da5bd58a7))
- *(bro)* Reconcile unaccepted worker dispatches - ([7f9a0c8](https://github.com/bitrouter/bitrouter/commit/7f9a0c8af7bc4e7143c2f57b16d678b838b17e33))
- *(bro)* Preserve frozen MCP configuration - ([6375a53](https://github.com/bitrouter/bitrouter/commit/6375a533abfc05736306c398202f9fdbede0ff68))
- *(bro)* Recover pending ACP admissions - ([6369b60](https://github.com/bitrouter/bitrouter/commit/6369b60c7b3ccea77ab09a245fa18b63c635f99a))
- *(bro)* Scope Unix goal test helpers - ([90e7bd0](https://github.com/bitrouter/bitrouter/commit/90e7bd0d95f33ecd9ca5084b0d793d6030369483))
- *(bro)* Verify goal execution and recovery - ([3ec5457](https://github.com/bitrouter/bitrouter/commit/3ec5457547060106b839c597652026e62778880c))
- *(bro)* Persist input resolution and confirm model work - ([ba178bf](https://github.com/bitrouter/bitrouter/commit/ba178bfe13dbf2228b7073ef81a5b225a01eb79c))
- *(bro)* Stabilize native sessions and TUI ([#970](https://github.com/bitrouter/bitrouter/pull/970)) - ([44ff972](https://github.com/bitrouter/bitrouter/commit/44ff9728f2467e81447761d94a8c63bf75d2372a))
- *(chat)* Show the session log when a launch fails ([#857](https://github.com/bitrouter/bitrouter/pull/857)) - ([6ca6e60](https://github.com/bitrouter/bitrouter/commit/6ca6e60066c1e0bb8955b3a65a544bb49cb650b8))
- *(chat)* Drop provider-defined tools (no chat wire form) ([#553](https://github.com/bitrouter/bitrouter/pull/553)) - ([aa58bac](https://github.com/bitrouter/bitrouter/commit/aa58bacad91e2558b1b3bd76786a305d3c2b0631))
- *(ci)* Scope Cargo checks and bound release history ([#1107](https://github.com/bitrouter/bitrouter/pull/1107)) - ([ad18a82](https://github.com/bitrouter/bitrouter/commit/ad18a82ec424203f2db8f5a03f986370867f06ff))
- *(ci)* Restore compatibility with Rust stable ([#955](https://github.com/bitrouter/bitrouter/pull/955)) - ([b0312a6](https://github.com/bitrouter/bitrouter/commit/b0312a667badb5bfd88833501eb03ad1a91956ad))
- *(claude-code)* Support setup-token oauth env - ([6bab1a2](https://github.com/bitrouter/bitrouter/commit/6bab1a23f63a9df90eea64f7e51ca2eff4c5279b))
- *(claude-code)* Detect subscription traffic by the agent-profile beta ([#594](https://github.com/bitrouter/bitrouter/pull/594)) - ([d528b47](https://github.com/bitrouter/bitrouter/commit/d528b47420dc941e77484cb1f8f8c9155a680858))
- *(cli)* Onboard into the default ACP TUI ([#886](https://github.com/bitrouter/bitrouter/pull/886)) - ([d357ee9](https://github.com/bitrouter/bitrouter/commit/d357ee9a0370238ceb0ad4a6b6ba006a966b30da))
- *(cli)* Harden trajectory operations - ([9ea8d4a](https://github.com/bitrouter/bitrouter/commit/9ea8d4a314880cdbef4eeafbe87a1de48b18b9cc))
- *(cli)* Correct auth login --scope help to namespace-read ([#513](https://github.com/bitrouter/bitrouter/pull/513)) - ([b420fc1](https://github.com/bitrouter/bitrouter/commit/b420fc1d347a73e97558d5c4133d2c318bbc17e4))
- *(cli)* Daemon log file lives next to config, not in launcher's CWD - ([7784912](https://github.com/bitrouter/bitrouter/commit/77849126fe0a0bafae1ba9c26ea662f4302c9ce1))
- *(cli)* Control socket lives next to config; `status` reports stopped - ([902cf12](https://github.com/bitrouter/bitrouter/commit/902cf127329a91b9e4e101cf32e03f9cf36819be))
- *(cli)* Error_report review followups — tighter sqlite hint, testable writer - ([9c44e8e](https://github.com/bitrouter/bitrouter/commit/9c44e8e376b4ef64cde869ba7d42a65385d3aaec))
- *(cli)* Detach daemon, SIGHUP reload, restart escalation - ([2eeb917](https://github.com/bitrouter/bitrouter/commit/2eeb91734019e3074617bd81d33d24049e7ddff6))
- *(codex)* Preserve ACP tools through Responses ([#892](https://github.com/bitrouter/bitrouter/pull/892)) - ([6f10d52](https://github.com/bitrouter/bitrouter/commit/6f10d52808ebf95ba98969f2652a998b13841c5e))
- *(codex)* Harden Codex spawn checks ([#632](https://github.com/bitrouter/bitrouter/pull/632)) - ([e2264d6](https://github.com/bitrouter/bitrouter/commit/e2264d636e35689a4ac4366c421836cf4c43ed72))
- *(config)* Make server.log_level set the log filter ([#806](https://github.com/bitrouter/bitrouter/pull/806)) - ([6c90156](https://github.com/bitrouter/bitrouter/commit/6c9015690342fbae8d661aa8676fea149d7cb0a9))
- *(config)* Don't expand ${VAR} inside YAML comments ([#609](https://github.com/bitrouter/bitrouter/pull/609)) - ([7628d98](https://github.com/bitrouter/bitrouter/commit/7628d9855412da2a51e07ac11fe31a8b3510850e))
- *(daemon)* Authenticate restart kill target - ([ba3a5a4](https://github.com/bitrouter/bitrouter/commit/ba3a5a45c4d86b2c275a6bde1c7ba52aac5695cf))
- *(daemon)* Await restart process exit - ([159270e](https://github.com/bitrouter/bitrouter/commit/159270e0d3f5dd5670d6972c66e61c997461eb16))
- *(daemon)* Re-apply built-in provider catalog on file reload ([#476](https://github.com/bitrouter/bitrouter/pull/476)) - ([0bd11aa](https://github.com/bitrouter/bitrouter/commit/0bd11aaf84bf115fd6e9bfd4315400b33dfff166))
- *(db)* Normalize anchored SQLite URLs on Windows - ([7193cd9](https://github.com/bitrouter/bitrouter/commit/7193cd92c403034a1e1c5d9f78b4f77a4b124358))
- *(eval)* Preserve unguarded policy subjects - ([2fffd8f](https://github.com/bitrouter/bitrouter/commit/2fffd8f7d311e97c33017b1eb5e06eab63010a85))
- *(eval)* Scope trajectory decision credit - ([9bb038f](https://github.com/bitrouter/bitrouter/commit/9bb038fcf77607f1dec3eb4f733ac4c129462ff3))
- *(executions)* Refuse provider-executed tools ([#1112](https://github.com/bitrouter/bitrouter/pull/1112)) - ([887b8d2](https://github.com/bitrouter/bitrouter/commit/887b8d2eff9ee10bc5f57463cc80fd2ddc462f9a))
- *(fleet)* Non-blocking spawn/prompt so long turns don't time out ([#737](https://github.com/bitrouter/bitrouter/pull/737)) - ([84c1e99](https://github.com/bitrouter/bitrouter/commit/84c1e992fdebf7b9379caaeecfc6cfb19c581023))
- *(gateway)* Refuse file inputs that would lose data ([#1096](https://github.com/bitrouter/bitrouter/pull/1096)) - ([6ab0d82](https://github.com/bitrouter/bitrouter/commit/6ab0d82e4bf85fcaa952c7c788138c2b193655ae))
- *(gateway)* Prevent shared credential and lease contention ([#995](https://github.com/bitrouter/bitrouter/pull/995)) - ([137aec9](https://github.com/bitrouter/bitrouter/commit/137aec9f9508a96e2e006b0d44a779cad418192b))
- *(launch)* Say `launch:` not `spawn:` in console output ([#798](https://github.com/bitrouter/bitrouter/pull/798)) - ([ea92378](https://github.com/bitrouter/bitrouter/commit/ea923785ad598dd853fd95778f74a4cc296fbf74))
- *(mcp,http)* JSON-RPC id round-trip + 401 WWW-Authenticate - ([7268291](https://github.com/bitrouter/bitrouter/commit/72682916d5e229e6fb708bd15114ba81e4f92d58))
- *(metadata)* Drop dead message slot + system caching - ([e9bdf2a](https://github.com/bitrouter/bitrouter/commit/e9bdf2afabdd0478343efc2f7869fbde18b061a6))
- *(metering)* Preserve usage across trace restarts - ([fddb958](https://github.com/bitrouter/bitrouter/commit/fddb958645d91c5b277789c8c175312e5ab81f26))
- *(metering)* Close P0/P2/P3 findings from final OSS-refactor review - ([61ce2fb](https://github.com/bitrouter/bitrouter/commit/61ce2fbe64f046a326f49f4d78b766b19966ab50))
- *(metering)* Drop dead PricingUnavailable + clean e2e settlement refs - ([3aeb4aa](https://github.com/bitrouter/bitrouter/commit/3aeb4aa201c8ce41492363119956d792cf090e17))
- *(pipeline)* Settle routing failures - ([3db74eb](https://github.com/bitrouter/bitrouter/commit/3db74ebabb75c545c868adcfaedc69923edfe1df))
- *(policy)* Bind progress guard evidence - ([fcbbacc](https://github.com/bitrouter/bitrouter/commit/fcbbacc1bbb792b798773a5d169420a95dbfaa79))
- *(policy)* Make runtime mode authoritative ([#761](https://github.com/bitrouter/bitrouter/pull/761)) - ([a44a6c8](https://github.com/bitrouter/bitrouter/commit/a44a6c87f0a9da357d44eb5cca57e70914c8381c))
- *(policy)* Compile atomic writes cleanly on Windows - ([a6be7cf](https://github.com/bitrouter/bitrouter/commit/a6be7cf10a972efc7f283a2c07f0010ae191cce5))
- *(policy)* Hot-reload the PolicyStore on bitrouter reload - ([12c9655](https://github.com/bitrouter/bitrouter/commit/12c9655400e75d2ee96eb80c8629e69e8d9fd75c))
- *(protocol)* Replay inline Responses reasoning ([#1120](https://github.com/bitrouter/bitrouter/pull/1120)) - ([bd3acc7](https://github.com/bitrouter/bitrouter/commit/bd3acc7e89fc76ff9305973f6e2c9e51ebd40e82))
- *(protocol)* Translate tool_choice across protocols ([#549](https://github.com/bitrouter/bitrouter/pull/549)) - ([8e60ce5](https://github.com/bitrouter/bitrouter/commit/8e60ce5e9e855d13f9d82e1381bafd4fcd0564bf))
- *(registry)* Repair stale OpenRouter bindings ([#1030](https://github.com/bitrouter/bitrouter/pull/1030)) - ([8c48ece](https://github.com/bitrouter/bitrouter/commit/8c48ece0745f3efc699024fb0eedacb7b72f387f))
- *(registry)* Exclude batch catalog variants ([#1014](https://github.com/bitrouter/bitrouter/pull/1014)) - ([db26e29](https://github.com/bitrouter/bitrouter/commit/db26e296dce70e4717eea2d4abeb19e16464daa4))
- *(registry)* Recover sync and refresh catalog ([#969](https://github.com/bitrouter/bitrouter/pull/969)) - ([f252013](https://github.com/bitrouter/bitrouter/commit/f252013cafecfb7a18ead7accb7b148f99ad41e0))
- *(release)* Omit test-only registry dependency ([#940](https://github.com/bitrouter/bitrouter/pull/940)) - ([a85e592](https://github.com/bitrouter/bitrouter/commit/a85e592915d41bb259390e9b169ae3f753a0f79e))
- *(release)* Package registry build inputs ([#889](https://github.com/bitrouter/bitrouter/pull/889)) - ([17e927a](https://github.com/bitrouter/bitrouter/commit/17e927a6b1c9fe00a7fcfe7f7728c52466a1263e))
- *(release)* Gate publication and sync SDK lockfile ([#1128](https://github.com/bitrouter/bitrouter/pull/1128)) - ([f645b45](https://github.com/bitrouter/bitrouter/commit/f645b45c313d7d993856284bf6099decc2cfc63e))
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
- *(router)* Correct research measurement reports ([#874](https://github.com/bitrouter/bitrouter/pull/874)) - ([4fcd801](https://github.com/bitrouter/bitrouter/commit/4fcd8018d8c6141a2e08105bad894d33c8298900))
- *(routing)* Split failed tool followups into recovery - ([4a18679](https://github.com/bitrouter/bitrouter/commit/4a1867915b1aeb217bc58bafb2434351c5cb7c46))
- *(routing)* Learn adequacy from settlement - ([a24bb9d](https://github.com/bitrouter/bitrouter/commit/a24bb9db2ef5d71ecd46fa9cf776a9c18959c8e2))
- *(routing)* Log adequacy observation decisions - ([999ac31](https://github.com/bitrouter/bitrouter/commit/999ac31e9f618b9790377541993224874f3f5c67))
- *(routing)* Skip non-explorable opening observations - ([f0e770c](https://github.com/bitrouter/bitrouter/commit/f0e770cc752167b58c341fbe8026f02c1eb5e035))
- *(routing)* Advance exploration on stream disconnect - ([db25699](https://github.com/bitrouter/bitrouter/commit/db256996e1f94e8e4fcc0541a676148806ba63fb))
- *(routing)* Observe explicit route service ids - ([0d42938](https://github.com/bitrouter/bitrouter/commit/0d4293890165402ccf1c523edae5661cfe4c35ba))
- *(sdk)* Normalize routed stream usage ([#887](https://github.com/bitrouter/bitrouter/pull/887)) - ([b26635b](https://github.com/bitrouter/bitrouter/commit/b26635b5909e1d69a59a193aa520a9832e21726f))
- *(sdk)* Isolate protocol request extras ([#733](https://github.com/bitrouter/bitrouter/pull/733)) - ([dffc9a9](https://github.com/bitrouter/bitrouter/commit/dffc9a9efdd872e2e69605ccfae6f27b11d8bcd4))
- *(sdk)* Preserve upstream bad requests ([#716](https://github.com/bitrouter/bitrouter/pull/716)) - ([d6872ba](https://github.com/bitrouter/bitrouter/commit/d6872ba1ed73fd6d600b99c6c1a5adab063b699d))
- *(sdk)* Preserve token limits and upstream errors ([#692](https://github.com/bitrouter/bitrouter/pull/692)) - ([495b1e9](https://github.com/bitrouter/bitrouter/commit/495b1e9aa4de4e79f877ca2d7fda0cf88bffad65))
- *(serve)* Chdir to bitrouter home + create sqlite db on first run - ([623ed94](https://github.com/bitrouter/bitrouter/commit/623ed94691138a3938f48ae7e8bc47a72995bc08))
- *(tenancy)* Exit on owner loss, tolerate slow pings ([#1094](https://github.com/bitrouter/bitrouter/pull/1094)) - ([54d5bf7](https://github.com/bitrouter/bitrouter/commit/54d5bf7b1ecf4341f42354e40554f6ce5a1db416))
- *(test)* Synchronize permission replies and TUI frames ([#975](https://github.com/bitrouter/bitrouter/pull/975)) - ([80b94f6](https://github.com/bitrouter/bitrouter/commit/80b94f69d4071fdc54e570ff286b37e9dffaf486))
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
- *(tui)* Cancel deck jobs before exit cleanup ([#928](https://github.com/bitrouter/bitrouter/pull/928)) - ([6c94e60](https://github.com/bitrouter/bitrouter/commit/6c94e6013f3a5699232a4aaad544d49fb9c9472a))
- *(update)* Delegate managed installs ([#898](https://github.com/bitrouter/bitrouter/pull/898)) - ([72384d2](https://github.com/bitrouter/bitrouter/commit/72384d2926b3c573eb5c4f380fa3e458430d074a))
- *(update)* Detect npm installs in self-updater ([#689](https://github.com/bitrouter/bitrouter/pull/689)) - ([0cb6ce2](https://github.com/bitrouter/bitrouter/commit/0cb6ce2f40284d169e16114bb2e0c59f577b07aa))
- Start tenancy without scanning completed history ([#1072](https://github.com/bitrouter/bitrouter/pull/1072)) - ([d2d34df](https://github.com/bitrouter/bitrouter/commit/d2d34dfdb5644c52616441a71487fde64275c10c))
- Index persistent admission history ([#1068](https://github.com/bitrouter/bitrouter/pull/1068)) - ([fb0919c](https://github.com/bitrouter/bitrouter/commit/fb0919c34e544de0dc5f0ae22e0564a66ec30142))
- Recover intents beyond admission limits ([#1067](https://github.com/bitrouter/bitrouter/pull/1067)) - ([5feee26](https://github.com/bitrouter/bitrouter/commit/5feee26e714bd58e9a77371d4709e4a24888d5af))
- Preserve streamed reasoning aliases ([#1059](https://github.com/bitrouter/bitrouter/pull/1059)) - ([e9a7492](https://github.com/bitrouter/bitrouter/commit/e9a74921e95a1530d4cd64029c3b62d27c7fdc28))
- Qualify compatible Chat usage evidence ([#1049](https://github.com/bitrouter/bitrouter/pull/1049)) - ([8b0bedc](https://github.com/bitrouter/bitrouter/commit/8b0bedcc02917d824c9fc9dd74ad143671024dab))
- Make saved and running config state explicit ([#918](https://github.com/bitrouter/bitrouter/pull/918)) - ([78b6911](https://github.com/bitrouter/bitrouter/commit/78b69112c70bf9fe1f78cb4104790f7faba115ec))
- Point stale surfaces at commands that exist ([#799](https://github.com/bitrouter/bitrouter/pull/799)) - ([4eccfe9](https://github.com/bitrouter/bitrouter/commit/4eccfe9b08cb2d607cb16c482d61c24ab48bc999))
- Harden provider fallback errors ([#755](https://github.com/bitrouter/bitrouter/pull/755)) - ([0b03e2a](https://github.com/bitrouter/bitrouter/commit/0b03e2a3ed7d0abbf0ddd3755b36f22def30aa38))
- Record canonical stream timing and OTEL latency ([#697](https://github.com/bitrouter/bitrouter/pull/697)) - ([639ec9b](https://github.com/bitrouter/bitrouter/commit/639ec9b3ed9f0548102108d49699d99a34cb2740))
- Openai-chat refusal + hardening pass - ([2477b6c](https://github.com/bitrouter/bitrouter/commit/2477b6c15e095148d60ea11e2a6b4d92011cea7e))
- Align with docs 004/007 — Pass on no-pricing, key sign - ([689fa6b](https://github.com/bitrouter/bitrouter/commit/689fa6b479df516ff315b4e6c30cc8dad147ef42))

### 🚜 Refactor

- *(acp)* [**breaking**] One ACP stack, from the engine to a flat chat loop ([#848](https://github.com/bitrouter/bitrouter/pull/848)) - ([4aa89a7](https://github.com/bitrouter/bitrouter/commit/4aa89a7a69e16ab4a3c20983198583bda5a68be0))
- *(acp)* Move the ACP proxy engine into bitrouter-sdk ([#793](https://github.com/bitrouter/bitrouter/pull/793)) - ([72636a2](https://github.com/bitrouter/bitrouter/commit/72636a2a011068d5f45c9e63c9665c209543a22f))
- *(ai)* [**breaking**] Extract model integration (WIP) ([#962](https://github.com/bitrouter/bitrouter/pull/962)) - ([5b63978](https://github.com/bitrouter/bitrouter/commit/5b639784a94ce35ab10c1b09a475bd112d50e1ff))
- *(auth)* Move bitrouter-auth → apps/bitrouter/src/auth/ - ([834d629](https://github.com/bitrouter/bitrouter/commit/834d629f6408172cccf1aae3e5930a553179d401))
- *(bro)* Share managed ACP execution - ([489f117](https://github.com/bitrouter/bitrouter/commit/489f1171b601431151e2a2139a8bb7524be34129))
- *(bro)* Share native goal execution - ([d8ebcbe](https://github.com/bitrouter/bitrouter/commit/d8ebcbe30a23426f4b13728dd2e8905c2e91aada))
- *(cli)* [**breaking**] Remove Cloud commands from OSS ([#1123](https://github.com/bitrouter/bitrouter/pull/1123)) - ([a1c7445](https://github.com/bitrouter/bitrouter/commit/a1c7445c52695b4f09b8fa96baab9418f76b80ff))
- *(cli)* [**breaking**] Subcommand cleanup (placeholders + auth) ([#524](https://github.com/bitrouter/bitrouter/pull/524)) - ([c2f5fef](https://github.com/bitrouter/bitrouter/commit/c2f5fefbcf91315b117a4739c2e3a912088a3331))
- *(db)* Sea-orm migrations + all backends, no concrete driver ([#474](https://github.com/bitrouter/bitrouter/pull/474)) - ([f6a28dd](https://github.com/bitrouter/bitrouter/commit/f6a28dd78b52f1d038de2538b2a699e82d388888))
- *(docs)* Consolidate internal specs under docs/ ([#750](https://github.com/bitrouter/bitrouter/pull/750)) - ([b83775d](https://github.com/bitrouter/bitrouter/commit/b83775da9b67d0029bc6c17be76901e8effca823))
- *(mcp)* Remove OSS origin server ([#913](https://github.com/bitrouter/bitrouter/pull/913)) - ([862a398](https://github.com/bitrouter/bitrouter/commit/862a398018309f79852c1395d75e0224c5b46047))
- *(metering)* Demolish bitrouter-settlement, install apps/bitrouter/src/metering/ - ([60a2e1e](https://github.com/bitrouter/bitrouter/commit/60a2e1e40d36b9fb33ae192f3ca0ec0f5c3795cb))
- *(policy)* Make selection trajectory-aware - ([a27548c](https://github.com/bitrouter/bitrouter/commit/a27548cecbe753d962ee668ee14c26c0152b94c5))
- *(policy)* Move bitrouter-policy → apps/bitrouter/src/policy/ - ([4d94915](https://github.com/bitrouter/bitrouter/commit/4d94915a872a1e217da9382b276151e8c7a7e1da))
- *(routing)* Satisfy strict workspace clippy - ([e548910](https://github.com/bitrouter/bitrouter/commit/e548910244e989162bd048aa531c19f6e9b2976f))
- *(sdk)* [**breaking**] Move the OTLP renderer out of the SDK ([#851](https://github.com/bitrouter/bitrouter/pull/851)) - ([28fe8ef](https://github.com/bitrouter/bitrouter/commit/28fe8efd788b9070cbbc11ddddf4e59728f74a5f))
- *(sdk)* [**breaking**] Rename API protocols to spec names ([#504](https://github.com/bitrouter/bitrouter/pull/504)) - ([820ec67](https://github.com/bitrouter/bitrouter/commit/820ec675f56b7ae4b537829b4297fbee65c5274f))
- *(server-tools)* Move advisor/sub-agent into the SDK ([#576](https://github.com/bitrouter/bitrouter/pull/576)) - ([5ffe7b1](https://github.com/bitrouter/bitrouter/commit/5ffe7b13b0d808f45b82a70cc73f8450e5965114))
- *(substrate)* Drop detach/reattach + fleet machinery ([#751](https://github.com/bitrouter/bitrouter/pull/751)) - ([641d384](https://github.com/bitrouter/bitrouter/commit/641d3844be54a8b24d37958480134ad383004d10))
- *(tui)* [**breaking**] Move all drawing into bitrouter-tui ([#830](https://github.com/bitrouter/bitrouter/pull/830)) - ([afd3b5a](https://github.com/bitrouter/bitrouter/commit/afd3b5a3610754d0e8205629d9def2dda81701ff))
- *(tui)* Split state.rs into a state/ module ([#730](https://github.com/bitrouter/bitrouter/pull/730)) - ([d730e8e](https://github.com/bitrouter/bitrouter/commit/d730e8e9b1e6ad17dc452c27d6816c8dc053ee3f))
- Organize specifications and enforce admission ([#1090](https://github.com/bitrouter/bitrouter/pull/1090)) - ([40d0af6](https://github.com/bitrouter/bitrouter/commit/40d0af669ac3d9ca1a4cd5a05d2a600e383e2f6f))
- Remove the bitrouter-build helper crate ([#1077](https://github.com/bitrouter/bitrouter/pull/1077)) - ([f1ce963](https://github.com/bitrouter/bitrouter/commit/f1ce963f0d3cfb42d57bf4ec7cff2f1066a6287c))
- [**breaking**] Split the gateway and local BRO harness ([#1063](https://github.com/bitrouter/bitrouter/pull/1063)) - ([c94a158](https://github.com/bitrouter/bitrouter/commit/c94a158d3a43d8344bb6a953a613d10ce2f6e9b2))
- [**breaking**] Unify policy and service contracts ([#1055](https://github.com/bitrouter/bitrouter/pull/1055)) - ([32a61c1](https://github.com/bitrouter/bitrouter/commit/32a61c132fcb4faa1f510e3d4d734e7ef9646f2a))
- [**breaking**] Consolidate service and client boundaries ([#984](https://github.com/bitrouter/bitrouter/pull/984)) - ([beae591](https://github.com/bitrouter/bitrouter/commit/beae591bd367af9bab7b3a1d7526d815fb83060c))
- Consolidate BitRouter Cloud SDK ownership ([#846](https://github.com/bitrouter/bitrouter/pull/846)) - ([85bf264](https://github.com/bitrouter/bitrouter/commit/85bf264c27f53cec1bf5c56b7f3763475562d2da))
- Unify task-aware routing on agent_route/v1 ([#828](https://github.com/bitrouter/bitrouter/pull/828)) - ([ee4dbb2](https://github.com/bitrouter/bitrouter/commit/ee4dbb2e3930b5187828da6849af290d4e71882a))
- Remove attestation, fold plugins/ into crates/ ([#701](https://github.com/bitrouter/bitrouter/pull/701)) - ([e9896fa](https://github.com/bitrouter/bitrouter/commit/e9896fa321c29f753db3b76e4bd6d684d0307cf4))
- Relocate bitrouter-mcp crate under crates/ ([#704](https://github.com/bitrouter/bitrouter/pull/704)) - ([a01a118](https://github.com/bitrouter/bitrouter/commit/a01a1184bf7ebaf352c082897bdd1b6d0be3fd30))

### 📚 Documentation

- Correct hosted setup guidance ([#1052](https://github.com/bitrouter/bitrouter/pull/1052)) - ([53f4931](https://github.com/bitrouter/bitrouter/commit/53f4931ced1b4fe8b03df9a26c48d9800c84853e))
- Curate specs and engineering documentation ([#1013](https://github.com/bitrouter/bitrouter/pull/1013)) - ([e80d215](https://github.com/bitrouter/bitrouter/commit/e80d215abc3cd5f5a1c0cf491c15918d1116320e))
- Correct MCP spend report command ([#911](https://github.com/bitrouter/bitrouter/pull/911)) - ([9b5e581](https://github.com/bitrouter/bitrouter/commit/9b5e581dbb95f0cd3b888303433d722b87f0bc01))
- Sync status and launch docs ([#840](https://github.com/bitrouter/bitrouter/pull/840)) - ([5775cbc](https://github.com/bitrouter/bitrouter/commit/5775cbc0eea6ec4501fe7462ce4b44299b9cf3cb))
- Harden Harbor EC2 network preflight ([#838](https://github.com/bitrouter/bitrouter/pull/838)) - ([9e05f3b](https://github.com/bitrouter/bitrouter/commit/9e05f3ba21fd2f802cdb96764ce0a188ce69b298))
- Align docs with current CLI surfaces ([#802](https://github.com/bitrouter/bitrouter/pull/802)) - ([109f3ec](https://github.com/bitrouter/bitrouter/commit/109f3ece91cde14d0a248ec2141355014a63c36b))
- Correct routing surface docs ([#741](https://github.com/bitrouter/bitrouter/pull/741)) - ([735b316](https://github.com/bitrouter/bitrouter/commit/735b3162dd29264ced65d2e655fa4b47d68f188f))
- Align docs with current CLI ([#637](https://github.com/bitrouter/bitrouter/pull/637)) - ([29a693d](https://github.com/bitrouter/bitrouter/commit/29a693d9e97913b516449f9cfe11908d35c6af82))
- Post-OSS-cut cleanup of SDK doc + release-plz + e2e comments - ([15afe2f](https://github.com/bitrouter/bitrouter/commit/15afe2fa252126cf360c86a9ceacd73aab4d5dc8))
- Align guides with current gateway behavior ([#1135](https://github.com/bitrouter/bitrouter/pull/1135)) - ([3c1bdc5](https://github.com/bitrouter/bitrouter/commit/3c1bdc5e91e143163a62dd721d71216c33aeb0bc))

### ⚡ Performance

- *(trajectory)* Bound prefix lookup cardinality - ([af531e1](https://github.com/bitrouter/bitrouter/commit/af531e188ef6954f623d950699962a3d086f9668))
- *(trajectory)* Bound prefix correlation - ([ae6baac](https://github.com/bitrouter/bitrouter/commit/ae6baaca9785c33cd50de3252127796649b9ae23))
- Batch SQLite writes on the streaming path ([#1081](https://github.com/bitrouter/bitrouter/pull/1081)) - ([f4e30a8](https://github.com/bitrouter/bitrouter/commit/f4e30a8d3926b3bbac8171d869db78b7335290c2))
- Reuse bounded immutable control views ([#1056](https://github.com/bitrouter/bitrouter/pull/1056)) - ([5ba47d5](https://github.com/bitrouter/bitrouter/commit/5ba47d51dec8567bdaa9f36546cb65d1a35ca99d))

### 🎨 Styling

- Collapse nested if-let into let-chains (clippy collapsible_if) - ([6b53fbe](https://github.com/bitrouter/bitrouter/commit/6b53fbe66f055479d1ac7aeded4646ceb127e9d5))

### 🧪 Testing

- *(app)* Add end-to-end integration tests - ([7d92480](https://github.com/bitrouter/bitrouter/commit/7d92480529a98abf77472f3204af480d6daac44c))
- *(apps)* Perms, concurrency, malformed input, bad yaml - ([c00176d](https://github.com/bitrouter/bitrouter/commit/c00176d4f79c1fe0e6e2ff55f81d67cba63a164c))
- *(apps)* Integration tests for daemon control surface - ([1072a5f](https://github.com/bitrouter/bitrouter/commit/1072a5f350115c21701edb8aa523622000ca32c0))
- *(bro)* Stabilize fixtures and DAG waits - ([6e4a6c6](https://github.com/bitrouter/bitrouter/commit/6e4a6c65f0ac8b32177a7c3158d1a08f39779ed6))
- *(bro)* Preserve PTY stdin across shells - ([27f6f7a](https://github.com/bitrouter/bitrouter/commit/27f6f7a4c35e4c55071065c7aa72686301b10fcd))
- *(bro)* Retain fixtures when assertions unwind - ([5492d79](https://github.com/bitrouter/bitrouter/commit/5492d79f8e6a3f0c7e26752b3dabfdc34c920a5f))
- *(bro)* Use portable goal evidence fixtures - ([0985d76](https://github.com/bitrouter/bitrouter/commit/0985d76cfde33add0287bb3beb2fad19967d4359))
- *(bro)* Migrate native evolution session scenarios - ([78d2ea8](https://github.com/bitrouter/bitrouter/commit/78d2ea88dcc8f8f9ca9b3f0de158cb2b4f68d948))
- *(e2e)* Add e2e_metering_drives_policy_spend_cap - ([40ab5eb](https://github.com/bitrouter/bitrouter/commit/40ab5ebbbac0be358944cd4680ea7ded74376a90))
- *(full_stack)* Address reviewer P2 nits — tighten + lift budgets - ([f10a880](https://github.com/bitrouter/bitrouter/commit/f10a8809d5c120df58a5e0dc056b11345f39cbec))
- *(full_stack)* Exercise every plugin + business module in one stack - ([4c8dcfb](https://github.com/bitrouter/bitrouter/commit/4c8dcfba1b1d188f5157212535e155099b2bbb09))
- *(routing)* Fingerprint parity through the Chat Completions wire - ([6167b01](https://github.com/bitrouter/bitrouter/commit/6167b01e8200872e8816cbf17ab626a8d9a030d2))
- *(trajectory)* Prove progress control - ([2cf82f1](https://github.com/bitrouter/bitrouter/commit/2cf82f1f8e82453138c61d34c25bad5d3c72bdda))
- Add cross-client streaming behavior gate ([#1073](https://github.com/bitrouter/bitrouter/pull/1073)) - ([e06828f](https://github.com/bitrouter/bitrouter/commit/e06828fe010201954453226ca1e6556672978cff))
- Remove Python files and use Rust fixtures ([#979](https://github.com/bitrouter/bitrouter/pull/979)) - ([9b9a176](https://github.com/bitrouter/bitrouter/commit/9b9a176288896809040a6fce11c92d146a4f5909))

### ⚙️ Miscellaneous Tasks

- *(registry)* Refresh catalog and repair identities ([#1044](https://github.com/bitrouter/bitrouter/pull/1044)) - ([315010e](https://github.com/bitrouter/bitrouter/commit/315010e20a9695e80dd2098d7f722c7db730e829))
- Review registry identity repairs ([#1089](https://github.com/bitrouter/bitrouter/pull/1089)) - ([d60e2b3](https://github.com/bitrouter/bitrouter/commit/d60e2b3f15ea3c0ef564be5b7f62e4863eee51c1))
- Restore bounded tests from shared artifacts ([#1011](https://github.com/bitrouter/bitrouter/pull/1011)) - ([5263d1c](https://github.com/bitrouter/bitrouter/commit/5263d1c28f7cf0c1087f328835e06a2bf62c60ad))
- Fix failures found in shared-artifact tests - ([8c7c488](https://github.com/bitrouter/bitrouter/commit/8c7c4887e90525f393daaa5856b7998e56a6f4f3))
- Reuse test artifacts and narrow PR coverage - ([143b6bf](https://github.com/bitrouter/bitrouter/commit/143b6bfe2c330fd5df6c8f19b5f8c83400f9cd7a))
- Sync registry catalog ([#1000](https://github.com/bitrouter/bitrouter/pull/1000)) - ([66cd3b8](https://github.com/bitrouter/bitrouter/commit/66cd3b8d7aa33aa9828b4de3dbe9a7fbf454dbd7))
- Sync registry catalog ([#998](https://github.com/bitrouter/bitrouter/pull/998)) - ([b0e96ae](https://github.com/bitrouter/bitrouter/commit/b0e96ae552f83eadba4348c0f69b26d799e3ee60))
- Sync registry catalog ([#991](https://github.com/bitrouter/bitrouter/pull/991)) - ([a1dc3a5](https://github.com/bitrouter/bitrouter/commit/a1dc3a5beaf73c0fd90dbd5d47aa339c5aa524c3))
- Sync registry catalog ([#988](https://github.com/bitrouter/bitrouter/pull/988)) - ([47f67ea](https://github.com/bitrouter/bitrouter/commit/47f67eacf806c7e553d622159396debf49d459ad))
- Sync registry catalog ([#985](https://github.com/bitrouter/bitrouter/pull/985)) - ([6ecdce9](https://github.com/bitrouter/bitrouter/commit/6ecdce9849f913092d3eeed050be536b85223010))
- Sync registry catalog ([#983](https://github.com/bitrouter/bitrouter/pull/983)) - ([54c822a](https://github.com/bitrouter/bitrouter/commit/54c822a34d4dbfd75d484ca35e108b497048efef))
- Sync registry catalog ([#982](https://github.com/bitrouter/bitrouter/pull/982)) - ([eafa838](https://github.com/bitrouter/bitrouter/commit/eafa838383dcdfa3bd79a74a5be3d3c87c056d72))
- Sync registry catalog ([#980](https://github.com/bitrouter/bitrouter/pull/980)) - ([2fd95b1](https://github.com/bitrouter/bitrouter/commit/2fd95b16aa69977d9c4d9bcf581519b505c332fb))
- Sync registry catalog ([#972](https://github.com/bitrouter/bitrouter/pull/972)) - ([88c299e](https://github.com/bitrouter/bitrouter/commit/88c299e6c2217f34e481740b2ed8adf16d982203))
- Sync registry catalog ([#954](https://github.com/bitrouter/bitrouter/pull/954)) - ([93a4d67](https://github.com/bitrouter/bitrouter/commit/93a4d676ec928a935b79f5ed6201b7f8d26a36b7))
- Sync registry catalog ([#950](https://github.com/bitrouter/bitrouter/pull/950)) - ([d93ed73](https://github.com/bitrouter/bitrouter/commit/d93ed73be2411992cc44e3234b6e7b11df1effb2))
- Sync registry catalog ([#944](https://github.com/bitrouter/bitrouter/pull/944)) - ([7a8643c](https://github.com/bitrouter/bitrouter/commit/7a8643cde84a49f582d51c281179cef6f0ac01c4))
- Sync registry catalog ([#943](https://github.com/bitrouter/bitrouter/pull/943)) - ([d7abbb4](https://github.com/bitrouter/bitrouter/commit/d7abbb42a536fcb1a00210cc20ebb67aa455c8bd))
- Sync registry catalog ([#937](https://github.com/bitrouter/bitrouter/pull/937)) - ([27574c5](https://github.com/bitrouter/bitrouter/commit/27574c5fea312035cacea5ad2db6a5081bc007ec))
- Sync registry catalog ([#929](https://github.com/bitrouter/bitrouter/pull/929)) - ([cea232d](https://github.com/bitrouter/bitrouter/commit/cea232dc73b3f676f06f2e9800d59642633cc352))
- Sync registry catalog ([#920](https://github.com/bitrouter/bitrouter/pull/920)) - ([9dabc10](https://github.com/bitrouter/bitrouter/commit/9dabc10e6d414db9698ee3a7561ead9482bfc1e9))
- Sync registry catalog ([#915](https://github.com/bitrouter/bitrouter/pull/915)) - ([1521a60](https://github.com/bitrouter/bitrouter/commit/1521a6063afc79ef8ca534f6dec82936ac943196))
- Sync registry catalog ([#914](https://github.com/bitrouter/bitrouter/pull/914)) - ([f1f29db](https://github.com/bitrouter/bitrouter/commit/f1f29db0d78bcd20669558f304c30a28e1c34a80))
- Merge latest main - ([aa10285](https://github.com/bitrouter/bitrouter/commit/aa1028591bceadbd7f57e6627e8a4dcd3b1bb3c1))
- Refresh Rust dependencies and MSRV ([#699](https://github.com/bitrouter/bitrouter/pull/699)) - ([f7ad755](https://github.com/bitrouter/bitrouter/commit/f7ad75509b5a7195f279f93dbcad0e66c52e0a60))
- Migrate registry into OSS dist ([#636](https://github.com/bitrouter/bitrouter/pull/636)) - ([afdb4b7](https://github.com/bitrouter/bitrouter/commit/afdb4b7f68723456efa804e1d2760ed103a59a84))
- Drop internal refs + comprehensive rustdoc for the SDK - ([0fa1c42](https://github.com/bitrouter/bitrouter/commit/0fa1c426dd704ff43736deecd808349513d53fcb))
- Scaffold v1 workspace, crates, plugins, apps - ([7b84dc0](https://github.com/bitrouter/bitrouter/commit/7b84dc0dd42ae8f3ad3fe775a5191641fbfbad60))

### Hardening

- Regex size limit, body limit, wire auto_discover - ([3a4d292](https://github.com/bitrouter/bitrouter/commit/3a4d2926288ac9ed4c22e1e2bc4ea4325b4b0bbb))


### Added

- With tenancy enabled, tenant-managed upstream requests may reach only public
  addresses, checked when the connection is made. Every DNS answer must be
  public, IP literals are checked before sending, and redirects and
  environment proxies are not used. The operator's own provider and account
  `api_base`s, `tenancy.resource_origins` and `tenancy.secret_env` origins stay
  reachable on their configured origin. Hosts listed in the new `tenancy.egress_private_hosts` are reachable
  on any port, for example an on-premises inference server. Local mode is
  unchanged.

### Changed

- Caller-addressed Executions now use `executions/1.0.0-beta.4`. The
  gateway can present Chat Completions, Responses and Messages in the
  caller's protocol while preserving the pinned upstream's identity and
  metering. The first PUT checks the request against its selected targets
  before claiming the ID. Publishers and callers can restrict conversion to
  the same protocol or a directed allowlist.
- Executions streams carry classified terminal failures. Receipts record
  upstream and presentation outcomes independently. Original source bytes
  are available to explicitly authorized, opted-in submitters. Upgrade the
  SDK and gateway together and drain open beta.3 streams before switching.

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
