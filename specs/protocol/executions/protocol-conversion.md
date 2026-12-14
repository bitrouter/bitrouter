# Protocol conversion in caller-addressed Executions

**Wire contract for `executions/1.0.0-beta.4`.** The [Executions specification](README.md) and [wire schema](wire.schema.json) define the transport and durable facts. The version is independent of the Cargo release number.

## Routing policy

Let X be the submitted `input.protocol` and Y the native protocol of an immutable deployment. The returned model output always uses X. Define **P** as the closed set `chat_completions`, `responses`, `messages`. Apply the policy to the ordered pair **(X, Y)**. The reverse direction needs its own permission. A target still has one published native protocol. This change does not create additional deployment identities, upstream endpoints or credentials.

| `protocol_policy` value | Permitted pairs |
|---|---|
| Omitted, or `{"mode":"all_compatible"}` | All nine pairs in P × P, including the three same-protocol pairs. This is the beta.4 default for both the route and the caller. |
| `{"mode":"same_protocol"}` | Exactly the three pairs where X equals Y. An incompatible feature can still disqualify a same-protocol request. |
| `{"mode":"allowlist","routes":{"responses":["responses","messages"],"messages":["messages"]}}` | Only Responses → Responses, Responses → Messages and Messages → Messages. All Chat inputs and Messages → Responses are excluded in this example. |

