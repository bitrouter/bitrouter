import { expect, test } from "vitest";
import { BehaviorRun, type Protocol } from "./harness";
import { checkReceipts, sse, toolHistory } from "./execution-assertions";
import {
  type Call,
  DIALECTS,
  type Dialect,
  UUID,
  labeledContainers,
  outerSandbox,
  removeLabeled,
  runLabel,
  sandboxSkipReason,
  script,
  shellCall,
} from "./sandbox-fixture";

const FINAL_TEXT = "BITROUTER_SANDBOX_OK";
const REPLAY_TEXT = "BITROUTER_SANDBOX_REPLAY_OK";
const skip = sandboxSkipReason();

// The first call writes a marker only the container's kernel can produce
// and prints the container's host name; the later calls read it back. A
// `shell` call's commands run concurrently, each in a fresh shell.
const CALLS = {
  responses: {
    first: shellCall("call_sandbox_1", [
      "cat /proc/sys/kernel/random/uuid > marker.txt && cat marker.txt",
      "cat /etc/hostname",
    ]),
    second: shellCall("call_sandbox_2", ["cat marker.txt"]),
    replayed: shellCall("call_sandbox_3", ["cat marker.txt"]),
  },
  messages: {
    first: {
      id: "toolu_sandbox_1",
      name: "bash",
      input: {
        command:
          "cat /proc/sys/kernel/random/uuid > /tmp/marker.txt && cat /tmp/marker.txt && cat /etc/hostname",
      },
    },
    second: {
      id: "toolu_sandbox_2",
      name: "str_replace_based_edit_tool",
      input: { command: "view", path: "/tmp/marker.txt" },
    },
    replayed: {
      id: "toolu_sandbox_3",
      name: "bash",
      input: { command: "cat /tmp/marker.txt" },
    },
  },
} satisfies Record<Protocol, Record<"first" | "second" | "replayed", Call>>;

for (const protocol of ["responses", "messages"] as const) {
  for (const kind of ["function", "native"] as const) {
    for (const stream of [true, false]) {
      const name = `two Cores serve an emulated ${protocol} sandbox tool through ${kind} tools (${stream ? "stream" : "JSON"})`;
      test.skipIf(Boolean(skip))(
        `${name}${skip ? ` [SKIP: ${skip}]` : ""}`,
        async () => {
          const dialect = DIALECTS[protocol][kind];
          const calls = CALLS[protocol];
          const label = runLabel();
          const run = await BehaviorRun.start(protocol, protocol, "file", {
            script: script(protocol, dialect, stream, [
              calls.first,
              calls.second,
              FINAL_TEXT,
              calls.replayed,
              REPLAY_TEXT,
            ]),
            outer: outerSandbox(label, dialect),
          });
          try {
            await scenario(run, protocol, dialect, stream, label);
          } finally {
            await run.dispose();
            removeLabeled(label);
          }
        },
      );
    }
  }
}

// A mixed turn: the upstream calls the sandbox and the client's own `lookup`
// in one turn. The outer Core runs the sandbox call and shows it hosted, then
// hands back only the client's call; the client answers it, and the next
// upstream request carries the whole turn, the sandbox's result, then the
// client's.
const MIXED_TEXT = "Checking the sandbox and the weather.";
const LOOKUP_RESULT = "sunny";
const MIXED = {
  responses: {
    sandbox: shellCall("call_sandbox_mixed", ["cat /etc/hostname"]),
    client: { id: "call_client_lookup", name: "lookup", input: { city: "Paris" } },
  },
  messages: {
    sandbox: {
      id: "toolu_sandbox_mixed",
      name: "bash",
      input: { command: "cat /etc/hostname" },
    },
    client: { id: "toolu_client_lookup", name: "lookup", input: { city: "Paris" } },
  },
} satisfies Record<Protocol, Record<"sandbox" | "client", Call>>;
const LOOKUP_SCHEMA = {
  type: "object",
  properties: { city: { type: "string" } },
  required: ["city"],
};

