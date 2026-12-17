import Anthropic from "@anthropic-ai/sdk";
import {
  Agent,
  type AgentInputItem,
  OpenAIResponsesModel,
  run as runAgent,
  setTracingDisabled,
  shellTool,
  user,
} from "@openai/agents";
import OpenAI from "openai";
import { expect, test } from "vitest";
import { checkReceipts, toolHistory } from "./execution-assertions";
import { BehaviorRun, type Protocol } from "./harness";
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

// The vendors' own clients run against the hosted rendering of the two-Core
// sandbox suite. Their requests never leave this machine: the Agents SDK
// would otherwise export traces to OpenAI.
setTracingDisabled(true);

const PROMPT = "Write a fresh marker in the sandbox, then read it back.";
const AGAIN = "Read the marker again.";
const FINAL_TEXT = "BITROUTER_SANDBOX_CLIENT_OK";
const REPLAY_TEXT = "BITROUTER_SANDBOX_CLIENT_REPLAY_OK";
const PATCHED = "BITROUTER_PATCHED";
const REASONS = ["tool_calls", "tool_calls", "stop", "tool_calls", "stop"];
const skip = sandboxSkipReason();

// The upstream writes a kernel UUID and prints the host name, then creates
// a file with the vendor's own edit tool; the replay reads both back.
const RESPONSES = {
  first: shellCall("call_sandbox_1", [
    "cat /proc/sys/kernel/random/uuid > marker.txt && cat marker.txt",
    "cat /etc/hostname",
  ]),
  patch: {
    id: "call_sandbox_2",
    name: "apply_patch",
    input: { type: "create_file", path: "note.txt", diff: `+${PATCHED}\n` },
  },
  replayed: shellCall("call_sandbox_3", ["cat marker.txt note.txt"]),
} satisfies Record<string, Call>;

const MESSAGES = {
  first: {
    id: "toolu_sandbox_1",
    name: "bash",
    input: {
      command:
        "cat /proc/sys/kernel/random/uuid > /tmp/marker.txt && cat /tmp/marker.txt && cat /etc/hostname",
    },
  },
  create: {
    id: "toolu_sandbox_2",
    name: "str_replace_based_edit_tool",
    input: { command: "create", path: "/tmp/note.txt", file_text: `${PATCHED}\n` },
  },
  replayed: {
    id: "toolu_sandbox_3",
    name: "bash",
    input: { command: "cat /tmp/marker.txt /tmp/note.txt" },
  },
} satisfies Record<string, Call>;

/** Run one client scenario on two Cores with a labeled Docker sandbox. */
function sandboxCase(
  name: string,
  protocol: Protocol,
  dialect: Dialect,
  stream: boolean,
  calls: Call[],
  scenario: (run: BehaviorRun, label: string) => Promise<void>,
) {
  const title = `${name} (${stream ? "stream" : "JSON"})`;
  test.skipIf(Boolean(skip))(
    `${title}${skip ? ` [SKIP: ${skip}]` : ""}`,
    async () => {
      const [first, second, replayed] = calls;
      const label = runLabel();
      const run = await BehaviorRun.start(protocol, protocol, "file", {
        script: script(protocol, dialect, stream, [
          first,
          second,
          FINAL_TEXT,
          replayed,
          REPLAY_TEXT,
        ]),
        outer: outerSandbox(label, dialect),
      });
      try {
        await scenario(run, label);
        await checkUpstream(run, protocol, dialect, stream, calls);
      } finally {
        await run.dispose();
        removeLabeled(label);
      }
    },
  );
}

for (const stream of [true, false]) {
  sandboxCase(
    "the OpenAI Agents SDK runs a hosted shell emulated by two Cores",
    "responses",
    DIALECTS.responses.native,
    stream,
    [RESPONSES.first, RESPONSES.patch, RESPONSES.replayed],
    (run, label) => agentsScenario(run, label, stream),
  );
  sandboxCase(
    "the Anthropic SDK runs code execution emulated by two Cores",
    "messages",
    DIALECTS.messages.function,
    stream,
    [MESSAGES.first, MESSAGES.create, MESSAGES.replayed],
    (run, label) => anthropicScenario(run, label, stream),
  );
}

