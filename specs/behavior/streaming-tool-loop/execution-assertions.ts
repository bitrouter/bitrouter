import { randomUUID } from "node:crypto";
import { expect } from "vitest";
import type { BehaviorRun, LiveBehaviorRun, Protocol } from "./harness";

/**
 * Check that each upstream turn of a two-Core run was one admitted execution
 * that left its own receipt, and that the turns finished for `reasons` in
 * order. Returns each turn's execution in submission order.
 */
export async function checkReceipts(
  run: BehaviorRun | LiveBehaviorRun,
  protocol: Protocol,
  reasons: string[],
  stream = true,
) {
  const { chain, upstream } = run.serving;
  if (!chain) throw new Error("missing chain observation");
  const { executions: observation, deployment, innerKey: key } = chain;
  await expect
    .poll(() => observation.exchanges.length, { timeout: 15_000 })
    .toBe(reasons.length);
  const turns = [];
  for (const exchange of observation.exchanges.toSorted(
    (a, b) => a.sequence - b.sequence,
  )) {
    const { method, messagesHeaders, id, status, location, body, events } =
      exchange;
    expect(method).toBe("PUT");
    expect(id).toMatch(/^\/v1beta\/executions\/[a-zA-Z0-9._-]+$/);
    expect(location).toBe(id);
    expect(status).toBe(201);
    const submission = JSON.parse(body);
    expect(submission.spec_version).toBe("executions/1.0.0-beta.4");
    expect(submission.routing).toEqual({ targets: [deployment] });
    if (protocol === "messages")
      expect(messagesHeaders["anthropic-version"]).toBeTruthy();
    expect(submission.input.protocol).toBe(protocol);
    expect(submission.input.body.stream ?? false).toBe(stream);
    const frames = sse(events);
    expect(frames.at(-1)?.type).toBe("receipt");
    const outputs = frames.slice(0, -1);
    expect(outputs.every((frame) => frame.type === "output")).toBe(true);
    expect(outputs.filter((frame) => frame.value.terminal)).toEqual([
      outputs.at(-1),
    ]);
    if (stream) {
      expect(outputs.length).toBeGreaterThan(1);
      expect(outputs.at(-1)?.value.data.type).toBe(
        protocol === "messages" ? "message_stop" : "response.completed",
      );
    } else {
      expect(outputs).toHaveLength(1);
      expect(outputs[0].value.data[protocol === "messages" ? "type" : "object"]).toBe(
        protocol === "messages" ? "message" : "response",
      );
    }
    const receipt = frames.at(-1)!.value;
    expect(receipt.spec_version).toBe(submission.spec_version);
    expect(receipt.execution_id).toBe(id.split("/").at(-1));
    expect(receipt.state).toBe("succeeded");
    expect(receipt.attempts).toHaveLength(1);
    expect(receipt.attempts[0].deployment).toBe(deployment);
    const headers = { authorization: "Bearer " + key };
    const stored = await fetch(upstream + id, { headers });
    expect(stored.status).toBe(200);
    expect((await stored.json()).receipt).toEqual(receipt);
    turns.push({ exchange, submission, outputs, receipt });
  }
  expect(new Set(turns.map(({ exchange }) => exchange.id)).size).toBe(
    reasons.length,
  );
  expect(turns.map(({ receipt }) => receipt.attempts[0].finish_reason)).toEqual(
    reasons,
  );
  return turns;
}

