import { test } from "vitest";
import { LiveBehaviorRun } from "./harness";
import { verifyLiveTools } from "./live-tool-loop";
import { checkExecutions } from "./execution-assertions";

for (const client of ["pi", "ai-sdk"] as const) {
  for (const protocol of ["messages", "responses"] as const) {
    test(`${client}: two Cores relay live DeepSeek ${protocol} reads and writes a marker`, async () => {
      const run = await LiveBehaviorRun.start(protocol, true);
      try {
        await verifyLiveTools(run, client);
        await checkExecutions(run, protocol, 3);
      } finally {
        await run.dispose();
      }
    });
  }
}
