import { afterEach, expect, test } from "vitest";
import { mkdtemp, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { LiveLedger, readLiveLimits, type LiveLimits } from "./live-budget";
import { prepareLiveRequest, startLiveProvider, summarizeResponse } from "./live-provider";
import { livePiModel } from "./harness";

const roots: string[] = [];
const providers: Awaited<ReturnType<typeof startLiveProvider>>[] = [];
afterEach(async () => {
  await Promise.all(providers.splice(0).map((provider) => provider.close()));
  await Promise.all(roots.splice(0).map((root) => rm(root, { recursive: true, force: true })));
});

async function setup(
  protocol: "chat_completions" | "messages" | "responses",
  transport: typeof fetch, changes: Partial<LiveLimits> = {},
) {
  const root = await mkdtemp(join(tmpdir(), "br-relay-"));
  roots.push(root);
  const limits = { ...readLiveLimits({
    BITROUTER_BEHAVIOR_LIVE: "1", DEEPSEEK_BEHAVIOR_API_KEY: "test-only",
    BITROUTER_BEHAVIOR_MAX_REQUESTS: "3", BITROUTER_BEHAVIOR_MAX_TOOL_TURNS: "2",
    BITROUTER_BEHAVIOR_MAX_OUTPUT_TOKENS: "512",
    BITROUTER_BEHAVIOR_MAX_RESERVED_OUTPUT_TOKENS: "1024",
  })!, ...changes };
  const ledger = LiveLedger.create(root, limits);
  const provider = await startLiveProvider(
    protocol, "provider-secret-canary", ledger.startCase("relay", protocol), transport,
  );
  providers.push(provider);
  return { provider, ledger, limits };
}

test.each([256, 4096])("Pi explicitly requests the approved %i-token output cap", async (maxOutputTokens) => {
  const { limits } = await setup("messages", async () => new Response(), { maxOutputTokens });
  for (const [protocol, field, body] of [
    ["messages", "max_tokens", { messages: [] }],
    ["responses", "max_output_tokens", { input: [], store: false }],
  ] as const) {
    const model = JSON.parse(JSON.stringify(livePiModel(limits.maxOutputTokens, protocol)));
    expect(model).toMatchObject({ id: "deepseek-flash", name: "DeepSeek Flash", maxTokens: maxOutputTokens });
    if (protocol === "messages") expect(model.samplingParams).toBeUndefined();
    else expect(model.samplingParams).toEqual({ reasoning: { effort: "none" } });
    const prepared = prepareLiveRequest(protocol, {
      model: model.id, ...body, [field]: model.maxTokens,
    }, limits);
    expect(prepared.reservation.outputTokens).toBe(maxOutputTokens);
    expect(prepared.reservation.capApplied).toBe(false);
    expect(() => prepareLiveRequest(protocol, {
      model: model.id, ...body, [field]: maxOutputTokens + 1,
    }, limits)).toThrow("output_cap");
  }
});

test("protocol caps are explicit, bounded and recorded; an omitted cap is a visible test policy", async () => {
  const { limits } = await setup("chat_completions", async () => new Response());
  for (const [protocol, field, body] of [
    ["chat_completions", "max_tokens", { messages: [] }],
    ["messages", "max_tokens", { messages: [] }],
    ["responses", "max_output_tokens", { input: [], store: false }],
  ] as const) {
    const prepared = prepareLiveRequest(protocol, { model: "deepseek-flash", ...body }, limits);
    expect(prepared.body[field]).toBe(512);
    expect(prepared.reservation.capApplied).toBe(true);
    expect(prepared.reservation.outputTokens).toBe(512);
    expect(() => prepareLiveRequest(protocol, {
      model: "deepseek-flash", ...body, [field]: 513,
    }, limits)).toThrow("output_cap");
  }
  expect(() => prepareLiveRequest("responses", {
    model: "deepseek-flash", previous_response_id: "opaque", input: [],
  }, limits)).toThrow("stateful_request");
  expect(() => prepareLiveRequest("chat_completions", {
    model: "other-model", messages: [],
  }, limits)).toThrow("model_not_allowed");
  for (const [extra, reason] of [
    [{ n: 2 }, "multiple_completions"],
    [{ background: true }, "background_request"],
    [{ tools: [{ type: "web_search" }] }, "server_tool"],
    [{ tools: [{ type: "tool_search" }] }, "server_tool"],
    [{ input: [{ role: "user", content: [{ type: "input_file", file_id: "opaque" }] }] }, "media_not_in_scope"],
  ] as const) {
    expect(() => prepareLiveRequest("responses", {
      model: "deepseek-flash", input: "text", ...extra,
    }, limits)).toThrow(reason);
  }
});

test("tool-turn bounds conservatively count requests containing native tool outputs", async () => {
  const { limits } = await setup("messages", async () => new Response());
  for (const [protocol, body] of [
    ["chat_completions", { messages: [{ role: "tool", tool_call_id: "c", content: "data" }] }],
    ["messages", { messages: [{ role: "user", content: [{ type: "tool_result", tool_use_id: "c" }] }] }],
    ["responses", { input: [{ type: "custom_tool_call_output", call_id: "c", output: "data" }] }],
  ] as const) {
    expect(prepareLiveRequest(protocol, { model: "deepseek-flash", ...body }, limits)
      .reservation.toolFollowup).toBe(true);
  }
});

test("only fixed official targets receive a server-side key; reports contain no headers or content", async () => {
  const sent: { url: string; headers: Headers; body: any }[] = [];
  const { provider, ledger } = await setup("chat_completions", async (url, init) => {
    sent.push({ url: String(url), headers: new Headers(init?.headers), body: JSON.parse(String(init?.body)) });
    return Response.json({
      choices: [{ message: { content: "reply-secret-canary" }, finish_reason: "stop" }],
      usage: { prompt_tokens: 10, completion_tokens: 2, prompt_cache_hit_tokens: 9, prompt_cache_miss_tokens: 1 },
    });
  });
  const response = await fetch(provider.url + "/chat/completions", {
    method: "POST", headers: { authorization: `Bearer ${provider.key}`, "content-type": "application/json" },
    body: JSON.stringify({ model: "deepseek-flash", messages: [{ role: "user", content: "prompt-secret-canary" }] }),
  });
  expect(response.status).toBe(200);
  await response.text();
  provider.pass();
  expect(sent).toHaveLength(1);
  expect(sent[0].url).toBe("https://api.deepseek.com/beta/chat/completions");
  expect(sent[0].headers.get("authorization")).toBe("Bearer provider-secret-canary");
  expect(sent[0].body.max_tokens).toBe(512);
  const report = JSON.stringify(ledger.report());
  for (const secret of ["provider-secret-canary", provider.key, "prompt-secret-canary", "reply-secret-canary"])
    expect(report).not.toContain(secret);
  expect(ledger.report().cases[0].requests[0].response?.usage).toMatchObject({
    prompt_cache_hit_tokens: 9, prompt_cache_miss_tokens: 1,
  });
});

test("unsupported paths and oversized caps stop without an upstream attempt", async () => {
  let calls = 0;
  const { provider, ledger } = await setup("responses", async () => { calls++; return new Response(); });
  const response = await fetch(provider.url + "/responses", {
    method: "POST", headers: { authorization: `Bearer ${provider.key}`, "content-type": "application/json" },
    body: JSON.stringify({ model: "deepseek-flash", input: "data", max_output_tokens: 1000 }),
  });
  expect(response.status).toBe(429);
  expect(calls).toBe(0);
  expect(ledger.report().totals.requests).toBe(0);
  const redirected = await fetch(provider.url + "/files", {
    method: "POST", headers: { authorization: `Bearer ${provider.key}` }, body: "{}",
  });
  expect(redirected.status).toBe(429);
  expect(calls).toBe(0);
});

test("HTTP failures do not retry, expose provider errors or permit another paid request", async () => {
  let calls = 0;
  const { provider, ledger } = await setup("messages", async () => {
    calls++;
    return new Response("provider-private-error-canary", { status: 503 });
  });
  const post = () => fetch(provider.url + "/messages", {
    method: "POST", headers: { "x-api-key": provider.key, "content-type": "application/json" },
    body: JSON.stringify({ model: "deepseek-flash", max_tokens: 256, messages: [] }),
  });
  expect((await post()).status).toBe(502);
  expect((await post()).status).toBe(429);
  expect(calls).toBe(1);
  expect(ledger.report().totals.reservedOutputTokens).toBe(256);
  expect(JSON.stringify(ledger.report())).not.toContain("provider-private-error-canary");
});

test("SSE forwarding remains incremental, with bounded source-only usage and terminal evidence", async () => {
  let release: (() => void) | undefined;
  const gate = new Promise<void>((resolve) => { release = resolve; });
  const { provider, ledger } = await setup("chat_completions", async () => {
    const encoder = new TextEncoder();
    return new Response(new ReadableStream({
      async start(controller) {
        controller.enqueue(encoder.encode('data: {"choices":[{"delta":{"content":"first"}}]}\n\n'));
        await gate;
        controller.enqueue(encoder.encode('data: {"choices":[{"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}\n\ndata: [DONE]\n\n'));
        controller.close();
      },
    }), { headers: { "content-type": "text/event-stream" } });
  });
  const response = await fetch(provider.url + "/chat/completions", {
    method: "POST", headers: { authorization: `Bearer ${provider.key}`, "content-type": "application/json" },
    body: JSON.stringify({ model: "deepseek-flash", max_tokens: 256, stream: true, messages: [] }),
  });
  const reader = response.body!.getReader();
  const first = await reader.read();
  expect(new TextDecoder().decode(first.value)).toContain("first");
  release!();
  while (!(await reader.read()).done) { /* Drain the actual streaming boundary. */ }
  provider.pass();
  expect(ledger.report().cases[0].requests[0].response).toMatchObject({
    terminal: "completed", events: 3, usage: { prompt_tokens: 1, completion_tokens: 1 },
  });
});

test("terminal parsing rejects truncation, errors, unsafe usage and meaningful post-DONE data", () => {
  for (const text of [
    'data: {"choices":[]}\n',
    'data: [DONE]\n\ndata: {"usage":{"prompt_tokens":1}}\n\n',
    'data: {"error":{"message":"never-retain-this"}}\n\n',
    'data: {"usage":{"completion_tokens":-1}}\n\ndata: [DONE]\n\n',
  ]) {
    expect(() => summarizeResponse("chat_completions", true, text)).toThrow();
  }
  const summary = summarizeResponse("responses", false, JSON.stringify({
    status: "completed", output: [],
    usage: { input_tokens: 1, output_tokens: 2, unrecognized: "never-retain-this" },
  }));
  expect(summary.usage).toEqual({ input_tokens: 1, output_tokens: 2 });
  expect(() => summarizeResponse("responses", false, '{"status":"completed","output":[]}'))
    .toThrow("missing_usage");
  expect(() => summarizeResponse("chat_completions", false,
    '{"choices":[{"finish_reason":"length"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}'))
    .toThrow("upstream_incomplete");
});

test("even an HTTP 200 echo of the real credential cannot enter the client or evidence", async () => {
  const { provider, ledger } = await setup("chat_completions", async () => Response.json({
    choices: [{ message: { content: "provider-secret-canary" }, finish_reason: "stop" }],
    usage: { prompt_tokens: 1, completion_tokens: 1 },
  }));
  const response = await fetch(provider.url + provider.path, {
    method: "POST", headers: { authorization: `Bearer ${provider.key}`, "content-type": "application/json" },
    body: JSON.stringify({ model: "deepseek-flash", messages: [], max_tokens: 128 }),
  });
  expect(response.status).toBe(502);
  expect(await response.text()).not.toContain("provider-secret-canary");
  expect(ledger.report().stopped).toBe("credential_in_response");
  expect(JSON.stringify(ledger.report())).not.toContain("provider-secret-canary");
});

test("a credential split across streaming chunks is quarantined before any complete line escapes", async () => {
  const { provider, ledger } = await setup("chat_completions", async () => {
    const encoder = new TextEncoder();
    return new Response(new ReadableStream({
      start(controller) {
        controller.enqueue(encoder.encode('data: {"choices":[{"delta":{"content":"provider-secret-'));
        controller.enqueue(encoder.encode('canary"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}\n\ndata: [DONE]\n\n'));
        controller.close();
      },
    }), { headers: { "content-type": "text/event-stream" } });
  });
  const response = await fetch(provider.url + provider.path, {
    method: "POST", headers: { authorization: `Bearer ${provider.key}`, "content-type": "application/json" },
    body: JSON.stringify({ model: "deepseek-flash", messages: [], max_tokens: 128, stream: true }),
  });
  expect(response.status).toBe(502);
  expect(await response.text()).not.toContain("provider-secret");
  expect(ledger.report().stopped).toBe("credential_in_response");
});

test("request and response byte bounds fail closed without an unbounded buffer or another attempt", async () => {
  let calls = 0;
  const small = await setup("responses", async () => { calls++; return new Response(); }, { maxRequestBytes: 100 });
  const rejected = await fetch(small.provider.url + small.provider.path, {
    method: "POST", headers: { authorization: `Bearer ${small.provider.key}`, "content-type": "application/json" },
    body: JSON.stringify({ model: "deepseek-flash", input: "x".repeat(1000), max_output_tokens: 128 }),
  });
  expect(rejected.status).toBe(429);
  expect(calls).toBe(0);
  expect(small.ledger.report().stopped).toBe("request_bytes");

  const large = await setup("responses", async () => {
    calls++;
    return Response.json({ status: "completed", output: [], extra: "x".repeat(1000) });
  }, { maxResponseBytes: 100 });
  const failed = await fetch(large.provider.url + large.provider.path, {
    method: "POST", headers: { authorization: `Bearer ${large.provider.key}`, "content-type": "application/json" },
    body: JSON.stringify({ model: "deepseek-flash", input: "short", max_output_tokens: 128 }),
  });
  expect(failed.status).toBe(502);
  expect(calls).toBe(1);
  expect(large.ledger.report().stopped).toBe("response_bytes");
  expect(large.ledger.report().totals.reservedOutputTokens).toBe(128);
});

test("the command deadline aborts an in-flight provider call and never refunds its allowance", async () => {
  let aborted = false;
  const { provider, ledger } = await setup("responses", async (_url, init) =>
    new Promise<Response>((_resolve, reject) => {
      init!.signal!.addEventListener("abort", () => {
        aborted = true;
        reject(new Error("private-provider-network-detail"));
      }, { once: true });
    }), { timeoutMs: 500 });
  await fetch(provider.url + provider.path, {
    method: "POST", headers: { authorization: `Bearer ${provider.key}`, "content-type": "application/json" },
    body: JSON.stringify({ model: "deepseek-flash", input: "short", max_output_tokens: 128 }),
  }).then((response) => response.text()).catch(() => undefined);
  expect(aborted).toBe(true);
  expect(ledger.report().stopped).toBe("deadline_or_disconnect");
  expect(ledger.report().totals).toMatchObject({ requests: 1, reservedOutputTokens: 128 });
  expect(JSON.stringify(ledger.report())).not.toContain("private-provider-network-detail");
});
