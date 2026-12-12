import { expect, test } from "bun:test";
import { mkdtempSync, readFileSync, rmSync } from "node:fs";
import { spawnSync } from "node:child_process";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const workflow = Bun.YAML.parse(readFileSync(
  new URL("../.github/workflows/pages.yml", import.meta.url), "utf8",
));

test("Pages builds only main and relevant website changes without Cargo", () => {
  expect(workflow.on.push.branches).toEqual(["main"]);
  expect(workflow.on.push.paths).toEqual([
    "website/**", "package.json", "bun.lock", ".github/workflows/pages.yml",
  ]);
  expect(workflow.on).toHaveProperty("workflow_dispatch");
  expect(workflow.on).not.toHaveProperty("pull_request");
  expect(workflow.on).not.toHaveProperty("workflow_run");
  const build = workflow.jobs.build;
  expect(build.if).toBe("github.ref == 'refs/heads/main'");
  expect(build.env).toMatchObject({
    SITE_INDEXABLE: "true",
    ASTRO_TELEMETRY_DISABLED: "1",
  });
  expect(build.env).not.toHaveProperty("SITE_URL");
  expect(build.outputs.host).toBe("${{ steps.site.outputs.host }}");
  const site = build.steps.find((step: { id?: string }) => step.id === "site");
  expect(site.run).toContain('import config from "./website/astro.config.mjs"');
  expect(site.run).toContain("new URL(config.site).hostname");
  expect(build.steps).toContainEqual(expect.objectContaining({
    uses: "oven-sh/setup-bun@v2",
    with: { "bun-version-file": "package.json" },
  }));
  expect(build.steps).toContainEqual({ run: "bun install --frozen-lockfile --ignore-scripts" });
  expect(build.steps).toContainEqual({ run: "bun run test:website" });
  expect(build.steps.map((step: { run?: string }) => step.run ?? "").join("\n")).not.toMatch(/\bcargo\b/);
  const upload = build.steps.find((step: { uses?: string }) => step.uses === "actions/upload-pages-artifact@v4");
  expect(upload.with.path).toBe("website/dist");
});

test("first deployment is opt-in and write permissions belong only to deployment", () => {
  expect(workflow.permissions).toEqual({ contents: "read" });
  const deploy = workflow.jobs.deploy;
  expect(deploy.needs).toBe("build");
  expect(deploy.if).toBe("github.ref == 'refs/heads/main' && vars.PAGES_DEPLOY_ENABLED == 'true'");
  expect(deploy.permissions).toEqual({
    contents: "read", pages: "write", "id-token": "write",
  });
  expect(deploy.environment.name).toBe("github-pages");
  expect(workflow.concurrency).toEqual({
    group: "github-pages", "cancel-in-progress": false,
  });
  const configure = deploy.steps.find((step: { id?: string }) => step.id === "pages");
  expect(configure.uses).toBe("actions/configure-pages@v5");
  expect(configure.with.enablement).toBe(false);
  const deployment = deploy.steps.find((step: { id?: string }) => step.id === "deployment");
  expect(deployment.uses).toBe("actions/deploy-pages@v4");
});

test("the workflow reads its expected host from the actual Astro configuration", () => {
  const directory = mkdtempSync(join(tmpdir(), "labs-pages-"));
  try {
    const output = join(directory, "outputs");
    const step = workflow.jobs.build.steps.find((step: { id?: string }) => step.id === "site");
    const result = spawnSync("sh", ["-eu", "-c", step.run], {
      cwd: fileURLToPath(new URL("../", import.meta.url)),
      env: {
        ...process.env,
        SITE_URL: "",
        SITE_INDEXABLE: "true",
        GITHUB_OUTPUT: output,
      },
      encoding: "utf8",
    });
    expect(result.status).toBe(0);
    expect(result.stderr).toBe("");
    expect(readFileSync(output, "utf8")).toBe("host=bitrouter.ai\n");
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
});

test("deployment refuses a default project URL or a different custom domain", () => {
  const steps = workflow.jobs.deploy.steps;
  const guard = steps.find((step: { id?: string }) => step.id === "domain");
  expect(steps.indexOf(guard)).toBeGreaterThan(steps.findIndex((step: { id?: string }) => step.id === "pages"));
  expect(steps.indexOf(guard)).toBeLessThan(steps.findIndex((step: { id?: string }) => step.id === "deployment"));
  expect(guard.env).toEqual({
    EXPECTED_PAGES_HOST: "${{ needs.build.outputs.host }}",
    PAGES_HOST: "${{ steps.pages.outputs.host }}",
    PAGES_BASE_PATH: "${{ steps.pages.outputs.base_path }}",
  });
  for (const [host, base, status] of [
    ["bitrouter.ai", "", 0],
    ["bitrouter.github.io", "/bitrouter", 1],
    ["preview.bitrouter.ai", "", 1],
    ["bitrouter.ai", "/bitrouter", 1],
  ] as const) {
    const result = spawnSync("sh", ["-eu", "-c", guard.run], {
      env: { ...process.env, EXPECTED_PAGES_HOST: "bitrouter.ai", PAGES_HOST: host, PAGES_BASE_PATH: base },
      encoding: "utf8",
    });
    expect(result.status).toBe(status);
  }
  const missing = spawnSync("sh", ["-eu", "-c", guard.run], {
    env: { ...process.env, EXPECTED_PAGES_HOST: "", PAGES_HOST: "bitrouter.ai", PAGES_BASE_PATH: "" },
    encoding: "utf8",
  });
  expect(missing.status).toBe(1);
});
