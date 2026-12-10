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

On a Responses-to-Responses tool turn, an assistant reasoning item with full
inline `reasoning_text` content can accompany the call and its result. Core sends
the ordered text parts and summary without the provider item ID. Encrypted items
still require proof of origin, and a summary alone cannot supply the full text.

The successful complete-body parser shares Core's existing Responses
terminal/ID validation and response-error classification, including observed
Chat usage on malformed output. A raw object projection is not evidence of a
successful response. Failed, pending or unidentified Responses bodies cannot
enter the documented successful conversion path.

Decoders and encoders are stateful per generation. Tool identities, argument
fragments, content ordering, trailing usage and native termination follow the
same implementation as ordinary gateway calls. EOF without a validated
terminal does not establish successful delivery. Applications must inspect the
terminal outcome and retain their existing delivery/error lifecycle.

The library starts no network operation and owns no runtime, credential
selection, tenancy, routing, pricing or billing. Selected-target compatibility
and account-bound replay authorization stay with Core or the embedding owner.
Protocol-level admission is not a promise that a remote provider will accept
the request. Native execution success and downstream conversion/delivery
success remain separate facts.

## Compatibility

The extraction preserves existing supported conversions and refusals in both
directions. It adds a standalone Rust consumer surface; it does not add native
same-protocol passthrough, expand cross-protocol representability or change
provider feature support. Existing stored data and HTTP clients require no
migration, and reverting the extraction changes no wire contract or storage.

Coverage: [standalone public codecs](../../../crates/bitrouter-protocol/tests/public_codecs.rs),
[native codec regressions](../../../crates/bitrouter-protocol/src/protocol/),
and [Core conversion matrix](../../../apps/bitrouter/src/gateway/model/protocol/tests.rs).
