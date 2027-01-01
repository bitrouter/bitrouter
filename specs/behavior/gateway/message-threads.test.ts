import Anthropic from "@anthropic-ai/sdk";
import { expect, test } from "vitest";
import { chatReply, messagesReply, sse } from "../streaming-tool-loop/deepseek-http-fixtures";
import { NativeHttpRun, type NativeRouting, type NativeScriptStep } from "../streaming-tool-loop/harness";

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

type Thread = Anthropic.Beta.Messages.MessageCreateParams["thread"];
const BETAS = ["message-threads-2026-08-12"];
const LOOKUP = { type: "tool_use", id: "toolu_1", name: "lookup", input: INPUT };
const native = (turn: number) => messagesReply(turn, []).id;
const answer = (turn: number, path = "/messages"): NativeScriptStep => (
  { path, json: messagesReply(turn, [{ type: "text", text: ANSWER }]) }
);
const failure = (status: number, type: string, message: string, code?: string, path = "/messages"): NativeScriptStep => (
  { path, status, json: { type: "error", error: { type, message, ...(code && { details: { error_code: code } }) } } }
);

/** The same reply as a Messages stream. */
function streamed(turn: number, block: Record<string, any>, stop: string): NativeScriptStep {
  const { content: _, stop_reason: __, ...message } = messagesReply(turn, []);
  const [start, delta] = block.type === "text"
    ? [{ ...block, text: "" }, { type: "text_delta", text: block.text }]
    : [{ ...block, input: {} }, { type: "input_json_delta", partial_json: JSON.stringify(block.input) }];
  return { path: "/messages", sse: [
    { type: "message_start", message: { ...message, content: [], stop_reason: null } },
    { type: "content_block_start", index: 0, content_block: start },
    { type: "content_block_delta", index: 0, delta },
    { type: "content_block_stop", index: 0 },
    { type: "message_delta", delta: { stop_reason: stop, stop_sequence: null }, usage: { output_tokens: 7 } },
    { type: "message_stop" },
  ].map((event) => sse(event.type, event)).join("") };
}

/** One provider that keeps threads, ahead of any others. */
const keeping = (others?: (uri: string) => Record<string, object>, routers?: object) => (uri: string): NativeRouting => ({
  providers: {
    behavior: {
      api_base: others ? `${uri}/first` : uri, api_key: "fixture", api_protocol: [{ "*": "messages" }],
      models: [{ id: "test-model" }], message_threads: true,
    },
    ...others?.(uri),
  },
  ...(routers && { routers: { chat: routers } }),
});

