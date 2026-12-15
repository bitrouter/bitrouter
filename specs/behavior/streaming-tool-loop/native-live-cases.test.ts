import { expect, test } from "vitest";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { NativeHttpRun, type NativeProtocol } from "./harness";
import { LiveLedger, readLiveLimits } from "./live-budget";
import { startLiveProvider } from "./live-provider";
import { verifyChatPrefix, verifyChatTools, verifyNativeSmoke, type NativeLiveRun } from "./native-live-cases";
import {
  chatReply, messagesReply, responsesReply, responseText, sse,
  CHAT_COMPATIBILITY, MESSAGES_COMPATIBILITY, RESPONSES_COMPATIBILITY,
} from "./deepseek-http-fixtures";

function strings(value: unknown): string[] {
  if (typeof value === "string") return [value];
  return value && typeof value === "object" ? Object.values(value).flatMap(strings) : [];
}

async function localCase(
  protocol: NativeProtocol, transport: typeof fetch, verify: (run: NativeLiveRun) => Promise<void>,
) {
  const root = await mkdtemp(join(tmpdir(), "br-live-local-"));
  const limits = readLiveLimits({
    BITROUTER_BEHAVIOR_LIVE: "1", DEEPSEEK_BEHAVIOR_API_KEY: "synthetic-no-network",
    BITROUTER_BEHAVIOR_MAX_REQUESTS: "12", BITROUTER_BEHAVIOR_MAX_TOOL_TURNS: "8",
    BITROUTER_BEHAVIOR_MAX_OUTPUT_TOKENS: "512",
    BITROUTER_BEHAVIOR_MAX_RESERVED_OUTPUT_TOKENS: "6144",
  })!;
  const ledger = LiveLedger.create(root, limits);
  const provider = await startLiveProvider(protocol, "synthetic-only",
    ledger.startCase("offline-native", protocol), transport);
  let core: NativeHttpRun | undefined;
  try {
    core = await NativeHttpRun.start(protocol, [], () => ({
      providers: { behavior: {
        api_base: provider.url, api_key: provider.key, api_protocol: [{ "*": protocol }],
        models: [{
          id: "deepseek-flash", capabilities: ["tools", "reasoning"],
          compatibility: {
            chat_completions: { ...CHAT_COMPATIBILITY.chat_completions, supports_prefix_completion: true },
            ...MESSAGES_COMPATIBILITY, ...RESPONSES_COMPATIBILITY,
          },
        }],
      } },
    }));
    const gateway = core;
    await verify({
      inbound: protocol, workspace: root, limits,
      post: (body, lane) => lane === "gateway" ? gateway.post(body)
        : fetch(provider.url + provider.path, {
          method: "POST",
          headers: {
            authorization: `Bearer ${provider.key}`, "content-type": "application/json",
            "x-bitrouter-live-lane": "direct",
          },
          body: JSON.stringify(body),
        }),
      pass: (proof) => provider.pass(proof),
      reservations: () => provider.reservations(),
    });
    const report = ledger.report();
    expect(report.cases[0].verification).toBe("passed");
    expect(report.cases[0].requests.map((request) => request.lane)).toContain("direct");
    expect(report.cases[0].requests.map((request) => request.lane)).toContain("gateway");
    expect(JSON.stringify(report)).not.toContain("synthetic-only");
  } finally {
    await provider.close();
    await core?.dispose();
    await rm(root, { recursive: true, force: true });
  }
}

