import Anthropic from "@anthropic-ai/sdk";
import { expect, test } from "vitest";
import { NativeHttpRun } from "../streaming-tool-loop/harness";

test("official Anthropic SDK counts native Messages without generating", async () => {
  const run = await NativeHttpRun.start("messages", [
    { path: "/messages/count_tokens", json: { input_tokens: 31 } },
  ]);
  try {
    const client = new Anthropic({ baseURL: run.endpoint, apiKey: "caller-placeholder", maxRetries: 0 });
    const system = [
      { type: "text" as const, text: "Stable prefix", cache_control: { type: "ephemeral" as const, ttl: "1h" as const } },
      { type: "text" as const, text: "Be brief.", cache_control: { type: "ephemeral" as const } },
      { type: "text" as const, text: "Uncached suffix" },
    ];
    const reply = await client.messages.countTokens({
      model: "test-model", system,
      messages: [{ role: "user", content: "Hello" }],
      tools: [{ name: "lookup", input_schema: { type: "object", properties: {} } }],
    }, { headers: { "anthropic-version": "2026-10-21", "anthropic-beta": "effort-2025-11-24" } });
    expect(reply).toEqual({ input_tokens: 31 });
    const requests = await run.waitForRequests(1);
    expect(requests).toHaveLength(1);
    expect(requests[0].path).toBe("/messages/count_tokens");
    expect(requests[0].body.model).toBe("test-model");
    expect(requests[0].body.system).toEqual(system);
    expect(requests[0].body.tools[0].input_schema.type).toBe("object");
    for (const name of ["max_tokens", "temperature", "stream"]) expect(requests[0].body).not.toHaveProperty(name);
    const invalid = { model: "test-model", messages: [{ role: "user" as const, content: "Hi" }], max_tokens: 1 };
    await expect(client.messages.countTokens(invalid)).rejects.toMatchObject({ status: 400 });
    expect(run.requests()).toHaveLength(1);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});
