# Repository rules

Before **every commit**, read these rules, review the staged diff and run `bun run test:repository`. The command checks the Git index, so stage new files and fixes before running it.

The same rules run in the independent `repository-hygiene` job. Tracked files must respect the repository's versioned `.gitignore` patterns. Executable sources and fixtures use the project's supported runtimes and exclude standalone Python files. CI reruns the base revision's rules when a PR edits the rules themselves.

## Documentation roles

Keep the project introduction, contributor and agent instructions, changelog and short [architecture map](../../DEVELOPMENT.md) at the root. Tool-specific instruction aliases must point to the agent instructions. Cargo package readmes and distributed Agent Skills with their reference material belong with their consumers. Public API dependency lists are machine inputs. Put development plans, logs and historical UX proposals in their issue or PR. Downstream publishers own long-form operator manuals and research reports.

## Documentation authority

This repository is the source of truth for OSS protocols, behavior, configuration, CLI and releases. A contributor must be able to understand a contract, reproduce its checks, build and release from this checkout using its declared tools and upstream dependencies. Change the owning spec, schema, CLI help, implementation, tests or shipped skill here as appropriate. The documentation site reads published OSS revisions and prepares its own updates. An OSS change can land independently of a site PR, deployment, secret or notification.

Use local evidence for OSS requirements and primary sources for third-party standards or research. The [downstream publication](publication.json) is a reader of those sources. Keep its checkout, raw files, web pages and credentials out of instructions, dependencies, automation and build inputs. The project README may link to its public homepage for discovery. Provider catalogs may record a display URL, legal URL or historical source as passive metadata. A feed, schema, fixture or asset fetched from the site is an input and must use an upstream source instead.

The [specification index](../README.md) has three collections. Give each independently maintained protocol or behavior one project directory and README. Treat repository governance as one project. Keep supporting Markdown, schemas, examples, images and TS tests inside the owning project. Link supporting material from the project entry, directly or through other project pages. Keep test-only fixtures with their tests. Display assets at the root need an actual root README reference.

Each project entry declares a stable `Project ID` and a `Coverage` line. Link the actual verification source there. A migrated project with deferred automation names the scenario and expected observation after `Coverage: TODO`. The initial migration may defer existing gaps. New projects and already verified projects must supply executable evidence. Keep the ID when moving a project. Each protocol declares its version and stability at the owning document. A project can own more than one versioned interface. Changes to generated schema, examples, consumers and compatibility cases belong in the same change.

## Admission and review

For every addition, revision, move or retirement under `specs/`, the PR describes the consumer, the observable obligation and why it belongs in this project. A new project must explain why an existing one cannot own it. For a semantic update, describe old and new outcomes, errors, defaults, both directions of compatibility and migration or rollback. Identify editorial changes explicitly. For retirement or a reduction in coverage, identify remaining consumers, the replacement or end of support, and the evidence a reviewer can use. A stable contract needed by a supported consumer stays available. Keep approved proposals distinguishable from shipped behavior.

CI checks the candidate tree and summarizes changes from the base, including removed projects and verification. The automation App adds `spec-change` while the PR diff touches `specs/` and removes it if the spec changes are reverted. Before merging, an agent must obtain [explicit authorization from a human user](../../AGENTS.md#before-merging-a-spec-pr).

Workspace release versions are independent from contract versions. When preparing a release, update the workspace requirements, plugin manifests, SDK consumer lockfiles, version-pinned examples and changelog together. Regenerate the configuration schema with `cargo run --locked -p dist-helper -- generate-schema`.

Release PR generation synchronizes the configuration schema and the independent SDK consumer's lockfile on the release branch. Either output changing must be committed, even if the other is unchanged. Refresh path dependency versions with `cargo update --workspace --manifest-path apps/bitrouter/tests/fixtures/sdk_consumer/Cargo.toml`, retaining unrelated registry dependency versions.

Release-plz creates the GitHub release as a draft and derives its prerelease status from SemVer. Only the tag-triggered release workflow publishes that draft, after verifying and uploading the planned public assets; a failed build must not expose an empty published release. This gate does not defer crates.io publication, which remains owned by release-plz.

Use [the product CI workflow](../../.github/workflows/ci.yml) for deterministic checks. The [release PR suite](../../.github/workflows/behavior-live.yml) owns packaging and live upstream tests. Keep the repository check independent of product builds and credentials.

The required release packaging job first tests the independent SDK consumer with `--locked`. An out-of-date nested lockfile fails the release PR before merge, even when ordinary product build jobs are skipped; checks must not regenerate that lockfile to hide a mismatch.

PRs into `main` must be up to date and pass the checks selected for the candidate. The branch rules require repository hygiene, the product CI aggregate, the release package, build and live jobs, CodeQL, and PR metadata checks. Release jobs run on the automation app's release PRs. The Actions event policy permits `pull_request_target` only for the [title and label workflow](../../.github/workflows/pr.yml), which runs trusted code from the default branch.

Release PRs must pass strict Cargo checks for every supported gateway distribution profile, checking the production binary and all targets separately. On ordinary PRs, Rust source and package manifest changes select their owning workspace crates for parallel all-target checks with default features disabled. Changes to the root Cargo manifest, lockfile, toolchain or Cargo configuration select all members, as does a Rust path with no identifiable owner. Both lanes treat compiler warnings as errors. Documentation and catalog data alone skip the strict Cargo jobs. Existing gateway dependency and link checks cover changes to the gateway and its local dependency graph.

Release packaging and standalone source archive checks must fail if Cargo exits unsuccessfully or emits a warning, including a yanked dependency warning.

Project ID: `repository`

Coverage: [layout rules](layout.test.ts), [change classification](admission.test.ts), [documentation independence](publication.test.ts) and [release gates](release.test.ts).
