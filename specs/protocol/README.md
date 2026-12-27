# Maintained format specifications

Specifications are reserved for formats with significant forward/backward
compatibility consequences. Admission and review follow the
[documentation policy](../repository/README.md).

| Object | Canonical specification | Why it needs a maintained format contract |
| --- | --- | --- |
| Published model/provider registry | [Registry v1](registry/README.md) | Independent publishers/readers, persisted caches, identities, schema and revision compatibility |
| Application configuration | [Configuration formats](configuration/README.md) | Existing YAML files, defaults, startup tenancy, routing weights and strict readers |
| Portable model-routing policy | [Policy](policy/README.md) | Independently authored policy files, SDK submissions, retained source and model-only execution semantics |
| Control HTTP API | [Control](control/README.md) | Authorized management clients, resource revisions, guarded writes and recovery |
| BitRouter-owned service messages and APIs | [Service API](service-api/README.md) | Independently updated clients/services, authentication and instance binding, resource revisions, usage evidence, errors, replay, cursors and persistent identities |
| Caller-addressed executions | [Executions](executions/README.md) | Independent submitters and receipt readers rely on scoped caller IDs, immutable routing intent, durable replay and versioned facts |
| Routing evaluation artifacts | [Eval](eval/README.md) | Subjects, results and frozen snapshots retained independently by external evaluators and offline learners |

## Contract identifiers and revision dimensions

A normative contract is identified as `<namespace>/<SemVer>`, for example
`policy/1.0.0-beta.1` or `registry/1.0.0-beta.8`. The complete string is a
qualified contract identifier; only its suffix is a SemVer version. Namespaces
are lowercase and exact. Each linked specification declares its current revision. Versions from different
namespaces are unrelated. Build metadata MUST NOT select different semantics.
Beta support is explicit. Registry opts into same-major admission during beta.
An incompatible beta change increments `beta.N`; published semantics are not
replaced under an existing identifier. Stable contracts state their compatible
extension rules and follow SemVer. Editorial clarification does not change the
contract's accepted data or behavior.

New independently consumed artifacts carry a required `spec_version` with that
qualified identifier. Missing, wrong-namespace and unsupported versions fail
visibly. This convention does not silently change existing wire fields:
Registry beta.8 carries integer `version` and unqualified `spec_revision`;
`registry/1.0.0-beta.8` is its qualified reference in prose. Changing its envelope
requires its own reviewed beta revision, publisher, reader and cache tests.

Keep these dimensions separate:

- Contract identity/version specifies interpretation and compatibility.
- Resource revisions, head CAS, authority revisions and configuration generations
  identify mutable-management state; they are not SemVer versions.
- Content digests identify bytes or a defined canonical representation. Each API
  states whether it hashes public source or compiled internal representation.
- Software and SDK packages share the workspace release version; it is independent
  of each format contract.
- URL namespaces and message discriminators retain their own scoped semantics;
  third-party protocols keep upstream versioning.
- JSON Schema `$schema` identifies the validation dialect, while `$id` identifies
  the schema resource. Neither replaces the artifact's `spec_version`.

Do not duplicate a contract discriminator with another independently editable
major/version field. A transport or feature is not a new contract namespace
unless it owns a genuinely independent compatibility boundary.

Each object has one specification. A transport, profile or feature is a section
of that object's contract when it needs the same compatibility review; it does
not get another independently maintained spec. Supporting schemas, examples and
conformance cases are indexed by the canonical entry. Existing build-consumed
schemas may retain their shared contract paths; do not create a duplicate schema.
See the [resource provisioning](service-api/README.md#resource-provisioning)
and [execution usage evidence](service-api/README.md#execution-usage-evidence)
sections for resource and evidence payloads. Keep revision/stability
status distinct from URL, message, file-format and software-release versions.

A change requires deliberate review of both compatibility directions, rejected
and unknown values, defaults, migrations and failure/replay semantics. Update
schemas/DTOs, examples and cases with the specification. Beta changes may be
incompatible, but must be explicit and reviewed. Publishing a beta draft does
not assert implementation availability in every feature or deployment profile.

The [architecture map](../../DEVELOPMENT.md) describes source ownership. Existing
machine-readable observation declarations remain their single field catalog;
adding a second prose spec would duplicate it. Third-party protocols retain
their upstream standards. Neither a file named `SPEC` nor a list of current
runtime behaviors is sufficient reason to create a new specification.

## Rust definitions and conformance

`bitrouter-ai` owns the code-side version identifiers. Control, Executions,
Policy and Eval declare their active tags alongside the typed envelopes
enabled by the default `contracts` feature. The [revision module](../../crates/bitrouter-ai/src/revision.rs)
owns the Configuration, Registry and Service API identifiers and shared version
admission. Configuration and Registry implementations consume those constants.
The Service API identifier describes the specification and existing records
continue to carry their individual discriminators. Read a peer's capabilities
to determine which interfaces a given deployment serves.

The [revision test](../../crates/bitrouter-ai/tests/version_specs.rs) verifies
that each code identifier matches the first backtick-delimited identifier on
its specification's `Status` line. Later references to superseded revisions
do not declare the active version. Each protocol's conformance suite checks
wire handling.

## Compatibility over a supported major

Maintain one living specification, decoder and cumulative conformance suite
per family and supported stable major. Mark new features with the minor that
introduced them. Tags preserve older text. Maintain parallel major adapters
only while both majors have an explicit support commitment.

[Registry](registry/README.md#31-version-lifecycle) checks compatible same-major
beta and stable data with one decoder. Other live beta readers accept only the
active prerelease. Each installed contract
determines admission. Callers cannot enable retired revisions. Advance the
beta number when changing a closed grammar, defaults, authorization, or
observable semantics. Coordinate producers and consumers at cutover. Retiring a
wire writer or reader never releases an existing execution ID or invalidates
the original bytes of retained evidence.

A stable reader first checks the namespace, SemVer syntax, stable status and
supported major. Admit both older and newer stable minor/patch revisions to the
same decoder. A newer reader must preserve all valid older requests, omitted
field defaults, outcomes, units and idempotency. An older reader can process a
newer message using shared semantics. Only explicitly open descriptive fields
may be skipped. Reject unknown mandatory commands, constraints or capabilities
before effects. An unknown evidence value cannot establish authorization,
usage, settlement or permission to retry. Relays preserve unknown bytes where
the owning format requires lossless forwarding or verification.

Writers targeting an older peer use shared operations or explicitly request a
feature and handle unsupported-before-execution. New unsolicited output must be
readable by compliant old readers. Adding an optional member to a closed
response requires opt-in or a new major. Patch releases repair conformance;
minor releases add compatible features. Only a new major may reinterpret a
stable promise. Storage migrations, receipt revisions and signed content
identities evolve independently. Never replace a historical digest by hashing
its projection into today's wire format.
