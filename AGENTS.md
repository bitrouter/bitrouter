# BitRouter Development Guidelines

## Before every commit

Read [the repository rules](specs/repository/README.md), review the staged diff against them and run `bun run test:repository`. See [DEVELOPMENT.md](DEVELOPMENT.md) for the architecture.

## Keep the crates.io package list small

**Do not add a crates.io package or enable publication of a private package.**
BitRouter is application-first. Each published package adds release work and
commits us to downstream compatibility. Prefer an application module or a
feature in the owning package. Private helpers and test fixtures with
`publish = false` stay outside this inventory and still run in CI.

Never expand the inventory, relax its tests or bypass the check to finish a task.
If a public package is essential, explain why existing owners cannot serve
the consumer and follow the [exception process](specs/repository/README.md#cargo-packages).
An implementation request alone does not authorize changing this rule.

## Before merging a spec PR

Check the PR diff for files added, edited, deleted or moved into, within or out of `specs/`. **An agent may merge such a PR, enable auto-merge or queue it for merging only when a human user explicitly authorizes merging that PR.** Without that authorization, leave it open. Apply this rule even if the `spec-change` label is missing or CI has passed. Permission to implement changes or open the PR covers those actions only.

## Guidelines

1. **NEVER** use `#[allow(xxx)]` to bypass checks.
2. **NEVER** re-export components in a public mod. If you already have a public mod: `pub mod a;`, you never re-export components inside it: `pub use a::A; // Don't do this`.
3. **NEVER** use `.unwrap`, `.expect` or `panic!` to make the Rust program panic.
4. **NEVER** over-design types, functions and methods that is never used in the feature or fix you are working on. We don't allow dead code.
5. **Registry data changes do not require TDD.** For changes confined to `registry/`, do not add model- or provider-specific Rust tests that freeze catalog entries or counts. Validate the data with `cargo run -p dist-helper -- registry validate`, `cargo run -p dist-helper -- registry build`, and `cargo run -p dist-helper -- check` instead.
6. Keep executable source and test fixtures free of Python files and Python interpreter requirements. Use Cargo-built Rust fixtures for protocol and process tests. Historical evidence and Python client examples may retain their original language.

## Agent Skill

The `/bitrouter` Agent Skill lives in `skills/bitrouter/` and is the source of
truth for how agents drive BitRouter. It documents facts that drift easily —
the listen port (`127.0.0.1:4356`), env var names (`GEMINI_API_KEY`, not
`GOOGLE_API_KEY`; `OPENCODE_ZEN_API_KEY` shared by Zen and Go), the
`provider/model` slash form, and which CLI subcommands exist.

1. **ALWAYS** update `skills/bitrouter/` in the same change when you alter a CLI
   flag, listen port, env var, default config, or harness wiring step. The skill
   must not describe a CLI that no longer matches `apps/bitrouter`.
2. Keep `skills/bitrouter/SKILL.md` under ~200 lines; deep detail goes in
   `skills/bitrouter/references/`.
3. The same lockstep rule covers the **agent-plugin manifests** at
   `.claude-plugin/`, `.codex-plugin/`, and `.agents/plugins/marketplace.json`:
   they distribute the BitRouter skill and must never reference a CLI surface
   that doesn't exist. The OSS plugin does not register an origin MCP server.
4. Only **shippable** skills live in `skills/` — that directory is served
   verbatim by the skills install rails (`npx skills add` and both plugin
   manifests). Acquisition belongs to `npx skills`; Responses agents inspect and
   write local skill directories only through explicitly granted workspace
   tools, without an installation index, Git downloader, or version store. Never put
   contributor-only tooling
   there. Never name any file under `skills/bitrouter/references/` `SKILL.md`
   — Codex's recursive skill scan would load it as a second skill.

## Documentation

This repository is the source of truth for OSS behavior. Update the owning [specification](specs/README.md), implementation, verification, user guides in `docs/` and shipped skill in the same change when their contracts change. Follow the [admission rules](specs/repository/README.md). User guides are plain Markdown read on GitHub; do not introduce MDX or a hosted documentation renderer.

`website/` owns the BitRouter Labs website, not a commercial product portal.
Keep it static, text-first and English-only, using Astro and CSS without React,
Fumadocs, analytics, account flows, inference calls or documentation MCP.
SpareInference is the separate commercial product. Preserve `llms.txt`.
GitHub Pages hosts the site; legacy URL redirects are intentionally retired.
Do not add `_redirects`, `_headers` or client-side redirect shims. Do not republish commercial pricing or
legal terms as Labs policies. Run `bun run test:website` after website changes;
inspect desktop/mobile rendering for layout changes. Builds default to noindex.
The Pages workflow builds website changes on `main`, but deployment stays off
until an operator explicitly approves first publication and sets
`PAGES_DEPLOY_ENABLED=true`. Manual workflow runs do not bypass that gate.
Enabling Pages, the first deployment and domain/DNS changes require separate
approval; never enable them as a side effect of editing deployment code.

For registry changes, edit the inputs in `registry/`, run `cargo run -p dist-helper -- registry build`, commit the generated catalog, and verify it with `cargo run -p dist-helper -- check`. Record release-facing changes in the changelog.

## Contributing

1. **ALWAYS** use the **conventional** git commit message format. Keep the title under 60 characters. The message body and footer can be any length.
2. **ALWAYS** use the format of **conventional** git commit message's header part for your PR title. We validate this.

## Run Checks Before Submitting Code

Run these checks before submitting to users if you modified source code:

1. `cargo nextest run --all-features` or `cargo test --all-features` if `cargo-nextest` is absent: Ensure all unit tests, integration tests and doc tests pass.
2. `cargo clippy --all-features`: Ensure you are following Rust's best practices. Direct auto-fix, if applicable: run `cargo clippy --all-features --fix` at a clean git workspace.
3. `cargo fmt -- --check`: Ensure the source code is correctly formatted. Direct auto-fix: run `cargo fmt`
