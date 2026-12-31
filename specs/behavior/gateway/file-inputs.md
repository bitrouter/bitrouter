# File inputs

This page covers file, document and native audio/video content in inference requests: message
content parts and tool-result parts on `/v1/chat/completions`, `/v1/responses`
and `/v1/messages`, and how they project onto Chat Completions, Responses and
Messages upstreams. Response-side media and citations keep their adapter
contracts. The opt-in [managed Files resource API](managed-files.md) defines
persisted originals and reserved managed references, which are resolved into
native inline inputs before route admission.

The three public generation protocols implement the requirements below.
Generate Content projection notes describe retained internal codec behavior;
native Gemini Generate Content is retired and cannot be enabled as a provider
protocol. Managed Files does not upload copies to upstream providers.

Vendor references: [Responses and Chat file inputs](https://developers.openai.com/api/docs/guides/file-inputs),
[Messages PDF support](https://platform.claude.com/docs/en/build-with-claude/pdf-support),
[Messages Files API](https://platform.claude.com/docs/en/build-with-claude/files)
and [Messages citations](https://platform.claude.com/docs/en/build-with-claude/citations).
DeepSeek-specific grammar and image positions follow
[Vision](https://api-docs.deepseek.com/guides/vision/),
[Responses](https://api-docs.deepseek.com/guides/responses_api) and
[file parsing](https://api-docs.deepseek.com/guides/document_parsing/).
Native Responses audio follows [audio understanding](https://developers.openai.com/api/docs/guides/audio-understanding.md)
and the [Responses create reference](https://developers.openai.com/api/reference/resources/responses/methods/create).
Hosted video follows [video understanding](https://developers.openai.com/api/docs/guides/tools-video-understanding.md),
the [pinned native video types](https://github.com/openai/openai-node/blob/c407729b6b24a1752ff38ab63407c4bd5703be7d/src/resources/responses/responses.ts#L12252-L12672)
and [replay normalizer](https://github.com/openai/openai-node/blob/c407729b6b24a1752ff38ab63407c4bd5703be7d/src/lib/responses/ResponseInputItems.ts).

## Canonical file part

Every accepted file becomes one canonical file part with an IANA media type, one
payload and an optional filename. The payload is inline base64 bytes, a URL the
upstream fetches, or a provider file reference. The gateway does not interpret
the bytes, never fetches a URL to inline it, and resolves only reserved managed references through the [managed Files service](managed-files.md). Other provider references remain opaque. A
media type other than image, audio or video requires the file-input capability
when a route is chosen ([capability projection](../../../apps/bitrouter/src/gateway/model/capabilities.rs)).

## Accepted wire forms

| Form | Chat Completions | Responses | Messages |
| --- | --- | --- | --- |
| Inline data | `file.file_data` data URL | `input_file.file_data` data URL | `document`/`image` `source.type: base64` |
| URL | none in the vendor protocol | `input_file.file_url` | `source.type: url` |
| Plain-text document | — | — | `document` `source.type: text` |
| Document name | `file.filename` | `input_file.filename` | `document` `title` |
| Provider file reference in message content | `file.file_id` | `input_file.file_id`, `input_image.file_id` | `document`/`image` `source.type: file` |
| Provider file reference in tool output | DeepSeek flat `file_id` | `function_call_output`/`custom_tool_call_output` `input_file`/`input_image` `file_id` | image `source.type: file` |
| Hosted video reference | unsupported | user `input_video_reference`, `execution: server`, `file_id` with one matching `video_read` tool | unsupported |

A Messages `source.type: content` document retains its string or ordered
text/image chunks on Messages targets. Native title/context/citations and typed
nested image sources are preserved. Unknown document or chunk attributes are
refused. Complex native documents cannot project to a different protocol.
Responses PDF `detail` accepts auto/low/high and stays native-only.

Managed `file_br_` references use the same typed positions. Chat images also
accept the reserved `bitrouter-file://file_br_…` URI, expanded before sending.
This is a gateway extension. It is never forwarded as a remote URL.

Chat also accepts DeepSeek's **flat** file block,
`{"type":"file","file_id":"..."}` or
`{"type":"file","file_data":"data:...;base64,...","filename":"..."}`.
OpenAI's existing nested `{"type":"file","file":{...}}` remains accepted.
Exactly one envelope and one payload are required. Mixed flat/nested envelopes
are refused even when they agree, as are multiple payload keys (including an
explicit null alternate), missing/empty IDs, non-string filenames, and
non-data-URL `file_data`. A parser never selects one conflicting form.

### Image content and positions

- Chat `image_url.url` and Responses `input_image.image_url` carry an
  HTTP(S) URL or inline base64 image data URL. Chat's actual block is
  `{"type":"image_url","image_url":{"url":"..."}}`.
- Chat `image_url.detail` and Responses `input_image.detail` retain `auto`, `low`,
  `high` or `original`. The latter is DeepSeek's original-resolution hint.
  Invalid detail values are refused. Detail survives URL/inline tool-result
  conversion between Chat and Responses. A target with no detail slot is
  excluded rather than silently dropping it. DeepSeek ignores detail on
  Responses `file_id` images; existing tool-output reference serialization stays
  unchanged.
- Known Chat images are accepted in user, system/developer and tool content;
  Responses images in user/system/developer messages and
  `function_call_output` / `custom_tool_call_output`; Messages images in user
  messages and `tool_result` content. Assistant image inputs are refused.
  Messages user/tool-result image sources support `base64`, `url` and `file`.
  Conflicting source payload keys are refused.
- `Prompt.system` remains text-only. A Chat request with multimodal
  system/developer content retains its system messages as ordered
  instruction-role `Message` entries, visible to request checks, capability
  projection and file-reference detection. Chat/Responses retain developer
  separately from system; no caller metadata can alter roles.
- An opaque Chat `file_id` gives no image/document type proof. It remains
  `application/octet-stream`, requires `file_input`, and may be represented in
  system/developer content only for explicit `deepseek_flat` targets. The
  selected provider resolves the bytes and their actual semantics. The gateway
  never claims to validate the referenced image's contents.

The selected target explicitly declares
`compatibility.chat_completions.file_format` as `openai_nested` (default) or
`deepseek_flat`. The pure codec exposes
`ChatCompletionsAdapter::render_request_with_compatibility`; its corresponding
admission uses the same grammar. No provider hostname or provider-name guess
selects a file shape. The DeepSeek grammar retains flat files, named inline
images and image file references, including supported tool-result positions.
The default OpenAI grammar retains its nested files and still refuses
unrepresentable system images/image references/tool-result references.

These codec rules do not prove model capability: known image parts still require
`image_input`. Models such as DeepSeek Pro that do not truly process images are
not promoted to image-capable because an API accepts a placeholder.

### Request bounds

Ordinary `/v1/chat/completions`, `/v1/responses` and `/v1/messages` requests have a
bounded **48 MiB** body limit, including encoded base64. Other routes, including
MCP, Decisions and tenant operations, retain their existing **16 MiB** ceiling.
There is no global unbounded body limit and no new size tunable. Provider-specific
image count, decoded-byte, pixel and download limits remain provider-enforced;
the gateway does not download remote images, inspect their formats or resolve
file IDs. File-backed input is an alternative for requests larger than the
inline ingress ceiling, not a gateway upload endpoint.

### Native Responses audio understanding

User-message content arrays on `/v1/responses` accept `input_audio` with
**exactly one** of a nonempty provider `file_id` or an inline base64 `audio_url`
data URL. Remote audio URLs, conflicting sources (including a null alternate),
unknown audio fields and audio in instruction/assistant/tool-result positions
are refused before dispatch. Supported media types are `audio/wav`,
`audio/mpeg` (MP3), `audio/mp4` (M4A), `audio/webm`, `audio/ogg` and `audio/pcm`.
An optional container `format: {"type":"audio/wav"}` (or corresponding media
type) must match the inline media type and must not contain `sample_rate`.
Raw inline PCM requires `format: {"type":"audio/pcm","sample_rate":16000}`:
the rate is an integer from 8,000 through 48,000, and the source must be mono
signed 16-bit little-endian. A file reference may provide the same format;
without format its opaque canonical media type is `audio/*`. The provider
validates the referenced file's actual type and PCM declaration.

The canonical representation remains `Content::File` and `DataContent`.
`openai.inputKind: "input_audio"` retains the native kind; `openai.audioFormat`
retains the supplied format. MIME alone never promotes ordinary `input_file`
or existing Chat audio to this native Responses form. The codec revalidates
hook-visible payload, media type, role and format before rendering. The public
[audio DTOs](../../../crates/bitrouter-ai/src/protocol/responses/audio.rs) and
Responses request schema expose the supported source/format/cache shapes.

These parts require positive **selected-interface `audio_input`** support.
Registry interfaces use their native capability evidence; manually configured
models must declare `capabilities: [audio_input]` even on otherwise generic
Responses providers. Model names and provider hostnames do not grant support.
Incapable targets are excluded before send. Native audio has no Chat, Messages
or Generate Content approximation, even if the foreign target accepts audio in
another shape. File-backed audio uses all existing provider/account affinity and
single-dispatch rules below. Caller-addressed Executions' existing file-reference
refusals are unchanged.

`prompt_cache_breakpoint` (including explicit null) is retained on audio and
adjacent text/image/file message parts under `openai.promptCacheBreakpoint`.
`prompt_cache_options` (`mode`, `ttl`, `prewarm`, `comparison_response_id`),
`prompt_cache_key` and legacy `prompt_cache_retention` stay native request
fields. Known nonnullable cache members (`mode`, `ttl`, `prewarm`, and
breakpoint `ttl`) refuse a supplied null instead of normalizing it to absence;
`comparison_response_id` and the breakpoint itself preserve explicit null.
Breakpoints and non-null `prompt_cache_options` with no foreign wire equivalent
are refused, not silently dropped, including cache-only text requests:
`prewarm: true` must not become an ordinary foreign generation. The typed audio
DTO enforces the same exclusive sources and inline MIME/PCM constraints as
codec ingress and schema validation. Native audio still passes the shared
foreign-continuity/authority checks; its kind marker grants no exemption.
Provider cache availability and write/count limits remain upstream.
Trajectory file commitments include the new native kind and PCM format only
when present, preserving historical file encodings and distinguishing the same
bytes interpreted at different rates. Cache hints retain the existing
non-semantic trajectory policy. Multimodal content still does not qualify for
visible-history detach or grant new encrypted-reasoning replay authority.

Responses output remains ordinary JSON/SSE, normally text, with existing usage,
cache-read/cache-write accounting, errors, `store` and authority-pinned native
continuation. No ASR fallback, decoder, upload proxy, orchestration loop or audio
generation is added by the audio path. Request diagnostics and file debug
output do not echo inline base64.

The **48 MiB total HTTP body ceiling remains**, including all JSON and base64,
so it is stricter than the upstream 50 MiB inline-data-URL ceiling. The provider
also enforces 100 MiB uploaded files, 20 minutes per recording and 64 MiB decoded
audio across recordings and retained context. BitRouter validates data-URL
transport/format shape, not recording duration or decoded media size.

### Native hosted Responses video

User-message content accepts
`{"type":"input_video_reference","execution":"server","file_id":"file-video"}`.
Execution is explicit, not defaulted. The source is one uploaded provider file
ID, 1–64 UTF-8 bytes in the native `file...` grammar. A `video_id`, including a
null alternate, remote URL, wrong role, or missing source/mode is refused.
The request supplies exactly one `{"type":"video_read","execution":"server"}`.
Declarations and references must agree. Native video never becomes ordinary
`input_file` or an image sequence, nor does an audio/video MIME type promote an
existing file part into a native video reference.

The selected Responses interface requires **both positive `video_input` and
`compatibility.responses.hosted_video: true`**, in addition to existing tool
admission. The compatibility flag defaults to false and does not itself grant
a media capability. Generic tools/video capabilities alone do not grant this
hosted operation. Registry true declarations additionally require the scoped
`responses.hosted_video.v1` feature guard. Neither a model name nor a provider
hostname grants support. Unsupported candidates fail before send.

`Content::ResponsesVideo` carries one closed, typed authoritative payload. It
represents the reference and four standalone native item kinds:
`video_metadata_call`, `video_metadata_call_output`, `video_read_call` and
`video_read_call_output`. Item `id` and correlation `call_id` remain distinct.
Metadata calls/results have **no status field**. Metadata requires positive
duration and dimensions and a boolean `has_audio`; hosted `source_fps` may be
absent. Read status remains `in_progress`, `completed` or `incomplete`, as
observed. Optional execution, source details, output and media URLs retain
missing/null distinctions rather than acquiring fabricated defaults.

Read intervals, modalities, frame FPS, pixel crop/resize and compression remain
typed, hook-visible fields. Time is finite and nonnegative; completed replay
requires end greater than start. Modalities are unique audio/frames entries.
Frame FPS and dimensions are positive. Crop is measured from the source's
top-left corner before resize. Compression is retained in `[0,1]` as context
compression information, not interpreted as JPEG quality.

**Observation is not replay admission.** Full hosted replay requires the
original earlier reference, completed calls and matching results in order,
with source IDs and call/result kinds bound consistently. A read call's omitted
execution can be resolved to server only from its explicit hosted file ID;
rendering normalizes a copy, not the original observed payload. Strict input
items require execution explicitly. Missing read parameters or absent/redacted
media URLs cannot be replaced by empty values. `ResponsesVideoReplay` and the
[typed video contracts](../../../crates/bitrouter-ai/src/protocol/responses/video.rs)
express this distinction.

Replay media uses original inline PNG/JPEG frames and hosted `audio/pcm`
soundtrack data. Hosted audio is mono 24 kHz PCM16 and may begin at the first
available sample rather than exactly at the requested start. A hosted result
may contain only one available track even when both were requested. Frames
remain strictly ordered inside the requested interval. A diagnostic output
string (1–2,000 characters) means processing finished without usable media;
it is not fabricated extraction success. Readable diagnostics participate in
textual request-check coverage. References/media bundles remain uncovered media;
the gateway neither decodes them nor claims to inspect their contents.

JSON and SSE preserve all four native items. Streaming uses native
`output_item.added`/`done` snapshots and terminal output, not invented argument
delta lanes. Structural native item-position markers reserve output positions
across overlapping reads/text. Partial openings may be completed, but supplied
identity/semantic fields cannot disappear or change. Completed snapshots must
agree with terminal output. Terminal-only observations are retained without
inventing native item-done events. EOF or a completed read item is not a
Responses terminal. A terminal raw body never restores pre-hook media; dropped
or contradictory completion is a delivery failure.

Ordinary nonvideo projections retain their established omission of built-in
work without a canonical SSE item (for example web-search calls and MCP tool
lists). Retained items use dense output indices that agree with terminal array
positions. Late omissions that would invalidate an emitted position, unknown
holes and video mixed with unrepresented work fail closed, never through
placeholder items or raw native passthrough.
The same family rule applies after hooks and to pure canonical SSE encoding.
An omitted file or unsupported server-tool part remains disqualifying even if
it precedes the first video observation; neither a successful nor incomplete
terminal may silently discard it and mint delivery/continuation evidence.

Stored `previous_response_id` follows existing producing-account/model/
credential authority pinning. Delivered-output commitments cover native video
fields and media, including metadata-only turns and hook edits. Only video
turns use the new indexed commitment domain; historical nonvideo commitments
and file encodings remain unchanged. Admitted server-side tool discovery composes
its existing validated semantic commitments into that indexed domain, so mixed
native work does not suppress authority-pinned stored continuation. No raw
history authority is introduced. All video histories stay ineligible for
visible-history detach/reconstruction. Encrypted reasoning still needs existing
replay provenance. Caller-addressed Executions retains its hosted tool/file
refusals; this support does not broaden managed replay authority.

Client handoffs, background requests, compaction/automatic context management,
Conversations and multi-agent video mode are not supported here. They are
refused rather than emulated. Client function/custom/shell/computer handoffs,
client tool search and MCP combinations are also refused. This hosted profile
admits only `video_read` and server-executed `tool_search` declarations, whose
work is retained on both JSON and SSE paths; other built-in combinations are
excluded before dispatch rather than silently losing continuation evidence.
The provider executes hosted reads inside one native generation; the gateway
adds no tool loop, decoder, upload proxy, ASR fallback or multi-model composition.
Clients upload directly with the issuing account's credential. All reference
and call source fields participate in existing provider-file affinity and the
single-dispatch/no-account-fallback rule.

Even Full telemetry content capture excludes native audio/video payloads and
provider handles. Request-local identity scrubbing also covers native video IDs
echoed in text/reasoning. This diagnostic/export copy does not mutate the
authoritative inference payload; ordinary legacy image/file capture is unchanged.
Structural item-marker debug output never includes item IDs.

The **48 MiB inference request ceiling remains**, including JSON, data URL
prefixes and replayed base64. Gateway output serialization and SDK defaults are
**16 MiB JSON / 8 MiB per SSE frame/event**, so hosted output can exceed a
transport bound despite a small file-ID request. There is no blanket 512 MiB
increase. Upstream inline-media and 64 MiB decoded-audio/context limits remain
provider-enforced. `audio_too_large` remains a native parameter error with its
code retained in JSON/SSE; no automatic retry, history trimming or summarizing
is introduced to hide that error.

### Native client Responses video

Client execution accepts user
`{"type":"input_video_reference","execution":"client","video_id":"checkout"}`
with one `{"type":"video_read","execution":"client"}` declaration.
The application ID is 1–64 UTF-8 bytes, exclusive of `file_id` (including a null
alternate on references). It identifies caller-owned video; BitRouter never
treats it as a provider file, local path or downloadable URL.
The selected Responses interface needs positive `tools` and `video_input` and
`compatibility.responses.client_video: true`, default false and independent of
the hosted flag. Registry true declarations use `responses.client_video.v1`.
Other tool combinations, background, compaction and Conversations remain refused.

Each HTTP submission invokes **one provider generation**. The caller—not the
gateway—receives metadata/read calls, supplies results with matching `call_id`,
and submits another request. A provider `status: completed` may therefore be a
client handoff rather than a final application answer. The native status is not
rewritten; canonical finish/receipts classify those pending calls as tool calls.
Unsupported candidates can still be skipped before send. Once dispatched, a
client video failure is returned rather than retargeted to another generation;
this does not turn an application ID into a provider-file affinity constraint.
No automatic invocation, decoder, FFmpeg, subprocess, download, Files proxy,
ASR fallback or multi-model composition is introduced.

Client metadata output is a structured object with positive duration,
dimensions and **source_fps**, plus boolean `has_audio`. The native client input
grammar permits omitted execution on this metadata result (default client);
it does not permit a hosted diagnostic-string substitute or explicit null mode.
Result IDs remain optional/nullable. Read-call observations can omit execution;
replay fills a copy only when the exclusive source proves the mode. Original
missing/null observations are not presented as invented response fields.

Read results are completed structured media or a brief diagnostic string, never
fabricated media success. Images are inline PNG/JPEG with finite nonnegative,
strictly increasing source timestamps. When the original call is present, frames
must satisfy its modalities and `[start,end)` interval, capped by known source
duration. Client audio uses inline WAV/M4A and starts at the requested time.
Silent-source omission and returned modalities are checked where metadata/call
context is present. Actual sampling, crop-before-resize, content validity,
12.5 ms minimum audio length and decoded-audio budgets are caller/upstream
responsibilities, not assertions made by a local decoder. Hosted replay keeps
its original PCM behavior.

| Entry | Supported continuation authority |
| --- | --- |
| Ordinary public Responses, stored | Explicit `store: true`, public `previous_response_id`, and only new results. The codec permits result-only current input; runtime must resolve the existing owner/provider/model/account/credential-pinned mapping before send. |
| Ordinary public Responses, unstored | Complete ordered visible history follows existing rules. Unproven encrypted reasoning is still refused; there is no new raw replay escape hatch, token or proof mechanism. |
| Caller-addressed Executions | Explicit client tool and client-only typed video history/inline results, `store: false`, full ordered input/output and existing tenant/credential-version/model-bound encrypted-reasoning provenance. Every turn has a new execution ID and a consumed receipt. Unknown/foreign provenance retains existing refusal/drop behavior and is never forwarded as authorized. |

Managed admission does not expand `previous_response_id` or `conversation`,
hosted files/tools, or arbitrary server work. Non-null hosted source IDs and
server-mode video history remain refused even without a matching declaration.
The separate `compatibility.responses.stateless` dialect still rejects encrypted
reasoning, including otherwise proven content; HTTP `store: false` does not
enable that dialect. All video histories remain ineligible for causal detach.

The 48 MiB total inference request ceiling and lower JSON/SSE transport bounds
remain, including accumulated replay, encoded media and URL prefixes. The
upstream 512 MiB aggregate and 64 MiB decoded-audio/context budgets are not gateway limit
increases. Native `audio_too_large`, usage and failure evidence retain their
existing paths. Client IDs join existing request-local diagnostic scrubbing;
Full capture still excludes native media/handles without mutating inference
payloads.

Media types the wire does not carry are recorded as follows:

- **Responses `file_url`:** inferred from the extension of the filename, then of
  the URL path, otherwise `application/octet-stream`.
- **Provider file reference:** `image/*` for an image reference and
  `application/octet-stream` for a file or document reference; an explicitly
  native audio reference without declared format uses `audio/*`.
- **Messages `text` source:** an inline `text/plain` part.
- **Messages `title`:** becomes the filename.

## Refusals

The following are refused before any upstream attempt with HTTP 400
`model_conversion_incompatible` and a conversion report naming the location.

- **Messages ingress:**
  - an image source other than `base64` with `data`, `url` with `url`, or
    `file` with `file_id`
  - a document source other than those, `text` with `data`, or typed `content`
  - an image source other than `base64`, `url` or `file` inside `tool_result`
  - a document inside `tool_result`
  - a malformed document context/citations/title or unrecognized native document attribute
  - a file in system content
- **Chat ingress:**
  - a known non-image inline file in system or developer content
  - a `file` part with neither `file_data` nor `file_id`
  - a `file` part carrying both `file_id` and `file_data`
- **Responses ingress:**
  - an `input_file` part carrying more than one of `file_id`, `file_data` and
    `file_url`
  - an `input_image` part carrying both `file_id` and `image_url`

An unrecognized source kind is never read as empty inline data.

## Cross-protocol projection

Except for explicit native Responses audio/video above, inline data projects across
the three public upstream protocols. Images and documents
are distinguished by media type: `image/*` uses the target's image form, other
types its file or document form.

- **Filename:**
  - Chat and Responses targets retain the filename of a non-image file.
  - A Messages target carries the filename of a document as its `title`, and
    refuses a named image or audio file.
  - The retained internal Generate Content codec refuses a named file.
  - `context` and `citations` stay refused across protocols.
- **Chat inline documents:** only PDF is supported; text is not silently flattened into conversation text.
- **Declared target document policy:** `native_inline`, `text_only` or `uploaded_only` controls inline document admission independently of image capability. An uploaded-only target receives no inline document.
- **Plain text on Messages targets:** a `text/plain` inline file renders as a
  `text` source, because Messages base64 sources carry only PDF. Plain text that
  is not valid UTF-8 is refused.
- **URL on Responses targets:** a URL file renders as `file_url`, in message
  content and tool output.
- **URL on Chat targets:** a URL document, in message content or tool output, is
  refused because Chat file parts have no URL form. Image and audio URLs keep
  their own part types.
- **URL on Messages targets:** a URL document must be `application/pdf`, the
  only type Messages accepts for URL documents; any other URL document is
  refused. An inbound Messages URL document is recorded as `application/pdf`.
- **Untyped URL:** a URL file recorded as `application/octet-stream` reaches
  only Responses targets.
- **Retained Generate Content codec:** a typed URL renders as `fileData`; a URL
  file from Generate Content refuses projection to another protocol. This does
  not enable a Generate Content provider route.
- **Provider file references:** a reference renders as `file_id` on Chat and
  Responses targets and as a `file` source on Messages targets. It is refused:
  - on default OpenAI Chat targets for an image or audio reference, since their
    image/audio forms have no `file_id`
  - in default OpenAI Chat tool results
  - in Messages tool results for a non-image reference
  - on Generate Content targets

DeepSeek flat Chat targets accept provider references as flat `file` parts.
Messages image references in tool results render as `image.source.type: file`.
Every such position participates in the same account-affinity/no-fallback rule.

## Provider file references

A provider file reference is valid only with the provider account that issued
it. Its validity does not follow the wire protocol: one OpenAI reference serves
Chat and Responses at OpenAI, while a different provider speaking the same
protocol cannot resolve it. Affinity therefore belongs to routing, and the
canonical part carries only the reference.

When any message content or tool-result part carries a reference, after route
hooks have run:

1. Every route candidate must belong to one provider. Otherwise the request is
   refused with HTTP 400 and guidance to route it as `provider:model`.
2. A reference that arrived on Messages may reach only Messages targets. A
   reference that arrived on Chat or Responses may reach only Chat or Responses
   targets. A request with no target in its family is refused with HTTP 400. A
   request built in code, with no inbound protocol, keeps every protocol of the
   provider.
3. Exactly one target is dispatched. Candidates that cannot represent the
   request are skipped before dispatch, as for any request. After a dispatch
   there is no fallback to another account or protocol, so an upstream error,
   including one about an unknown file, is returned without retry. The native-continuation route follows the same rule
   ([continuation routing](../../../apps/bitrouter/src/continuation.rs)).
4. For a multi-account provider in `failover` mode, the target is the first
   declared account, so a client uploads with that account's credential. A
   provider in `balance` mode is refused with HTTP 400, since its primary
   account rotates per request.

Clients cannot select an account per request. The gateway adds no header for a
reference: an inbound `anthropic-beta` value, including the Files API beta, is
already forwarded to Messages upstreams.

Responses tool-output references follow the same rules and keep their existing
canonical representation, so trajectory digests of earlier turns stay stable.

### Future extension

Gateway-managed uploads are not part of this contract. If added, they would
issue gateway identifiers that store the provider reference with a fingerprint
of the issuing target, as provider continuation does. The same affinity step
would resolve a gateway identifier to its recorded target and could then relax
rules 1 and 4. That needs its own admission review.

## Compatibility

- **Unrepresentable Messages sources:** these requests previously succeeded
  upstream with empty or mislabeled data. They are now refused, which is a
  visible failure in place of silent data loss.
- **URL and payload fixes:**
  - A URL document bound for a Chat target previously reached the upstream as a
    URL inside `file_data`. It is now refused before dispatch.
  - Responses upstreams receive `file_url` in place of a URL in `file_data`, in
    message content and tool output.
  - A Messages URL document is projected as `application/pdf` in place of the
    invalid `application/`.
  - A Chat `file` part with both `file_id` and `file_data` previously dropped
    `file_id`. It is now refused.
- **Newly accepted inputs:**
  - Hosted Responses video references and completed paired native replay items
    are now accepted on explicitly supported interfaces. Older gateways reject
    references and can omit unknown output items; clients must not infer video
    support from a Responses endpoint or downgrade to file/image approximation.
    Disable affected routes before downgrading to a reader without the feature.
  - Native Responses `input_audio` was refused as unclassified input. It is now
    accepted only in the explicit native forms and supported routes above.
    Older gateways still refuse it; callers must not substitute `input_file` to
    simulate support. Existing file/audio input contracts retain their kind.
  - Plain-text documents, document titles and inbound Responses `file_url`
    were refused and are now accepted.
  - Provider file references in message content were refused and are now
    accepted.
  - A Messages target previously refused a named document and now carries it as
    `title`.
- **Newly refused or retyped inputs:**
  - A Responses `input_file` or `input_image` with several payloads previously
    kept one silently. It is now refused.
  - A Messages target previously received any URL document as a `url` source,
    which Messages reads as a PDF. A non-PDF or untyped URL document is now
    refused before dispatch.
  - An untyped URL file is now refused for Generate Content targets.
  - A Responses tool-output `file_url` previously parsed as
    `application/octet-stream`. It now takes the type of its URL path
    extension.
- **Routing of references:** a Responses tool-output reference previously
  reached any Responses target, with ordinary fallback. A request carrying one
  now follows the affinity rules. A route spanning providers, or a `balance`
  provider, is refused. A single provider's failure is no longer retried on
  another account.
- **Rollback** restores each earlier outcome.
- No persisted state changes. A canonical reference payload is a new serialized
  form and leaves existing trajectory digests unchanged.
- Optional filename/image-hint metadata on canonical tool media omit empty
  values when serialized. Existing Responses tool-output `FileId` references
  keep their representation; no historical trajectory or receipt is rewritten.
  Trajectory tool-media commitments add only optional filename/detail fields:
  old admitted media with neither attribute retains its exact prior encoding;
  newly accepted semantic attributes change the commitment when present.
  Responses causal continuation proofs remain unqualified for multimodal tool
  results and file content rather than authorizing a replay with missing media.

## Verification

- [Protocol conversion tests](../../../apps/bitrouter/src/gateway/model/protocol/tests.rs)
  cover:
  - source admission
  - plain-text documents
  - URL media inference
  - titles
  - provider file references
  - file round trips
- [Projection attribute tests](../../../apps/bitrouter/src/tests/model_projection_attributes.rs)
  cover filename projection.
- [Projection admission tests](../../../apps/bitrouter/src/tests/model_projection_admission.rs)
  cover tool-output references.
- [Affinity tests](../../../apps/bitrouter/src/gateway/pipeline/file_reference.rs)
  cover reference detection, the provider check and protocol families.
- The [routing table](../../../apps/bitrouter/src/config/routing_table.rs) tests
  cover `failover` order and `balance` refusal.
- The [pipeline tests](../../../apps/bitrouter/src/gateway/pipeline/tests.rs)
  cover cross-provider refusal and the absence of fallback.
- [DeepSeek media and usage codec tests](../../../crates/bitrouter-ai/tests/deepseek_media_usage.rs)
  cover both Chat file envelopes, target-native rendering, system visibility,
  URL/inline image detail, all three Messages image sources, Responses message
  and tool-output positions, malformed/conflicting payloads and assistant-image
  rejection. These are deterministic local tests, not live provider acceptance
  claims.
- [Native audio codec regressions](../../../crates/bitrouter-ai/tests/responses_audio.rs),
  [schema checks](../../../crates/bitrouter-ai/src/protocol/schema_tests.rs) and
  [SDK HTTP/SSE checks](../../../crates/bitrouter-sdk/tests/gateway_http.rs)
  cover inline/file/PCM, malformed inputs, source exclusivity, wire/cache
  round trips, foreign projection refusals, text output, usage and failures.
- [Selected media admission](../../../apps/bitrouter/src/gateway/catalog/tests_native_media.rs),
  [file affinity](../../../apps/bitrouter/src/gateway/pipeline/file_reference.rs),
  [single-dispatch tests](../../../apps/bitrouter/src/gateway/pipeline/tests.rs)
  and [trajectory commitments](../../../apps/bitrouter/src/trajectory/canonical.rs)
  cover positive audio capability, skipped routes, reference safety and kind/rate
  distinctions without live-provider acceptance claims.
- [Hosted video codec regressions](../../../crates/bitrouter-ai/tests/responses_video.rs)
  and their [JSON/SSE/replay cases](../../../crates/bitrouter-ai/tests/responses_video/cases.rs)
  cover typed source/mode admission, partial/terminal-only observations,
  ordering, replay suitability, native errors, hook mutation and foreign refusal.
  [Collection tests](../../../apps/bitrouter/src/gateway/model/stream/collect/tests.rs),
  selected media admission, file affinity and single-dispatch tests above cover
  host integration. These remain offline evidence, not live provider claims.
- [Mixed hosted video/discovery continuation](../../../apps/bitrouter/src/tenancy/tests/execution/http_continuation/hosted_video.rs)
  verifies ordinary tenant JSON/SSE publication and resumption under the producing
  binding; typed output commitments do not grant visible-history detach.
- [Client protocol cases](../../../crates/bitrouter-ai/tests/responses_video/client.rs)
  cover source/mode, metadata, inline media, replay, handoff commitments and small
  transport caps. [Stored client turns](../../../apps/bitrouter/src/tenancy/tests/execution/http_continuation/client_video.rs)
  and [managed full-history turns](../../../apps/bitrouter/src/tenancy/tests/execution/receipts/named/client_video.rs)
  verify explicit JSON/SSE three-generation workflows, one hop per submission,
  receipts and existing encrypted-reasoning authority. No test decodes media or
  establishes live model acceptance.
