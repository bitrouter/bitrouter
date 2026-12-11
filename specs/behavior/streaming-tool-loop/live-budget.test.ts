import { afterEach, expect, test, vi } from "vitest";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { mkdirSync, rmSync } from "node:fs";
import {
  LiveLedger, readLiveLimits, type LiveLimits,
} from "./live-budget";

const roots: string[] = [];
afterEach(async () => {
  vi.restoreAllMocks();
  await Promise.all(roots.splice(0).map((root) => rm(root, { recursive: true, force: true })));
});

const ENV = {
  BITROUTER_BEHAVIOR_LIVE: "1",
  DEEPSEEK_BEHAVIOR_API_KEY: "synthetic-never-forwarded",
  BITROUTER_BEHAVIOR_MAX_REQUESTS: "4",
  BITROUTER_BEHAVIOR_MAX_TOOL_TURNS: "2",
  BITROUTER_BEHAVIOR_MAX_OUTPUT_TOKENS: "512",
  BITROUTER_BEHAVIOR_MAX_RESERVED_OUTPUT_TOKENS: "1024",
};

async function ledger(changes: Partial<LiveLimits> = {}) {
  const root = await mkdtemp(join(tmpdir(), "br-budget-"));
  roots.push(root);
  const limits = { ...readLiveLimits(ENV)!, ...changes };
  return { root, ledger: LiveLedger.create(root, limits), limits };
}

const request = (changes = {}) => ({
  lane: "gateway" as const, requestBytes: 100, outputTokens: 256,
  toolFollowup: false, capApplied: false, prefix: false, ...changes,
});
const completed = {
  status: 200, responseBytes: 100, elapsedMs: 1,
  terminal: "completed" as const, events: 1, usage: { completion_tokens: 2 },
};

test("live use requires explicit opt-in, a key and explicit finite limits", () => {
  expect(readLiveLimits({})).toBeUndefined();
  expect(readLiveLimits({ DEEPSEEK_BEHAVIOR_API_KEY: "not-consent" })).toBeUndefined();
  expect(() => readLiveLimits({ BITROUTER_BEHAVIOR_LIVE: "1" })).toThrow("DEEPSEEK_BEHAVIOR_API_KEY");
  for (const name of [
    "BITROUTER_BEHAVIOR_MAX_REQUESTS", "BITROUTER_BEHAVIOR_MAX_TOOL_TURNS",
    "BITROUTER_BEHAVIOR_MAX_OUTPUT_TOKENS", "BITROUTER_BEHAVIOR_MAX_RESERVED_OUTPUT_TOKENS",
  ]) {
    for (const invalid of ["", "-1", "1.5", "Infinity", "99999999999999999999"]) {
      expect(() => readLiveLimits({ ...ENV, [name]: invalid })).toThrow(name);
    }
  }
  expect(() => readLiveLimits({
    ...ENV, DEEPSEEK_BEHAVIOR_API_KEY: "[REDACTED BY DELTA SANDBOX]",
  })).toThrow("DEEPSEEK_BEHAVIOR_API_KEY");
});

test("the command-wide ledger is shared across cases and module instances", async () => {
  const { root, ledger: first } = await ledger({ maxRequests: 1 });
  const a = first.startCase("first", "chat_completions");
  const id = a.admit(request());
  a.observe(id, completed);
  a.pass();
  a.close();
  const second = LiveLedger.open(root);
  const b = second.startCase("second", "responses");
  expect(() => b.admit(request())).toThrow("request_limit");
  expect(first.report().totals.requests).toBe(1);
  expect(first.report().stopped).toBe("request_limit");
});

test("concurrent requests in one case fail closed before another reservation", async () => {
  const { ledger: budget } = await ledger();
  const run = budget.startCase("concurrent", "messages");
  run.admit(request());
  expect(() => run.admit(request())).toThrow("concurrent_request");
  expect(budget.report().totals.requests).toBe(1);
});

test("output reservation is not refunded after failure or replaced by actual usage", async () => {
  const { ledger: budget } = await ledger({ maxReservedOutputTokens: 300 });
  const run = budget.startCase("reservation", "chat_completions");
  const id = run.admit(request());
  run.observe(id, completed);
  expect(() => run.admit(request())).toThrow("output_reservation_limit");
  expect(budget.report().totals.reservedOutputTokens).toBe(256);
});

test("tool followups and total request bytes have independent global bounds", async () => {
  for (const [changes, first, second, code] of [
    [{ maxToolTurns: 1 }, request({ toolFollowup: true }), request({ toolFollowup: true }), "tool_turn_limit"],
    [{ maxTotalRequestBytes: 150 }, request(), request(), "total_request_bytes"],
  ] as const) {
    const { ledger: budget } = await ledger(changes);
    const run = budget.startCase("limits", "responses");
    run.observe(run.admit(first), completed);
    expect(() => run.admit(second)).toThrow(code);
    expect(budget.report().totals.requests).toBe(1);
  }
});

test("missing, excessive or fractional output caps never reserve a request", async () => {
  for (const outputTokens of [0, 513, 1.5, Number.NaN]) {
    const { ledger: budget } = await ledger();
    const run = budget.startCase("cap", "messages");
    expect(() => run.admit(request({ outputTokens }))).toThrow("output_cap");
    expect(budget.report().totals.requests).toBe(0);
  }
});

test("deadline, upstream failure and failed assertions stop subsequent cases", async () => {
  const clock = vi.spyOn(Date, "now").mockReturnValue(1000);
  const { ledger: expired } = await ledger({ timeoutMs: 1 });
  const run = expired.startCase("expired", "responses");
  clock.mockReturnValue(1002);
  expect(() => run.admit(request())).toThrow("deadline");
  clock.mockRestore();

  const { ledger: failed } = await ledger();
  const a = failed.startCase("failed", "chat_completions");
  const id = a.admit(request());
  a.observe(id, { ...completed, error: "upstream_http" });
  expect(() => a.pass()).toThrow("case_failed");
  expect(() => failed.startCase("next", "messages")).toThrow("upstream_http");

  const { ledger: unchecked } = await ledger();
  const b = unchecked.startCase("not-verified", "messages");
  b.observe(b.admit(request()), completed);
  b.close();
  expect(unchecked.report().cases[0].verification).toBe("failed");
  expect(() => unchecked.startCase("next", "responses")).toThrow("verification_failed");
});

test("only a completed, observed request can be verified; never zero-call green", async () => {
  const { ledger: budget } = await ledger();
  const run = budget.startCase("verified", "chat_completions");
  expect(() => run.pass()).toThrow("no_completed_request");
  const id = run.admit(request());
  expect(() => run.pass()).toThrow("request_pending");
  run.observe(id, completed);
  run.pass({ toolCalls: 2, toolResults: 2, phases: 2, resumed: true });
  run.close();
  expect(budget.report().cases[0].verification).toBe("passed");
  expect(JSON.stringify(budget.report())).not.toContain(ENV.DEEPSEEK_BEHAVIOR_API_KEY);
});

test("a live or abandoned case and an occupied ledger lock cannot allocate a new allowance", async () => {
  const { root, ledger: budget } = await ledger();
  const run = budget.startCase("first", "messages");
  mkdirSync(join(root, "lock"));
  expect(() => run.admit(request())).toThrow("ledger_busy");
  rmSync(join(root, "lock"), { recursive: true });
  expect(budget.report().totals.requests).toBe(0);
  expect(() => LiveLedger.open(root).startCase("second", "responses"))
    .toThrow("previous_case_unverified");
  expect(budget.report().totals.requests).toBe(0);
});
