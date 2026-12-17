import { spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { expect, test } from "vitest";
import { BehaviorRun, type NativeScriptStep, type Protocol } from "./harness";
import { checkReceipts, sse, toolHistory } from "./execution-assertions";

// The outer Core emulates the hosted tool in a Docker container. Docker is an
// optional prerequisite: without it the cases are reported as skipped, not
// passed. The suite never pulls; the image must already be present.
const IMAGE =
  process.env.BITROUTER_TEST_SANDBOX_IMAGE ?? "debian:bookworm-slim";
const FINAL_TEXT = "BITROUTER_SANDBOX_OK";
const REPLAY_TEXT = "BITROUTER_SANDBOX_REPLAY_OK";
const UUID = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;

function docker(...args: string[]) {
  return spawnSync("docker", args, { encoding: "utf8", timeout: 30_000 });
}

function sandboxSkipReason(): string | undefined {
  const server = docker("version", "--format", "{{.Server.Version}}");
  if (server.error || server.status !== 0) return "docker is not usable";
  if (docker("image", "inspect", IMAGE).status !== 0)
    return `sandbox image ${IMAGE} is not present; the suite never pulls`;
  return undefined;
}

const skip = sandboxSkipReason();

type Call = { id: string; name: string; input: Record<string, unknown> };

function shellCall(id: string, commands: string[]): Call {
  return {
    id,
    name: "shell",
    input: { commands, timeout_ms: null, max_output_length: null },
  };
}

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

/** The tools the outer Core injects for a target. */
interface Dialect {
  /** Compatibility flags of the outer Core's remote model. */
  compatibility?: Record<string, unknown>;
  /** The declarations the upstream receives, without descriptions or schemas. */
  tools: Record<string, unknown>[];
  /** The history kinds of a call and of its result. */
  kinds: [string, string];
  /** The upstream calls with native `shell_call` items. */
  shellItems: boolean;
}

// Function tools for targets without compatibility flags; the vendor's own
// client tools for targets flagged `client_shell` or `client_bash_editor`.
const DIALECTS: Record<Protocol, Record<"function" | "native", Dialect>> = {
  responses: {
    function: {
      tools: [{ type: "function", name: "shell" }],
      kinds: ["function_call", "function_call_output"],
      shellItems: false,
    },
    native: {
      compatibility: { responses: { client_shell: true } },
      tools: [
        { type: "shell", environment: { type: "local" } },
        { type: "apply_patch" },
      ],
      kinds: ["shell_call", "shell_call_output"],
      shellItems: true,
    },
  },
  messages: {
    function: {
      tools: [{ name: "bash" }, { name: "str_replace_based_edit_tool" }],
      kinds: ["tool_use", "tool_result"],
      shellItems: false,
    },
    native: {
      compatibility: { messages: { client_bash_editor: true } },
      tools: [
        { type: "bash_20250124", name: "bash" },
        { type: "text_editor_20250728", name: "str_replace_based_edit_tool" },
      ],
      kinds: ["tool_use", "tool_result"],
      shellItems: false,
    },
  },
};

for (const protocol of ["responses", "messages"] as const) {
  for (const kind of ["function", "native"] as const) {
    for (const stream of [true, false]) {
      const name = `two Cores serve an emulated ${protocol} sandbox tool through ${kind} tools (${stream ? "stream" : "JSON"})`;
      test.skipIf(Boolean(skip))(
        `${name}${skip ? ` [SKIP: ${skip}]` : ""}`,
        async () => {
          const dialect = DIALECTS[protocol][kind];
          const calls = CALLS[protocol];
          const label = "bitrouter.test=" + randomBytes(8).toString("hex");
          const turns = [
            calls.first,
            calls.second,
            FINAL_TEXT,
            calls.replayed,
            REPLAY_TEXT,
          ];
          const run = await BehaviorRun.start(protocol, protocol, "file", {
            script: turns.map((content, index) => ({
              path: "/" + protocol,
              ...reply(protocol, dialect, stream, index + 1, content),
            })) as NativeScriptStep[],
            outer: {
              model: { compatibility: dialect.compatibility },
              sections: {
                server_tools: {
                  sandbox: {
                    driver: {
                      kind: "docker",
                      image: IMAGE,
                      run_args: [
                        ...["--network", "none", "--pull", "never"],
                        ...["--label", label],
                      ],
                    },
                    network: "none",
                    command_timeout_secs: 30,
                    command_timeout_max_secs: 60,
                  },
                },
              },
            },
          });
          try {
            await scenario(run, protocol, dialect, stream, label);
          } finally {
            await run.dispose();
            const created = docker("ps", "-aq", "--filter", "label=" + label)
              .stdout.split("\n")
              .filter(Boolean);
            if (created.length) docker("rm", "-f", ...created);
          }
        },
      );
    }
  }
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
  const containers = docker(
    "ps",
    "-a",
    "--filter",
    "label=" + label,
    "--format",
    '{{.ID}} {{.Label "bitrouter.sandbox"}}',
  )
    .stdout.trim()
    .split("\n");
  expect(containers).toHaveLength(1);
  const [host, sandboxLabel] = containers[0].split(" ");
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

// Native upstream replies, as JSON or as the vendor's stream.
function reply(
  protocol: Protocol,
  dialect: Dialect,
  stream: boolean,
  turn: number,
  content: Call | string,
) {
  return protocol === "responses"
    ? responsesReply(stream, turn, content, dialect.shellItems)
    : messagesReply(stream, turn, content);
}

function event(name: string, body: object) {
  return `id: fixture-${name}\nevent: ${name}\ndata: ${JSON.stringify({ type: name, ...body })}\n\n`;
}

function responsesReply(
  stream: boolean,
  turn: number,
  content: Call | string,
  shellItems: boolean,
) {
  const id = `resp_sandbox_${turn}`;
  const itemId = `item_sandbox_${turn}`;
  const item =
    typeof content === "string"
      ? {
          id: itemId,
          type: "message",
          role: "assistant",
          status: "completed",
          content: [{ type: "output_text", text: content, annotations: [] }],
        }
      : shellItems
        ? {
            id: itemId,
            type: "shell_call",
            call_id: content.id,
            action: content.input,
            status: "completed",
          }
        : {
            id: itemId,
            type: "function_call",
            call_id: content.id,
            name: content.name,
            arguments: JSON.stringify(content.input),
            status: "completed",
          };
  const response = {
    id,
    object: "response",
    created_at: 1_700_000_000,
    model: "test-model",
    status: "completed",
    output: [item],
    usage: { input_tokens: 11, output_tokens: 7, total_tokens: 18 },
  };
  if (!stream) return { json: response };
  let sequence = 0;
  const next = (name: string, body: object) =>
    event(name, { sequence_number: sequence++, ...body });
  const at = { output_index: 0, item_id: itemId };
  let opened: object = { ...item, status: "in_progress" };
  let parts = "";
  if (typeof content === "string") {
    opened = { ...opened, content: [] };
    const part = { ...at, content_index: 0 };
    parts =
      next("response.content_part.added", {
        ...part,
        part: { type: "output_text", text: "" },
      }) +
      next("response.output_text.delta", { ...part, delta: content }) +
      next("response.output_text.done", { ...part, text: content }) +
      next("response.content_part.done", {
        ...part,
        part: { type: "output_text", text: content },
      });
  } else if (!shellItems) {
    opened = { ...opened, arguments: "" };
    const input = JSON.stringify(content.input);
    parts =
      next("response.function_call_arguments.delta", { ...at, delta: input }) +
      next("response.function_call_arguments.done", {
        ...at,
        name: content.name,
        arguments: input,
      });
  }
  return {
    sse:
      next("response.created", {
        response: { ...response, status: "in_progress", output: [], usage: null },
      }) +
      next("response.output_item.added", { output_index: 0, item: opened }) +
      parts +
      next("response.output_item.done", { output_index: 0, item }) +
      next("response.completed", { response }),
  };
}

function messagesReply(stream: boolean, turn: number, content: Call | string) {
  const block =
    typeof content === "string"
      ? { type: "text", text: content }
      : {
          type: "tool_use",
          id: content.id,
          name: content.name,
          input: content.input,
        };
  const stop = typeof content === "string" ? "end_turn" : "tool_use";
  const message = {
    id: `msg_sandbox_${turn}`,
    type: "message",
    role: "assistant",
    model: "test-model",
    content: [block],
    stop_reason: stop,
    stop_sequence: null,
    usage: { input_tokens: 11, output_tokens: 7 },
  };
  if (!stream) return { json: message };
  const [opened, delta] =
    typeof content === "string"
      ? [{ ...block, text: "" }, { type: "text_delta", text: content }]
      : [
          { ...block, input: {} },
          {
            type: "input_json_delta",
            partial_json: JSON.stringify(content.input),
          },
        ];
  return {
    sse:
      event("message_start", {
        message: {
          ...message,
          content: [],
          stop_reason: null,
          usage: { input_tokens: 11, output_tokens: 0 },
        },
      }) +
      event("content_block_start", { index: 0, content_block: opened }) +
      event("content_block_delta", { index: 0, delta }) +
      event("content_block_stop", { index: 0 }) +
      event("message_delta", {
        delta: { stop_reason: stop, stop_sequence: null },
        usage: { output_tokens: 7 },
      }) +
      event("message_stop", {}),
  };
}
