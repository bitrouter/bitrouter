import { rm } from "node:fs/promises";
import { join } from "node:path";
import Anthropic from "@anthropic-ai/sdk";
import { expect, test } from "vitest";
import { chatReply, messagesReply, sse } from "../streaming-tool-loop/deepseek-http-fixtures";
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

type Start = [string, () => Promise<NativeHttpRun>];
const threaded: Start[] = [
  ["a Messages upstream", () => NativeHttpRun.start("messages", messages)],
  ["a Chat Completions upstream", () => NativeHttpRun.start("messages", chat, chatRouting)],
];
const tenant: Start = ["a tenant route", () => NativeHttpRun.start("messages", messages, () => ({ providers: {} }), {})];
const text = (...turns: string[]): NativeScriptStep[] => turns.map((answer, index) => (
  { path: "/messages", json: messagesReply(index + 1, [{ type: "text", text: answer }]) }
));
const BETA = "message-threads-2026-08-12";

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

test.each([...threaded, tenant])("the official tool runner keeps the whole conversation on %s", async (name, start) => {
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
    // The runner asks for a thread by default. Without one it stops asking.
    expect(threads).toEqual(name === tenant[0]
      ? [{ type: "create" }, null, null]
      : [{ type: "create" }, { type: "continue", previous_message_id: expect.any(String) }]);
    const requests = await run.waitForRequests(2);
    expect(requests).toHaveLength(2);
    for (const request of requests) expect(request.body).not.toHaveProperty("thread");
    const second = JSON.stringify(requests[1].body);
    for (const part of ["Use the tool.", QUESTION, "lookup", MARKER]) expect(second).toContain(part);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});

test("the official thread helper continues, branches and survives a restart", async () => {
  const run = await NativeHttpRun.start("messages", text("first answer", "second answer", "another answer"));
  try {
    const { client, threads } = observed(run);
    const thread = client.beta.messages.thread({ model: "test-model", max_tokens: 64, system: "Be brief." });
    const first = await thread.send({ role: "user", content: QUESTION });
    await run.restart();
    await thread.send({ role: "user", content: "And again?" });
    const again = await client.beta.messages.create({
      model: "test-model", max_tokens: 64, betas: [BETA],
      thread: { type: "continue", previous_message_id: first.id }, messages: [{ role: "user", content: "Or else?" }],
    });
    expect(again.content).toMatchObject([{ type: "text", text: "another answer" }]);
    const next = { type: "continue", previous_message_id: first.id };
    expect(threads).toEqual([{ type: "create" }, next, next]);

    const requests = await run.waitForRequests(3);
    const said = requests.map(({ body }) => JSON.stringify(body));
    for (const body of said) expect(body).toContain("Be brief.");
    for (const part of [QUESTION, "first answer", "And again?"]) expect(said[1]).toContain(part);
    for (const part of [QUESTION, "first answer", "Or else?"]) expect(said[2]).toContain(part);
    expect(said[2]).not.toContain("And again?");
    for (const { body } of requests) expect(body).not.toHaveProperty("thread");
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});

test("a streamed reply continues with everything the client saw", async () => {
  const block = (index: number, content_block: object, ...deltas: object[]) => [
    sse("content_block_start", { type: "content_block_start", index, content_block }),
    ...deltas.map((delta) => sse("content_block_delta", { type: "content_block_delta", index, delta })),
    sse("content_block_stop", { type: "content_block_stop", index }),
  ];
  const { content, stop_reason, ...start } = messagesReply(1, []) as Record<string, unknown>;
  const stream = [
    sse("message_start", { type: "message_start", message: { ...start, content, stop_reason: null } }),
    ...block(0, { type: "thinking", thinking: "", signature: "" },
      { type: "thinking_delta", thinking: "look " }, { type: "thinking_delta", thinking: "it up" },
      { type: "signature_delta", signature: "c2lnbmVk" }),
    ...block(1, { type: "text", text: "" }, { type: "text_delta", text: "One " }, { type: "text_delta", text: "moment." }),
    ...block(2, { type: "tool_use", id: "toolu_1", name: "lookup", input: {} },
      { type: "input_json_delta", partial_json: '{"name":' }, { type: "input_json_delta", partial_json: '"marker"}' }),
    sse("message_delta", { type: "message_delta", delta: { stop_reason: "tool_use", stop_sequence: null }, usage: { output_tokens: 9 } }),
    sse("message_stop", { type: "message_stop" }),
  ].join("");
  const run = await NativeHttpRun.start("messages", [
    { path: "/messages", sse: stream }, { path: "/messages", json: messagesReply(2, [{ type: "text", text: ANSWER }]) },
  ]);
  try {
    const { client } = observed(run);
    const shared = { model: "test-model", max_tokens: 64, betas: [BETA] };
    const first = await client.beta.messages.stream({
      ...shared, thread: { type: "create" }, messages: [{ role: "user", content: QUESTION }],
      tools: [{ name: "lookup", input_schema: { type: "object" } }],
    }).finalMessage();
    const result = { type: "tool_result" as const, tool_use_id: "toolu_1", content: MARKER };
    await client.beta.messages.create({
      ...shared, thread: { type: "continue", previous_message_id: first.id }, messages: [{ role: "user", content: [result] }],
    });
    const requests = await run.waitForRequests(2);
    const [, reply, answer] = requests[1].body.messages;
    expect(reply).toEqual({ role: "assistant", content: [
      { type: "thinking", thinking: "look it up", signature: "c2lnbmVk" },
      { type: "text", text: "One moment." },
      { type: "tool_use", id: "toolu_1", name: "lookup", input: INPUT },
    ] });
    expect(JSON.stringify(answer)).toContain(MARKER);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});

test("a lost thread gives the public error, and the helper replays it", async () => {
  const run = await NativeHttpRun.start("messages", text("first answer", "second answer"));
  try {
    const { client, threads } = observed(run);
    const lost = client.beta.messages.create({
      model: "test-model", max_tokens: 64, betas: [BETA],
      thread: { type: "continue", previous_message_id: "msg_unknown" }, messages: [{ role: "user", content: QUESTION }],
    });
    await expect(lost).rejects.toMatchObject({ status: 404, type: "not_found_error", errorCode: "thread_not_found" });
    expect(run.requests()).toEqual([]);

    const thread = client.beta.messages.thread({ model: "test-model", max_tokens: 64 });
    await thread.send({ role: "user", content: QUESTION });
    // Stored conversations cannot be read without the key that encrypted them.
    await rm(join(run.root, "continuation.key"));
    await run.restart();
    await thread.send({ role: "user", content: "And again?" });
    expect(threads.slice(1)).toEqual([
      { type: "create" }, { type: "continue", previous_message_id: expect.any(String) }, { type: "create" },
    ]);
    const requests = await run.waitForRequests(2);
    const second = JSON.stringify(requests[1].body);
    for (const part of [QUESTION, "first answer", "And again?"]) expect(second).toContain(part);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});

test("direct thread requests fail before a tenant route is called", async () => {
  const run = await tenant[1]();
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
