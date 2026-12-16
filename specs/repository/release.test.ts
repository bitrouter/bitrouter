import { expect, test } from "bun:test";
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const root = new URL("../../", import.meta.url);
const read = (path: string) => readFileSync(new URL(path, root), "utf8");
const workflow = (name: string) => Bun.YAML.parse(read(`.github/workflows/${name}.yml`));
const consumerLock = "apps/bitrouter/tests/fixtures/sdk_consumer/Cargo.lock";
const consumerManifest = consumerLock.replace(/Cargo.lock$/, "Cargo.toml");
const schema = "dist/schema/bitrouter.config.schema.json";

test("the gateway and BRO carry identical package-local skill name cases", () => {
  const cases = (app: string) =>
    JSON.parse(read(`apps/${app}/tests/fixtures/skill-names.json`));
  const bro = cases("bro");
  expect(bro.length).toBeGreaterThan(0);
  expect(cases("bitrouter")).toEqual(bro);
});

test("release-plz leaves a draft with SemVer prerelease classification for the asset publisher", () => {
  const config = Bun.TOML.parse(read("release-plz.toml"));
  const product = config.package.find((entry: { name: string }) => entry.name === "bitrouter");
  expect(product.git_release_enable).toBe(true);
  expect(product.git_release_draft).toBe(true);
  expect(product.git_release_type).toBe("auto");
  const publisher = workflow("release").jobs.host.steps.find(
    (step: { name?: string }) => step.name === "Create GitHub Release",
  );
  expect(publisher.run).toContain(".isDraft and");
  expect(publisher.run.indexOf("gh release upload")).toBeLessThan(
    publisher.run.indexOf("--draft=false"),
  );
  expect(publisher.env.PRERELEASE_FLAG).toContain("announcement_is_prerelease");
});

test("the independent SDK lockfile follows workspace path dependency versions", () => {
  const version = Bun.TOML.parse(read("Cargo.toml")).workspace.package.version;
  const lock = Bun.TOML.parse(read(consumerLock));
  for (const name of ["bitrouter-ai", "bitrouter-sdk"]) {
    expect(lock.package.find((entry: { name: string }) => entry.name === name).version).toBe(version);
  }
});

test("the independent SDK consumer declares path-only workspace dependencies", () => {
  const manifest = Bun.TOML.parse(read(consumerManifest));
  for (const dependency of Object.values(manifest.dependencies) as { path?: string; version?: string }[]) {
    if (dependency.path) expect(dependency.version).toBeUndefined();
  }
});

test("distribution acceptance checks every independent SDK consumer target with its lockfile", () => {
  const steps = workflow("distribution-acceptance").jobs["public-library-boundaries"].steps;
  const check = steps.find(
    (step: { run?: string }) => step.run?.includes(`--manifest-path ${consumerManifest}`),
  );
  expect(check).toBeDefined();
  expect(check.run).toContain("cargo check --locked");
  expect(check.run).toContain("--all-targets");
  expect(check.run).toContain("--target-dir target/sdk-consumer");
  expect(check.if).toBeUndefined();
  expect(check["continue-on-error"]).toBeUndefined();
});

test("release packaging runs the native CLI and the locked SDK consumer", () => {
  const steps = workflow("behavior-live").jobs.package.steps;
  const nativeCLI = steps.find(
    (step: { run?: string }) => step.run?.includes("--test native_cli"),
  );
  expect(nativeCLI.run).toContain("cargo test --locked -p bitrouter");
  expect(nativeCLI.if).toBeUndefined();
  expect(nativeCLI["continue-on-error"]).toBeUndefined();
  const check = steps.findIndex(
    (step: { run?: string }) => step.run?.includes(`--manifest-path ${consumerManifest}`),
  );
  expect(check).toBeGreaterThan(-1);
  expect(steps[check].run).toContain("cargo test --locked");
  expect(steps[check].if).toBeUndefined();
  expect(steps[check]["continue-on-error"]).toBeUndefined();
  expect(check).toBeLessThan(steps.findIndex(
    (step: { run?: string }) => step.run?.includes("package.sh --workspace --locked"),
  ));
});

test("release metadata refresh preserves unrelated dependencies and uses the locked workspace", () => {
  const steps = workflow("release-plz").jobs["release-plz-pr"].steps;
  const sync = steps.find((step: { run?: string }) => step.run?.includes("generate-schema"));
  expect(sync.run).toContain("cargo run --locked -p dist-helper -- generate-schema");
  expect(sync.run).toContain(`cargo update --manifest-path ${consumerManifest} --workspace`);
  expect(sync.run).toContain(consumerLock);
});

