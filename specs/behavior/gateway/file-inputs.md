# File inputs

This page covers file and document content in inference requests: message
content parts and tool-result parts on `/v1/chat/completions`, `/v1/responses`
and `/v1/messages`, and how they project onto Chat Completions, Responses and
Messages upstreams. Response-side media and citations keep their adapter
contracts. There is no file upload endpoint.

The three public generation protocols implement the requirements below.
Generate Content projection notes describe retained internal codec behavior;
native Gemini Generate Content is retired and cannot be enabled as a provider
protocol. The future upload extension is not part of the contract.

Vendor references: [Responses and Chat file inputs](https://developers.openai.com/api/docs/guides/file-inputs),
[Messages PDF support](https://platform.claude.com/docs/en/build-with-claude/pdf-support),
[Messages Files API](https://platform.claude.com/docs/en/build-with-claude/files)
and [Messages citations](https://platform.claude.com/docs/en/build-with-claude/citations).
DeepSeek-specific grammar and image positions follow
[Vision](https://api-docs.deepseek.com/guides/vision/),
[Responses](https://api-docs.deepseek.com/guides/responses_api) and
[file parsing](https://api-docs.deepseek.com/guides/document_parsing/).

## Canonical file part

Every accepted file becomes one canonical file part with an IANA media type, one
payload and an optional filename. The payload is inline base64 bytes, a URL the
upstream fetches, or a provider file reference. The gateway does not interpret
the bytes, never fetches a URL to inline it, and never resolves a reference. A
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

A Messages `source.type: content` document is refused.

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

Media types the wire does not carry are recorded as follows:

- **Responses `file_url`:** inferred from the extension of the filename, then of
  the URL path, otherwise `application/octet-stream`.
- **Provider file reference:** `image/*` for an image reference and
  `application/octet-stream` for a file or document reference.
- **Messages `text` source:** an inline `text/plain` part.
- **Messages `title`:** becomes the filename.

## Refusals

The following are refused before any upstream attempt with HTTP 400
`model_conversion_incompatible` and a conversion report naming the location.

- **Messages ingress:**
  - an image source other than `base64` with `data`, `url` with `url`, or
    `file` with `file_id`
  - a document source other than those or `text` with `data`
  - an image source other than `base64`, `url` or `file` inside `tool_result`
  - a document inside `tool_result`
  - a document carrying `context`, `citations` or a non-string `title`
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

Inline data projects across the three public upstream protocols. Images and documents
are distinguished by media type: `image/*` uses the target's image form, other
types its file or document form.

- **Filename:**
  - Chat and Responses targets retain the filename of a non-image file.
  - A Messages target carries the filename of a document as its `title`, and
    refuses a named image or audio file.
  - The retained internal Generate Content codec refuses a named file.
  - `context` and `citations` stay refused across protocols.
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
- [DeepSeek media and usage codec tests](../../../crates/bitrouter-protocol/tests/deepseek_media_usage.rs)
  cover both Chat file envelopes, target-native rendering, system visibility,
  URL/inline image detail, all three Messages image sources, Responses message
  and tool-output positions, malformed/conflicting payloads and assistant-image
  rejection. These are deterministic local tests, not live provider acceptance
  claims.
