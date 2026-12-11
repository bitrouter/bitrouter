import { randomUUID } from "node:crypto";
import {
  mkdirSync, readFileSync, renameSync, rmSync, writeFileSync,
} from "node:fs";
import { join } from "node:path";
import type { NativeProtocol } from "./harness";

/** Resource reservations, not a dollar quote or an exact input-token count. */
export interface LiveLimits {
  maxRequests: number;
  maxToolTurns: number;
  maxOutputTokens: number;
  maxReservedOutputTokens: number;
  maxRequestBytes: number;
  maxTotalRequestBytes: number;
  maxResponseBytes: number;
  timeoutMs: number;
}

export class LiveBudgetError extends Error {
  constructor(readonly code: string) { super(code); }
}

export function readLiveLimits(env: NodeJS.ProcessEnv): LiveLimits | undefined {
  if (env.BITROUTER_BEHAVIOR_LIVE !== "1") return undefined;
  const key = env.DEEPSEEK_BEHAVIOR_API_KEY;
  if (!key?.trim() || key === "[REDACTED BY DELTA SANDBOX]")
    throw new Error("DEEPSEEK_BEHAVIOR_API_KEY must be supplied securely to the test process");
  const integer = (name: string, min: number, max: number, fallback?: number) => {
    const text = env[name];
    if (text === undefined && fallback !== undefined) return fallback;
    const value = Number(text);
    if (!text || !/^(0|[1-9]\d*)$/.test(text)
        || !Number.isSafeInteger(value) || value < min || value > max)
      throw new Error(`${name} must be an explicit integer in [${min}, ${max}]`);
    return value;
  };
  const maxRequests = integer("BITROUTER_BEHAVIOR_MAX_REQUESTS", 1, 64);
  return {
    maxRequests,
    maxToolTurns: integer("BITROUTER_BEHAVIOR_MAX_TOOL_TURNS", 0, maxRequests),
    maxOutputTokens: integer("BITROUTER_BEHAVIOR_MAX_OUTPUT_TOKENS", 1, 32768),
    maxReservedOutputTokens: integer("BITROUTER_BEHAVIOR_MAX_RESERVED_OUTPUT_TOKENS", 1, 1048576),
    maxRequestBytes: 256 * 1024,
    maxTotalRequestBytes: Math.min(4 * 1024 * 1024, maxRequests * 256 * 1024),
    maxResponseBytes: 4 * 1024 * 1024,
    timeoutMs: integer("BITROUTER_BEHAVIOR_LIVE_TIMEOUT_MS", 1, 900000, 600000),
  };
}

export interface RequestReservation {
  lane: "direct" | "gateway";
  requestBytes: number;
  outputTokens: number;
  toolFollowup: boolean;
  capApplied: boolean;
  prefix: boolean;
}
export interface ResponseObservation {
  status: number;
  responseBytes: number;
  elapsedMs: number;
  terminal: "completed" | "incomplete" | "failed" | "missing";
  events: number;
  /** Whitelisted numeric source fields, not a normalized billing projection. */
  usage: Record<string, number | null>;
  error?: string;
}
type RecordedRequest = RequestReservation & { response?: ResponseObservation };
interface RecordedCase {
  name: string;
  protocol: NativeProtocol;
  model: "deepseek-flash";
  node: string;
  verification: "pending" | "passed" | "failed";
  requests: RecordedRequest[];
  proof?: { toolCalls?: number; toolResults?: number; phases?: number; resumed?: boolean };
}
export interface LiveReport {
  schemaVersion: 1;
  startedAt: number;
  limits: LiveLimits;
  totals: { requests: number; toolTurns: number; reservedOutputTokens: number; requestBytes: number };
  stopped?: string;
  cases: RecordedCase[];
}

/** A command-wide, fail-closed ledger shared even across Vitest module isolation. */
export class LiveLedger {
  private constructor(readonly root: string) {}

  static create(root: string, limits: LiveLimits): LiveLedger {
    const state: LiveReport = {
      schemaVersion: 1, startedAt: Date.now(), limits,
      totals: { requests: 0, toolTurns: 0, reservedOutputTokens: 0, requestBytes: 0 },
      cases: [],
    };
    writeFileSync(join(root, "ledger.json"), JSON.stringify(state), { flag: "wx", mode: 0o600 });
    return new LiveLedger(root);
  }

  static open(root: string): LiveLedger {
    const ledger = new LiveLedger(root);
    if (ledger.report().schemaVersion !== 1) throw new LiveBudgetError("ledger_unavailable");
    return ledger;
  }

  report(): LiveReport {
    return JSON.parse(readFileSync(join(this.root, "ledger.json"), "utf8"));
  }

  private update<T>(work: (state: LiveReport) => T, stopOnFault = true): T {
    const lock = join(this.root, "lock");
    try { mkdirSync(lock); } catch { throw new LiveBudgetError("ledger_busy"); }
    try {
      const state = this.report();
      let result: T;
      try {
        result = work(state);
      } catch (error) {
        if (stopOnFault && error instanceof LiveBudgetError) {
          state.stopped ??= error.code;
          this.store(state);
        }
        throw error;
      }
      this.store(state);
      return result;
    } finally {
      rmSync(lock, { recursive: true, force: true });
    }
  }

