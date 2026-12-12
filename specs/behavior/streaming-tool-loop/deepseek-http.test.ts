import { expect, test } from "vitest";
import { NativeHttpRun, type NativeProtocol } from "./harness";
import {
  IMAGE_URL, PNG, PATCH, SCHEMA,
  CHAT_COMPATIBILITY, MESSAGES_COMPATIBILITY, RESPONSES_COMPATIBILITY,
  chatReply, messagesReply, responsesReply, responseText,
  nativeRouting, sse, parseSse,
} from "./deepseek-http-fixtures";

async function json(run: NativeHttpRun, input: object): Promise<any> {
  const response = await run.post(input);
  const text = await response.text();
  expect(response.status, text).toBe(200);
  return JSON.parse(text);
}

function expectPublicId(id: unknown, upstreamId: string) {
  expect(id).toEqual(expect.any(String));
  expect(id).not.toBe("");
  expect(id).not.toBe(upstreamId);
}

test("Chat: thinking + strict tools + JSON + images survive three full-history generations", async () => {
  const call = (id: string, name: string) => ({
    id, type: "function", function: { name, arguments: '{"marker":"fresh-marker"}' },
  });
  const first = chatReply(1, {
    role: "assistant", content: null, reasoning_content: "First inspect the marker.",
    tool_calls: [call("call_read", "read_marker")],
  }, "tool_calls");
  const second = chatReply(2, {
    role: "assistant", content: null, reasoning_content: "Now write the exact marker.",
    tool_calls: [call("call_write", "write_marker")],
  }, "tool_calls");
  const final = chatReply(3, { role: "assistant", content: '{"marker":"fresh-marker"}' });
  const run = await NativeHttpRun.start("chat_completions", [first, second, final].map((reply) => ({
    path: "/chat/completions", json: reply,
  })), nativeRouting("chat_completions", CHAT_COMPATIBILITY));
  try {
    const request = {
      model: "test-model",
      thinking: { type: "enabled" },
      response_format: { type: "json_object" },
      tools: ["read_marker", "write_marker"].map((name) => ({
        type: "function", function: { name, strict: name === "read_marker", parameters: SCHEMA },
      })),
      messages: [{
        role: "user", content: [
          { type: "text", text: "Read then write the marker. Return JSON." },
          { type: "image_url", image_url: { url: IMAGE_URL, detail: "high" } },
        ],
      }] as object[],
    };
    const a = await json(run, request);
    expectPublicId(a.id, first.id);
    expect(a.choices[0].finish_reason).toBe("tool_calls");
    expect(a.choices[0].message.reasoning_content).toBe(first.choices[0].message.reasoning_content);
    expect(a.choices[0].message.tool_calls).toEqual(first.choices[0].message.tool_calls);
    request.messages.push(a.choices[0].message, {
      role: "tool", tool_call_id: "call_read", content: "fresh-marker",
    });
    const b = await json(run, request);
    expectPublicId(b.id, second.id);
    expect(b.choices[0].finish_reason).toBe("tool_calls");
    expect(b.choices[0].message.reasoning_content).toBe(second.choices[0].message.reasoning_content);
    request.messages.push(b.choices[0].message, {
      role: "tool", tool_call_id: "call_write", content: "written fresh-marker",
    });
    const c = await json(run, request);
    expectPublicId(c.id, final.id);
    expect(new Set([a.id, b.id, c.id]).size).toBe(3);
    expect(c.choices[0].finish_reason).toBe("stop");
    expect(c.choices[0].message.content).toBe('{"marker":"fresh-marker"}');
    expect(c.usage).toMatchObject(final.usage);
    const captured = await run.waitForRequests(3);
    expect(captured.map((r) => r.path)).toEqual(Array(3).fill("/chat/completions"));
    expect(captured.map((r) => r.body.messages.length)).toEqual([1, 3, 5]);
    const history = captured[2].body.messages;
    expect(history.map((message: any) => message.role)).toEqual(["user", "assistant", "tool", "assistant", "tool"]);
    expect(history[0].content).toMatchObject([
      { type: "text", text: "Read then write the marker. Return JSON." },
      { type: "image_url", image_url: { url: IMAGE_URL, detail: "high" } },
    ]);
    expect(history[1].reasoning_content).toBe("First inspect the marker.");
    expect(history[1].tool_calls).toMatchObject([call("call_read", "read_marker")]);
    expect(history[2]).toMatchObject({ tool_call_id: "call_read", content: "fresh-marker" });
    expect(history[3].reasoning_content).toBe("Now write the exact marker.");
    expect(history[3].tool_calls).toMatchObject([call("call_write", "write_marker")]);
    expect(history[4]).toMatchObject({ tool_call_id: "call_write", content: "written fresh-marker" });
    for (const { body } of captured) {
      expect(body.thinking).toEqual(request.thinking);
      expect(body.response_format).toEqual(request.response_format);
      expect(body.tools).toHaveLength(2);
      expect(body.tools).toMatchObject(request.tools);
    }
    expect(run.errors()).toEqual([]);
  } finally {
    await run.dispose();
  }
});

