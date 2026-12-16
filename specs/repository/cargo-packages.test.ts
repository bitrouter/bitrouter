import { expect, test } from "bun:test";
import { checkCargoPackages } from "./cargo-packages";
import { snapshot } from "./fixture";

const inventory = "specs/repository/cargo-packages.json";
const app = "apps/gateway/Cargo.toml";
const fixture = "apps/gateway/tests/client/Cargo.toml";
const approved = { [app]: "gateway", [fixture]: "client" };
const files = {
  [inventory]: JSON.stringify(approved),
  "Cargo.toml":
    '[workspace]\nmembers = ["apps/*", "crates/*"]\nexclude = ["scratch"]',
  [app]: '[package]\nname = "gateway"\nversion = "1.0.0"',
  [fixture]: '[package]\nname = "client"\npublish = false\n[workspace]',
};
const base = snapshot(files);

for (const [file, name] of [
  ["extensions/regex-checker/matcher/Cargo.toml", "bitrouter-guardrails"],
  ["helpers/bitrouter-skills/Cargo.toml", "bitrouter-skills"],
]) {
  test(`${name} can remain or be removed without an inventory entry`, () => {
    const manifest = `[package]\nname = "${name}"\n`;
    const present = snapshot({ ...files, [file]: manifest });
    const updated = snapshot({ ...files, [file]: manifest + 'version = "1.1.0"' });
    expect(checkCargoPackages(present, updated)).toEqual([]);
    expect(checkCargoPackages(present, base)).toEqual([]);

    // The exception ends on removal and cannot transfer to another package.
    expect(checkCargoPackages(base, present)).toHaveLength(1);
    const moved = snapshot({ ...files, "crates/other/Cargo.toml": manifest });
    const renamed = snapshot({ ...files, [file]: 'package.name = "other"' });
    expect(checkCargoPackages(present, moved)).toHaveLength(1);
    expect(checkCargoPackages(present, renamed)).toHaveLength(1);
  });
}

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
    [inventory]: JSON.stringify({ [app]: "gateway" }),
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

test("new crates are blocked regardless of membership, location or publication", () => {
  for (const [file, extra] of [
    ["crates/extra/Cargo.toml", ""],
    ["helpers/tool/Cargo.toml", "publish = false"],
    ["scratch/Cargo.toml", ""],
    ["apps/gateway/tests/other/Cargo.toml", "publish = false\n[workspace]"],
  ]) {
    const after = snapshot({
      ...files,
      [file]: '[package]\nname = "extra"\n' + extra,
    });
    expect(checkCargoPackages(base, after)).toEqual([
      expect.stringContaining(file),
    ]);
  }
});

test("the virtual workspace root cannot become a package", () => {
  for (const table of ["package", "project"]) {
    const after = snapshot({
      ...files,
      "Cargo.toml": files["Cargo.toml"] + `\n[${table}]\nname = "extra"`,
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
    [inventory]: JSON.stringify({ [other]: "gateway", [fixture]: "client" }),
    [other]: files[app],
  });
  replacement.files.delete(app);
  expect(checkCargoPackages(base, replacement)).toEqual([
    expect.stringContaining(other),
  ]);
  const renamed = snapshot({ ...files, [app]: 'package.name = "replacement"' });
  expect(checkCargoPackages(base, renamed)).toEqual([
    expect.stringContaining("replacement"),
  ]);
});

test("a package cannot approve itself by editing the inventory in the same PR", () => {
  const file = "crates/extra/Cargo.toml";
  const proposal = {
    ...files,
    [inventory]: JSON.stringify({ ...approved, [file]: "extra" }),
  };
  const added = snapshot({ ...proposal, [file]: '[package]\nname = "extra"' });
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
    [inventory]: JSON.stringify({ [app]: "gateway" }),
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
