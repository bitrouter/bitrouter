# File inputs

This page covers file and document content in inference requests: message
content parts and tool-result parts on `/v1/chat/completions`, `/v1/responses`
and `/v1/messages`, and how they project onto Chat Completions, Responses,
Messages and Generate Content upstreams. Response-side media and citations keep
their adapter contracts. There is no file upload endpoint.

Each requirement is marked **shipped** or **proposed**. A proposed requirement
is the approved direction and is not implemented; until it ships, the current
outcome stated beside it applies. Phases P1 and P2 order the proposed work.

Vendor references: [Responses and Chat file inputs](https://developers.openai.com/api/docs/guides/file-inputs),
[Messages PDF support](https://platform.claude.com/docs/en/build-with-claude/pdf-support),
[Messages Files API](https://platform.claude.com/docs/en/build-with-claude/files)
and [Messages citations](https://platform.claude.com/docs/en/build-with-claude/citations).

## Canonical file part

Every accepted file becomes one canonical file part with an IANA media type, one
payload and an optional filename. The payload is inline base64 bytes, a URL the
upstream fetches, or (proposed, P2) a provider file reference. The gateway does
not decode the bytes, and never fetches a URL to inline it. A media type other
than image, audio or video requires the file-input capability when a route is
chosen ([capability projection](../../../apps/bitrouter/src/gateway/model/capabilities.rs)).

## Accepted wire forms

| Form | Chat Completions | Responses | Messages | Status |
| --- | --- | --- | --- | --- |
| Inline data | `file.file_data` data URL | `input_file.file_data` data URL | `document`/`image` `source.type: base64` | shipped |
| URL | none in the vendor protocol | `input_file.file_url` | `source.type: url` | Messages shipped; Responses proposed (P1), refused today |
| Plain-text document | — | — | `source.type: text` | proposed (P1), refused today |
| Provider file reference in message content | `file.file_id` | `input_file.file_id`, `input_image.file_id` | `source.type: file` | proposed (P2), refused today |
| Provider file reference in tool output | — | `function_call_output` `input_file`/`input_image` `file_id` | — | shipped |
| Custom-content document | — | — | `source.type: content` | refused |

An inbound Responses `file_url` carries no media type. The adapter infers it from
the filename extension, otherwise it records `application/octet-stream`, which
only a Responses target accepts (proposed, P1). A Messages `text` source becomes
an inline `text/plain` part; a Messages target renders it back as a `text`
source, because Messages base64 sources carry only PDF (proposed, P1).

## Refusals

The following are refused before any upstream attempt with HTTP 400
`model_conversion_incompatible` and a conversion report naming the location:

- **Shipped:** a Messages image or document source other than `base64` with
  `data` or `url` with `url`; a `file` image inside a Messages `tool_result`; a
  document carrying `title`, `context` or `citations`; a file in Chat system or
  developer content or in Messages system content; a Messages document inside
  `tool_result`; a Chat `file`
  part or Responses `input_file` part whose payload is not `file_data`; a Chat
  `file` part carrying both `file_id` and `file_data`.

An unrecognized source kind is never read as empty inline data.

## Cross-protocol projection

Inline data projects across all four upstream protocols. Images and documents
are distinguished by media type: `image/*` uses the target's image form, other
types its file or document form.

- **Filename (shipped):** Chat and Responses targets retain the filename of a
  non-image file. Messages and Generate Content targets refuse a named file.
  Proposed (P1): a Messages target carries the filename as the document
  `title`, and an inbound Messages `title` becomes the filename; a Generate
  Content target still refuses it. `context` and `citations` stay refused across
  protocols.
- **URL on Responses targets (shipped):** a URL file renders as `file_url`.
- **URL on Chat targets (shipped):** a URL document, in message content or tool
  output, is refused because Chat file parts have no URL form. Image and audio
  URLs keep their own part types.
- **URL from Messages (shipped):** a Messages URL document carries no media
  type and is recorded as `application/pdf`, the only type Messages accepts for
  URL documents.
- **URL on Generate Content targets (shipped):** a URL renders as `fileData`; a
  URL file from Generate Content refuses projection to another protocol.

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

- **Unrepresentable Messages sources (shipped):** these requests previously
  succeeded upstream with empty or mislabeled data. They are now refused, which
  is a visible failure in place of silent data loss. Rollback restores silent
  acceptance.
- **URL and payload fixes (shipped):** a URL document bound for a Chat target
  previously reached the upstream as a URL inside `file_data`; it is now refused
  before dispatch. Responses upstreams receive `file_url` in place of a URL in
  `file_data`. A Messages URL document is projected as `application/pdf` in
  place of the invalid `application/`. A Chat `file` part with both `file_id`
  and `file_data` previously dropped `file_id`; it is now refused. Rollback
  restores each earlier outcome.
- **P1 and P2:** these turn current refusals into accepted requests. A client
  that worked before keeps working. Rollback restores the refusals.
- No persisted state changes. A canonical reference payload is a new serialized
  form and leaves existing trajectory digests unchanged.

## Verification

[Protocol conversion tests](../../../apps/bitrouter/src/gateway/model/protocol/tests.rs)
cover source admission and file round trips;
[projection attribute tests](../../../apps/bitrouter/src/tests/model_projection_attributes.rs)
cover filename projection; and
[projection admission tests](../../../apps/bitrouter/src/tests/model_projection_admission.rs)
cover tool-output references. Each proposed phase adds its parse, render and
refusal cases to these suites in the same change.