test("Messages: unsigned thinking, deferred tool references, mid-system additions and image results replay", async () => {
  const first = messagesReply(1, [
    { type: "thinking", thinking: "Search before loading the tool." },
    { type: "tool_use", id: "tool_search", name: "search_tools", input: { query: "marker" } },
  ], "tool_use");
  const second = messagesReply(2, [
    { type: "thinking", thinking: "Read the loaded marker tool." },
    { type: "tool_use", id: "tool_read", name: "read_marker", input: { marker: "fresh-marker" } },
  ], "tool_use");
  const final = messagesReply(3, [{ type: "text", text: '{"marker":"fresh-marker"}' }]);
  const run = await NativeHttpRun.start("messages", [first, second, final].map((reply) => ({
    path: "/messages", json: reply,
  })), nativeRouting("messages", MESSAGES_COMPATIBILITY));
  try {
    const request = {
      model: "test-model", max_tokens: 2048,
      thinking: { type: "enabled", budget_tokens: 1024 },
      output_config: { format: { type: "json_schema", schema: SCHEMA } },
      system: [{ type: "text", text: "Preserve full history." }],
      tools: [
        { name: "search_tools", strict: false, input_schema: { type: "object", properties: { query: { type: "string" } } } },
        { name: "read_marker", input_schema: SCHEMA, strict: true, defer_loading: true },
      ],
      messages: [{ role: "user", content: [{ type: "text", text: "Read the marker." }] }] as object[],
    };
    const a = await json(run, request);
    expectPublicId(a.id, first.id);
    expect(a.stop_reason).toBe("tool_use");
    expect(a.content).toEqual(first.content);
    request.messages.push(
      { role: "assistant", content: a.content },
      { role: "user", content: [{
        type: "tool_result", tool_use_id: "tool_search",
        content: [{ type: "tool_reference", tool_name: "read_marker" }],
      }] },
      { role: "system", content: [{
        type: "tool_addition", tool: { type: "tool_reference", name: "read_marker" },
      }] },
    );
    const b = await json(run, request);
    expectPublicId(b.id, second.id);
    expect(b.stop_reason).toBe("tool_use");
    expect(b.content).toEqual(second.content);
    request.messages.push(
      { role: "assistant", content: b.content },
      { role: "user", content: [{
        type: "tool_result", tool_use_id: "tool_read",
        content: [
          { type: "text", text: "fresh-marker" },
          { type: "image", source: { type: "base64", media_type: "image/png", data: PNG } },
        ],
      }] },
    );
    const c = await json(run, request);
    expectPublicId(c.id, final.id);
    expect(new Set([a.id, b.id, c.id]).size).toBe(3);
    expect(c.stop_reason).toBe("end_turn");
    expect(c.content).toEqual(final.content);
    expect(c.usage).toMatchObject({
      input_tokens: 19, output_tokens: 7, cache_read_input_tokens: 11,
    });
    // Messages omits optional zero-valued cache-write counters on rendering.
    expect(c.usage.cache_creation_input_tokens ?? 0).toBe(0);
    const captured = await run.waitForRequests(3);
    const history = captured[2].body.messages;
    expect(history.map((message: any) => message.role)).toEqual(["user", "assistant", "user", "system", "assistant", "user"]);
    expect(history[1].content).toMatchObject(first.content);
    expect(history[2].content).toMatchObject([{
      type: "tool_result", tool_use_id: "tool_search",
      content: [{ type: "tool_reference", tool_name: "read_marker" }],
    }]);
    expect(history[3].content).toMatchObject([{
      type: "tool_addition", tool: { type: "tool_reference", name: "read_marker" },
    }]);
    expect(history[4].content).toMatchObject(second.content);
    expect(history[5].content).toMatchObject([{
      type: "tool_result", tool_use_id: "tool_read", content: [
        { type: "text", text: "fresh-marker" },
        { type: "image", source: { type: "base64", media_type: "image/png", data: PNG } },
      ],
    }]);
    for (const { body, path } of captured) {
      expect(path).toBe("/messages");
      expect(body.tools).toHaveLength(2);
      expect(body.tools).toMatchObject(request.tools);
      expect(body.thinking).toEqual(request.thinking);
      expect(body.output_config).toEqual(request.output_config);
      const systemText = typeof body.system === "string" ? body.system
        : body.system.map((block: any) => block.text ?? "").join("");
      expect(systemText).toBe("Preserve full history.");
    }
    expect(run.errors()).toEqual([]);
  } finally {
    await run.dispose();
  }
});

