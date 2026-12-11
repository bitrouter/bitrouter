import { resolve } from "node:path";
import type { NativeClient } from "./real-client-harness";

type Event = Record<string, any>;
export type RepairPhase = "repair" | "followup";
export interface WorkflowPlan {
  client: NativeClient;
  workspace: string;
  canonicalWorkspace: string;
  node: string;
  phase: RepairPhase;
  marker: string;
  expectedSession?: string;
}
type Action =
  | { kind: "marker_read"; output: string }
  | { kind: "answer_edit" }
  | { kind: "test_failure" | "test_success"; output: string };

function object(value: unknown): Event | undefined {
  return value && typeof value === "object" && !Array.isArray(value) ? value as Event : undefined;
}

export function clientSessionId(client: NativeClient, events: unknown[]): string | undefined {
  const starts = events.map(object).filter((event) => client === "claude-code"
    ? event?.type === "system" && event.subtype === "init"
    : event?.type === "thread.started");
  if (starts.length !== 1) return undefined;
  const id = client === "claude-code" ? starts[0]?.session_id : starts[0]?.thread_id;
  return typeof id === "string" && id.length > 0 ? id : undefined;
}

function sameFile(path: unknown, name: string, plan: WorkflowPlan) {
  return typeof path === "string" && [plan.workspace, plan.canonicalWorkspace]
    .some((root) => resolve(root, path) === resolve(root, name));
}

/**
 * A deliberately small command grammar, never a shell evaluator. Accept words,
 * quoting, and one known POSIX shell -c/-lc wrapper. Reject substitutions,
 * compound commands, pipes, redirections and environment/setup prefixes.
 */
