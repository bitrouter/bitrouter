# Contributing to BitRouter

Thanks for your interest in contributing to BitRouter.

This guide covers how to report bugs, request features, submit pull requests, and update the provider registry under [`registry/providers`](registry/providers).

## Before You Start

- Read the project introduction in [`README.md`](README.md)
- Read the workspace architecture guide in [workspace architecture](docs/development/architecture.md)
- Check existing issues and pull requests before opening a new one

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

Public providers are defined under [`registry/providers`](registry/providers)
and published as Registry v1 artifacts under `dist/registry/v1/`. BitRouter loads
the source-bound registry with a cache and bundled offline baseline. The built-in
hosted provider supplies local zero-config authentication defaults. Provider
records declare concrete endpoints, authentication, native offers and verified
interfaces. Follow the [registry contributor guide](registry/README.md) and
[Registry v1 contract](docs/specs/registry-v1/README.md).

### Updating an existing provider

1. Edit the matching YAML file under [`registry/providers/`](registry/providers) (for example, `openai.yaml` or `anthropic.yaml`).
2. Update the relevant endpoint, authentication, offer, interface or tariff fields. Preserve native offer identity and change canonical bindings only with verified correspondence.
3. Regenerate and verify the generated registry artifacts: `cargo run -p dist-helper -- registry build && cargo run -p dist-helper -- check`.
4. Update product docs if public provider support or onboarding changes. The docs site maintains its own supported-model catalog; follow the [documentation rules](AGENTS.md#documentation).

The README's model-catalog chart also regenerates from the committed `dist/registry` — the `Registry Chart` workflow renders it on every push to `main` that touches the catalog and pushes the SVGs to the orphan `charts` branch, so there is nothing to update by hand. To preview it locally, run `cargo run -p dist-helper -- chart` and open `dist/charts/registry-by-lab.svg` (that directory is build output, not committed).

### Adding a new provider

For an already-supported public generation wire (Chat Completions, Responses or Messages):

1. Add a provider definition under [`registry/providers/`](registry/providers) as `<id>.yaml`, with `name` matching the stem.
2. `bearer` / `header` auth needs no Rust. Registry URLs must be concrete and cannot contain environment templates. Put deployment-specific endpoint overrides in local `bitrouter.yaml` instead.
3. Configure explicit `auto_sync.feeds` according to the registry guide. Prefer a verified provider model-list feed; the reviewed `models_dev` fallback imports staging offers with empty interfaces and cannot establish tariff authority. Regenerate and validate the artifacts after reviewing the complete sync proposal.
4. For stateful auth (OAuth, token-exchange), add an `AuthApplier` in `apps/bitrouter/src/gateway/providers/` keyed by the `auth.handler` name and register it in `apps/bitrouter/src/assemble.rs::build_auth_appliers` (see `copilot`).
5. Add or update tests, and update user-facing docs + the `/bitrouter` skill when the provider list or env vars change.

An additional wire or transport requires a gateway implementation change.
Protocol adapters and executor registration are private application interfaces;
the public embedding API registers request checks. See
[workspace architecture](docs/development/architecture.md#add-a-provider-whose-wire-isnt-httpjsonsse)
for ownership.

## Questions and Discussion

If you want feedback before implementing a larger change, open an issue or join the community on [Discord](https://discord.gg/G3zVrZDa5C).
