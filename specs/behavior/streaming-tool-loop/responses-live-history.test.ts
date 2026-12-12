import { expect, test } from "vitest";
import { NativeHttpRun } from "./harness";
import { nativeRouting, RESPONSES_COMPATIBILITY, responsesReply, responseText } from "./deepseek-http-fixtures";

for (const inline of [false, true]) {
  test(`Responses tool history ${inline ? "replays complete inline reasoning" : "rejects unproven summary-only reasoning"} on the third turn`, async () => {
    const read = {
      type: "function_call", id: "fc_read", call_id: "call_read",
      name: "read", arguments: '{"path":"marker.txt"}', status: "completed",
    };
    const write = {
      type: "function_call", id: "fc_write", call_id: "call_write",
      name: "write", arguments: '{"path":"result.txt","content":"synthetic marker"}', status: "completed",
    };
    const reasoning = {
      type: "reasoning", id: "rs_second", status: "completed",
      summary: inline ? [] : [{ type: "summary_text", text: "Synthetic summary, not a replay proof." }],
      ...(inline ? { content: [{ type: "reasoning_text", text: "Complete synthetic reasoning." }] } : {}),
    };
    const run = await NativeHttpRun.start("responses", [
      { path: "/responses", json: responsesReply(1, [read]) },
      { path: "/responses", json: responsesReply(2, [reasoning, write]) },
      { path: "/responses", json: responsesReply(3, [responseText("synthetic marker")]) },
    ], nativeRouting("responses", RESPONSES_COMPATIBILITY));
    try {
      const body = {
        model: "test-model", store: false, reasoning: { effort: "none" },
        input: [{ role: "user", content: "Read the marker, write it, then finish." }] as object[],
      };
      for (const [callId, output] of [["call_read", "synthetic marker"], ["call_write", "written"]]) {
        const response = await run.post(body);
        expect(response.status, await response.clone().text()).toBe(200);
        const reply = await response.json();
        body.input.push(...reply.output, { type: "function_call_output", call_id: callId, output });
      }
      const response = await run.post(body);
      const reply = await response.json();
      expect(response.status).toBe(inline ? 200 : 400);
      if (inline) {
        expect(reply.output[0].content[0].text).toBe("synthetic marker");
        const requests = await run.waitForRequests(3);
        const replay = requests[2].body.input.find((item: { type?: string }) => item.type === "reasoning");
        expect(replay.content).toEqual(reasoning.content);
        expect(replay.id).toBeUndefined();
      } else {
        expect(reply.error.code).toBe("model_conversion_incompatible");
        expect(run.requests()).toHaveLength(2);
      }
      expect(run.errors()).toEqual([]);
    } finally {
      await run.dispose();
    }
  });
}
