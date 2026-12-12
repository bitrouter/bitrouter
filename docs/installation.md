# Installation

Install the **standalone `bitrouter` service** on the machine that will hold
your upstream provider credentials. BRO is a separate optional local harness.

## Release packages

Choose a release with standalone service assets from
[GitHub Releases](https://github.com/bitrouter/bitrouter/releases).
Use its shell installer on macOS/Linux, PowerShell installer on Windows, or a
matching platform archive. Follow the installer instructions for that release
and add the executable's directory to `PATH` when necessary.

Service distribution targets are Apple Silicon macOS, ARM64 and x86-64
GNU/Linux, and x86-64 Windows. See the
[distribution configuration](../dist-workspace.toml) for the current targets.

Verify which product you installed:

```sh
bitrouter --version
bitrouter build-info
bitrouter serve --help
```

Some older packages expose `bitrouter` as a compatibility alias for `bro`.
A binary that reports that alias, or lacks `build-info`, is not the standalone
service described by these guides. Do not assume a release contains installers
just because a tag exists. If service assets are absent, build from source.

## Build from source

From a checkout of the revision you intend to run, with its required Rust
toolchain installed:

```sh
cargo install --locked --path apps/bitrouter
```

This does not require building the Labs website. For the optional local harness:

```sh
cargo install --locked --path apps/bro
```

## Updates

Use `bitrouter update --check` to inspect release availability. Package-managed
installations delegate updates to their owning package manager. Updating the
binary does not replace an already running process: restart it through its
owning service manager, or use `bitrouter restart` for a detached local daemon.

Read [installation receipts and update behavior](../skills/bitrouter/references/updating.md)
before replacing an installation. Continue with the [Quickstart](quickstart.md).