for (const protocol of ["responses", "messages"] as const) {
  for (const kind of ["function", "native"] as const) {
    for (const stream of [true, false]) {
      const name = `two Cores run the sandbox calls of a mixed ${protocol} turn and hand back the client's through ${kind} tools (${stream ? "stream" : "JSON"})`;
      test.skipIf(Boolean(skip))(
        `${name}${skip ? ` [SKIP: ${skip}]` : ""}`,
        async () => {
          const dialect = DIALECTS[protocol][kind];
          const { sandbox, client } = MIXED[protocol];
          const label = runLabel();
          const run = await BehaviorRun.start(protocol, protocol, "file", {
            script: script(protocol, dialect, stream, [
              [MIXED_TEXT, sandbox, client],
              FINAL_TEXT,
            ]),
            outer: outerSandbox(label, dialect),
          });
          try {
            await mixedScenario(run, protocol, dialect, stream, label);
          } finally {
            await run.dispose();
            removeLabeled(label);
          }
        },
      );
    }
  }
}

async function mixedScenario(
  run: BehaviorRun,
  protocol: Protocol,
  dialect: Dialect,
  stream: boolean,
  label: string,
) {
  const { sandbox, client } = MIXED[protocol];
  const first = await post(run, protocol, mixedRequest(protocol, stream));
  const containers = labeledContainers(label);
  expect(containers).toHaveLength(1);
  const [host] = containers[0];

  // The client sees the sandbox call hosted, with its result, and its own
  // call as the turn's only call to answer, in the turn's order.
  let container: string;
  if (protocol === "responses") {
    expect(first.output.map(({ type }: { type: string }) => type)).toEqual([
      "message",
      "shell_call",
      "function_call",
      "shell_call_output",
    ]);
    const [, hosted, call, output] = first.output;
    container = hosted.environment.container_id;
    expect(container).toMatch(/^cntr_br/);
    expect(hosted.action).toEqual(sandbox.input);
    expect(call).toMatchObject({
      type: "function_call",
      call_id: client.id,
      name: "lookup",
    });
    expect(JSON.parse(call.arguments)).toEqual(client.input);
    expect(output.call_id).toBe(hosted.call_id);
    expect(output.output[0].stdout.trimEnd()).toBe(host);
  } else {
    expect(first.content.map(({ type }: { type: string }) => type)).toEqual([
      "text",
      "server_tool_use",
      "tool_use",
      "bash_code_execution_tool_result",
    ]);
    expect(first.stop_reason).toBe("tool_use");
    const [, hosted, call, result] = first.content;
    expect(hosted.input).toEqual(sandbox.input);
    expect(call).toMatchObject({
      type: "tool_use",
      id: client.id,
      name: "lookup",
      input: client.input,
    });
    expect(result.tool_use_id).toBe(hosted.id);
    expect(result.content.stdout.trimEnd()).toBe(host);
    container = first.container.id;
    expect(container).toMatch(/^container_br/);
  }

  // The client answers its call; the outer Core inverts the replayed turn.
  const replayed = await post(
    run,
    protocol,
    mixedReplay(protocol, stream, container, first),
  );
  const finalText =
    protocol === "responses"
      ? replayed.output.at(-1).content.map(({ text }: { text: string }) => text).join("")
      : replayed.content.at(-1).text;
  expect(finalText).toBe(FINAL_TEXT);

  // The upstream received the injected tools beside the client's own, and
  // its second request is the turn the gateway would have built: both calls
  // in their order, then the sandbox's result, then the client's.
  const requests = run.requests() as { body: Record<string, any> }[];
  expect(requests).toHaveLength(2);
  for (const { body } of requests) {
    expect(body.stream ?? false).toBe(stream);
    const tools = body.tools.map(
      ({ type, name, environment }: Record<string, unknown>) => ({
        type,
        name,
        environment,
      }),
    );
    expect(tools.filter(({ name }: { name: string }) => name !== "lookup")).toEqual(
      dialect.tools,
    );
    expect(tools.filter(({ name }: { name: string }) => name === "lookup")).toHaveLength(1);
    expect(JSON.stringify(body)).not.toContain(container);
  }
  const [callKind, resultKind] = dialect.kinds;
  const [clientCall, clientResult] =
    protocol === "responses"
      ? ["function_call", "function_call_output"]
      : ["tool_use", "tool_result"];
  const second = toolHistory(requests[1].body);
  expect(second.map(([kind, id]) => [kind, id])).toEqual([
    [callKind, sandbox.id],
    [clientCall, client.id],
    [resultKind, sandbox.id],
    [clientResult, client.id],
  ]);
  expect(second[0].slice(1)).toEqual([sandbox.id, sandbox.name, sandbox.input]);
  expect(second[1].slice(1)).toEqual([client.id, client.name, client.input]);
  expect(resultText(second[2][2])).toContain(host);
  expect(resultText(second[3][2])).toBe(LOOKUP_RESULT);
  if (protocol === "messages") {
    // One assistant message with every call of the turn, then one user
    // message whose results answer all of them.
    const { messages } = requests[1].body;
    expect(messages.map(({ role }: { role: string }) => role)).toEqual([
      "user",
      "assistant",
      "user",
    ]);
    expect(
      messages[1].content.map(
        ({ type, text, id, name, input }: Record<string, unknown>) =>
          type === "text" ? [type, text] : [type, id, name, input],
      ),
    ).toEqual([
      ["text", MIXED_TEXT],
      ["tool_use", sandbox.id, sandbox.name, sandbox.input],
      ["tool_use", client.id, client.name, client.input],
    ]);
    expect(
      messages[2].content.map(({ type, tool_use_id }: Record<string, string>) => [
        type,
        tool_use_id,
      ]),
    ).toEqual([
      ["tool_result", sandbox.id],
      ["tool_result", client.id],
    ]);
  }

  // The mixed turn and the answer were each an admitted execution.
  await checkReceipts(run, protocol, ["tool_calls", "stop"], stream);
  expect(
    run.serving.chain!.native.exchanges.map(({ status }) => status),
  ).toEqual([200, 200]);
  expect(run.upstreamErrors()).toEqual([]);
}

