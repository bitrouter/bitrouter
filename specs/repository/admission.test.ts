import { expect, test } from "bun:test";
import { admission, contracts, newlyDeferred } from "./admission";
import { snapshot } from "./fixture";

const doc =
  "Status: proposed, `sample/1.0.0-beta.1`.\nProject ID: `sample`\nCoverage: [cases](checks.test.ts)";
const old = "specs/protocol/alpha/README.md";

test("retiring an entire project is visible even after index and tests disappear", () => {
  const changes = admission(snapshot({ [old]: doc }), snapshot({}), [old]);
  expect(changes).toContain("Retire project sample");
  expect(changes).toContain("Retire contract identifier sample/1.0.0-beta.1");
});

test("moving an entry preserves identity and exposes removed test coverage", () => {
  const next = "specs/protocol/beta/README.md";
  const changes = admission(
    snapshot({ [old]: doc }),
    snapshot({
      [next]: doc.replace(
        "[cases](checks.test.ts)",
        "TODO exercise a retained value.",
      ),
    }),
    [old, next],
  );
  expect(changes).toContain("Defer existing coverage for sample");
  expect(changes.some((line) => line.startsWith("Move project sample"))).toBe(
    true,
  );
  expect(changes.some((line) => line.startsWith("Retire"))).toBe(false);
});

test("two documents cannot own the same protocol identifier", () => {
  expect(() =>
    contracts(snapshot({ [old]: doc, "specs/protocol/beta/README.md": doc })),
  ).toThrow("Multiple documents");
});

test("migration debt can move but a new project cannot inherit an unrelated TODO", () => {
  const rules = { "specs/repository/README.md": "Project ID: `governance`" };
  const deferred =
    "Project ID: `existing`\nCoverage: TODO exercise denied input.";
  const before = snapshot({ ...rules, "specs/behavior/a/README.md": deferred });
  const after = snapshot({ ...rules, "specs/behavior/b/README.md": deferred });
  expect(newlyDeferred(before, after)).toEqual([]);
  expect(newlyDeferred(snapshot(rules), after)).toHaveLength(1);
});
