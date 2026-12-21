# Stateful Responses sessions

The BitRouter server owns agent contexts and tool checkpoints. BRO and its ACP session commands are retired. Use [stateful orchestration](../../../docs/orchestration.md) to create, inspect and continue a response.

A completed response may still await client function results. Match each result to its original call ID; continue stored state with the returned response ID. Preserve opaque agent messages when replaying a non-stored response. Do not execute hosted collaboration items as client functions.

The server owns configured local tools. A remote server cannot access the client's filesystem unless the client explicitly implements and advertises its own functions. A lost model reply or uncertain tool effect requires reconciliation before continuation.
