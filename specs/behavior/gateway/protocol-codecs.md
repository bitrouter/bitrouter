# Embedded protocol codecs

The gateway and external applications that terminate Chat Completions,
Responses or Messages use the implementation in `bitrouter-protocol`. Public
model and wire DTOs remain in `bitrouter-ai`; HTTP service access and Executions
envelope handling remain in `bitrouter-sdk`.

This is a beta Rust library interface released on the workspace version line,
not a new wire protocol or Executions contract revision. Pin matching crate
releases. A local crate version does not establish the build, routing policy
or provider compatibility of a remote server.

## Observable obligations

Request parsing and rendering retain the gateway's existing checks; callers
cannot bypass them by omitting the optional preflight call. Incompatibility
reports preserve the stage, location, reason, effect and disposition without
prompt content. Output and stream encoding retain their output checks.
Same-protocol full-response rendering retains the codec's raw finish-reason
stash when canonical mapping loses its original spelling.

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
No signature is invented. A native representation tag is not replay authority:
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

Decoders and encoders are stateful per generation. Tool identities, argument
fragments, content ordering, trailing usage and native termination follow the
same implementation as ordinary gateway calls. EOF without a validated
terminal does not establish successful delivery. Applications must inspect the
terminal outcome and retain their existing delivery/error lifecycle.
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

Coverage: [standalone public codecs](../../../crates/bitrouter-protocol/tests/public_codecs.rs),
[explicit prefix and native Chat controls](../../../crates/bitrouter-protocol/tests/deepseek_chat.rs),
[offline DeepSeek agent fixtures](../../../crates/bitrouter-protocol/tests/deepseek_agents.rs),
[native agent review regressions](../../../crates/bitrouter-protocol/tests/deepseek_agents_review.rs),
[direction and canonical-authority regressions](../../../crates/bitrouter-protocol/tests/deepseek_agents_residuals.rs),
[native developer roles](../../../crates/bitrouter-protocol/tests/developer_roles.rs),
[native Responses audio](../../../crates/bitrouter-protocol/tests/responses_audio.rs),
[hosted video JSON/SSE and replay](../../../crates/bitrouter-protocol/tests/responses_video.rs),
[client video handoffs and replay](../../../crates/bitrouter-protocol/tests/responses_video/client.rs),
[stateless Responses presentation](../../../crates/bitrouter-protocol/tests/stateless_responses.rs),
[native codec regressions](../../../crates/bitrouter-protocol/src/protocol/),
and [Core conversion matrix](../../../apps/bitrouter/src/gateway/model/protocol/tests.rs).
