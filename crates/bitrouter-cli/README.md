# Composable gateway API commands

`bitrouter-cli` supplies a native API command tree and its complete execution
path to Rust CLI hosts. It is not an executable, gateway or agent harness.
The `bitrouter` executable uses the shared generation definitions and executor
for `responses create`, `messages create` and `chat completions create`.
Existing `bro` commands remain unchanged. The standalone OSS executable does
not ship Cloud sign-in, a raw Cloud API client or account-management commands.
Future hosts can compose this library
without copying request construction, SSE rendering or errors. Hosts may mount
individual `GenerationCommand` / `ChatCommand` definitions when the complete
`ApiCommand` tree would collide with an existing host-owned command.

## Compose a host

```rust,no_run
use bitrouter_cli::command::ApiCommand;
use bitrouter_cli::target::TargetArgs;
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "my-client")]
struct Cli {
    #[command(flatten)]
    target: TargetArgs,
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    #[command(flatten)]
    Api(ApiCommand),
    // Add unrelated host-owned commands here.
}

async fn execute(cli: Cli) -> Result<(), bitrouter_cli::error::Error> {
    // This host chooses its default target and bearer. The library never reads
    // the process environment, a credential file, gateway config or a context.
    let client = cli.target.client(Some("http://127.0.0.1:4356"), None)?;
    match cli.command {
        Commands::Api(command) => command.execute(
            &client, &mut std::io::stdin().lock(), &mut std::io::stdout().lock()
        ).await,
    }
}
```

The host owns Clap's root/name, argv, runtime, environment and exit status. The
library returns errors rather than exiting. Call `Error::write_json` with a
host-owned diagnostic writer for shared safe JSON errors. Programmatic callers
can inspect `Error::Gateway` and its original SDK error, including HTTP status
and native service failure metadata; the default diagnostic excludes private
service bodies, credentials and URLs.

`TargetArgs::client` selects explicit `--endpoint` / `--api-key` over injected
defaults. There is no built-in default endpoint. `--anonymous` explicitly
suppresses the injected bearer and conflicts with `--api-key`. Empty explicit
values fail validation, not fallback. A host may instead construct an SDK
`GatewayClient::with_options` and call `ApiCommand::execute` directly to choose
timeouts, limits, proxy or HTTP version policy.

The independent [consumer fixture](tests/consumer/Cargo.toml) owns a different
root and an extra `fixture-info` command. It explicitly adopts
`BITROUTER_ENDPOINT` and `BITROUTER_API_KEY` as injected defaults, with no
endpoint fallback. These variables are the fixture's host policy, not library
global state. Its manifest depends only on this crate, Clap and Tokio.
The local crate dependency is path-only; the fixture's separate committed
lockfile pins its resolved version and is refreshed when preparing a release.

```sh
cargo run --locked --manifest-path crates/bitrouter-cli/tests/consumer/Cargo.toml \
  --target-dir target -- --help
target/debug/consumer-fixture fixture-info

# Against an independently running gateway; no daemon is started by the client.
target/debug/consumer-fixture --endpoint http://127.0.0.1:4356 \
  responses create --model configured-route --input Hello --max-tokens 128
target/debug/consumer-fixture --endpoint http://127.0.0.1:4356 \
  messages create --model configured-route --input Hello --max-tokens 128
target/debug/consumer-fixture --endpoint http://127.0.0.1:4356 \
  chat completions create --model configured-route --input Hello --stream

printf '%s\n' '{"model":"configured-route","input":"Hello","stream":true}' |
  target/debug/consumer-fixture --endpoint http://127.0.0.1:4356 \
    responses create --body -
target/debug/consumer-fixture --endpoint http://127.0.0.1:4356 models list
```

These are fixture commands, not newly shipped `bro` commands. There is no
Cloud CLI product or stub here.

The actual `bitrouter` generation commands accept the same `--endpoint`,
`--api-key` and `--anonymous` target flags. Its endpoint defaults to
`BITROUTER_ENDPOINT`, then `http://127.0.0.1:4356`; its bearer defaults to
`BITROUTER_API_KEY`. Explicit flags take precedence. They require no local
gateway config, saved account credential or daemon, and never use the account
store as a bearer fallback. A hosted API key is acquired outside the OSS
executable, such as through Console API keys, and supplied to the client.

## Input and output

- `responses create`, `messages create`, `chat completions create` use their
  corresponding public `bitrouter-ai` DTOs and `bitrouter-sdk` reply methods.
- `--body FILE` or `--body -` accepts one complete native JSON object, bounded
  at 16 MiB. Standard input is otherwise never read. Unknown extension fields
  and optional-value distinctions follow the existing public DTO contracts;
  bodies are not byte-for-byte raw HTTP payloads.
- `--body` conflicts with every request-building flag, including `--stream`.
  Set `stream` in a supplied body. There is no implicit JSON merge.
- Without a body, `--model` and `--input` are required. `--system`,
  `--temperature`, `--max-tokens` and `--stream` build a simple native request.
  Messages requires an explicit token limit. The limit maps to
  `max_output_tokens`, `max_tokens`, or `max_completion_tokens`, respectively.
  Use a complete body for tools, multimodal data or multi-turn conversations.
- Non-streaming output defaults to one native JSON response and newline.
  Streaming defaults to JSONL: `{"type":"event","event":…,"id":…,"data":…}`
  followed by `{"type":"end","end":…}`. Usage-only chunks, extensions, tool
  calls and native terminal payloads remain visible. JSONL is not SSE.
- `--output json` requires a non-streaming request. `--output jsonl` and
  `--output raw` require streaming. Raw emits only UTF-8 text deltas with no
  added newline; it is not a raw HTTP/SSE byte pipe and omits tool calls,
  reasoning, usage and terminal metadata. Consumers needing those use JSONL.
  Raw Chat output requires one choice (`n > 1` is rejected before dispatch,
  and an unexpected nonzero choice index fails during consumption).
  Partial text can precede a failure, so always check the host's exit status.
- The SDK owns SSE bounds, decoding and explicit protocol ends: Chat `[DONE]`,
  Messages `message_stop`, Responses `response.completed/incomplete/failed`.
  EOF alone is never success. Responses failed/incomplete ends are printed
  and returned as errors; non-completed JSON Responses statuses also fail.
  Chat finish/Message stop reasons are retained without reclassifying native
  token-limit or tool-use stops as application-level completion.
- Output is flushed per response/event. I/O errors stop consumption without
  replay. Input and output use caller-supplied synchronous `Read`/`Write`;
  hosts choose their own blocking-I/O integration and buffering.

No inference routing, provider fallback, tool execution, agent scheduling,
daemon discovery/start, local execution fallback, Cloud authentication,
namespace, scope or billing is implemented. Redirects, automatic retries and
SSE reconnects remain disabled by the SDK. A failed call may already have
executed; do not automatically replay it.

Generic raw HTTP commands are intentionally absent: this slice uses existing
SDK transport instead of building a second transport in a CLI layer.

See the [owning behavior contract](../../specs/behavior/gateway/native-cli.md).

## Verify

```sh
cargo test -p bitrouter-cli --all-features
cargo test -p bitrouter-cli --no-default-features
cargo clippy -p bitrouter-cli --all-features --all-targets -- -D warnings
cargo test --locked --manifest-path crates/bitrouter-cli/tests/consumer/Cargo.toml \
  --target-dir target
```

The executable's [native CLI process tests](../../apps/bitrouter/tests/native_cli.rs)
verify all three executable generation command families without local service/account state
and reject removed Cloud commands without touching credentials;
library composition is covered by [commands.rs](tests/commands.rs).
