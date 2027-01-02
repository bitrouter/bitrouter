# Diagnose

Real diagnostic flow against the v1 binary. There is no `bro doctor` — diagnostics are composed from `status`, `route`, `models`, `providers list`, and the log file.

> **Work one hypothesis at a time.** After each change, re-run `bitrouter status` and the command that originally failed. Don't try the next fix until you've confirmed the current one didn't resolve it — shotgunning multiple changes makes it impossible to attribute the eventual success and often introduces new failures.

## First six checks

```bash
bitrouter --version                         # 1. gateway installed?
bitrouter status                              # 2. daemon running?
bitrouter providers list                      # 3. providers configured + active?
bitrouter providers check <id>                # 3b. endpoint answers its model list?
bitrouter models                              # 4. routing table populated?
bitrouter route openai/gpt-4o                 # 5. one specific model resolves?
tail -n 80 ~/.bitrouter/bitrouter.log         # 6. recent daemon output
```

`bitrouter status` reports `running: false` (exit 0) when no daemon answers the
control socket. With `--human`, it prints `bitrouter is stopped`. Look at the log next.

## Symptom: gateway still reports the previous version

Use `bitrouter build-info` to identify the executable on disk and
`bitrouter status` to inspect the running daemon. After updating, run
`bitrouter restart` to close admission, drain active requests and start the
replacement. Use the owning service manager for a foreground or shared
deployment. After `bro update`, start a new BRO invocation.

## Symptom: saved settings do not match runtime

Read `bitrouter status` → `config_state`. `reload_required` means a supported saved
change has not been applied; `restart_required` means startup-owned components
must be rebuilt. All reload entrypoints reject restart-only changes before
application. `mixed` means a prior reload partially changed the runtime; inspect
`mixed_state_history` and `last_reload` participants. `unknown`, invalid/missing saved input, or absent
fields from an older daemon must not be interpreted as synchronized.

The local runtime locator preserves the actual control endpoint after saved
socket edits or YAML damage. Use an explicit `--socket` when inspecting an
older daemon without this capability. Do not infer activation from `init` or
`policy init`: their `saved_only` result confirms file publication.

Creating YAML after a daemon started in zero-config mode requires restart:
`restart_required_fields` includes `configuration_source`. Reload keeps the
original source and refuses to silently ignore the new file.

## Symptom: "command not found" after install

```bash
command -v bitrouter
echo $PATH
ls "$HOME/.cargo/bin/bitrouter" 2>/dev/null
```

The shell installer drops the binary in `$CARGO_HOME/bin` (default `~/.cargo/bin`). Add to PATH:

```bash
echo 'export PATH="$HOME/.cargo/bin:$PATH"' >> ~/.zshrc
exec $SHELL -l
```

For Homebrew, check `brew doctor`. For npm, check the global prefix with
`npm prefix -g` and verify its executable directory is on PATH.

## Symptom: shell installer fails with SSL error

`curl: (60) SSL certificate problem` means your system trust store is out of date. Update root certificates. To install BRO and the core together, use `brew install bitrouter/tap/bitrouter-bro` or `npm install -g bitrouter-bro`.

## Symptom: brew can't find the formula

`brew install bitrouter/tap/bitrouter-bro` should auto-tap. If it doesn't:

```bash
brew tap bitrouter/tap
brew install bitrouter-bro
```

## Uninstall

| Installed via | Remove with |
|---|---|
| Shell installer | `rm "$(command -v bitrouter)"` |
| Homebrew | `brew uninstall bitrouter-bro` removes BRO. Remove the separately installed core with `brew uninstall bitrouter` if unused. |
| npm | `npm uninstall -g bitrouter-bro` removes both commands installed by the BRO package. |

State under `~/.bitrouter/` survives uninstall — `rm -rf ~/.bitrouter` for a clean slate.

## Symptom: daemon won't start

```bash
bitrouter start
# error: bitrouter is already running (pid 12345); use `restart` or `stop` first
```

A live daemon already holds the socket. Either `bitrouter restart` or `bitrouter stop && bitrouter start`. The `start` path automatically cleans up stale pid files when no process matches.

If the daemon exits while `bitrouter start` waits for readiness (up to 15 seconds),
the command prints the failure log tail to stderr. Common causes:

- **Port collision.** `lsof -i :4356` to see what's bound. Edit `server.listen` to a free port, restart.
- **Config parse error.** The log tail shows the YAML line; fix and retry.
- **Database ownership or recovery.** Check for another live writer and retain
  the database together with its `-wal` and `-shm` files. Stop competing writers
  cleanly and inspect the startup error. Do not delete the WAL to clear a lock;
  it can contain committed data needed for recovery.

## Symptom: "connection refused" from a client

```bash
curl -v http://localhost:4356/health      # daemon health
curl -v http://localhost:4356/v1/models   # routing table over HTTP
```

If `bitrouter status` says running but curl fails:

- **Wrong port.** Old skill versions said 8787 — the real default is **4356**.
- **`0.0.0.0` vs `127.0.0.1`.** `bitrouter init` writes `127.0.0.1:4356` for safety. Code default for `ServerConfig` is `0.0.0.0:4356`. Both serve localhost clients — but if the client is in a container/VM hitting the host, you need `0.0.0.0`.
- **Firewall.** Check the rule for the intended client and port. Prefer an
  existing private tunnel or a scoped rule when connecting from another host.

## Symptom: provider errors at request time

```bash
bitrouter providers list                  # ACTIVE column
bitrouter route openai/gpt-4o             # does the chain resolve?
```

If `ACTIVE` is `no` for a registry provider, its env var wasn't set when the daemon started — or its OAuth token is missing (`github-copilot`). Two fixes:

```bash
# A) re-export and hot-reload (no restart needed)
export OPENAI_API_KEY=sk-...
bitrouter reload

# B) for github-copilot, run the device flow
bitrouter providers login github-copilot
bitrouter reload
```

If the upstream itself is the problem, test it directly:

```bash
curl https://api.openai.com/v1/models \
  -H "Authorization: Bearer $OPENAI_API_KEY"
```

## Symptom: "model not found"

```bash
bitrouter models                          # what's actually routable
bitrouter models --provider openai        # filter
bitrouter route <exact model id>          # resolution + chain
```

Canonical model identifiers are slash-form ids such as **`openai/gpt-4o`**. A colon-form id such as **`openrouter:openai/gpt-4o`** is a deliberate provider pin: it routes directly through the named provider when that provider is active. Subscription providers are explicit-route-only, so `bitrouter models` lists their usable selector in this pinned form instead of advertising a bare canonical selector that would not opt into the subscription. The exact selector strings come from the live routing table or your config — `bitrouter models` is authoritative, and each displayed selector can be passed unchanged to `bitrouter route`. A registry alias (an earlier name, such as `anthropic/claude-sonnet-4.5` for `anthropic/claude-sonnet-4-5`) also resolves but is not listed.

**Bare Anthropic ids** (`claude-sonnet-4-6`, sent by Claude Code and by anything speaking the Anthropic shape) resolve through the routing table's fallback chain rather than by exact match. `bitrouter route claude-sonnet-4-6` shows what they land on; if that is not what you want, alias the id explicitly under `models:` in `bitrouter.yaml`.

## Symptom: env var change didn't propagate

```bash
export OPENAI_API_KEY=sk-new-...
bitrouter reload          # re-pushes provider env vars into daemon
```

`reload` snapshots every env-var-credentialed provider's value from your shell and hands them to the daemon. SIGHUP reloads daemon-side config, but it cannot forward newly exported shell variables. If `bitrouter reload` does not pick up the new value, restart: `bitrouter restart`.

## Symptom: MCP / ACP not working

```bash
bitrouter mcp check                 # MCP server liveness, latency, capabilities, tools
bro acp list                  # inspect the bundled adapter catalog
```

`mcp check` shows per-server transport, latency, advertised tools, or the error
inline. `bro acp list` identifies bundled adapters and their routing support.
Check that the selected adapter's launcher is on PATH (`npx`, `uvx`, etc.).
Explicit stdio commands use BRO's `acp serve --direct --config agents.yaml`
configuration, separately from the gateway's `bitrouter.yaml`.

## Symptom: degraded latency

```bash
time curl -sS http://localhost:4356/health
time curl -sS http://localhost:4356/v1/chat/completions \
  -H "Content-Type: application/json" \
  -d '{"model":"openai/gpt-4o-mini","messages":[{"role":"user","content":"hi"}],"max_tokens":5}'
```

Compare to a direct upstream call. If `/health` is fast but completions are slow, the upstream is the bottleneck — pick a different provider for the same model via routing or by adjusting account_strategy.

## Where everything lives