test("Responses: full-history tool search + raw custom apply_patch + image output, without continuation IDs", async () => {
  const reasoningText = "Search the client tool catalog, then apply the complete patch.";
  const first = responsesReply(1, [{
    type: "reasoning", id: "rs_search",
    summary: [],
    content: [{ type: "reasoning_text", text: reasoningText }],
  }, {
    type: "tool_search_call", id: "tsc_marker", call_id: "call_search",
    execution: "client", status: "completed", arguments: { query: "apply patch" },
  }]);
  const second = responsesReply(2, [{
    type: "custom_tool_call", id: "ctc_patch", call_id: "call_patch",
    name: "apply_patch", input: PATCH, status: "completed",
  }]);
  const final = responsesReply(3, [responseText('{"marker":"fresh-marker"}')]);
  const run = await NativeHttpRun.start("responses", [first, second, final].map((reply) => ({
    path: "/responses", json: reply,
  })), nativeRouting("responses", RESPONSES_COMPATIBILITY));
  try {
    const patchTool = { type: "custom", name: "apply_patch", format: { type: "text" } };
    const request = {
      model: "test-model", store: false,
      reasoning: { effort: "high", summary: "auto" },
      text: { format: { type: "json_schema", name: "result", strict: true, schema: SCHEMA } },
      tools: [{
        type: "tool_search", execution: "client",
        description: "Find client tools", parameters: { type: "object" },
      }, patchTool],
      input: [{
        role: "user", content: [
          { type: "input_text", text: "Find the patch tool, apply a patch, report JSON." },
          { type: "input_image", image_url: IMAGE_URL, detail: "high" },
        ],
      }] as object[],
    };
    const a = await json(run, request);
    expectPublicId(a.id, first.id);
    expect(a.status).toBe("completed");
    expect(a.output).toHaveLength(2);
    expect(a.output[0]).toMatchObject({
      type: "reasoning", content: [{ type: "reasoning_text", text: reasoningText }],
    });
    expect(a.output[1]).toMatchObject({
      type: "tool_search_call", call_id: "call_search",
      execution: "client", status: "completed", arguments: { query: "apply patch" },
    });
    request.input.push(...a.output, {
      type: "tool_search_output", call_id: "call_search", execution: "client",
      tools: [{ type: "function", name: "read_marker", strict: false, parameters: SCHEMA }],
    });
    const b = await json(run, request);
    expectPublicId(b.id, second.id);
    expect(b.output).toHaveLength(1);
    expect(b.output[0]).toMatchObject({
      type: "custom_tool_call", call_id: "call_patch",
      name: "apply_patch", input: PATCH,
    });
    expect(b.output[0].input).toBe(PATCH);
    request.input.push(...b.output, {
      type: "custom_tool_call_output", call_id: "call_patch", output: "patch applied",
    }, {
      type: "function_call", id: "fc_image", call_id: "call_image",
      name: "read_marker", arguments: '{"marker":"fresh-marker"}', status: "completed",
    }, {
      type: "function_call_output", call_id: "call_image",
      output: [
        { type: "input_text", text: "fresh-marker" },
        { type: "input_image", image_url: IMAGE_URL, detail: "high" },
      ],
    });
    const c = await json(run, request);
    expectPublicId(c.id, final.id);
    expect(new Set([a.id, b.id, c.id]).size).toBe(3);
    expect(c.status).toBe("completed");
    expect(c.store).toBe(false);
    expect(c.previous_response_id ?? null).toBeNull();
    expect(c.output).toHaveLength(1);
    expect(c.output[0]).toMatchObject({
      type: "message", role: "assistant",
      content: [{ type: "output_text", text: '{"marker":"fresh-marker"}' }],
    });
    expect(c.usage).toMatchObject(final.usage);
    const captured = await run.waitForRequests(3);
    const history = captured[2].body.input;
    expect(history.map((item: any) => item.type ?? "message")).toEqual([
      "message", "reasoning", "tool_search_call", "tool_search_output",
      "custom_tool_call", "custom_tool_call_output", "function_call", "function_call_output",
    ]);
    expect(history[0].content).toMatchObject([
      { type: "input_text", text: "Find the patch tool, apply a patch, report JSON." },
      { type: "input_image", image_url: IMAGE_URL, detail: "high" },
    ]);
    // Complete inline reasoning is replayable without granting authority to an
    // unproven upstream item ID. Summary-only provider state is not a substitute.
    expect(history[1]).toMatchObject({
      type: "reasoning", content: [{ type: "reasoning_text", text: reasoningText }],
    });
    expect(history[1].id).toBeUndefined();
    expect(history[2]).toMatchObject({
      type: "tool_search_call", call_id: "call_search",
      execution: "client", arguments: { query: "apply patch" },
    });
    expect(history[3]).toMatchObject({
      type: "tool_search_output", call_id: "call_search", execution: "client",
      tools: [{ type: "function", name: "read_marker", strict: false, parameters: SCHEMA }],
    });
    expect(history[4]).toMatchObject({
      type: "custom_tool_call", call_id: "call_patch", name: "apply_patch", input: PATCH,
    });
    expect(history[5]).toMatchObject({
      type: "custom_tool_call_output", call_id: "call_patch", output: "patch applied",
    });
    expect(history[6]).toMatchObject({
      type: "function_call", call_id: "call_image", name: "read_marker",
    });
    expect(JSON.parse(history[6].arguments)).toEqual({ marker: "fresh-marker" });
    expect(history[7]).toMatchObject({
      type: "function_call_output", call_id: "call_image", output: [
        { type: "input_text", text: "fresh-marker" },
        { type: "input_image", image_url: IMAGE_URL, detail: "high" },
      ],
    });
    for (const { body, path } of captured) {
      expect(path).toBe("/responses");
      expect(body.previous_response_id).toBeUndefined();
      expect(body.conversation).toBeUndefined();
      expect(body.store).toBe(false);
      expect(body.tools).toHaveLength(2);
      expect(body.tools).toMatchObject(request.tools);
      expect(body.text).toMatchObject(request.text);
      expect(body.reasoning).toEqual(request.reasoning);
    }
    // The returned ID must not secretly create a gateway continuation handle.
    const followup = await run.post({
      model: "test-model", input: "ID-only followup", previous_response_id: c.id,
    });
    const rejected = await followup.text();
    expect(followup.status, rejected).toBeGreaterThanOrEqual(400);
    expect(followup.status, rejected).toBeLessThan(500);
    expect(run.requests()).toHaveLength(3);
    expect(run.errors()).toEqual([]);
  } finally {
    await run.dispose();
  }
});

