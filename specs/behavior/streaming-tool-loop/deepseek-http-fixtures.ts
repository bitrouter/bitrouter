import type { NativeProtocol, NativeRouting } from "./harness";

// No registry inventory dependency: every route explicitly declares the native
// dialect being exercised. These are synthetic models on a local Rust fixture.
export function nativeRouting(
  protocol: NativeProtocol,
  compatibility: Record<string, unknown> = {},
  capabilities: string[] = ["tools", "reasoning", "image_input", "file_input"],
): (uri: string) => NativeRouting {
  return (uri) => ({
    providers: {
      behavior: {
        api_base: uri,
        api_key: "synthetic-fixture",
        api_protocol: [{ "*": protocol }],
        models: [{ id: "test-model", compatibility, capabilities }],
      },
    },
  });
}

export const CHAT_COMPATIBILITY = {
  chat_completions: { file_format: "deepseek_flat" },
};
export const MESSAGES_COMPATIBILITY = {
  messages: { unsigned_thinking: true, deferred_tool_loading: true },
};
export const RESPONSES_COMPATIBILITY = {
  responses: { stateless: true, client_tool_search: true },
};
export const SCHEMA = {
  type: "object",
  properties: { marker: { type: "string" } },
  required: ["marker"],
  additionalProperties: false,
};
export const PNG =
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+aP9sAAAAASUVORK5CYII=";
export const IMAGE_URL = `data:image/png;base64,${PNG}`;
export const PATCH = "*** Begin Patch\n*** Add File: result.txt\n+fresh-marker\n*** End Patch\n";

export function chatReply(turn: number, message: object, finish = "stop") {
  return {
    id: `chatcmpl_deepseek_${turn}`,
    object: "chat.completion",
    created: 1_700_000_000,
    model: "test-model",
    choices: [{ index: 0, message, finish_reason: finish }],
    usage: {
      prompt_tokens: 19,
      completion_tokens: 7,
      total_tokens: 26,
      prompt_cache_hit_tokens: 11,
      prompt_cache_miss_tokens: 8,
      completion_tokens_details: { reasoning_tokens: 3 },
    },
  };
}

export function messagesReply(turn: number, content: object[], stop = "end_turn") {
  return {
    id: `msg_deepseek_${turn}`,
    type: "message",
    role: "assistant",
    model: "test-model",
    content,
    stop_reason: stop,
    stop_sequence: null,
    usage: {
      input_tokens: 19,
      output_tokens: 7,
      cache_read_input_tokens: 11,
      cache_creation_input_tokens: 0,
    },
  };
}

export function responsesReply(turn: number, output: object[], status = "completed") {
  return {
    id: `resp_deepseek_${turn}`,
    object: "response",
    created_at: 1_700_000_000,
    model: "test-model",
    status,
    output,
    usage: {
      input_tokens: 19,
      output_tokens: 7,
      total_tokens: 26,
      input_tokens_details: { cached_tokens: 11 },
      output_tokens_details: { reasoning_tokens: 3 },
    },
  };
}

export function responseText(text: string) {
  return {
    id: "msg_final",
    type: "message",
    role: "assistant",
    status: "completed",
    content: [{ type: "output_text", text, annotations: [] }],
  };
}

export function sse(event: string, data: object, id = event): string {
  return `id: native-${id}\nevent: ${event}\ndata: ${JSON.stringify(data)}\n\n`;
}

export function parseSse(text: string): {
  event?: string;
  id?: string;
  data: any;
}[] {
  return text.split(/\r?\n\r?\n/).flatMap((frame) => {
    const lines = frame.split(/\r?\n/);
    const data = lines
      .filter((line) => line.startsWith("data:"))
      .map((line) => line.slice(5).trimStart())
      .join("\n");
    if (!data) return [];
    return [{
      event: lines.find((line) => line.startsWith("event:"))?.slice(6).trim(),
      id: lines.find((line) => line.startsWith("id:"))?.slice(3).trim(),
      data: data === "[DONE]" ? data : JSON.parse(data),
    }];
  });
}