```
~/.bitrouter/
├── bitrouter.yaml         # if you ran `bitrouter init`
├── bitrouter.db           # sqlite, virtual keys + metering
├── bitrouter.sock         # daemon control socket
├── bitrouter.pid          # daemon pid (best-effort, cleaned on graceful exit)
└── bitrouter.log          # stdout+stderr of the detached daemon
```

Per-provider credentials live in `oauth-tokens.json`; existing hosted account
credentials live alongside them in `account-credentials.json` (refresh writes
use mode 0600 on Unix). Both use `$XDG_DATA_HOME/bitrouter/` when nonempty;
otherwise Windows uses `%LOCALAPPDATA%\bitrouter\data\` when available, then
the fallback is `$HOME/.local/share/bitrouter/`. On macOS the fallback is also
`~/.local/share/bitrouter/`, not `~/Library/Application Support/bitrouter/`.
These files are separate from `~/.bitrouter/` runtime/configuration state.

If the retired `bitrouter` upstream is missing, remove any old provider pin.
Configure another upstream and check `bitrouter providers list`. A client key
or existing account file cannot activate the retired provider. Keep the
account file intact if you use account-attributed telemetry.

Direct `responses create`, `messages create` and `chat completions create`
commands do not read either credential file. Diagnose them with their
`--endpoint`/`--api-key` or `BITROUTER_ENDPOINT`/`BITROUTER_API_KEY`, not local
daemon status, YAML or account login. A failed target is not retried locally.

## Clean reset

```bash
bitrouter stop || true
rm -rf ~/.bitrouter
# reinstall is not required — state was the only thing wiped
bitrouter start
```

## A key gets 403: its access policy is not loaded

The key was signed with `--policy ID`, but no loaded policy has that `id`. Set
`access_policy.dir` in `bitrouter.yaml` to the directory that holds `ID.yaml`,
then restart. If the directory is already configured, add the file and run
`bitrouter reload`. To remove the restriction, sign a new key without a policy.

## Startup rejects `plugins`

`plugins` was replaced by typed sections. Move the blocks:

```yaml
telemetry:
  first_party: { enabled: true }   # was plugins.bitrouter-telemetry.telemetry
  # otel: { endpoint: ... }        # was plugins.bitrouter-telemetry.otel
access_policy:
  dir: ./policies                  # was plugins.bitrouter-policy.policy_dir
```

Keep only one of an enabled `first_party` and `otel`. A relative `dir` is
resolved from the configuration directory.

## Optional receipt latency measurement

A local tenancy profile can opt into `telemetry.receipt_latency`
with `enabled: true` and an optional exact `correlation_id` (at most 128 bytes).
Use an explicit `telemetry.otel` block with metrics enabled and a compiled `otel-http`
or `otel-grpc` transport. This private measurement path uses the existing OTLP
provider and final flush; it adds no authority or request header. Disabled is the
default. Explicit enabled measurement fails startup if unavailable, and fails the
local shutdown result if producer classification or cached SDK export shutdown
is unclean. Ordinary telemetry remains best-effort.

Collect the actual OTLP histograms after producer drain. `observe status` does
not report p99 or prove receipt/export completeness. Receipt durations are first
terminal queue to actual Durable publication, including retries; SQL COMMIT is
also measured separately. A final downstream DONE remains a distinct acknowledgement.
Use the same cohort and process for the final cumulative histogram. Verify that the collector accepted the final export and reconcile the sample count against durable receipts. Report the p99 bucket’s upper edge. A missing final export leaves the measurement inconclusive.

## Observability snapshot

```bash
bitrouter observe status            # OTel exporter wired? endpoint? cardinality?
bitrouter observe status --json     # machine-readable
```

`compiled: no` means the binary was built without the OTel feature — install from a release build, not a custom `cargo install --no-default-features` invocation.

## Router request checks

There is no checker probe, `bro checks` command or request-check receipt API.
Run `bitrouter config validate` for static declarations, then inspect custom-host
startup errors for missing/mismatched registrations or revisions. Native
invocations emit bounded content-free tracing with checker id, revision, elapsed
time and fixed outcome/failure class. Do not infer non-execution from missing
telemetry.

Checker declarations and router check-binding edits require restart. Timeout,
invalid results and oversized input fail closed before model dispatch. The
initial checker covers entry-request text, including router defaults and existing
tool text; it does not inspect file bytes, generated output or later tools inside
a harness. Provider cost/usage history under `bitrouter requests` does not prove that a
particular check ran.
