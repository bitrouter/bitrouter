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

## Docker

The [BitRouter package](https://github.com/bitrouter/bitrouter/pkgs/container/bitrouter)
contains the full Linux service for AMD64 and ARM64. Use the exact release tag
including its leading `v`. Only the latest stable release updates `latest`.

```sh
image="ghcr.io/bitrouter/bitrouter:${TAG:?Set TAG to a published image tag}"
docker pull "$image"
docker run --rm "$image" build-info
```

The image runs `bitrouter serve` as UID 65532. Mount a writable configuration
directory containing `bitrouter.yaml` at `/home/nonroot/.bitrouter`. For host
access, set `server.listen` to `0.0.0.0:4356` inside the container and publish
the port on host loopback. Configure client authentication before sharing
access with other machines or containers.

```sh
docker run --rm -p 127.0.0.1:4356:4356 \
  -v "$PWD/config:/home/nonroot/.bitrouter" "$image"
```

To upgrade, pull the new image and recreate the container with the same mount.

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
