# Agent context and gateway decisions

The server-owned orchestrator retains agent histories and confirmed tool results. Context compaction and BRO's automatic skill selection are not part of the supported profile. Read [stateful orchestration](../../../docs/orchestration.md) for context limits, continuation and recovery.

Gateway routing is independent. `decision_model:` configures the optional assessment backend used by model Policy. The public `/v1/decisions` operation remains available through the gateway and SDK; it does not enable automatic skill selection. See [model-only routing](adaptive-routing.md).

Gateway MCP skills retain their own source grants, explicit content consent, origin and cache validation. Cached content does not grant local workspace permissions.
