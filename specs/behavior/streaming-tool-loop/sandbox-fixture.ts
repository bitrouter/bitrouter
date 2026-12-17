import { spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import type { NativeScriptStep, OuterCore, Protocol } from "./harness";

// The outer Core emulates the hosted tool in a Docker container. Docker is an
// optional prerequisite: without it the cases are reported as skipped, not
// passed. The suites never pull; the image must already be present.
const IMAGE =
  process.env.BITROUTER_TEST_SANDBOX_IMAGE ?? "debian:bookworm-slim";
export const UUID = /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/;

function docker(...args: string[]) {
  return spawnSync("docker", args, { encoding: "utf8", timeout: 30_000 });
}

/** Why the sandbox cases cannot run here, if they cannot. */
export function sandboxSkipReason(): string | undefined {
  const server = docker("version", "--format", "{{.Server.Version}}");
  if (server.error || server.status !== 0) return "docker is not usable";
  if (docker("image", "inspect", IMAGE).status !== 0)
    return `sandbox image ${IMAGE} is not present; the suite never pulls`;
  return undefined;
}

/** A call of an injected client tool, as the scripted upstream makes it. */
export type Call = { id: string; name: string; input: Record<string, unknown> };

export function shellCall(id: string, commands: string[]): Call {
  return {
    id,
    name: "shell",
    input: { commands, timeout_ms: null, max_output_length: null },
  };
}

/** The tools the outer Core injects for a target. */
export interface Dialect {
  /** Compatibility flags of the outer Core's remote model. */
  compatibility?: Record<string, unknown>;
  /** The declarations the upstream receives, without descriptions or schemas. */
  tools: Record<string, unknown>[];
  /** The history kinds of a call and of its result. */
  kinds: [string, string];
  /** The upstream calls with native `shell_call` and `apply_patch_call` items. */
  shellItems: boolean;
}

// Function tools for targets without compatibility flags; the vendor's own
// client tools for targets flagged `client_shell` or `client_bash_editor`.
export const DIALECTS: Record<
  Protocol,
  Record<"function" | "native", Dialect>
> = {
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

/** A Docker label that marks the containers of one test run. */
export function runLabel(): string {
  return "bitrouter.test=" + randomBytes(8).toString("hex");
}

/** The outer Core of a run: a Docker sandbox and the target's dialect flags. */
export function outerSandbox(label: string, dialect: Dialect): OuterCore {
  return {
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
  };
}

/** The containers carrying `label`: each short id and its sandbox label. */
export function labeledContainers(label: string): [string, string][] {
  return docker(
    "ps",
    "-a",
    "--filter",
    "label=" + label,
    "--format",
    '{{.ID}} {{.Label "bitrouter.sandbox"}}',
  )
    .stdout.split("\n")
    .filter(Boolean)
    .map((line) => line.split(" ") as [string, string]);
}

/** Remove the containers carrying `label`. */
export function removeLabeled(label: string) {
  const created = labeledContainers(label).map(([id]) => id);
  if (created.length) docker("rm", "-f", ...created);
}

/** The scripted upstream: one native reply per turn, as JSON or a stream. */
export function script(
  protocol: Protocol,
  dialect: Dialect,
  stream: boolean,
  turns: (Call | string)[],
): NativeScriptStep[] {
  return turns.map((content, index) => ({
    path: "/" + protocol,
    ...(protocol === "responses"
      ? responsesReply(stream, index + 1, content, dialect.shellItems)
      : messagesReply(stream, index + 1, content)),
  }));
}

function event(name: string, body: object) {
  return `id: fixture-${name}\nevent: ${name}\ndata: ${JSON.stringify({ type: name, ...body })}\n\n`;
}

// A native target calls `apply_patch` with an `apply_patch_call` whose input
// is the operation, and `shell` with a `shell_call` whose input is the action.
function responsesItem(id: string, content: Call | string, shellItems: boolean) {
  if (typeof content === "string")
    return {
      id,
      type: "message",
      role: "assistant",
      status: "completed",
      content: [{ type: "output_text", text: content, annotations: [] }],
    };
  if (!shellItems)
    return {
      id,
      type: "function_call",
      call_id: content.id,
      name: content.name,
      arguments: JSON.stringify(content.input),
      status: "completed",
    };
  return content.name === "apply_patch"
    ? {
        id,
        type: "apply_patch_call",
        call_id: content.id,
        operation: content.input,
        status: "completed",
      }
    : {
        id,
        type: "shell_call",
        call_id: content.id,
        action: content.input,
        status: "completed",
      };
}

function responsesReply(
  stream: boolean,
  turn: number,
  content: Call | string,
  shellItems: boolean,
) {
  const id = `resp_sandbox_${turn}`;
  const itemId = `item_sandbox_${turn}`;
  const item = responsesItem(itemId, content, shellItems);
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
