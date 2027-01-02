import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import Anthropic from "@anthropic-ai/sdk";
import OpenAI from "openai";
import { expect, test } from "vitest";
import { chatReply, messagesReply, responseText, responsesReply, sse } from "../streaming-tool-loop/deepseek-http-fixtures";
import { NativeHttpRun, type NativeRequest, type NativeScriptStep } from "../streaming-tool-loop/harness";

const QUESTION = "What does the handbook say?";
const FOUND = "MCP_TOOL_RESULT";
const ANSWER = "The handbook says so.";
const TOKEN = "mcp-client-secret";
const TOOL = "mcp__docs__search";
const INPUT = { query: "handbook" };
const INPUT_SCHEMA = { type: "object", properties: { query: { type: "string" } } };

/** The replies of an MCP server. It also runs on its own in `node -e`, and
 * the configuration would take a template in it for an environment variable. */
function answer(request: any, found: string, inputSchema: object): object | undefined {
  const results: Record<string, object> = {
    "initialize": { protocolVersion: "2025-11-25", capabilities: { tools: {} }, serverInfo: { name: "docs", version: "1" } },
    "tools/list": { tools: [{ name: "search", description: "Search the handbook.", inputSchema }] },
    "tools/call": { content: [{ type: "text", text: found + " " + request.params?.arguments?.query }] },
  };
  if (request.id === undefined) return undefined;
  const result = results[request.method];
  return { jsonrpc: "2.0", id: request.id, ...(result ? { result } : { error: { code: -32601, message: "Method not found" } }) };
}

const STDIO = `const answer = ${answer.toString()};
require("node:readline").createInterface({ input: process.stdin }).on("line", (line) => {
  const reply = answer(JSON.parse(line), ${JSON.stringify(FOUND)}, ${JSON.stringify(INPUT_SCHEMA)});
  if (reply) console.log(JSON.stringify(reply));
});`;