/** One Agents SDK run, consuming the stream when there is one. */
async function runOnce(
  agent: Agent,
  input: string | AgentInputItem[],
  stream: boolean,
) {
  // One model call per run: a hosted call is never queued for local
  // execution, so the run needs no second turn.
  if (!stream) return runAgent(agent, input, { maxTurns: 1 });
  const result = await runAgent(agent, input, { stream: true, maxTurns: 1 });
  for await (const _event of result);
  await result.completed;
  if (result.error) throw result.error;
  return result;
}

// The Agents SDK takes each rendered `shell_call` as executed by the
// provider, including the one that applied the upstream's patch, and replays
// its history into the same container.
async function agentsScenario(run: BehaviorRun, label: string, stream: boolean) {
  const sent: string[] = [];
  const client = new OpenAI({
    baseURL: `${run.endpoint}/v1`,
    apiKey: run.serving.key,
    maxRetries: 0,
    fetch: (url, init) => {
      sent.push(String(url));
      return fetch(url, init);
    },
  });
  const agent = new Agent({
    name: "sandbox",
    instructions: "Use the shell.",
    model: new OpenAIResponsesModel(client, "test-model"),
    tools: [shellTool({ environment: { type: "container_auto" } })],
  });
  const first = await runOnce(agent, PROMPT, stream);
  expect(sent).toEqual([`${run.endpoint}/v1/responses`]);
  expect(first.finalOutput).toBe(FINAL_TEXT);
  const items = first.newItems.map(({ rawItem }) => rawItem as any);
  expect(items.map(({ type }) => type)).toEqual([
    "shell_call",
    "shell_call_output",
    "shell_call",
    "shell_call_output",
    "message",
  ]);
  const [shell, shellOutput, patch, patchOutput] = items;
  const environment = shell.providerData.environment;
  expect(environment).toEqual({
    type: "container_reference",
    container_id: expect.stringMatching(/^cntr_br/),
  });
  const container: string = environment.container_id;
  expect(patch.providerData.environment).toEqual(environment);
  for (const call of [shell, patch]) expect(call.status).toBe("completed");
  expect(shell.action).toEqual({ commands: RESPONSES.first.input.commands });
  expect(patch.action).toEqual({
    commands: [
      `apply_patch <<'EOF'\n*** Begin Patch\n*** Add File: note.txt\n+${PATCHED}\n*** End Patch\nEOF`,
    ],
  });
  const exit = { type: "exit", exitCode: 0 };
  for (const output of [...shellOutput.output, ...patchOutput.output]) {
    expect(output.stderr).toBe("");
    expect(output.outcome).toEqual(exit);
  }
  const marker = shellOutput.output[0].stdout.trimEnd();
  expect(marker).toMatch(UUID);
  checkContainer(label, shellOutput.output[1].stdout.trimEnd());

  const replay = agent.clone({
    tools: [
      shellTool({
        environment: { type: "container_reference", containerId: container },
      }),
    ],
  });
  const second = await runOnce(replay, [...first.history, user(AGAIN)], stream);
  expect(sent).toHaveLength(2);
  expect(second.finalOutput).toBe(REPLAY_TEXT);
  const again = second.newItems.map(({ rawItem }) => rawItem as any);
  expect(again.map(({ type }) => type)).toEqual([
    "shell_call",
    "shell_call_output",
    "message",
  ]);
  expect(again[0].providerData.environment).toEqual(environment);
  expect(again[1].output).toEqual([
    { stdout: `${marker}\n${PATCHED}\n`, stderr: "", outcome: exit },
  ]);
}

