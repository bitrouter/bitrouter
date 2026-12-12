import { expect, test } from "bun:test";
import { readdirSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

const output = new URL("./dist/", import.meta.url);
const read = (name: string) => readFileSync(new URL(name, output), "utf8");

test("the Labs homepage is readable without JavaScript or a commercial backend", () => {
  const html = read("index.html");
  expect(html).toContain("BitRouter Labs");
  expect(html).toContain("OpenAI- and Anthropic-compatible inference gateway");
  expect(html).toContain("SpareInference");
  expect(html).toContain("https://github.com/bitrouter/bitrouter/tree/main/docs");
  expect(html).toContain('href="/index.md"');
  expect(html).not.toMatch(/<script\b|<iframe\b|<form\b/);
  expect(html).not.toMatch(/api\.bitrouter\.ai|cloud\.bitrouter\.ai|posthog|cal\.com/i);
  expect(html).toContain('href="#main"');
  expect(html).toMatch(/Decentralize\s*<span>intelligence\.<\/span>/);
  expect(html).toContain("Everyone should have access to machine intelligence");
});

test("discovery describes Labs and points to GitHub-only documentation", () => {
  const llms = read("llms.txt");
  expect(llms).toContain("# BitRouter Labs");
  expect(llms).toContain("https://github.com/bitrouter/bitrouter/blob/main/docs/README.md");
  expect(llms).toContain("https://spareinference.ai");
  expect(llms).not.toMatch(/bitrouter\.ai\/docs|\/mcp|cloud\.bitrouter/);
  expect(read("index.md")).toContain("# BitRouter Labs");
  expect(read("index.md")).toContain("Decentralize intelligence.");
  expect(read("index.md")).toContain("Everyone should have access to machine intelligence");
  expect(read("404.html")).toContain("Page not found");
  expect(read("404.html")).toContain("noindex, nofollow");
  expect(read("404.html")).not.toContain('rel="canonical"');
  expect(readdirSync(fileURLToPath(output))).not.toContain("docs");
  expect(readdirSync(fileURLToPath(output))).not.toContain("mcp");
});

test("builds default to noindex and publish only the Labs sitemap", () => {
  const indexable = process.env.SITE_INDEXABLE === "true";
  expect(read("index.html")).toContain(indexable ? "index, follow" : "noindex, nofollow");
  expect(read("robots.txt")).toContain(indexable ? "Allow: /" : "Disallow: /");
  expect(read("sitemap.xml")).not.toContain("/docs/");
});

test("the Pages artifact has no host-specific policies or legacy route shims", () => {
  const files = readdirSync(fileURLToPath(output));
  for (const name of ["_headers", "_redirects", "docs", "pricing", "models", "mcp"])
    expect(files).not.toContain(name);
  expect(read("404.html")).toContain("https://github.com/bitrouter/bitrouter/tree/main/docs");
});
