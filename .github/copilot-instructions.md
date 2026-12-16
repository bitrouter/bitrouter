# Copilot instructions

Follow [AGENTS.md](../AGENTS.md). Before each commit read the [repository rules](../specs/repository/README.md) and check the staged tree. See [DEVELOPMENT.md](../DEVELOPMENT.md) for source ownership.

Do not add crates. Keep implementation details in the owning application or
use a feature in an existing package. Extra packages increase CI, release
and Rust API support costs. Flag new packages and attempts to weaken the
[package rule](../specs/repository/README.md#cargo-packages) during review.
Exceptions require a separate, human-approved policy change first.
