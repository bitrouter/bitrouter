import { expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { anthropicContract, anthropicFiles, difference, openaiContract } from "./contract";
import { issue, marker, verify, type Finding, type Report } from "./findings";

type Schemas = Record<string, unknown>;

function openai(schemas: Schemas) {
  const post = { requestBody: { $ref: "#/components/schemas/Request" } };
  const paths = Object.fromEntries(
    ["/chat/completions", "/responses", "/responses/compact", "/responses/input_tokens"].map(
      (path) => [path, { post }],
    ),
  );
  return openaiContract({ paths, components: { schemas } } as never);
}

const request = (properties: Schemas, rest: Schemas = {}) => ({
  Request: { type: "object", properties, ...rest },
});

test("an OpenAI diff names the schema and field that changed", () => {
  const before = openai(request({ store: { type: "boolean" } }, { required: ["input", "store"] }));
  const after = openai({
    ...request({ store: { type: "string" } }, { required: ["store"] }),
  });
  expect(difference(before, after)).toEqual([
    '- components/schemas/Request.properties.store.type = "boolean"',
    '- components/schemas/Request.required[] = "input"',
    '+ components/schemas/Request.properties.store.type = "string"',
  ]);
});

test("OpenAI prose, model names, one-value enums and unreachable schemas are not changes", () => {
  const before = openai({
    ...request({ model: { enum: ["a"] }, type: { type: "string", enum: ["x"], description: "old" } }),
    Unused: { type: "string" },
  });
  const after = openai(
    request({ model: { enum: ["a", "b"] }, type: { type: "string", const: "x", description: "new" } }),
  );
  expect(difference(before, after)).toEqual([]);
});

test("an OpenAI field named like documentation is still part of the contract", () => {
  const before = openai(request({}));
  const after = openai(request({ title: { type: "string" } }));
  expect(difference(before, after)).toContain(
    '+ components/schemas/Request.properties.title.type = "string"',
  );
});

test("recursive OpenAI schemas terminate and a missing operation fails", () => {
  expect(openai(request({ child: { $ref: "#/components/schemas/Request" } })).size).toBeGreaterThan(0);
  expect(() => openaiContract({ paths: {} })).toThrow("no longer documents");
});

function anthropic(messages: string, version = "2023-06-01") {
  const files: Record<string, string> = {
    [anthropicFiles.client]: `      'anthropic-version': '${version}',\n`,
    [anthropicFiles.messages]: messages,
    [anthropicFiles.beta]: "export type BetaRole = 'user';\n",
  };
  return anthropicContract((file) => files[file]);
}

test("an Anthropic diff names the declaration and the default API version", () => {
  const before = anthropic("export type Stop =\n  | 'a'\n  | 'b';\n");
  const after = anthropic(
    "/**\n * Prose\n */\nexport type Stop =\n  | 'a'\n  | 'b'\n  | 'c';\n",
    "2026-10-21",
  );
  expect(difference(before, after)).toEqual([
    "- default anthropic-version = 2023-06-01",
    "+ default anthropic-version = 2026-10-21",
    "+ messages Stop: | 'c'",
  ]);
});

test("Anthropic client code and model names are not changes, but nested fields are", () => {
  const types = "export interface Params {\n  a?: {\n    b: string;\n  };\n  c: number;\n}\n";
  const before = anthropic(`${types}export type Model =\n  | 'old';\n`);
  const after = anthropic(
    `export class Messages {\n  create() {}\n}\n${types.replace("b: string", "b: number")}export type Model =\n  | 'new';\n`,
  );
  expect(difference(before, after)).toEqual([
    "- messages Params > a: b: string",
    "+ messages Params > a: b: number",
  ]);
  expect(after.has("messages Params: c: number")).toBe(true);
});

const finding: Finding = {
  key: "stop-c",
  provider: "anthropic",
  kind: "breaking",
  title: "Messages reject the\nnew stop reason",
  upstream_change: "Seen in @anthropic-ai/sdk.",
  impact: "Parsing fails.",
  recommendation: "Accept it.",
  evidence: [{ file: "src/a.rs", line: 2, note: "closed enum" }],
  references: ["https://platform.claude.com/docs/en/api/messages"],
};
const report = (change: Partial<Finding> = {}): Report => ({
  findings: [{ ...finding, ...change }],
  no_action: [],
});
const lines = (file: string) => (file === "src/a.rs" ? 2 : undefined);

test("a report must cite code that exists and official references", () => {
  expect(() => verify(report(), lines)).not.toThrow();
  const evidence = (file: string, line: number) => ({ evidence: [{ file, line, note: "x" }] });
  expect(() => verify(report(evidence("src/a.rs", 3)), lines)).toThrow("does not exist");
  expect(() => verify(report(evidence("src/b.rs", 1)), lines)).toThrow("does not exist");
  expect(() => verify(report({ evidence: [] }), lines)).toThrow("without evidence");
  expect(() => verify(report({ key: "x --> y" }), lines)).toThrow("Malformed");
  for (const url of ["https://example.com/", "http://platform.claude.com/", "https://github.com/x/y"])
    expect(() => verify(report({ references: [url] }), lines)).toThrow("Unofficial");
  const twice = report();
  twice.findings.push(finding);
  expect(() => verify(twice, lines)).toThrow("Duplicate");
});

test("an issue carries its marker, pinned evidence and no mentions", () => {
  const { title, body, labels } = issue(
    finding,
    { repository: "anthropics/anthropic-sdk-typescript", from: "aaa", to: "bbb" },
    { repository: "bitrouter/bitrouter", sha: "ccc" },
  );
  expect(title).toBe("Messages reject the new stop reason");
  expect(labels).toEqual(["upstream-api", "bug"]);
  expect(body).toStartWith(marker("anthropic", "stop-c"));
  expect(body).toContain("https://github.com/bitrouter/bitrouter/blob/ccc/src/a.rs#L2");
  expect(body).toContain("https://github.com/anthropics/anthropic-sdk-typescript/compare/aaa...bbb");
  expect(body).not.toMatch(/@\w/);
});

test("the job that reads upstream text cannot write to GitHub", () => {
  const { permissions, jobs } = Bun.YAML.parse(
    readFileSync(".github/workflows/upstream-api.yml", "utf8"),
  ) as {
    permissions: Record<string, string>;
    jobs: Record<string, { permissions: Record<string, string> }>;
  };
  expect(permissions).toEqual({ contents: "read" });
  expect(jobs.analyze.permissions).toEqual({ contents: "read" });
  expect(JSON.stringify(jobs.analyze)).not.toMatch(/github\.token|GITHUB_TOKEN|APP_/);
  expect(jobs.publish.permissions).toEqual({ contents: "read", issues: "write" });
  expect(JSON.stringify(jobs.publish)).not.toContain("secrets.");
});
