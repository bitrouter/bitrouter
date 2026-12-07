# Native BRO context and gateway decisions

BRO prepares Chat Completions requests from the thread's frozen skills, prompt,
committed model replies and tool results. It bounds the complete serialized
request to 512 KiB and rejects an oversized context. It does not select lossy
summaries or run semantic skill relevance automatically.

Select skills explicitly with `--skill` on `bro task run` or `bro thread create`.
Use `bro skills list/show/read/write` to inspect and maintain local directories;
use `npx skills` to acquire skills. BRO freezes selected skill text and digests
in its local checkpoint. It has no model-facing `context_search`,
`context_recall`, `context_publish`, `context_extract` or `context_read_artifact`
tools. See [native tools](../../../specs/behavior/bro/native-tools.md).

Gateway routing is independent. `decision_model:` configures the optional
routing assessment backend used by model Policy. The public `/v1/decisions`
operation remains available through the gateway and SDK; it does not enable
native automatic context or skill selection. See [model-only routing](adaptive-routing.md).

Gateway MCP skills retain their own source grants, explicit content consent,
origin and cache validation. A cached MCP resource does not grant BRO workspace
permissions or attach a local skill to a thread.
