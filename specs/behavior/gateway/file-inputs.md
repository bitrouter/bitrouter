# File inputs

This page covers file and document content in inference requests: message
content parts and tool-result parts on `/v1/chat/completions`, `/v1/responses`
and `/v1/messages`, and how they project onto Chat Completions, Responses,
Messages and Generate Content upstreams. Response-side media and citations keep
their adapter contracts. There is no file upload endpoint.

Every requirement on this page is shipped. The future extension at the end is
not part of the contract.

Vendor references: [Responses and Chat file inputs](https://developers.openai.com/api/docs/guides/file-inputs),
[Messages PDF support](https://platform.claude.com/docs/en/build-with-claude/pdf-support),
[Messages Files API](https://platform.claude.com/docs/en/build-with-claude/files)
and [Messages citations](https://platform.claude.com/docs/en/build-with-claude/citations).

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
| Provider file reference in tool output | — | `function_call_output` `input_file`/`input_image` `file_id` | — |

A Messages `source.type: content` document is refused.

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
  - an image other than `base64` or `url` inside `tool_result`
  - a document inside `tool_result`
  - a document carrying `context`, `citations` or a non-string `title`
  - a file in system content
- **Chat ingress:**
  - a file in system or developer content
  - a `file` part with neither `file_data` nor `file_id`
  - a `file` part carrying both `file_id` and `file_data`
- **Responses ingress:**
  - an `input_file` part carrying more than one of `file_id`, `file_data` and
    `file_url`
  - an `input_image` part carrying both `file_id` and `image_url`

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
- **Provider file references:** a reference renders as `file_id` on Chat and
  Responses targets and as a `file` source on Messages targets. It is refused:
  - on Chat targets for an image or audio reference, since Chat images and audio
    have no `file_id` form
  - in Chat and Messages tool results
  - on Generate Content targets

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
