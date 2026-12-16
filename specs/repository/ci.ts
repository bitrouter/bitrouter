import { execFileSync } from "node:child_process";
import { cpSync, mkdirSync, mkdtempSync, readdirSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { git } from "./tree";

const base = process.env.BASE_SHA;
if (!base) throw new Error("BASE_SHA is required");
const entry = "specs/repository/check.ts";
// An explicit candidate tree lets local checks exercise CI without committing.
const candidate = process.argv[2] ?? "HEAD";
const args = ["--trees", base, candidate];
// Run the base regression corpus against the candidate implementation, not
// obsolete ownership rules against newly admitted content.
if (
  git("ls-tree", base, "--", entry) &&
  git("diff", "--name-only", base, candidate, "--", "specs/repository")
) {
  const dir = mkdtempSync(join(tmpdir(), "bitrouter-base-"));
  try {
    for (const [name, ref] of [["base", base], ["candidate", candidate]]) {
      const archive = join(dir, name + ".tar");
      git("archive", "--format=tar", "--output", archive, ref, "specs/repository");
      const target = join(dir, name);
      mkdirSync(target);
      execFileSync("tar", ["-xf", archive, "-C", target], { stdio: "inherit" });
    }
    const before = join(dir, "base/specs/repository");
    const after = join(dir, "candidate/specs/repository");
    // Release tests read the checked-out workflows and manifests, so the
    // candidate suite runs them from the complete checkout below.
    const tests = readdirSync(before).filter(
      (file) => file.endsWith(".test.ts") && file !== "release.test.ts",
    );
    for (const file of tests) cpSync(join(before, file), join(after, file));
    execFileSync(process.execPath, ["test", ...tests.map((file) => join(after, file))], {
      stdio: "inherit",
      env: { ...process.env, GITHUB_STEP_SUMMARY: "" },
    });
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}
execFileSync(process.execPath, [entry, ...args], { stdio: "inherit" });