for (const protocol of ["chat_completions", "messages", "responses"] as NativeProtocol[]) {
  for (const streaming of [false, true]) {
    test(`offline live oracle: ${protocol} ${streaming ? "SSE" : "JSON"} traverses the real gateway`, async () => {
      let calls = 0;
      await localCase(protocol, async (_url, init) => {
        calls++;
        const input = JSON.parse(String(init?.body));
        expect(input.temperature).toBe(0);
        const prompt = strings(input).find((value) => value.startsWith("Return only the JSON object"))!;
        const marker = /\{"marker":"([a-f0-9]+)"\}/.exec(prompt)![1];
        expect(marker).toHaveLength(8);
        const text = JSON.stringify({ marker });
        const reply = protocol === "chat_completions"
          ? chatReply(1, { role: "assistant", content: text })
          : protocol === "messages" ? messagesReply(1, [{ type: "text", text }])
            : responsesReply(1, [responseText(text)]);
        if (protocol === "messages" && !streaming)
          Object.assign(reply.usage, { input_tokens: 0, cache_read_input_tokens: 19 });
        if (!streaming) return Response.json(reply);
        let wire: string;
        if (protocol === "chat_completions") {
          wire = `data: ${JSON.stringify({
            ...reply, object: "chat.completion.chunk",
            choices: [{ index: 0, delta: { role: "assistant", content: text }, finish_reason: "stop" }],
          })}\n\ndata: [DONE]\n\n`;
        } else if (protocol === "messages") {
          wire = sse("message_start", {
            type: "message_start", message: { ...reply, content: [], stop_reason: null },
          }) + sse("content_block_start", {
            type: "content_block_start", index: 0, content_block: { type: "text", text: "" },
          }) + sse("content_block_delta", {
            type: "content_block_delta", index: 0, delta: { type: "text_delta", text },
          }) + sse("content_block_stop", { type: "content_block_stop", index: 0 })
            + sse("message_delta", {
              type: "message_delta", delta: { stop_reason: "end_turn", stop_sequence: null }, usage: { output_tokens: 7 },
            }) + sse("message_stop", { type: "message_stop" });
        } else {
          const item = { ...responseText(text), role: "assistant" };
          const part = item.content[0];
          wire = sse("response.created", {
            type: "response.created", sequence_number: 0, response: { ...reply, output: [], status: "in_progress" },
          }) + sse("response.output_item.added", {
            type: "response.output_item.added", sequence_number: 1, output_index: 0,
            item: { ...item, status: "in_progress", content: [] },
          }) + sse("response.content_part.added", {
            type: "response.content_part.added", sequence_number: 2, item_id: item.id,
            output_index: 0, content_index: 0, part: { ...part, text: "" },
          }) + sse("response.output_text.delta", {
            type: "response.output_text.delta", sequence_number: 3, item_id: item.id,
            output_index: 0, content_index: 0, delta: text,
          }) + sse("response.output_text.done", {
            type: "response.output_text.done", sequence_number: 4, item_id: item.id,
            output_index: 0, content_index: 0, text,
          }) + sse("response.content_part.done", {
            type: "response.content_part.done", sequence_number: 5, item_id: item.id,
            output_index: 0, content_index: 0, part,
          }) + sse("response.output_item.done", {
            type: "response.output_item.done", sequence_number: 6, output_index: 0, item,
          }) + sse("response.completed", {
            type: "response.completed", sequence_number: 7, response: { ...reply, output: [item] },
          });
        }
        return new Response(wire, { headers: { "content-type": "text/event-stream" } });
      }, (run) => verifyNativeSmoke(run, streaming));
      expect(calls).toBe(2);
    });
  }
}

test("offline live oracle: Chat replays two native tool results before completing", async () => {
  const marker = "fresh-offline-marker";
  let calls = 0;
  await localCase("chat_completions", async (_url, init) => {
    calls++;
    const input = JSON.parse(String(init?.body));
    expect(input.temperature).toBe(0);
    const results = input.messages.filter((message: any) => message.role === "tool");
    if (results.length === 2) {
      expect(JSON.parse(results[0].content)).toEqual({ marker });
      expect(JSON.parse(results[1].content)).toEqual({ written: true });
      return Response.json(chatReply(3, { role: "assistant", content: JSON.stringify({ marker }) }));
    }
    const name = results.length ? "write_marker" : "read_marker";
    return Response.json(chatReply(results.length + 1, {
      role: "assistant", content: null,
      tool_calls: [{
        id: `call_${name}`, type: "function",
        function: { name, arguments: JSON.stringify(results.length ? { marker } : {}) },
      }],
    }, "tool_calls"));
  }, (run) => verifyChatTools(run, marker));
  expect(calls).toBe(6);
});