  private store(state: LiveReport) {
    const temporary = join(this.root, `ledger-${randomUUID()}.json`);
    writeFileSync(temporary, JSON.stringify(state), { flag: "wx", mode: 0o600 });
    renameSync(temporary, join(this.root, "ledger.json"));
  }

  startCase(name: string, protocol: NativeProtocol): LiveCase {
    if (!/^[a-z0-9:-]{1,80}$/.test(name)) throw new LiveBudgetError("invalid_case_name");
    const index = this.update((state) => {
      this.active(state);
      if (state.cases.some((item) => item.verification !== "passed"))
        throw new LiveBudgetError("previous_case_unverified");
      state.cases.push({
        name, protocol, model: "deepseek-flash", node: process.version,
        verification: "pending", requests: [],
      });
      return state.cases.length - 1;
    });
    return new LiveCase(this, index);
  }

  private active(state: LiveReport) {
    if (state.stopped) throw new LiveBudgetError(state.stopped);
    if (Date.now() >= state.startedAt + state.limits.timeoutMs)
      throw new LiveBudgetError("deadline");
  }

  admit(index: number, request: RequestReservation): number {
    return this.update((state) => {
      this.active(state);
      const run = state.cases[index];
      if (run.verification !== "pending") throw new LiveBudgetError("case_closed");
      if (run.requests.some((request) => !request.response))
        throw new LiveBudgetError("concurrent_request");
      const { limits, totals } = state;
      if (!Number.isSafeInteger(request.outputTokens)
          || request.outputTokens < 1 || request.outputTokens > limits.maxOutputTokens)
        throw new LiveBudgetError("output_cap");
      if (!Number.isSafeInteger(request.requestBytes)
          || request.requestBytes < 1 || request.requestBytes > limits.maxRequestBytes)
        throw new LiveBudgetError("request_bytes");
      if (totals.requests >= limits.maxRequests) throw new LiveBudgetError("request_limit");
      if (totals.reservedOutputTokens + request.outputTokens > limits.maxReservedOutputTokens)
        throw new LiveBudgetError("output_reservation_limit");
      if (request.toolFollowup && totals.toolTurns >= limits.maxToolTurns)
        throw new LiveBudgetError("tool_turn_limit");
      if (totals.requestBytes + request.requestBytes > limits.maxTotalRequestBytes)
        throw new LiveBudgetError("total_request_bytes");
      totals.requests++;
      totals.toolTurns += Number(request.toolFollowup);
      totals.reservedOutputTokens += request.outputTokens;
      totals.requestBytes += request.requestBytes;
      run.requests.push({ ...request });
      return run.requests.length - 1;
    });
  }

  observe(index: number, request: number, response: ResponseObservation) {
    this.update((state) => {
      const run = state.cases[index];
      const item = run.requests[request];
      if (!item || item.response) throw new LiveBudgetError("duplicate_response");
      item.response = response;
      if (response.error) {
        run.verification = "failed";
        state.stopped ??= response.error;
      }
    });
  }

  pass(index: number, proof?: RecordedCase["proof"]) {
    this.update((state) => {
      const run = state.cases[index];
      if (run.verification !== "pending" || state.stopped) throw new LiveBudgetError("case_failed");
      if (!run.requests.length) throw new LiveBudgetError("no_completed_request");
      if (run.requests.some((request) => !request.response)) throw new LiveBudgetError("request_pending");
      if (run.requests.some((request) => request.response?.terminal !== "completed"))
        throw new LiveBudgetError("case_failed");
      run.verification = "passed";
      run.proof = proof;
    }, false);
  }

  fail(index: number, code: string) {
    this.update((state) => {
      state.cases[index].verification = "failed";
      state.stopped ??= code;
    });
  }

  close(index: number) {
    this.update((state) => {
      if (state.cases[index].verification === "pending") {
        state.cases[index].verification = "failed";
        state.stopped ??= "verification_failed";
      }
    });
  }
}

export class LiveCase {
  constructor(private readonly ledger: LiveLedger, private readonly index: number) {}
  get limits() { return this.ledger.report().limits; }
  get deadline() {
    const state = this.ledger.report();
    return state.startedAt + state.limits.timeoutMs;
  }
  reservations(): readonly RequestReservation[] {
    return this.ledger.report().cases[this.index].requests;
  }
  admit(request: RequestReservation) { return this.ledger.admit(this.index, request); }
  observe(request: number, response: ResponseObservation) { this.ledger.observe(this.index, request, response); }
  pass(proof?: RecordedCase["proof"]) { this.ledger.pass(this.index, proof); }
  fail(code: string) { this.ledger.fail(this.index, code); }
  close() { this.ledger.close(this.index); }
}

export function liveLedgerFromEnvironment(): LiveLedger {
  if (!readLiveLimits(process.env)) throw new Error("explicit BITROUTER_BEHAVIOR_LIVE=1 required");
  const root = process.env.BITROUTER_BEHAVIOR_RUN_DIR;
  if (!root) throw new Error("run live tests through bun run test:behavior:live");
  return LiveLedger.open(root);
}

export function liveTestSkipReason(): string | undefined {
  if (process.env.BITROUTER_BEHAVIOR_LIVE !== "1")
    return "requires explicit BITROUTER_BEHAVIOR_LIVE=1; not a live pass";
  readLiveLimits(process.env);
  if (!process.env.BITROUTER_BEHAVIOR_RUN_DIR)
    throw new Error("run live tests through bun run test:behavior:live");
}
