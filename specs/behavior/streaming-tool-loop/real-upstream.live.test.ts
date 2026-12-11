import { test } from "vitest";
import { LiveBehaviorRun } from "./harness";
import { verifyLiveTools } from "./live-tool-loop";
import { liveTestSkipReason } from "./live-budget";

const skip = liveTestSkipReason();
for (const client of ["pi", "ai-sdk"] as const) {
  for (const protocol of ["messages", "responses"] as const) {
    test.skipIf(Boolean(skip))(`${client}: live DeepSeek ${protocol} reads and writes a marker${skip ? ` [SKIP: ${skip}]` : ""}`, async () => {
      const run = await LiveBehaviorRun.start(protocol, false, `${client}-${protocol}`);
      try {
        await verifyLiveTools(run, client);
        run.pass({ toolCalls: 2, toolResults: 2, phases: 1 });
      } finally {
        await run.dispose();
      }
    });
  }
}
