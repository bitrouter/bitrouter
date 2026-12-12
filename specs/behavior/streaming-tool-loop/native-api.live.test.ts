import { test } from "vitest";
import { LiveBehaviorRun, type NativeProtocol } from "./harness";
import { liveTestSkipReason } from "./live-budget";
import { verifyChatPrefix, verifyChatTools, verifyNativeSmoke } from "./native-live-cases";

const skip = liveTestSkipReason();
for (const protocol of ["chat_completions", "messages", "responses"] as NativeProtocol[]) {
  for (const stream of [false, true]) {
    test.skipIf(Boolean(skip))(`native live ${protocol} ${stream ? "SSE" : "JSON"}: direct and gateway [nonce8,t0]${skip ? ` [SKIP: ${skip}]` : ""}`, async () => {
      const run = await LiveBehaviorRun.start(protocol, false, `${protocol.replace("_", "-")}-${stream ? "sse" : "json"}-nonce8-t0`);
      try { await verifyNativeSmoke(run, stream); } finally { await run.dispose(); }
    });
  }
}

test.skipIf(Boolean(skip))(`native live Chat: three-generation tool loop${skip ? ` [SKIP: ${skip}]` : ""}`, async () => {
  const run = await LiveBehaviorRun.start("chat_completions", false, "chat-tools-t0");
  try { await verifyChatTools(run); } finally { await run.dispose(); }
});

test.skipIf(Boolean(skip))(`native live Chat: Beta prefix continuation${skip ? ` [SKIP: ${skip}]` : ""}`, async () => {
  const run = await LiveBehaviorRun.start("chat_completions", false, "chat-prefix-nonce8-t0");
  try { await verifyChatPrefix(run); } finally { await run.dispose(); }
});
