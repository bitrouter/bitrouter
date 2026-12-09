import { dirname, relative } from "node:path";
import { output } from "./process";

interface Member {
  name: string;
  manifest_path: string;
  dependencies: { path?: string | null }[];
}
export interface Workspace {
  workspace_root: string;
  packages: Member[];
}

const workspaceInput = /^(Cargo\.(toml|lock)|rust-toolchain(\.toml)?|\.cargo\/config(\.toml)?)$/;
const crateInput = /\.rs$|(^|\/)Cargo\.(toml|lock)$/;

function readWorkspace(): Workspace {
  return JSON.parse(output("cargo", ["metadata", "--locked", "--no-deps", "--format-version", "1"]));
}

export function rustChecks(paths: string[] | null, loadWorkspace = readWorkspace) {
  const inputs = paths?.filter(path => workspaceInput.test(path) || crateInput.test(path));
  if (inputs?.length === 0) return { crates: [], gatewayBuild: false };
  const workspace = loadWorkspace();
  const members = workspace.packages.map(pkg => ({
    name: pkg.name,
    dir: relative(workspace.workspace_root, dirname(pkg.manifest_path)),
    dependencies: pkg.dependencies.flatMap(dep =>
      dep.path ? [relative(workspace.workspace_root, dep.path)] : [],
    ),
  })).sort((a, b) => b.dir.length - a.dir.length);
  const selected = new Set<string>();
  let all = paths === null;
  for (const path of inputs ?? []) {
    if (workspaceInput.test(path)) {
      all = true;
      break;
    }
    const owner = members.find(member => path.startsWith(member.dir + "/"));
    // An old path can lose its owner when a crate is moved or removed.
    if (!owner) {
      all = true;
      break;
    }
    selected.add(owner.name);
  }
  const crates = members.filter(member => all || selected.has(member.name));

  // Keep the existing gateway dependency and link checks for changes to its
  // local dependencies. The strict package matrix itself checks only owners.
  const byDir = new Map(members.map(member => [member.dir, member]));
  const gateway = members.find(member => member.name === "bitrouter");
  const gatewayDirs = new Set(gateway ? [gateway.dir] : []);
  for (const dir of gatewayDirs) {
    for (const dep of byDir.get(dir)?.dependencies ?? []) gatewayDirs.add(dep);
  }
  return {
    crates: crates.map(member => member.name).sort(),
    gatewayBuild: crates.some(member => gatewayDirs.has(member.dir)),
  };
}