function mixedRequest(protocol: Protocol, stream: boolean) {
  const first = firstRequest(protocol, stream) as Record<string, any>;
  const lookup =
    protocol === "responses"
      ? { type: "function", name: "lookup", parameters: LOOKUP_SCHEMA }
      : { name: "lookup", input_schema: LOOKUP_SCHEMA };
  return { ...first, tools: [...first.tools, lookup] };
}

function mixedReplay(
  protocol: Protocol,
  stream: boolean,
  container: string,
  previous: any,
) {
  const first = mixedRequest(protocol, stream) as Record<string, any>;
  const { client } = MIXED[protocol];
  return protocol === "responses"
    ? {
        ...first,
        input: [
          ...first.input,
          ...previous.output,
          { type: "function_call_output", call_id: client.id, output: LOOKUP_RESULT },
        ],
        tools: [
          {
            type: "shell",
            environment: { type: "container_reference", container_id: container },
          },
          first.tools[1],
        ],
      }
    : {
        ...first,
        container,
        messages: [
          ...first.messages,
          { role: "assistant", content: previous.content },
          {
            role: "user",
            content: [
              { type: "tool_result", tool_use_id: client.id, content: LOOKUP_RESULT },
            ],
          },
        ],
      };
}

async function scenario(
  run: BehaviorRun,
  protocol: Protocol,
  dialect: Dialect,
  stream: boolean,
  label: string,
) {
  const calls = CALLS[protocol];
  const first = await post(run, protocol, firstRequest(protocol, stream));
  const view =
    protocol === "responses" ? responsesView(first) : messagesView(first);

  // One container, created by the outer Core with the owner's labels; the
  // first command printed its host name. The inner Core has no sandbox.
  const containers = labeledContainers(label);
  expect(containers).toHaveLength(1);
  const [host, sandboxLabel] = containers[0];
  expect(sandboxLabel).toBe("1");
  expect(view.host).toBe(host);
  expect(view.marker).toMatch(UUID);
  expect(view.finalText).toBe(FINAL_TEXT);

  // The client replays the rendered calls with a new message in the same
  // container; the outer Core inverts them for the upstream.
  const replayed = await post(
    run,
    protocol,
    replayRequest(protocol, stream, view.container, first),
  );
  const replayView =
    protocol === "responses"
      ? responsesView(replayed, false)
      : messagesView(replayed, false);
  expect(replayView.container).toBe(view.container);
  expect(replayView.marker).toBe(view.marker);
  expect(replayView.finalText).toBe(REPLAY_TEXT);

  // The upstream saw only the injected client tools, never the hosted tool,
  // the Messages container or the gateway's container id.
  const requests = run.requests() as { body: Record<string, any> }[];
  expect(requests).toHaveLength(5);
  for (const { body } of requests) {
    expect(body.stream ?? false).toBe(stream);
    expect(
      body.tools.map(({ type, name, environment }: Record<string, unknown>) => ({
        type,
        name,
        environment,
      })),
    ).toEqual(dialect.tools);
    expect(body).not.toHaveProperty("container");
    expect(JSON.stringify(body)).not.toContain(view.container);
  }
  // Each result came back as an ordinary tool result of its original call.
  const [, second, third, fourth, fifth] = requests.map(({ body }) =>
    toolHistory(body),
  );
  const pairs = (calls: Call[]) =>
    calls.flatMap(({ id }) => dialect.kinds.map((kind) => [kind, id]));
  const ran = [calls.first, calls.second];
  expect(second.map(([kind, id]) => [kind, id])).toEqual(pairs(ran.slice(0, 1)));
  expect(third.map(([kind, id]) => [kind, id])).toEqual(pairs(ran));
  for (const [index, call] of ran.entries()) {
    const [, id, name, input] = third[index * 2];
    expect([id, name, input]).toEqual([call.id, call.name, call.input]);
    const [, , result] = third[index * 2 + 1];
    expect(resultText(result)).toContain(view.marker);
  }
  expect(resultText(third[1][2])).toContain(view.host);
  expect(third.slice(0, 2)).toEqual(second);
  // The replay rebuilt exactly the history the upstream produced and saw.
  expect(fourth).toEqual(third);
  expect(fifth.slice(0, 4)).toEqual(third);
  expect(fifth.slice(4).map(([kind, id]) => [kind, id])).toEqual(
    pairs([calls.replayed]),
  );
  expect(resultText(fifth[5][2])).toContain(view.marker);
  if (dialect.kinds[0] === "function_call")
    for (const call of ran) {
      const item = requests[3].body.input.find(
        (item: { call_id?: string; type: string }) =>
          item.type === "function_call" && item.call_id === call.id,
      );
      expect(item.arguments).toBe(JSON.stringify(call.input));
    }

  // Every upstream turn was its own admitted execution with its own receipt.
  const executions = await checkReceipts(
    run,
    protocol,
    ["tool_calls", "tool_calls", "stop", "tool_calls", "stop"],
    stream,
  );
  for (const [index, { submission }] of executions.entries()) {
    const body = submission.input.body;
    expect(body.tools).toEqual(requests[index].body.tools);
    expect(toolHistory(body)).toEqual(toolHistory(requests[index].body));
    expect(body).not.toHaveProperty("container");
    expect(JSON.stringify(submission)).not.toContain(view.container);
  }
  expect(
    run.serving.chain!.native.exchanges.map(({ status }) => status),
  ).toEqual([200, 200]);
  expect(run.upstreamErrors()).toEqual([]);
}

