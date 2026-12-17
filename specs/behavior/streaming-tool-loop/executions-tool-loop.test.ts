import { expect, test } from "vitest";
import { BehaviorRun, FINAL_TEXT, SECOND_MARKER } from "./harness";
import { checkExecutions, checkRecovery } from "./execution-assertions";

// Current Anthropic SDKs send `anthropic-version: 2026-10-21` by default.
test("messages: two Cores admit anthropic-version 2026-10-21 and its rules", async () => {
  const run = await BehaviorRun.start("messages", "messages", "file");
  try {
    const chain = run.serving.chain;
    if (!chain) throw new Error("expected two Cores");
    const post = (body: object) =>
      fetch(`${run.endpoint}/v1/messages`, {
        method: "POST",
        headers: {
          "content-type": "application/json",
          authorization: `Bearer ${run.serving.key}`,
          "anthropic-version": "2026-10-21",
        },
        body: JSON.stringify(body),
      });
    const request = {
      model: "test-model",
      max_tokens: 256,
      stream: true,
      tools: [
        {
          name: "read_fixture",
          description: "Return the behavior fixture marker.",
          input_schema: {
            type: "object",
            properties: { path: { type: "string" } },
            required: ["path"],
          },
        },
      ],
      messages: [{ role: "user", content: "Read fixture.txt." }],
    };

    // 2026-10-21 refuses sampling parameters, even at their default value.
    // The outer gateway presents the inner refusal like any provider rejection.
    const refused = await post({ ...request, temperature: 1 });
    const refusal = await refused.text();
    expect(refused.status, refusal).toBe(502);
    const admitted = await post(request);
    const events = await admitted.text();
    expect(admitted.status, events).toBe(200);
    expect(events).toContain('"stop_reason":"tool_use"');
    expect(events).toContain("event: message_stop");

    // The inner PUT is recorded after its receipt, which follows the output.
    await expect
      .poll(() => chain.executions.exchanges.length, { timeout: 15_000 })
      .toBe(2);
    const puts = chain.executions.exchanges
      .filter((exchange) => exchange.method === "PUT")
      .toSorted((a, b) => a.sequence - b.sequence);
    expect(
      puts.map((exchange) => [
        exchange.status,
        exchange.messagesHeaders["anthropic-version"],
      ]),
    ).toEqual([
      [422, "2026-10-21"],
      [201, "2026-10-21"],
    ]);
    expect(JSON.parse(puts[0].events).error).toMatchObject({
      code: "invalid_native_input",
      stage: "admission",
    });
    // The provider receives 2023-06-01, so the inner deployment's
    // generation defaults still fill the omitted temperature.
    expect(run.requests()).toMatchObject([{ body: { temperature: 1 } }]);
    expect(run.upstreamErrors()).toEqual([]);
  } finally {
    await run.dispose();
  }
});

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
