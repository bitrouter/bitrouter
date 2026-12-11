import { execFileSync, spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { LiveLedger, readLiveLimits } from "./live-budget";
import { bitrouterBinary } from "./harness";

const repository = fileURLToPath(new URL("../../../", import.meta.url));
const evidence = join(repository, "target", "live-evidence");
const runId = randomUUID();
let root: string | undefined;
let ledger: LiveLedger | undefined;
let exitCode = 1;
let result = "not_run";
let reason: string | undefined;
let gateway: unknown;

try {
  const limits = readLiveLimits(process.env);
  const environment = { ...process.env };
  // An old shell/session cannot carry another run's allowance into this one.
  delete environment.BITROUTER_BEHAVIOR_RUN_DIR;
  if (limits) {
    root = mkdtempSync(join(tmpdir(), "br-live-budget-"));
    ledger = LiveLedger.create(root, limits);
    const identity = JSON.parse(execFileSync(bitrouterBinary(), ["build-info"], {
      cwd: root, env: { PATH: process.env.PATH }, encoding: "utf8",
      timeout: 10_000, maxBuffer: 64 * 1024,
    }));
    gateway = {
      version: identity.version, sourceRevision: identity.source_revision,
      target: identity.target, features: identity.features, profile: identity.profile,
    };
    environment.BITROUTER_BEHAVIOR_RUN_DIR = root;
    console.log(`Live limits for this entire command: ${JSON.stringify(limits)}`);
    console.log("Output reservations are not a monetary cap; provider cancellation is best effort.");
  } else {
    reason = "explicit_opt_in_required";
    console.log("Live calls disabled: tests report skipped, not a live pass.");
  }
  const executable = join(repository, "node_modules", ".bin", "vitest");
  if (!existsSync(executable)) throw new Error("run bun install --frozen-lockfile first");
  const child = spawn(executable, [
    "run", "--config", "specs/behavior/vitest.live.config.ts", ...process.argv.slice(2),
  ], { cwd: repository, env: environment, stdio: "inherit" });
  exitCode = await new Promise<number>((resolve, reject) => {
    child.once("error", reject);
    child.once("exit", (code) => resolve(code ?? 1));
  });
  if (ledger) {
    const state = ledger.report();
    result = !state.cases.length ? "not_run"
      : exitCode === 0 && !state.stopped && state.cases.every((item) => item.verification === "passed")
        ? "passed" : "failed";
    if (result !== "passed") exitCode ||= 1;
  }
} catch (error) {
  reason = "configuration_or_launcher_error";
  // Configuration errors contain variable names, never the rejected value/key.
  console.error(error instanceof Error ? error.message : "live launcher failed");
  exitCode = 1;
} finally {
  mkdirSync(evidence, { recursive: true, mode: 0o700 });
  const packages = JSON.parse(readFileSync(join(repository, "package.json"), "utf8")).devDependencies;
  const report = {
    ...(ledger?.report() ?? { schemaVersion: 1, cases: [] }),
    result, reason, exitCode, runId, gateway,
    scope: "named_observed_cases_only; skipped_or_unobserved_cases_are_unverified",
    launcher: { runtime: "bun", version: Bun.version },
    pinnedClients: {
      claudeCode: packages["@anthropic-ai/claude-code"], codex: packages["@openai/codex"],
    },
  };
  const path = join(evidence, `${runId}.json`);
  writeFileSync(path, JSON.stringify(report, null, 2) + "\n", { flag: "wx", mode: 0o600 });
  console.log(`Sanitized live evidence: ${path}`);
  if (root) rmSync(root, { recursive: true, force: true });
}
process.exitCode = exitCode;