// A function or Messages result is text; a `shell_call_output` holds each
// command's streams.
function resultText(result: unknown): string {
  if (typeof result === "string") return result;
  if (Array.isArray(result))
    return result
      .map((part: { text?: string; stdout?: string }) =>
        part.text ?? part.stdout ?? "",
      )
      .join("");
  throw new Error("unexpected tool result " + JSON.stringify(result));
}

async function post(run: BehaviorRun, protocol: Protocol, body: object) {
  const response = await fetch(`${run.endpoint}/v1/${protocol}`, {
    method: "POST",
    headers: {
      authorization: "Bearer " + run.serving.key,
      "content-type": "application/json",
      ...(protocol === "messages" ? { "anthropic-version": "2023-06-01" } : {}),
    },
    body: JSON.stringify(body),
    signal: AbortSignal.timeout(90_000),
  });
  const text = await response.text();
  expect(response.status, text).toBe(200);
  const streamed = (body as { stream: boolean }).stream;
  expect(response.headers.get("content-type")).toContain(
    streamed ? "text/event-stream" : "application/json",
  );
  if (!streamed) return JSON.parse(text);
  const events = sse(text);
  for (const { type, value } of events) expect(type).toBe(value.type);
  if (protocol === "responses") {
    const done = events.filter(({ type }) => type === "response.completed");
    expect(done).toEqual([events.at(-1)]);
    // Each hosted item opens in progress and closes finished, as the vendor
    // streams it; the finished response holds no item in progress.
    const { response: finished } = done[0]!.value;
    for (const item of finished.output) {
      expect(item.status).toBe("completed");
      if (!item.type.startsWith("shell_call")) continue;
      const opened = events.find(
        ({ type, value }) =>
          type === "response.output_item.added" && value.item.id === item.id,
      );
      expect(opened?.value.item).toEqual({ ...item, status: "in_progress" });
      expect(
        events.find(
          ({ type, value }) =>
            type === "response.output_item.done" && value.item.id === item.id,
        )?.value.item,
      ).toEqual(item);
    }
    // One dense numbering across the upstream turns.
    expect(
      events
        .filter(({ type }) => type === "response.output_item.added")
        .map(({ value }) => value.output_index),
    ).toEqual([...finished.output.keys()]);
    return finished;
  }
  return messagesMessage(events);
}