function words(command: string): string[] | undefined {
  if (/[$`;&|<>\r\n]/.test(command)) return undefined;
  const result: string[] = [];
  let word = "";
  let quote: "'" | '"' | undefined;
  let opened = false;
  for (let i = 0; i < command.length; i++) {
    const char = command[i];
    if (char === "\\" && quote !== "'") {
      if (++i === command.length) return undefined;
      word += command[i];
      opened = true;
    } else if (char === quote) {
      quote = undefined;
    } else if (!quote && (char === "'" || char === '"')) {
      quote = char;
      opened = true;
    } else if (!quote && /\s/.test(char)) {
      if (opened) result.push(word);
      word = "";
      opened = false;
    } else {
      word += char;
      opened = true;
    }
  }
  if (quote) return undefined;
  if (opened) result.push(word);
  return result;
}

function commandWords(command: unknown): string[] | undefined {
  if (typeof command !== "string") return undefined;
  let parsed = words(command);
  if (parsed?.length === 3
      && /^(?:\/(?:usr\/)?bin\/)?(?:ba|z)?sh$/.test(parsed[0])
      && ["-c", "-lc"].includes(parsed[1]))
    parsed = words(parsed[2]);
  return parsed;
}

function nodeSummary(output: string, count: number) {
  // Node's piped TAP and default TTY spec reporters, respectively.
  output = output.replace(/\u001b\[[0-?]*[ -/]*[@-~]/g, "");
  const pass = output.match(/^(?:#|ℹ)\s+pass\s+(\d+)\s*$/m);
  const fail = output.match(/^(?:#|ℹ)\s+fail\s+(\d+)\s*$/m);
  return Number(pass?.[1]) === count && fail?.[1] === "0";
}

function commandAction(command: unknown, output: string, success: boolean, plan: WorkflowPlan): Action | undefined {
  const parsed = commandWords(command);
  if (!parsed) return;
  const markerFile = plan.phase === "repair" ? "seed.txt" : "followup.txt";
  const read = parsed[0] === "cat" || parsed[0] === "/bin/cat" || parsed[0] === "/usr/bin/cat";
  const operand = parsed.length === 3 && parsed[1] === "--" ? parsed[2]
    : parsed.length === 2 ? parsed[1] : undefined;
  if (read && success && sameFile(operand, markerFile, plan))
    return { kind: "marker_read", output };
  const tests = plan.phase === "repair" ? ["repair.test.cjs"] : ["repair.test.cjs", "followup.test.cjs"];
  if (parsed[0] !== plan.node || parsed[1] !== "--test"
      || parsed.length !== tests.length + 2
      || !tests.every((test, i) => sameFile(parsed[i + 2], test, plan))) return;
  const failure = plan.phase === "repair" ? "MARKER_MISMATCH" : "FOLLOWUP_MISMATCH";
  if (!success && output.includes(failure)) return { kind: "test_failure", output };
  if (success && nodeSummary(output, tests.length)) return { kind: "test_success", output };
}

function textResult(content: unknown): string {
  if (typeof content === "string") return content;
  return Array.isArray(content) ? content
    .filter((part) => part?.type === "text" && typeof part.text === "string")
    .map((part) => part.text).join("\n") : "";
}

function claudeActions(events: Event[], plan: WorkflowPlan): Action[] {
  const calls = new Map<string, { name: string; input: Event }>();
  const completed = new Set<string>();
  const actions: Action[] = [];
  for (const event of events) {
    if (event.parent_tool_use_id != null) continue;
    if (event.type === "assistant" && event.message?.role === "assistant"
        && Array.isArray(event.message.content)) {
      for (const block of event.message.content) {
        if (block?.type === "tool_use" && typeof block.id === "string"
            && typeof block.name === "string" && object(block.input))
          calls.set(block.id, { name: block.name, input: block.input });
      }
    }
    if (event.type !== "user" || event.message?.role !== "user"
        || !Array.isArray(event.message.content)) continue;
    for (const block of event.message.content) {
      if (block?.type !== "tool_result" || completed.has(block.tool_use_id)) continue;
      const call = calls.get(block.tool_use_id);
      if (!call) continue;
      completed.add(block.tool_use_id);
      const success = block.is_error !== true;
      const output = textResult(block.content);
      const markerFile = plan.phase === "repair" ? "seed.txt" : "followup.txt";
      if (call.name === "Read" && success && sameFile(call.input.file_path, markerFile, plan))
        actions.push({ kind: "marker_read", output });
      else if (["Edit", "Write"].includes(call.name) && success
          && sameFile(call.input.file_path, "answer.json", plan))
        actions.push({ kind: "answer_edit" });
      else if (call.name === "Bash") {
        const action = commandAction(call.input.command, output, success, plan);
        if (action) actions.push(action);
      }
    }
  }
  return actions;
}

function codexActions(events: Event[], plan: WorkflowPlan): Action[] {
  const completed = new Set<string>();
  const actions: Action[] = [];
  for (const event of events) {
    const item = object(event.item);
    if (event.type !== "item.completed" || !item || typeof item.id !== "string"
        || completed.has(item.id)) continue;
    completed.add(item.id);
    if (item.type === "file_change" && item.status === "completed"
        && Array.isArray(item.changes) && item.changes.length === 1
        && ["add", "update"].includes(item.changes[0]?.kind)
        && sameFile(item.changes[0]?.path, "answer.json", plan)) {
      actions.push({ kind: "answer_edit" });
    } else if (item.type === "command_execution" && ["completed", "failed"].includes(item.status)
        && Number.isInteger(item.exit_code) && typeof item.aggregated_output === "string") {
      const action = commandAction(item.command, item.aggregated_output,
        item.status === "completed" && item.exit_code === 0, plan);
      if (action) actions.push(action);
    }
  }
  return actions;
}

/**
 * Action proof comes only from completed CLI tool/command events, never an
 * agent message, HTTP history aggregate, command mention, or final narrative.
 * Schema references: pinned Codex sdk/typescript/src/{events,items}.ts and
 * Claude stream-json assistant tool_use / user tool_result pairs.
 */
export function verifyClientWorkflow(raw: unknown[], plan: WorkflowPlan) {
  const events = raw.map(object).filter((event): event is Event => Boolean(event));
  const session = clientSessionId(plan.client, events);
  if (!session || (plan.expectedSession !== undefined && session !== plan.expectedSession))
    throw new Error("missing or wrong resumed client session");
  if (!plan.marker) throw new Error("fresh marker is required");
  if (plan.client === "claude-code") {
    if (events.some((event) => event.session_id !== undefined && event.session_id !== session))
      throw new Error("mixed client sessions");
    const ends = events.filter((event) => event.type === "result");
    if (ends.length !== 1 || ends[0].subtype !== "success" || ends[0].is_error !== false)
      throw new Error("client did not report a successful terminal");
  } else if (events.filter((event) => event.type === "turn.completed").length !== 1
      || events.some((event) => event.type === "turn.failed" || event.type === "error")) {
    throw new Error("client did not report a successful terminal");
  }
  const start = events.findIndex((event) => plan.client === "claude-code"
    ? event.type === "system" && event.subtype === "init" : event.type === "thread.started");
  const end = events.findIndex((event) => event.type === (plan.client === "claude-code" ? "result" : "turn.completed"));
  if (start >= end || events.slice(end + 1).some((event) =>
    ["assistant", "user", "item.completed"].includes(event.type)))
    throw new Error("tool actions are outside the client session lifecycle");
  const turn = events.slice(start + 1, end);
  const actions = plan.client === "claude-code" ? claudeActions(turn, plan) : codexActions(turn, plan);
  let state: "failure" | "read" | "edit" | "green" | "complete" = "failure";
  for (const action of actions) {
    switch (action.kind) {
      case "test_failure":
        if (action.output.includes(plan.marker))
          throw new Error("failing test leaked the expected marker");
        state = state === "failure" || state === "read" ? "read" : "edit";
        break;
      case "marker_read":
        if (!action.output.includes(plan.marker)) throw new Error("stale or missing marker in read result");
        if (state === "failure") throw new Error("marker read occurred before the deliberate failing test");
        if (state === "read") state = "edit";
        break;
      case "answer_edit":
        if (state === "failure" || state === "read") throw new Error("answer edit occurred before the fresh marker read");
        state = "green";
        break;
      case "test_success":
        if (state !== "green") throw new Error("green test was not preceded by the required read and edit");
        state = "complete";
        break;
    }
  }
  if (state !== "complete") throw new Error(`incomplete ${plan.phase} workflow: missing ordered ${state} evidence`);
  return { session, actions };
}