Publishers may set `input.configuration.document.protocol_policy` at [Control deployment publication](../control/README.md#deployments). Each target's pinned configuration supplies its upper bound, including targets resolved through policy or the active configuration. Callers may narrow it with a top-level `protocol_policy` on preflight and submission, including when using explicit targets. The effective set is the **intersection** of published and caller policies. Deployment capabilities, authenticated scope, model access, provider-state affinity and per-request representability further restrict that set. Missing policy on a historical **execution** retains its originally admitted semantics. A new beta.4 execution using an existing deployment defaults to all compatible pairs unless an explicit publisher or caller restriction applies. Operators requiring the old behavior must publish and select a `same_protocol` configuration before enabling beta.4.

`allowlist.routes` must be a nonempty object. Each key is a member of P and each value is a nonempty array of distinct members of P. Absent keys allow no destinations. There is no implicit diagonal, reverse edge, wildcard, transitive conversion, or preference implied by array order. Reject null, duplicate keys/members, unknown protocols, unknown modes and extra fields with HTTP 400 `invalid_request`. New protocols need explicit wire review. Published policy changes create a new revision. A request cannot widen a published revision or add a target to the authorized list.

For the same rank and eligible candidates, preserve existing routing order. A singleton target permits exactly one destination. For an explicit ordered list, preserve beta.3's all-target admission rule: reject the submission before sending if any listed target fails. For model/policy routing, filter candidates before selecting according to the published order. Automatic fallback remains subject to the existing safe-replacement rules. Changing X or Y never creates retry authority.

Keep the existing common configuration, route and admission-mode constraints on an explicit multi-target submission. Retain a full reference per entry: ordinal 0 under Messages and ordinal 0 under Responses identify different candidates. Never reinterpret an ordinal against X's protocol root. Discover eligible native roots for model/policy routing only within the authorized configuration. Respect explicit published ranks; for otherwise unordered roots at equal rank, prefer X, then the remaining roots in the fixed order `chat_completions`, `responses`, `messages`, preserving the order within each root. This tie-break adds no target outside the published route.

For example, submit this body to `PUT /v1beta/executions/ex_781` for an authorized Messages deployment. With the default publisher policy it permits just Responses → Messages for this request. A published `same_protocol` restriction would reject it. Before beta.4, [target admission](../../../apps/bitrouter/src/tenancy/executions/routing.rs) and [output protocol check](../../../apps/bitrouter/src/tenancy/executions/output.rs) both enforced a matching native protocol.

```json
{
  "spec_version": "executions/1.0.0-beta.4",
  "routing": {"targets":["dep_B@7"]},
  "protocol_policy": {"mode":"allowlist","routes":{"responses":["messages"]}},
  "input": {"protocol":"responses","body":{"model":"example/text","input":"Hello","max_output_tokens":128,"stream":true}}
}
```

## Admission and preflight

Operation: `POST /v1beta/executions/preflight` (wire schema `PreflightRequest`). Register the literal POST operation while preserving GET/PUT for an execution whose ID is `preflight`. Authenticate with submit authority. The body carries `spec_version`, `input`, one ordered list of 1–64 distinct immutable `routing.targets`, optional `protocol_policy` and the same request-shaping limits and semantic headers as submit. All targets must be in the caller's scope and compatible with the same route/model binding. Reject a malformed or unauthorized list as a whole using ordinary authorization/disclosure rules. Preflight never contacts a provider, claims an execution ID or reserves capacity.

For a valid authorized list, return HTTP 200 with one result per target in input order: `deployment`, `target_protocol`, `eligible`, and, for an ineligible pair, the stable admission error code below plus an optional allowlisted field path. This includes a list with zero eligible entries. Authentication, envelope and native input errors apply to the whole preflight. Do not return a successful empty list on control-plane unavailability. A client can submit the eligible subset. Preflight neither guarantees future availability nor authorizes dispatch.

Preflight may compare individually authorized deployments under different configurations for the same submitted route-model name. When submitting, choose a singleton or a list satisfying the common-binding rules above. Distinct published route-model names require separate preflights with the effective body for that route.

Use **one admission implementation** for preview and execution:

1. Validate the version and native X request, including semantic headers, model, tools and output limit. Resolve the authorized deployment revision as Y. Keep the submitted route-model binding and its exact ordinal. Never resolve a different seller or credential as a consequence of conversion.
2. Apply the directed policy and check the actual target's declared features, native dialect and state/credential restrictions. Parse X, then check representability in Y and that the requested client-visible output obligations have an implementation in X. Reject a meaningful field that the conversion would drop or change (for example stop sequences, tool choice or structured output constraints). Preserve existing shared-credential restrictions on provider-executed tools and provider-owned history. Default conversion permission grants no new capabilities.
   A target that forces upstream streaming (for example `openai-codex`) is eligible only for a streaming caller. If X asks for a buffered result, including by omitting `stream`, preflight and submit report `request_unrepresentable` before any send.
3. On first admission, submit repeats these checks before any possible upstream send. Freeze X, each eligible Y, published policy/revision, actual deployments, codec behavior revision and scoped request fingerprint with the admission. The caller policy and semantic headers participate in identity. Omitted/explicit default are equivalent; allowlist destinations are sets; target list order remains significant. For an already claimed ID compare using the original semantics: equivalent resubmission returns 303 with the original Location; different semantics yield 409 `id_conflict`. Neither outcome calls the provider. A change in authorization or target availability after preflight causes revalidation; there is no silent target substitution.

## Output and attempt evidence

Use the existing native inbound adapter for X, outbound adapter for Y, and per-generation stream decoder/encoder. The execution envelope stays SSE, including for a buffered model request. For same-protocol traffic retain valid native events, identifiers and extension semantics. For cross-protocol traffic return a faithful projection in X, with stable tool IDs, argument ordering, usage and a valid X terminal. A complete buffered success yields one terminal `output`; streaming success yields zero or more intermediate `output` events and one terminal `output`. Preserve distinctions such as refusal and output-limit completion. Never synthesize completed text or a successful tool call from EOF, a partial tool argument or a missing upstream terminal.

A post-admission failure terminates the model-output sequence with **one** outer SSE `execution_error` event in place of a successful terminal. Its payload carries `terminal:true`, `execution_id`, nullable `attempt_id`, and the structured error described below. Previously emitted content remains partial. The SDK exposes a typed terminal error for buffered and streamed consumers; a native HTTP relay maps it to the caller protocol's error response/event. No further model output follows either terminal. In both cases the committed `receipt` follows the terminal when available. Never wait for durable receipt persistence to flush a known terminal. A disconnected caller uses GET/feed by original ID; GET recovers facts, not missing model output.

For successful streaming, X determines the final native record carried as `output`: Chat's `[DONE]` after a validated completion, a Responses terminal such as `response.completed` or a valid `response.incomplete`, or Messages' `message_stop` after its stop reason. Classify native Y failure terminals before encoding X, including on the identity path. Emit the outer error instead of forwarding a second native end signal. Receipt revisions and source-evidence chunks never extend the publicly visible model stream.

For model or policy discovery, qualify the reached physical target with its exact credential against the retained native root. When the protected manifest has exactly one matching ordinal, use its immutable `deploy1_` reference in the pending and committed attempt. A private policy plan or ambiguous root membership that cannot prove a deployment identity uses the existing `observed1_` target identity. Historical receipts keep their recorded references.

Every new attempt records its **original deployment reference** and Y, its upstream outcome, validated finish reason and measured usage with provenance. Both live and recovered receipt builders must use the actual target binding. Beta.3 reconstructed ordered references using the inbound protocol in [receipt projection](../../../apps/bitrouter/src/tenancy/executions/projection.rs) and [possible attempts](../../../apps/bitrouter/src/tenancy/executions/output.rs). When X differs from Y that would name the wrong deployment.

The beta.4 receipt adds the submitted `input_protocol` and a required `presentation` with `protocol` (= X), `state` (`completed`, `failed`, `cancelled`, `unknown`) and a nullable structured `error`. Completed means Core produced the model result and its X terminal, without implying final consumer delivery. If an upstream rejection is the only cause, presentation is failed and its error is null. If projection itself fails, record its structured error there. Keep `attempts[].outcome`, `usage` and `finish_reason` grounded in Y. Add `target_protocol` and a nullable structured `upstream_error` to each attempt. Count receipt `output` progress from native Y as in beta.3; private capture chunks and generated X events cannot increase it. Receipt/view overall state represents the execution service result: `succeeded` requires a successful upstream outcome and a completed presentation; a proved presentation failure yields `failed` even if that attempt succeeded. Caller cancellation and unresolved send/crash retain their existing cancelled/unknown semantics. Missing measurements remain null. Public diagnostics must not contain content, raw error bodies, keys or account-bound handles.

**Independent reconciliation.** An authorized submitting service may opt into `source_evidence:true` in the submission. Require the separate `execution.evidence.read` permission scoped to the same owner, execution, attempt and deployment; reject an unauthorized request before dispatch. This option is part of request identity. On its private execution stream, `source_evidence` events carry an attempt-local contiguous sequence and the original native JSON body or SSE records from Y, before projection. Deliver them only to the authorized service; ordinary callers and public relays receive no such records. Recheck evidence authority before each private chunk. Preserve original entity bytes after HTTP content decoding (including SSE framing) as base64 chunks. Bound chunks to 64 KiB decoded and stream them with backpressure. The attempt receipt binds the byte count, SHA-256 over the concatenated decoded chunks, Y and a completeness flag. A validated provider terminal establishes the end of the evidence capture; a cut-off capture is marked incomplete. A digest alone never supplies missing usage, content or delivery. An opted-in service durably retains the observed bytes under its own data policy. GET/feed returns authorized receipt facts, not the raw body. If recording or transport fails, retain verified upstream facts and mark missing evidence explicitly. Include this option and disclosure rules in wire, SDK and fixture review.

Each evidence frame carries `execution_id`, `attempt_id`, zero-based `seq`, and `data_b64`. Emit all available evidence frames before the receipt, including frames retained after a presentation failure. For opted-in attempts the receipt's `source_evidence` contains `byte_count`, lowercase hex `sha256`, and `complete`; Y is the attempt's `target_protocol`. An unrequested capture is null. An incomplete capture describes the captured prefix; an incomplete consumer stream may also be shorter than Core's digest attests. Verify the bytes actually received against the scoped receipt before using them. Enforce configured byte/time limits on capture and draining. Source capture alone cannot prolong a generation beyond its execution limit or produce extra model-output events.

## Error contract

Use a structured error with `stage` (`admission`, `request_conversion`, `upstream`, `response_conversion`, or `execution`), stable `code`, safe `message`, and nullable `attempt_id` and `upstream_status`. Include an upstream HTTP status only when observed. Stages identify the origin of an observation; they do not assign commercial liability. Before acceptance errors use the versioned JSON error envelope. After the HTTP 201 SSE stream opens, errors use `execution_error` and the durable receipt; the outer HTTP status cannot be changed. If the stream is lost, the original ID remains authoritative.

| Observation | Wire result | Attempt, recovery and retry |
|---|---|---|
| Malformed envelope/policy; invalid native X body | 400 `invalid_request` for envelope/policy; 422 `invalid_native_input` for semantically invalid X. Stage `admission`. | Reject before claim/send. Authentication, ownership and stale-ID checks keep their existing status and precedence. |
| Pair disallowed; known request features cannot be represented on Y | 422 `protocol_not_allowed` at `admission`; 422 `request_unrepresentable` at `request_conversion`. Preflight returns these as per-target reasons. | Zero provider sends, no attempt or receipt on first rejected submission. A corrected request/eligible target may be submitted. |
| Internal encoder fault while rendering an otherwise admitted request | 500 `conversion_internal_error` before claim; after claim, terminal error with stage `request_conversion`. | Record zero sends if positively known. A codec fault cannot establish an upstream rejection or usage. Recover a claimed ID before retry decisions. |
| Provider 4xx/429/5xx, native terminal error (including HTTP 200), timeout, stall or disconnect | Stage `upstream`. Preserve the existing failure class, observed status and attempt ID. A provider 422 carries `upstream_status:422`; local incompatibility has no upstream status. | Preserve measured partial usage and actual finish or null. An invalid provider frame is `upstream_invalid_output`; an unsupported **valid** Y frame follows the next row. An unresolved send stays unknown. |
| Valid Y output cannot be expressed in X, or output encoder fails | Stage `response_conversion`; `output_unrepresentable` for a valid unsupported item, `conversion_internal_error` for an encoder fault. Terminal error even after partial text. | Keep provider outcome, status and usage independently. A successful upstream can have failed presentation. If necessary, continue bounded source observation for the receipt; unobserved facts remain unknown. Never dispatch again solely to repair presentation. |
| Cancel, transport loss to the caller, failure to persist the receipt | Use the existing cancel/fence and original-ID recovery rules. A transport loss may prevent delivery of either terminal event. | A closed downstream socket alone proves neither upstream failure nor zero usage. No new execution ID, alternate vendor, or protocol downgrade on an ambiguous send. |

For a failed upstream attempt use these wire codes at stage `upstream`. A provider 400, 413, 422 or explicit native policy rejection is `upstream_rejected`; 429 is `upstream_rate_limited`; other non-success statuses and valid native failure terminals are `upstream_error`. A breached response deadline, lack of progress past the configured floor and a broken/prematurely ended native stream are respectively `upstream_timeout`, `upstream_stall` and `upstream_disconnect`. A present malformed native payload is `upstream_invalid_output`. Keep the beta.3 failure observation classes for existing readers of stored facts: use `request_rejected` for a provider rejection, the corresponding timeout/stall/disconnect class, and `upstream_error` for the other provider codes. A local conversion fault after admission is a `platform_fault`, with its stage and code preserved separately. Existing tenant/tool restrictions still return their existing admission codes. Error codes alone never authorize another attempt.

If an upstream failure and a projection error are both known when emitting the terminal, report the upstream cause and retain the projection error in `presentation.error`. If a second cause becomes known while draining Y after a terminal, record it in the receipt (a later revision if already committed). Emit no second terminal. A conversion diagnostic always has `upstream_status:null`; an independently observed status on an upstream failure belongs to its own error. Record a post-claim request-conversion fault before any send as a failed execution with zero attempts, `attempt_id:null`, a platform failure and the structured cause in `presentation.error`.

For example, a provider 422 produces this `execution_error` payload after acceptance. The attempt fails, its finish reason is null without a validated native terminal, and GET recovers the same upstream cause.

```json
{
  "terminal": true, "execution_id": "ex_781", "attempt_id": "a1",
  "error": {"stage":"upstream","code":"upstream_rejected","message":"Upstream rejected the request.","attempt_id":"a1","upstream_status":422}
}
```

By contrast, the following **selected receipt fields** describe a verified Messages success that could not be represented in Responses. The terminal event carries the presentation error. The full receipt also carries the original timestamps, usage observation, owner and revision.

```json
{
  "state": "failed", "input_protocol": "responses",
  "presentation": {
    "protocol": "responses", "state": "failed",
    "error": {"stage":"response_conversion","code":"output_unrepresentable","message":"Cannot represent an upstream output item.","attempt_id":"a1","upstream_status":null}
  },
  "attempts": [{"attempt_id":"a1","deployment":"dep_B@7","target_protocol":"messages","outcome":"succeeded","finish_reason":"stop","upstream_error":null}]
}
```

## Compatibility and conformance

Coordinate the wire schema, DTOs and SDK readers/writers before enabling the new writer. A beta.3 peer rejects beta.4 explicitly. One installation serves one active beta. Drain old submissions and in-flight streams, record outstanding IDs and preserve original evidence bytes, fingerprints and deployments across upgrade. New claims record their admission wire revision. For pre-beta.4 claims, the original wire revision can be unknown. A missing presentation/evidence fact reads as unknown (a missing historical protocol stays null if it cannot be derived from its immutable deployment). Use the original comparison for retries of old IDs. Never rerun old records through a newer converter to manufacture evidence. Rollback requires a compatible store or isolated restore with custody of outstanding IDs.

| Case | Observable obligation on an authorized loopback client and counted upstream |
|---|---|
| X01 | All nine X/Y pairs, buffered and SSE text, under the default. Parse output as X, observe exactly one native Y send and verify the original target in the receipt. |
| X02 | Same-protocol admits only the diagonal; directed allowlist rejects the reverse; caller cannot widen publisher. Invalid or empty policies cause zero sends. |
| X03 | Preflight a mixed compatible/incompatible list with no dispatch. Submit the rejected singleton or a no-longer-authorized selection; observe refusal before send. |
| X04 | Preserve supported client tool call IDs, order and streamed argument fragments; reject an unsupported stop/tool/state requirement before effects. |
| X05 | Distinguish local 422 from provider 422, provider 429/5xx/HTTP-200 failure, malformed provider data and timeout. Assert stage, attempt cardinality, native status and measured usage. |
| X06 | Inject a valid but unrepresentable Y result before/after a partial output and an encoder fault. Assert failed presentation, independent upstream success/usage when verified, one terminal error, zero redispatch. |
| X07 | Lose the stream before terminal and after terminal/before receipt. Test duplicate PUT, ID conflict, GET/feed recovery, cancellation and unresolved sends. One possible send never becomes a second execution. |
| X08 | Verify the authorized evidence byte count/digest against captured Y, reject wrong target/cross-owner access, detect truncation and exercise same-protocol regression and historical receipt recovery. |
