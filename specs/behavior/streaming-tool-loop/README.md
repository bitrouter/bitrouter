# Streaming tool loop

A client receives a streaming tool call, executes it once, sends the result back through the gateway and observes the upstream's terminal reply. The deterministic cases exercise Pi and the AI SDK with both Messages and Responses on each side of the gateway. They use the Rust behavior-upstream fixture. The release suite exercises both clients and inbound protocols against the configured live upstream and checks the requested file effect.

Run the deterministic suite with `bun run test:behavior` and the live suite with `bun run test:behavior:live`. The [harness](harness.ts) documents the binary paths and credentials used by each suite.

Project ID: `streaming-tool-loop`

Coverage: [deterministic matrix](streaming-tool-loop.test.ts) and [live upstream cases](real-upstream.live.test.ts).
