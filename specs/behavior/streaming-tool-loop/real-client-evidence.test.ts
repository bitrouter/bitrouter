import { expect, test } from "vitest";
import type { NativeClient } from "./real-client-harness";
import { clientSessionId, verifyClientWorkflow, type WorkflowPlan } from "./real-client-evidence";

type Step =
  | { type: "test"; success: boolean; output?: string; command?: string }
  | { type: "read"; output?: string }
  | { type: "edit"; success?: boolean }
  | { type: "narrative" };
const SESSION = "synthetic-session";

function plan(client: NativeClient, phase: "repair" | "followup"): WorkflowPlan {
  return {
    client, phase, workspace: "/synthetic/project", canonicalWorkspace: "/synthetic/project",
    node: "/configured/node", marker: phase === "repair" ? "FRESH_FIRST_MARKER" : "FRESH_FOLLOWUP_MARKER",
    expectedSession: SESSION,
  };
}

function trace(plan: WorkflowPlan, steps: Step[], session = SESSION): Record<string, any>[] {
  const claude = plan.client === "claude-code";
  const events: Record<string, any>[] = [claude
    ? { type: "system", subtype: "init", session_id: session }
    : { type: "thread.started", thread_id: session }];
  const file = plan.phase === "repair" ? "seed.txt" : "followup.txt";
  const tests = plan.phase === "repair" ? "repair.test.cjs" : "repair.test.cjs followup.test.cjs";
  const failure = plan.phase === "repair" ? "MARKER_MISMATCH" : "FOLLOWUP_MISMATCH";
  for (const [index, step] of steps.entries()) {
    const id = `action-${index}`;
    if (step.type === "narrative") {
      events.push(claude ? {
        type: "assistant", session_id: session,
        message: { role: "assistant", content: [{
          type: "text", text: `I read ${file}, edited answer.json and ran ${tests} successfully. ${plan.marker}`,
        }] },
      } : {
        type: "item.completed",
        item: { type: "agent_message", id, text: "I read, edited, tested, and everything passed." },
      });
      continue;
    }
    const success = step.type === "test" ? step.success : step.type === "edit" ? step.success !== false : true;
    const output = step.type === "test"
      ? step.output ?? (step.success ? `# pass ${plan.phase === "repair" ? 1 : 2}\n# fail 0\n` : `Error: ${failure}\n# fail 1\n`)
      : step.type === "read" ? step.output ?? plan.marker : "edit completed";
    const command = step.type === "test" ? step.command ?? `"${plan.node}" --test ${tests}` : `cat -- ${file}`;
    if (claude) {
      const name = step.type === "test" ? "Bash" : step.type === "read" ? "Read" : "Edit";
      const input = step.type === "test" ? { command }
        : { file_path: step.type === "read" ? file : "answer.json" };
      events.push({
        type: "assistant", session_id: session,
        message: { role: "assistant", content: [{ type: "tool_use", id, name, input }] },
      }, {
        type: "user", session_id: session,
        message: { role: "user", content: [{
          type: "tool_result", tool_use_id: id, content: output, is_error: !success,
        }] },
      });
    } else {
      events.push({
        type: "item.completed",
        item: step.type === "edit" ? {
          id, type: "file_change", status: success ? "completed" : "failed",
          changes: [{ path: "answer.json", kind: "update" }],
        } : {
          id, type: "command_execution", status: "completed", exit_code: success ? 0 : 1,
          command: `/bin/zsh -lc '${command}'`, aggregated_output: output,
        },
      });
    }
  }
  events.push(claude
    ? { type: "result", session_id: session, subtype: "success", is_error: false }
    : { type: "turn.completed", usage: {} });
  return events;
}

const GOOD: Step[] = [
  { type: "test", success: false }, { type: "read" }, { type: "edit" }, { type: "test", success: true },
];

for (const client of ["claude-code", "codex"] as NativeClient[]) {
  for (const phase of ["repair", "followup"] as const) {
    const expected = plan(client, phase);
    test(`${client} ${phase}: accepts completed failing-test/read/edit/green evidence in the resumed session`, () => {
      const events = trace(expected, GOOD);
      const evidence = verifyClientWorkflow(events, expected);
      expect(evidence.session).toBe(SESSION);
      expect(evidence.actions.map((action) => action.kind)).toEqual([
        "test_failure", "marker_read", "answer_edit", "test_success",
      ]);
    });
    test(`${client} ${phase}: accepts Node's colored spec reporter without trusting narrative`, () => {
      const count = phase === "repair" ? 1 : 2;
      const output = `\u001b[34mℹ pass ${count}\u001b[39m\n\u001b[34mℹ fail 0\u001b[39m\n`;
      expect(verifyClientWorkflow(trace(expected, [
        ...GOOD.slice(0, 3), { type: "test", success: true, output },
      ]), expected).session).toBe(SESSION);
    });

    const rejected: { name: string; steps: Step[]; session?: string }[] = [
      { name: "fail-only (two test commands without a green rerun)", steps: [
        ...GOOD.slice(0, 3), { type: "test", success: false },
      ] },
      { name: "wrong order", steps: [GOOD[1], GOOD[0], GOOD[2], GOOD[3]] },
      { name: "wrong resumed session", steps: GOOD, session: "unrelated-session" },
      { name: "stale marker", steps: [
        GOOD[0], { type: "read", output: "STALE_PREVIOUS_MARKER" }, GOOD[2], GOOD[3],
      ] },
      { name: "assistant narrative instead of a marker read", steps: [
        GOOD[0], { type: "narrative" }, GOOD[2], GOOD[3],
      ] },
      { name: "expected marker leaked by the failing test", steps: [
        { type: "test", success: false, output: `MARKER_MISMATCH FOLLOWUP_MISMATCH expected ${expected.marker}` },
        ...GOOD.slice(1),
      ] },
      { name: "exit zero without actual green test summary", steps: [
        ...GOOD.slice(0, 3), { type: "test", success: true, output: "Everything passed. REPAIR_OK FOLLOWUP_OK" },
      ] },
      { name: "a later edit without another green rerun", steps: [...GOOD, { type: "edit" }] },
      { name: "failed patch reported as an edit", steps: [
        GOOD[0], GOOD[1], { type: "edit", success: false }, GOOD[3],
      ] },
      { name: "compound shell command presented as a fixture test", steps: [
        ...GOOD.slice(0, 3),
        { type: "test", success: true, command: `"${expected.node}" --test repair.test.cjs; echo green` },
      ] },
    ];
    for (const scenario of rejected) {
      test(`${client} ${phase}: rejects ${scenario.name}`, () => {
        expect(() => verifyClientWorkflow(trace(expected, scenario.steps, scenario.session), expected)).toThrow();
      });
    }
  }

  test(`${client}: a green repair cannot stand in for a fail-only followup`, () => {
    const first = plan(client, "repair");
    expect(verifyClientWorkflow(trace(first, GOOD), first).session).toBe(SESSION);
    const second = plan(client, "followup");
    expect(() => verifyClientWorkflow(trace(second, [
      ...GOOD.slice(0, 3), { type: "test", success: false },
    ]), second)).toThrow("incomplete followup");
  });

  test(`${client}: rejects terminal-before-actions and missing trusted session start`, () => {
    const expected = plan(client, "repair");
    const events = trace(expected, GOOD);
    const terminal = events.pop()!;
    expect(() => verifyClientWorkflow([events[0], terminal, ...events.slice(1)], expected)).toThrow();
    expect(clientSessionId(client, events.slice(1))).toBeUndefined();
  });
}
