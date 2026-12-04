import { execFileSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { git } from "./tree";

const base = process.env.BASE_SHA;
if (!base) throw new Error("BASE_SHA is required");
const entry = "specs/repository/check.ts";
const args = ["--trees", base, "HEAD"];
// The first migration has no checker on the base branch.
if (
  git("ls-tree", base, "--", entry) &&
  git("diff", "--name-only", base, "HEAD", "--", "specs/repository")
) {
  const dir = mkdtempSync(join(tmpdir(), "bitrouter-base-"));
  try {
    const archive = join(dir, "rules.tar");
    git(
      "archive",
      "--format=tar",
      "--output",
      archive,
      base,
      "specs/repository",
    );
    execFileSync("tar", ["-xf", archive, "-C", dir], { stdio: "inherit" });
    execFileSync(process.execPath, [join(dir, entry), ...args], {
      stdio: "inherit",
      env: { ...process.env, GITHUB_STEP_SUMMARY: "" },
    });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}
execFileSync(process.execPath, [entry, ...args], { stdio: "inherit" });