// The Anthropic SDK reads the hosted blocks and the container, streamed or
// not, and sends both back for the next turn in the same container.
async function anthropicScenario(
  run: BehaviorRun,
  label: string,
  stream: boolean,
) {
  const client = new Anthropic({
    baseURL: run.endpoint,
    apiKey: run.serving.key,
    authToken: null,
    // The SDK defaults to `2026-10-21`. The outer Core forwards the client's
    // version through Executions, whose inner Core admits only `2023-06-01`.
    defaultHeaders: { "anthropic-version": "2023-06-01" },
    maxRetries: 0,
  });
  const params = {
    model: "test-model",
    max_tokens: 1024,
    messages: [{ role: "user" as const, content: PROMPT }],
    tools: [{ type: "code_execution_20260120" as const, name: "code_execution" as const }],
  };
  const send = (body: typeof params & Record<string, unknown>) =>
    stream
      ? client.messages.stream(body as any).finalMessage()
      : client.messages.create(body as any);
  const message: any = await send(params);
  expect(message.stop_reason).toBe("end_turn");
  expect(message.content.map(({ type }: { type: string }) => type)).toEqual([
    "server_tool_use",
    "bash_code_execution_tool_result",
    "server_tool_use",
    "text_editor_code_execution_tool_result",
    "text",
  ]);
  expect(message.container).toEqual({
    id: expect.stringMatching(/^container_br/),
    expires_at: expect.any(String),
  });
  const [bash, bashResult, create, createResult, text] = message.content;
  expect(text.text).toBe(FINAL_TEXT);
  expect(bash).toEqual({
    type: "server_tool_use",
    id: expect.stringMatching(/^srvtoolu_br1_/),
    name: "bash_code_execution",
    input: MESSAGES.first.input,
    caller: { type: "direct" },
  });
  expect(create).toEqual({
    type: "server_tool_use",
    id: expect.stringMatching(/^srvtoolu_br1_/),
    name: "text_editor_code_execution",
    input: MESSAGES.create.input,
    caller: { type: "direct" },
  });
  expect(bashResult.tool_use_id).toBe(bash.id);
  expect(bashResult.content).toEqual({
    type: "bash_code_execution_result",
    stdout: expect.any(String),
    stderr: "",
    return_code: 0,
    content: [],
  });
  expect(createResult.tool_use_id).toBe(create.id);
  expect(createResult.content).toEqual({
    type: "text_editor_code_execution_create_result",
    is_file_update: false,
  });
  const [marker, host] = bashResult.content.stdout.split("\n");
  expect(marker).toMatch(UUID);
  checkContainer(label, host);

  const replay: any = await send({
    ...params,
    container: message.container.id,
    messages: [
      ...params.messages,
      { role: "assistant", content: message.content },
      { role: "user", content: AGAIN },
    ],
  });
  expect(replay.container.id).toBe(message.container.id);
  expect(replay.content.map(({ type }: { type: string }) => type)).toEqual([
    "server_tool_use",
    "bash_code_execution_tool_result",
    "text",
  ]);
  expect(replay.content[0].input).toEqual(MESSAGES.replayed.input);
  expect(replay.content[1].content.stdout).toBe(`${marker}\n${PATCHED}\n`);
  expect(replay.content[2].text).toBe(REPLAY_TEXT);
}

/** The outer Core made one sandbox container, whose host name a call printed. */
function checkContainer(label: string, host: string) {
  const containers = labeledContainers(label);
  expect(containers).toHaveLength(1);
  expect(containers[0]).toEqual([host, "1"]);
}

// The upstream saw only the injected client tools, each call as its own
// client call and result, and the client's replay rebuilt exactly that
// history. Every upstream turn left its own receipt.
async function checkUpstream(
  run: BehaviorRun,
  protocol: Protocol,
  dialect: Dialect,
  stream: boolean,
  calls: Call[],
) {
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
    expect(JSON.stringify(body)).not.toMatch(/cntr_br|container_br/);
  }
  const history = requests.map(({ body }) => toolHistory(body));
  const ran = calls.slice(0, 2);
  const kinds =
    protocol === "messages"
      ? ran.map(() => ["tool_use", "tool_result"])
      : [
          ["shell_call", "shell_call_output"],
          ["apply_patch_call", "apply_patch_call_output"],
        ];
  expect(history[2].map(([kind, id]) => [kind, id])).toEqual(
    ran.flatMap(({ id }, index) => kinds[index].map((kind) => [kind, id])),
  );
  for (const [index, call] of ran.entries()) {
    const [, id, name, input] = history[2][index * 2];
    expect([id, name, input]).toEqual([call.id, call.name, call.input]);
  }
  expect(history[3]).toEqual(history[2]);
  expect(history[4].slice(0, 4)).toEqual(history[2]);
  await checkReceipts(run, protocol, REASONS, stream);
}
