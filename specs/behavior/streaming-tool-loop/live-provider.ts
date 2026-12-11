import { randomBytes } from "node:crypto";
import { createServer, type IncomingMessage, type ServerResponse } from "node:http";
import { once } from "node:events";
import { LiveBudgetError, type LiveCase, type LiveLimits } from "./live-budget";
import type { NativeProtocol } from "./harness";

const PATHS = {
  chat_completions: "/chat/completions", messages: "/messages", responses: "/responses",
} as const;
const TARGETS = {
  chat_completions: "https://api.deepseek.com/beta/chat/completions",
  messages: "https://api.deepseek.com/anthropic/v1/messages",
  responses: "https://api.deepseek.com/responses",
} as const;

function object(value: unknown): value is Record<string, any> {
  return Boolean(value) && typeof value === "object" && !Array.isArray(value);
}

export function prepareLiveRequest(
  protocol: NativeProtocol, input: unknown, limits: LiveLimits,
) {
  if (!object(input)) throw new LiveBudgetError("invalid_json");
  if (input.model !== "deepseek-flash") throw new LiveBudgetError("model_not_allowed");
  if (input.stream !== undefined && typeof input.stream !== "boolean")
    throw new LiveBudgetError("invalid_stream");
  if (input.n !== undefined && input.n !== 1)
    throw new LiveBudgetError("multiple_completions");
  if (input.background != null && input.background !== false)
    throw new LiveBudgetError("background_request");
  const clientTools = (tools: unknown, depth = 0): boolean => tools === undefined
    || depth < 8 && Array.isArray(tools) && tools.every((tool) => object(tool) && (
      protocol === "messages" ? tool.type === undefined || tool.type === "custom"
        : tool.type === "function" || tool.type === "custom"
          || tool.type === "namespace" && clientTools(tool.tools, depth + 1)
          || tool.type === "tool_search" && tool.execution === "client"
    ));
  if (!clientTools(input.tools)) throw new LiveBudgetError("server_tool");
  const textOnly = (content: unknown, depth = 0): void => {
    if (!Array.isArray(content)) return;
    if (depth >= 8) throw new LiveBudgetError("media_not_in_scope");
    for (const part of content) {
      if (!object(part)) continue;
      if (["image_url", "image", "document", "file", "input_image", "input_file",
        "input_audio", "audio", "video_url", "video"].includes(part.type))
        throw new LiveBudgetError("media_not_in_scope");
      if (part.type === "tool_result") textOnly(part.content, depth + 1);
    }
  };
  for (const item of [...(Array.isArray(input.messages) ? input.messages : []),
    ...(Array.isArray(input.input) ? input.input : [])]) {
    textOnly(item?.content);
    if (["function_call_output", "custom_tool_call_output"].includes(item?.type))
      textOnly(item.output);
  }
  if (protocol === "responses"
      && (input.previous_response_id != null || input.conversation != null || input.store === true))
    throw new LiveBudgetError("stateful_request");
  const field = protocol === "responses" ? "max_output_tokens" : "max_tokens";
  // Reject conflicting spellings; do not silently drop a caller's explicit cap.
  for (const other of ["max_tokens", "max_completion_tokens", "max_output_tokens"]) {
    if (other !== field && input[other] !== undefined) throw new LiveBudgetError("output_cap");
  }
  const capApplied = input[field] === undefined;
  const outputTokens = capApplied ? limits.maxOutputTokens : input[field];
  if (!Number.isSafeInteger(outputTokens) || outputTokens < 1 || outputTokens > limits.maxOutputTokens)
    throw new LiveBudgetError("output_cap");
  const body = { ...input, [field]: outputTokens };
  const messages = Array.isArray(input.messages) ? input.messages : [];
  const toolFollowup = protocol === "responses"
    ? Array.isArray(input.input) && input.input.some((item: any) =>
      ["function_call_output", "custom_tool_call_output", "tool_search_output"].includes(item?.type))
    : messages.some((message: any) => message?.role === "tool"
      || Array.isArray(message?.content) && message.content.some((part: any) => part?.type === "tool_result"));
  return {
    body,
    reservation: {
      outputTokens, capApplied, toolFollowup,
      prefix: protocol === "chat_completions" && messages.at(-1)?.prefix === true,
    },
  };
}