// Rebuild the finished message from a Messages stream.
function messagesMessage(events: ReturnType<typeof sse>) {
  expect(events.filter(({ type }) => type === "message_stop")).toEqual([
    events.at(-1),
  ]);
  const start = events.find(({ type }) => type === "message_start");
  if (!start) throw new Error("missing message_start");
  const message = { ...start.value.message, content: [] as any[] };
  const partial = new Map<number, string>();
  for (const { type, value } of events) {
    if (type === "content_block_start")
      message.content[value.index] = value.content_block;
    if (type === "content_block_delta") {
      const block = message.content[value.index];
      if (value.delta.type === "text_delta") block.text += value.delta.text;
      if (value.delta.type === "input_json_delta")
        partial.set(
          value.index,
          (partial.get(value.index) ?? "") + value.delta.partial_json,
        );
    }
    if (type === "message_delta") Object.assign(message, value.delta);
  }
  for (const [index, json] of partial)
    if (json) message.content[index].input = JSON.parse(json);
  return message;
}

// What a Responses client sees: each upstream call as a provider-executed
// `shell_call` in one container, then its `shell_call_output`.
function responsesView(response: any, initial = true) {
  const { first, second, replayed } = CALLS.responses;
  const calls = initial ? [first, second] : [replayed];
  expect(response.output.map((item: { type: string }) => item.type)).toEqual([
    ...calls.flatMap(() => ["shell_call", "shell_call_output"]),
    "message",
  ]);
  const container = response.output[0].environment?.container_id;
  expect(container).toMatch(/^cntr_br/);
  const outputs = calls.map((call, index) => {
    const [shell, output] = response.output.slice(index * 2, index * 2 + 2);
    expect(shell).toEqual({
      type: "shell_call",
      id: expect.stringMatching(/^sh_br[0-9a-f]{32}$/),
      call_id: expect.stringMatching(/^call_br1_/),
      status: "completed",
      action: call.input,
      environment: { type: "container_reference", container_id: container },
    });
    expect(output).toEqual({
      type: "shell_call_output",
      id: expect.stringMatching(/^sho_br[0-9a-f]{32}$/),
      call_id: shell.call_id,
      status: "completed",
      output: (call.input.commands as string[]).map(() => ({
        stdout: expect.any(String),
        stderr: "",
        outcome: { type: "exit", exit_code: 0 },
      })),
    });
    return output.output.map(({ stdout }: { stdout: string }) => stdout);
  });
  const marker = outputs[0][0].trimEnd();
  if (initial) expect(outputs[1]).toEqual([marker + "\n"]);
  const message = response.output.at(-1);
  return {
    container,
    marker,
    host: initial ? outputs[0][1].trimEnd() : undefined,
    finalText: message.content
      .map((part: { text: string }) => part.text)
      .join(""),
  };
}