test("Chat prefix:true selects only the configured supporting Beta route; ordinary Chat stays ordinary", async () => {
  const reply = chatReply(1, { role: "assistant", content: "continued" });
  const run = await NativeHttpRun.start("chat_completions", [
    { path: "/ordinary/chat/completions", json: reply },
    { path: "/beta/chat/completions", json: reply },
    { path: "/ordinary/chat/completions", json: reply },
  ], (uri) => ({
    providers: Object.fromEntries(["ordinary", "beta"].map((name) => [name, {
      api_base: `${uri}/${name}`, api_key: "synthetic-fixture",
      api_protocol: [{ "*": "chat_completions" }],
      models: [{ id: "test-model", compatibility: {
        chat_completions: { supports_prefix_completion: name === "beta" },
      } }],
    }])),
    models: { "test-model": {
      strategy: "priority",
      endpoints: [
        { provider: "ordinary", service_id: "test-model" },
        { provider: "beta", service_id: "test-model" },
      ],
    } },
  }));
  try {
    await json(run, { model: "test-model", messages: [{ role: "user", content: "ordinary" }] });
    const prefix = { role: "assistant", content: "prefix", prefix: true };
    await json(run, { model: "test-model", messages: [
      { role: "user", content: "continue" }, prefix,
    ] });
    await json(run, { model: "test-model", messages: [
      { role: "user", content: "ordinary false" },
      { role: "assistant", content: "not a prefix", prefix: false },
    ] });
    const captured = await run.waitForRequests(3);
    expect(captured.map((r) => r.path)).toEqual([
      "/ordinary/chat/completions", "/beta/chat/completions", "/ordinary/chat/completions",
    ]);
    expect(captured[1].body.messages.at(-1)).toMatchObject(prefix);
    expect(captured[0].body.messages[0].prefix).toBeUndefined();
    expect(run.errors()).toEqual([]);
  } finally {
    await run.dispose();
  }
});

for (const messages of [
  [{ role: "user", content: "not assistant", prefix: true }],
  [{ role: "assistant", content: "not final", prefix: true }, { role: "user", content: "later" }],
  [{ role: "user", content: "continue" }, { role: "assistant", content: "no supported target", prefix: true }],
]) {
  test(`Chat prefix rejects invalid placement or unsupported target before send: ${JSON.stringify(messages)}`, async () => {
    const run = await NativeHttpRun.start("chat_completions", []);
    try {
      const response = await run.post({ model: "test-model", messages });
      const body = await response.text();
      expect(response.status, body).toBeGreaterThanOrEqual(400);
      expect(response.status, body).toBeLessThan(500);
      expect(body).toMatch(/prefix|support|compatible/i);
      expect(run.requests()).toEqual([]);
    } finally {
      await run.dispose();
    }
  });
}

for (const continuation of [
  { previous_response_id: "resp_uploaded_elsewhere" },
  { conversation: "conv_uploaded_elsewhere" },
  { conversation: { id: "conv_uploaded_elsewhere" } },
]) {
  test(`DeepSeek Responses rejects ID-only continuation before send: ${JSON.stringify(continuation)}`, async () => {
    const run = await NativeHttpRun.start("responses", [], nativeRouting("responses", RESPONSES_COMPATIBILITY));
    try {
      const response = await run.post({
        model: "behavior:test-model", input: "follow up", ...continuation,
      });
      const body = await response.text();
      expect(response.status, body).toBeGreaterThanOrEqual(400);
      expect(response.status, body).toBeLessThan(500);
      const error = JSON.parse(body).error;
      expect(error.type).toBe("invalid_request_error");
      expect(error.code).toMatch(/^(invalid_request|model_conversion_incompatible)$/);
      expect(run.requests()).toEqual([]);
    } finally {
      await run.dispose();
    }
  });
}

test("Other Responses providers retain opaque previous_response_id continuation", async () => {
  const run = await NativeHttpRun.start("responses", [{
    path: "/responses", json: responsesReply(1, [responseText("continued")]),
  }]);
  try {
    const result = await json(run, {
      model: "behavior:test-model", input: "follow up", previous_response_id: "resp_native_provider",
    });
    expect(result.status).toBe("completed");
    const [captured] = await run.waitForRequests(1);
    expect(captured.body.previous_response_id).toBe("resp_native_provider");
    expect(run.errors()).toEqual([]);
  } finally {
    await run.dispose();
  }
});

