import { expect, test } from "bun:test";
import { snapshot } from "./fixture";
import { checkPublication } from "./publication";

const site = {
  repository: "example/product-handbook",
  homepage: "product.example",
  documentationHost: "guide.product.example",
  dispatchSecret: "HANDBOOK_DISPATCH_KEY",
};
const check = (files: Record<string, string>) =>
  checkPublication(snapshot(files), site);
test("a downstream consumer cannot supply a contract, checkout, fixture, package or release step", () => {
  const links = {
    "specs/protocol/sample/README.md":
      "[Wire format][wire]\n[wire]: https://product.example/docs/wire",
    "skills/sample/SKILL.md": "Use the definition in product-handbook.",
    "src/cli.rs": 'include_str!("../../product-handbook/config.json")',
    "Cargo.toml":
      'lib = { git = "ssh://git@github.com/example/product-handbook.git" }',
    ".gitmodules": "url = git@github.com:example/product-handbook.git",
    "package.json":
      '{"dependencies":{"example":"github:example/product-handbook"}}',
    ".github/workflows/release.yml": "repository: example/product-handbook",
    "scripts/publish": "token = HANDBOOK_DISPATCH_KEY",
    "schema.json":
      '{"$ref":"https://raw.githubusercontent.com/example/product-handbook/main/schema.json"}',
    "src/more.rs": "https://GUIDE.PRODUCT.EXAMPLE/reference",
    "README.md": "![diagram](https://product.example/docs/figure.svg)",
  };
  expect(
    check(links)
      .map((e) => e.split(":")[0])
      .sort(),
  ).toEqual(Object.keys(links).sort());
});
test("reader discovery, provider metadata and unrelated upstreams can coexist with a forbidden feed", () => {
  const files = {
    "README.md": "[Website](https://product.example)",
    "specs/behavior/router/README.md":
      "[API](https://api.product.example/v1) and [upstream](https://another.example/docs).",
    "registry/providers/sample.yaml":
      "doc_url: https://guide.product.example\nmetadata:\n  privacy_policy_url: https://product.example/legal/privacy\n",
    "dist/registry/providers.json": JSON.stringify({
      observations: [{ source_url: "https://guide.product.example" }],
    }),
    ".codex-plugin/plugin.json": JSON.stringify({
      homepage: "https://product.example",
    }),
  };
  expect(check(files)).toEqual([]);
  expect(
    check({ "README.md": "![website](https://product.example)" }),
  ).toHaveLength(1);
  expect(check({ "README.md": "`curl https://product.example`" })).toHaveLength(
    1,
  );
  const path = "registry/providers/sample.yaml";
  expect(
    check({
      ...files,
      [path]:
        files[path] +
        "feeds:\n  - url: https://guide.product.example/catalog\n",
    }),
  ).toEqual([
    path +
      ": use an upstream source instead of https://guide.product.example/catalog",
  ]);
});
test("a symlink into a sibling documentation checkout fails even when Git skips its contents", () => {
  const tree = snapshot({
    "references/guide": "../product-handbook/reference",
  });
  tree.symlinks.add("references/guide");
  tree.matchingText = () => [];
  expect(checkPublication(tree, site)).toHaveLength(1);
});

test("the in-repository website can publish its own URLs without becoming a product input", () => {
  expect(check({
    "website/astro.config.mjs": 'site: "https://product.example"',
    "website/src/pages/index.astro": '<a href="https://product.example">Labs</a>',
  })).toEqual([]);
  expect(check({
    "website/src/data.ts": 'fetch("https://product.example/catalog")',
  })).toHaveLength(1);
  expect(check({
    "website/package.json": '{"dependencies":{"old":"github:example/product-handbook"}}',
  })).toHaveLength(1);
});