export async function checkExecutions(
  run: BehaviorRun | LiveBehaviorRun,
  protocol: Protocol,
  turns: number,
) {
  const native = run.serving.chain?.native;
  if (!native) throw new Error("missing chain observation");
  await expect
    .poll(() => native.exchanges.length, { timeout: 15_000 })
    .toBe(turns);
  const terminal =
    protocol === "messages" ? "message_stop" : "response.completed";
  for (const { exchange, submission, outputs } of await checkReceipts(
    run,
    protocol,
    [...Array(turns - 1).fill("tool_calls"), "stop"],
  )) {
    const { id, messagesHeaders } = exchange;
    const incoming = native.exchanges.find(
      (exchange) => exchange.executionId === id.split("/").at(-1),
    );
    if (!incoming) throw new Error("missing native response for " + id);
    expect(incoming.method).toBe("POST");
    expect(incoming.id).toBe("/v1/" + protocol);
    expect(incoming.status).toBe(200);
    expect(incoming.contentType).toContain("text/event-stream");
    const clientBody = JSON.parse(incoming.body);
    // Routing may rewrite the model; this fixture uses the same public and provider ID.
    expect(submission.input.body.model).toBe(clientBody.model);
    expect(clientBody.stream).toBe(true);
    expect(submission.input.body.tools).toEqual(clientBody.tools);
    expect(toolHistory(submission.input.body)).toEqual(toolHistory(clientBody));
    expect(messagesHeaders).toEqual(incoming.messagesHeaders);
    const clientEvents = sse(incoming.events);
    expect(
      clientEvents.every(
        ({ type, value }) =>
          type === value.type && type !== "output" && type !== "receipt",
      ),
    ).toBe(true);
    expect(clientEvents.filter(({ type }) => type === terminal)).toEqual([
      clientEvents.at(-1),
    ]);
    const upstreamEvents = outputs.map(({ value }) => ({
      type: value.event,
      id: value.id,
      value: value.data,
    }));
    expect(nativeGeneration(clientEvents, protocol)).toEqual(
      nativeGeneration(upstreamEvents, protocol),
    );
  }
}

// Ignore native request shorthands while checking ordered tool call/result linkage.
export function toolHistory(body: ReturnType<typeof JSON.parse>) {
  const history = [];
  for (const item of body.input ?? body.messages ?? []) {
    if (item.type === "function_call")
      history.push([
        item.type,
        item.call_id,
        item.name,
        JSON.parse(item.arguments),
      ]);
    if (item.type === "function_call_output")
      history.push([item.type, item.call_id, item.output]);
    // A native client shell call carries its arguments as the `action`.
    if (item.type === "shell_call")
      history.push([item.type, item.call_id, "shell", item.action]);
    if (item.type === "shell_call_output")
      history.push([item.type, item.call_id, item.output]);
    // A native patch call carries its operation; its result has a status.
    if (item.type === "apply_patch_call")
      history.push([item.type, item.call_id, "apply_patch", item.operation]);
    if (item.type === "apply_patch_call_output")
      history.push([item.type, item.call_id, item.output, item.status]);
    if (Array.isArray(item.content))
      for (const block of item.content) {
        if (block.type === "tool_use")
          history.push([block.type, block.id, block.name, block.input]);
        if (block.type === "tool_result")
          history.push([block.type, block.tool_use_id, block.content]);
      }
  }
  return history;
}

// Each Core may assign a message ID, split deltas, or emit usage later in the stream.
// Compare the completed native generation across the two HTTP boundaries.
function nativeGeneration(events: ReturnType<typeof sse>, protocol: Protocol) {
  if (protocol === "responses") {
    const { response } = events.at(-1)!.value;
    return {
      status: response.status,
      input: response.usage?.input_tokens,
      output: response.usage?.output_tokens,
      content: response.output.flatMap(
        (item: ReturnType<typeof JSON.parse>) => {
          if (item.type === "function_call")
            return [
              [item.type, item.call_id, item.name, JSON.parse(item.arguments)],
            ];
          if (item.type === "message")
            return item.content
              .filter((c: { type: string }) => c.type === "output_text")
              .map((c: { text: string }) => ["text", c.text]);
          return [];
        },
      ),
    };
  }
  const blocks = new Map<
    number,
    { type: string; id?: string; name?: string; input?: unknown; text: string }
  >();
  let stop, input, output;
  for (const { value } of events) {
    const usage = value.usage ?? value.message?.usage;
    input = usage?.input_tokens ?? input;
    output = usage?.output_tokens ?? output;
    if (value.type === "message_delta") stop = value.delta.stop_reason;
    if (value.type === "content_block_start") {
      const block = value.content_block;
      blocks.set(value.index, {
        type: block.type,
        id: block.id,
        name: block.name,
        input: block.input,
        text: block.text ?? "",
      });
    }
    if (value.type === "content_block_delta") {
      const block = blocks.get(value.index);
      if (!block) throw new Error("delta without content_block_start");
      block.text += value.delta.text ?? value.delta.partial_json ?? "";
    }
  }
  return {
    stop,
    input,
    output,
    content: [...blocks.values()].flatMap((b): unknown[][] => {
      if (b.type === "tool_use")
        return [[b.type, b.id, b.name, b.text ? JSON.parse(b.text) : b.input]];
      if (b.type === "text") return [[b.type, b.text]];
      return [];
    }),
  };
}

