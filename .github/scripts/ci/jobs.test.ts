import { expect, test } from "bun:test";
import { rustChecks, type Workspace } from "./crates";
import { checkResults, selection } from "./jobs";

test("the required product check waits for every CI job", async () => {
  const workflow = Bun.file(new URL("../../workflows/ci.yml", import.meta.url));
  const { jobs } = Bun.YAML.parse(await workflow.text());
  const { "test-ubuntu": aggregate, ...dependencies } = jobs;
  expect(aggregate.needs.toSorted()).toEqual(Object.keys(dependencies).sort());
});

test("CI selection covers both sides of product moves and falls back on an unknown base", () => {
  expect(selection(["specs/repository/layout.ts"])["cargo-args"]).toBe("");
  expect(selection(["specs/behavior/bro/README.md"])["cargo-args"]).toBe(
    "-p bitrouter-bro",
  );
  expect(
    selection(["apps/bitrouter/old.rs", "apps/bro/new.rs"])["cargo-args"],
  ).toBe("-p bitrouter-bro -p bitrouter");
  expect(selection(["registry/catalog.json"])).toMatchObject({
    registry: true,
    shared: false,
    gateway: false,
  });
  expect(selection(["specs/behavior/bro/skill-names.json"])).toMatchObject({
    bro: true,
    gateway: true,
  });
  expect(selection(["apps/bro/src/gateway.rs"])).toMatchObject({
    bro: true,
    gateway: true,
  });
  expect(selection(null)).toEqual({
    bro: true,
    gateway: true,
    shared: true,
    registry: true,
    website: true,
    "cargo-args": "--workspace",
  });
});
test("website and GitHub guides select the site check without selecting Rust products", () => {
  const paths = ["website/src/pages/index.astro", "docs/quickstart.md", ".github/workflows/pages.yml"];
  expect(selection(paths)).toEqual({
    bro: false, gateway: false, shared: false, registry: false,
    website: true, "cargo-args": "",
  });
  expect(rustChecks(paths, () => {
    throw new Error("Website-only changes must not need Cargo metadata");
  })).toEqual({ crates: [], gatewayBuild: false });
});
test("a skip is allowed only for unselected jobs and a cancelled job fails the aggregate", () => {
  const success = { result: "success" },
    skipped = { result: "skipped" };
  const outputs = {
    gateway: "false",
    bro: "false",
    shared: "false",
    registry: "false",
    website: "false",
    "check-crates": "[]",
    "gateway-build": "false",
  };
  const needs = {
    changes: { ...success, outputs },
    "repository-hygiene": success,
    "build-gateway-features": skipped,
    "check-crates": skipped,
    fmt: success,
    "agent-plugin": success,
    dist: skipped,
  };
  expect(() => checkResults(needs)).not.toThrow();
  expect(() =>
    checkResults({ ...needs, dist: { result: "cancelled" } }),
  ).toThrow("dist");
  outputs.registry = "true";
  expect(() => checkResults(needs)).toThrow("dist");
  outputs.registry = "false";
  outputs.website = "true";
  expect(() => checkResults(needs)).toThrow("website");
  expect(() => checkResults({ ...needs, website: success })).not.toThrow();
});

test("Cargo selects owners, including renamed files and shared workspace inputs", () => {
  const member = (dir: string, name: string, deps: string[] = []) => ({
    name, manifest_path: `/repo/${dir}/Cargo.toml`,
    dependencies: deps.map(dep => ({ path: `/repo/${dep}` })),
  });
  const workspace: Workspace = {
    workspace_root: "/repo",
    packages: [
      member("apps/gateway", "bitrouter", ["crates/sdk"]),
      member("apps/bro", "bro", ["crates/sdk"]),
      member("crates/sdk", "sdk", ["crates/ai"]),
      member("crates/ai", "ai"),
    ],
  };
  const check = (paths: string[] | null) => rustChecks(paths, () => workspace);
  expect(check(["apps/bro/src/main.rs", "apps/bro/build.rs"])).toEqual({ crates: ["bro"], gatewayBuild: false });
  expect(check(["crates/ai/src/lib.rs"])).toEqual({ crates: ["ai"], gatewayBuild: true });
  expect(check(["crates/sdk/Cargo.toml", "apps/gateway/src/moved.rs", "apps/bro/src/moved.rs"]).crates)
    .toEqual(["bitrouter", "bro", "sdk"]);
  expect(rustChecks(["README.md", "crates/sdk/README.md", "registry/catalog.json", "specs/repository/ci.ts"],
    () => { throw new Error("Data-only changes should not need Cargo metadata"); }))
    .toEqual({ crates: [], gatewayBuild: false });
  for (const paths of [null, ["Cargo.lock"], ["Cargo.toml"], [".cargo/config.toml"], ["rust-toolchain.toml"], ["removed/crate/src/lib.rs"]]) {
    expect(check(paths).crates).toEqual(["ai", "bitrouter", "bro", "sdk"]);
  }
});

