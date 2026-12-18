# Repository rules

Before **every commit**, read these rules, review the staged diff and run `bun run test:repository`. The command checks the Git index, so stage new files and fixes before running it.

The same rules run in the independent `repository-hygiene` job. Tracked files must respect the repository's versioned `.gitignore` patterns. Executable sources and fixtures use the project's supported runtimes and exclude standalone Python files. When a PR edits these rules, CI runs the base revision's package, layout, admission and publication regressions against the candidate checker before testing the full candidate tree, including its release workflows.

## Cargo packages

**Do not add a crates.io package.** BitRouter ships one gateway and orchestration application.
Keeping the published Rust API small lets application internals evolve
without new downstream compatibility, release and migration obligations.

Use a module in the [owning package](../../DEVELOPMENT.md) for organization
and a Cargo feature for optional dependencies. Keep shared types and optional
conversion in `bitrouter-ai`, HTTP clients in `bitrouter-sdk`, and command
parsing and execution in the application that owns the CLI.

The [inventory](cargo-packages.json) identifies crates.io packages by exact
manifest path and Cargo name. The [check](cargo-packages.ts) examines every
tracked Cargo manifest, including excluded directories and independent workspaces.
The root workspace stays virtual. A versioned package allows crates.io by
default. A package with neither a version nor a publication setting is private. Set
[`publish = false`](https://doc.rust-lang.org/cargo/reference/manifest.html#the-publish-field)
on private helpers and test fixtures. A registry list that excludes
`crates-io` is also outside the inventory. Workspace publication settings apply
only to packages that opt into inheritance. Unresolved settings never exempt
a package. Private tools still participate in their normal build and test jobs.

Enabling publication of a private package requires the same approval as
introducing a new public package. A removal does not authorize a replacement.
Remove the entry when deleting a public package or disabling its publication.
An older inventory entry for a private helper grants no permission to publish it.

Treat this as a standing architecture decision. Never expand the inventory
or weaken the check to unblock a feature. An exception needs explicit human
maintainer approval in a separate policy PR. Identify the consumer, explain
why an existing module or feature cannot meet its needs, and document who
will maintain compatibility, tests and releases. Merge that decision before
introducing or enabling the publication. Both the base and candidate
inventories must allow the exact path and name of a new crates.io package.

## Documentation roles

Keep the project introduction, contributor and agent instructions, changelog and short [architecture map](../../DEVELOPMENT.md) at the root. Tool-specific instruction aliases must point to the agent instructions. Cargo package readmes and distributed Agent Skills with their reference material belong with their consumers. Public API dependency lists are machine inputs. Put development plans, logs and historical UX proposals in their issue or PR.

[`docs/`](../../docs/README.md) owns user-facing OSS guides, written in plain
Markdown for reading on GitHub. Every guide must be reachable from its README
and its local links must resolve. It does not replace normative specifications
or distributed Agent Skills. `website/` owns the static BitRouter Labs site;
authored research articles belong in `website/src/content/notes/` and static
machine-readable text may live in `website/public/`. Do not use either directory
to store development plans or logs. The website links to GitHub guides instead
of rendering or copying them. Commercial product documentation belongs to
SpareInference, not the Labs site.

## Documentation authority

This repository is the source of truth for OSS protocols, behavior, configuration, CLI and releases. A contributor must be able to understand a contract, reproduce its checks, build and release from this checkout using its declared tools and upstream dependencies. Change the owning spec, schema, CLI help, implementation, tests, user guide or shipped skill here as appropriate. User guides on `main` describe that revision; use a release tag's guides when operating a released binary. OSS builds and releases must not depend on website builds, deployments, secrets or notifications.

Use local evidence for OSS requirements and primary sources for third-party standards or research. The [former publication identifiers](publication.json) remain guarded against dependencies on a separate checkout or its credentials. The Labs website may publish its own origin in metadata and output links, but must not fetch itself as a source. The project README may link to its public homepage for discovery. Provider catalogs may record a display URL, legal URL or historical source as passive metadata. A feed, schema, fixture or asset fetched from the site is an input and must use an upstream source instead.

The [specification index](../README.md) has three collections. Give each independently maintained protocol or behavior one project directory and README. Treat repository governance as one project. Keep supporting Markdown, schemas, examples, images and TS tests inside the owning project. Link supporting material from the project entry, directly or through other project pages. Keep test-only fixtures with their tests. Display assets at the root need an actual root README reference.

Each project entry declares a stable `Project ID` and a `Coverage` line. Link the actual verification source there. A migrated project with deferred automation names the scenario and expected observation after `Coverage: TODO`. The initial migration may defer existing gaps. New projects and already verified projects must supply executable evidence. Keep the ID when moving a project. Each protocol declares its version and stability at the owning document. A project can own more than one versioned interface. Changes to generated schema, examples, consumers and compatibility cases belong in the same change.

## Admission and review

For every addition, revision, move or retirement under `specs/`, the PR describes the consumer, the observable obligation and why it belongs in this project. A new project must explain why an existing one cannot own it. For a semantic update, describe old and new outcomes, errors, defaults, both directions of compatibility and migration or rollback. Identify editorial changes explicitly. For retirement or a reduction in coverage, identify remaining consumers, the replacement or end of support, and the evidence a reviewer can use. A stable contract needed by a supported consumer stays available. Keep approved proposals distinguishable from shipped behavior.

CI checks the candidate tree and summarizes changes from the base, including removed projects and verification. The automation App adds `spec-change` while the PR diff touches `specs/` and removes it if the spec changes are reverted. Before merging, an agent must obtain [explicit authorization from a human user](../../AGENTS.md#before-merging-a-spec-pr).

Workspace release versions are independent from contract versions. When preparing a release, update the workspace requirements, plugin manifests, SDK consumer lockfiles, version-pinned examples and changelog together. Regenerate the configuration schema with `cargo run --locked -p dist-helper -- generate-schema`.

Release PR generation synchronizes the configuration schema and the independent SDK consumer lockfile on the release branch. Any output changing must be committed, even if the others are unchanged. These unpublished fixtures use path-only dependencies on workspace crates; their committed lockfiles pin the resolved versions, without a second manifest constraint that would reject a version bump. Refresh path dependency versions with `cargo update --manifest-path <consumer>/Cargo.toml --workspace`, retaining unrelated registry dependency versions.

Release-plz creates the GitHub release as a draft and derives its prerelease status from SemVer. Only the tag-triggered release workflow publishes that draft, after verifying and uploading the planned public assets; a failed build must not expose an empty published release. This gate does not defer crates.io publication, which remains owned by release-plz.

Use [the product CI workflow](../../.github/workflows/ci.yml) for deterministic checks. The [release PR suite](../../.github/workflows/behavior-live.yml) owns packaging and live upstream tests. Keep the repository check independent of product builds and credentials.

The required release packaging job first tests the independent SDK consumer and the native CLI executable with `--locked`. An out-of-date nested lockfile fails the release PR before merge, even when ordinary product build jobs are skipped; checks must not regenerate that lockfile to hide a mismatch.

[Distribution acceptance](../../.github/workflows/distribution-acceptance.yml) also checks all targets of the independent SDK consumer with its committed lockfile and a separate target directory.

PRs into `main` must be up to date and pass the checks selected for the candidate. The branch rules require repository hygiene, the product CI aggregate, the release package, build and live jobs, CodeQL, and PR metadata checks. Release jobs run on the automation app's release PRs. The Actions event policy permits `pull_request_target` only for the [title and label workflow](../../.github/workflows/pr.yml), which runs trusted code from the default branch.

Release PRs must pass strict Cargo checks for every supported gateway distribution profile, checking the production binary and all targets separately. On ordinary PRs, Rust source and package manifest changes select their owning workspace crates for parallel all-target checks with default features disabled. Changes to the root Cargo manifest, lockfile, toolchain or Cargo configuration select all members, as does a Rust path with no identifiable owner. Both lanes treat compiler warnings as errors. Documentation and catalog data alone skip the strict Cargo jobs. Existing gateway dependency and link checks cover changes to the gateway and its local dependency graph.

Release packaging and standalone source archive checks must fail if Cargo exits unsuccessfully or emits a warning, including a yanked dependency warning.

Project ID: `repository`

Coverage: [Cargo package boundaries](cargo-packages.test.ts), [layout rules](layout.test.ts), [change classification](admission.test.ts), [documentation independence](publication.test.ts) and [release gates](release.test.ts).
