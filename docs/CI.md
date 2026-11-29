# Continuous integration

The aggregate check for ordinary PRs is **test (ubuntu-latest)**. It requires
repository hygiene, formatting, plugin validation and every check selected for
the change. A failed or cancelled dependency fails the aggregate check.

CI selects checks from the diff between the event base and the revision under
test. BRO-local changes build and test BRO on Linux, macOS and Windows.
Gateway changes select the gateway suites and the Linux BRO companion used by
the real two-product process test. Changes to BRO's gateway wiring or that test
select both products. Shared changes, including workspace dependencies, skills
and `docs/specs/`, also select library and public API checks. Registry changes
select catalog validation. Changes confined to root documentation and `docs/` outside `docs/specs/` still
report the aggregate status without selecting product builds.

## Platform and feature coverage

The Linux full gateway build creates a revision-bound nextest archive and
builds the independent AP SDK consumer and behavior-upstream fixture. Its test
job starts when that archive and the Linux BRO companion are available. It
verifies their identity/checksums, restores the compiled paths and runs the
full suite, PostgreSQL/MySQL regressions and eight deterministic Pi/Vercel AI
SDK streaming tool-loop cases. See
[client behavior tests](development/architecture.md#client-behavior-tests).

Separate Linux feature jobs check production dependency closures and link the
minimal, default, shared and gRPC-only gateway profiles. They do not upload
nextest archives. Native macOS and Windows gateway jobs build and run selected
platform cases in the same job. BRO similarly builds and tests in each native
runner, with the full suite on Linux and selected native cases elsewhere.
The Linux BRO suite requires its workspace sandbox.

Distribution acceptance runs the feature-specific runtime cases, including
HTTP/2 and PostgreSQL shared process campaigns. Use
[nextest archives](https://nexte.st/docs/ci-features/archiving/) to reproduce an
archived suite locally.

## Release checks

Release-plz's own release PRs use separate package and live-behavior checks in
place of ordinary PR CI. Review both and squash merge manually. Publishing
verifies that the merged tree matches the tested release PR; tag Release and
tag Distribution acceptance use that same verification. The live behavior job
requires `DEEPSEEK_BEHAVIOR_API_KEY`.

The Release workflow builds and publishes the supported distribution targets.
Its reusable gateway workflow checks reduced profiles and independent SDK
consumers. See [distribution profiles](DISTRIBUTION.md),
[shared gateway process validation](SHARED_GATEWAY_DISTRIBUTION.md) and the
[release workflow description](development/architecture.md#client-behavior-tests).
