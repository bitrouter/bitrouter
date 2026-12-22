# Stateful Responses sessions

The BitRouter server owns logical agent contexts and pending execution state. BRO and its ACP session commands are retired. Use [orchestration](orchestration.md) to create, inspect and continue a response, including optional configured temporary local ACP execution.

A completed response may still await client function results. Match each result to its original call ID. Continue stored state with the returned response ID. Native non-stored requests require complete public history, explicit Multi-agent controls and genuine encrypted messages. Whole-Run checkpoints are rejected. ACP teams require stored mode and sessions end at each Response boundary. Do not execute hosted collaboration items as client functions.

The server owns configured local tools. A remote server cannot access the client's filesystem unless the client explicitly implements and advertises its own functions. A lost model reply or uncertain tool effect requires reconciliation before continuation.