test("Stateful Responses preserves real server tool-search output plus text and mapped native continuation", async () => {
  const first = responsesReply(1, [{
    type: "tool_search_call", id: "server-call", execution: "server",
    call_id: null, status: "completed", arguments: { paths: ["weather"] },
  }, {
    type: "tool_search_output", id: "server-output", execution: "server",
    call_id: null, status: "completed", tools: [{
      type: "namespace", name: "weather", tools: [{ type: "function", name: "clock" }],
    }],
  }, responseText("server search completed")]);
  const final = responsesReply(2, [responseText("continued server search")]);
  const run = await NativeHttpRun.start("responses", [
    { path: "/responses", json: first },
    { path: "/responses", json: final },
  ]);
  try {
    const tools = [{ type: "tool_search", execution: "server", description: "Existing native server search" }];
    const a = await json(run, { model: "behavior:test-model", input: "find the weather clock", tools });
    expectPublicId(a.id, first.id);
    expect(a.status).toBe("completed");
    expect(a.output).toHaveLength(3);
    expect(a.output[0]).toMatchObject({
      type: "tool_search_call", execution: "server", call_id: null,
      status: "completed", arguments: { paths: ["weather"] },
    });
    expect(a.output[1]).toMatchObject({
      type: "tool_search_output", execution: "server", call_id: null,
      status: "completed", tools: [{
        type: "namespace", name: "weather", tools: [{ type: "function", name: "clock" }],
      }],
    });
    expect(a.output[2]).toMatchObject({
      type: "message", role: "assistant",
      content: [{ type: "output_text", text: "server search completed" }],
    });
    const b = await json(run, {
      model: "behavior:test-model", previous_response_id: a.id,
      input: "continue with that server search", tools,
    });
    expectPublicId(b.id, final.id);
    expect(b.id).not.toBe(a.id);
    expect(b.status).toBe("completed");
    expect(b.output).toMatchObject([{
      type: "message", role: "assistant",
      content: [{ type: "output_text", text: "continued server search" }],
    }]);
    const requests = await run.waitForRequests(2);
    expect(requests[1].body.previous_response_id).toBe(first.id);
    expect(requests[1].body.previous_response_id).not.toBe(a.id);
    expect(requests[1].body.tools).toMatchObject(tools);
    expect(requests[1].body.input).toMatchObject([{
      role: "user", content: [{ type: "input_text", text: "continue with that server search" }],
    }]);
    expect(run.errors()).toEqual([]);
  } finally {
    await run.dispose();
  }
});

test("Stateless DeepSeek Responses rejects server tool-search declarations and history before send", async () => {
  const run = await NativeHttpRun.start("responses", [], nativeRouting("responses", RESPONSES_COMPATIBILITY));
  try {
    const response = await run.post({
      model: "behavior:test-model", store: false,
      tools: [{ type: "tool_search", execution: "server" }],
      input: [{
        type: "tool_search_call", id: "server-call", execution: "server",
        call_id: null, status: "completed", arguments: { paths: ["weather"] },
      }, {
        type: "tool_search_output", id: "server-output", execution: "server",
        call_id: null, status: "completed", tools: [],
      }, { role: "user", content: "continue" }],
    });
    const body = await response.text();
    expect(response.status, body).toBeGreaterThanOrEqual(400);
    expect(response.status, body).toBeLessThan(500);
    expect(run.requests(), body).toEqual([]);
  } finally {
    await run.dispose();
  }
});

test("Strict Anthropic Messages rejects unsigned thinking history before upstream send", async () => {
  const run = await NativeHttpRun.start("messages", []);
  try {
    const response = await run.post({
      model: "test-model", max_tokens: 256, messages: [
        { role: "user", content: "first" },
        { role: "assistant", content: [{ type: "thinking", thinking: "unsigned native reasoning" }] },
        { role: "user", content: "follow up" },
      ],
    });
    const body = await response.text();
    expect(response.status, body).toBeGreaterThanOrEqual(400);
    expect(response.status, body).toBeLessThan(500);
    expect(body).toMatch(/signature|thinking|compatible/i);
    expect(run.requests()).toEqual([]);
  } finally {
    await run.dispose();
  }
});

