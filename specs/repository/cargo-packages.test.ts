import { expect, test } from "bun:test";
import { checkCargoPackages } from "./cargo-packages";
import { snapshot } from "./fixture";

const inventory = "specs/repository/cargo-packages.json";
function policy(packages: Record<string, string>) {
  return JSON.stringify({ registry: "crates-io", packages });
}

const app = "apps/gateway/Cargo.toml";
const fixture = "apps/gateway/tests/client/Cargo.toml";
const approved = { [app]: "gateway", [fixture]: "client" };
const files = {
  [inventory]: policy(approved),
  "Cargo.toml":
    '[workspace]\nmembers = ["apps/*", "crates/*"]\nexclude = ["scratch"]',
  [app]: '[package]\nname = "gateway"\nversion = "1.0.0"',
  [fixture]: '[package]\nname = "client"\nversion = "1.0.0"\n[workspace]',
};
const base = snapshot(files);

const helper = "helpers/tool/Cargo.toml";
const local = '[package]\nname = "tool"\nversion = "1.0.0"\n';
const privateTool = local + "publish = false";
const publicTool = local + 'publish = ["crates-io"]';

test("private helpers, independent fixtures and private registries need no approval", () => {
  for (const publish of ["false", "[]", '["internal"]']) {
    const manifest = local + "publish = " + publish;
    const added = snapshot({ ...files, [helper]: manifest });
    const moved = snapshot({
      ...files,
      "apps/gateway/tests/local/Cargo.toml": manifest + "\n[workspace]",
    });
    expect(checkCargoPackages(base, added)).toEqual([]);
    expect(checkCargoPackages(added, moved)).toEqual([]);
    expect(checkCargoPackages(moved, base)).toEqual([]);
  }
});

test("a versionless helper becomes publishable on assigning a version", () => {
  const manifest = '[package]\nname = "tool"\n';
  const before = snapshot({ ...files, [helper]: manifest });
  expect(checkCargoPackages(base, before)).toEqual([]);
  for (const version of ['version = "0.0.0"', 'version.workspace = true']) {
    const after = snapshot({ ...files, [helper]: manifest + version });
    expect(checkCargoPackages(before, after)).toEqual([expect.stringContaining(helper)]);
  }
});

test("private packages must receive approval before enabling crates.io", () => {
  const before = snapshot({ ...files, [helper]: privateTool });
  const proposed = {
    ...files,
    [inventory]: policy({ ...approved, [helper]: "tool" }),
    [helper]: privateTool,
  };
  const published = snapshot({ ...proposed, [helper]: publicTool });
  expect(checkCargoPackages(before, snapshot({ ...files, [helper]: local }))).toHaveLength(1);
  expect(checkCargoPackages(before, published)).toHaveLength(1);
  expect(checkCargoPackages(before, snapshot(proposed))).toEqual([]);
  expect(checkCargoPackages(snapshot(proposed), published)).toEqual([]);
  expect(checkCargoPackages(published, snapshot(proposed))).toHaveLength(1);
  expect(checkCargoPackages(published, before)).toEqual([]);
});

test("workspace publication is inherited only when requested, using the owning workspace", () => {
  const root = files["Cargo.toml"] + "\n[workspace.package]\npublish = false";
  const nested = "nested/member/Cargo.toml";
  const inherited = {
    ...files,
    "Cargo.toml": root,
    [helper]: local + "publish.workspace = true",
    "nested/Cargo.toml": '[workspace.package]\npublish = ["internal"]',
    [nested]: local + "publish = { workspace = true }",
  };
  expect(checkCargoPackages(base, snapshot(inherited))).toEqual([]);
  for (const change of [
    { "Cargo.toml": files["Cargo.toml"] },
    { "Cargo.toml": root.replace("false", '["crates-io"]') },
    { [helper]: local },
    { [helper]: publicTool },
    { "nested/Cargo.toml": '[workspace.package]\npublish = ["crates-io", "internal"]' },
  ]) {
    expect(checkCargoPackages(snapshot(inherited), snapshot({ ...inherited, ...change }))).toHaveLength(1);
  }
  // Explicit membership can point to a different workspace than the parent.
  const explicit = { ...inherited, [nested]: inherited[nested] + '\nworkspace = "../.."' };
  expect(checkCargoPackages(base, snapshot({ ...explicit, "nested/Cargo.toml": "[workspace]" }))).toEqual([]);
});

test("migration drops private inventory entries and grants no publishing rights", () => {
  const legacy = {
    ...files,
    [helper]: privateTool,
    [inventory]: JSON.stringify({ ...approved, [helper]: "tool" }),
  };
  const updated = { ...files, [helper]: privateTool };
  expect(checkCargoPackages(snapshot(legacy), snapshot(updated))).toEqual([]);
  expect(checkCargoPackages(snapshot(updated), snapshot(legacy))).toHaveLength(1);
  const changed = snapshot({
    ...files,
    [inventory]: policy({ ...approved, [helper]: "tool" }),
    [helper]: publicTool,
  });
  expect(checkCargoPackages(snapshot(legacy), changed)).toHaveLength(1);
});

