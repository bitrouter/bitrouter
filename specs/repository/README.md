# Repository rules

Before **every commit**, read these rules, review the staged diff and run `bun run test:repository`. The command checks the Git index, so stage new files and fixes before running it.

The same rules run in the independent `repository-hygiene` job. Tracked files must respect the repository's versioned `.gitignore` patterns. Executable sources and fixtures use the project's supported runtimes and exclude standalone Python files. When a PR edits these rules, CI runs the base revision's regression tests against the candidate implementation before checking the full candidate tree. This preserves existing invariants while allowing explicitly reviewed changes to documentation ownership.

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

The product changelog covers the commits introduced since the previous recorded workspace release on the first-parent history of `main`. Both the release PR description and its changelog use that range. The required packaging job checks the generated section and preserves the previous notes. A matching product tag supplies the compare link. When publication is incomplete, the link uses the recorded release commit. A conflicting tag stops generation. Per-crate version and API comparisons use the published archives selected by the registry baseline step.

Before uploading any crates, the release workflow checks that each publishable crate name already exists on crates.io. Trusted Publishing requires a maintainer to bootstrap new names and configure their trust relationship. After a partial publication, use the reviewed release commit when bootstrapping its missing crate and rerun the failed release job for that commit. The ordinary push workflow regenerates the next candidate on changes to `main`.

Release PR generation synchronizes the configuration schema and the independent SDK and CLI consumer lockfiles on the release branch. Any output changing must be committed, even if the others are unchanged. These unpublished fixtures use path-only dependencies on workspace crates; their committed lockfiles pin the resolved versions, without a second manifest constraint that would reject a version bump. Refresh path dependency versions with `cargo update --manifest-path <consumer>/Cargo.toml --workspace`, retaining unrelated registry dependency versions.

Release-plz creates the GitHub release as a draft and derives its prerelease status from SemVer. Only the tag-triggered release workflow publishes that draft, after verifying and uploading the planned public assets; a failed build must not expose an empty published release. This gate does not defer crates.io publication, which remains owned by release-plz.

Use [the product CI workflow](../../.github/workflows/ci.yml) for deterministic checks. The [release PR suite](../../.github/workflows/behavior-live.yml) owns packaging and live upstream tests. Keep the repository check independent of product builds and credentials.

The required release packaging job first tests both independent consumers with `--locked`. An out-of-date nested lockfile fails the release PR before merge, even when ordinary product build jobs are skipped; checks must not regenerate that lockfile to hide a mismatch.

PRs into `main` must be up to date and pass the checks selected for the candidate. The branch rules require repository hygiene, the product CI aggregate, the release package, build and live jobs, CodeQL, and PR metadata checks. Release jobs run on the automation app's release PRs. The Actions event policy permits `pull_request_target` only for the [title and label workflow](../../.github/workflows/pr.yml), which runs trusted code from the default branch.

Release PRs must pass strict Cargo checks for every supported gateway distribution profile, checking the production binary and all targets separately. On ordinary PRs, Rust source and package manifest changes select their owning workspace crates for parallel all-target checks with default features disabled. Changes to the root Cargo manifest, lockfile, toolchain or Cargo configuration select all members, as does a Rust path with no identifiable owner. Both lanes treat compiler warnings as errors. Documentation and catalog data alone skip the strict Cargo jobs. Existing gateway dependency and link checks cover changes to the gateway and its local dependency graph.

Release packaging and standalone source archive checks must fail if Cargo exits unsuccessfully or emits a warning, including a yanked dependency warning.

Project ID: `repository`

Coverage: [layout rules](layout.test.ts), [change classification](admission.test.ts), [documentation independence](publication.test.ts) and [release gates](release.test.ts).
