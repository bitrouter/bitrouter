import { expect, test } from "vitest";
import { BehaviorRun, FINAL_TEXT, SECOND_MARKER } from "./harness";
import { checkExecutions, checkRecovery } from "./execution-assertions";

for (const protocol of ["responses", "messages"] as const) {
  for (const client of ["pi", "ai-sdk"] as const) {
    test(`${client}: two Cores route streaming ${protocol} through Executions`, async () => {
      const run = await BehaviorRun.start(
        protocol,
        protocol,
        client === "pi" ? "file" : "control",
      );
      try {
        if (client === "pi") {
          const result = await run.runPi();
          expect(result.exitCode, result.stderr).toBe(0);
          expect(
            result.tools
              .filter((e) => e.type === "tool_execution_end")
              .map((e) => e.isError),
          ).toEqual([false, false]);
          expect(result.assistant.content).toContainEqual(
            expect.objectContaining({ type: "text", text: FINAL_TEXT }),
          );
        } else {
          const result = await run.runAiSdk();
          expect(result.steps).toHaveLength(3);
          expect(result.steps[1].toolResults[0].output).toEqual({
            marker: SECOND_MARKER,
          });
          expect(result.text).toBe(FINAL_TEXT);
        }
        await checkExecutions(run, protocol, 3);
        await checkRecovery(run);
        expect(run.requests()).toHaveLength(3);
        expect(run.upstreamErrors()).toEqual([]);
      } finally {
        await run.dispose();
      }
    });
  }
}