// Run the real post-processing step with local Git history. Cargo is replaced
// with deterministic generators; only Git remote mutation and push are mocked.
// This exercises lock-only releases even when the schema generator is a no-op.
for (const changed of [
  [], [schema], [consumerLock],
  [schema, consumerLock],
]) {
  test(`release PR metadata commits exactly the generated changes: ${changed.join(", ") || "none"}`, () => {
    const result = prepareMetadata(changed);
    expect(result.status).toBe(0);
    expect(result.changed).toEqual([...changed].sort());
    expect(result.pushed).toBe(changed.length > 0);
  }, 30_000);
}

test("failed lockfile synchronization stops release PR post-processing before commit or push", () => {
  const result = prepareMetadata([schema], true);
  expect(result.status).not.toBe(0);
  expect(result.changed).toEqual([]);
  expect(result.pushed).toBe(false);
}, 30_000);

function prepareMetadata(changed: string[], failUpdate = false) {
  const step = workflow("release-plz").jobs["release-plz-pr"].steps.find(
    (step: { run?: string }) => step.run?.includes("cargo run") && step.run.includes("generate-schema"),
  );
  const dir = mkdtempSync(join(tmpdir(), "bitrouter-release-"));
  try {
    const env = {
      ...process.env,
      GIT_CONFIG_GLOBAL: "/dev/null",
      GIT_CONFIG_NOSYSTEM: "1",
      GIT_AUTHOR_NAME: "Release test",
      GIT_AUTHOR_EMAIL: "release@example.invalid",
      GIT_COMMITTER_NAME: "Release test",
      GIT_COMMITTER_EMAIL: "release@example.invalid",
    };
    const git = (args: string[]) => {
      const result = Bun.spawnSync(["git", ...args], { cwd: dir, env });
      if (result.exitCode !== 0) throw new Error(result.stderr.toString());
      return result.stdout.toString().trim();
    };
    const realGit = Bun.which("git");
    if (!realGit) throw new Error("git is required for release workflow tests");
    git(["init", "--quiet"]);
    git(["checkout", "-b", "release-candidate"]);
    for (const path of [schema, consumerLock]) {
      mkdirSync(join(dir, path, ".."), { recursive: true });
      writeFileSync(join(dir, path), "before\n");
    }
    git(["add", "."]);
    git(["commit", "--quiet", "-m", "Initial metadata"]);
    git(["remote", "add", "origin", dir]);
    const before = git(["rev-parse", "HEAD"]);
    const bin = join(dir, "bin");
    mkdirSync(bin);
    writeFileSync(join(bin, "git"), `#!/bin/sh
case "$1 $2" in
  "remote set-url") exit 0 ;;
  "push origin") printf pushed > pushed; exit 0 ;;
esac
exec "$REAL_GIT" "$@"
`, { mode: 0o755 });
    writeFileSync(join(bin, "cargo"), `#!/bin/sh
set -eu
case "$1" in
  run) ${changed.includes(schema) ? `printf 'after\\n' > "${schema}"` : ":"} ;;
  update)
    ${failUpdate ? "exit 101" : ":"}
    shift
    test "$1" = "--manifest-path"
    lock="\${2%Cargo.toml}Cargo.lock"
    case "$lock" in
      ${[consumerLock].map(path =>
        `"${path}") ${changed.includes(path) ? `printf 'after\\n' > "$lock"` : ":"} ;;`,
      ).join("\n      ")}
      *) exit 2 ;;
    esac ;;
  *) exit 2 ;;
esac
`, { mode: 0o755 });
    const result = Bun.spawnSync(["bash", "-e", "-o", "pipefail", "-c", step.run], {
      cwd: dir,
      env: {
        ...env,
        PATH: `${bin}:${env.PATH}`,
        REAL_GIT: realGit,
        RELEASE_PR: JSON.stringify({ head_branch: "release-candidate" }),
        GH_TOKEN: "test-token",
        GITHUB_REPOSITORY: "example/repository",
      },
    });
    if (!failUpdate && result.exitCode !== 0) throw new Error(result.stderr.toString());
    return {
      status: result.exitCode,
      changed: git(["diff", "--name-only", before, "HEAD"]).split("\n").filter(Boolean).sort(),
      pushed: Bun.spawnSync(["test", "-f", join(dir, "pushed")]).exitCode === 0,
    };
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}
