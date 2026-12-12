import { expect, test } from "bun:test";
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const root = new URL("../../", import.meta.url);
const read = (path: string) => readFileSync(new URL(path, root), "utf8");
const workflow = (name: string) => Bun.YAML.parse(read(`.github/workflows/${name}.yml`));
const consumerLock = "apps/bitrouter/tests/fixtures/sdk_consumer/Cargo.lock";
const cliLock = "crates/bitrouter-cli/tests/consumer/Cargo.lock";
const schema = "dist/schema/bitrouter.config.schema.json";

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

test("independent consumers use path-only dependencies and lock their current workspace versions", () => {
  const version = Bun.TOML.parse(read("Cargo.toml")).workspace.package.version;
  for (const path of [consumerLock, cliLock]) {
    const manifest = Bun.TOML.parse(read(path.replace(/Cargo.lock$/, "Cargo.toml")));
    for (const dependency of Object.values(manifest.dependencies) as { path?: string; version?: string }[]) {
      if (dependency.path) expect(dependency.version).toBeUndefined();
    }
    const lock = Bun.TOML.parse(read(path));
    for (const entry of lock.package) {
      if (!entry.source && ["bitrouter-ai", "bitrouter-sdk", "bitrouter-cli"].includes(entry.name)) {
        expect(entry.version).toBe(version);
      }
    }
  }
});

test("the required release packaging job checks independent consumers without updating their locks", () => {
  const steps = workflow("behavior-live").jobs.package.steps;
  for (const path of [consumerLock, cliLock]) {
    const check = steps.findIndex(
      (step: { run?: string }) => step.run?.includes(`--manifest-path ${path.replace(/Cargo.lock$/, "Cargo.toml")}`),
    );
    expect(check).toBeGreaterThan(-1);
    expect(steps[check].run).toContain("cargo test --locked");
    expect(steps[check].if).toBeUndefined();
    expect(steps[check]["continue-on-error"]).toBeUndefined();
    expect(check).toBeLessThan(steps.findIndex(
      (step: { run?: string }) => step.run?.includes("package.sh --workspace --locked"),
    ));
  }
});

test("release metadata refresh preserves unrelated dependencies and uses the locked workspace", () => {
  const steps = workflow("release-plz").jobs["release-plz-pr"].steps;
  const sync = steps.find((step: { run?: string }) => step.run?.includes("generate-schema"));
  expect(sync.run).toContain("cargo run --locked -p dist-helper -- generate-schema");
  expect(sync.run).toContain('cargo update --manifest-path "$manifest" --workspace');
  for (const path of [consumerLock, cliLock]) {
    expect(sync.run).toContain(path.replace(/Cargo.lock$/, "Cargo.toml"));
    expect(sync.run).toContain(path);
  }
});

// Run the real post-processing step with local Git history. Cargo is replaced
// with deterministic generators; only Git remote mutation and push are mocked.
// This exercises lock-only releases even when the schema generator is a no-op.
for (const changed of [
  [], [schema], [consumerLock], [cliLock],
  [schema, consumerLock], [schema, cliLock], [consumerLock, cliLock],
  [schema, consumerLock, cliLock],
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
    for (const path of [schema, consumerLock, cliLock]) {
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
      ${[consumerLock, cliLock].map(path =>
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
