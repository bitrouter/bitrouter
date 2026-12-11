import { test } from "vitest";
import { LiveBehaviorRun } from "./harness";
import { verifyLiveTools } from "./live-tool-loop";
import { checkExecutions } from "./execution-assertions";
import { liveTestSkipReason } from "./live-budget";

const skip = liveTestSkipReason();
for (const client of ["pi", "ai-sdk"] as const) {
  for (const protocol of ["messages", "responses"] as const) {
    test.skipIf(Boolean(skip))(`${client}: two Cores route live DeepSeek ${protocol} reads and writes a marker${skip ? ` [SKIP: ${skip}]` : ""}`, async () => {
      const run = await LiveBehaviorRun.start(
        protocol,
        client === "pi" ? "file" : "control",
        `two-core-${client}-${protocol}`,
      );
      try {
        await verifyLiveTools(run, client);
        await checkExecutions(run, protocol, 3);
        run.pass({ toolCalls: 2, toolResults: 2, phases: 1 });
      } finally {
        await run.dispose();
      }
    });
  }
}
