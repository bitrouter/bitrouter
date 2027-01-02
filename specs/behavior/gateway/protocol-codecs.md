# Embedded protocol conversion

The gateway and external applications that terminate Chat Completions,
Responses or Messages use [`bitrouter_ai::conversion`](../../../crates/bitrouter-ai/README.md#embedded-conversion)
with the `conversion` Cargo feature. Native model and wire types are available
in the base crate. The default `contracts` feature adds shared BitRouter
service envelopes. `bitrouter-sdk` provides HTTP service access.

The Rust interface follows the workspace release line. Wire contracts carry
their own revisions, and a remote server reports its actual capabilities.

## Observable obligations

Request parsing and rendering retain the gateway's existing checks; callers
cannot bypass them by omitting the optional preflight call. Incompatibility
reports preserve the stage, location, reason, effect and disposition without
prompt content. Output and stream encoding retain their output checks.
Same-protocol full-response rendering retains the codec's raw finish-reason
stash when canonical mapping loses its original spelling.

Request fields that the codecs retain without a typed slot are rendered in name
order: top-level fields and those inside Responses `reasoning`, `text` and
tools. Those inside Messages `output_config` and tools keep the order of the
caller, which [Resumable Messages](resumable-messages.md) depends on. Parsing
and rendering a request again therefore gives the same bytes for them, which a
provider's prompt cache depends on. A field that the caller sent still wins over
a server default of the same name.

Chat message `prefix` is typed optional state on both `ChatMessage` and canonical
`Message`. Native Chat parse/render retains absence, false and true. True requires
the final assistant message and cannot project to Messages or Responses.
Selected-target admission additionally requires the target's default-false
`chat_completions.supports_prefix_completion` declaration; native wire support
alone does not establish provider support. Chat `thinking` enabled/disabled is
also typed and refused on foreign wires rather than silently omitted. The Chat
effort alias `ultra` maps to `max` without changing other protocols' effort
parsing or Anthropic reasoning-signature requirements.

Native Chat retains interleaved `system` and `developer` instruction positions.
Only an equivalent leading, text-only system prefix without message-level
prefix state is folded into the canonical system slot. Explicit `prefix: false`
also survives native tool-result turns.

Core performs selected-target admission and rendering against the same
invocation-scoped target snapshot. Credential-bound Google replay checks use
the prepared invocation credential, never the credential-free retained target.
This does not bypass credential preparation or actual-send revalidation.

On a Responses-to-Responses tool turn, an assistant reasoning item with full
inline `reasoning_text` content can accompany the call and its result. Core sends
the ordered text parts and summary without the provider item ID. Encrypted items
still require proof of origin, and a summary alone cannot supply the full text.

Messages has an explicit `MessagesDialect` representation selector. The default
`MessagesAdapter` and `Anthropic` dialect still require genuine signatures at
request ingress and do not render unsigned native thinking. The `Deepseek`
dialect retains unsigned thinking as `NativeReasoning::Messages`; its text must
match the canonical, hook-visible reasoning before request or response encoding.
No signature is invented. Encoding an answer in another protocol keeps the
visible reasoning text where that protocol has a place for it (Chat
`reasoning_content`, a Responses `reasoning` item) and omits signatures,
encrypted content and, for Messages callers, the text itself. None of these
fails the answer. A native representation tag is not replay authority:
Core separately requires the selected Messages target's `unsigned_thinking`
compatibility setting. Gateway ingress can retain that plain-text representation
before selection without authorizing its dispatch to an Anthropic target.

Client loading history is semantic, ordered content. Messages preserves
`defer_loading` declarations, `ToolReference` parts inside tool results, and
`ToolAddition` parts in mid-history system messages. References must name declared
tools, a deferred tool cannot be called before loading, and system updates cannot
split a call from its results. Responses retains client `tool_search_call` and
`tool_search_output` input items, their item/call IDs, and the discovered function
definitions at the point where the client supplied them. They remain client tools,
not provider-executed work. A loading request has no faithful Chat Completions
projection; cross-wire loading conversion is refused rather than flattened.

Core requires `messages.deferred_tool_loading` for new Messages loading history,
and also for deferred declarations when the selected dialect is explicitly
DeepSeek. Existing strict Messages declaration-only passthrough is unchanged;
lossless ingress does not impose DeepSeek's eager-client-tool rule before target
selection. The selected DeepSeek renderer validates that rule before send.
Responses client loading requires `responses.client_tool_search`. Existing
stateful-provider server/default `tool_search` declarations retain their native
execution: server `tool_search_call` / `tool_search_output` JSON and SSE items
use the provider-executed canonical lanes, with validated known identity and
lifecycle metadata. Arguments and discovered definitions stay hook-visible;
terminal snapshots must agree with the canonical server items already emitted.
Known server discovery fields share the terminal, full-result, post-hook stream
and causal-history commitments used for stateful continuation binding. An item
ID or representation tag alone still supplies no credential or replay authority.
This codec commitment support does not make provider-executed work portable:
Core still treats such full histories as ineligible for visible-history detach.
Same-route, authority-bound ID continuation remains supported.
A stateless DeepSeek target explicitly refuses non-client search
declarations. An upstream that accepts but ignores loading is not equivalent.
For a target with `responses.stateless`, clients must send full history:
`previous_response_id`, `conversation`, and `store: true` are refused before send.
That target cannot accept encrypted reasoning even when another target's replay
proof exists. This adds no conversation-history persistence or ID-only replay
emulation; other providers retain their continuation contract.

Responses custom `apply_patch` calls preserve their arbitrary `input` string;
it is not parsed as JSON function arguments. Ordinary function arguments keep
their existing string representation.
Custom-call and discovery-result IDs must be nonempty strings when present,
and known item statuses are preserved and constrained to their native lifecycle
values, including custom-result history items. Canonical search names, execution
flags, result shapes and correlation IDs must agree with their represented
operation; metadata cannot restore a stale ID after a hook edit. Each search-item
kind has its own field allowlist. Client discovery outputs are history inputs,
not provider outputs, on both JSON and SSE; explicitly stateless output forbids
server discovery on both encodings. Discovered function declarations use the same
grammar as top-level functions: omitted zero-argument parameters are valid, but
supplied parameters must be objects.

The successful complete-body parser shares Core's existing Responses
terminal/ID validation and response-error classification, including observed
Chat usage on malformed output. A raw object projection is not evidence of a
successful response. Failed, pending or unidentified Responses bodies cannot
enter the documented successful conversion path.

Responses user messages also retain native `input_audio` file IDs or inline
data URLs, their exact input kind, optional container/PCM format and explicit
cache boundaries. Raw PCM requires an integer source rate in 8,000–48,000 Hz.
This is native understanding, not Chat audio conversion or transcription.
Audio on other roles or in tool output, remote URLs, ambiguous sources and
unsupported cross-wire projections fail closed. Core additionally requires
positive audio capability and preserves file-account affinity. See the
[audio contract](file-inputs.md#native-responses-audio-understanding) for formats,
HTTP/provider limits, caching and compatibility. Existing output, continuation
and encrypted-reasoning authority are unchanged.

Hosted video uses the closed `Content::ResponsesVideo` family and typed
`StreamPart::ResponsesVideo` snapshots. Native structural item-start markers
carry retained output positions in source order, not output or replay authority.
Ordinary omitted built-ins are excluded from dense positions; video with
unrepresented work or unresolvable index gaps fails closed. Markers create no extra
wire event and do not make foreign nonvideo conversion fail. JSON/SSE retains
all four metadata/read call/result kinds, partial openings and terminal-only
snapshots. The stricter replay grammar requires completed paired hosted work,
usable inline media and the original reference; missing source details/URLs
remain non-replayable observations rather than fabricated input.
The [hosted video contract](file-inputs.md#native-hosted-responses-video) owns
capability/compatibility, affinity, bounds and lifecycle exclusions. Indexed
video-turn commitments preserve original output order and detect post-hook
changes, while historical nonvideo commitments remain unchanged. Native
code-only `audio_too_large` failures retain HTTP 400 and their structured code
on JSON and SSE paths; a native failed response is not successful output.

Client execution extends that same closed family with exclusive application
IDs, required client metadata FPS and inline WAV/M4A results. Client metadata
result execution may be omitted; read observations normalize only replay copies
when their source proves the mode. Stored result-only input is representable,
not independently authorized: runtime must resolve the existing pinned parent.
Unstored public opaque reasoning remains unproven, while managed full history
uses existing producing-target provenance. Every submission invokes one
generation; pending client video calls classify as tool handoffs without
rewriting native `completed` status. See
[client video](file-inputs.md#native-client-responses-video).

Video with persistent reasoning, native timing/clock history or mixed
timing/clock output is currently unsupported. JSON and SSE refuse that
combination; neither native family may restore or hide the other's work.

### Native Responses persistent-reasoning extensions

The native Responses codec retains `reasoning.experimental.persistent` through
the existing reasoning extras, and retains the provider-defined `clock` tool.
It does not validate provider/model support, deadline values, required tools or
effort mutual exclusion, and never invents an effort or a deadline.
An explicitly null `reasoning.effort` remains null on a native codec roundtrip;
a canonical hook setting a real effort takes precedence.
Persistent options have no faithful foreign-wire projection and are refused
even when no clock tool was declared.

`Content::ResponsesItem` carries ordered `reasoning_deadline`,
`current_time_reminder`, `clock_call`, `clock_call_output` and input-only
`configuration_update` objects. Known payload and identity fields are
structurally checked; extra fields and missing/null values are retained.
The native item itself is hook-visible and authoritative, not an output
snapshot that can restore content removed by a hook. Configuration updates
are limited to `type` and object-valued `reasoning`; values inside that
configuration remain upstream-defined. This does not open a raw configuration
channel for additional tool declarations or instructions. Timing/clock item
extensions remain native data. Unknown input item types remain refused.
These standalone items use the canonical assistant role at ingress. A hook
changing that role is refused before request rendering rather than silently
erased. Missing/null timing item IDs are a compatibility tolerance, not a
claim that the OpenAI service accepts such histories.

SSE carries timing/clock items atomically as `StreamPart::ResponsesItem` after
their `output_item.done`. Opening identity/index, completion and terminal
snapshots must agree. Unsupported overlap is refused rather than reordering
content. Extension-bearing streams require ordered, uniquely owned
output slots across all item kinds; terminal slots must match the emitted
opening order and identities. Clock `call_id` values supplied at opening cannot
change at completion. Non-null output item IDs are unique across item kinds,
including post-hook JSON and SSE output; the clock call and its output may
share a `call_id`, not an item ID.
Every content-producing event must identify its open owner and output/part
position. Ordinary message and reasoning text is accumulated by lane and must
match the done projection; every output slot must close and its complete
snapshot must agree with the terminal. Unowned content, unsupported overlap,
invalid data and ignored content kinds seen before the first extension are
remembered and prevent later success.

The mixed SSE path currently admits single-part, unphased plain-text messages
and single-part reasoning text/summary lanes. Phased messages, annotations,
refusals, multi-part lanes and other unrepresentable content are refused rather
than normalized into different content. This restriction does not change
legacy-only stream admission or the existing JSON phase/reasoning handling.
Encoder identities are reserved before an opening changes live state, so
rejected items cannot reappear in `response.failed` output. Final JSON wire
items are validated regardless of their canonical variant; a generic hosted
tool named `clock` cannot synthesize a clock call without its correlation.
Encoders reconstruct their own sequence numbers and output
indices; native item IDs and payloads survive. Terminal output is reconstructed
from post-hook content, never copied over it from the provider's snapshot.
These items cannot establish visible-history detach or replay authority.

Responses `incomplete_details`, including `reasoning_deadline_exceeded`, is
retained in full results and stream terminals. The canonical finish is
`ContentFilter` for `content_filter` and otherwise `Length` for incomplete
responses, but same-wire rendering retains the native reason
instead of claiming token exhaustion. A finish/status hook that changes the
terminal away from incomplete cannot restore stale non-null details. Ordinary
`max_output_tokens` and unextended `content_filter` retain their faithful
foreign-wire length/refusal projections;
other non-null details and native extension items fail foreign output encoding.
Non-null details on a source status other than incomplete are contradictory
and are rejected before hooks, retaining independently valid usage. Foreign
JSON/SSE rendering uses one portability predicate, including the internal
GenerateContent adapter.
Source-finish metadata distinguishes an observed missing native detail from a
synthetic foreign-wire finish. Stream collection and tool stitching carry both
the classified finish and native details; a changed finish cannot restore a
stale, differently classified detail.
The low-level Responses projection retains independently checked usage on
output errors too, without establishing the complete-body terminal contract.
Direct GenerateContent request rendering refuses persistent options even when
no clock or history is supplied; selected-target admission is not its only gate.

This is codec fidelity only. It adds no persistent task runtime, clock execution,
deadline accounting/renewal, background retrieval/cancellation HTTP routes,
queued/in-progress success handling or WebSocket steering. Existing credential,
hosted-tool admission and encrypted-reasoning authority checks still apply.
Shared-credential Executions refuse persistent settings and native extension
history before dispatch, independently of clock declarations or background mode;
preserving a configuration update does not admit provider-side work on a shared
upstream account.
The existing streaming router-tool stitcher cannot retain native positions in
its buffered-call history. It refuses tool calls combined with persistent
settings or native history/output before running router tools, rather than
moving items on hand-back or dropping them on continuation. Native output
without tool calls can still pass through in order. This adds no new tool loop.
Provider support and long-running transport behavior remain the embedding
application's responsibility. Verification:
[native extension roundtrips and refusals](../../../crates/bitrouter-ai/tests/responses_extensions.rs)
and [second-audit ownership and failure-custody regressions](../../../crates/bitrouter-ai/tests/responses_extensions_review2.rs).

### OpenAI shell tool items

The `shell` tool declaration is a provider-defined `openai.shell` tool; its
environment and network policy are retained verbatim and it excludes foreign
targets. A `shell_call` is a tool call named `shell` whose arguments are the
native `action`. `shell_call_output` and legacy `local_shell_call_output` are
tool results. The item kind and the remaining native fields ride in
`provider_metadata["openai"]` (`type` and `item`), so same-wire rendering emits
the native item, never `function_call` or `function_call_output`. This also
applies to an output whose call is absent because the client continues with
`previous_response_id`. Commands and outcomes are not modeled. Only call
identity, item ID, status and the payload shape (`action` object, `output`
array or string) are checked. Malformed items are refused at ingress and on
output.

A `shell_call` names where it runs: a hosted call carries
`environment: {"type":"container_reference","container_id":…}` and a local call
`environment: null`. That field decides provider-executed versus client
execution. Only when it is absent does a `shell_call` answered by a
`shell_call_output` in the same JSON response count as provider-executed. A
client call finishes the completed response with `ToolCalls`. SSE also carries
`response.shell_call_command.*` and `response.shell_call_output_content.*`
events. The decoder does not depend on them; it uses the completed item events,
and the encoder re-emits each shell item whole. A streamed call without
`environment` is held until the next output item opens. If that item is its
`shell_call_output`, the call and output stream as server tool parts. Otherwise,
or at the terminal, the call streams as one whole client call with no argument
delta lane. Replayed shell items in request history render natively, hosted
calls included, without the provider item `id`. OpenAI refuses an id-bearing
replay whose reasoning item is absent, and reasoning is never replayed with its
id. The OpenAI service no longer accepts `local_shell_call_output` input; it is
rendered for upstreams that still do. Foreign wires refuse shell history and
stream parts rather than degrading them. The host's upstream-error and
telemetry content redactor scrubs `network_policy.domain_secrets[].value` from
provider-defined tool declarations. This adds no container affinity, command
policy or gateway-hosted execution. Verification:
[shell item roundtrips and refusals](../../../crates/bitrouter-ai/tests/responses_shell.rs).

### Other OpenAI native tool items

The same opaque, type-tagged representation covers the remaining Responses
tool items. `computer_call` (batched `actions` or legacy `action`) and
`apply_patch_call` are client calls keyed by `call_id`, named `computer` and
`apply_patch`. They finish a completed response with `ToolCalls`. Their
`computer_call_output` and `apply_patch_call_output` are tool results.
`program` and `program_output` are provider-executed and keyed by `call_id`. The
hosted `web_search_call`, `file_search_call`, `image_generation_call` and
`code_interpreter_call` are provider-executed calls keyed by their item `id`. A
kind's payload (`actions`/`action`/`pending_safety_checks`, `operation`, `code`,
`action`, `queries`, `code`/`container_id`; for outputs `output`/
`acknowledged_safety_checks`, `status`/`output`, `result`/`status`) becomes the
canonical arguments or JSON result. Every other native field (`outputs`,
`results`, `result`, `fingerprint`, safety checks, …) rides in
`provider_metadata["openai"]` (`type` and `item`). Same-wire rendering emits the
exact native item in JSON and as whole SSE items. Only the identity and item ID
are checked; a malformed item is refused at ingress and on output, and canonical
content no longer matching its recorded kind is refused on render. Client items
replay in request history without their provider item `id`. Hosted items keep
`id` as their identity. A `function_call`, `function_call_output` or custom tool
item retains its `caller`, so the output a client returns resumes the program
that made the call. Real streams add `response.apply_patch_call_operation_diff.*`
and `response.code_interpreter_call*` events; the decoder relies on the completed
item events, and the encoder re-emits each native item whole. Responses
annotations, including `container_file_citation` with its `container_id`,
`file_id` and text offsets, re-render exactly in JSON and SSE, also on phased
messages and in the final streamed message snapshot. Foreign wires refuse these items, and any call or output bound to a
program caller, in history, responses and streams. OpenAI Chat Completions
rejects every native tool type (`tools[].type` accepts only `function` and
`custom`), so a native tool declaration still excludes every Chat Completions
target. This adds
no computer, patch or program execution, container affinity or safety-check
policy. `mcp_list_tools`, `mcp_call` streamed by an upstream and `compaction`
items are not covered. Verification:
[native item roundtrips and refusals](../../../crates/bitrouter-ai/tests/responses_native_items.rs).

### Server tools run by the gateway

The call of a tool that the gateway runs itself is canonically a dynamic,
provider-executed call, followed by its dynamic result with text or an error
text. JSON and SSE show the pair in the same form. Responses and Messages never
show it as a `function_call` or `tool_use`, which the client would run again.

On Responses the pair is one `mcp_call` item whose `id` is the call ID:

| Result | `status` | `output` | `error` |
| --- | --- | --- | --- |
| success | `completed` | the text | `null` |
| error | `failed` | `null` | `{"type":"mcp_tool_execution_error","content":[{"type":"text","text":…}]}` |
| any, with a status recorded in `provider_metadata["openai"]["status"]` | that status | the text | `null` |

The recorded status is `incomplete` for a call that did not run. A JSON result
of another producer is shown as its JSON encoding, a denied execution as an error.

SSE announces the item as soon as the call arrives: `response.output_item.added`
with `status: "in_progress"` and empty `arguments`, `response.mcp_call.in_progress`,
`response.mcp_call_arguments.delta` unless the arguments are empty, and
`response.mcp_call_arguments.done`. The result adds `response.mcp_call.completed`
or `response.mcp_call.failed`, neither for another status, and then
`response.output_item.done`. Several calls can be open at once, also beside open
client calls. Each keeps the `output_index` it was announced with, and results
may arrive in any order. A call without a server label has no `server_label` and
appears in SSE together with its result.

Call and result both end the message before them, so the text of two model
requests never forms one message. A result without its call, a repeated call ID
and a completed or incomplete terminal while an announced call has no result are
encoding errors. The failed response that follows lists such a call as
`incomplete`, without `output` and `error`. An `mcp_call` of a Responses upstream
keeps its `id`, `server_label`, `name` and `arguments`, and `output` and
`error` as the upstream wrote them unless they are `null`. Its `status` and
`approval_request_id` are not retained. A request accepts `error` as a string or
an object.

On Messages the pair is an `mcp_tool_use` block with the server label as
`server_name` and an `mcp_tool_result` block whose `content` is one text block,
with `is_error`. Results may follow in any order, each in its own block. In SSE
`content_block_start` of `mcp_tool_use` has the complete `input` and no
`input_json_delta` follows: the stable `MessageStream` of Anthropic's TypeScript
SDK ignores input deltas of this block type, and its final message, which the
client sends back, would have an empty input. Arguments that are not a JSON
object become `{}`. `server_tool_use` keeps streaming its input as deltas.
Blocks that arrive behind an open client `tool_use` wait until it ends. Chat
Completions streams have no form for these parts and omit them. Verification:
the server tool cases of the
[Core conversion matrix](../../../apps/bitrouter/src/gateway/model/protocol/tests.rs).

### Anthropic server tool results, block attributes and containers

A Messages server tool result block (`code_execution_tool_result`,
`bash_code_execution_tool_result`, `text_editor_code_execution_tool_result`,
`web_fetch_tool_result`, `tool_search_tool_result` and any later
`*_tool_result` other than `web_search_tool_result` and `mcp_tool_result`) is a
tool result in the assistant turn. Its `content` is the JSON result and its block
kind rides in `provider_metadata["anthropic"]["type"]`, so the same wire
re-renders the native block in requests, responses and streams. A result without
a call id or content is refused at ingress. A `server_tool_use` call is marked
the same way. Fields of `tool_use`, `server_tool_use` and `tool_result` blocks
without a canonical slot (`caller`, `toolset_name`, `status`, …) ride in
`provider_metadata["anthropic"]["blockExtra"]` and are restored. A computer or
browser toolset result therefore keeps the `toolset_name` Anthropic requires,
and a programmatic call keeps its `caller`. Streams emit a `server_tool_use` as
one server tool call when its block closes and a server result whole from its
start frame. Web search calls and results keep their citation projection. The
request `container` parameter is passed through on Messages targets. The
response `container` (`{id, expires_at, skills}`) is kept in the result's
`provider_metadata["anthropic"]["container"]` and rendered back. In SSE it is
carried from `message_start` or `message_delta` as a `ResponseMetadata` stream
part and re-emitted on the terminal `message_delta`, so a client can resume a
`pause_turn` with its container. Foreign wires refuse server calls, server
results and non-default block attributes; a `caller` of type `direct` remains
portable. This adds no container affinity or code execution. Verification:
[server result, attribute and container roundtrips and refusals](../../../crates/bitrouter-ai/tests/messages_native_blocks.rs).

Messages stop fields survive the same wire. The native `stop_reason`, the
matched `stop_sequence` and the whole `stop_details` object, including members
this codec does not know, are kept in `provider_metadata["anthropic"]` and
rendered back. A complete response always has `stop_sequence` and
`stop_details`, null when there is nothing to report. In SSE both are read from
and written to `message_delta.delta`, which always has `stop_sequence` and has
`stop_details` only when the upstream reported one. `stop_sequence` is rendered
only with a `stop_sequence` stop, and native `stop_details` only when its `type`
names the rendered `stop_reason`, so an earlier turn of a router tool loop never
describes a later stop. Other wires receive only the portable finish reason.
Verification: [native stop fields](../../../crates/bitrouter-ai/tests/messages_stop_fields.rs).
Fields of a paused or resumed turn follow [Resumable Messages](resumable-messages.md).

Decoders and encoders are stateful per generation. Tool identities, argument
fragments, content ordering, trailing usage and native termination follow the
same implementation as ordinary gateway calls. EOF without a validated
terminal does not establish successful delivery. Applications must inspect the
terminal outcome and retain their existing delivery/error lifecycle.
A finished function call whose argument text is missing, null or empty decodes
as `{}`; a call cut off by the output limit keeps its empty text. Chat or
Responses arguments that are JSON but not text are an invalid response.
Verification: [reasoning and empty-argument conversions](../../../crates/bitrouter-ai/tests/public_codecs.rs).
Messages holds every successful finish until `message_stop`, even on turns
without tools. A Responses client search item starts with its complete object
arguments; it has no function-argument delta lane. Interrupted reasoning and
tool items remain incomplete in error/truncation snapshots instead of acquiring
synthetic successful item-completion markers.
Server discovery is emitted atomically from its completed semantic item with an
in-progress opening event. Unsupported overlap with another open output item is
rejected before releasing success rather than reordering downstream content.

The library starts no network operation and owns no runtime, credential
selection, tenancy, routing, pricing or billing. Selected-target compatibility
and account-bound replay authorization stay with Core or the embedding owner.
Protocol-level admission is not a promise that a remote provider will accept
the request. Native execution success and downstream conversion/delivery
success remain separate facts.

## Compatibility

The original library extraction preserved supported conversions and refusals.
The native agent additions described above expand explicitly supported shapes;
they do not introduce unrestricted JSON passthrough or make provider-specific
semantics portable. Older stored message roles and absent/default compatibility
fields retain their representation. New Rust enum variants and optional fields
require downstream exhaustive matches and struct literals to be updated.
This includes `ConversionReason::ResponsesExtensionUnrepresentable` and
`ConversionLocation::ResponseExtension` as well as content/stream variants.

Developer instructions retain their native `developer` role on Chat Completions
and Responses. This is distinct from `system`: a provider may interpret the two
differently. Their causal-history commitments are distinct; existing role tags
remain unchanged. Other protocol projections refuse that role rather than
silently upgrade it to system or downgrade it to user.

HTTP Messages ingress preserves unsigned source reasoning before target
selection, but only an explicitly compatible selected target can replay it.
Downstream dialect and stateless storage presentation follow the actual serving
target, not the requested model name or first route candidate. Stateless targets
do not publish continuation mappings, and their response envelopes report
`store: false`. This adds no saved full-history reconstruction.

Coverage: [standalone public codecs](../../../crates/bitrouter-ai/tests/public_codecs.rs),
[explicit prefix and native Chat controls](../../../crates/bitrouter-ai/tests/deepseek_chat.rs),
[offline DeepSeek agent fixtures](../../../crates/bitrouter-ai/tests/deepseek_agents.rs),
[native agent review regressions](../../../crates/bitrouter-ai/tests/deepseek_agents_review.rs),
[direction and canonical-authority regressions](../../../crates/bitrouter-ai/tests/deepseek_agents_residuals.rs),
[native developer roles](../../../crates/bitrouter-ai/tests/developer_roles.rs),
[native Responses audio](../../../crates/bitrouter-ai/tests/responses_audio.rs),
[hosted video JSON/SSE and replay](../../../crates/bitrouter-ai/tests/responses_video.rs),
[client video handoffs and replay](../../../crates/bitrouter-ai/tests/responses_video/client.rs),
[stateless Responses presentation](../../../crates/bitrouter-ai/tests/stateless_responses.rs),
[native codec regressions](../../../crates/bitrouter-ai/src/conversion/protocol/),
and [Core conversion matrix](../../../apps/bitrouter/src/gateway/model/protocol/tests.rs).
