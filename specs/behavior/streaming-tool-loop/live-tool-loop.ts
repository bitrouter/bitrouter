import { expect } from "vitest";
import { LiveBehaviorRun, type Client } from "./harness";

export async function verifyLiveTools(run: LiveBehaviorRun, client: Client) {
  if (client === "pi") {
    const result = await run.runPi();
    expect(result.settled.aborted).toBe(false);
    expect(result.assistant.stopReason).toBe("stop");
    const completed = result.tools.filter(
      (event) => event.type === "tool_execution_end",
    );
    expect(completed.map((event) => [event.toolName, event.isError])).toEqual([
      ["read", false],
      ["write", false],
    ]);
  } else {
    const result = await run.runAiSdk();
    expect(result.finishReason).toBe("stop");
    expect(result.toolSteps).toEqual([["read_marker"], ["write_result"], []]);
  }
  expect(run.result().trim()).toBe(run.marker());
}
