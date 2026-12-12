import { execFileSync } from "node:child_process";
import { readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { expect, test } from "vitest";
import { BehaviorRun, livePiModel } from "./harness";

// Exercise the workspace-pinned Pi serializer, not a handwritten imitation of
// its request fields. Stop at onPayload; fetch is also blocked as a second guard.
const capture = `
  const entry = import.meta.resolve("@earendil-works/pi-ai",
    import.meta.resolve("@earendil-works/pi-coding-agent"));
  const { streamSimple } = await import(new URL("./api/openai-responses.js", entry));
  const [model, context] = process.argv.slice(1).map(JSON.parse);
  let payload;
  let networkCalls = 0;
  const result = await streamSimple(model, context, {
    apiKey: "synthetic-only",
    onPayload(value) {
      payload = value;
      throw new Error("OFFLINE_CAPTURE_ONLY");
    },
    fetch() {
      networkCalls++;
      throw new Error("NETWORK_MUST_NOT_RUN");
    },
  }).result();
  console.log(JSON.stringify({ payload, networkCalls, error: result.errorMessage }));
`;

for (const followup of [false, true]) {
  test(`Pi Responses explicitly disables thinking on ${followup ? "tool followup" : "initial"} requests`, () => {
    const model = {
      ...livePiModel(4096, "responses"),
      api: "openai-responses",
      provider: "bitrouter-live",
      baseUrl: "http://127.0.0.1:1/v1",
      reasoning: false,
      input: ["text"],
      cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
      contextWindow: 128000,
    };
    const messages: object[] = [{ role: "user", content: "synthetic task", timestamp: 0 }];
    if (followup) messages.push({
      role: "assistant",
      content: [{ type: "toolCall", id: "call_read|fc_read", name: "read", arguments: { path: "marker.txt" } }],
      api: model.api, provider: model.provider, model: model.id,
      usage: { input: 1, output: 1, cacheRead: 0, cacheWrite: 0, totalTokens: 2, cost: model.cost },
      stopReason: "toolUse", timestamp: 1,
    }, {
      role: "toolResult", toolCallId: "call_read|fc_read", toolName: "read",
      content: [{ type: "text", text: "synthetic marker" }], isError: false, timestamp: 2,
    });
    const result = JSON.parse(execFileSync(process.env.BITROUTER_TEST_NODE ?? process.execPath, [
      "--experimental-import-meta-resolve", "--input-type=module", "-e", capture,
      JSON.stringify(model), JSON.stringify({ messages }),
    ], { encoding: "utf8", timeout: 10_000, maxBuffer: 128 * 1024, env: { PATH: process.env.PATH } }));
    expect(result.error).toBe("OFFLINE_CAPTURE_ONLY");
    expect(result.networkCalls).toBe(0);
    expect(result.payload.reasoning).toEqual({ effort: "none" });
    expect(result.payload.max_output_tokens).toBe(4096);
    expect(result.payload.store).toBe(false);
    if (followup) {
      expect(result.payload.input).toContainEqual(expect.objectContaining({
        type: "function_call_output", call_id: "call_read", output: "synthetic marker",
      }));
    }
  });
}

test("Pi loads the thinking-disabled model config and preserves it through a three-turn gateway tool loop", async () => {
  const run = await BehaviorRun.start("responses", "responses");
  try {
    const path = join(run.agentDir, "models.json");
    const config = JSON.parse(await readFile(path, "utf8"));
    config.providers["bitrouter-behavior"].models = [{
      ...livePiModel(4096, "responses"), id: "test-model",
    }];
    await writeFile(path, JSON.stringify(config));
    const result = await run.runPi();
    expect(result.exitCode, result.stderr).toBe(0);
    expect(result.assistant.stopReason).toBe("stop");
    expect(result.tools.filter((event) => event.type === "tool_execution_end")).toHaveLength(2);
    const requests = run.requests() as { body: Record<string, any> }[];
    expect(requests).toHaveLength(3);
    for (const { body } of requests) {
      expect(body.reasoning).toEqual({ effort: "none" });
      expect(body.max_output_tokens).toBe(4096);
      expect(body.store).toBe(false);
    }
    expect(run.upstreamErrors()).toEqual([]);
  } finally {
    await run.dispose();
  }
});
