import { expect, test } from "bun:test";
import { execFileSync } from "node:child_process";
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { snapshot } from "./fixture";
import { checkTrackedFiles } from "./tracked-files";

test("ignore rules and standalone Python files are checked against the candidate Git tree", () => {
  const dir = mkdtempSync(join(tmpdir(), "hygiene-test-"));
  try {
    const git = (...args: string[]) =>
      execFileSync("git", ["-C", dir, ...args], { encoding: "utf8" }).trim();
    git("init", "-q");
    const files = {
      "nested/.gitignore": "*.out\n!keep.out\n",
      "nested/keep.out": "",
      "nested/cache.out": "",
      "runner.pyi": "",
      "example.rst": "",
    };
    mkdirSync(join(dir, "nested"));
    for (const [path, body] of Object.entries(files))
      writeFileSync(join(dir, path), body);
    git("add", "-f", ".");
    const ref = git("write-tree");
    writeFileSync(join(dir, "nested/.gitignore"), "");
    expect(
      checkTrackedFiles(
        ref,
        snapshot(files),
        git("rev-parse", "--absolute-git-dir"),
      ).sort(),
    ).toEqual([
      "Standalone Python file: runner.pyi",
      "Tracked file matches .gitignore: nested/cache.out",
    ]);
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
