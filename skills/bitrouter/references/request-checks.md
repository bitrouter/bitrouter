# Compiled request-check extensions

Beta extensions are Rust code linked into a custom host and registered at startup.
The official `bitrouter` binary has no custom request-check registrations.
Configuration selects compiled callbacks; it cannot install extension code.

Register each callback through
`bitrouter::gateway::extensions::registry::ExtensionApi::request_check(id, revision, callback)`.
The foreground host calls `bitrouter::host::serve_with_extensions`.
Custom hosts that previously selected the `guardrails` feature must remove it
and supply their own callbacks. The bundled regex matcher has been retired.
The gateway continues to reject `plugins.bitrouter-guardrails`.

The shared entry runs inference, the local management socket and optional remote
control with the same configuration baseline, reload and shutdown as
`bitrouter serve`. Use `assemble::build_app_with_extensions` only when owning a separate
embedding lifecycle.
On Unix, the host keeps a small `.sock.lock` file beside its control socket to
serialize endpoint ownership. The OS lock releases when the host exits; the file
alone does not mean a daemon is running. Socket, owned PID and locator cleanup
still occurs on graceful exit and partial startup failure.

## Configure an already registered implementation

```yaml
checkers:
  company-input:
    native:
      revision: company-rules-v1
```

Register that exact id and revision in the custom host. Add this under the
intended `routers.<id>` without replacing its selection:

```yaml
checks:
  request:
    - checker: company-input
      timeout_ms: 500
      max_input_bytes: 262144
```

Restart the same custom executable after editing bindings. The official
`bitrouter restart` command launches the official binary without custom
registrations. Use the custom invocation or service manager to restart.
Explicitly target its configuration or socket for status and stop commands.
Select `model: bitrouter/<id>` to apply that router's checks. Direct model
requests do not inherit them. Run `bitrouter config validate` before starting.
Activation additionally checks compiled registrations.
The default gateway rejects Native declarations without corresponding registrations.
Missing or mismatched configured registrations fail activation even when unbound.
Valid unconfigured registrations remain inactive with a sorted startup diagnostic;
they create no execution state. Duplicate/invalid
registration invalidates the collection even when an extension ignores its error.

There is no checker probe, inventory or receipt query. Startup diagnostics and
bounded native-invocation tracing do not include request content or matched
text. Deny, timeout, invalid results and oversized input prevent model dispatch.
An allow result does not mean upstream generation or delivery succeeded.

## Coverage and limits

A callback receives bounded text fragments and coverage details at router
entry. It can allow a request or deny it with a short reason code.
Rebuild the host when linked code changes. Give changed callbacks and rules
a new revision and update the corresponding checker declaration on restart.

Media bytes, generated output, later tool turns, nested calls and harness activity
outside the router entry are not inspected. Revision and binding digests are
identifiers, not attestations. Callbacks are trusted process code. A deadline
stops waiting, but cannot kill a started synchronous callback; its concurrency
slot stays held until it ends. Extensions may call external services internally,
but BitRouter does not supply a remote extension protocol.

## Callback and global-hook ownership

Import callback, fragment and coverage types from
`bitrouter::gateway::extensions::request_check`. They belong to the gateway
application; AI contains shared wire DTOs and the SDK contains HTTP clients.

The public host API exposes input request-check registration. Global pipeline
and stream/output hooks are private application implementation details, so a
custom host cannot install them through the published registration API.
