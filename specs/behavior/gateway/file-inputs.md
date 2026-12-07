# File inputs

This page covers file and document content in inference requests: message
content parts and tool-result parts on `/v1/chat/completions`, `/v1/responses`
and `/v1/messages`, and how they project onto Chat Completions, Responses,
Messages and Generate Content upstreams. Response-side media and citations keep
their adapter contracts. There is no file upload endpoint.

Each requirement is marked **shipped** or **proposed**. A proposed requirement
is the approved direction and is not implemented; until it ships, the current
outcome stated beside it applies. Phase P2 is the remaining proposed work.

Vendor references: [Responses and Chat file inputs](https://developers.openai.com/api/docs/guides/file-inputs),
[Messages PDF support](https://platform.claude.com/docs/en/build-with-claude/pdf-support),
[Messages Files API](https://platform.claude.com/docs/en/build-with-claude/files)
and [Messages citations](https://platform.claude.com/docs/en/build-with-claude/citations).

## Canonical file part

Every accepted file becomes one canonical file part with an IANA media type, one
payload and an optional filename. The payload is inline base64 bytes, a URL the
upstream fetches, or (proposed, P2) a provider file reference. The gateway does
not interpret the bytes, and never fetches a URL to inline it. A media type
other than image, audio or video requires the file-input capability when a route
is chosen ([capability projection](../../../apps/bitrouter/src/gateway/model/capabilities.rs)).

## Accepted wire forms

| Form | Chat Completions | Responses | Messages | Status |
| --- | --- | --- | --- | --- |
| Inline data | `file.file_data` data URL | `input_file.file_data` data URL | `document`/`image` `source.type: base64` | shipped |
| URL | none in the vendor protocol | `input_file.file_url` | `source.type: url` | shipped |
| Plain-text document | — | — | `document` `source.type: text` | shipped |
| Document name | `file.filename` | `input_file.filename` | `document` `title` | shipped |
| Provider file reference in message content | `file.file_id` | `input_file.file_id`, `input_image.file_id` | `source.type: file` | proposed (P2), refused today |
| Provider file reference in tool output | — | `function_call_output` `input_file`/`input_image` `file_id` | — | shipped |
| Custom-content document | — | — | `source.type: content` | refused |

A Responses `file_url` carries no media type. The adapter infers it from the
extension of the filename, then of the URL path, and otherwise records
`application/octet-stream`. A Messages `text` source becomes an inline
`text/plain` part. A Messages `title` becomes the filename.

## Refusals

The following are refused before any upstream attempt with HTTP 400
`model_conversion_incompatible` and a conversion report naming the location.
All are shipped.

- **Messages ingress:**
  - an image source other than `base64` with `data` or `url` with `url`
  - a document source other than those or `text` with `data`
  - a `file` image inside `tool_result`
  - a document inside `tool_result`
  - a document carrying `context`, `citations` or a non-string `title`
  - a file in system content
- **Chat ingress:**
  - a file in system or developer content
  - a `file` part whose payload is not `file_data`
  - a `file` part carrying both `file_id` and `file_data`
- **Responses ingress:**
  - an `input_file` part whose only payload is `file_id`
  - an `input_file` part carrying more than one of `file_id`, `file_data` and
    `file_url`

An unrecognized source kind is never read as empty inline data.

## Cross-protocol projection

Inline data projects across all four upstream protocols. Images and documents
are distinguished by media type: `image/*` uses the target's image form, other
types its file or document form.

- **Filename:**
  - Chat and Responses targets retain the filename of a non-image file.
  - A Messages target carries the filename of a document as its `title`, and
    refuses a named image or audio file.
  - A Generate Content target refuses a named file.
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
- **URL on Generate Content targets:** a typed URL renders as `fileData`; a URL
  file from Generate Content refuses projection to another protocol.

## Provider file references

Status: **proposed (P2)**, except the shipped Responses tool-output form above.

A provider file reference is valid only with the provider account that issued
it. Its validity does not follow the wire protocol: one OpenAI reference serves
Chat and Responses at OpenAI, while a different provider speaking the same
protocol cannot resolve it. Affinity therefore belongs to routing, and the
canonical part carries only the reference.

When any message content or tool-result part carries a reference:

1. Every route candidate must belong to one provider. Otherwise the request is
   refused with guidance to pin it as `provider:model`.
2. A reference that arrived on Messages may reach only Messages targets. A
   reference that arrived on Chat or Responses may reach only Chat or Responses
   targets.
3. Exactly one target is dispatched. There is no fallback to another provider or
   account, and an upstream error about an unknown file is returned without
   retry. The native-continuation route already follows this rule
   ([continuation routing](../../../apps/bitrouter/src/continuation.rs)).
4. For a multi-account provider in `failover` mode, the target is the first
   declared account, so a client uploads with that account's credential. A
   provider in `balance` mode is refused, since its primary account rotates per
   request.

Clients cannot select an account per request. The gateway adds no header for a
reference: an inbound `anthropic-beta` value, including the Files API beta, is
already forwarded to Messages upstreams.

This rule also covers the shipped Responses tool-output reference, which today
reaches any Responses target. Tool-output references keep their existing
canonical representation so that trajectory digests of earlier turns stay
stable.

### Future extension

Gateway-managed uploads are not part of this contract. If added, they would
issue gateway identifiers that store the provider reference with a fingerprint
of the issuing target, as provider continuation does. The same affinity step
would resolve a gateway identifier to its recorded target and could then relax
rules 1 and 4. That needs its own admission review.

## Compatibility

- **Unrepresentable Messages sources:** these requests previously succeeded
  upstream with empty or mislabeled data. They are now refused, which is a
  visible failure in place of silent data loss. Rollback restores silent
  acceptance.
- **URL and payload fixes:**
  - A URL document bound for a Chat target previously reached the upstream as a
    URL inside `file_data`. It is now refused before dispatch.
  - Responses upstreams receive `file_url` in place of a URL in `file_data`, in
    message content and tool output.
  - A Messages URL document is projected as `application/pdf` in place of the
    invalid `application/`.
  - A Chat `file` part with both `file_id` and `file_data` previously dropped
    `file_id`. It is now refused.
  - Rollback restores each earlier outcome.
- **Newly accepted inputs:** plain-text documents, document titles and inbound
  Responses `file_url` were refused and are now accepted. A Messages target
  previously refused a named document and now carries it as `title`.
- **Newly refused or retyped inputs:**
  - A Responses `input_file` with several payloads previously kept `file_data`
    silently. It is now refused.
  - A Messages target previously received any URL document as a `url` source,
    which Messages reads as a PDF. A non-PDF or untyped URL document is now
    refused before dispatch.
  - An untyped URL file is now refused for Generate Content targets.
  - A Responses tool-output `file_url` previously parsed as
    `application/octet-stream`. It now takes the type of its URL path
    extension.
- **Rollback** restores each earlier outcome.
- **P2** turns current refusals into accepted requests. A client that worked
  before keeps working. Rollback restores the refusals.
- No persisted state changes. A canonical reference payload is a new serialized
  form and leaves existing trajectory digests unchanged.

## Verification

[Protocol conversion tests](../../../apps/bitrouter/src/gateway/model/protocol/tests.rs)
cover source admission, plain-text documents, URL media inference, titles and
file round trips;
[projection attribute tests](../../../apps/bitrouter/src/tests/model_projection_attributes.rs)
cover filename projection; and
[projection admission tests](../../../apps/bitrouter/src/tests/model_projection_admission.rs)
cover tool-output references. Phase P2 adds its parse, render and refusal cases
to these suites in the same change.
