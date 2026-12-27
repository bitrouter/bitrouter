# BitRouter Registry v1

Status: **normative beta protocol, `registry/1.0.0-beta.8`.**

The qualified identifier names this contract. Its wire fields retain integer
`version: 1` and unqualified `spec_revision: 1.0.0-beta.8`; no second
independently editable contract discriminator is added.

Date: 2026-12-25. Wire version: **`"version": 1`**.

MUST and MUST NOT express mandatory requirements; SHOULD expresses a recommended
practice with a justified exception; MAY expresses an optional behavior. The
[conformance requirements](conformance.md) define observable outcomes for
implementations. The [structural schema](registry.schema.json) complements the
semantic rules; it does not replace identity, ownership, compatibility, or
execution checks. The [worked examples](examples/README.md) are informative
synthetic examples. Publication of this contract does not assert implementation
availability in a particular release.

Beta 8 publishes one rolling document per major and adds source-only manual
references. A reader can process compatible later revisions without a software
upgrade. Breaking changes remain possible in beta. See [compatibility](#31-version-lifecycle),
[migration](#34-migration-to-the-major-stream) and the
[provider synchronization guide](synchronization.md). The guide covers both
scheduled feed checks and manual updates by people or agents.

## 1. Scope and decisions

The registry has two independently maintained model views:

| View | Meaning | Authority over membership |
| --- | --- | --- |
| `models` | The rolling, curated selection for automatic routing | Explicit curation policy and validated discovery evidence |
| `providers[].models` | A provider's inventory, including active models outside the curated selection | That provider's feeds and explicit maintainer overrides |

Removing an entry from `models` MUST NOT remove, suspend, rename, or change the
price of a provider model. Discovering a provider model MUST NOT automatically
promote it into `models`. A provider inventory does not need to resolve every
entry against the current curated selection.

The other decisions are:

1. Protocol identifiers describe wire protocols: `chat_completions`, `messages`,
   `responses`, `decisions`. Vendor names remain valid provider/model identity
   components, but `openai` and `anthropic` are not v1 protocol identifiers.
2. Model identity, model classification, operation, wire protocol, modalities,
   and billing are separate concepts. No one field implies the others.
3. Provider inventory membership does not require known pricing or a locally
   implemented adapter. Cataloguing, invoking, automatic selection, and pricing
   each have separate eligibility checks.
4. A feed is a bounded declarative import, with explicit mapping and credentials.
   A provider can use its own listing for membership and another feed for prices.
5. Readers accept additive data, preserve unfamiliar information when rewriting,
   and execute only semantics they understand.
6. Verified provider-to-model bindings use explicit `canonical_id` values from
   OpenRouter's model identity vocabulary, independently of curated membership.
   Registry input errors are recoverable errors, never reasons to crash a host.

This specification covers model/provider YAML sources, deterministic JSON
artifacts, feed reconciliation, and their consumer contract. It does not revise
agent/runtime records, inference request/response formats, account entitlements,
or the learned router's scoring algorithm. Native decision request/response
semantics are defined by the wire contracts referenced in section 5.

## 2. Files and the versioned document

The source paths stay in place; model/provider artifacts gain an explicit major
version directory:

| Path | v1 content |
| --- | --- |
| `registry/registry.yaml` | Required source root: `version: 1`, `spec_revision: 1.0.0-beta.8`, UTC `as_of`, and source-only `identity_source` (section 10.1) |
| `registry/models/<vendor>.yaml` | Sequence of curated model records |
| `registry/providers/<provider>.yaml` | One provider record, including source-only sync configuration |
| `registry/model-discovery.yaml` | Curation policy; never provider inventory policy |
| `registry/model-identities.yaml` | Source-only OpenRouter identity evidence and verified provider bindings; not a recommendation list |
| `dist/registry/v1/registry.json` | One public document containing both lists |

The source root versions the whole model/provider source tree; individual YAML
files do not repeat it. Agent/runtime sources and artifacts keep their existing
contract and are not implicitly declared v1 by this manifest.

The public document has this envelope (example contains no records):

```json
{
  "version": 1,
  "spec_revision": "1.0.0-beta.8",
  "as_of": "2026-10-22T00:00:00Z",
  "requires": [],
  "data": {"models": [], "providers": []}
}
```

`version`, `spec_revision`, `as_of`, and `data` are required. `requires` defaults
to an empty list. `data` is an open object with required `models` and `providers`
arrays, including when empty. This is a registry document, not an inference
`/v1/models` response. The logical lists have independent maintenance policies
but are published, fetched, validated, and cached as one unit.

There is no embedded digest or cross-file join protocol. A publication report
identifies its exact output by SHA-256 of the complete UTF-8 file bytes. Readers
do not need to recreate a serializer to verify admission. Publishers MUST emit
identical bytes for identical source inputs using the same build configuration;
sorting and formatting are producer choices, not reader semantics. Array order
is insignificant except where explicitly defined, such as interface preference.

`as_of` is the explicit evaluation time of the document's content revision,
copied from the source manifest. An unchanged check retains it under section
9.3; a changed candidate MUST NOT move it backward from the accepted baseline.
Each sync evaluates lifecycle/curation at fresh explicit UTC before deciding
whether content changed. An offline build instead uses stored `as_of`, never
the builder's wall clock, and remains identical across an expiry boundary.
Readers enforce explicit expiries against current UTC even with an old `as_of`.

Readers MUST validate the whole document before replacing their current view.
Truncated/invalid input, unsupported versions, and incompatible beta revisions
leave the previous valid document intact. Partial updates are invalid. Packaged
fallback and disk caches obey the same admission rule.

V1's bounded public-document profile permits at most 32 MiB of decoded UTF-8
JSON, at most 1,000,000 scalar/container values, and nesting depth 64 (the root
is depth zero). Numeric literals and parsed monetary decimal strings have at
most 128 characters, absolute decimal exponent at most 308, and finite binary64
magnitude; rates within this range are still interpreted and calculated exactly,
never rounded through binary64. Known integer fields are exact mathematical
integers in their declared range, at most 18446744073709551615 unless a smaller
bound is specified. Equivalent integral spellings such as `1.0` and `1e3` are
accepted. Producers must stay within this profile, including optional metadata;
readers reject excess normally before evaluating schemas/arithmetic. Future
larger resource profiles require explicit compatibility treatment.

JSON duplicate object keys are invalid. YAML must be representable as JSON:
string mapping keys, no explicit tags or non-finite numbers, and no duplicate
mapping keys. Source YAML uses JSON scalar resolution: quoted scalars are
strings; unquoted JSON boolean, null and numeric literals retain those types;
other plain scalars are strings. Empty scalars are null. YAML aliases may share
values but have no identity semantics and must satisfy expanded resource bounds.
Optional known fields are omitted for unknown information; `null` is invalid
in those fields unless explicitly permitted. Unfamiliar optional fields remain
opaque JSON, including nulls; readers must not assign known-field semantics by
matching a name at an unrelated location. Empty arrays mean an
explicitly empty set, not an unknown set. Strings are case-sensitive unless a
field says otherwise. Dates use `YYYY-MM-DD`; timestamps use UTC RFC 3339 with
`Z`. All expiry comparisons use UTC, independent of the reader's timezone.

## 3. Compatibility and extension rules

### 3.1 Version lifecycle

`version` is an integer compatibility major. Missing, non-integral, or unsupported
values reject the artifact; there is no v0/unversioned fallback in the v1 reader.
`spec_revision` identifies a revision of this contract, independently of the
catalog snapshot. Its major MUST match `version`.

A v1 beta reader MUST admit any syntactically valid unqualified SemVer with
major 1 to its single decoder, including earlier and later prereleases, stable
revisions and build metadata. It MUST retain the received revision. Apply the
same structural, semantic and required-feature checks to every candidate,
including caches and bundles. Reject malformed revisions, a different major or
an incompatible core without replacing the last good document. Never infer
defaults from revision ordering.

Beta publishers SHOULD make additions safely ignorable. They MAY break
compatibility with an explicit revision increment and migration. Incompatible
semantics with otherwise valid shapes MUST require a new feature that old
readers cannot satisfy. Beta readers need no parallel legacy decoder.

After the first stable release, stable readers admit older and newer stable
`1.x.y` revisions. Both forward and backward compatibility are mandatory.

- Optional fields, new named values, and new optional feature definitions may
  be added with safe old-reader behavior.
- Existing field types, units, identity rules, default values, and meanings
  MUST NOT change. New fields MUST NOT become universally required in v1.
- A deprecation is documentation, not permission to remove a stable v1 field.
- Incompatible required core semantics require version 2. A new optional
  interface can instead be isolated with the feature mechanism below.

Old snapshots becoming editorially obsolete is a data lifecycle change, not a
schema break. Reusing an old identifier for a different model is a break.

### 3.2 Open data, explicit execution

All objects are open to additional members. All named vocabularies in this
specification are open string sets, including protocol, operation, model type,
protocol profile, question type, modality, capability, lifecycle status, auth
kind, billing kind, and feed kind.
Unknown is different from malformed: a string with an unfamiliar value is
unknown; an object where a string is required is malformed.

| Unfamiliar value or field | Required reader behavior |
| --- | --- |
| Optional metadata field | Accept; ignore for decisions it does not understand |
| Model type | Preserve; do not assume it is a language model; type-based selection cannot match it |
| Protocol, operation, or protocol profile | Preserve the interface; exclude it from invocation unless a registered adapter explicitly supports that triple |
| Decision question type | Preserve; do not send a request requiring it through a codec/converter that lacks its semantics |
| Additional input/output modality | Preserve; a request needing that modality cannot use an adapter that lacks it |
| Capability | Preserve; never count it as proof of another capability |
| Provider/model status | Preserve; only the exact known `active` status is eligible |
| Auth/access kind or required handler | Disable that provider's invocation until understood; no auth fallback |
| Price kind, meter, or applicability condition | Price unavailable for the affected interface; never zero or a cheaper fallback |
| Feed/auth/pagination/transform kind | Do not run that feed; do not reconcile removals from it |

`requires: [<feature-id>, ...]` is available on envelopes, providers, model
records, interfaces, prices, and feeds. These lists are unordered and unique;
they declare semantics the reader MUST implement before using the containing
object. Requirements are inherited by children. An unsupported envelope
requirement rejects that artifact; an unsupported provider requirement disables
that provider; an unsupported model/interface requirement disables only that
model/interface. An unsupported price requirement blocks pricing, not catalog
retention. An unsupported feed requirement blocks that feed, not unrelated feeds.

Feature IDs are stable strings, such as `pricing.metered.v1`. A required feature
is a declaration of built-in reader support, never a URL to fetch code from.
New fields that constrain credentials, request interpretation, route eligibility,
or billing MUST either have harmless behavior when ignored or carry a new
requirement at the smallest affected scope. Writers MUST NOT hide mandatory
restrictions in an unknown optional field. Unrecognized executable discriminants
already fail closed by the table; `requires` also protects changes to otherwise
recognized objects.

Parsers, sync writers, builders, and caches that reserialize data MUST preserve
unknown fields and raw unknown values at every nesting level, including opaque
interfaces and prices. A read-only consumer may project only known fields into
its execution view, but a cache MUST retain the complete document. Source lint
SHOULD warn about unfamiliar spellings to catch typos without making the reader
vocabulary a closed enum. Private descriptive extensions SHOULD live under
`extensions`, keyed by a reverse-domain namespace.

The identity ledger is source-only. The documented source-only containers
(`auto_sync`, `sync`, `defaults`) are excluded from public artifacts as a whole.
Their unknown members remain intact
in source rewrites; this exception does not permit dropping unfamiliar members
of published records or cached documents.

A malformed known field is a validation error, not a compatibility extension.
The publisher MUST reject an invalid build. A runtime MUST reject an invalid
new document and retain the last valid document. Merely unsupported records remain in
the parsed document with diagnostics and disabled execution; they are not invalid.

### 3.3 Recoverable errors and upgrade guidance

Every failure caused by registry input or forward incompatibility MUST be
returned as an ordinary structured error. Parsing, validation, mapping, identity
lookup, compatibility negotiation, and price resolution MUST NOT panic, abort,
terminate the daemon, or use an unchecked assumption about catalog contents.
Unknown enum strings and malformed/oversized/deeply nested input are included;
parsers must enforce bounded sizes/depth and numeric precision/exponent budgets
before schema evaluation or exact arithmetic can exhaust resources. Library
validation failures must not bypass this boundary. This is not
a claim to recover from an unrelated internal program defect or a killed process.

Diagnostics contain a stable code, affected artifact/provider/model/interface,
field path where applicable, observed version/profile/feature, supported values,
and a recovery hint. Codes include `registry.unsupported_version`,
`registry.unsupported_revision`, `registry.unsupported_interface`,
`registry.unsupported_feature`, `registry.invalid_data`, and
`registry.pricing_unavailable`. Compatibility errors MUST recommend upgrading
BitRouter or using a registry revision supported by the installed version. Do
not claim that an available upgrade implements a feature without evidence.
Malformed source or missing credentials also identify the actual corrective
action; repeatedly refreshing the same incompatible data is not recovery.

A refresh failure retains the last complete valid document for the selected
source without refreshing its evidence timestamp. With no previous document,
try an eligible compatible bundled document; if none is usable, the registry
view remains empty. The host remains alive with
explicitly configured usable routes and its diagnostic/control surfaces.
Requests requiring unavailable registry routes receive a normal error response.
An explicit request for an unsupported interface returns an error with upgrade
guidance; it does not silently reroute to another operation. Known independent
routes continue to work. Harmless unknown optional metadata needs no warning.

One-shot validation/sync commands may return a normal nonzero exit status with
diagnostics; this is not a crash. The long-running host must contain the error
at the refresh/request boundary. Do not use a blanket panic catcher to disguise
internal bugs as compatibility errors. Conformance tests must assert process
survival and continued service, not just that deserialization returns `Err`.

### 3.4 Migration to the major stream

Upgrade readers that pin a prerelease before switching publishers. A historical
default containing a revision directory will stop updating and may return 404.
Switch custom pins deliberately to the major URL or an immutable snapshot.
Never import cache entries belonging to another URL. Keep one living spec,
schema, decoder and document per major. Use Git history for old snapshots.

Replace the legacy singular `auto_sync.feed` and any `agentic` declaration with
the array in [section 8](#8-provider-sync-feeds). Verify each reference against
the provider, region and product. Remove any old automatic ownership explicitly
when retiring an adapter. Never transfer it to a manual entry.

Sources predating beta 7 MUST explicitly remove feed `checkpoint`, inventory
`missing_runs`/`minimum_missing_hours`, and offer `sync.last_seen_at`,
`sync.missing_since` and `sync.missing_runs`. Source validation rejects
these obsolete fields at these exact paths with migration guidance, before
fetching; silently ignoring old delay controls would accelerate withdrawal.
These are removed known fields, not a blanket restriction on unknown extensions.
Keep ownership, native offers, identity history, prices and existing evidence
times. Discard old operational history rather than moving it to another store.

Migrating a snapshot feed explicitly accepts one-complete-snapshot withdrawal;
select `merge` instead if its completeness/authority cannot justify that rule.
Migration itself does not withdraw any offer: a fresh sync and all gates
are still required. Changing the public `spec_revision` is a content revision
and updates `as_of`; it MUST NOT restamp unchanged model evidence. Existing
evidence times remain the baseline without claiming they were originally change
times. A revision label alone never enables a new behavior.

## 4. Identity and the two catalogs

### 4.1 Curated model record

| Field | Contract |
| --- | --- |
| `id` | Required canonical ID from the independent identity ledger below; unique across `models` |
| `name`, `description`, `family` | Optional display/grouping strings; not identity or ordering rules |
| `model_types` | Optional unique string array; e.g. `language`, `decision`, `image_generation`, `audio_generation`, `video_generation`, `embedding`, `reranking` |
| `input_modalities`, `output_modalities` | Optional unique arrays of known model-level facts; not endpoint support guarantees |
| `max_input_tokens`, `max_output_tokens`, `context_window` | Optional positive integers; combined context is not inferred from either separate limit |
| `release_date`, `knowledge_cutoff`, `open_weights` | Optional verified facts; `open_weights` is a boolean |
| `benchmarks` | Open object keyed by benchmark/version; results retain harness, configuration, measurer, date, and source provenance |
| `curation` | Required object described below |

For a model with an established OpenRouter correspondence, the canonical ID is
the exact `data[].id` of its underlying model in OpenRouter's full model list.
The [OpenRouter response](https://openrouter.ai/docs/api/api-reference/models/list-all-models-and-their-properties)
also exposes `canonical_slug`; that is recorded as optional source evidence,
not silently substituted for the chosen public `id` vocabulary. This is a
BitRouter normalization decision, not a claim that OpenRouter IDs are immutable.

IDs are preserved exactly, with a nonempty namespace and model portion separated
by `/`, no whitespace/control characters, and no reserved `~native/` namespace.
Do not lowercase, strip suffixes, or manufacture IDs by concatenation alone.
The namespace determines the source model filename stem. Provider-routing
variants such as `:free` or `:nitro`, and moving `latest` aliases, cannot establish
model equivalence merely by stripping their suffix; their underlying model
requires a verified explicit binding. Incompatible model revisions stay distinct.

`registry/model-identities.yaml` is a sequence of records with required
`canonical_id`, `source_url` (the OpenRouter catalog), and `observed_at` (UTC
timestamp), optional `canonical_slug`, and optional `bindings`. Each binding is
`{provider, provider_model_id, source_url, verified_at}`: an exact native offer
and evidence that it is the same model. Canonical IDs and bound native pairs
are unique in this ledger. Runtime providers need no live OpenRouter lookup to run.
Identity discovery uses the full OpenRouter catalog independently of curated
family/retention filters. Failed or partial discovery preserves previous evidence.
New verified identities and bindings are staged with affected provider records;
publication validates that complete source transaction before replacing the
public document. An identity discovery failure does not prevent staging an unbound
native offer from a successful provider feed, but the global identity audit in
section 10.1 must pass before any sync candidate is published.

This ledger includes identities outside `models` and retains historical verified
bindings when OpenRouter delists a model or discovery fails. Its sync does not
delete provider inventory. A changed upstream ID or conflicting binding requires
an explicit reviewed migration; never silently repoint an old ID to a different
model. A reviewed migration moves the current binding atomically and retains
the previous mapping in Git history; it does not create two current ledger
bindings for one native offer. Historical evidence alone does not validate a
current published ID.
Every canonical ID referenced by the candidate document must exist in the
full OpenRouter response fetched for that publication run. A delisted ID blocks
publication pending reviewed resolution; it does not delete provider inventory
or invalidate a previously admitted runtime snapshot retroactively.
The ledger is source-only; provider artifacts materialize the bindings needed
for routing, so consumers do not need a third network artifact.

If no reliable OpenRouter correspondence exists, omit `canonical_id` from the
offer and keep its native identity. This revision does not invent a substitute
OpenRouter ID. Such offers remain usable through explicit provider/native routes
and user-defined candidate sets. They do not enter the default curated vocabulary
until a canonical identity is established.

`curation` contains required `reason` (nonempty string), `source_url` (HTTPS
evidence), and `checked_at` (UTC timestamp), and optional `expires_at` (UTC
timestamp). Absence of `expires_at` means no scheduled editorial removal, not
permanent upstream availability. Only verified, currently useful models enter
this list. Inclusion is a routing recommendation, not proof that any particular
account can invoke the model.

A multimodal model expresses multiple modalities. It need not acquire a new
exclusive `type: multimodal`. A model may have both `language` and `decision`
types; those labels alone grant neither operation. A decision result's modality
may be `structured`, rather than pretending it is generated prose.

### 4.2 Provider and provider model records

The provider has required `name`, `status`, and `models`. `name` equals the
filename stem, matches `[a-z0-9][a-z0-9_-]*`, and is unique. The generated `id`
duplicate is removed; `name` is the only provider identity field.

Optional `display_name` is a string; `metadata` and `contact` are descriptive
open objects; `submitted_at` is a UTC timestamp; `community` is a boolean
(default false); `doc_url` is an HTTPS URL. `weight` is a positive finite number
(default 1), a relative hint only for policies that explicitly use it. Provider
`kind` is an optional open string: `first_party`, `aggregator`, and `local` are
descriptive labels, never auth or capability evidence. An unknown kind receives
no kind-based preference. `api_base` is an optional absolute HTTPS API prefix,
without userinfo or fragment. An interface may override it with `base_url`.

Optional `access` defaults to `api_key` and specifies credential acquisition:
`api_key` permits explicitly supplied credentials; `local_oauth` and `local_pkce`
require a registered local OAuth or PKCE login handler and user consent;
`private` requires explicit local provider registration and authorization and is
never automatically enabled from registry data. Unknown access values disable
invocation until understood. This is separate from `auth`, which specifies how
an acquired credential is used. There is no redundant `required_config` list:
authentication, acquisition policy, and a resolved endpoint are the concrete
prerequisites. New execution restrictions need a scoped `requires` feature.

`status` is required: `active`, `staging`, `suspended`, `withdrawn` are known.
Only `active` permits invocation. An active provider MAY temporarily have an
empty inventory; it then offers zero static routes. Sync never changes provider
status merely because the curated list or a fetched inventory becomes empty.

`auth` must resolve before invocation. `none`, `bearer` with `env`, and `header`
with `env` and `header` use the concrete header/env rules in section 8.2. Optional
`extra_headers` is a public string-to-string header map, subject to the same
collision and HTTP validation rules. No provider-name credential inference is
permitted. Local credentials may override the declared env binding explicitly;
feed credentials never inherit that override.

`{kind: oauth|native, handler: <string>, params: <object>}` requires a registered
handler. Its stable handler identifier names a separately documented credential,
parameter, transport, and entitlement contract. Missing/unknown handlers or
unsupported handler parameters disable invocation; no generic OAuth/native
fallback is defined. Local handler setup must establish its account entitlement.
Subscription invocation also requires explicit user opt-in. An absent `auth`
is unknown and disables invocation unless explicit local configuration resolves
it; `none` is the only unauthenticated declaration. The same prerequisite rules
apply to manually selected and automatically selected routes.

Each provider model contains:

| Field | Contract |
| --- | --- |
| `provider_model_id` | Required nonempty upstream string, preserved exactly, including case and slashes |
| `canonical_id` | Required whenever a verified current OpenRouter correspondence exists; otherwise absent; independent of `models` membership |
| `status` | Required; same known vocabulary as provider status; active means advertised as callable, not necessarily recommended |
| `name`, `description`, `model_types` | Optional provider-local metadata |
| `interfaces` | Required ordered array; may be empty when endpoint support is unknown |
| `available_until` | Optional UTC timestamp: upstream retirement, not editorial expiry |
| `upstream_lifecycle` | Optional raw lifecycle label, e.g. an upstream's still-callable `deprecated` |
| `availability` | Optional provenance: `source_url`, `checked_at`, and `scope` (`public` or `account`) |
| `sync` | Source-only ownership/observation data, defined in section 9 |

A feed may explicitly unwrap a documented resource-name prefix under section
8.3 to obtain the upstream generation model ID. This does not permit case
changes, alias guesses, or rewriting an already stored native offer.

The storage identity is **(provider name, provider_model_id)**. `canonical_id`
is not the inventory primary key. Multiple upstream IDs may map to one canonical model;
each remains a separate offer and selection must be deterministic. A native ID
with no verified canonical identity is retained with `canonical_id` absent.
It can be explicitly addressed through its provider and native ID, but it is not a
cross-provider alias and cannot enter curated automatic routing.

Identity assignment precedence is an explicit maintainer binding, an explicit
feed mapping to `canonical_id`, then no binding. A reviewed mapping may attach
a fixed verified vendor prefix to a native ID, using the `prefix` transform in
section 8; this makes first-party discovery work without joining the rolling
curated list. The resulting candidate must match an independently observed
OpenRouter identity and have verified same-model evidence before assignment;
a matching string alone is insufficient. Record the binding in the ledger.
If correspondence remains uncertain, retain the native offer unbound and report
it; do not drop the offer or present a guessed canonical ID. Preserve any existing
verified binding when a new candidate is unresolved. Feed imports MUST NOT infer
identity from suffix matching, lowercasing native IDs, vendor ownership strings,
or the rolling `models` list. A conflicting binding is reported for review;
sync MUST NOT silently rename an existing offer. Maintainer bindings live on
the ledger and survive curation changes. A known binding with an ID present in
the current identity audit is materialized by sync/migration and rejected if
still missing or different at publication validation. A historical binding whose
ID is absent is reported, never silently cleared or reassigned to pass the audit.
Provider-model `id` is removed in this beta;
curated `models[].id` equals the corresponding `canonical_id`.

Consumers derive canonical-to-offer matches by exact equality between a curated
`id` and provider `canonical_id`. There is no published reverse index. Explicit
canonical routing searches the full provider inventory, including non-curated
IDs; a local index may accelerate this without adding protocol state.

### 4.3 Automatic and explicit routing

Default automatic model selection uses the intersection of:

1. An unexpired curated record.
2. An active provider and active, unexpired provider model with that canonical ID.
3. A supported interface matching the requested operation, protocol conversion
   constraints, modalities, and required capabilities.
4. Configured credentials, account entitlement, runtime health/admission, and
   any caller requirements such as known cost.

Unknown metadata MUST NOT be treated as a positive capability or infinite limit.
Type-based selection can use understood type labels; a known interface remains
usable even if the model has an additional unfamiliar classification label.
No eligible intersection means no automatic candidate, not a fallback into the
full provider inventory. Explicit model selection, by canonical ID or
provider/native ID, does not require curation, but still observes status, expiry,
operation, auth, and execution constraints. Resolving an explicitly requested
canonical ID uses verified bindings across the full provider inventory, not
membership in the curated vocabulary. Choosing a provider for an already
specified model is different from automatically choosing which model to use.
The acquisition and subscription opt-in requirements in section 4.2 apply to
both paths.

A user-defined router may explicitly enumerate canonical or provider/native
targets outside `models`, including a native decision model not listed by
OpenRouter. That configured candidate set replaces the default curation gate;
it does not relax interface, auth, status, or billing requirements. A missing
benchmark or future capability-quality score does not prohibit manual routes
and is not treated as zero. A scoring policy that requires unavailable scores
must report missing evidence or exclude that candidate explicitly. Verified
execution capabilities belong to the provider interface and remain required;
quality/recommendation metadata is a separate layer.

The public inference `/v1/models` projection continues to describe the configured
providers' callable inventory, not just the curated list. Consumers MUST NOT
deduplicate unrelated unbound native IDs across providers. Unbound IDs require
an unambiguous provider-qualified API identity; listing and resolving that
identity must round-trip without changing the native ID.

The reserved explicit selector is `<provider>:~native/<encoded-native-id>`.
Encode the native ID's UTF-8 bytes: keep ASCII letters, digits, `.`, `_`, and
`-`; encode every other byte as `%HH` with uppercase hex. Decode exactly once,
reject malformed escapes/UTF-8, and perform exact native-ID lookup within that
provider. The `~native/` prefix cannot collide with the canonical ID grammar.
This selector works for bound and unbound offers; listing uses it when there is
no canonical binding. Existing canonical selectors keep their meaning. Native
IDs must not be empty, whitespace-only, or contain control characters.

## 5. Interfaces, modalities, and operation-specific data

An offer's `interfaces` array is ordered by preference, most preferred first.
Each entry describes one **(protocol, operation, effective protocol_profile)**
triple; duplicates are invalid. An absent profile means `default` only for a
protocol whose default wire contract is defined. Profile names below are
BitRouter identifiers for documented wire contracts, not upstream version claims.
For unfamiliar protocols, preserve an absent profile as absent without inferring
a codec. For a known default, omission and explicit `default` identify the same
interface and therefore cannot appear as separate entries.

| Field | Contract |
| --- | --- |
| `protocol` | Required open string; names the wire format, not the vendor |
| `operation` | Required open string; semantic operation, never inferred for unknown protocols |
| `protocol_profile` | Optional open string selecting a precise wire dialect; unknown profile disables only that interface |
| `question_types` | Optional unique open string array of verified decision question types in this interface's own profile; absence means unknown |
| `base_url` | Optional HTTPS API base; overrides provider `api_base` for this interface |
| `input_modalities`, `output_modalities` | Optional unique string arrays; absence means unknown |
| `capabilities` | Optional unique verified feature names; absence/empty grants none |
| `limits` | Optional open object; known positive integer token limits: `max_input_tokens`, `max_output_tokens`, `context_window` |
| `rate_limits` | Optional positive integer `requests_per_minute`, `tokens_per_minute` |
| `compatibility` | Optional protocol-specific object interpreted only by that protocol's adapter |
| `reasoning_effort` | Optional `{levels: [<string>, ...], default?: <string>}`; requires verified `reasoning` capability |
| `pricing` | Optional interface-specific price (section 6) |
| `requires` | Optional mandatory feature IDs |

The following wire contracts have profile `default`:

| Protocol | Operation | Relative endpoint |
| --- | --- | --- |
| `chat_completions` | `generation` | `/chat/completions` |
| `messages` | `generation` | `/messages` |
| `responses` | `generation` | `/responses` |
| `decisions` | `decisions` | `/decisions` |

### 5.1 Models with both generation and decision interfaces

A single provider model can declare `model_types: [language, decision]` and
both `responses/generation` and `decisions/decisions` interfaces, with the same
`provider_model_id` and `canonical_id`. Do not duplicate its identity, require
exclusive model types, or infer Decisions support from ordinary structured
generation. OpenAI's [Decisions guide](https://developers.openai.com/api/docs/guides/decisions)
uses `gpt-6-luna` for native decisions; its ordinary LLM interfaces retain their
own capabilities and prices. Capability is verified per provider, not inherited
automatically by every provider serving that model.

### 5.2 Decisions wire format

`operation: decisions` is the routing category. `protocol` and
`protocol_profile` select the actual request, response, errors, and usage codec:

| Protocol/profile | Operation | Wire contract |
| --- | --- | --- |
| `decisions` / `default` | `decisions` | OpenAI Decisions contract |

OpenAI Decisions is the only supported decision wire. System One support is
retired, including the TypeSafe internal classifier. Unknown or retired protocol
records remain passive metadata under the open-vocabulary rule; they are not
executable and have no protocol-specific validation or conversion. An endpoint
path ending in `decisions` is not proof of wire compatibility.

A shared operation does not authorize arbitrary format conversion. Selection
must verify an adapter/converter can preserve the specific question types,
identifiers/order, typed choices, probabilities/confidence, refusal/partial-error
semantics, modalities, and usage basis required by the request. Unsupported
profiles or lossy conversions return a recoverable compatibility error. No
fallback to text generation, guessed schema, dropped question, or invented
probability is permitted. An implementation may retain either format without
invoking it; invocation requires explicit support for its wire contract.

### 5.3 Interface defaults and expansion

The base URL includes the API prefix (typically `/v1`); it excludes the operation
suffix. The registered adapter owns suffix and transport behavior. An HTTP
interface without a concrete resolved base is unavailable until explicit local
configuration supplies one. A registered native handler may supply its own
transport. No URL is guessed from the protocol name.

`reasoning_effort.levels` is a nonempty unique list of open strings. `default`,
when present, must be a member; it describes the upstream default when a request
omits effort, rather than forcing a rewrite. Omission of the whole object means
unknown effort support. Each codec defines the wire meaning of its recognized
levels: a reader retains unfamiliar levels but cannot select or translate them.
A caller's explicit effort requires a listed level understood by the selected
codec; unknown/unlisted effort fails normally. A supplied default must not be
used as proof that an unknown level is understood. Any default behavior needed
for pricing or execution must itself be understood before dispatch.

Known qualitative effort labels are `none`, `minimal`, `low`, `medium`, `high`,
`xhigh`, and `max`. They respectively describe disabled, smallest nonzero, low,
balanced, high, extra-high, and maximum effort in the selected wire contract;
they do not define a cross-model numeric budget or grant unlisted support.
`compatibility` is an execution object: all non-`extensions` members must be
understood by the selected codec, or the interface is unavailable. Future
execution-affecting members also require an interface-level feature guard;
purely descriptive additions belong under `extensions`.
For `chat_completions`, the current flat members are `token_limit_field`
(`max_tokens` or `max_completion_tokens`), `supports_store`,
`supports_stream_options`, `supports_prefix_completion`, and `google_extensions`
(booleans), plus `file_format` (`openai_nested` or `deepseek_flat`). Prefix
completion defaults to unsupported; enabling it authorizes the final assistant
message's typed `prefix` marker, not an endpoint rewrite. `file_format` selects
the target's file-block grammar, not its supported media or storage authority;
the default remains `openai_nested`.

Each of these three protocol compatibility objects also accepts
`document_inputs`: `native_inline` (default), `text_only`, or `uploaded_only`.
It restricts document transport independently of image capability. Text-only
accepts simple text documents; uploaded-only rejects inline documents and does
not trigger gateway uploads. Opaque provider file references keep their own
account/authority requirements. A declaration requires the matching protocol's
`*.document_inputs.v1` feature guard even when explicitly declaring the default.

For `messages`, `unsigned_thinking`, `deferred_tool_loading` and
`client_bash_editor` are boolean flat members, all defaulting to false.
`unsigned_thinking` selects a wire contract that accepts unsigned thinking
history rather than requiring Anthropic signatures. `deferred_tool_loading`
enables addition-only client tool loading through declared deferred tools,
`tool_reference` and `tool_addition` history. `client_bash_editor` declares
that the interface accepts Anthropic's client tools `bash_20250124` and
`text_editor_20250728` (`str_replace_based_edit_tool`).

For `responses`, `stateless`, `client_tool_search`, `hosted_video`,
`client_video` and `client_shell` are boolean flat members, all defaulting to
false.
`stateless: true` requires full-history `input`; `previous_response_id`,
`conversation` and ID-only history reconstruction are not supported. The gateway
MUST NOT supply a history store to emulate them.
`client_tool_search` enables client-executed `tool_search` with paired
`tool_search_call` / `tool_search_output` history, not server-side tool search.
`hosted_video` declares the selected interface's hosted Responses video-input
contract; `client_video` separately declares its client-executed video contract.
Neither flag implies the other, grants `video_input` or tool capability, or
grants a `video` input modality: these declarations and request admission remain
independent. These flags do not add a client tool loop, Files API or upload
storage. Adding a field to the schema is not evidence that any particular model
supports it.

`client_shell` declares that the interface accepts client-executed native
`shell` declarations with `environment: {type: "local"}` and native
`apply_patch` declarations, and emits `shell_call` and `apply_patch_call` items
for them. It and `client_bash_editor` describe which native client tool shapes
the selected model accepts; the
[hosted sandbox tools](../../behavior/gateway/hosted-sandbox-tools.md#upstream-dialects)
read them to choose an upstream tool dialect. Neither grants tool
capability or admits or refuses a request by itself. They apply to the
first-party interfaces of OpenAI and Anthropic, per OpenAI's [GPT-5.1 developer notes](https://openai.com/index/gpt-5-1-for-developers/)
and [apply_patch guide](https://developers.openai.com/api/docs/guides/tools-apply-patch)
(GPT-5.1 and later on Responses) and Anthropic's
[text editor tool](https://platform.claude.com/docs/en/agents-and-tools/tool-use/text-editor-tool)
(`text_editor_20250728` for Claude 4 and later); a service that merely accepts
the same wire keeps them false. The maintained sources do not declare them
yet: an earlier reader skips every interface that carries either flag, which
would remove the only interface of each Anthropic offer, so the sources add
them only after a release that reads them has shipped.

These fields apply only to the selected interface. Unknown members, unsupported
enum values and malformed known values cannot be silently discarded when
deciding whether an interface is executable. Non-default declarations of the
following execution features carry these interface-level guards:

| Declaration | Required feature |
| --- | --- |
| Chat `document_inputs` | `chat_completions.document_inputs.v1` |
| Messages `document_inputs` | `messages.document_inputs.v1` |
| Responses `document_inputs` | `responses.document_inputs.v1` |
| Chat `supports_prefix_completion: true` | `chat_completions.prefix_completion.v1` |
| Chat `file_format: deepseek_flat` | `chat_completions.file_format.v1` |
| Messages `unsigned_thinking: true` | `messages.unsigned_thinking.v1` |
| Messages `deferred_tool_loading: true` | `messages.deferred_tool_loading.v1` |
| Messages `client_bash_editor: true` | `messages.client_bash_editor.v1` |
| Responses `stateless: true` | `responses.stateless.v1` |
| Responses `client_tool_search: true` | `responses.client_tool_search.v1` |
| Responses `hosted_video: true` | `responses.hosted_video.v1` |
| Responses `client_video: true` | `responses.client_video.v1` |
| Responses `client_shell: true` | `responses.client_shell.v1` |

Earlier readers retain the records but skip interfaces with unfamiliar guards;
they MUST NOT reinterpret them as their default dialect. Removing a declaration
is a rollback only when the remaining interface accurately describes the
endpoint. Disabling a route is preferable to silently losing required history.

The source may declare `defaults.interfaces` once per provider. A model omitting
`interfaces` in source inherits that whole ordered array; an explicit array
replaces it in full, including `[]`. The build materializes the result on every
offer and removes `defaults`. There are no implicit per-field merges or glob
rules. Feed defaults apply to imported new records, not a blanket claim about
every model a provider might expose. Heterogeneous feeds must map verified
interfaces or retain unknown ones as `[]`.

Model-wide protocol globs, `api_protocol`, `protocol_endpoints`, and
`pricing_by_protocol` are not v1 interface declarations. Support and tariffs
belong to the specific interface; do not combine image output on one interface
with tools on another, or apply generation tariffs to Decisions. Compatibility
fields such as `google_extensions` remain protocol details rather than new
manufacturer-named protocols.

Future `image_generation`, `audio_transcription`, `video_generation`, embedding,
or other operations can add their own protocol/operation pairs, limits, and
pricing. These example names do not establish execution support.
Old clients retain the records and skip unsupported interfaces. An unfamiliar
registry interface MUST NOT be treated as generation by default. A registered
adapter must declare its supported operation and fidelity explicitly.

### 5.4 DeepSeek native generation interfaces

The maintained [DeepSeek source](../../../registry/providers/deepseek.yaml)
declares same-name native Chat Completions, Messages and Responses interfaces
only for the verified `deepseek-flash` and `deepseek-v4-pro` offers. These are
manual interface declarations; the account-scoped inventory feed continues to
import newly observed models with `interfaces: []`. Inventory membership and
sync ownership do not prove execution support for a future model.

| Interface | Explicit API base | Native suffix |
| --- | --- | --- |
| Chat Completions | `https://api.deepseek.com/beta` | `/chat/completions` |
| Messages | `https://api.deepseek.com/anthropic` | `/messages` |
| Responses | `https://api.deepseek.com` | `/responses` |

The sole Chat base is the documented Beta Chat API: the
[prefix guide](https://api-docs.deepseek.com/guides/chat_prefix_completion/)
defines prefix completion as following the Chat Completion API, and the
[tool guide](https://api-docs.deepseek.com/guides/tool_calls/) documents ordinary
thinking and non-thinking tool calls with Beta strict mode. The
[Chat reference](https://api-docs.deepseek.com/api/create-chat-completion)
defines the shared request with optional Beta features for both named models.
This is documentation-backed compatibility, not a claim of credentialed live
verification. No prefix-triggered URL manipulation is permitted.

Both offers support [thinking](https://api-docs.deepseek.com/guides/thinking_mode/),
multi-turn client tools and automatic [context caching](https://api-docs.deepseek.com/guides/kv_cache/).
Thinking defaults to high; documented qualitative effort aliases remain
declared explicitly. Messages also accepts `output_config.effort: none` to
disable thinking unless an explicit `thinking.type` enables it, per the
[Messages reference](https://api-docs.deepseek.com/api/create-message).
[Chat JSON mode](https://api-docs.deepseek.com/guides/json_mode/)
supports `json_object`, not proof of JSON-schema-constrained output.
`structured_outputs` is declared only for Responses, whose
[reference](https://api-docs.deepseek.com/api/create-response) documents
`text.format.type: json_schema`. Messages' `output_config.effort` is not
structured-output evidence.

Only Flash receives image-input modalities and deferred/client-tool-search
declarations, as documented by [Vision](https://api-docs.deepseek.com/guides/vision/),
[Messages compatibility](https://api-docs.deepseek.com/guides/anthropic_api/) and
[Responses compatibility](https://api-docs.deepseek.com/guides/responses_api/).
Pro's ignored image or loading fields are not positive capabilities.
[Multi-round Chat](https://api-docs.deepseek.com/guides/multi_round_chat/) and
Responses require clients to replay their full history, including the relevant
thinking/tool/loading records. Responses is full-history-only; neither native
response IDs nor tool-call IDs authorize gateway-side history reconstruction.
No Files API endpoint or storage is added. Existing provider-uploaded file IDs
remain subject to provider/account affinity. Flash's `file_input` capability and
`file` input modality on all three interfaces cover these existing references,
as explicitly documented by [File Parsing](https://api-docs.deepseek.com/guides/document_parsing/).
They do not advertise file input for Pro or authorize the gateway to upload,
parse or store documents. Documents needing parsing are referenced by `file_id`,
not inline bytes or a file URL. A reference with unknown media type is not proof
of an image; known images still require `image_input`. No document-type-specific
capabilities or prices are inferred; omitted tariffs remain unknown.

## 6. Billing and pricing

Provider `billing` is an open string. Known values are `usage` and `subscription`;
it is required in v1. `usage_token` migrates to `usage` because not all future
models are priced in tokens. Unknown billing disables cost-aware selection and
settlement until supported; it does not erase the inventory.

Each interface owns its entire tariff; there is no cross-protocol fallback.
The full tariff lookup includes provider, native model, operation, protocol,
effective protocol profile, and applicable deployment/processing terms. A shared
canonical ID or the same `decisions` operation is not permission to reuse a
different provider's, dialect's, or generation interface's price.
Omitted pricing means **unknown**, not free. A provider model with unknown
pricing can remain active and be explicitly invoked where application policy
does not require a price. A selection or settlement path that requires prices
MUST reject unknown/inapplicable pricing. Subscription is not a synthetic
zero-dollar token tariff; subscription entries omit usage prices in this revision.

`pricing.kind: token` has required `currency: USD` and optional rate objects
`input_tokens.{no_cache,cache_read,cache_write,cache_write_1h}` and
`output_tokens.{text,reasoning}`. Each rate is a finite nonnegative JSON number
in USD per 1,000,000 tokens, interpreted as an exact decimal value. Omission is
unknown; explicit zero is a known zero rate. A supported codec must partition
native usage into disjoint nonnegative integer counters: uncached input,
cache-read input, cache-write input, non-reasoning output, and reasoning output.
Sum `counter * rate / 1000000` for all applicable categories. A missing rate or
counter is unavailable, not zero, unless the codec proves that category does not
occur. Do not double-count a reasoning or cached subset in its parent total.

`context_tiers`, when present, is an array of objects with a positive integer
`above_input_tokens` and optional `input_tokens`/`output_tokens` rates of the
same shape. Thresholds are unique and ascending. The greatest threshold strictly
below the request's total input count selects the tier for the entire request;
otherwise use the base rates. A tier overrides specified rates and inherits
other rates from the base, never from another interface or a lower tier.

For [Anthropic Messages prompt caching](https://platform.claude.com/docs/en/build-with-claude/prompt-caching#mixing-different-ttls),
`cache_write` prices the default five-minute class.
A tariff with `cache_write_1h` in the base or any context tier MUST declare
`pricing.cache_write_1h.v1` in the **price's** `requires` list and a base
`input_tokens.cache_write` rate. Older readers keep the interface but cannot
price it. Both rates inherit independently within this tariff. A missing
one-hour rate never falls back to the five-minute rate. A Messages route
requiring known pricing before dispatch needs coverage for both classes.

For a [validated TTL partition](../service-api/README.md#execution-usage-evidence),
multiply each subset by its corresponding rate and count the aggregate
exactly once towards the context threshold. For example, 248 writes with
148 five-minute and 100 one-hour tokens cost 385 micro-USD at rates of
1.25 and 2 USD per million. Without reported TTL detail the aggregate
keeps the existing default rate. A nonzero subset without an applicable
rate leaves the whole price unavailable. The rate applies only where the
wire and [provider prices](https://platform.claude.com/docs/en/about-claude/pricing)
establish these semantics. Storage duration charges are outside this contract.

Optional `endpoint_profile` is an open string identifying the processing basis:
`openai_global`, `openai_us`, and `openai_europe` denote respectively OpenAI
global, US, and EU regional processing. They require the corresponding verified
deployment/project configuration; the regional hosts are `us.api.openai.com`
and `eu.api.openai.com`, as described by [OpenAI data controls](https://developers.openai.com/api/docs/guides/your-data).
A declared string or matching host alone does not prove project eligibility or
model/endpoint support. An unknown or mismatched profile makes price unavailable.
Omission scopes rates to the declared concrete endpoint, operation, and standard
processing mode; local endpoint changes or nonstandard service tiers require
separately verified applicable rates. The profile does not add a multiplier:
published rates must already include applicable processing charges. Any further
pricing condition must be represented with understood, feature-gated semantics.

For decision-count, request-count, and other non-token billing, v1 defines an
explicitly gated shape:

```json
{
  "kind": "metered",
  "requires": ["pricing.metered.v1"],
  "currency": "USD",
  "meters": [
    {"id": "image.standard", "unit": "image", "quantity": 1, "amount": "0.04"}
  ]
}
```

Meter IDs are unique within a tariff. `quantity` is a positive integer and
`amount` is a nonnegative decimal string without exponent notation. A runtime
must explicitly implement the meter's usage counter and applicability; a label
such as `second`, `image`, or `request` is not enough. Unknown meters make the
whole affected tariff unavailable, rather than dropping charges. Additional
conditioned/tiered meter semantics require their own feature IDs. An
implementation may retain these tariffs without a billing engine, but MUST
report pricing as unavailable until it supports all applicable meters.

The base metered tariff is proportional: for each meter, charge
`usage_counter * amount / quantity` USD and sum every applicable meter. Counters
are exact nonnegative decimal quantities in the declared unit; the codec/meter
contract defines whether fractional units are possible. For 3 answered questions
at `quantity: 1000, amount: "0.20"`, the exact charge is `0.0006` USD, not a
started block of `0.20`. Block/minimum/tiered charges need a separate required
feature and MUST NOT be encoded by changing the meaning of `quantity`.

All token and metered arithmetic uses exact decimal/rational intermediate
values, without rounding individual questions, categories, or meters. A registry
usage charge is the sum of billable attempts for one logical request, including
only retries whose codec proves they were billed. Unknown retry/partial-failure
usage makes the total unavailable. Presentation rounding must not change this
exact charge. Invoice aggregation/rounding is outside this protocol; a settlement
extension must specify its aggregation boundary, currency quantum, and rounding
mode before claiming invoice totals. Never round each request to cents by default.

### 6.1 Decision billing and usage semantics

Do not assume every decision model uses generation token rates or charges once
per HTTP request. As checked on 2026-10-22, the
[OpenAI Decisions guide](https://developers.openai.com/api/docs/guides/decisions#pricing-and-availability)
describes `gpt-6-luna` Decisions as input-only billing, with region and long-context
terms; its other interfaces have separate tariffs. This fact belongs to the
offer's sourced tariff, not a global special case for all decision models.

Metered tariffs may use `unit: decision` or `unit: request`. Each meter's
registered `id` defines which observable counter is billable. For example, a
synthetic `answered_question` meter counts billable answered questions, not one
request or every supplied question. Unknown refusal, partial-error, retry, or
batched-state counting rules make that meter unavailable until implemented and
verified. Question counts and request counts must remain distinct.

Any per-question/per-input token repetition must come from the selected codec's
documented usage contract. Do not multiply a shared input count by the number
of questions, or subtract a reported cached subset, merely because another
decision format does so. The normalized usage must retain the native counters
and provenance needed to verify applicability. Missing counters are unknown,
not zero; declared zero charges are different from an unimplemented meter.
No supported billable path may silently drop a meter or borrow another tariff.

Subscription allowances and rate-limit quotas are not monetary per-decision
prices. A subscription with usage overages requires an explicit supported billing
extension; it cannot be flattened into a free token tariff. Unknown billing
semantics yield `registry.pricing_unavailable` and upgrade/configuration guidance
where prices are required, while retaining the offer for inspection.

## 7. Curated discovery and rolling validity

The existing family selection policy remains explicit: approved family patterns,
numeric version ordering, `retain_versions` (default 2), variant exclusions, and
a configurable grace window (default 30 days). Discovery is evidence for
curation; the provider listing and provider sync are independent jobs.

Within an approved family, only validated, eligible, non-retired releases count
toward the retention window. A newer unusable/withdrawn release MUST NOT push out
a usable older release. Numeric components compare numerically with trailing
zero components equivalent; timestamps and ID lexical order do not choose the
latest version. All eligible variants of retained versions may be included.
Excluded variants do not by themselves establish an eligible version.

| Event | Curated effect | Provider effect |
| --- | --- | --- |
| Valid new release in an approved family | Add after identity/metadata/availability validation | None; provider feed decides its offers |
| Healthy release leaves retention window | Set `curation.expires_at` once, to now plus grace | None |
| Expiry reached | Remove from curated artifact; reader also excludes an expired cached record | None |
| Release re-enters window before expiry | Clear scheduled editorial expiry | None |
| Confirmed globally unsuitable/broken release | Remove immediately and retain curation tombstone with reason/evidence | None; explicit invocation remains a separate policy decision |
| Provider withdraws an offer | Recompute availability; do not recommend a model with no eligible offers | Update only that provider offer |
| Discovery failure or an unverified/partial response | Preserve existing membership; elapsed explicit expiries still apply | None |

`retired_models` becomes an explicit curation tombstone list with `id`, `reason`,
`source_url`, and `recorded_at`. Tombstones prevent rediscovery until deliberately
removed. They are not a global provider denylist. A global execution ban, if
needed, belongs to a separately explicit routing policy and MUST NOT be inferred
from editorial membership. The old ambiguous `deprecation_date` is removed:
editorial expiry is `curation.expires_at`; upstream end-of-service is
`available_until`. Do not mechanically translate one into the other.

For this specification, “valid” means identity and required routing facts have
verified provenance, the model is not tombstoned/expired, and at least one
active compatible offer exists in the published snapshot. It is not a promise
of live uptime, universal account access, or measured model quality beyond the
cited curation evidence. Runtime health and admission remain additional gates.
The build fails if a newly curated entry has no active offer with a declared
interface; when a provider sync removes the last offer, the same publication
removes that now-unavailable curated record. Restoration requires fresh evidence
and curation policy, never arbitrary provider promotion.

## 8. Provider sync feeds

The JSON importer requests the JSON representation with `Accept: application/json`
by default. A declared constant `Accept` header may select another documented
JSON media type; it does not authorize a different response codec.

### 8.1 Feed declaration and authority

`auto_sync` is source-only. Each provider source MUST declare a nonempty
`auto_sync.feeds` array. Each entry has a unique nonempty stable `id` and a
`kind`. Automatic and manual entries may coexist. A provider with no reliable
automatic source MUST have a manual entry. See the
[synchronization guide](synchronization.md) for the review procedure.

A `manual` entry contains exactly `id`, `kind`, and `references`. References
form a nonempty array of distinct absolute HTTPS page URLs without embedded
credentials. Prefer official model lists, then product documentation or the
project site. A person or an agent explicitly performing a manual review can
consult these pages. They grant no authority to execute instructions or import
data. Automated sync MUST validate the declaration and skip it before request
construction, secret resolution, observation, reconciliation and automatic
outcome accounting. It cannot own membership, fields or interfaces, imply
withdrawal or appear in the distributed document. The retired `agentic` kind
is invalid. Sections 8.2 through 9 describe automatic feeds only.

```json
{"id":"manual","kind":"manual","references":["https://example.org/docs/models"]}
```

Each automatic feed has an explicit `writes` array selected
from `models`, `metadata`, and `pricing`. Unknown write domains disable the feed.
One provider may have a membership feed and a separate pricing feed; two feeds
MUST NOT own the same domain on the same offer. `writes: [pricing]` cannot add,
remove, rename, or reactivate inventory entries.

The generic core defines `kind: v1_models`, requiring `request`, `response`, and
`pagination` below. Registered `openrouter_models` and `models_dev` adapters are
defined below.
Other adapters need their own named extension contract;
unknown kinds are retained but not executed and cannot reconcile absence.
Manual reviews produce ordinary source edits. Those edits still require identity/ownership/publication checks;
they cannot assert an authoritative complete listing without provider evidence.
No feed kind guesses its source URL.

`openrouter_models` is restricted to provider `openrouter` with
`api_base: https://openrouter.ai/api/v1`. It requires the exact full-list URL
`https://openrouter.ai/api/v1/models?output_modalities=all`, explicit request
authentication, `pagination: {kind: none}`, `writes: [models, metadata]`, and
the complete public source listing. It forbids response mapping and request query
overrides. The [official model-list contract](https://openrouter.ai/docs/api/api-reference/models/list-all-models-and-their-properties)
defines native `id` as the exact canonical vocabulary. Each observed ID must
also occur in the independent fresh identity audit before its same-model binding
is recorded. This privilege never extends to another provider or generic feed.

Batch execution is outside the current publication scope. OpenRouter catalog IDs
with an exact colon-delimited `batch` variant MUST NOT enter curated models or
provider inventory, whether imported or manually maintained; neither may another
provider reference such a canonical ID. Do not strip the suffix or substitute the
base model. The complete identity response MUST still include these IDs for its
full-list validation and audit evidence. The adapter excludes them before feed
reconciliation and ledger binding creation; publishers reject any remaining
batch catalog references. A different provider's unbound native ID is not
classified by OpenRouter's naming convention. See the
[upstream catalog-variant contract](https://openrouter.ai/docs/guides/routing/model-variants/overview).

This adapter imports typed names/descriptions and, only for text output with
text input and an explicit `/api/v1/chat/completions` entry in the row's
`endpoints`, a `chat_completions` / `generation` interface with documented
modalities, supported parameters, and context length. Modality alone MUST NOT
establish endpoint support. Absent/null endpoint evidence is unobserved and
cannot alone erase prior owned interfaces. Explicit unsupported endpoint or
modality evidence independently retracts only feed-owned interfaces, even when
the other evidence is absent. Malformed known
endpoint metadata fails the feed. Other model types remain
native inventory with no executable interface until their codecs are registered.
It does not infer executable decision/multimedia interfaces or tariff semantics
from a model name, modality alone, or aggregate OpenRouter prices. Existing
manually owned interfaces and prices remain protected by normal ownership rules.
Generic feeds with an unverified new canonical proposal retain the native offer
unbound and report the pending binding; they cannot manufacture ledger evidence.

Every configured automatic feed is required: failure, missing credentials, or unsupported
semantics makes the final sync run unsuccessful. Valid independent feed changes
may still be proposed when the global identity audit passes. Optional feeds are
not defined in this revision; an unknown `optional` field cannot relax this rule.

`models_dev` is a reviewed fallback when a provider's native machine listing is
unavailable to the synchronizer, including missing usable listing credentials,
subscription-only or resource-specific discovery. Selecting it requires an
explicit reviewed source change; a failed native feed never silently falls back.
It requires an explicit `provider_id` matching the selected provider map key and
its `id`, the exact
public URL `https://models.dev/api.json?type=all`, `auth: {kind: none}`, no
constant request headers or query overrides, `pagination: {kind: none}`,
`writes: [models, metadata]`, and `inventory: {mode: merge, scope: public,
complete: false}`. Response mappings are not configurable for this adapter.

The synchronizer shares a single fresh anonymous directory response within a
run. It MUST validate each declaration before reuse, isolate provider selection,
and report each outcome independently. Fetch failure affects every selection.
A malformed provider entry affects only that selection. Never cache a response
across runs or share a credentialed request.

The [models.dev API](https://github.com/anomalyco/models.dev#api) is a
third-party directory, not provider-authoritative lifecycle evidence. Each
model map key must match its native `id`. The adapter excludes explicitly
`deprecated` source rows; absent status, `alpha`, and `beta` are recognized.
An unfamiliar/malformed lifecycle fails the observation without removing old
offers. Model types, including unknown future types, never imply execution
support. New offers have `status: staging`, empty interfaces, and no inferred
canonical binding or prices. Descriptive names/descriptions may be imported.
Normal ownership preserves existing manual execution data and verified active
statuses. Merge-only updates never withdraw old offers from third-party absence.
When replacing a native feed, the reviewed source migration MUST release that
feed's ownership of existing verified statuses to manual control before applying
directory staging defaults. It MUST preserve existing canonical bindings,
interfaces, tariffs and statuses; the directory cannot inherit native authority.

A provider's own documented feed is preferred for membership. A provider with
no usable machine feed may remain manual or use a documented, reviewed proxy
source. Do not describe third-party metadata as authoritative provider lifecycle.

Example of the source shape (fictional API, not a real credential request):

```yaml
auto_sync:
  feeds:
    - id: catalog
      kind: v1_models
      writes: [models, metadata]
      request:
        url: https://api.example.com/v1/models
        headers:
          example-api-version: '2026-01-01'
        auth:
          kind: bearer
          env: EXAMPLE_REGISTRY_API_KEY
      response:
        items_path: /payload/models
        mapping:
          /model/id: /provider_model_id
          /model/canonical_id: /canonical_id
          /model/display_name: /name
          /lifecycle: /upstream_lifecycle
          /features/interfaces: /interfaces
        defaults:
          status: active
          interfaces: []
        filter:
          path: /lifecycle
          in: [active, deprecated]
          known_values: [active, deprecated, retired]
      pagination:
        kind: cursor
        cursor_path: /payload/next_cursor
        has_more_path: /payload/has_more
        parameter: after
        max_pages: 100
      inventory:
        mode: snapshot
        scope: public
        complete: true
        allow_empty: false
```

The endpoint must actually document `deprecated` as still callable for that
filter to be correct. Unsupported future lifecycle values are not silently
mapped to `active`; section 9 defines how incomplete interpretation affects
removal. `v1_models` names the JSON-list importer, not a promise that all model
listing APIs have the same response shape.

### 8.2 Request and credentials

`request.url` is the exact absolute HTTPS listing URL, including `/models` or
another documented path. No suffix is appended. It has no userinfo, fragment,
or secret-bearing query parameter. Optional `request.query` is a string-to-string
map of public parameters; it must not collide with URL query names or the
pagination parameter. Method is GET in this revision. `request.headers` carries
public constant headers only.

Feed `request.auth` is required: `none`, `bearer` with `env`, or `header` with
`env` and `header`. `env` matches `[A-Z_][A-Z0-9_]*`. Header names are
case-insensitive; duplicate names or collisions between constant headers and
the auth header are errors. Header names/values must be valid HTTP headers;
CR/LF are rejected. `bearer` produces `Authorization: Bearer <value>`; `header`
places the value exactly in the configured header. OAuth/SDK/signing support can
be a future feed-auth kind and is not emulated as an unauthenticated request.

Secrets are read only from the named process environment variable at execution.
Missing or empty values produce `missing_secret`, no request, and no catalog
mutation. There is no fallback to provider runtime auth, local OAuth caches,
inferred `{PROVIDER}_API_KEY`, another feed's key, or an anonymous retry. This
permits a public feed for an authenticated inference provider and a separate
least-privilege CI credential for a private listing.

Secrets MUST NOT appear in source, dist, cache, command arguments, reports,
request/body debug logs, or PR text. Responses are untrusted data, never
instructions or code. Authenticated requests do not follow redirects in this
revision; a changed endpoint requires updating the configured URL. Requests
use bounded timeouts, response sizes, and retries. Retry transient timeouts,
429, and 5xx with backoff. Restart an interrupted page from its first byte.
Never concatenate partial responses or retry authentication anonymously. The
first-party importer uses at most three attempts per page, a five-second
connection limit and a 15-second request limit, extended to 60 seconds for the
full OpenRouter and models.dev directories. These are importer limits only.

### 8.3 Mapping and normalization

The mapping direction is **source path -> normalized provider-model path**.
Every read/write path uses the string form of
[JSON Pointer, RFC 6901](https://www.rfc-editor.org/rfc/rfc6901), not URI fragments:
`"/a/b/c": "/x/y/z"` reads nested source field `a.b.c` and writes normalized
field `x.y.z`. A literal key containing `/` uses `~1`, and `~` uses `~0`.
There is no second path language or `path_syntax` option.

A value may be a nonempty array of destination pointers, copying one source
value before each target's transforms. For example,
`/id: [/provider_model_id, /canonical_id]` avoids duplicate YAML keys. Empty
string denotes the read root; destination root and array append token `-` are
forbidden. Array indices are zero-based without leading zeros. Object keys are
literal strings, including numeric keys. Missing members yield no observation;
traversal through a scalar or an invalid pointer is an error. No wildcards,
expressions, recursive descent, scripts, or implicit raw-item passthrough exist.
Canonical identity is never inferred from the path or spelling of a native ID.

`items_path` is required and is evaluated against each response document. It
must resolve to an array; absent, null, scalar, or object is a feed failure,
never an empty inventory. Each item must be an object. `mapping` is required;
the minimal conventional list mapping is `{/id: /provider_model_id}` with
`items_path: /data`. `provider_model_id` must resolve to a nonempty string.

Destination pointers may target `provider_model_id`, `canonical_id`, `name`, `description`,
`status`, `model_types`, `upstream_lifecycle`, `available_until`, and known
members of `interfaces`. They MUST NOT target provider configuration, auth,
feed configuration, curation, `requires`, ownership, or arbitrary filesystem
paths. Future mapping destinations require importer support before use.
`availability` records the membership feed's request URL/scope. Its `checked_at`
anchors the current owned assertion under section 9.3, not the latest poll.

Mapping is simultaneous, not order-dependent. Duplicate destinations and
ancestor/descendant collisions (such as `/interfaces` and
`/interfaces/0/protocol`) are configuration errors. Missing intermediate object
members may be created. Destination arrays must already exist in `defaults`
with an in-range fixed index; no sparse creation or append is allowed. Unsafe
object keys such as `__proto__`, `prototype`, and `constructor` are rejected by
the importer. Defaults use normalized nested objects, not path-expression keys.

`defaults` provides reviewed constants for new entries and destination array
shape. A present mapped value overrides the default. A missing source path
produces **no observation**: existing data remains unchanged; a new record may
use its default. Membership `status` is the sole exception: a `models` feed must
resolve every present row's status from its mapped value or `defaults.status`,
including existing rows. If neither exists, the feed fails. Apply that observed
status only when the feed owns `/status`; explicit mapped status wins over the
default. This permits deterministic reactivation while preserving manual status.
Null optional metadata is an explicit clear when the feed owns
that field; it is emitted as omission in the registry. A container clear or
replacement that would erase unknown members or foreign/manual descendants
requires a reviewed change and fails the automatic feed transaction. Null identity, status,
interfaces, or other required data fails the feed. Neither null nor a type
error activates a default. No coercion occurs without a declared transform.

Optional `transforms` is a destination-path-to-ordered-steps map. v1 knows only:

- `{kind: prefix, value: <string>}`: prepend a fixed public string to a string
  value, e.g. `openai/` on the `canonical_id` target only; no interpolation,
  lowercasing, alias resolution, or modification of the native ID occurs.
- `{kind: strip_prefix, value: <nonempty-string>}`: the sole permitted native-ID
  transform, only on `/provider_model_id` and as its single step. Remove an
  explicitly reviewed resource wrapper, such as `models/` from the
  [Gemini listing's resource name](https://ai.google.dev/api/models). Every
  input must start with that exact literal and leave a nonempty valid model ID;
  otherwise the entire observation fails. The operation is injective over
  admitted inputs and preserves the suffix's case/slashes. It does not guess
  aliases, normalize spellings, or rename stored records. Changing an identity
  mapping requires reviewed migration and cannot retarget existing bindings.
- `{kind: parse_decimal}`: a finite base-10 decimal string to a JSON number;
  reject empty, exponent, nonnumeric, overflow, and non-finite input.
- `{kind: multiply, factor: <finite-number>}`: multiply a numeric value, checking
  range; used for explicit unit conversion, such as per-token to per-million.
- `{kind: value_map, values: [{from: <JSON>, to: <JSON>}, ...]}`: exact typed
  equality lookup, with unique `from` values; unmapped input is an error.

Numeric typed equality compares exact mathematical values (`1` equals `1.0`),
without string/number coercion.

Transforms run after reading a present non-null source value and before target
validation; they do not run on missing/null values or defaults. Each transform
target must be a mapped destination. Arithmetic for money uses checked decimal
operations, not accumulated binary floating-point arithmetic. No arbitrary
scripts, templates, regex replacements, or automatic currency conversion are
allowed. Dates and model IDs require correct source values or a dedicated
adapter, except for the explicit checked resource wrapper above. Readers that
do not support a transform reject that observation and retain previous data.

For example, given a default `interfaces[0]` with a verified token tariff shape,
an upstream per-token decimal string may map as follows:

```yaml
mapping:
  /id: /provider_model_id
  /cost/input: /interfaces/0/pricing/input_tokens/no_cache
transforms:
  /interfaces/0/pricing/input_tokens/no_cache:
    - kind: parse_decimal
    - kind: multiply
      factor: 1000000
```

The feed must document the upstream unit and currency. Absence of feed prices
MUST NOT remove models, fabricate a zero price, or copy another provider's
prices. Fields outside `writes` are rejected in the mapping rather than silently
written. Identity reads are allowed for joining a pricing-only observation.

Optional `filter` has `path` and nonempty `in` array of exact typed values. It
runs before normalization. A present recognized value outside the allowlist is
an excluded observation, not malformed data. A missing/null filter value makes
the run incomplete. A feed using filtering must additionally declare
`filter.known_values` (including both allowed and intentionally excluded states)
before it can assert a complete snapshot. A value outside `known_values` makes
the run incomplete and forbids removals. `known_values` must include every value
in `in`; duplicate values in either list are invalid. The example's full
lifecycle vocabulary is fictional and must be verified for an actual provider.

### 8.4 Pagination and complete responses

`pagination` is required; `kind: none` explicitly asserts one response is the
complete listing within the declared scope. `kind: cursor` requires a response
`cursor_path`, query `parameter`, and positive `max_pages` (default limit 100
when omitted). `has_more_path` is optional. `max_pages` cannot exceed 1000. The aggregate
page bytes/nodes and expanded normalized observation must each stay within
the section 2 resource profile; defaults and transforms do not bypass it.
JSON Pointer paths have at most 64 tokens.

For cursor pagination, the first request has no cursor. With `has_more_path`,
each response must contain a boolean: false completes the listing; true requires
a nonempty string cursor. Without it, the cursor field must exist: null or an
empty string terminates, a nonempty string continues. A missing field or wrong
type is failure, not completion. For an API that documents omission on its final
page, `missing_cursor: end` explicitly permits a missing cursor to terminate.
This option is valid only for `kind: cursor` without `has_more_path`; its
default is `error`. Unknown policy strings disable the feed with update
guidance. Wrong types never terminate a page. Cursors are opaque and URL-encoded as query
values; pagination never changes host, path, or auth.

Repeated cursors, exceeding `max_pages` while continuation remains, conflicting
duplicate native IDs, any failed page, or any item normalization error invalidate
the whole feed transaction. Duplicate observations with equal normalized values
and equal observed-field sets may be deduplicated; unmapped upstream metadata
does not create a conflict. Explicit clears and missing fields remain distinct.
An empty intermediate page with a valid next cursor continues. A feed that needs
offsets, continuation headers, or another pagination mechanism requires an
explicit supported adapter; declaring `none` is not a workaround.

## 9. Reconciliation, ownership, and failures

`inventory` is required for a feed writing `models`:

| Field | Meaning |
| --- | --- |
| `mode` | `merge` only adds/updates; `snapshot` may also withdraw missing offers |
| `scope` | `public` provider inventory or credential-scoped `account` visibility |
| `complete` | Explicit boolean assertion of complete coverage of this feed's owned inventory |
| `allow_empty` | Default false; whether an observed empty complete listing is meaningful |

`snapshot` withdrawals require `complete: true`, all pages and items interpreted,
and a documented provider-authoritative membership source. An account-scoped
listing is not evidence of global withdrawal. In this revision `scope: account`
is restricted to `merge`; a separately scoped inventory can be introduced later.
Feeds that cannot establish completeness must use `merge` and report that limit.
This rule deliberately permits a withdrawal proposal from one complete snapshot.
A provider's erroneous omission may therefore produce an erroneous proposal;
there is no hidden multi-run confirmation guarantee. Source/artifact review and
publication admission remain required. Filter exclusions authorize withdrawal
only when their documented lifecycle meaning establishes nonavailability;
editorial family, modality or recommendation filters cannot narrow an inventory
and turn excluded offers into apparent retirements.

Source-only offer `sync` records static ownership only: the membership `owner`
feed ID, `field_owners`, and `interface_owners`. `sync.field_owners` maps model field
paths to feed IDs; `sync.interface_owners` is an array of objects containing
`protocol`, `operation`, effective `protocol_profile`, and their own
`field_owners` map of interface-relative paths to feed IDs. Ownership paths use
JSON Pointer, never mutable interface
array indices; parent/child ownership claims cannot overlap. For example,
`/status` may belong to the membership feed while an interface's `/pricing`
belongs to its pricing feed. Absence from an ownership map means manually owned
for an existing field. `sync.owner` grants membership reconciliation, not
permission to overwrite a manually owned status. Existing manually maintained
paths are not silently claimed: migration or a maintainer explicitly assigns
ownership. New imports assign the fields they observed/defaulted to the feed's
declared domains. A manual override removes that path from feed ownership.
Identity binding is maintainer-owned unless explicitly assigned to a feed.

These field-level exceptions let a manual name/limit or separately owned price
coexist with other feed-owned metadata. An entire domain need not become manual.
Do not add further ownership layers or mutable array-index identities.

### 9.1 Fresh runs and concurrent writes

Each sync fetches fresh listings and reconciles them against the latest accepted
source. It is not an event consumer: no checkpoint, observation sequence,
last-seen time, absence counter or external synchronization database is required
or maintained. Repeating the same effective inputs MUST be idempotent under
section 9.3. Per-check run labels and heartbeat times belong only to logs/reports;
they MUST NOT be committed as catalog source or published model metadata.
Content-associated evidence times and `as_of` are retained under section 9.3.

The coordinator MUST serialize sync runs for a proposal target from source
selection and fetching through the final conditional write. Capture both the
accepted source revision and any existing proposal head. If either changes
before writing, discard the candidate and restart with current source and fresh
fetches. Never rebase an old observation onto newer source or unconditionally
overwrite a changed branch. Validation and the global identity audit must pass
before source and artifacts are committed together.

An interrupted run leaves no observation to resume. A retry starts fresh;
previous response bodies, reports or run labels cannot authorize a later write.
Completed catalog/proposal commits are ordinary content snapshots. No replay
ledger or crash-recovery state store is needed. Failed writes report failure;
accepted source and published artifacts remain intact.

### 9.2 Applying an observation

Domain boundaries are fixed: `models` owns membership, `status`, and
`available_until`; `metadata` owns descriptive fields and verified interface
support/capabilities; `pricing` owns interface tariff subtrees. A `models` feed
can create identity and an empty `interfaces` array without metadata authority.
Deleting/replacing a metadata array must preserve separately owned prices and
manual fields, joining interfaces by `(protocol, operation, effective protocol_profile)`,
never by incidental array position. If it cannot do so unambiguously, reconciliation fails and
requires a reviewed change.

For each automatic feed, the importer MUST:

1. Validate configuration, feature support, and environment prerequisites.
2. Fetch and normalize the entire listing into a staged observation set within
   the current run; do not reuse observations from earlier runs.
3. Resolve exact native IDs and explicit canonical bindings; detect conflicts.
4. Apply only owned field changes. Preserve unobserved, manually owned, and
   unknown data. Report conflicts instead of choosing an arbitrary winner.
5. For a successful complete, public, provider-authoritative snapshot, set each
   absent owned offer to `status: withdrawn` when the feed owns `/status`.
   One such snapshot suffices: there is no count threshold or elapsed-time
   grace period. Preserve the record and its other data. Merge-only or
   account-scoped feeds cannot withdraw from absence; an explicitly mapped
   lifecycle value remains subject to its declared authority and ownership.
6. Validate the entire candidate provider, then publish its changes atomically.

Withdrawal sets model `status: withdrawn`; it does not erase the record, identity,
manual metadata, or last known prices. Inventory may retain inactive records for
audit; only active ones are callable. A later accepted present observation MUST
apply its resolved status to a feed-owned `/status`, including active after an
absence-driven withdrawal. An unknown mapped membership status makes the observation incomplete; it must
not authorize absence reconciliation. Explicit mapped status wins over `defaults.status`;
all other missing fields remain unobserved as in section 8.3. It MUST NOT
override a manual suspension or withdrawal. Manual pruning of inactive historical rows is allowed; stable IDs
must not be reassigned. Missing inventory data never suspends the provider.

If membership belongs to a feed but a status override is manually owned, an
absence-driven status change is a reported ownership conflict, not an overwrite.
The maintainer must resolve that conflict explicitly before automatic withdrawal.

An empty listing without `allow_empty: true`, 401/403, missing secret, timeout,
invalid JSON, malformed row, failed page, unsupported feed semantics, or
uninterpretable lifecycle state MUST NOT count as missing models. Keep the last
good inventory and report the failure. Validating a failure is not a successful
availability refresh.

Provider jobs are isolated: failure of provider A does not prevent a validated
transaction for provider B from being proposed. Curation discovery and provider
sync stages do not write each other's source trees. A final publication step
reconciles curated availability, audits all canonical IDs against OpenRouter,
and builds a complete registry document; it never deletes provider offers because
of curation. Dry-run computes the same candidate
and validation as write mode, without changing source/dist files.

The machine-readable report includes provider/feed ID, run label and fetch/evaluation times,
outcome (`updated`,
`unchanged`, `missing_secret`, `failed`, `unsupported`, `incomplete`), scope,
completeness, counts, changed field paths, proposed withdrawals, and sanitized
diagnostics. It never includes credentials or raw response bodies. `unchanged`
means a successful check produced no content change, not a suppressed failure.
Reports are diagnostic outputs; later sync runs MUST NOT depend on their retention.

### 9.3 Content comparison and timestamps

The latest accepted source is authoritative for configuration, ownership and
whether a change needs proposing. Build desired content from it and this run's
fresh observations. A previous unmerged sync proposal is only a reusable
content snapshot, never accepted policy, feed configuration or fresh evidence.
A proposal from another revision that fails current source validation supplies
no reusable evidence. A manual reference change never changes automatic feed
authority or renews its timestamps. Failed feeds preserve their accepted data; a prior proposal does not turn a
failed current fetch into success. No independent persistent sync state is needed.

Compare normalized public content after ownership, identity and lifecycle rules,
ignoring only top-level `as_of`, curated-model `curation.checked_at`, and
provider-offer `availability.checked_at` at their defined locations. All other
retained data counts, including unknown extensions, provenance URL/scope,
`available_until`, curation reasons and `expires_at`. Unmapped upstream fields
are not catalog changes. Object key order and formatting are insignificant;
known unordered collections compare by their declared identities. Interface
preference and opaque extension array order remain significant. Numbers compare
exactly after declared normalization, without tolerance or string/ID coercion.
Never ignore a nested unknown field merely because its name resembles a timestamp.

| Evidence time | Assertion whose change permits an update |
| --- | --- |
| Offer `availability.checked_at` | Membership owner's effective owned public fields, provenance and derived lifecycle status |
| Model `curation.checked_at` | Verified curation-owned recommendation fields, including its editorial deadline |
| Source identity `observed_at` / binding `verified_at` | The identity/binding evidence record, excluding its own evidence time |

For each assertion, preserve accepted evidence times when normalized content
matches the accepted source. Otherwise preserve times from the existing sync
proposal when the same assertion and authority/configuration scope still match
and current validation succeeds. For newly changed assertions, record the
actual responsible observation/verification time from this run. A different
pricing authority or manual field edit MUST NOT renew membership evidence;
an availability check MUST NOT renew editorial evidence. Pure timestamp edits
MUST NOT create content revisions. Unchanged identities/bindings likewise MUST
NOT receive new ledger timestamps merely because the audit ran again.

Evaluate curation/expiry at fresh explicit UTC before comparison. A removal,
withdrawal, reappearance or changed grace deadline is content. Retain an already
accepted deadline, or the existing proposal's first deadline for the same
still-valid retention transition under the same policy. Repeated checks before
merge MUST NOT slide it; re-entry follows section 7. Use proposal deadlines only
after current observations/policy independently establish that transition.
When that deadline expires before the removal is accepted, retain the expired
record and its deadline in the managed proposal's source while excluding it
from the public artifact. Repeated runs can then preserve the same removal;
they MUST NOT replace it with a newly started grace period. The expired source
record may be pruned after its public removal is accepted. This is ordinary
curation content, not a check timestamp or separate operational state.
If the required deadline exists in neither accepted nor pending source, a new
transition uses the current evaluation time.
Loss of an unaccepted proposal cannot erase an accepted deadline or affect
provider withdrawal; it may restart an unaccepted editorial grace period.

If desired public content equals the accepted baseline, retain its timestamps
and exact bytes with the same producer encoding. If an existing managed sync
proposal still contains a superseded change, close/reset that proposal or block
its obsolete head from merging; do not leave a stale withdrawal mergeable after
fresh evidence restores the accepted active content. Removing a superseded
proposal is a semantic correction, not timestamp churn. Conditional-write and
audit gates still apply, and unrelated human edits must not be erased.
If it still differs from accepted content, reuse proposal bytes only after the
assertion/deadline rules above produce the same final fields, including evidence
times, as the existing validated proposal except for `as_of`. The reused `as_of`
must not precede the accepted baseline, and the bytes must still match the
current validated source/build. A timestamp-excluding content match alone is
insufficient when authority/configuration changes make old evidence ineligible.
An eligible identical proposal remains needed without another commit.
Otherwise set `as_of` to this run's explicit evaluation time, which MUST NOT
precede the accepted baseline or reused evidence times; report clock rollback
instead of fabricating time. Only newly changed assertions get new evidence.
A changed accepted baseline invalidates stale writes under section 9.1.

Source-only configuration/ownership edits may require a source PR without
renewing public times. Intentional encoding-only migrations may change bytes
without renewing content times. A run creates no source/dist commit or catalog
PR update merely to record a check; run reports remain separate. Offline builds
use stored `as_of`, while consumers still enforce expiry at current UTC and advance their
local cache `checked_at` on every successful download under section 11.

## 10. CI and release contract

### 10.1 Mandatory OpenRouter canonical identity audit

Every scheduled/manual sync and every promotion that writes new artifact bytes
MUST fetch OpenRouter's full model list from
`https://openrouter.ai/api/v1/models?output_modalities=all`, using the
[documented list API](https://openrouter.ai/docs/api/api-reference/models/list-all-models-and-their-properties).
This includes sync runs whose content comparison ultimately finds no changes;
the byte-identical promotion shortcut in section 10.2 is not a sync shortcut.
Require `output_modalities=all`: the API otherwise defaults to text output.
Omit `offset`, `limit`, and every narrowing filter to request the complete list.
Do not substitute a user-filtered catalog, a curated family subset, a provider's
own feed, or the previous run's cached response. Request execution remains
bounded and uses the explicit authentication rules in section 8.2.

The source root has `identity_source: {kind: openrouter, request: ...}`. Its
`request` uses the same URL/header/auth shape as provider feeds, with the fixed
full-list URL above and no narrowing filters. `output_modalities=all` may be in
the URL or `request.query`, exactly once. Unknown identity-source kinds fail
the audit. Authentication is explicit; the documented bearer configuration uses
`auth: {kind: bearer, env: OPENROUTER_REGISTRY_API_KEY}`, bound to a repository
secret by the trusted workflow. An explicitly configured `none` requires
verified anonymous full-list support; a failed authenticated request never
downgrades to anonymous. This source-only configuration is not published.

The workflow MUST perform these stages in order:

1. Fetch and validate one complete identity snapshot for the run. Require a
   successful response with a nonempty `data` array, well-formed unique IDs,
   and understood full-list semantics. Missing/malformed IDs, duplicate IDs,
   truncation, an unexpected continuation, or unsupported pagination make the
   audit unavailable; a successful HTTP status alone is insufficient. Unknown
   optional metadata remains acceptable. If the API changes its completeness
   contract, update the adapter before using it as authority. If `total_count`
   is present it must be a nonnegative integer equal to `data.length`; a nonempty
   `links.next` means incomplete. This checks documented transport/list semantics,
   not a claim to detect arbitrary omissions by the upstream service.
2. Stage provider imports, identity bindings, curation, and any assisted enrichment
   against that same snapshot. These stages may proceed for diagnostic purposes
   when fetching fails, but cannot commit/publish a sync candidate in that run.
3. After all mutations, scan the complete final candidate: every `data.models[].id`
   and every present `data.providers[].models[].canonical_id`, including unchanged,
   non-curated, manually maintained, suspended, and withdrawn records. Every
   value MUST exactly match a `data[].id` in the run's OpenRouter snapshot.
   `canonical_slug`, suffix stripping, case folding, and historical evidence
   are not substitutes. Also validate each provider binding's same-model evidence;
   merely finding a real but unrelated OpenRouter ID does not validate a mapping.
4. Check the source ledger for missing required current bindings and conflicting
   mappings. Report unreferenced historical IDs separately; they may remain in
   the source ledger but cannot justify an absent ID in the public document.
   Unbound native offers remain valid and are explicitly counted, not mislabeled
   as verified canonical IDs. Ordinary sync MUST NOT clear existing IDs to make
   the audit pass. The explicit review-proposal mode below can stage removals
   before this gate. OpenRouter absence never establishes provider withdrawal.
5. Only after a passing audit, run structural validation, deterministic build,
   and stale-dist checks, then commit/propose the complete source transaction and public document.
   Bind the audit to a digest of the complete candidate inputs and the final
   output file SHA-256. Any later source change, including assisted edits or rebase
   changes, invalidates the result and requires another audit. A later publication
   run fetches fresh evidence rather than treating an old PR report as approval.

The machine-readable audit records `outcome` (`passed`, `invalid_ids`, or
`unavailable`), source URL, fetch time, response SHA-256, run observation ID,
candidate digest, final output file SHA-256 when built, counts of checked
references/distinct IDs/unbound offers, and every mismatch with source field
path, provider/native identity where relevant, and diagnostic code. Persist
the public response as a workflow audit artifact for reproduction; never store
request credentials. Reports distinguish `canonical_id_not_found`,
`canonical_binding_conflict`, and `canonical_source_unavailable`.

An explicitly selected review-proposal mode may stage removal of references
absent from that run's validated complete identity snapshot. Existing sources
MUST first pass offline identity and structural validation. A proposal can
unbind an offer or remove a curated recommendation, including before its
rolling retention deadline. It MUST preserve native offers, lifecycle,
interfaces, prices and historical ledger evidence. It MUST NOT guess a
replacement ID or resolve conflicting bindings. Record every staged removal
in `identity_repairs`, with `kind` (`unbind_offer` or
`remove_recommendation`), `canonical_id`, and `reason`
(`canonical_id_not_found`). Offer repairs also include `provider` and
`provider_model_id`. The enclosing audit supplies the observation time, source
URL and response digest. Apply the complete audit, deterministic build and
transaction checks to the repaired candidate before proposing it.

Candidates containing identity repairs MUST be submitted as draft PRs for human
review. Convert an existing ready sync PR to draft before pushing such changes.
The run may stage source and generated artifacts on its proposal branch, but
cannot update the consumer stream. Maintainers review each explicit removal or
provide verified migration evidence before merging. Ordinary sync and final
publication retain strict admission. An unavailable/incomplete snapshot or an
unresolved conflict cannot authorize a repair proposal.

Any invalid referenced ID or unavailable/incomplete identity snapshot fails the
global publication gate and the final workflow status. Preserve the last valid
published document, source bindings, and provider inventory; retain the failure
report and staged proposals for review without updating the publishable sync PR.
A missing ID requires reviewed correction, a verified migration to a current ID,
or removal of the public binding while retaining the native offer and historical
evidence. No provider inventory deletion, guessed remapping, or historical-ID exemption
is allowed. An ordinary provider-feed failure may still permit unrelated valid
updates; failure of this global audit permits no candidate publication.

Offline contributor checks and deterministic rebuilds may use a pinned synthetic
or recorded snapshot. They MUST identify that evidence and cannot claim fresh
OpenRouter validation or satisfy the trusted publication gate. Runtime readers
continue to use admitted registry snapshots without live OpenRouter requests.

### 10.2 Trusted workflow and publication

Scheduled sync runs on trusted repository code, using GitHub repository secrets
explicitly bound to feed environment names. For example:

```yaml
- name: Sync deterministic registry feeds
  env:
    EXAMPLE_REGISTRY_API_KEY: ${{ secrets.EXAMPLE_REGISTRY_API_KEY }}
    OPENROUTER_REGISTRY_API_KEY: ${{ secrets.OPENROUTER_REGISTRY_API_KEY }}
  run: cargo run -p dist-helper -- registry sync --write --propose-identity-repairs --report target/registry-sync.json
```

This is a configuration example, not a request to create a secret. Adding a
credentialed feed includes its explicit workflow env binding and documents the
required repository secret name. Do not export the entire secrets context or
interpolate secret values into shell commands. GitHub supplies an empty string
for an unset secret, and fork PRs normally receive no repository secrets;
see [GitHub's secret handling contract](https://docs.github.com/en/actions/how-tos/write-workflows/choose-what-workflows-do/use-secrets).

PR validation MUST be credential-free and use synthetic fixtures. It MUST NOT
run network feeds from untrusted PR YAML with privileged secrets. Scheduled or
manual trusted sync uses the checked-in feed URL/auth configuration. An assisted
enrichment step receives only its own credentials, not all provider feed keys,
and cannot change feed URLs, auth, ownership, or CI policy as part of sync.

Feed failures are collected, not swallowed. Subject to the global identity audit,
the scheduled workflow validates and proposes successful independent provider
updates, includes the failure summary, and records an unsuccessful final run
status when required automatic feeds fail
or lack secrets. A failure does not publish an invalid document or masquerade as
“already up to date.” Implementation must arrange the report/build/PR steps
and final failure step explicitly so an early nonzero exit does not discard
successful independent results.

Before publication, pass the canonical identity audit, source validation,
deterministic build, and stale-dist check; commit both source and generated
artifacts together. Readers switch a whole validated document atomically.
The trusted publication workflow on the `registry-v1` branch compares exactly
`dist/registry/v1/registry.json` with its prior published bytes. When unchanged
and no obsolete revision copies remain, it skips network access and publication.
Otherwise it audits the final main candidate afresh, rejects an `as_of` rollback
against the major stream, and removes obsolete revision copies during promotion.
A beta MUST NOT replace a stable release. Restrict branch writes to this
workflow. A proposal audit cannot authorize a later, different candidate.
Private cache layout/versioning must prevent an
old unversioned cache from being mistaken for v1. Publish v1 through an explicit
v1 artifact location/configuration; do not replace the legacy consumer's default
feed in place during beta. A historical legacy snapshot may remain pinned, but
v1 code does not maintain a dual-format reader or promise ongoing v0 updates.

## 11. BitRouter first-party consumption profile

This section is normative for BitRouter's model/provider registry integration.
Other readers follow the document and compatibility rules but may choose their
own source and refresh policy. The current gateway implements this profile in
[registry loading](../../../apps/bitrouter/src/providers/registry) and
[background refresh](../../../apps/bitrouter/src/gateway/catalog/refresh.rs). No discovery manifest,
companion file, provider-feed access, or runtime OpenRouter audit is required.

### 11.1 Configuration, default source, and version selection

The `registry` configuration has three consumption settings:

| Setting | Default | Meaning |
| --- | --- | --- |
| `enabled` | `true` | Load and use registry data; `false` also disables registry downloads |
| `url` | Omitted | Complete document URL; when supplied, replaces the build-selected default |
| `auto_refresh` | `true` | Allow startup and periodic background downloads; `false` uses only eligible local data |

These settings do not change locally configured routes or existing credential,
access, and interface eligibility rules. Other application settings may further
restrict whether registry defaults are applied. Artifact downloads MUST NOT
inherit provider inference credentials or source-feed secrets.

Beta and stable v1 readers use the same default URL:

```text
https://raw.githubusercontent.com/bitrouter/bitrouter/registry-v1/dist/registry/v1/registry.json
```

The only distributed v1 document rolls at this URL. A patch, minor or
prerelease never gets a separate path or alias. The packaged offline fallback
is byte-identical at build time and declares the same source and actual
document revision. From the first stable publication onward the stream serves
only stable v1 documents.

The software selects wire major 1 and applies section 3 to every document,
including custom URLs. An explicit `url` is retained across software upgrades;
it is never rewritten to follow a new release or channel. There is no version
negotiation, probing for other majors, or automatic downgrade to legacy files.
An operator pins a particular snapshot by choosing an immutable URL; disabling
`auto_refresh` alone is an offline policy, not a reproducible snapshot pin.
For example, a complete 40-hex Git commit URL pins content, whereas the default
major URL continues receiving updates.

Artifact URLs require HTTPS, except that an explicitly configured custom URL
may use HTTP with a literal loopback IP (`127.0.0.0/8` or `::1`). No DNS name
qualifies for that exception. Such requests connect directly without proxies;
all artifact URLs forbid userinfo and fragments and follow no redirects.
This local-mirror exception does not apply to provider feeds or inference
endpoints, and never changes the public default source.

### 11.2 Startup and cache

When `enabled` is false, BitRouter MUST NOT load registry cache/bundle data or
make registry requests. Otherwise it resolves one source and starts as follows:

1. Load and fully validate that source's disk cache under the installed reader's
   compatibility policy. Use it immediately if valid, even when a refresh is due.
2. If no usable cache exists, try the packaged document. It is eligible only
   when bound to the build-selected default source currently in use and accepted
   by this reader. It MUST NOT supplement or replace a custom source's data.
3. If neither is usable, start with an empty registry. Local routes and control
   surfaces remain available; registry-dependent requests receive normal errors.
4. If automatic refresh is enabled and due, fetch in the background. Startup
   readiness MUST NOT wait for network access. `auto_refresh: false` suppresses
   this download as well as periodic downloads.

Use the platform's user cache directory under a BitRouter-owned namespace.
Private cache encoding/layout is not a wire contract, but its key MUST include
the exact resolved document URL, including query and Git revision, and wire
major. Never infer a source for an old unbound cache, mix legacy/v1 data, or
reuse another source's document or HTTP validators. Cache the complete document, preserving
unknown data, and revalidate it on every load. Bundled and cached data are whole
alternatives, never a field-by-field union.

Cache metadata records `checked_at`, the local UTC time of the last successful
download and admission for that source. Reading a cache, loading a bundle, or
failing a refresh does not advance it. Bundled data alone has no successful
remote check. A missing, invalid, or future `checked_at` makes a refresh due;
it does not invalidate an otherwise valid document. Cache age only schedules
refresh; it grants no new model availability or curation evidence. Expiries
continue to apply against current UTC even while offline.

### 11.3 Automatic refresh and failures

With `auto_refresh: true`, a refresh is due when there has been no successful
check or 24 hours have elapsed since `checked_at`. A running host MUST schedule
that background refresh without requiring restart or an inference request.
Only one refresh for the selected source may be in flight. Use a complete GET
of the configured document; HTTP conditional requests are not required by this
profile. Each attempt has a 5-second connection timeout and 15-second total
HTTP timeout, plus bounded response size and parser depth under section 3.3.

Only a successful HTTP 200 containing a complete valid compatible document
counts as success. Do not follow redirects or fall back to another URL. A
candidate whose `as_of` precedes the current document for the same source is
rejected as a rollback; switching to an explicit historical URL is a source
change, not an exception to this check.

After validation, atomically replace the registry view used by subsequent route
selection, respecting local overrides and execution gates. In-flight requests
may finish against their captured view. Persist the full accepted document and
`checked_at` atomically; a failed disk write MUST preserve the old disk cache,
report unavailable persistence, and keep the new valid in-memory view active.
A valid identical download also advances `checked_at`. No download or cache
operation rewrites `as_of` or provider/model evidence timestamps.

A locally configured provider `models` list is a complete explicit routing
inventory: its model constraints, protocols, and prices remain authoritative.
An empty local provider stub may instead opt into the registry inventory.
Automatically discovered models do not constitute an explicit local inventory.
Once a registry owns that inventory, same-source refresh and ordinary reload
MUST keep it unavailable when its provider is withdrawn or its contract is
unsupported. Generic direct routing or model discovery MUST NOT bypass that
restriction. A supported provider record can restore it. This ownership is
process-local: restart, source changes, or disabling and re-enabling the
registry use startup selection again. A custom provider absent from the
selected startup document remains a local provider; no ownership history is
added to the wire document or cache. A complete explicit local inventory
continues to override registry ownership.
Registry-only refresh uses the last applied local configuration, never pending
file edits, and shares serialization with ordinary configuration reload. A
candidate waiting for that serialization is not yet a successful check and
must not become the cache or schedule the next 24-hour interval.

After success, the next automatic check is due 24 hours later. After any
download/admission failure, retain the current document and retry once after
1 hour; never spin or retry on every routed request. Failure backoff may be
process-local; a restart may make one new attempt when the cache is still due.
If persistence failed after admission, use the successful check's in-memory
schedule and report that it was not saved. With no retained document, the same
eligible-bundle/empty fallback from section 11.2 applies. Retry scheduling does
not suppress the corrective or upgrade diagnostic in section 3.3, and does not
claim that a compatibility problem has been resolved.

Disabling automatic refresh cancels scheduled downloads. Disabling the registry
also removes its contribution to subsequent routing. Changing only
`auto_refresh` retains the admitted document and applies the new scheduling
policy. A source change or re-enabling the registry reapplies startup selection.
Discard late responses from a previous configuration. Never retain the previous
source as fallback.

Registry updates do not install software, fetch adapters, enroll subscriptions,
or grant credentials.

### 11.4 Beta-to-stable transition

The first stable publication keeps the v1 URL and cache key. A beta reader
applies section 3 to that document and can adopt it if compatible. Stable
software revalidates cached data and accepts only stable v1 documents. If a
cached prerelease is ineligible, use the same-source stable bundle or ordinary
empty fallback and refresh under the configured policy. Explicit URLs remain
unchanged, including immutable snapshot pins. No reader follows another major
automatically. A later major requires its own path and supporting software.

## 12. Conformance and stable freeze

Implementations are evaluated against the [conformance requirements](conformance.md)
for the roles and features they support. Schemas express structural rules; they
do not replace identity, ownership, lifecycle, billing, or routing semantics.
A claim of conformance must identify the supported protocol revision and roles.

Stable v1 freeze requires complete structural schemas with open extension points,
consistent worked examples, and verified old-reader/new-data compatibility.
The producer/consumer obligations and compatibility commitments in this contract
remain authoritative independently of implementation layout and release cadence.

## 13. References

External references explain why the feed contract is deliberately explicit:
[OpenAI's listing](https://developers.openai.com/api/reference/resources/models/methods/list)
returns IDs and basic metadata, not a complete price/capability contract.
[Claude's listing](https://platform.claude.com/docs/en/api/models/list) has cursor
pagination and lifecycle semantics. These are distinct wire responses even
though both use a `/v1/models` URL. Refer to provider documentation when enabling
each actual feed; the fictional examples above are not provider configurations.

Project ID: `registry`

Coverage: [Rust contract checks](../../../crates/bitrouter-registry/tests/admission.rs).

## Version compatibility

The split version fields and required-feature declarations govern admission. Preserve unknown descriptive members on round-trip. Unknown mandatory requirements prevent use of the affected data. See the [shared compatibility rules](../README.md#compatibility-over-a-supported-major).