for (const streamed of [false, true]) {
  test(`Messages fallback renders unsigned thinking using the actual serving target (${streamed ? "stream" : "JSON"})`, async () => {
    const reply = messagesReply(1, [
      { type: "thinking", thinking: "native unsigned reasoning" },
      { type: "text", text: "fallback completed" },
    ]);
    const stream = sse("message_start", {
      type: "message_start", message: { ...reply, content: [], stop_reason: null },
    }) + sse("content_block_start", {
      type: "content_block_start", index: 0, content_block: { type: "thinking", thinking: "" },
    }) + sse("content_block_delta", {
      type: "content_block_delta", index: 0,
      delta: { type: "thinking_delta", thinking: "native unsigned reasoning" },
    }) + sse("content_block_stop", { type: "content_block_stop", index: 0 })
      + sse("content_block_start", {
        type: "content_block_start", index: 1, content_block: { type: "text", text: "" },
      }) + sse("content_block_delta", {
        type: "content_block_delta", index: 1,
        delta: { type: "text_delta", text: "fallback completed" },
      }) + sse("content_block_stop", { type: "content_block_stop", index: 1 })
      + sse("message_delta", {
        type: "message_delta", delta: { stop_reason: "end_turn" }, usage: { output_tokens: 7 },
      }) + sse("message_stop", { type: "message_stop" });
    const run = await NativeHttpRun.start("messages", [
      { path: "/strict/messages", status: 503, json: { error: { type: "overloaded_error", message: "synthetic overload" } } },
      streamed ? { path: "/deepseek/messages", sse: stream } : { path: "/deepseek/messages", json: reply },
    ], (uri) => ({
      providers: Object.fromEntries(["strict", "deepseek"].map((name) => [name, {
        api_base: `${uri}/${name}`, api_key: "synthetic-fixture",
        api_protocol: [{ "*": "messages" }],
        models: [{ id: "test-model", compatibility: name === "deepseek" ? MESSAGES_COMPATIBILITY : {} }],
      }])),
      models: { "test-model": {
        strategy: "priority",
        endpoints: [
          { provider: "strict", service_id: "test-model" },
          { provider: "deepseek", service_id: "test-model" },
        ],
      } },
    }));
    try {
      const response = await run.post({
        model: "test-model", max_tokens: 256, stream: streamed,
        messages: [{ role: "user", content: "hello" }],
      });
      const body = await response.text();
      expect(response.status, body).toBe(200);
      if (streamed) {
        const frames = parseSse(body);
        expect(frames.find(({ data }) => data.delta?.type === "thinking_delta")?.data.delta.thinking)
          .toBe("native unsigned reasoning");
        expect(frames.filter(({ data }) => data.type === "message_stop")).toHaveLength(1);
        expect(frames.some(({ data }) => data.type === "error")).toBe(false);
      } else {
        expect(JSON.parse(body).content).toEqual(reply.content);
        expect(JSON.parse(body).stop_reason).toBe("end_turn");
      }
      expect((await run.waitForRequests(2)).map((request) => request.path)).toEqual([
        "/strict/messages", "/deepseek/messages",
      ]);
      expect(run.errors()).toEqual([]);
    } finally {
      await run.dispose();
    }
  });
}

test("Already-uploaded file references remain provider-affine; no gateway Files API is added", async () => {
  const run = await NativeHttpRun.start("responses", [{
    path: "/responses", json: responsesReply(1, [responseText("read uploaded reference")]),
  }], (uri) => ({
    providers: Object.fromEntries(["first", "second"].map((name) => [name, {
      api_base: uri, api_key: "synthetic-fixture",
      api_protocol: [{ "*": "responses" }],
      models: [{
        id: "test-model", capabilities: ["file_input"],
        compatibility: RESPONSES_COMPATIBILITY,
      }],
    }])),
    models: { "test-model": {
      strategy: "priority",
      endpoints: ["first", "second"].map((provider) => ({ provider, service_id: "test-model" })),
    } },
  }));
  try {
    const input = [{ role: "user", content: [{ type: "input_file", file_id: "file_already_uploaded" }] }];
    const rejected = await run.post({ model: "test-model", input });
    expect(rejected.status, await rejected.text()).toBe(400);
    expect(run.requests()).toEqual([]);
    const accepted = await json(run, { model: "first:test-model", input });
    expect(accepted.status).toBe("completed");
    const [captured] = await run.waitForRequests(1);
    expect(captured.body.input[0].content).toEqual(input[0].content);
    const files = await fetch(run.endpoint + "/v1/files", { method: "POST" });
    expect(files.status).toBe(404);
    expect(run.requests()).toHaveLength(1);
    expect(run.errors()).toEqual([]);
  } finally {
    await run.dispose();
  }
});

test("Generic Anthropic Messages retains existing deferred declarations without DeepSeek loading history", async () => {
  const run = await NativeHttpRun.start("messages", [{
    path: "/messages", json: messagesReply(1, [{ type: "text", text: "ordinary Anthropic" }]),
  }]);
  try {
    const tools = [
      { name: "search_tools", input_schema: { type: "object" } },
      { name: "read_marker", input_schema: SCHEMA, defer_loading: true },
    ];
    const response = await json(run, {
      model: "test-model", max_tokens: 256, tools,
      messages: [{ role: "user", content: "ordinary tool declarations" }],
    });
    expect(response.stop_reason).toBe("end_turn");
    expect((await run.waitForRequests(1))[0].body.tools).toMatchObject(tools);
    expect(run.errors()).toEqual([]);
  } finally {
    await run.dispose();
  }
});

