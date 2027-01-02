# MCP servers in a request

`POST /v1/responses`, its [WebSocket mode](README.md#responses-websocket-mode)
and `POST /v1/messages` accept the MCP servers of
[OpenAI's remote MCP tool](https://developers.openai.com/api/docs/guides/tools-connectors-mcp)
and [Anthropic's MCP connector](https://platform.claude.com/docs/en/agents-and-tools/mcp-connector).
The gateway is the MCP client for every request, model and provider:

1. It lists the tools of each declared server.
2. It offers them to the model as ordinary function tools.
3. It runs the model's calls, returns the results to the model and repeats this
   until the model answers.
4. It reports the work in the items or blocks of the API that the client uses.

A model provider never receives a server URL, a credential or a native MCP
declaration. All upstream turns are one client request with one settlement, which
counts the tokens of every turn.

Chat Completions, [named Executions](../../protocol/executions/README.md) and
tenant routes do not accept MCP servers. A tenant request with one fails with
HTTP 400 before any provider or server is contacted.

## Declaring a server

**Responses.** A tool of type `mcp`:

| Field | Behavior |
| --- | --- |
| `server_label` | Required and unique in the request |
| `server_url` | Required. See [reachable servers](#reachable-servers) |
| `authorization` | Sent as `Authorization: Bearer …`. Not together with an `Authorization` header |
| `headers` | Sent with every request to the server |
| `server_description` | Put before the description of each of its tools |
| `allowed_tools` | A list of names, or a filter with `tool_names` and `read_only` |
| `require_approval` | `always` (default), `never`, or filters for `always` and `never` |

A tool that matches both filters of `require_approval`, or neither, needs an approval. `read_only`
compares with the server's `readOnlyHint`.

**Messages.** An entry in `mcp_servers` (`type: "url"`, `name`, `url`,
`authorization_token`) and exactly one tool of type `mcp_toolset` that names it:

| Field of `mcp_toolset` | Behavior |
| --- | --- |
| `default_config`, `configs` | `enabled` (default true) and `permission_policy`, for all tools and by tool name |
| `tools` | The pinned tools. The server is then not asked for its list |
| `cache_control` | Applies after the last tool of the server |

`permission_policy` is a [BitRouter extension](#approval-in-messages). The beta
header selects the format of the reply and is not forwarded:

| `anthropic-beta` | `mcp_tool_listing` blocks | Images in results |
| --- | --- | --- |
| None, or `mcp-client-2025-11-20` | No | As text |
| `mcp-client-2026-09-15` | Yes | As text |
| `mcp-client-2026-11-21` | Yes | Yes |

`mcp-client-2026-11-21` cannot be combined with another `mcp-client` beta. Any other
`mcp-client` beta, and the older `tool_configuration` format, is refused.

A request can declare up to 32 servers. `connector_id`, `tunnel_id`,
`defer_loading: true`, unknown fields and, with MCP servers, `background` and
`conversation` fail with HTTP 400. The gateway ignores no field silently.

## Reachable servers

- **Remote.** The URL must use HTTPS and resolve only to public addresses. The
  gateway checks the address that it connects to. Hosts in
  `server_tools.mcp_private_hosts` may also have private or loopback addresses
  and use plain HTTP.
- **Configured.** `bitrouter:<name>` names a server of the operator's top-level
  `mcp_servers`, including stdio servers. It uses the configured URL, headers,
  command and environment. A request cannot add credentials to it. Every caller
  who can use the gateway can use its configured servers, as on `/mcp/<name>`.

Each request has its own connections and, for stdio, its own process. They open
when they are first needed and close when the request ends. Requests share no
connection, session or credential, and redirects are not followed. Each server
message is limited to 4 MiB. A server that requires a `2026-07-28` lifecycle or an older one
is reached as `mcp.upstream_protocol` says.

An [access policy](../../../docs/operations.md) with `allowed_tools` checks a declared server by its
address, because clients choose the label. The entry is `bitrouter:<name>`, or the URL
without query and fragment. It permits all tools of the server.

## Tools

The model sees `mcp__<server>__<tool>`. A name that is longer than 64 characters, has
other characters than `A-Z a-z 0-9 _ -` or would be ambiguous gets a hash at its
end. The name depends only on the server and the tool, so history and tools agree
in every request. Descriptions and input schemas are those of the server. A
client tool with the name of an MCP tool fails with HTTP 400.

The list of a server comes from the first of these:

1. the pinned `tools` of a Messages toolset;
2. the latest `mcp_list_tools` item or `mcp_tool_listing` block for the server in
   the conversation;
3. the server. The reply then starts with the new listing.

With 1 and 2 the gateway contacts the server only for a call. `tool_choice` may
name an MCP tool, or a server if the request has no other tools.

## Calls

Calls of one turn run at the same time. The gateway sends each `tools/call` once
and never repeats it. If a request fails after a call was sent, its HTTP error has
`x-should-retry: false`, which stops the automatic retries of the official SDKs.

A failed call does not fail the request. The model and the client get the error,
and the model continues:

| Cause | `error` of an `mcp_call` | Messages |
| --- | --- | --- |
| The tool reports an error | `mcp_tool_execution_error` with its content | `is_error: true` with its content |
| The server answers with an HTTP error | `http_error` with the status | `is_error: true` with a text |
| Everything else, including a timeout, an unreachable server, a background task and a request for input | `mcp_protocol_error` | `is_error: true` with a text |

Responses results are text. Content without a text form, such as an image, is replaced
with a short note. The gateway declares no MCP extension and no client capability.

**Limits.** Opening a connection and listing tools have 30 seconds each, and a call
has 60 seconds. Turns with calls end after `server_tools.max_iterations` rounds
(default 10) or 10 minutes. Then Messages stops with `pause_turn`, and the client
continues by sending the reply back. Responses asks the model for an answer
without further calls. `max_tool_calls` has the same effect when it is reached.

**Calls of client tools.** If the model also calls a tool of the client, the reply
ends after this turn, so that the client can answer. Responses runs the MCP calls of the turn
first. Messages returns their `mcp_tool_use` blocks without results and runs them
at the start of the next request.

A server that cannot list its tools fails the request: HTTP 424 with the type
`external_connector_error` in Responses, HTTP 400 in Messages.

## Approval in Responses

A call that needs approval ends the response with an `mcp_approval_request` item
and the status `completed`. The client answers it with an `mcp_approval_response`:

```json
{"type": "mcp_approval_response", "approval_request_id": "mcpr_…", "approve": true}
```

The next response starts with the finished `mcp_call`, whose `approval_request_id`
names the request. After `approve: false` the model learns of the refusal and of
the optional `reason`.

## Approval in Messages

Anthropic's API has no approval. BitRouter adds it with the `permission_policy` that
Anthropic uses in Managed Agents. `always_allow` is the default:

```json
{"type": "mcp_toolset", "mcp_server_name": "docs",
 "default_config": {"permission_policy": {"type": "always_ask"}},
 "configs": {"search": {"permission_policy": {"type": "always_allow"}}}}
```

A call that needs approval is an `mcp_tool_use` block with
`evaluated_permission: "ask"`, and the reply stops with `tool_use`. The client sends
the reply back, followed by a `user` message with one confirmation for each such block:

```json
{"type": "mcp_tool_confirmation", "tool_use_id": "toolu_…", "result": "deny",
 "deny_message": "Not this folder"}
```

`result` is `allow` or `deny`, and `deny_message` is optional. The next reply starts
with the `mcp_tool_result` of each allowed call.

In both APIs, each request for approval needs an answer and each answer needs its
request, in the same conversation. Otherwise the request fails with HTTP 400 and
no tool runs. A call that was approved in an earlier turn and has no result never
runs later.

## Continuation

**Full history.** The client sends the earlier items or blocks back unchanged. This works with any
model and provider. For Messages, this includes thinking blocks.

**`previous_response_id`.** The gateway stores a response itself if the request has
an MCP server or MCP history, or continues such a response, unless `store` is
false. The id continues with any model and provider. As with OpenAI,
`instructions` and `tools`, and so the MCP servers with their credentials, apply to one
response and must be sent again. An unknown or expired id goes to the provider
as before. A response can be continued more than once.

**`thread`.** [Message threads](README.md#message-threads) keep MCP blocks and the
`tools` of the first request. Each request sends `mcp_servers` again, because a thread
contains no credentials. Confirmations are the new `messages`.

Stored responses use the encryption, owner and cleanup of
[message threads](README.md#message-threads). They expire
`continuation.retention_days` (default 30) after the conversation was last used.
Server URLs, credentials and headers are never stored.

Encrypted reasoning returns only to the provider account and model that produced
it. For any other target it is dropped, within a request and in a continued
response. Reasoning that the client sends back is dropped too if the gateway did not
store its origin. The reasoning text of a Chat Completions model returns to it within
a request, but not when a Responses conversation continues.
[`reasoning_placeholder`](../../protocol/configuration/README.md) is for models that
refuse that.

## Migration from `server_tools.mcp_servers`

The gateway no longer adds MCP tools to every request. A configuration with names in
`server_tools.mcp_servers` fails to load, and the error shows the declaration to
use instead. Keep the servers in the top-level `mcp_servers` and declare them in
the requests that need them, with the URL `bitrouter:<name>`. `require_approval:
"never"` restores the former behavior of running every call. Tool names change
from `<name>__<tool>` to `mcp__<label>__<tool>`. Clients that use Chat
Completions call `/mcp` themselves. To roll back, restore the setting
together with the older binary.

Coverage: [requests in both APIs](../../../apps/bitrouter/src/gateway/http/mcp_tests.rs),
[official SDKs](request-mcp.test.ts),
[WebSocket sessions](../../../apps/bitrouter/src/tests/responses_websocket.rs),
[stored conversations](../../../apps/bitrouter/src/continuation/conversation/tests.rs)
and [access policies](../../../apps/bitrouter/src/policy/tests.rs).
