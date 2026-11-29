# Native context and gateway routing

BRO constructs model context from its local thread checkpoints and explicitly
selected skills. Use `--skill` when creating a thread or running a native task.
The request has a 512 KiB serialized context bound; exceeding it fails rather
than silently truncating history.

BRO exposes the six workspace tools described in the
[native tools guide](../../../docs/development/native-tools.md). Managed threads
can additionally delegate to local read-only children. There are no
`context_search`, `context_recall`, `context_publish`, `context_extract` or
`context_read_artifact` tools in the current harness.

Model classification and routing belong to the gateway. Its optional
`decision_model` configuration supports model-policy assessment; BRO does not
invoke that backend for skill selection or context compaction. The public
`/v1/decisions` operation has a separate provider capability and
[setup guide](decisions.md).

Use `bro skills list/show/read/write` to inspect and edit local directories.
Acquire skills through `npx skills`. A thread freezes the selected instruction
text and digests at creation. Gateway MCP skills have their own upstream
configuration and do not grant BRO workspace permissions.
