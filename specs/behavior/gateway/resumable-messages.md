# Resumable Messages

Anthropic's [Resumable Messages](https://platform.claude.com/docs/en/build-with-claude/resumption)
beta lets a client continue a turn that paused at `max_tokens`, `pause_turn` or
a server timeout. The paused response carries a token, and a request that sends
it back continues the turn. The gateway passes the exchange through between a
Messages client and a Messages upstream. It does not resume a turn itself,
store or interpret tokens, or provide tokens for other providers.

## Fields

The request members `resumption` and `server_timeout_minutes` and the client's
`anthropic-beta` header reach a Messages upstream unchanged. Each tool and
`output_config` keep the member order the client sent, because Anthropic
compares it between the paused and the resuming request.

`stop_details.resumption` follows the
[native stop fields](protocol-codecs.md). A complete response also keeps
`incomplete_content`. A stream keeps:

- `replayed` on text, thinking, signature and citation deltas. Thinking is
  buffered until its block ends, and each run of deltas keeps its own value.
- `incomplete: true` on the stop of a text or thinking block. An incomplete
  thinking block has no signature. It is relayed because a client leaves a
  block so marked out of `content`.

A `tool_use` or `server_tool_use` block that is incomplete is not relayed, and
never becomes an executable call. The resuming response replays it from its
start, and a complete call's input has no `replayed` value. Other client
protocols receive neither marks nor tokens.

Verification: [codec round trips](../../../crates/bitrouter-ai/tests/messages_resumption.rs).

## Routing a token

Only the model and provider account that issued a token accept it. A request
without one, including one that only enables resumption, routes and falls back
as usual. For a request whose `resumption.token` is not null:

1. A named router bound to a policy is refused with HTTP 400, since the policy
   may select another model.
2. After route hooks have run, every candidate must be one model at one
   provider, and at least one must speak Messages. Otherwise the request is
   refused with HTTP 400 before dispatch.
3. Exactly one target is dispatched, as for a
   [provider file reference](file-inputs.md#provider-file-references). An
   upstream failure is returned without fallback, so the client can retry with
   the same token. An upstream HTTP 400 keeps its `error.details.error_code`,
   such as `resumption_request_changed`.
4. For a provider with several accounts, `failover` uses the first declared
   account and `balance` is refused with HTTP 400. If the paused request fell
   back to another account, Anthropic rejects the token.

When the gateway's router tools extend the conversation of a resumed turn, the
token is sent only on the first upstream turn.

`POST /v1/messages/count_tokens` accepts `resumption`.

Verification: [pinned dispatch and refusals](../../../apps/bitrouter/src/gateway/pipeline/tests_resumption.rs),
[account strategies](../../../apps/bitrouter/src/config/routing_table.rs), and router tool turns
[complete](../../../apps/bitrouter/src/gateway/pipeline/server_tools/loop_controller.rs) and
[streamed](../../../apps/bitrouter/src/gateway/pipeline/server_tools/stream.rs).

## Turns that cannot be resumed

A resuming request must repeat the paused response's complete blocks exactly.
Anthropic can therefore refuse the token when the gateway changed them:

- Native web search, whose calls and results are relayed as citations, and MCP
  connector blocks in streams.
- Streamed block types this codec does not model, such as `redacted_thinking`.
- A turn that paused after the gateway ran a router tool, whose intermediate
  turns the client does not hold.

A Responses or Chat Completions client cannot resume. `POST /v1/executions`
does not admit `resumption`.
