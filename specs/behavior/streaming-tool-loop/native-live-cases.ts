import { randomBytes } from "node:crypto";
import { readFile, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { expect } from "vitest";
import type { NativeProtocol } from "./harness";
import { summarizeResponse } from "./live-provider";
import type { RequestReservation } from "./live-budget";

export interface NativeLiveRun {
  inbound: NativeProtocol;
  workspace: string;
  limits: { maxOutputTokens: number; maxResponseBytes: number };
  post(body: object, lane: "direct" | "gateway"): Promise<Response>;
  reservations(): readonly RequestReservation[];
  pass(proof?: { toolCalls?: number; toolResults?: number; phases?: number }): void;
}

async function reply(run: NativeLiveRun, body: object, lane: "direct" | "gateway") {
  const response = await run.post(body, lane);
  expect(response.status, "live provider or gateway refused the request").toBe(200);
  if (!response.body) throw new Error("live response omitted its body");
  const reader = response.body.getReader();
  const chunks: Uint8Array[] = [];
  let size = 0;
  try {
    for (;;) {
      const item = await reader.read();
      if (item.done) break;
      size += item.value.byteLength;
      if (size > run.limits.maxResponseBytes) {
        await reader.cancel();
        throw new Error("live client response exceeded the bounded evidence reader");
      }
      chunks.push(item.value);
    }
  } finally {
    reader.releaseLock();
  }
  // The safety default must not conceal a gateway dropping an explicit cap or
  // prefix. Compare observed provider metadata with this raw API request.
  const reservation = run.reservations().filter((request) => request.lane === lane).at(-1);
  const input = body as Record<string, any>;
  expect(reservation?.capApplied).toBe(false);
  expect(reservation?.outputTokens).toBe(input[run.inbound === "responses" ? "max_output_tokens" : "max_tokens"]);
  if (run.inbound === "chat_completions")
    expect(reservation?.prefix).toBe(input.messages?.at(-1)?.prefix === true);
  return new TextDecoder("utf-8", { fatal: true }).decode(Buffer.concat(chunks));
}

function request(protocol: NativeProtocol, prompt: string, maximum: number, stream: boolean) {
  const common = { model: "deepseek-flash", stream, temperature: 0 };
  if (protocol === "responses") return {
    ...common, input: prompt, max_output_tokens: maximum, store: false,
    reasoning: { effort: "none" },
  };
  return {
    ...common, messages: [{ role: "user", content: prompt }], max_tokens: maximum,
    thinking: { type: "disabled" },
    ...(protocol === "chat_completions"
      ? { response_format: { type: "json_object" }, ...(stream ? { stream_options: { include_usage: true } } : {}) }
      : {}),
  };
}

function textOf(protocol: NativeProtocol, body: any): string {
  if (protocol === "chat_completions") return body.choices?.[0]?.message?.content ?? "";
  const parts = protocol === "messages" ? body.content
    : (body.output ?? []).flatMap((item: any) => item.type === "message" ? item.content ?? [] : []);
  return (parts ?? []).filter((part: any) => ["text", "output_text"].includes(part.type))
    .map((part: any) => part.text).join("");
}

function streamText(protocol: NativeProtocol, wire: string): string {
  let text = "";
  let finalText: string | undefined;
  for (const frame of wire.replace(/\r\n/g, "\n").split("\n\n")) {
    const data = frame.split("\n").filter((line) => line.startsWith("data:"))
      .map((line) => line.slice(5).trimStart()).join("\n");
    if (!data || data === "[DONE]") continue;
    const body = JSON.parse(data);
    if (protocol === "chat_completions") text += body.choices?.[0]?.delta?.content ?? "";
    if (protocol === "messages" && body.type === "content_block_start" && body.content_block?.type === "text")
      text += body.content_block.text ?? "";
    if (protocol === "messages" && body.delta?.type === "text_delta") text += body.delta.text;
    if (protocol === "responses" && body.type === "response.output_text.delta") text += body.delta;
    if (protocol === "responses" && body.type === "response.completed")
      finalText = textOf(protocol, body.response);
  }
  if (text && finalText !== undefined) expect(text).toBe(finalText);
  return text || finalText || "";
}

function observedCounts(protocol: NativeProtocol, usage: Record<string, number | null>) {
  const input = usage[protocol === "chat_completions" ? "prompt_tokens" : "input_tokens"];
  const output = usage[protocol === "chat_completions" ? "completion_tokens" : "output_tokens"];
  expect(input, "input usage must be observed, not invented").toEqual(expect.any(Number));
  expect(output, "output usage must be observed, not invented").toEqual(expect.any(Number));
  // Messages reports uncached input separately; a fully cached turn may
  // legitimately report zero here. Presence is not the same as a fabricated 0.
  expect(input).toBeGreaterThanOrEqual(0);
  expect(output).toBeGreaterThan(0);
}

/** Compare semantic obligations, not nondeterministic model text or cache hits. */
export async function verifyNativeSmoke(run: NativeLiveRun, stream: boolean) {
  // A protocol smoke is not a long random-string copying benchmark.
  // Exact equality remains required; long transport fidelity is tested offline.
  const marker = randomBytes(4).toString("hex");
  for (const lane of ["direct", "gateway"] as const) {
    const wire = await reply(run, request(run.inbound,
      `Return only the JSON object {"marker":"${marker}"}. No explanation or code fence.`,
      Math.min(256, run.limits.maxOutputTokens), stream), lane);
    const evidence = summarizeResponse(run.inbound, stream, wire);
    expect(evidence.terminal).toBe("completed");
    observedCounts(run.inbound, evidence.usage);
    const text = stream ? streamText(run.inbound, wire) : textOf(run.inbound, JSON.parse(wire));
    expect(JSON.parse(text)).toEqual({ marker });
  }
  run.pass({ phases: 1 });
}

export async function verifyChatTools(run: NativeLiveRun, marker = randomBytes(24).toString("hex")) {
  expect(run.inbound).toBe("chat_completions");
  const filename = join(run.workspace, "live-chat-marker.txt");
  await writeFile(filename, marker, { flag: "wx" });
  for (const lane of ["direct", "gateway"] as const) {
    const body = {
      model: "deepseek-flash", max_tokens: Math.min(512, run.limits.maxOutputTokens),
      thinking: { type: "disabled" }, temperature: 0, tool_choice: "auto",
      messages: [{
        role: "user",
        content: "First call read_marker, wait for its result, then call write_marker with that exact marker. After the write succeeds, return only JSON containing that marker. Execute tools in separate turns.",
      }] as object[],
      tools: [
        { type: "function", function: {
          name: "read_marker", description: "Read the fresh marker, which is not in the prompt.",
          strict: true,
          parameters: { type: "object", properties: {}, required: [], additionalProperties: false },
        } },
        { type: "function", function: {
          name: "write_marker", description: "Write the exact marker returned by read_marker.",
          strict: true,
          parameters: { type: "object", properties: { marker: { type: "string" } }, required: ["marker"], additionalProperties: false },
        } },
      ],
    };
    const ids = new Set<string>();
    for (const name of ["read_marker", "write_marker"] as const) {
      const result = JSON.parse(await reply(run, body, lane));
      expect(result.choices[0].finish_reason).toBe("tool_calls");
      const assistant = result.choices[0].message;
      expect(assistant.tool_calls).toHaveLength(1);
      const call = assistant.tool_calls[0];
      expect(call.type).toBe("function");
      expect(call.function.name).toBe(name);
      expect(typeof call.id).toBe("string");
      expect(call.id.length).toBeGreaterThan(0);
      expect(ids.has(call.id)).toBe(false);
      ids.add(call.id);
      const args = JSON.parse(call.function.arguments);
      let output: object;
      if (name === "read_marker") {
        expect(args).toEqual({});
        output = { marker: await readFile(filename, "utf8") };
      } else {
        expect(args).toEqual({ marker });
        await writeFile(join(run.workspace, `live-chat-result-${lane}.json`), JSON.stringify(args));
        output = { written: true };
      }
      // Replay the complete native assistant message, never only call arguments.
      body.messages.push(assistant, { role: "tool", tool_call_id: call.id, content: JSON.stringify(output) });
    }
    const result = JSON.parse(await reply(run, body, lane));
    expect(result.choices[0].finish_reason).toBe("stop");
    expect(result.choices[0].message.tool_calls ?? []).toHaveLength(0);
    expect(JSON.parse(result.choices[0].message.content)).toEqual({ marker });
    expect(JSON.parse(await readFile(join(run.workspace, `live-chat-result-${lane}.json`), "utf8"))).toEqual({ marker });
    observedCounts("chat_completions", summarizeResponse("chat_completions", false, JSON.stringify(result)).usage);
  }
  run.pass({ toolCalls: 4, toolResults: 4, phases: 1 });
}

export async function verifyChatPrefix(run: NativeLiveRun) {
  const marker = randomBytes(4).toString("hex");
  const prefix = '{"marker":"';
  const modes: boolean[] = [];
  for (const lane of ["direct", "gateway"] as const) {
    const result = JSON.parse(await reply(run, {
      model: "deepseek-flash", max_tokens: Math.min(256, run.limits.maxOutputTokens),
      thinking: { type: "disabled" }, temperature: 0, stop: ["```"],
      messages: [
        { role: "user", content: `Continue the partial assistant message so the complete JSON is exactly {"marker":"${marker}"}. Close the object immediately after the value. Output only the continuation.` },
        { role: "assistant", content: prefix, prefix: true },
      ],
    }, lane));
    expect(result.choices[0].finish_reason).toBe("stop");
    const content = result.choices[0].message.content;
    expect(typeof content).toBe("string");
    const containsPrefix = content.startsWith(prefix);
    modes.push(containsPrefix);
    expect(JSON.parse(containsPrefix ? content : prefix + content)).toEqual({ marker });
  }
  // Whatever native returned-prefix convention is used, the gateway cannot
  // strip, duplicate or change it. Generated suffix bytes need not be identical.
  expect(modes[1]).toBe(modes[0]);
  run.pass({ phases: 1 });
}
