import Anthropic from "@anthropic-ai/sdk";
import { expect, test } from "vitest";
import { chatReply, messagesReply } from "../streaming-tool-loop/deepseek-http-fixtures";
import { NativeHttpRun, type NativeScriptStep } from "../streaming-tool-loop/harness";

const QUESTION = "What is the marker?";
const MARKER = "THREAD_TOOL_RESULT";
const ANSWER = "The marker is known.";
const INPUT = { name: "marker" };

const messages: NativeScriptStep[] = [
  { path: "/messages", json: messagesReply(1, [{ type: "tool_use", id: "toolu_1", name: "lookup", input: INPUT }], "tool_use") },
  { path: "/messages", json: messagesReply(2, [{ type: "text", text: ANSWER }]) },
];
const chat: NativeScriptStep[] = [
  { path: "/chat/completions", json: chatReply(1, { role: "assistant", content: null, tool_calls: [
    { id: "call_1", type: "function", function: { name: "lookup", arguments: JSON.stringify(INPUT) } },
  ] }, "tool_calls") },
  { path: "/chat/completions", json: chatReply(2, { role: "assistant", content: ANSWER }) },
];
const chatRouting = (uri: string) => ({ providers: { behavior: {
  api_base: uri, api_key: "fixture", api_protocol: [{ "*": "chat_completions" }], models: [{ id: "test-model" }],
} } });

const starts: [string, () => Promise<NativeHttpRun>][] = [
  ["a Messages upstream", () => NativeHttpRun.start("messages", messages)],
  ["a Chat Completions upstream", () => NativeHttpRun.start("messages", chat, chatRouting)],
  ["a tenant route", () => NativeHttpRun.start("messages", messages, () => ({ providers: {} }), {})],
];

/** Count how the SDK's own requests used `thread`, without changing them. */
function observed(run: NativeHttpRun) {
  const threads: unknown[] = [];
  const client = new Anthropic({
    baseURL: run.endpoint, apiKey: run.key, maxRetries: 0,
    fetch: async (url, init) => {
      threads.push(JSON.parse(String(init?.body)).thread ?? null);
      return fetch(url, init);
    },
  });
  return { client, threads };
}

test.each(starts)("the official tool runner keeps the whole conversation on %s", async (_, start) => {
  const run = await start();
  try {
    const { client, threads } = observed(run);
    const final = await client.beta.messages.toolRunner({
      model: "test-model", max_tokens: 64, system: "Use the tool.",
      messages: [{ role: "user", content: QUESTION }],
      tools: [{
        name: "lookup", description: "Look up a value", input_schema: { type: "object", properties: { name: { type: "string" } } },
        parse: (input: unknown) => input, run: async () => MARKER,
      }],
    });
    expect(final.content).toMatchObject([{ type: "text", text: ANSWER }]);
    // The runner asks for a thread by default, once, then stops asking.
    expect(threads).toEqual([{ type: "create" }, null, null]);
    const requests = await run.waitForRequests(2);
    expect(requests).toHaveLength(2);
    for (const request of requests) expect(request.body).not.toHaveProperty("thread");
    const second = JSON.stringify(requests[1].body);
    for (const part of ["Use the tool.", QUESTION, "lookup", MARKER]) expect(second).toContain(part);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});

test("SDK callers can recover in the thread helper or skip threads in the tool runner", async () => {
  const run = await NativeHttpRun.start("messages", [1, 2, 3].map((turn) => (
    { path: "/messages", json: messagesReply(turn, [{ type: "text", text: ANSWER }]) }
  )));
  try {
    const { client, threads } = observed(run);
    const thread = client.beta.messages.thread({
      model: "test-model", max_tokens: 64, unsupportedRequestBehavior: "continue_unthreaded",
    });
    await thread.send({ role: "user", content: QUESTION });
    await thread.send({ role: "user", content: "And again?" });
    expect(threads).toEqual([{ type: "create" }, null, null]);
    await client.beta.messages.toolRunner({
      model: "test-model", max_tokens: 64, messages: [{ role: "user", content: QUESTION }], tools: [], thread: false,
    });
    expect(threads.slice(3)).toEqual([null]);
    const requests = await run.waitForRequests(3);
    const second = JSON.stringify(requests[1].body.messages);
    for (const part of [QUESTION, ANSWER, "And again?"]) expect(second).toContain(part);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});

test.each(starts)("direct thread requests fail before %s is called", async (_, start) => {
  const run = await start();
  try {
    const client = new Anthropic({ baseURL: run.endpoint, apiKey: run.key, maxRetries: 0 });
    const threads = [{ type: "create" as const }, { type: "continue" as const, previous_message_id: "msg_1" }];
    for (const thread of threads) for (const stream of [false, true]) {
      const request = client.beta.messages.create({
        model: "test-model", max_tokens: 64, stream, thread, betas: ["message-threads-2026-08-12"],
        messages: [{ role: "user", content: QUESTION }],
      });
      await expect(request).rejects.toMatchObject({
        status: 400, type: "invalid_request_error", errorCode: "thread_unsupported_request",
      });
    }
    expect(run.requests()).toEqual([]);
    await client.beta.messages.create({
      model: "test-model", max_tokens: 64, thread: null, messages: [{ role: "user", content: QUESTION }],
    });
    expect(await run.waitForRequests(1)).toHaveLength(1);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});