for (const protocol of ["chat_completions", "messages", "responses"] as NativeProtocol[]) {
  for (const placement of ["user", "tool-result"] as const) {
    test(`${protocol}: Pro-like native target without image_input rejects ${placement} image before send`, async () => {
      const compatibility = protocol === "chat_completions" ? CHAT_COMPATIBILITY
        : protocol === "messages" ? MESSAGES_COMPATIBILITY : RESPONSES_COMPATIBILITY;
      const run = await NativeHttpRun.start(protocol, [], nativeRouting(
        protocol, compatibility, ["tools", "reasoning", "file_input"],
      ));
      try {
        let input: object;
        if (protocol === "chat_completions") {
          const image = { type: "image_url", image_url: { url: IMAGE_URL } };
          input = {
            messages: placement === "user" ? [{ role: "user", content: [image] }] : [
              { role: "user", content: "inspect image" },
              { role: "assistant", tool_calls: [{
                id: "call_image", type: "function", function: { name: "inspect", arguments: "{}" },
              }] },
              { role: "tool", tool_call_id: "call_image", content: [image] },
            ],
            tools: [{ type: "function", function: { name: "inspect", parameters: { type: "object" } } }],
          };
        } else if (protocol === "messages") {
          const image = { type: "image", source: { type: "base64", media_type: "image/png", data: PNG } };
          input = {
            max_tokens: 256,
            messages: placement === "user" ? [{ role: "user", content: [image] }] : [
              { role: "user", content: "inspect image" },
              { role: "assistant", content: [{ type: "tool_use", id: "call_image", name: "inspect", input: {} }] },
              { role: "user", content: [{ type: "tool_result", tool_use_id: "call_image", content: [image] }] },
            ],
            tools: [{ name: "inspect", input_schema: { type: "object" } }],
          };
        } else {
          const image = { type: "input_image", image_url: IMAGE_URL };
          input = {
            store: false,
            input: placement === "user" ? [{ role: "user", content: [image] }] : [
              { role: "user", content: "inspect image" },
              { type: "function_call", call_id: "call_image", name: "inspect", arguments: "{}" },
              { type: "function_call_output", call_id: "call_image", output: [image] },
            ],
            tools: [{ type: "function", name: "inspect", parameters: { type: "object" } }],
          };
        }
        const response = await run.post({ model: "test-model", ...input });
        const body = await response.text();
        expect(run.requests(), body).toEqual([]);
        expect(response.status, body).toBeGreaterThanOrEqual(400);
        expect(response.status, body).toBeLessThan(500);
        expect(body).toMatch(/image|support|capability|compatible/i);
      } finally {
        await run.dispose();
      }
    });
  }
}

test("Stateless Responses rejects unproven summary-only reasoning IDs before send", async () => {
  const run = await NativeHttpRun.start("responses", [], nativeRouting("responses", RESPONSES_COMPATIBILITY));
  try {
    const response = await run.post({
      model: "test-model", store: false, input: [
        { type: "reasoning", id: "rs_unproven", summary: [{ type: "summary_text", text: "Not the complete reasoning." }] },
        { role: "user", content: "continue" },
      ],
    });
    const body = await response.text();
    expect(response.status, body).toBeGreaterThanOrEqual(400);
    expect(response.status, body).toBeLessThan(500);
    expect(body).toMatch(/reasoning|history|inline|compatible/i);
    expect(run.requests()).toEqual([]);
  } finally {
    await run.dispose();
  }
});

for (const protocol of ["messages", "responses"] as const) {
  test(`${protocol}: client tool discovery is rejected on a target that has not opted in`, async () => {
    const run = await NativeHttpRun.start(protocol, [], protocol === "messages"
      ? nativeRouting("messages", { messages: { unsigned_thinking: true, deferred_tool_loading: false } })
      : undefined);
    try {
      const request = protocol === "messages" ? {
        messages: [{ role: "user", content: "load a tool" }], max_tokens: 256,
        tools: [
          { name: "search_tools", input_schema: { type: "object" } },
          { name: "read_marker", input_schema: SCHEMA, defer_loading: true },
        ],
      } : {
        input: "load a tool",
        tools: [{ type: "tool_search", execution: "client", parameters: { type: "object" } }],
      };
      const response = await run.post({ model: "test-model", ...request });
      const body = await response.text();
      expect(response.status, body).toBeGreaterThanOrEqual(400);
      expect(response.status, body).toBeLessThan(500);
      expect(body).toMatch(/tool|defer|support|compatible/i);
      expect(run.requests()).toEqual([]);
    } finally {
      await run.dispose();
    }
  });
}

for (const protocol of ["chat_completions", "messages", "responses"] as NativeProtocol[]) {
  test(`${protocol}: ordinary inference accepts bodies above 16 MiB into validation but rejects above 48 MiB`, async () => {
    const run = await NativeHttpRun.start(protocol, []);
    try {
      // Invalid typed model ensures no provider execution. Only the HTTP body
      // limit is under test; these are not real media or private project data.
      for (const [megabytes, overLimit] of [[17, false], [49, true]] as const) {
        const response = await run.post({ model: 0, probe: "x".repeat(megabytes * 1024 * 1024) });
        await response.text();
        if (overLimit) expect(response.status).toBe(413);
        else {
          expect(response.status).toBeGreaterThanOrEqual(400);
          expect(response.status).toBeLessThan(500);
          expect(response.status).not.toBe(413);
        }
      }
      expect(run.requests()).toEqual([]);
    } finally {
      await run.dispose();
    }
  });
}

