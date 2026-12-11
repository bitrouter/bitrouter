import { expect, test } from "bun:test";
import { checkLayout } from "./layout";
import { snapshot } from "./fixture";

const entry = "Project ID: `sample`\n\nCoverage: TODO verify stable output.";
function projectAt(name: string) {
  return {
    "specs/README.md": `[Example](behavior/${name}/README.md)`,
    [`specs/behavior/${name}/README.md`]: entry,
  };
}

test("ownership follows a project and survives renaming its directory", () => {
  for (const name of ["alpha", "beta"])
    expect(checkLayout(snapshot(projectAt(name)))).toEqual([]);
});

test("a protocol declares its version at its entry even when verified elsewhere", () => {
  const file = "specs/protocol/example/README.md";
  const files = {
    "specs/README.md": "[Example](protocol/example/README.md)",
    "specs/protocol/example/contract.test.ts": "test('round trip', roundTrip);",
    [file]: "Project ID: `sample`\nCoverage: [cases](contract.test.ts)",
  };
  expect(checkLayout(snapshot(files))).toContain(
    `Protocol entry needs a versioned contract in its Status line: ${file}`,
  );
  files[file] += "\nStatus: proposed, `sample/1.0.0-beta.1`.";
  expect(checkLayout(snapshot(files))).toEqual([]);
});

test("a package name or README filename alone cannot admit a design note", () => {
  const tree = snapshot({
    "Cargo.toml": '[workspace]\nmembers = ["crates/*"]',
    "crates/sample/Cargo.toml": '[package]\nname = "sample"',
    "crates/sample/README.md": "Package documentation.",
    "crates/sample/notes/README.md": "Plan.",
  });
  expect(checkLayout(tree)).toEqual([
    "Document has no repository or distribution role: crates/sample/notes/README.md",
  ]);
});

test("supporting material must be reachable within its project and links resolve", () => {
  const files = projectAt("alpha");
  const root = "specs/behavior/alpha";
  const tree = snapshot({
    ...files,
    [root + "/README.md"]: entry + "\n[example](case.md#example)",
    [root + "/case.md"]: "## Changed heading\n",
    [root + "/orphan.json"]: "{}",
  });
  expect(checkLayout(tree)).toEqual(
    expect.arrayContaining([
      expect.stringContaining("Missing heading"),
      expect.stringContaining("Unreferenced project material"),
    ]),
  );
  expect(
    checkLayout(
      snapshot({
        ...files,
        [root + "/README.md"]: entry + "\n[example](case.md#worked-example)",
        [root + "/case.md"]: "## *Worked* example\n",
      }),
    ),
  ).toEqual([]);
});

test("root display assets need a real README image or link", () => {
  const asset = "assets/current.png";
  const page = "![example][shot]\n\n[shot]: assets/current.png";
  expect(checkLayout(snapshot({ [asset]: "", "README.md": page }))).toEqual([]);
  expect(
    checkLayout(snapshot({ [asset]: "", "README.md": "`assets/current.png`" })),
  ).toContain(`Root asset has no README use: ${asset}`);
});

test("GitHub user guides are plain Markdown, indexed and link checked", () => {
  const files = {
    "docs/README.md": "# User guides\n[Start](quickstart.md#first-request)",
    "docs/quickstart.md": "# Quickstart\n## First request\n[Reference](../specs/README.md)",
    "specs/README.md": "# Specifications",
  };
  expect(checkLayout(snapshot(files))).toEqual([]);
  expect(checkLayout(snapshot({
    ...files,
    "docs/orphan.md": "# An unindexed guide",
  }))).toContain("Unindexed user guide: docs/orphan.md");
  expect(checkLayout(snapshot({
    ...files,
    "docs/quickstart.md": "# Quickstart\n[Missing](missing.md)",
  }))).toEqual(expect.arrayContaining([
    "Missing heading in docs/README.md: quickstart.md#first-request",
    "Broken link in docs/quickstart.md: missing.md",
  ]));
  expect(checkLayout(snapshot({
    ...files,
    "docs/interactive.mdx": "# Framework-dependent content",
  }))).toContain("User guides must be plain Markdown: docs/interactive.mdx");
});

test("Labs articles have a website role without admitting arbitrary repository notes", () => {
  expect(checkLayout(snapshot({
    "website/src/content/notes/routing.md": "# Routing research",
    "website/public/llms.txt": "# BitRouter Labs",
  }))).toEqual([]);
  expect(checkLayout(snapshot({
    "website/plans/migration.md": "# A development plan",
  }))).toContain("Document has no repository or distribution role: website/plans/migration.md");
});
