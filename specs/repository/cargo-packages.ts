import type { Tree } from "./tree";

const inventory = "specs/repository/cargo-packages.json";

function readInventory(tree: Tree): Record<string, string> {
  return JSON.parse(tree.read(inventory));
}

// Workspace globs miss excluded packages and standalone test consumers.
function manifests(tree: Tree, errors: string[]): Map<string, string> {
  const names = new Map<string, string>();
  for (const file of tree.files) {
    if (!/(^|\/)Cargo\.toml$/i.test(file)) continue;
    if (tree.symlinks.has(file)) {
      errors.push(`Cargo manifest must be a regular file: ${file}`);
      continue;
    }
    const manifest = Bun.TOML.parse(tree.read(file)) as {
      package?: { name: string };
      project?: { name: string };
    };
    const pkg = manifest.package ?? manifest.project;
    if (pkg) names.set(file, pkg.name);
  }
  return names;
}

export function checkCargoPackages(before: Tree, after: Tree): string[] {
  if (!after.files.has(inventory) || after.symlinks.has(inventory))
    return [`Missing regular Cargo package inventory: ${inventory}`];

  const errors: string[] = [];
  const current = readInventory(after);
  const existing = manifests(before, errors);
  // Bootstrap from the actual base packages until the inventory lands.
  // A candidate's own edit cannot authorize a new package in the same PR.
  const approved = before.files.has(inventory)
    ? readInventory(before)
    : Object.fromEntries(existing);
  const active = manifests(after, errors);
  for (const [file, name] of active) {
    // These two packages may disappear without an inventory edit. Checking
    // the base identity prevents their names or paths from becoming slots.
    if (
      (name === "bitrouter-guardrails" || name === "bitrouter-skills") &&
      existing.get(file) === name
    )
      continue;
    if (!name || current[file] !== name || approved[file] !== name)
      errors.push(
        `${file}: unapproved Cargo package "${name}". Use a module or feature in an existing package. See specs/repository/README.md#cargo-packages.`,
      );
  }
  // A stale entry would allow the retired crate to return without review.
  for (const file of Object.keys(current)) {
    if (before.files.has(file) && !active.has(file) && !after.symlinks.has(file))
      errors.push(`Remove the retired package ${file} from ${inventory}.`);
  }
  return errors;
}
