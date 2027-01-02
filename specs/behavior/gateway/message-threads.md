# Message threads

Anthropic's [message threads](https://platform.claude.com/docs/en/build-with-claude/message-threads)
beta keeps a conversation at the provider for a short time. A client starts a
thread with its full conversation, and each later request carries only the new
messages and the id of the previous response. The gateway relays threads between
a Messages client and a Messages provider that keeps them. It does not store
conversations or provide threads for other providers.

## Enabling threads

Threads are off unless the operator sets `providers.<id>.message_threads: true`
for a provider whose Messages endpoint keeps them. Many Messages endpoints do
not, and one that ignores `thread` would answer a continued thread from its last
message alone.

A request with any `thread` other than null is refused before dispatch when:

- the first candidate for its model does not keep threads, or for a continued
  thread, no candidate does;
- its named router is bound to a policy, which may select another model for the
  next turn;
- the gateway would add router tools, whose turns the client does not see;
- it belongs to a tenant.

Nothing is sent upstream or charged. The reply is HTTP 400, also for
`stream: true`, with Anthropic's public error:

```json
{"error": {"type": "invalid_request_error", "message": "…", "details": {"error_code": "thread_unsupported_request"}}}
```

`details.unsupported` is absent, because changing another field would not help.
The tool runners of the official SDKs recognize the code and send the full
conversation without `thread`. Input counting and the
[named Executions contract](../../protocol/executions/README.md) refuse `thread`
with their own errors for unsupported members.

## Starting a thread

`{"type": "create"}` carries the full conversation, so it routes and falls back
as usual. A fallback candidate that does not keep threads receives the request
without `thread`, and its response cannot be continued.

The response `id`, and the one in `message_start`, is a gateway id. It holds the
provider's message id and the target that issued it, sealed with the gateway's
[continuation key](../../../apps/bitrouter/src/paths.rs) for the caller and the
model selector. Threads therefore survive a gateway restart, and the gateway
stores nothing for them. `x-bitrouter-request-id` still names the request.

## Continuing a thread

`{"type": "continue", "previous_message_id": "<id>"}` is sent only to the
target that issued the id: the same provider, account, endpoint and model. The
provider receives its own message id, and its error text names the gateway id.

The gateway adds no system prompt to a continued request, whether from a named
router or for a Claude subscription. The provider already holds the one sent at
the start and accepts no other. Request checks see only the new messages. The
earlier ones passed the same router's checks, because an id is valid only for
the selector it was issued to.

The gateway answers HTTP 404 with type `not_found_error` and
`details.error_code: "thread_not_found"` when:

- the id is not one of its own, or belongs to another caller or selector;
- the target that issued the id is no longer a candidate;
- the provider reports `thread_not_found`, for example after the thread expired;
- the provider fails in a way that would normally fall back, such as HTTP 429 or
  5xx, and the model has another candidate.

Clients answer this code by starting a new thread with the full conversation,
which can then fall back. With a single candidate the provider's own failure is
returned. Other thread errors of the provider, such as
`thread_already_continued` and `thread_fingerprint_mismatch`, keep their status
and `error_code`.

Verification: [official SDK clients](message-threads.test.ts) against a scripted
provider, and [id and routing rules](../../../apps/bitrouter/src/gateway/pipeline/tests_threads.rs).
