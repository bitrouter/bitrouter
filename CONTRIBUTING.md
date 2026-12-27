# Contributing to BitRouter

Thanks for your interest in contributing to BitRouter.

This guide covers how to report bugs, request features, submit pull requests, and update the provider registry under [`registry/providers`](registry/providers).

## Before every commit

Read the [repository rules](specs/repository/README.md), review the staged diff against them and run `bun run test:repository`. PRs that change `specs/` receive the `spec-change` label. Agents must obtain [explicit human authorization to merge](AGENTS.md#before-merging-a-spec-pr).

## Before You Start

- Read the project introduction in [`README.md`](README.md)
- Read the workspace architecture guide in [workspace architecture](DEVELOPMENT.md)
- Check existing issues and pull requests before opening a new one

Keep the crates.io package list small. Publishing application internals adds
release work and a public Rust API we must support. Use modules for organization
and features for optional dependencies. Mark private helpers and fixtures
`publish = false` to keep them outside the publication inventory. Before adding
a publishable crate or making a private one public, request an
exception under the [package policy](specs/repository/README.md#cargo-packages).
A feature PR cannot grant its own exception.

## Reporting Bugs

Please use the bug report issue template so the title starts with `[BUG]`.

Include:

- a clear summary of the problem
- steps to reproduce it
- the expected behavior
- the actual behavior
- your environment details (OS, Rust version, provider/config context when relevant)
- logs, request payloads, or screenshots if they help explain the problem

If the bug is related to configuration or routing, include a minimal redacted `bitrouter.yaml` example when possible.

## Requesting Features

Please use the feature request issue template so the title starts with `[FEATURE]`.

Describe:

- the use case you are trying to solve
- why the current behavior is insufficient
- the expected UX or API shape
- any provider-specific constraints or compatibility requirements

For larger changes, opening an issue before writing code is the fastest way to align on approach.

## Submitting Pull Requests

1. Fork the repository and create a focused branch.
2. Keep the change scoped to a single bug fix, feature, or documentation improvement.
3. Add or update tests when behavior changes.
4. Update docs when user-facing behavior, config, or provider support changes.
5. Run the required validation commands locally before opening the PR:
   - `cargo fmt --all -- --check`
   - `cargo clippy --workspace --all-targets --all-features -- -D warnings`
   - `cargo test --workspace --all-features`
6. Open a pull request with a clear summary and note any follow-up work.

The workspace MSRV is **Rust 1.93**; the `msrv` CI job pins that exact toolchain. Don't rely on a feature stabilised after it.

## Review Guidelines

We prefer contributions that are:

- small and easy to review
- consistent with existing naming and crate boundaries
- validated with the existing Rust tooling
- accompanied by docs updates when public behavior changes

## Updating Provider Support

See the [registry specification](specs/protocol/registry/README.md) for feeds, identity reconciliation and publication.

Public providers are defined under [`registry/providers`](registry/providers)
and published at `dist/registry/v1/registry.json`. See the
[provider synchronization guide](specs/protocol/registry/synchronization.md)
for automatic feed checks and manual catalog updates. BitRouter loads
the source-bound registry with a cache and bundled offline baseline. Provider
records declare concrete endpoints, authentication, native offers and verified
interfaces. Follow the [Registry v1 contract](specs/protocol/registry/README.md).

### Updating an existing provider

1. Edit the matching YAML file under [`registry/providers/`](registry/providers) (for example, `openai.yaml` or `anthropic.yaml`).
2. Update the relevant endpoint, authentication, offer, interface or tariff fields. Preserve native offer identity and change canonical bindings only with verified correspondence.
3. Regenerate and verify the generated registry artifacts: `cargo run -p dist-helper -- registry build && cargo run -p dist-helper -- check`.
4. Update the shipped [provider guidance](skills/bitrouter/references/providers.md) if onboarding or configuration changes. Downstream publishers can read the catalog from the release.

The README's model-catalog chart also regenerates from the committed `dist/registry` — the `Registry Chart` workflow renders it on every push to `main` that touches the catalog and pushes the SVGs to the orphan `charts` branch, so there is nothing to update by hand. To preview it locally, run `cargo run -p dist-helper -- chart` and open `dist/charts/registry-by-lab.svg` (that directory is build output, not committed).

### Adding a new provider

For an already-supported public generation wire (Chat Completions, Responses or Messages):

1. Add a provider definition under [`registry/providers/`](registry/providers) as `<id>.yaml`, with `name` matching the stem.
2. `bearer` / `header` auth needs no Rust. Registry URLs must be concrete and cannot contain environment templates. Put deployment-specific endpoint overrides in local `bitrouter.yaml` instead.
3. Configure explicit `auto_sync.feeds` according to the registry contract. Prefer a verified provider model-list feed; the reviewed `models_dev` fallback imports staging offers with empty interfaces and cannot establish tariff authority. If models.dev lists the provider, map its name in `identity_source.providers` in `registry/registry.yaml` so sync can name its models. Supply `manual` references for gaps or manual-only providers. Follow the [sync procedure](specs/protocol/registry/synchronization.md) to validate any automatic imports and review manual changes.
4. For stateful auth (OAuth, token-exchange), implement an application `AuthApplier` under `apps/bitrouter/src/gateway/providers/` keyed by `auth.handler` and register it in `apps/bitrouter/src/assemble.rs::build_auth_appliers` (see `copilot`). This is an internal gateway change.
5. Add or update tests, and update the relevant local specs and shipped `/bitrouter` skill when the provider list or env vars change.

An additional wire or transport requires a gateway implementation change.
Gateway adapter registration and executor assembly are private application
interfaces; the public embedding API registers request checks. The
[public protocol conversion](crates/bitrouter-ai/README.md#embedded-conversion) can be reused
independently without registering a new gateway wire. See
[workspace architecture](DEVELOPMENT.md) for ownership.

## Questions and Discussion

If you want feedback before implementing a larger change, open an issue or join the community on [Discord](https://discord.gg/G3zVrZDa5C).
