import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { basename, dirname, join } from "node:path";
import { git, type Tree } from "./tree";

// Git interprets nested ignore files, negations and directory patterns. Give it
// the candidate's index and ignore files even when the working copy differs.
export function checkTrackedFiles(
  ref: string,
  tree: Tree,
  gitDir = git("rev-parse", "--absolute-git-dir").trim(),
): string[] {
  const errors = [...tree.files]
    .filter((file) => /\.py[icw]?$/.test(file))
    .map((file) => "Standalone Python file: " + file);
  const dir = mkdtempSync(join(tmpdir(), "bitrouter-index-"));
  try {
    const worktree = join(dir, "tree");
    mkdirSync(worktree);
    for (const file of tree.files) {
      if (basename(file) !== ".gitignore" || tree.symlinks.has(file)) continue;
      const dest = join(worktree, file);
      mkdirSync(dirname(dest), { recursive: true });
      writeFileSync(dest, tree.read(file));
    }
    const options = {
      cwd: worktree,
      encoding: "utf8" as const,
      env: {
        ...process.env,
        GIT_DIR: gitDir,
        GIT_WORK_TREE: worktree,
        GIT_INDEX_FILE: join(dir, "index"),
      },
    };
    execFileSync("git", ["read-tree", ref], options);
    const ignored = execFileSync(
      "git",
      ["ls-files", "-ci", "-z", "--exclude-per-directory=.gitignore"],
      options,
    );
    for (const file of ignored.split("\0").filter(Boolean))
      errors.push("Tracked file matches .gitignore: " + file);
    return errors;
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}
