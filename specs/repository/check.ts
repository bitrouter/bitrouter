import { spawnSync } from "node:child_process";
import { appendFileSync } from "node:fs";
import { admission, newlyDeferred } from "./admission";
import { checkCargoPackages } from "./cargo-packages";
import { checkLayout } from "./layout";
import { git, readTree } from "./tree";
import { checkTrackedFiles } from "./tracked-files";
import { checkPublication } from "./publication";

const [mode, baseArg, treeArg] = process.argv.slice(2);
if (mode && (mode !== "--trees" || !baseArg || !treeArg))
  throw new Error("Usage: check.ts [--trees BASE CANDIDATE]");
const base = baseArg ?? "HEAD";
const candidate = treeArg ?? git("write-tree").trim();
const before = readTree(base);
const after = readTree(candidate);
const errors = [
  ...checkCargoPackages(before, after),
  ...checkLayout(after),
  ...checkTrackedFiles(candidate, after),
  ...checkPublication(after),
  ...newlyDeferred(before, after),
];
const changes = git(
  "diff",
  "--name-only",
  "--no-renames",
  "-z",
  base,
  candidate,
)
  .split("\0")
  .filter(Boolean);
const summary = admission(before, after, changes);
if (summary.length) {
  console.log(summary.join("\n"));
  if (process.env.GITHUB_STEP_SUMMARY) {
    const escaped = summary
      .join("\n")
      .replaceAll("&", "&amp;")
      .replaceAll("<", "&lt;")
      .replaceAll(">", "&gt;");
    appendFileSync(
      process.env.GITHUB_STEP_SUMMARY,
      `### Specification admission\n\n<pre>${escaped}</pre>\n`,
    );
  }
}
if (errors.length) {
  console.error(errors.join("\n"));
  process.exit(1);
}
const tests = spawnSync(process.execPath, ["test", import.meta.dir], {
  stdio: "inherit",
});
process.exit(tests.status ?? 1);
