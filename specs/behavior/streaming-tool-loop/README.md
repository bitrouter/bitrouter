# Streaming tool loop

Pi and the AI SDK complete three streaming generations. In the deterministic
suite the first two generations ask the client to read different files. The
fixture sends its final reply only after it receives both results under their
original call IDs. All four combinations of Responses and Messages on the
client and provider sides run for each client.

The two-Core suites start a tenant-enabled Core, publish a single deployment
through Control, and start a second Core with `bitrouter relay` against it.
The client authenticates at the outer listener. Each native request produces a
distinct Executions PUT to the inner Core and one upstream attempt. The tests
compare the client-visible SSE events, IDs and data with each inner output,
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
