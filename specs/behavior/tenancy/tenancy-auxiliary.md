# Owned OAuth and retained auxiliary evidence

Owned OAuth extends the existing execution owner and authority transaction
actor. It adds no separate public endpoint, public authority type, service or
Cargo feature. Dispatch requires the opt-in, single-process tenant service and
live authority, storage and admission fences. The service supports file-backed
SQLite on Unix and PostgreSQL with `db-postgres`. See the
[tenancy API](../../protocol/control/README.md#tenant-administration) for public formats.
Functional behavior does not itself establish performance qualification.

## OAuth credential lineage

An installation manifest may explicitly import a Claude Code OAuth seed and its
known Anthropic registration. The profile pins provider, account, token endpoint
and client ID. Production accepts only the existing registration values; tests
use an explicit loopback exception. No provider-name lookup, host credential file
or ambient auth plugin can supply a missing owned credential.

Encrypted live credential slots and private auxiliary receipt facts retain
the credential lineage. The resource revision describes the immutable seed. The
live slot carries a monotonic generation and Ready, RefreshStarted or quarantined
state. Reimporting an identical seed preserves the live generation and ciphertext;
it cannot restore a missing slot or replace another revision occupying that slot.
Startup authenticates both the encrypted token and its retained resource lineage.

The current OAuth consumer supports retained native Messages routes to Claude Code,
with one candidate per selected chain and no learned policy or passthrough headers.
Reserved auth and Claude Code headers cannot be overridden by fixed header rules.
Ordinary `/v1/messages` requests use that consumer after tenant admission.
Explicit ordered deployment selection rejects OAuth before provider I/O. Other
protocols and arbitrary OAuth registrations remain outside this consumer.

Every refresh belongs to the original execution and exact credential generation.
Current permissions are checked after credential reads and immediately before
the refresh POST and model request. RefreshStarted is committed before sending.
A successful response yields one encrypted replacement retained by the execution
owner until its durable commit is acknowledged. Revocation during refresh can
prevent the model request while still permitting the admitted replacement to be
settled. A stale generation cannot authorize a model send.

The refresh uses one POST with redirects, automatic retries and proxy discovery
disabled. Its budget is at most 30 seconds and never exceeds the execution's
remaining deadline. The response is bounded at 256 KiB, including chunked bodies
without Content-Length. Access and refresh tokens each have a 64 KiB bound;
serialized token JSON is bounded at 256 KiB. Retained slot cardinality has no
fixed ceiling; startup validates bounded metadata/payload pages and live views
load exact slots. `tenancy.capacity` controls live memory and unknown-work
admission independently of retained slot count.
Invalid responses and ambiguous sends cannot trigger another refresh. SQL
uncertainty retains the real owner and its database file lease.

## Historical input-count evidence

The gateway retains validation and read compatibility for input-count facts in
existing terminal receipts. Their version-2 envelope binds at most two ordered
observations to the original credential, candidate and prompt/request digests.
Known counts, explicit rejections, unsent work and unknown outcomes remain
distinct. Reading or validating those records does not repeat the count request.

The current execution pipeline does not run automatic input counting, context
reduction or a second count. Retained configuration fields and historical facts
do not enable those operations. A profiled target requiring
`input_token_counting` is rejected. See the
[retained evidence validator](../../../apps/bitrouter/src/tenancy/receipts/auxiliary/count.rs)
and [profiled-target validation](../../../apps/bitrouter/src/tenancy/resources/execution.rs).

## SQLite transaction ownership

Mutating authority/receipt transactions acquire SQLite write intent before their
first application read, using a zero-row update of the required ordinary
`main.tenancy_installation` table on the same owned transaction. Direct EvalStore
writers use their own required `main.eval_subjects` table, including standalone
Eval stores. The guard changes no business rows and adds no marker or migration.
Pure reads stay deferred; other database backends keep their existing isolation
choices.

This prevents a separate optional writer from committing between a mutation's
read snapshot and its write upgrade. It does not remove ordinary SQLite writer
contention. BEGIN, intent acquisition, body and cleanup share the existing owner
and deadlines. An intent failure after BEGIN retains the real transaction through
acknowledged rollback or the existing unknown-outcome custody; it is not a
pre-BEGIN acquisition failure. No optional-task join, pool exclusion guard,
provider/transaction retry, new queue or renewed timeout participates.

## Receipts and cleanup

Current refresh facts and historical count facts occupy mutually exclusive,
bounded auxiliary state. They do not create model attempts or invent model
token usage. Refresh facts are committed with the terminal receipt; reads and
startup inventory validate the immutable digest and unknown-work projection.
Started refreshes without a terminal receipt and later unknown terminal receipts
share one capacity entry for their execution.

An unclean auxiliary result prevents a success acknowledgement even when model
usage is known. Joining a known durable terminal record for cleanup does not
acknowledge successful result delivery. Unknown storage, unacknowledged credential
replacement and unfinished producers continue to prevent a clean shutdown.

Capture cleanup also retires a completed oneshot receiver before processing its
result. Cancellation before completion retains the receiver; completion with an
unknown transaction outcome retains the pending input and sticky uncertainty.
Cleanup must not poll a completed receiver or treat its removal as proof that a
request was never admitted.

## Qualification

Qualification requires tests against the current source, including HTTP/1.1 and h2c JSON/SSE ingress,
revocation and generation races, real consuming COMMIT/ROLLBACK failures, file
lease custody, auxiliary accounting, reduced features and real database backends.
Ingress HTTP/2 checks do not establish upstream HTTP/2 behavior. These functional
tests do not establish throughput, RSS, provider cost or full cold recovery.
