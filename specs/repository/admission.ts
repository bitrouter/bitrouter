import { project, projectRoot } from "./layout";
import type { Tree } from "./tree";

export function contracts(tree: Tree) {
  const ids = new Map<string, string>();
  for (const file of tree.files) {
    if (!file.startsWith("specs/protocol/") || !file.endsWith(".md")) continue;
    const status = tree
      .read(file)
      .split("\n")
      .find((line) => line.startsWith("Status:"));
    const identifier = status?.match(
      /`([a-z][a-z0-9-]*\/\d+\.\d+\.\d+(?:[-+][a-z0-9.+-]+)?)`/i,
    )?.[1];
    if (!identifier) continue;
    if (ids.has(identifier))
      throw new Error(
        `Multiple documents claim contract ${identifier}: ${ids.get(identifier)}, ${file}`,
      );
    ids.set(identifier, file);
  }
  return ids;
}

function inventory(tree: Tree) {
  const projects = new Map<string, NonNullable<ReturnType<typeof project>>>();
  for (const file of tree.files) {
    const root = projectRoot(file);
    if (root && file === root + "/README.md") {
      const entry = project(tree, root);
      if (entry?.id) projects.set(entry.id, entry);
    }
  }
  return projects;
}

export function admission(
  base: Tree,
  candidate: Tree,
  changed: string[],
): string[] {
  const summary: string[] = [];
  const before = inventory(base),
    after = inventory(candidate);
  for (const [id, old] of before) {
    const next = after.get(id);
    if (!next) summary.push(`Retire project ${id}`);
    else {
      if (old.entry !== next.entry)
        summary.push(`Move project ${id}: ${old.entry} -> ${next.entry}`);
      if (!old.deferred && next.deferred)
        summary.push(`Defer existing coverage for ${id}`);
      for (const evidence of old.evidence) {
        if (!next.evidence.includes(evidence))
          summary.push(
            `Review removed or relocated coverage for ${id}: ${evidence}`,
          );
      }
    }
  }
  for (const id of after.keys())
    if (!before.has(id)) summary.push(`Admit project ${id}`);
  const oldContracts = contracts(base),
    newContracts = contracts(candidate);
  for (const id of oldContracts.keys())
    if (!newContracts.has(id)) summary.push(`Retire contract identifier ${id}`);
  for (const id of newContracts.keys())
    if (!oldContracts.has(id)) summary.push(`Admit contract identifier ${id}`);
  for (const file of changed.filter((f) => f.startsWith("specs/"))) {
    const action = !candidate.files.has(file)
      ? "Remove"
      : base.files.has(file)
        ? "Modify"
        : "Add";
    summary.push(`${action} ${file}`);
  }
  return summary;
}

/** The initial migration may record inherited gaps. Later projects must bring evidence. */
export function newlyDeferred(base: Tree, candidate: Tree): string[] {
  const before = inventory(base);
  if (!before.has("repository")) return [];
  const errors: string[] = [];
  for (const [id, entry] of inventory(candidate)) {
    if (entry.deferred && !before.get(id)?.deferred) {
      errors.push(
        `New or previously verified project needs executable evidence: ${id}`,
      );
    }
  }
  return errors;
}
