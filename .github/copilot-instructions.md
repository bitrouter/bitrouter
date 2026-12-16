# Copilot instructions

Follow [AGENTS.md](../AGENTS.md). Before each commit read the [repository rules](../specs/repository/README.md) and check the staged tree. See [DEVELOPMENT.md](../DEVELOPMENT.md) for source ownership.

Do not add a crates.io package or enable publication of a private one.
Use a module or feature to keep application details local and limit release
and downstream compatibility work. Private helpers and fixtures marked
`publish = false` are outside this inventory. Flag attempts to bypass the
[package rule](../specs/repository/README.md#cargo-packages) during review.
Exceptions require a separate, human-approved policy change first.