export function sse(stream: string) {
  return stream
    .replace(/\r\n?/g, "\n")
    .split("\n\n")
    .flatMap((frame) => {
      const lines = frame.split("\n");
      const values = (field: string) =>
        lines
          .filter((line) => line.startsWith(field + ":"))
          .map((line) => line.slice(field.length + 1).replace(/^ /, ""));
      const data = values("data");
      if (!data.length) return []; // Includes SSE keepalive comments.
      return [
        {
          type: values("event").at(-1),
          id: values("id").at(-1),
          value: JSON.parse(data.join("\n")),
        },
      ];
    });
}

export async function checkRecovery(run: BehaviorRun) {
  const [exchange] = run.serving.chain!.executions.exchanges.toSorted(
    (a, b) => a.sequence - b.sequence,
  );
  const receipt = sse(exchange.events).at(-1)!.value;
  // The mock reports output tokens but none of the five optional usage counts.
  expect(receipt.attempts[0].usage).toMatchObject({
    output_tokens: 7,
    cache_write_tokens: null,
    reasoning_tokens: null,
    web_search_requests: null,
    media_input_tokens: null,
    media_output_tokens: null,
  });
  expect(
    sse(exchange.events).some(
      (frame) =>
        frame.type === "output" && frame.value.id?.startsWith("fixture-"),
    ),
  ).toBe(true);
  const path = run.serving.upstream + exchange.id;
  const wrongKey = await fetch(path, {
    headers: { authorization: "Bearer " + run.serving.key },
  });
  expect([401, 403]).toContain(wrongKey.status);
  await wrongKey.body?.cancel();
  const incoming = run.serving.chain!.native.exchanges[0];
  const wrongCaller = await fetch(run.serving.endpoint + incoming.id, {
    method: "POST",
    headers: {
      authorization: "Bearer " + run.serving.chain!.innerKey,
      "content-type": "application/json",
      ...incoming.messagesHeaders,
    },
    body: incoming.body,
  });
  expect([401, 403]).toContain(wrongCaller.status);
  await wrongCaller.body?.cancel();
  const headers = {
    authorization: "Bearer " + run.serving.chain!.innerKey,
    "content-type": "application/json",
    accept: "text/event-stream",
    ...exchange.messagesHeaders,
  };
  const submit = (body: string, target = path) =>
    fetch(target, { method: "PUT", headers, body, redirect: "manual" });
  const repeated = await submit(exchange.body);
  expect(repeated.status).toBe(303);
  expect(repeated.headers.get("location")).toBe(exchange.id);
  await repeated.body?.cancel();
  const changed = JSON.parse(exchange.body);
  changed.input.body.stream = false;
  const conflict = await submit(JSON.stringify(changed));
  expect(conflict.status).toBe(409);
  expect((await conflict.json()).error.code).toBe("id_conflict");
  const unused = run.serving.upstream + "/v1beta/executions/" + randomUUID();
  const fence = await fetch(unused + "/fence", {
    method: "PUT",
    headers: { ...headers, accept: "application/json" },
    body: JSON.stringify({ spec_version: changed.spec_version }),
  });
  expect(fence.status).toBe(200);
  expect((await fence.json()).state).toBe("fenced");
  const refused = await submit(exchange.body, unused);
  expect(refused.status).toBe(409);
  expect((await refused.json()).error.code).toBe("execution_fenced");
  const feed = await fetch(
    run.serving.upstream + "/v1beta/executions?limit=100",
    { headers: { ...headers, accept: "application/json" } },
  );
  if (feed.status === 501) {
    expect((await feed.json()).error.code).toBe("feed_unavailable");
  } else {
    expect(feed.status).toBe(200);
    const page = await feed.json();
    expect(page.next_cursor).toEqual(expect.any(String));
    const receipts = run.serving.chain!.executions.exchanges.map(
      (exchange) => sse(exchange.events).at(-1)!.value,
    );
    expect(page.items).toEqual(expect.arrayContaining(receipts));
  }
}
