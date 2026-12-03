import { expect, test } from "bun:test";
import { reconcile } from "./spec-label";

function fixture(
  base: string | undefined,
  head: string | undefined,
  labels: string[],
  truncated = false,
) {
  const result = (sha: string | undefined) => ({
    truncated,
    tree: sha ? [{ path: "specs", sha }] : [],
  });
  const responses: Record<string, unknown> = {
    "pulls/42": {
      base: { sha: "tip" },
      head: { sha: "head" },
      labels: labels.map((name) => ({ name })),
    },
    "compare/tip...head?per_page=1": { merge_base_commit: { sha: "ancestor" } },
    "git/trees/ancestor": result(base),
    "git/trees/head": result(head),
  };
  const writes: unknown[][] = [];
  return {
    writes,
    run: () =>
      reconcile(
        "42",
        async <T>(path: string) => {
          if (!Object.hasOwn(responses, path))
            throw new Error("Unexpected request " + path);
          return responses[path] as T;
        },
        async (...args) => {
          writes.push(args);
        },
      ),
  };
}
test("spec label follows additions, edits and removals relative to the merge base", async () => {
  for (const [old, next] of [
    [undefined, "a"],
    ["a", "b"],
    ["a", undefined],
  ]) {
    const pr = fixture(old, next, ["other"]);
    await pr.run();
    expect(pr.writes).toEqual([
      ["issues/42/labels", "POST", { labels: ["spec-change"] }],
    ]);
  }
  const reverted = fixture("a", "a", ["spec-change", "other"]);
  await reverted.run();
  expect(reverted.writes).toEqual([["issues/42/labels/spec-change", "DELETE"]]);
});
test("label reconciliation is idempotent and never acts on an incomplete tree", async () => {
  const already = fixture("a", "b", ["spec-change"]);
  await already.run();
  expect(already.writes).toEqual([]);
  const neither = fixture(undefined, undefined, []);
  await neither.run();
  expect(neither.writes).toEqual([]);
  const incomplete = fixture("a", "b", [], true);
  await expect(incomplete.run()).rejects.toThrow("Incomplete root tree");
  expect(incomplete.writes).toEqual([]);
});
