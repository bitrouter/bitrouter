import { expect, test } from "vitest";
import { LiveBehaviorRun } from "./harness";
import { observeHttp, closeObserver } from "./executions-fixture";
import { verifyClientWorkflow } from "./real-client-evidence";
import {
  createRepairProject, createFollowup, verifyRepairProject, runClient, liveClientSkipReason,
  nativeToolEvidence, type NativeClient,
} from "./real-client-harness";

for (const client of ["claude-code", "codex"] as NativeClient[]) {
  const skip = liveClientSkipReason(client);
  test.skipIf(Boolean(skip))(`${client}: live native repair and session followup${skip ? ` [SKIP: ${skip}]` : ""}`, async () => {
    const node = process.env.BITROUTER_TEST_NODE!;
    const run = await LiveBehaviorRun.start(
      client === "claude-code" ? "messages" : "responses", false, client,
    );
    const observer = await observeHttp(Number(new URL(run.endpoint).port));
    try {
      const project = await createRepairProject(run.workspace);
      await expect(verifyRepairProject(project)).rejects.toThrow("MARKER_MISMATCH");
      const markerRead = client === "claude-code" ? "use the Read tool on seed.txt"
        : 'run exactly "cat -- seed.txt"';
      const first = await runClient({
        client, root: run.root, workspace: run.workspace,
        endpoint: observer.url, key: run.serving.key,
        prompt: `You are in a synthetic test project, not a real repository. Perform these actions separately and in order: (1) Run exactly "${node} --test repair.test.cjs" and observe the deliberate failure. (2) Then ${markerRead}; the fresh marker is not in this prompt or the test error. (3) Edit the DATA file answer.json using ${client === "codex" ? "apply_patch" : "Edit"} so marker equals the file contents and followup remains an empty string. (4) Run the exact same test command again and obtain a green result. Do not combine shell commands, change tests or seed.txt, use network tools/subagents, install packages or access outside this project. Finish with REPAIR_OK.`,
      });
      expect(first.exitCode, first.stderr + first.stdout).toBe(0);
      expect(first.session, first.stdout).toBeTruthy();
      const plan = {
        client, workspace: project.workspace, canonicalWorkspace: project.canonicalWorkspace, node,
      };
      const firstProof = verifyClientWorkflow(first.events, {
        ...plan, phase: "repair", marker: project.marker,
      });
      expect(first.session).toBe(firstProof.session);
      await verifyRepairProject(project);
      await createFollowup(project);
      const followupRead = client === "claude-code" ? "use the Read tool on followup.txt"
        : 'run exactly "cat -- followup.txt"';
      const followup = await runClient({
        client, root: run.root, workspace: run.workspace,
        endpoint: observer.url, key: run.serving.key, session: first.session,
        prompt: `Followup in the SAME session. Perform these actions separately and in order: (1) Run exactly "${node} --test repair.test.cjs followup.test.cjs" and observe the new deliberate failure. (2) Then ${followupRead} to read the NEW marker, which is not in this prompt or test errors. (3) Edit answer.json using ${client === "codex" ? "apply_patch" : "Edit"} so followup equals that marker while preserving the original marker. (4) Run the exact same two-test command again and obtain a green result for BOTH tests. Do not combine shell commands, change tests or marker files, use network/subagents, install packages or access outside this project. Finish with FOLLOWUP_OK.`,
      });
      expect(followup.exitCode, followup.stderr + followup.stdout).toBe(0);
      expect(followup.session).toBe(first.session);
      verifyClientWorkflow(followup.events, {
        ...plan, phase: "followup", marker: project.followup!, expectedSession: firstProof.session,
      });
      await verifyRepairProject(project);
      const evidence = nativeToolEvidence(observer.exchanges, client);
      expect(evidence.requests.length).toBeGreaterThanOrEqual(3);
      expect(evidence.calls.size).toBeGreaterThanOrEqual(3);
      for (const id of evidence.calls.keys())
        expect(evidence.results.has(id), `missing matching native tool result for ${id}`).toBe(true);
      expect(observer.exchanges.every((exchange) => exchange.status === 200)).toBe(true);
      run.pass({
        toolCalls: evidence.calls.size, toolResults: evidence.results.size, phases: 2, resumed: true,
      });
    } finally {
      await closeObserver(observer.server);
      await run.dispose();
    }
  }, 600_000);
}