/** An MCP server over HTTP that only the client has a token for. */
async function httpServer() {
  const methods: string[] = [];
  const server = createServer(async (request, response) => {
    let body = "";
    for await (const chunk of request) body += chunk;
    if (request.headers.authorization !== `Bearer ${TOKEN}`) return response.writeHead(401).end();
    if (request.method !== "POST") return response.writeHead(405).end();
    const message = JSON.parse(body);
    methods.push(message.method);
    const reply = answer(message, FOUND, INPUT_SCHEMA);
    if (!reply) return response.writeHead(202).end();
    response.writeHead(200, { "content-type": "application/json" }).end(JSON.stringify(reply));
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address() as AddressInfo;
  return {
    url: `http://127.0.0.1:${port}/mcp`, methods,
    close: () => new Promise<void>((resolve) => { server.close(() => resolve()); server.closeAllConnections(); }),
  };
}

/** The provider gets plain function tools and nothing about the servers. */
function expectPlain(requests: NativeRequest[], url: string) {
  for (const { body } of requests) {
    const text = JSON.stringify(body);
    for (const secret of [url, TOKEN, "mcp_servers", "mcp_toolset", "server_url", "mcp_call"]) expect(text).not.toContain(secret);
    expect(text).toContain(TOOL);
  }
}

const messages: NativeScriptStep[] = [
  { path: "/messages", json: messagesReply(1, [{ type: "tool_use", id: "toolu_1", name: TOOL, input: INPUT }], "tool_use") },
  { path: "/messages", json: messagesReply(2, [{ type: "text", text: ANSWER }]) },
];

const localServer = { local: { name: "local", transport: { type: "stdio", command: process.execPath, args: ["-e", STDIO] } } };

test("the OpenAI SDK approves a call of a stdio server by response id", async () => {
  const run = await NativeHttpRun.start("messages", [
    { path: "/chat/completions", json: chatReply(1, { role: "assistant", content: null, tool_calls: [
      { id: "call_1", type: "function", function: { name: TOOL, arguments: JSON.stringify(INPUT) } },
    ] }, "tool_calls") },
    { path: "/chat/completions", json: chatReply(2, { role: "assistant", content: ANSWER }) },
  ], (uri) => ({
    providers: { behavior: {
      api_base: uri, api_key: "fixture", api_protocol: [{ "*": "chat_completions" }], models: [{ id: "test-model" }],
    } },
    mcp_servers: localServer,
  }));
  try {
    const client = new OpenAI({ baseURL: `${run.endpoint}/v1`, apiKey: run.key, maxRetries: 0 });
    const tools = [{ type: "mcp" as const, server_label: "docs", server_url: "bitrouter:local" }];
    const asked = await client.responses.create({ model: "test-model", input: QUESTION, tools });
    expect(asked.output).toMatchObject([
      { type: "mcp_list_tools", server_label: "docs", tools: [{ name: "search", input_schema: INPUT_SCHEMA }] },
      { type: "mcp_approval_request", server_label: "docs", name: "search", arguments: JSON.stringify(INPUT) },
    ]);
    // The conversation is in the database, not in the process.
    await run.restart();
    const done = await client.responses.create({
      model: "test-model", tools, previous_response_id: asked.id,
      input: [{ type: "mcp_approval_response", approval_request_id: asked.output[1]!.id!, approve: true }],
    });
    expect(done.output).toMatchObject([
      { type: "mcp_call", status: "completed", approval_request_id: asked.output[1]!.id, output: `${FOUND} handbook`, error: null },
      { type: "message", content: [{ type: "output_text", text: ANSWER }] },
    ]);
    expect(done.output_text).toBe(ANSWER);
    const requests = await run.waitForRequests(2);
    expectPlain(requests, "bitrouter:local");
    for (const part of [QUESTION, `${FOUND} handbook`]) expect(JSON.stringify(requests[1]!.body)).toContain(part);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});

test("encrypted reasoning goes back to its provider with each turn", async () => {
  const reasoning = (turn: number) => ({
    id: `rs_${turn}`, type: "reasoning", status: "completed", summary: [], encrypted_content: `sealed-${turn}`,
  });
  const call = { id: "fc_1", type: "function_call", status: "completed", call_id: "call_1", name: TOOL, arguments: JSON.stringify(INPUT) };
  const run = await NativeHttpRun.start("responses", [
    { path: "/responses", json: responsesReply(1, [reasoning(1), call]) },
    { path: "/responses", json: responsesReply(2, [reasoning(2), responseText(ANSWER)]) },
    { path: "/responses", json: responsesReply(3, [responseText("Yes.")]) },
  ], (uri) => ({
    providers: { behavior: {
      api_base: uri, api_key: "fixture", api_protocol: [{ "*": "responses" }], models: [{ id: "test-model" }],
    } },
    mcp_servers: localServer,
  }));
  try {
    const client = new OpenAI({ baseURL: `${run.endpoint}/v1`, apiKey: run.key, maxRetries: 0 });
    const first = await client.responses.create({
      model: "test-model", input: QUESTION,
      tools: [{ type: "mcp", server_label: "docs", server_url: "bitrouter:local", require_approval: "never" }],
    });
    expect(first.output.map((item) => item.type)).toEqual(["mcp_list_tools", "reasoning", "mcp_call", "reasoning", "message"]);
    await run.restart();
    const second = await client.responses.create({ model: "test-model", input: "Sure?", previous_response_id: first.id });
    expect(second.output_text).toBe("Yes.");
    const requests = await run.waitForRequests(3);
    const sealed = requests.map(({ body }) => body.input.flatMap((item: any) => item.encrypted_content ?? []));
    expect(sealed).toEqual([[], ["sealed-1"], ["sealed-1", "sealed-2"]]);
    for (const { body } of requests) expect(body.previous_response_id ?? null).toBeNull();
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); }
});

test("the Anthropic SDK streams the calls of a remote server", async () => {
  const stream = (turn: number, content_block: object, delta: object, stop_reason: string) => {
    const { content, stop_reason: _, ...start } = messagesReply(turn, []) as Record<string, unknown>;
    return [
      sse("message_start", { type: "message_start", message: { ...start, content, stop_reason: null } }),
      sse("content_block_start", { type: "content_block_start", index: 0, content_block }),
      sse("content_block_delta", { type: "content_block_delta", index: 0, delta }),
      sse("content_block_stop", { type: "content_block_stop", index: 0 }),
      sse("message_delta", { type: "message_delta", delta: { stop_reason, stop_sequence: null }, usage: { output_tokens: 9 } }),
      sse("message_stop", { type: "message_stop" }),
    ].join("");
  };
  const server = await httpServer();
  const run = await NativeHttpRun.start("messages", [
    { path: "/messages", sse: stream(1, { type: "tool_use", id: "toolu_1", name: TOOL, input: {} },
      { type: "input_json_delta", partial_json: JSON.stringify(INPUT) }, "tool_use") },
    { path: "/messages", sse: stream(2, { type: "text", text: "" }, { type: "text_delta", text: ANSWER }, "end_turn") },
    { path: "/messages", json: messagesReply(3, [{ type: "text", text: "Again." }]) },
  ], (uri) => ({
    providers: { behavior: {
      api_base: uri, api_key: "fixture", api_protocol: [{ "*": "messages" }], models: [{ id: "test-model" }],
    } },
    server_tools: { mcp_private_hosts: ["127.0.0.1"] },
  }));
  try {
    const client = new Anthropic({ baseURL: run.endpoint, apiKey: run.key, maxRetries: 0 });
    const request = {
      model: "test-model", max_tokens: 64, betas: ["mcp-client-2026-11-21"],
      mcp_servers: [{ type: "url" as const, name: "docs", url: server.url, authorization_token: TOKEN }],
      tools: [{ type: "mcp_toolset" as const, mcp_server_name: "docs" }],
    };
    const question = { role: "user" as const, content: QUESTION };
    const reply = await client.beta.messages.stream({ ...request, messages: [question] }).finalMessage();
    expect(reply.stop_reason).toBe("end_turn");
    expect(reply.content).toMatchObject([
      { type: "mcp_tool_listing", mcp_server_name: "docs", tools: [{ name: "search" }] },
      { type: "mcp_tool_use", id: "toolu_1", name: "search", server_name: "docs", input: INPUT },
      { type: "mcp_tool_result", tool_use_id: "toolu_1", is_error: false, content: [{ type: "text", text: `${FOUND} handbook` }] },
      { type: "text", text: ANSWER },
    ]);
    // With its listing in the history, the server is not contacted again.
    const before = server.methods.length;
    const again = await client.beta.messages.create({
      ...request, messages: [question, { role: "assistant", content: reply.content }, { role: "user", content: "Sure?" }],
    });
    expect(again.content).toMatchObject([{ type: "text", text: "Again." }]);
    expect(server.methods).toHaveLength(before);
    expect(server.methods.filter((method) => method === "tools/call")).toHaveLength(1);
    const requests = await run.waitForRequests(3);
    expectPlain(requests, server.url);
    expect(JSON.stringify(requests[2]!.body)).toContain(`${FOUND} handbook`);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); await server.close(); }
});

test("the Anthropic SDK confirms a call in a thread", async () => {
  const server = await httpServer();
  const run = await NativeHttpRun.start("messages", messages, (uri) => ({
    providers: { behavior: {
      api_base: uri, api_key: "fixture", api_protocol: [{ "*": "messages" }], models: [{ id: "test-model" }],
    } },
    server_tools: { mcp_private_hosts: ["127.0.0.1"] },
  }));
  try {
    const client = new Anthropic({ baseURL: run.endpoint, apiKey: run.key, maxRetries: 0 });
    const shared = {
      model: "test-model", max_tokens: 64, betas: ["mcp-client-2025-11-20", "message-threads-2026-08-12"],
      mcp_servers: [{ type: "url" as const, name: "docs", url: server.url, authorization_token: TOKEN }],
    };
    // Approval is a BitRouter extension, so the SDK has no types for it.
    const policy = { default_config: { permission_policy: { type: "always_ask" } } } as object;
    const asked = await client.beta.messages.create({
      ...shared, thread: { type: "create" }, messages: [{ role: "user", content: QUESTION }],
      tools: [{ type: "mcp_toolset", mcp_server_name: "docs", ...policy }],
    });
    expect(asked.stop_reason).toBe("tool_use");
    expect(asked.content).toMatchObject([{ type: "mcp_tool_use", id: "toolu_1", name: "search", evaluated_permission: "ask" }]);
    expect(server.methods).not.toContain("tools/call");
    const confirmation: any = { type: "mcp_tool_confirmation", tool_use_id: "toolu_1", result: "allow" };
    const done = await client.beta.messages.create({
      ...shared, thread: { type: "continue", previous_message_id: asked.id }, messages: [{ role: "user", content: [confirmation] }],
    });
    expect(done.content).toMatchObject([
      { type: "mcp_tool_result", tool_use_id: "toolu_1", is_error: false, content: [{ type: "text", text: `${FOUND} handbook` }] },
      { type: "text", text: ANSWER },
    ]);
    expectPlain(await run.waitForRequests(2), server.url);
    expect(run.errors()).toEqual([]);
  } finally { await run.dispose(); await server.close(); }
});
