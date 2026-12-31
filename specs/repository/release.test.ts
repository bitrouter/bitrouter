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

const releaseStep = (job: string, name: string) =>
  workflow("release").jobs[job].steps.find((step: { name?: string }) => step.name === name);

test("no release job passes the plan, which embeds the changelog, through its environment", () => {
  for (const job of Object.values(workflow("release").jobs) as {
    env?: object; steps?: { env?: object }[];
  }[]) {
    for (const env of [job.env, ...(job.steps ?? []).map(step => step.env)]) {
      for (const value of Object.values(env ?? {})) {
        expect(value).not.toMatch(/^\$\{\{\s*needs\.plan\.outputs\.val\s*\}\}$/);
      }
    }
  }
});

// Run the real step against a local tap. Only Homebrew itself is replaced.
test("Homebrew formulae are published when the changelog exceeds the environment limit", () => {
  const dir = mkdtempSync(join(tmpdir(), "bitrouter-homebrew-"));
  try {
    const tap = join(dir, "tap");
    const env = {
      PATH: process.env.PATH,
      HOME: dir,
      GIT_CONFIG_NOSYSTEM: "1",
      RUNNER_TEMP: dir,
      GITHUB_USER: "Release test",
      GITHUB_EMAIL: "release@example.invalid",
    };
    const run = (args: string[], cwd = tap) => {
      const result = Bun.spawnSync(args, { cwd, env });
      if (result.exitCode !== 0) throw new Error(result.stderr.toString());
      return result.stdout.toString().trim();
    };
    run(["git", "init", "--quiet", "--bare", "remote"], dir);
    run(["git", "clone", "--quiet", "remote", "tap"], dir);
    mkdirSync(join(tap, "Formula"));
    for (const name of ["bitrouter", "bitrouter-bro"]) {
      writeFileSync(join(tap, `Formula/${name}.rb`), `# ${name}\n`);
    }
    writeFileSync(join(tap, "Formula/plan-dist-manifest.json"), JSON.stringify({
      announcement_changelog: "x".repeat(256 * 1024),
      releases: [
        { app_name: "bitrouter", app_version: "1.2.3", artifacts: ["bitrouter.rb", "a.tar.xz"] },
        { app_name: "bitrouter-bro", app_version: "1.2.3", artifacts: ["bitrouter-bro.rb"] },
        { app_name: "other", app_version: "1.2.3", artifacts: ["other.tar.xz"] },
      ],
    }));
    const step = releaseStep("publish-homebrew-formula", "Commit formula files");
    // The step puts the runner's Homebrew first on PATH; a function still wins.
    run(["bash", "-e", "-c", `brew() { :; }\n${step.run}`]);
    const remote = join(dir, "remote");
    expect(run(["git", "log", "--all", "--reverse", "--format=%s"], remote).split("\n")).toEqual([
      "bitrouter 1.2.3", "bitrouter-bro 1.2.3",
    ]);
    const branch = run(["git", "branch", "--show-current"]);
    expect(run(["git", "ls-tree", "-r", "--name-only", branch], remote).split("\n")).toEqual([
      "Formula/bitrouter-bro.rb", "Formula/bitrouter.rb",
    ]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}, 30_000);

test("the npm job authenticates as a trusted publisher without a stored token", () => {
  const job = workflow("release").jobs["publish-npm"];
  expect(job.permissions).toEqual({ contents: "read", "id-token": "write" });
  expect(JSON.stringify(job)).not.toContain("secrets.");
  const node = job.steps.find((step: { uses?: string }) => step.uses?.startsWith("actions/setup-node@"));
  expect(Number(node.with["node-version"])).toBeGreaterThanOrEqual(24);
});

// Run the real step with real npm against a local registry. A local token stands
// in for the trusted publishing exchange, which older npm versions do not support.
test("the npm package is published from its tarball", async () => {
  const dir = mkdtempSync(join(tmpdir(), "bitrouter-npm-"));
  const published: { name: string; tags: object; access: string; token: string | null }[] = [];
  const registry = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    async fetch(request) {
      if (request.method !== "PUT") return Response.json({ error: "Not found" }, { status: 404 });
      const body = await request.json();
      published.push({
        name: body.name,
        tags: body["dist-tags"],
        access: body.access,
        token: request.headers.get("authorization"),
      });
      return Response.json({ ok: true, success: true });
    },
  });
  try {
    mkdirSync(join(dir, "package"));
    mkdirSync(join(dir, "npm"));
    writeFileSync(
      join(dir, "package/package.json"),
      JSON.stringify({ name: "bitrouter-bro", version: "1.2.3" }),
    );
    const tarball = "npm/bitrouter-bro-npm-package.tar.gz";
    expect(Bun.spawnSync(["tar", "czf", tarball, "package"], { cwd: dir }).exitCode).toBe(0);
    rmSync(join(dir, "package"), { recursive: true });
    const step = releaseStep("publish-npm", "Publish npm package");
    writeFileSync(join(dir, ".npmrc"), `//${registry.url.host}/:_authToken=test-token\n`);
    const publish = Bun.spawn(["bash", "-e", "-c", step.run], {
      cwd: dir,
      env: {
        PATH: process.env.PATH,
        HOME: dir,
        NPM_CONFIG_REGISTRY: registry.url.href,
      },
      stderr: "pipe",
    });
    const stderr = await new Response(publish.stderr).text();
    if (await publish.exited !== 0) throw new Error(stderr);
    expect(published).toEqual([{
      name: "bitrouter-bro", tags: { latest: "1.2.3" }, access: "public", token: "Bearer test-token",
    }]);
  } finally {
    registry.stop(true);
    rmSync(dir, { recursive: true, force: true });
  }
}, 30_000);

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
