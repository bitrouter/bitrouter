import { execFileSync } from "node:child_process";

export interface Tree {
  files: Set<string>;
  read(path: string): string;
  symlinks: Set<string>;
  matchingText(terms: string[]): string[];
}

export function git(...args: string[]): string {
  return execFileSync("git", args, {
    encoding: "utf8",
    maxBuffer: 64 * 1024 * 1024,
  });
}

/** Read blobs from the specified Git tree, including staged-only content. */
export function readTree(ref: string): Tree {
  const files = new Set<string>();
  const symlinks = new Set<string>();
  const objects = new Map<string, string>();
  for (const line of git("ls-tree", "-rz", "--full-tree", ref)
    .split("\0")
    .filter(Boolean)) {
    const split = line.indexOf("\t");
    const [mode, , oid] = line.slice(0, split).split(" ");
    const path = line.slice(split + 1);
    files.add(path);
    objects.set(path, oid);
    if (mode === "120000") symlinks.add(path);
  }
  const cache = new Map<string, string>();
  return {
    files,
    symlinks,
    matchingText(terms) {
      try {
        // Match the requested Git blobs, including staged edits. Git skips binary files.
        const result = git(
          "grep",
          "-IlizF",
          ...terms.flatMap((term) => ["-e", term]),
          ref,
          "--",
        );
        return result
          .split("\0")
          .filter(Boolean)
          .map((hit) => hit.slice(ref.length + 1));
      } catch (error) {
        if ((error as { status?: number }).status === 1) return [];
        throw error;
      }
    },
    read(path) {
      const oid = objects.get(path);
      if (!oid) throw new Error(`Missing tracked file: ${path}`);
      if (!cache.has(oid)) cache.set(oid, git("cat-file", "blob", oid));
      return cache.get(oid)!;
    },
  };
}
