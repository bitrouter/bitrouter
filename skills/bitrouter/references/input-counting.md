# Native input counting

Use an OpenAI SDK with the same gateway endpoint, gateway credential and explicit
model selector as generation. JavaScript calls
`client.responses.inputTokens.count({model, input, instructions, tools})`;
Python clients use `client.responses.input_tokens.count(...)`. The HTTP path is
`POST /v1/responses/input_tokens`. A successful result contains
`object: "response.input_tokens"` and a nonnegative integer `input_tokens`.

Only one fixed Responses target with static credentials is supported. The
upstream must implement native counting. Dynamic policies, fallback chains,
rotating accounts, configured model overrides, configured request checks,
gateway tool expansion and subscription-specific authentication are refused.
Do not substitute a character estimate or issue a generation request to count.

Include the same supported instructions, tool definitions, schemas and media
used in generation. Keep `max_output_tokens`, `stream` and `store` out of count
requests. Send inline history: non-null `previous_response_id` and
`conversation` are unsupported. Files and IDs remain owned by the upstream
provider account; the gateway neither uploads files nor fetches media URLs.

Counting performs no model generation and creates no execution or usage receipt.
It does not reserve a future route, predict cache hits or quote final charges.
The Rust SDK exposes `GatewayClient::count_response_input_tokens`. No standalone
count command is shipped. A fixed native target pointing to a Cloud build with
registered Spare model counting can use the same count paths; local model
tokenization belongs to Cloud.


## Model input profile header

For an upstream that publishes an immutable model input profile, both count
paths preserve `bitrouter-input-profile: sha256:<64 lowercase hex>`. Read it
with the official SDK's `.withResponse()` helper. An optional request header
pins a count to that profile. Malformed/repeated headers fail with 400; a
missing or different upstream echo for a requested pin fails with 502. Native
JSON remains unchanged. Native platform providers need not publish this header.

A Cloud local-model profile identifies its input processing revision; it does
not reserve routing, seller availability or charges. Direct Cloud generation
can validate the same pin. This count feature does not add automatic profile
pin forwarding to generic OSS generation paths.

## Anthropic Messages

Anthropic SDKs call `client.messages.countTokens({model, messages, system, tools})`
(Python: `client.messages.count_tokens(...)`) at `POST /v1/messages/count_tokens`.
Use the gateway origin without `/v1` as the SDK base URL. The result is
`{input_tokens: N}`, without a Responses discriminator. The Rust method is
`GatewayClient::count_message_tokens` with
`bitrouter_ai::protocol::messages::count_tokens::CountRequest`.

Use one fixed Messages target with static credentials and native count support.
Explicitly configured no-auth upstreams are also static targets. Provider base
URLs with query strings or fragments cannot serve native counts.
Client `x-api-key` or Bearer credentials authorize the gateway; the provider
receives its configured credential. The owned path refuses both schemes together.
`anthropic-version` admission matches generation; the existing codec version
is used upstream. Messages beta headers are retained.

Preserve client tools, tool-result error status, thinking signatures and native
cache-control/output-format fields, and `resumption` when resuming a paused
turn. Do not supply generation controls such as
`max_tokens`, sampling or `stream`. Use supported inline/base64 images and PDFs;
URL/file sources, MCP/server-tool history and unsupported server tools are refused rather than
dropped. The gateway neither fetches media nor runs tools. Native counts are
Anthropic estimates, do not warm caches, and are not final billing evidence.
