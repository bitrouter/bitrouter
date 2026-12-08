# Streaming tool loop

Pi and the AI SDK complete three streaming generations. In the deterministic
suite the first two generations ask the client to read different files. The
fixture sends its final reply only after it receives both results under their
original call IDs. All four combinations of Responses and Messages on the
client and provider sides run for each client.

The two-Core suites run `bitrouter serve` twice. The inner Core hosts a
Control-published deployment. Pi reaches it through a file-configured outer
provider, and the AI SDK through a Control-published outer provider. Each outer
provider owns its remote tenant key. Each generation creates a distinct PUT
with one inner provider attempt. The suites compare tool definitions, call
IDs, arguments, results, delivered text, terminal status and token usage across
the two HTTP boundaries. They check the client credential cannot read the
inner receipt in the deterministic suite. Both suites
then compare the inline receipt with a later authorized read. Repeating a mock
submission returns the original location. Changing its input or submitting to a
fenced ID returns a conflict. The optional feed returns the same receipt revisions
or the specified `501 feed_unavailable` response.
The first two receipts record `tool_calls`; the final receipt records `stop`.
The mock and live suites run each client with streaming Responses and Messages.
In the live suite a client must read a fresh marker and write it back in a
separate tool step. The prompt does not contain the marker.

Run `bun run test:behavior` for deterministic coverage. Run
`bun run test:behavior:live` with `DEEPSEEK_BEHAVIOR_API_KEY` for DeepSeek.
The [harness](harness.ts) selects the gateway, fixture and Node binaries.

Project ID: `streaming-tool-loop`

Coverage: [native matrix](streaming-tool-loop.test.ts), [live native cases](real-upstream.live.test.ts), [two-Core mock cases](executions-tool-loop.test.ts), and [two-Core live cases](executions-tool-loop.live.test.ts).