/** Bounded metadata only: never persist generated text, tool arguments or headers. */
export function summarizeResponse(protocol: NativeProtocol, streaming: boolean, text: string) {
  const usage: Record<string, number | null> = {};
  let terminal = "missing";
  let events = 0;
  let done = false;
  let stop: string | undefined;
  const observe = (body: any, event?: string) => {
    if (!object(body)) throw new LiveBudgetError("invalid_response");
    const type = body.type ?? event;
    if (body.type && event && body.type !== event) throw new LiveBudgetError("invalid_response");
    if (body.error || type === "error" || type === "response.failed")
      throw new LiveBudgetError("upstream_error_event");
    const raw = body.usage ?? body.message?.usage ?? body.response?.usage;
    if (raw != null) {
      if (!object(raw)) throw new LiveBudgetError("invalid_usage");
      for (const key of [
        "prompt_tokens", "completion_tokens", "total_tokens",
        "prompt_cache_hit_tokens", "prompt_cache_miss_tokens",
        "input_tokens", "output_tokens", "cache_read_input_tokens", "cache_creation_input_tokens",
        "prompt_tokens_details.cached_tokens", "completion_tokens_details.reasoning_tokens",
        "input_tokens_details.cached_tokens", "output_tokens_details.reasoning_tokens",
      ]) {
        const value = key.split(".").reduce((value: any, name) => value?.[name], raw);
        if (value === undefined) continue;
        if (value !== null && (!Number.isSafeInteger(value) || value < 0))
          throw new LiveBudgetError("invalid_usage");
        usage[key] = value;
      }
    }
    if (protocol === "chat_completions") {
      const finish = body.choices?.[0]?.finish_reason;
      if (finish != null) {
        stop = finish;
        terminal = ["stop", "tool_calls"].includes(finish) ? "completed" : "incomplete";
      }
    } else if (protocol === "messages") {
      stop = body.stop_reason ?? body.delta?.stop_reason ?? stop;
      if (!streaming || type === "message_stop")
        terminal = ["end_turn", "tool_use", "stop_sequence"].includes(stop ?? "")
          ? "completed" : "incomplete";
    } else {
      const status = body.status ?? body.response?.status;
      if (!streaming || type === "response.completed" || type === "response.incomplete")
        terminal = status === "completed" ? "completed" : "incomplete";
    }
  };
  if (!streaming) {
    observe(JSON.parse(text));
    events = 1;
  } else {
    // Require a closed SSE event, including the final one. A partial JSON-looking
    // event is not transport completion. Comments/empty frames are keepalives.
    const normalized = text.replace(/^\uFEFF/, "").replace(/\r\n/g, "\n");
    const frames = normalized.split("\n\n");
    if (frames.pop()?.trim()) throw new LiveBudgetError("truncated_response");
    for (const frame of frames) {
      const lines = frame.split("\n");
      const data = lines.filter((line) => line.startsWith("data:"))
        .map((line) => line.slice(5).replace(/^ /, "")).join("\n");
      if (!data) continue;
      if (done) throw new LiveBudgetError("post_terminal_data");
      events++;
      if (data === "[DONE]") {
        if (protocol !== "chat_completions" || !stop) throw new LiveBudgetError("invalid_response");
        done = true;
      } else {
        const event = lines.find((line) => line.startsWith("event:"))?.slice(6).trim();
        const value = JSON.parse(data);
        observe(value, event === "message" ? undefined : event);
        if (protocol === "messages" && value.type === "message_stop"
            || protocol === "responses" && ["response.completed", "response.incomplete"].includes(value.type))
          done = true;
      }
    }
    if (protocol === "chat_completions" && !done) throw new LiveBudgetError("missing_terminal");
  }
  if (terminal !== "completed")
    throw new LiveBudgetError(terminal === "incomplete" ? "upstream_incomplete" : "missing_terminal");
  for (const name of protocol === "chat_completions"
    ? ["prompt_tokens", "completion_tokens"] : ["input_tokens", "output_tokens"]) {
    if (!Number.isSafeInteger(usage[name])) throw new LiveBudgetError("missing_usage");
  }
  return { terminal, events, usage };
}