test("retired identities have no exception even when already present", () => {
  for (const [file, name] of [
    ["extensions/regex-checker/matcher/Cargo.toml", "bitrouter-guardrails"],
    ["helpers/bitrouter-skills/Cargo.toml", "bitrouter-skills"],
  ]) {
    const present = snapshot({ ...files, [file]: `[package]\nname = "${name}"\nversion = "1.0.0"` });
    expect(checkCargoPackages(base, present)).toHaveLength(1);
    expect(checkCargoPackages(present, present)).toHaveLength(1);
    expect(checkCargoPackages(present, base)).toEqual([]);
  }
});

test("existing packages can change features, dependencies and targets or be retired", () => {
  const changed = snapshot({
    ...files,
    [app]:
      files[app] +
      '\n[features]\nextra = []\n[dependencies]\nserde = "1"\n[[bin]]\nname = "other"',
  });
  expect(checkCargoPackages(base, changed)).toEqual([]);
  const retired = snapshot({
    ...files,
    [inventory]: policy({ [app]: "gateway" }),
  });
  retired.files.delete(fixture);
  expect(checkCargoPackages(base, retired)).toEqual([]);
});

test("retiring a package must also retire its approval", () => {
  const after = snapshot(files);
  after.files.delete(fixture);
  expect(checkCargoPackages(base, after)).toEqual([
    expect.stringContaining(fixture),
  ]);
});

test("crates.io packages require approval even outside workspace membership", () => {
  for (const [file, extra] of [
    ["crates/extra/Cargo.toml", ""],
    [helper, "publish = true"],
    ["scratch/Cargo.toml", ""],
    ["apps/gateway/tests/other/Cargo.toml", 'publish = ["internal", "crates-io"]\n[workspace]'],
  ]) {
    const after = snapshot({
      ...files,
      [file]: '[package]\nname = "extra"\nversion = "1.0.0"\n' + extra,
    });
    expect(checkCargoPackages(base, after)).toEqual([
      expect.stringContaining(file),
    ]);
  }
});

test("the virtual workspace root cannot become a publishable package", () => {
  for (const table of ["package", "project"]) {
    const after = snapshot({
      ...files,
      "Cargo.toml": files["Cargo.toml"] + `\n[${table}]\nname = "extra"\nversion = "1.0.0"`,
    });
    expect(checkCargoPackages(base, after)).toEqual([
      expect.stringContaining("Cargo.toml"),
    ]);
  }
});

test("the package count can stay constant while a path or name changes", () => {
  const other = "crates/other/Cargo.toml";
  const replacement = snapshot({
    ...files,
    [inventory]: policy({ [other]: "gateway", [fixture]: "client" }),
    [other]: files[app],
  });
  replacement.files.delete(app);
  expect(checkCargoPackages(base, replacement)).toEqual([
    expect.stringContaining(other),
  ]);
  const renamed = snapshot({ ...files, [app]: 'package.name = "replacement"\npackage.version = "1.0.0"' });
  expect(checkCargoPackages(base, renamed)).toEqual([
    expect.stringContaining("replacement"),
  ]);
});

test("a package cannot approve itself by editing the inventory in the same PR", () => {
  const file = "crates/extra/Cargo.toml";
  const proposal = {
    ...files,
    [inventory]: policy({ ...approved, [file]: "extra" }),
  };
  const added = snapshot({ ...proposal, [file]: '[package]\nname = "extra"\nversion = "1.0.0"' });
  expect(checkCargoPackages(base, added)).toEqual([expect.stringContaining(file)]);
  expect(checkCargoPackages(base, snapshot(proposal))).toEqual([]);
  expect(checkCargoPackages(snapshot(proposal), added)).toEqual([]);
});

test("initial adoption can only admit existing package identities", () => {
  const original = snapshot(files);
  original.files.delete(inventory);
  expect(checkCargoPackages(original, base)).toEqual([]);
  original.files.delete(fixture);
  expect(checkCargoPackages(original, base)).toEqual([
    expect.stringContaining(fixture),
  ]);
});

test("removing the inventory or an active package's entry fails closed", () => {
  const after = snapshot({
    ...files,
    [inventory]: policy({ [app]: "gateway" }),
  });
  expect(checkCargoPackages(base, after)).toEqual([
    expect.stringContaining(fixture),
  ]);
  after.files.delete(inventory);
  expect(checkCargoPackages(base, after)).toEqual([
    expect.stringContaining(inventory),
  ]);
});

test("a manifest symlink cannot hide a replacement package", () => {
  const after = snapshot({ ...files, [app]: "elsewhere.toml" });
  after.symlinks.add(app);
  expect(checkCargoPackages(base, after)).toEqual([expect.stringContaining(app)]);
});