for (const includesPrefix of [false, true]) {
  test(`offline live oracle: actual Prefix continuation, native includes prefix=${includesPrefix}`, async () => {
    await localCase("chat_completions", async (_url, init) => {
      const input = JSON.parse(String(init?.body));
      expect(input.temperature).toBe(0);
      expect(input.messages.at(-1)).toMatchObject({ role: "assistant", content: '{"marker":"', prefix: true });
      const marker = /\{"marker":"([a-f0-9]+)"\}/.exec(input.messages[0].content)![1];
      expect(marker).toHaveLength(8);
      const content = includesPrefix ? JSON.stringify({ marker }) : marker + '"}';
      return Response.json(chatReply(1, { role: "assistant", content }));
    }, verifyChatPrefix);
  });
}

test("Prefix rejects a correct marker followed by an extra field", async () => {
  await expect(localCase("chat_completions", async (_url, init) => {
    const input = JSON.parse(String(init?.body));
    const marker = /\{"marker":"([a-f0-9]+)"\}/.exec(input.messages[0].content)![1];
    return Response.json(chatReply(1, { role: "assistant", content: marker + '","status":"completed"}' }));
  }, verifyChatPrefix)).rejects.toThrow("to deeply equal");
});

test("the live oracle rejects a missing explicit cap even when the marker is correct", async () => {
  await expect(localCase("chat_completions", async (_url, init) => {
    const input = JSON.parse(String(init?.body));
    const marker = /\{"marker":"([a-f0-9]+)"\}/.exec(input.messages[0].content)![1];
    return Response.json(chatReply(1, { role: "assistant", content: JSON.stringify({ marker }) }));
  }, (run) => verifyNativeSmoke({
    ...run,
    reservations: () => run.reservations().map((request) => request.lane === "gateway"
      ? { ...request, capApplied: true } : request),
  }, false))).rejects.toThrow("expected true to be false");
});

test("the live oracle rejects a lost Prefix flag even if the model happens to continue correctly", async () => {
  await expect(localCase("chat_completions", async (_url, init) => {
    const input = JSON.parse(String(init?.body));
    const marker = /\{"marker":"([a-f0-9]+)"\}/.exec(input.messages[0].content)![1];
    return Response.json(chatReply(1, { role: "assistant", content: marker + '"}' }));
  }, (run) => verifyChatPrefix({
    ...run,
    reservations: () => run.reservations().map((request) => request.lane === "gateway"
      ? { ...request, prefix: false } : request),
  }))).rejects.toThrow("expected false to be true");
});

test("the stable smoke still rejects valid JSON containing the wrong exact marker", async () => {
  await expect(localCase("chat_completions", async () => Response.json(
    chatReply(1, { role: "assistant", content: '{"marker":"wrong"}' }),
  ), (run) => verifyNativeSmoke(run, false))).rejects.toThrow("to deeply equal");
});

test("short live nonces do not remove long-string transport fidelity coverage", async () => {
  const marker = "0123456789abcdef0123456789abcdef";
  await localCase("chat_completions", async (_url, init) => {
    const input = JSON.parse(String(init?.body));
    expect(input.messages[0].content).toContain(marker);
    return Response.json(chatReply(1, { role: "assistant", content: JSON.stringify({ marker }) }));
  }, async (run) => {
    for (const lane of ["direct", "gateway"] as const) {
      const response = await run.post({
        model: "deepseek-flash", temperature: 0, max_tokens: 256,
        thinking: { type: "disabled" }, response_format: { type: "json_object" },
        messages: [{ role: "user", content: `Return only the JSON object {"marker":"${marker}"}.` }],
      }, lane);
      expect(response.status).toBe(200);
      const result = await response.json();
      expect(JSON.parse(result.choices[0].message.content)).toEqual({ marker });
    }
    run.pass({ phases: 1 });
  });
});
