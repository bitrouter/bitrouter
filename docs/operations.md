# Operations and troubleshooting

Provider keys and gateway databases belong on the service host. Remote clients
need a reachable authenticated gateway and an authorized client credential.

## Inference concurrency

The gateway applies no default count limit to active executions, HTTP requests,
connections or WebSocket sessions. Storage, upload and session byte budgets still
apply. To bound execution at startup set `tenancy.capacity.execution.instance_active`
and optionally `tenant_active`. A managed configuration requires the
`limits.active_executions` key. Use `null` for no extra limit, a positive integer
for a finite limit, or zero to disable execution. Upgrade the gateway before
sending null to older installations. Explicit host limits still apply.

## Lifecycle

```sh
bitrouter serve
```

`serve` stays in the foreground. Alternatively, `bitrouter start` launches a
detached local daemon. Do not run both on the same configuration/listener.

```sh
bitrouter status
bitrouter stop
```

For a service-manager-owned process, use that manager for lifecycle operations.
`bitrouter restart` drains a detached local daemon before replacing its process.

## Configuration activation

`init` and policy initialization report saved configuration, not live activation.
Inspect `bitrouter status` and its `config_state`:

- `reload_required`: apply a supported reloadable change.
- `restart_required`: restart to rebuild startup-owned components.
- `mixed` or `unknown`: inspect the reported evidence; do not assume synchronization.

`bitrouter reload` applies supported local file changes and forwards provider
environment variables from the calling shell. A remote-context reload instead
uses server-owned files without forwarding client environment variables.
Restart-only changes are rejected by reload. Creating a configuration after a
zero-config startup requires restart.

## Diagnose one failure at a time

```sh
bitrouter build-info
bitrouter status
bitrouter providers list
bitrouter models
bitrouter requests --limit 10
```

Check the original failing operation after each fix. A stopped status can exit
successfully, and a configured provider is not proof of upstream connectivity.
Use `bitrouter providers check` with an explicit provider to test model discovery.
Use `bitrouter route` with a selector to inspect resolution without inference.

`requests` shows recorded usage and estimates; missing price evidence is not
zero cost. See the [command reference](../skills/bitrouter/references/cli.md)
and [diagnostic reference](../skills/bitrouter/references/diagnose.md)
for output details and symptoms.

### Check a Messages cache charge

The gateway uses the provider's reported cache writes, including entries
created by tools. For example, if the provider reports 248 writes split into
148 five-minute and 100 one-hour tokens, the estimate uses those two counts
once each. A provider that reports only the total keeps the default write rate.

For custom routes, set both write rates in [model pricing](../skills/bitrouter/references/metering.md#configure-prices).
With `require_known_pricing` enabled, a Messages route needs both rates
before the gateway can send a request.
If the provider reports one-hour writes and that rate is missing, the request
counts toward `unpriced` in the spend summary. A contradictory split cannot
produce a valid estimate.

## Safe deployment

The Quickstart intentionally uses an unauthenticated loopback listener. Before
making a service reachable from another machine, configure an explicit
authentication/access policy and suitable transport protection.

Do not publish the local control socket, provider keys or database. Administrative
Control access and inference client access are separate authorities. Use
[the operator reference](../skills/bitrouter/references/remote-administration.md)
for supported authenticated administration rather than guessing credential scopes.

## Limit what a key can use

An access policy restricts the models, tools, spend or request rate of a virtual
key. It is separate from the routing policy that selects models. Policies apply
only to requests made with a key, so keep `server.skip_auth: false`.

1. Create a policy file. From the directory that holds `bitrouter.yaml`:

   ```sh
   bitrouter access-policy create team-a --dir ./policies
   ```

2. Edit `policies/team-a.yaml`. Every limit is optional:

   ```yaml
   id: team-a
   allowed_models: [openai/gpt-5.5]
   denied_models: []
   allowed_tools: [search]
   max_spend_micro_usd: 50000000   # 50 USD per calendar month
   max_requests_per_minute: 60
   expires_at: 2027-06-30T00:00:00Z
   ```

   `denied_models` overrides `allowed_models`. Omitting a list leaves that
   dimension unrestricted. Unknown fields are errors.

   A `denied_models` entry blocks every configured name that reaches the model:

   - `openai/gpt-5.5` blocks the model at every provider, including
     `openai:openai/gpt-5.5`, the provider's own ID for it and names under `models`.
   - `openai:openai/gpt-5.5` blocks the model at that provider. It also blocks
     `openai/gpt-5.5` if that name could route there. Clients can still pin
     another provider.

   An `allowed_models` entry matches only the name the client sends and its
   [registry aliases](routing.md#select-a-model), so list each form you permit.
   Both lists check a named router by its own name, such as `bitrouter/auto`, not
   by the model it selects. If a provider accepts IDs that are not in your
   configuration or the catalog, use `allowed_models`: a denylist cannot
   recognize them.

3. Point `bitrouter.yaml` at the directory and restart the gateway:

   ```yaml
   access_policy:
     dir: ./policies
   ```

   A relative path is resolved from the configuration directory. The directory
   must exist.

4. Sign a key with the policy:

   ```sh
   bitrouter key sign --user alice --policy team-a
   ```

   If `database.url` is not the default, pass the same URL with `--db`.

The gateway refuses a request outside the policy with 403. It also refuses every
request from a key whose policy is not loaded. After editing policy files, run
`bitrouter reload`. Changing `access_policy.dir` needs a restart.

## Export telemetry

Telemetry is off by default. To export traces and metrics to your own
OpenTelemetry collector, add:

```yaml
telemetry:
  otel:
    endpoint: http://localhost:4318
```

To share traces with the BitRouter project instead, set
`telemetry.first_party.enabled: true`. Its `level` is `metadata` by default;
`full` also sends request and response content. Choose one destination: startup
fails if both are enabled. Telemetry changes need a restart. The
[configuration schema](../dist/schema/bitrouter.config.schema.json) lists every
field. `OTEL_*` and `BITROUTER_TELEMETRY_*` environment variables still apply.

## Updates

Inspect availability with `bitrouter update --check`. Update using the owning
installation mechanism, then restart the process and compare installed build
information with the running version. Read
[installation and updates](installation.md#updates) before replacing binaries.
