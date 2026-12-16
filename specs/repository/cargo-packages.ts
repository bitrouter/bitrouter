import { posix as path } from "node:path";
import type { Tree } from "./tree";

const inventory = "specs/repository/cargo-packages.json";
type Packages = Record<string, string>;
type Publish = boolean | string[];
interface Package {
  name: string;
  version?: string | { workspace: true };
  publish?: Publish | { workspace: true };
  workspace?: string;
}
interface Manifest {
  package?: Package;
  project?: Package;
  workspace?: { package?: { publish?: Publish } };
}

function readInventory(tree: Tree) {
  const data = JSON.parse(tree.read(inventory));
  // Historical trees used a flat inventory covering all packages. Keep the
  // original scope when replaying their checks, including the base CI corpus.
  const cratesIo = data.registry === "crates-io";
  const packages: Packages = cratesIo ? data.packages : data;
  return { cratesIo, packages };
}

// https://doc.rust-lang.org/cargo/reference/workspaces.html#the-package-table
function inheritedPublish(file: string, pkg: Package, manifests: Map<string, Manifest>) {
  if (pkg.workspace !== undefined) {
    const root = path.join(path.dirname(file), pkg.workspace, "Cargo.toml");
    return manifests.get(root)?.workspace?.package?.publish;
  }
  for (let dir = path.dirname(file); ; dir = path.dirname(dir)) {
    const workspace = manifests.get(path.join(dir, "Cargo.toml"))?.workspace;
    if (workspace || dir === ".") return workspace?.package?.publish;
  }
}

// Cargo permits crates.io by default. Only a definite opt-out is exempt.
// https://doc.rust-lang.org/cargo/reference/manifest.html#the-publish-field
function publishesToCratesIo(file: string, pkg: Package, manifests: Map<string, Manifest>) {
  // Cargo metadata reports an empty publish list for a versionless package.
  if (pkg.version === undefined && pkg.publish === undefined) return false;
  let publish = pkg.publish;
  if (typeof publish === "object" && !Array.isArray(publish)) {
    if (publish.workspace !== true) return true;
    publish = inheritedPublish(file, pkg, manifests);
  }
  return Array.isArray(publish) ? publish.includes("crates-io") : publish !== false;
}

// Workspace globs miss excluded packages and standalone test consumers.
function packages(tree: Tree, cratesIo: boolean, errors: string[]) {
  const manifests = new Map<string, Manifest>();
  for (const file of tree.files) {
    if (!/(^|\/)Cargo\.toml$/i.test(file)) continue;
    if (tree.symlinks.has(file)) {
      errors.push(`Cargo manifest must be a regular file: ${file}`);
      continue;
    }
    manifests.set(file, Bun.TOML.parse(tree.read(file)));
  }
  const names = new Map<string, string>();
  for (const [file, manifest] of manifests) {
    const pkg = manifest.package ?? manifest.project;
    if (pkg && (!cratesIo || publishesToCratesIo(file, pkg, manifests)))
      names.set(file, pkg.name);
  }
  return names;
}

export function checkCargoPackages(before: Tree, after: Tree): string[] {
  if (!after.files.has(inventory) || after.symlinks.has(inventory))
    return [`Missing regular Cargo package inventory: ${inventory}`];

  const errors: string[] = [];
  const current = readInventory(after);
  const prior = before.files.has(inventory) ? readInventory(before) : undefined;
  if (prior?.cratesIo && !current.cratesIo)
    return ["The Cargo package inventory must target crates-io."];
  const existing = packages(before, current.cratesIo, errors);
  const active = packages(after, current.cratesIo, errors);
  const approved = prior?.packages ?? Object.fromEntries(existing);
  for (const [file, name] of active) {
    // Only historical inventories allowed unchanged, unlisted packages.
    if (!current.cratesIo && !approved[file] && existing.get(file) === name)
      continue;
    // Private packages listed under the old policy carry no publication grant.
    const privateUntilMigration =
      prior && !prior.cratesIo && current.cratesIo &&
      before.files.has(file) && !existing.has(file);
    if (
      !name || privateUntilMigration ||
      current.packages[file] !== name || approved[file] !== name
    )
      errors.push(
        `${file}: unapproved Cargo package "${name}". Use a module or feature in an existing package. See specs/repository/README.md#cargo-packages.`,
      );
  }
  // Retiring or unpublishing a package also retires its approval. A separate
  // policy PR may preapprove an identity before enabling publication.
  for (const file of Object.keys(current.packages)) {
    if (existing.has(file) && !active.has(file) && !after.symlinks.has(file))
      errors.push(`Remove the retired package ${file} from ${inventory}.`);
  }
  return errors;
}