test.each([false, true])("the official tool runner continues a thread with stream %s", async (stream) => {
  const run = await NativeHttpRun.start("messages", stream
    ? [streamed(1, LOOKUP, "tool_use"), streamed(2, { type: "text", text: ANSWER }, "end_turn")]
    : messages, keeping());
  try {
    const { client, threads } = observed(run);
    const final = await client.beta.messages.toolRunner({
      model: "test-model", max_tokens: 64, system: "Use the tool.", stream,
      messages: [{ role: "user", content: QUESTION }],
      tools: [{
        name: "lookup", description: "Look up a value", input_schema: { type: "object", properties: { name: { type: "string" } } },
        parse: (input: unknown) => input, run: async () => MARKER,
      }],
    }).runUntilDone();
    expect(final.content).toMatchObject([{ type: "text", text: ANSWER }]);
    const [first, second] = (await run.waitForRequests(2)).map((request) => request.body);
    expect(first).toMatchObject({ thread: { type: "create" }, tools: [{ name: "lookup" }] });
    expect(JSON.stringify(first.system)).toContain("Use the tool.");
    // The client holds the gateway's id, and the upstream gets back its own.
    expect(threads).toEqual([
      { type: "create" }, { type: "continue", previous_message_id: expect.stringMatching(/^msg_[\w-]{60,}$/) },
    ]);
    expect(JSON.stringify(threads)).not.toContain(native(1));
    expect(second).toMatchObject({
      thread: { type: "continue", previous_message_id: native(1) },
      messages: [{ role: "user", content: [{ type: "tool_result", tool_use_id: "toolu_1" }] }],
    });
    expect(second.messages).toHaveLength(1);
    for (const member of ["system", "tools"]) expect(second).not.toHaveProperty(member);
    expect(run.requests()).toHaveLength(2);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});

test("a thread outlives the gateway process, and one the upstream lost is replayed", async () => {
  const run = await NativeHttpRun.start("messages", [
    answer(1), answer(2), failure(404, "not_found_error", "gone", "thread_not_found"), answer(3),
  ], keeping());
  try {
    const { client } = observed(run);
    const thread = client.beta.messages.thread({ model: "test-model", max_tokens: 64, system: "Be brief." });
    await thread.send({ role: "user", content: "one" });
    await run.restart();
    await thread.send({ role: "user", content: "two" });
    await thread.send({ role: "user", content: "three" });
    const bodies = (await run.waitForRequests(4)).map((request) => request.body);
    expect(bodies.map(({ thread }) => thread)).toEqual([
      { type: "create" },
      { type: "continue", previous_message_id: native(1) },
      { type: "continue", previous_message_id: native(2) },
      { type: "create" },
    ]);
    expect(bodies.map(({ messages }) => messages.length)).toEqual([1, 1, 1, 5]);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});

test.each(["messages", "chat_completions"])("a failed continuation moves the whole conversation to a %s provider", async (protocol) => {
  const overloaded = failure(529, "overloaded_error", "busy", undefined, "/first/messages");
  const other = protocol === "messages" ? answer(2, "/second/messages") : {
    path: "/second/chat/completions", json: chatReply(2, { role: "assistant", content: ANSWER }),
  };
  const run = await NativeHttpRun.start("messages", [
    answer(1, "/first/messages"), overloaded, overloaded, other, answer(3, "/first/messages"),
  ], (uri) => ({
    ...keeping((uri) => ({ second: {
      api_base: `${uri}/second`, api_key: "fixture", api_protocol: [{ "*": protocol }], models: [{ id: "test-model" }],
    } }))(uri),
    models: { "test-model": { endpoints: ["behavior", "second"].map((provider) => ({ provider, service_id: "test-model" })) } },
  }));
  try {
    const { client, threads } = observed(run);
    const thread = client.beta.messages.thread({ model: "test-model", max_tokens: 64 });
    for (const content of ["one", "two", "three"]) await thread.send({ role: "user", content });
    const requests = await run.waitForRequests(5);
    expect(requests.map(({ path, body }) => [path.split("/")[1], body.thread?.type, body.messages.length])).toEqual([
      ["first", "create", 1], ["first", "continue", 1], ["first", "create", 3], ["second", undefined, 3],
      // The second provider's reply cannot be continued, so the next turn starts over.
      ["first", "create", 5],
    ]);
    expect(threads.map((value: any) => value.type)).toEqual(["create", "continue", "create", "continue", "create"]);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});

test("a thread keeps its named router, whose system prompt is sent once", async () => {
  const run = await NativeHttpRun.start("messages", [answer(1), answer(2)], keeping(undefined, {
    selection: { kind: "model", model: "test-model" }, defaults: { system_prompt: "Router prompt." },
  }));
  try {
    const client = new Anthropic({ baseURL: run.endpoint, apiKey: run.key, maxRetries: 0 });
    const send = (model: string, thread: Thread) => client.beta.messages.create({
      model, max_tokens: 64, thread, betas: BETAS, messages: [{ role: "user", content: QUESTION }],
    });
    const { id } = await send("bitrouter/chat", { type: "create" });
    const next = { type: "continue" as const, previous_message_id: id };
    for (const [model, thread] of [
      ["test-model", next],
      ["bitrouter/chat", { ...next, previous_message_id: native(1) }],
    ] as const) await expect(send(model, thread)).rejects.toMatchObject({
      status: 404, type: "not_found_error", errorCode: "thread_not_found",
    });
    await send("bitrouter/chat", next);
    const bodies = (await run.waitForRequests(2)).map((request) => request.body);
    expect(JSON.stringify(bodies[0].system)).toContain("Router prompt.");
    expect(bodies[1]).not.toHaveProperty("system");
    expect(bodies).toHaveLength(2);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});

test("a continuation may add no messages, and upstream thread errors name the gateway's id", async () => {
  const run = await NativeHttpRun.start("messages", [
    { path: "/messages", json: messagesReply(1, [{ type: "text", text: ANSWER }], "pause_turn") },
    answer(2),
    failure(400, "invalid_request_error", `${native(1)} was already continued`, "thread_already_continued"),
  ], keeping());
  try {
    const client = new Anthropic({ baseURL: run.endpoint, apiKey: run.key, maxRetries: 0 });
    const send = (thread: Thread, messages: Anthropic.Beta.BetaMessageParam[]) => (
      client.beta.messages.create({ model: "test-model", max_tokens: 64, thread, betas: BETAS, messages })
    );
    const { id, stop_reason } = await send({ type: "create" }, [{ role: "user", content: QUESTION }]);
    expect(stop_reason).toBe("pause_turn");
    const next = { type: "continue" as const, previous_message_id: id };
    await send(next, []);
    await expect(send(next, [])).rejects.toMatchObject({
      status: 400, errorCode: "thread_already_continued", message: expect.stringContaining(`${id} was already continued`),
    });
    const bodies = (await run.waitForRequests(3)).map((request) => request.body);
    expect(bodies[1].messages).toEqual([]);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});
