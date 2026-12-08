import { randomUUID } from "node:crypto";
import { expect } from "vitest";
import type { BehaviorRun, LiveBehaviorRun, Protocol } from "./harness";

export async function checkExecutions(
  run: BehaviorRun | LiveBehaviorRun,
  protocol: Protocol,
  turns: number,
) {
  const { chain, key, upstream } = run.serving;
  if (!chain) throw new Error("missing chain observation");
  const { executions: observation, native, deployment } = chain;
  await expect
    .poll(() => observation.exchanges.length, { timeout: 15_000 })
    .toBe(turns);
  await expect
    .poll(() => native.exchanges.length, { timeout: 15_000 })
    .toBe(turns);
  const ids = new Set<string>();
  const reasons = [];
  for (const {
    method,
    messagesHeaders,
    id,
    status,
    location,
    body,
    events,
  } of observation.exchanges.toSorted((a, b) => a.sequence - b.sequence)) {
    expect(method).toBe("PUT");
    expect(id).toMatch(/^\/v1beta\/executions\/[a-zA-Z0-9._-]+$/);
    expect(location).toBe(id);
    expect(status).toBe(201);
    const submission = JSON.parse(body);
    expect(submission.spec_version).toBe("executions/1.0.0-beta.2");
    expect(submission.routing).toEqual({ targets: [deployment] });
    if (protocol === "messages")
      expect(messagesHeaders["anthropic-version"]).toBeTruthy();
    expect(submission.input.protocol).toBe(protocol);
    expect(submission.input.body.stream).toBe(true);
    const frames = sse(events);
    expect(frames.at(-1)?.type).toBe("receipt");
    const outputs = frames.slice(0, -1);
    expect(outputs.length).toBeGreaterThan(1);
    expect(outputs.every((frame) => frame.type === "output")).toBe(true);
    expect(outputs.filter((frame) => frame.value.terminal)).toEqual([
      outputs.at(-1),
    ]);
    const terminal =
      protocol === "messages" ? "message_stop" : "response.completed";
    expect(outputs.at(-1)?.value.data.type).toBe(terminal);
    const incoming = native.exchanges.find(
      (exchange) => exchange.executionId === id.split("/").at(-1),
    );
    if (!incoming) throw new Error("missing native response for " + id);
    expect(incoming.method).toBe("POST");
    expect(incoming.id).toBe("/v1/" + protocol);
    expect(incoming.status).toBe(200);
    expect(incoming.contentType).toContain("text/event-stream");
    expect(JSON.parse(incoming.body)).toEqual(submission.input.body);
    expect(messagesHeaders).toEqual(incoming.messagesHeaders);
    expect(sse(incoming.events)).toEqual(
      outputs.map(({ value }) => ({
        type: value.event,
        id: value.id,
        value: value.data,
      })),
    );
    const receipt = frames.at(-1)!.value;
    expect(receipt.execution_id).toBe(id.split("/").at(-1));
    expect(receipt.state).toBe("succeeded");
    expect(receipt.attempts).toHaveLength(1);
    expect(receipt.attempts[0].deployment).toBe(deployment);
    reasons.push(receipt.attempts[0].finish_reason);
    const headers = { authorization: "Bearer " + key };
    const stored = await fetch(upstream + id, { headers });
    expect(stored.status).toBe(200);
    expect((await stored.json()).receipt).toEqual(receipt);
    ids.add(id);
  }
  expect(ids.size).toBe(turns);
  expect(reasons).toEqual([...Array(turns - 1).fill("tool_calls"), "stop"]);
}

function sse(stream: string) {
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
  const exchange = run.serving.chain!.executions.exchanges[0];
  expect(
    sse(exchange.events).some(
      (frame) =>
        frame.type === "output" && frame.value.id?.startsWith("fixture-"),
    ),
  ).toBe(true);
  const path = run.serving.upstream + exchange.id;
  const headers = {
    authorization: "Bearer " + run.serving.key,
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
