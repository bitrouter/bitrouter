import OpenAI from "openai";
import { expect, test } from "vitest";
import { NativeHttpRun } from "../streaming-tool-loop/harness";

test("official OpenAI SDK counts an explicit model without creating a response", async () => {
  const run = await NativeHttpRun.start("responses", [
    { path: "/responses/input_tokens", json: { object: "response.input_tokens", input_tokens: 29 } },
  ]);
  try {
    const client = new OpenAI({ baseURL: `${run.endpoint}/v1`, apiKey: "local-placeholder", maxRetries: 0 });
    const result = await client.responses.inputTokens.count({
      model: "test-model",
      instructions: "Be brief.",
      input: [{ role: "user", content: "Hello" }],
      tools: [{ type: "function", name: "lookup", parameters: { type: "object", properties: {} }, strict: true }],
    });
    expect(result).toEqual({ object: "response.input_tokens", input_tokens: 29 });
    const requests = await run.waitForRequests(1);
    expect(requests).toHaveLength(1);
    expect(requests[0].path).toBe("/responses/input_tokens");
    expect(requests[0].body.model).toBe("test-model");
    expect(requests[0].body.instructions).toBe("Be brief.");
    expect(requests[0].body.tools[0].name).toBe("lookup");
    expect(requests[0].body).not.toHaveProperty("max_output_tokens");
    expect(requests[0].body).not.toHaveProperty("stream");
    const invalid = { model: "test-model", input: "Hello", max_output_tokens: 1 };
    await expect(client.responses.inputTokens.count(invalid)).rejects.toMatchObject({ status: 400 });
    expect(run.requests()).toHaveLength(1);
    expect(run.errors()).toEqual([]);
  } finally {
    await run.dispose();
  }
});