test("only selected Cargo gates may skip on ordinary and release PRs", () => {
  const success = { result: "success" }, skipped = { result: "skipped" };
  const docs = {
    bro: "false", gateway: "false", shared: "false", registry: "false", website: "false",
    "check-crates": "[]", "gateway-build": "false",
  };
  const needs = {
    changes: { ...success, outputs: docs }, fmt: success, "agent-plugin": success,
    "repository-hygiene": success, "check-crates": skipped, "build-gateway-features": skipped,
  };
  expect(() => checkResults(needs)).not.toThrow();
  const code = { ...needs, changes: { ...success, outputs: { ...docs, "check-crates": '["bro"]' } } };
  const release = { ...needs, changes: skipped, fmt: skipped, "agent-plugin": skipped };
  for (const result of ["skipped", "failure", "cancelled"]) {
    expect(() => checkResults({ ...code, "check-crates": { result } })).toThrow("check-crates");
    expect(() => checkResults({ ...release, "build-gateway-features": { result } })).toThrow("build-gateway-features");
  }
  expect(() => checkResults({ ...code, "check-crates": success })).not.toThrow();
  expect(() => checkResults({ ...release, "build-gateway-features": success })).not.toThrow();
  expect(() => checkResults({
    ...code, "check-crates": success,
    changes: { ...success, outputs: { ...code.changes.outputs, "gateway-build": "true" } },
  })).toThrow("build-gateway-features");
});

test("the release-only strict matrix covers every distribution acceptance feature set", async () => {
  const workflows = new URL("../../workflows/", import.meta.url);
  const read = async (name: string) => Bun.YAML.parse(await Bun.file(new URL(name, workflows)).text());
  const ci = await read("ci.yml");
  const acceptance = await read("distribution-acceptance.yml");
  const matrixJob = ci.jobs["build-gateway-features"];
  expect(matrixJob.if).toContain("needs.changes.result == 'skipped'");
  const strict = matrixJob.steps.find((step: { run?: string }) => step.run?.endsWith("check-profiles"));
  expect(strict.if).toBe("needs.changes.result == 'skipped'");
  expect(ci.jobs["test-ubuntu"].if).toBe("always()");
  const profiles = matrixJob.strategy.matrix.include.flatMap(
    (group: Record<string, string>) => JSON.parse(group["production-features"]),
  );
  expect(new Set(profiles).size).toBe(profiles.length);
  for (const features of acceptance.jobs["application-features"].strategy.matrix.features) {
    expect(profiles).toContain(features);
  }
});

test("release preparation keeps independent SDK path packages on the workspace version", async () => {
  const root = new URL("../../../", import.meta.url);
  const manifest = Bun.TOML.parse(await Bun.file(new URL("Cargo.toml", root)).text());
  const version = manifest.workspace.package.version;
  const consumer = "apps/bitrouter/tests/fixtures/sdk_consumer";
  const release = Bun.YAML.parse(
    await Bun.file(new URL("../../workflows/release-plz.yml", import.meta.url)).text(),
  );
  const refresh = release.jobs["release-plz-pr"].steps.find(
    (step: { name?: string }) => step.name === "Refresh schema and consumer lockfiles for release",
  );
  expect(refresh).toBeDefined();
  expect(refresh.run).toContain('cargo update --manifest-path apps/bitrouter/tests/fixtures/sdk_consumer/Cargo.toml --workspace');
  expect(refresh.run).toContain(`${consumer}/Cargo.toml`);
  expect(refresh.run).toContain(`${consumer}/Cargo.lock`);
  const lock = Bun.TOML.parse(
    await Bun.file(new URL(`${consumer}/Cargo.lock`, root)).text(),
  );
  for (const name of ["bitrouter-ai", "bitrouter-sdk"]) {
    const packages = lock.package.filter(
      (pkg: { name: string; source?: string }) => pkg.name === name && !pkg.source,
    );
    expect(packages).toHaveLength(1);
    expect(packages[0].version).toBe(version);
  }
});
