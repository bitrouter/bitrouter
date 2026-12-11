import { expect, test } from "vitest";
import { mkdtemp, rm, writeFile, symlink, access } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import {
  createRepairProject, createFollowup, verifyRepairProject, clientEnvironment, clientArguments,
} from "./real-client-harness";

test("real-client smoke uses an isolated environment and native full-history Responses configuration", () => {
  const env = clientEnvironment("/synthetic-only", "http://127.0.0.1:4356", "local-placeholder");
  expect(env.HOME).toBe("/synthetic-only/home");
  expect(env.CODEX_HOME).toBe("/synthetic-only/codex");
  expect(env.ANTHROPIC_API_KEY).toBe("local-placeholder");
  for (const key of ["DEEPSEEK_BEHAVIOR_API_KEY", "OPENAI_API_KEY", "ANTHROPIC_AUTH_TOKEN", "NODE_OPTIONS"])
    expect(env[key]).toBeUndefined();
  const codex = clientArguments("codex", "http://127.0.0.1:4356", "/test/node", "synthetic prompt");
  expect(codex).toContain("disable_response_storage=true");
  expect(codex).toContain('model_providers.bitrouter.wire_api="responses"');
  expect(codex).toContain("--ignore-user-config");
  expect(codex).not.toContain("--dangerously-bypass-approvals-and-sandbox");
  const claude = clientArguments("claude-code", "http://127.0.0.1:4356", "/test/node", "synthetic prompt");
  expect(claude).toContain("--bare");
  expect(claude).toContain("--restricted");
  expect(claude).toContain("--strict-mcp-config");
  expect(claude).not.toContain("--dangerously-skip-permissions");
});

test("synthetic repair workflow fails deliberately, repairs, then requires a fresh followup", async () => {
  const root = await mkdtemp(join(tmpdir(), "bitrouter-client-selfcheck-"));
  try {
    const project = await createRepairProject(root);
    await expect(verifyRepairProject(project)).rejects.toThrow("MARKER_MISMATCH");
    await writeFile(join(root, "answer.json"), JSON.stringify({ marker: project.marker, followup: "" }));
    await verifyRepairProject(project);
    await createFollowup(project);
    await expect(verifyRepairProject(project)).rejects.toThrow("FOLLOWUP_MISMATCH");
    expect(project.followup).not.toBe(project.marker);
    // Test errors use fixed labels, not assertion actual/expected diagnostics.
    // Neither test source embeds a marker or prints the value it compares.
    for (const name of ["repair.test.cjs", "followup.test.cjs"]) {
      const source = project.fixtures.get(name)!;
      expect(source).not.toContain(project.marker);
      expect(source).not.toContain(project.followup);
      expect(source).not.toMatch(/assert|console|process\.stdout|process\.stderr/);
      expect(source).toContain('throw new Error("MARKER_MISMATCH")');
    }
    expect(project.fixtures.get("followup.test.cjs")).toContain('throw new Error("FOLLOWUP_MISMATCH")');
    await writeFile(join(root, "answer.json"), JSON.stringify({
      marker: project.marker, followup: project.followup,
    }));
    await verifyRepairProject(project);
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

test("host verification never executes client-edited answers or tests", async () => {
  const root = await mkdtemp(join(tmpdir(), "bitrouter-client-data-only-"));
  try {
    const project = await createRepairProject(root);
    const sentinel = join(root, "HOST_CODE_EXECUTED");
    const code = `require("node:fs").writeFileSync(${JSON.stringify(sentinel)}, "executed");`;
    await writeFile(join(root, "answer.json"), code);
    await expect(verifyRepairProject(project)).rejects.toThrow("JSON data only");
    await writeFile(join(root, "answer.json"), JSON.stringify({ marker: code, followup: "" }));
    await expect(verifyRepairProject(project)).rejects.toThrow("MARKER_MISMATCH");
    await writeFile(join(root, "answer.json"), JSON.stringify({ marker: project.marker, followup: "" }));
    await writeFile(join(root, "repair.test.cjs"), code);
    await expect(verifyRepairProject(project)).rejects.toThrow("immutable fixture changed");
    await expect(access(sentinel)).rejects.toThrow();
  } finally {
    await rm(root, { recursive: true, force: true });
  }
});

for (const name of ["answer.json", "seed.txt", "repair.test.cjs"]) {
  test(`host verification rejects a client-created symlink: ${name}`, async () => {
    const root = await mkdtemp(join(tmpdir(), "bitrouter-client-symlink-"));
    try {
      const project = await createRepairProject(join(root, "workspace"));
      const outside = join(root, "outside.json");
      await writeFile(outside, JSON.stringify({ marker: project.marker, followup: "" }));
      await rm(join(project.workspace, name));
      await symlink(outside, join(project.workspace, name));
      await expect(verifyRepairProject(project)).rejects.toThrow("regular file");
    } finally {
      await rm(root, { recursive: true, force: true });
    }
  });
}