async function readRequest(incoming: IncomingMessage, maximum: number): Promise<Buffer> {
  const chunks: Buffer[] = [];
  let length = 0;
  for await (const raw of incoming.iterator({ destroyOnReturn: false })) {
    const chunk = Buffer.from(raw);
    length += chunk.length;
    if (length > maximum) throw new LiveBudgetError("request_bytes");
    chunks.push(chunk);
  }
  return Buffer.concat(chunks);
}

function waitForDrain(outgoing: ServerResponse, signal: AbortSignal) {
  return new Promise<void>((resolve, reject) => {
    const cleanup = () => {
      outgoing.off("drain", drained);
      outgoing.off("close", closed);
      outgoing.off("error", closed);
      signal.removeEventListener("abort", closed);
    };
    const drained = () => { cleanup(); resolve(); };
    const closed = () => { cleanup(); reject(new LiveBudgetError("client_disconnect")); };
    outgoing.once("drain", drained);
    outgoing.once("close", closed);
    outgoing.once("error", closed);
    signal.addEventListener("abort", closed, { once: true });
    if (signal.aborted || outgoing.destroyed) closed();
  });
}

export async function startLiveProvider(
  protocol: NativeProtocol, apiKey: string, budget: LiveCase, transport: typeof fetch = fetch,
) {
  if (!/^[\x21-\x7e]{1,512}$/.test(apiKey)) throw new LiveBudgetError("invalid_provider_key");
  const secret = Buffer.from(apiKey);
  const key = randomBytes(32).toString("hex");
  const controllers = new Set<AbortController>();
  const pending = new Set<Promise<void>>();
  let closing = false;
  const handle = async (incoming: IncomingMessage, outgoing: ServerResponse) => {
    const started = Date.now();
    const controller = new AbortController();
    controllers.add(controller);
    const timer = setTimeout(() => controller.abort(), Math.max(1, Math.min(60000, budget.deadline - Date.now())));
    const abortIncoming = () => incoming.destroy();
    controller.signal.addEventListener("abort", abortIncoming, { once: true });
    let id: number | undefined;
    let observed = false;
    let status = 0;
    let responseBytes = 0;
    const disconnect = () => { if (!outgoing.writableFinished) controller.abort(); };
    outgoing.on("close", disconnect);
    try {
      if (closing) throw new LiveBudgetError("case_closed");
      const auth = incoming.headers.authorization;
      const api = incoming.headers["x-api-key"];
      if ((!auth && !api) || auth && auth !== `Bearer ${key}` || api && api !== key)
        throw new LiveBudgetError("local_auth");
      if (incoming.method !== "POST" || incoming.url !== PATHS[protocol])
        throw new LiveBudgetError("unsupported_path");
      const raw = await readRequest(incoming, budget.limits.maxRequestBytes);
      const prepared = prepareLiveRequest(protocol, JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(raw)), budget.limits);
      const body = JSON.stringify(prepared.body);
      const lane = incoming.headers["x-bitrouter-live-lane"] ?? "gateway";
      if (lane !== "direct" && lane !== "gateway") throw new LiveBudgetError("invalid_lane");
      id = budget.admit({
        ...prepared.reservation, lane, requestBytes: Buffer.byteLength(body),
      });
      const headers = new Headers({ "content-type": "application/json" });
      for (const name of ["accept", "anthropic-version", "anthropic-beta"]) {
        const value = incoming.headers[name];
        if (typeof value === "string") headers.set(name, value);
      }
      if (protocol === "messages") {
        headers.set("x-api-key", apiKey);
        if (!headers.has("anthropic-version")) headers.set("anthropic-version", "2023-06-01");
      } else {
        headers.set("authorization", `Bearer ${apiKey}`);
      }
      // No target override, redirect following, SDK retries, inherited cookies,
      // or incoming authorization forwarding at this real-provider boundary.
      const response = await transport(TARGETS[protocol], {
        method: "POST", headers, body, redirect: "error", signal: controller.signal,
      });
      status = response.status;
      if (response.status !== 200) {
        await response.body?.cancel();
        throw new LiveBudgetError("upstream_http");
      }
      const contentType = response.headers.get("content-type")?.split(";", 1)[0].trim().toLowerCase();
      const expectedType = prepared.body.stream ? "text/event-stream" : "application/json";
      if (contentType !== expectedType) {
        await response.body?.cancel();
        throw new LiveBudgetError("upstream_content_type");
      }
      const chunks: Buffer[] = [];
      let held = Buffer.alloc(0);
      const send = async (bytes: Buffer) => {
        if (!outgoing.headersSent) outgoing.writeHead(200, { "content-type": expectedType });
        if (!outgoing.write(bytes)) await waitForDrain(outgoing, controller.signal);
      };
      if (!response.body) throw new LiveBudgetError("invalid_response");
      const reader = response.body.getReader();
      try {
        for (;;) {
          const { done, value } = await reader.read();
          if (done) break;
          responseBytes += value.byteLength;
          if (responseBytes > budget.limits.maxResponseBytes) {
            await reader.cancel();
            throw new LiveBudgetError("response_bytes");
          }
          chunks.push(Buffer.from(value));
          held = Buffer.concat([held, value]);
          if (held.includes(secret)) {
            await reader.cancel();
            throw new LiveBudgetError("credential_in_response");
          }
          // A valid key cannot contain a newline. Quarantine an unfinished
          // line so an echoed credential split across network chunks cannot
          // escape. Complete SSE lines still stream before response EOF.
          const flush = prepared.body.stream ? held.lastIndexOf(10) + 1 : 0;
          if (flush) {
            await send(held.subarray(0, flush));
            held = held.subarray(flush);
          }
        }
      } finally {
        reader.releaseLock();
      }
      const summary = summarizeResponse(protocol, Boolean(prepared.body.stream),
        new TextDecoder("utf-8", { fatal: true }).decode(Buffer.concat(chunks)));
      const output = summary.usage[protocol === "chat_completions" ? "completion_tokens" : "output_tokens"];
      if (typeof output === "number" && output > prepared.reservation.outputTokens)
        throw new LiveBudgetError("provider_output_cap");
      budget.observe(id, { ...summary, status, responseBytes, elapsedMs: Date.now() - started });
      observed = true;
      if (held.length) await send(held);
      outgoing.end();
    } catch (error) {
      const code = error instanceof LiveBudgetError ? error.code
        : controller.signal.aborted ? "deadline_or_disconnect" : "upstream_network_or_format";
      if (id !== undefined && !observed) {
        budget.observe(id, {
          status, responseBytes, elapsedMs: Date.now() - started,
          terminal: "failed", events: 0, usage: {}, error: code,
        });
      } else {
        budget.fail(code);
      }
      if (!outgoing.headersSent) {
        outgoing.writeHead(id === undefined ? 429 : 502, { "content-type": "application/json", connection: "close" });
        outgoing.end(JSON.stringify({ error: { type: "live_guard", code } }));
        incoming.resume();
      } else {
        outgoing.destroy();
      }
    } finally {
      clearTimeout(timer);
      controller.signal.removeEventListener("abort", abortIncoming);
      controllers.delete(controller);
      outgoing.off("close", disconnect);
    }
  };
  const server = createServer((incoming, outgoing) => {
    const task = handle(incoming, outgoing);
    pending.add(task);
    void task.finally(() => pending.delete(task)).catch(() => outgoing.destroy());
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const address = server.address();
  if (!address || typeof address === "string") throw new LiveBudgetError("local_listener");
  return {
    url: `http://127.0.0.1:${address.port}`, key, limits: budget.limits,
    path: PATHS[protocol],
    reservations: () => budget.reservations(),
    pass: (proof?: Parameters<LiveCase["pass"]>[0]) => budget.pass(proof),
    async close() {
      if (closing) return;
      closing = true;
      for (const controller of controllers) controller.abort();
      const closed = once(server, "close");
      server.close();
      server.closeAllConnections();
      await Promise.allSettled([...pending]);
      await closed;
      budget.close();
    },
  };
}
