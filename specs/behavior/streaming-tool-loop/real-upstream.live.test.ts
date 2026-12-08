import { test } from "vitest";
import { LiveBehaviorRun } from "./harness";
import { verifyLiveTools } from "./live-tool-loop";

for (const client of ["pi", "ai-sdk"] as const) {
  for (const protocol of ["messages", "responses"] as const) {
    test(`${client}: live DeepSeek ${protocol} reads and writes a marker`, async () => {
      const run = await LiveBehaviorRun.start(protocol);
      try {
        await verifyLiveTools(run, client);
      } finally {
        await run.dispose();
      }
    });
  }
}