for (const protocol of ["chat_completions", "messages", "responses"] as NativeProtocol[]) {
  for (const complete of [true, false]) {
    test(`${protocol}: native streaming IDs/events ${complete ? "complete exactly once" : "never fabricate completion after EOF"}`, async () => {
      let stream: string;
      if (protocol === "chat_completions") {
        const chunk = (delta: object, finish_reason: string | null) => ({
          id: "chatcmpl_native_stream", object: "chat.completion.chunk",
          created: 1_700_000_000, model: "test-model",
          choices: [{ index: 0, delta, finish_reason }],
        });
        stream = `data: ${JSON.stringify(chunk({ role: "assistant", content: "native" }, null))}\n\n`;
        if (complete) stream += `data: ${JSON.stringify(chunk({}, "stop"))}\n\ndata: [DONE]\n\n`;
      } else if (protocol === "messages") {
        stream = sse("message_start", {
          type: "message_start", message: { ...messagesReply(1, []), id: "msg_native_stream", stop_reason: null },
        }) + sse("content_block_start", {
          type: "content_block_start", index: 0, content_block: { type: "text", text: "" },
        }) + sse("content_block_delta", {
          type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "native" },
        });
        if (complete) stream += sse("content_block_stop", {
          type: "content_block_stop", index: 0,
        }) + sse("message_delta", {
          type: "message_delta", delta: { stop_reason: "end_turn", stop_sequence: null }, usage: { output_tokens: 7 },
        }) + sse("message_stop", { type: "message_stop" });
      } else {
        const response = { ...responsesReply(1, []), id: "resp_native_stream", status: "in_progress" };
        stream = sse("response.created", { type: "response.created", sequence_number: 0, response });
        if (complete) stream += sse("response.completed", {
          type: "response.completed", sequence_number: 1,
          response: { ...response, status: "completed", output: [responseText("native")] },
        });
      }
      const path = protocol === "chat_completions" ? "/chat/completions" : `/${protocol}`;
      const run = await NativeHttpRun.start(protocol, [{ path, sse: stream }],
        protocol === "responses" ? nativeRouting("responses", RESPONSES_COMPATIBILITY) : undefined);
      try {
        const input = protocol === "responses" ? { input: "hello", store: false }
          : { messages: [{ role: "user", content: "hello" }], max_tokens: 256 };
        const response = await run.post({ model: "test-model", stream: true, ...input });
        expect(response.status).toBe(200);
        const frames = parseSse(await response.text());
        const terminals = frames.filter(({ data }) =>
          data === "[DONE]" || data.type === "message_stop" || data.type === "response.completed",
        );
        // Chat's [DONE] closes both success and error streams; it is not itself
        // evidence of successful completion. Named Messages/Responses terminals
        // do carry completion semantics.
        expect(terminals).toHaveLength(protocol === "chat_completions" ? 1 : complete ? 1 : 0);
        if (protocol === "chat_completions") {
          const chunks = frames.filter(({ data }) => data.object === "chat.completion.chunk");
          expect(chunks.length).toBeGreaterThan(0);
          const publicId = chunks[0].data.id;
          expectPublicId(publicId, "chatcmpl_native_stream");
          expect(chunks.every(({ data }) => data.id === publicId)).toBe(true);
          const finishes = chunks.flatMap(({ data }) => data.choices)
            .filter((choice) => choice.finish_reason != null);
          expect(finishes).toHaveLength(complete ? 1 : 0);
          if (complete) expect(finishes[0].finish_reason).toBe("stop");
          expect(frames.filter(({ data }) => data.error)).toHaveLength(complete ? 0 : 1);
        } else if (protocol === "messages") {
          const start = frames.find(({ data }) => data.type === "message_start");
          expectPublicId(start?.data.message.id, "msg_native_stream");
          expect(frames.filter(({ data }) => data.type === "message_start")).toHaveLength(1);
          expect(start?.event).toBe("message_start");
          if (complete) expect(frames.at(-1)?.event).toBe("message_stop");
        } else {
          const start = frames.find(({ data }) => data.type === "response.created");
          const publicId = start?.data.response.id;
          expectPublicId(publicId, "resp_native_stream");
          expect(start?.event).toBe("response.created");
          const lifecycle = frames.filter(({ data }) => data.response);
          expect(lifecycle.every(({ data }) => data.response.id === publicId)).toBe(true);
          for (const { data } of lifecycle) {
            expect(data.response.store).toBe(false);
            expect(data.response.previous_response_id ?? null).toBeNull();
          }
          if (complete) {
            expect(terminals[0].data.response.id).toBe(publicId);
            expect(terminals[0].data.response.status).toBe("completed");
            const followup = await run.post({
              model: "test-model", input: "ID-only followup", previous_response_id: publicId,
            });
            const body = await followup.text();
            expect(followup.status, body).toBeGreaterThanOrEqual(400);
            expect(followup.status, body).toBeLessThan(500);
            expect(run.requests()).toHaveLength(1);
          }
        }
        expect((await run.waitForRequests(1))[0].body.stream).toBe(true);
        expect(run.errors()).toEqual([]);
      } finally {
        await run.dispose();
      }
    });
  }
}