// What a Messages client sees: hosted `server_tool_use` blocks with their
// results, and the container with its expiry.
function messagesView(message: any, initial = true) {
  const { first, second, replayed } = CALLS.messages;
  expect(message.content.map((block: { type: string }) => block.type)).toEqual(
    initial
      ? [
          "server_tool_use",
          "bash_code_execution_tool_result",
          "server_tool_use",
          "text_editor_code_execution_tool_result",
          "text",
        ]
      : ["server_tool_use", "bash_code_execution_tool_result", "text"],
  );
  const { container } = message;
  expect(container).toEqual({
    id: expect.stringMatching(/^container_br/),
    expires_at: expect.any(String),
  });
  const expires = Date.parse(container.expires_at);
  expect(expires).toBeGreaterThan(Date.now() + 50 * 60_000);
  expect(expires).toBeLessThan(Date.now() + 70 * 60_000);
  const [bash, bashResult] = message.content;
  expect(bash).toEqual({
    type: "server_tool_use",
    id: expect.stringMatching(/^srvtoolu_br1_/),
    name: "bash_code_execution",
    input: (initial ? first : replayed).input,
    caller: { type: "direct" },
  });
  expect(bashResult).toEqual({
    type: "bash_code_execution_tool_result",
    tool_use_id: bash.id,
    content: {
      type: "bash_code_execution_result",
      stdout: expect.any(String),
      stderr: "",
      return_code: 0,
      content: [],
    },
  });
  const [marker, host] = bashResult.content.stdout.split("\n");
  if (initial) {
    const [, , view, viewResult] = message.content;
    expect(view).toEqual({
      type: "server_tool_use",
      id: expect.stringMatching(/^srvtoolu_br1_/),
      name: "text_editor_code_execution",
      input: second.input,
      caller: { type: "direct" },
    });
    expect(viewResult).toEqual({
      type: "text_editor_code_execution_tool_result",
      tool_use_id: view.id,
      content: {
        type: "text_editor_code_execution_view_result",
        file_type: "text",
        content: marker + "\n",
        num_lines: expect.any(Number),
        start_line: 1,
        total_lines: expect.any(Number),
      },
    });
  }
  return {
    container: container.id,
    marker,
    host: initial ? host : undefined,
    finalText: message.content.at(-1).text,
  };
}

function firstRequest(protocol: Protocol, stream: boolean) {
  const prompt = "Write a fresh marker in the sandbox, then read it back.";
  return protocol === "responses"
    ? {
        model: "test-model",
        stream,
        store: false,
        input: [{ role: "user", content: prompt }],
        tools: [{ type: "shell", environment: { type: "container_auto" } }],
      }
    : {
        model: "test-model",
        max_tokens: 1024,
        stream,
        messages: [{ role: "user", content: prompt }],
        tools: [{ type: "code_execution_20260120", name: "code_execution" }],
      };
}

function replayRequest(
  protocol: Protocol,
  stream: boolean,
  container: string,
  previous: any,
) {
  const first = firstRequest(protocol, stream) as Record<string, any>;
  const next = { role: "user", content: "Read the marker again." };
  return protocol === "responses"
    ? {
        ...first,
        input: [...first.input, ...previous.output, next],
        tools: [
          {
            type: "shell",
            environment: {
              type: "container_reference",
              container_id: container,
            },
          },
        ],
      }
    : {
        ...first,
        container,
        messages: [
          ...first.messages,
          { role: "assistant", content: previous.content },
          next,
        ],
      };
}
