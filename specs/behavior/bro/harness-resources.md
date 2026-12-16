# BRO workspace resources and skills

BRO selects a local workspace for each thread. The workspace grant covers
native tools within the selected directory, subject to the thread's tool mode
and approval checks. BRO owns tool effects and their checkpoint history.
The gateway handles model inference and operator-configured server tools.
See [agent runtime ownership](README.md) and [native tools](native-tools.md).

## Local Agent Skills

`bro skills list` discovers project skills. Use `--global` for user-level skill
directories or `--root PATH` to select a directory explicitly. Choose one scope
at a time. Resolve same-name matches with a narrower root or exact directory
identity. `show`, `read`, `write` and `init` work on the selected source files.

BRO reads local files directly. Discovery examines up to 4,096 directory entries
and 256 skills per root. A malformed entry stays visible with a problem in
`list` and cannot be selected. A skill's directory must match the frontmatter
name. BRO and the gateway share [name validation cases](../../../apps/bro/tests/fixtures/skill-names.json)
covering Unicode, 1–64 characters and single interior hyphens. File reads
are bounded to 256 KiB and must stay inside the selected directory.

Pass repeated `--skill NAME` options to `bro task run` or `bro thread create`
to bind up to 16 project skills (256 KiB total) to the thread.
BRO validates the selected instructions,
records their digests and supplies the frozen text to the model when preparing
a request. Skill content cannot grant permissions or execute tools. Use
`bro skills explain --thread ID --turn ID` to see the revisions used by a
recorded turn. Use `bro skills --help` to list the commands supported by the installed binary.

A checkpoint retains the original text and SHA-256 digest. Loading it checks
the stored bytes and declared names independently of later edits or removal of
source files. See the [directory lifecycle](../../../apps/bro/tests/skills_lifecycle.rs)
and [thread selection](../../../apps/bro/tests/selected_skills.rs) tests.

## ACP and gateway MCP

BRO owns native ACP sessions and supervises selected external ACP adapters.
An external adapter's own project resources and permissions follow that
adapter's configuration and its local ACP controller. Server-side MCP tools
and resources follow the gateway operator's configuration and caller access
policy. See [ACP launch](spawn.md) and [gateway MCP](../gateway/README.md#mcp-adaptation).
