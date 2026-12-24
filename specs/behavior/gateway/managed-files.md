# Managed file resources

The gateway owns original bytes in its configured SQLite or PostgreSQL database.
This resource API is explicitly enabled with `files.enabled: true`. It defaults
to disabled. MySQL cannot enable Files. Managed IDs are resolved in typed input positions before route admission and
rendered as native inline data for the selected target. No upstream file upload
or remote file import occurs. See the [design](managed-files-proposal.md).

## Ownership and authentication

The product's resource API uses the same `AuthHook` credential resolution as
ordinary inference. With `server.skip_auth: true`, requests share the local
owner regardless of credential or launch attribution. Otherwise a current
active, unexpired virtual key establishes its stable user owner. Two keys for
the same user share files; different users cannot discover or read each other's
IDs. Owner selection is never accepted from form fields or headers. Each
installation is scoped by its database; public IDs do not grant access.

In tenancy mode the owner is the persistent installation, tenant and principal,
resolved by the existing authority service. Reads and inference references require
`files.read`; publication and deletion require `files.write`. Each requires a
current active tenant, binding, explicit credential permission and whole-tenant
scope. Viewer grants read; Editor and TenantAdmin grant read/write. Existing
credentials gain no permissions automatically. Audit/recovery credentials receive
no file authority. The Files dialect never changes the authenticated principal. Tenant Files accepts
one Bearer credential or the existing Messages x-api-key form; ambiguous
credential headers are refused.
Mutations and lifecycle cleanup use the existing fenced writer and storage budget.

## API dialects

The following routes are available on the inference listener:

| Route | Operation |
| --- | --- |
| `POST /v1/files` | Upload one complete multipart original |
| `GET /v1/files` | Owner-scoped, active-only pagination |
| `GET /v1/files/{id}` | Metadata |
| `GET /v1/files/{id}/content` | Original bytes, attachment, private/no-store |
| `DELETE /v1/files/{id}` | Revoke new reads and reclaim original bytes |

IDs have the form `file_br_` followed by 32 lowercase hex characters.
OpenAI requests omit `anthropic-version` and upload with `purpose=user_data`.
Stable Anthropic requests specify an admitted `anthropic-version`, omit purpose,
and receive Anthropic metadata/list/delete envelopes. Unknown/duplicate versions,
legacy `files-api-*` beta headers, unsupported fields and duplicate multipart
fields are rejected. The dialect never establishes authority.

OpenAI list accepts `after`, `order=asc|desc`, `limit=1..1000` (default 100), and
`purpose=user_data`. Ordering is `(created_at,id)` with an exclusive cursor.
Anthropic list accepts `page` and `limit=1..1000` (default 20), returns `next_page`
and sorts newest first. Cursors refer only to their authenticated owner's
records; Anthropic page cursors cannot be passed as OpenAI `after` IDs.
Anthropic `ids` filtering is outside this initial subset and is rejected.

Success is HTTP 200. Anthropic metadata explicitly reports `downloadable=true`:
unlike upstream Anthropic input files, this service retains a downloadable
original. Stored display names never become response header values.

## Publication, expiration and replay

Uploads retain exact bytes after MIME validation: PDF signature, bounded image
decoding (PNG/JPEG/WebP/static GIF), or UTF-8 text. This does not perform PDF
extraction or validate every PDF object. Text is normalized to `text/plain`;
text MIME aliases do not change the bytes. MIME/body conflicts are rejected.
The entire bounded upload is received and validated before its SQL publication
transaction. Incomplete/disconnected uploads never publish partial resources.
Metadata, 256 KiB chunks, quota counters and optional replay records commit
atomically. No provider Files endpoint is called.

OpenAI expiration uses `expires_after[anchor]=created_at` and
`expires_after[seconds]`; Anthropic uses `expires_in_seconds`. The supported
common subset is 3600..2592000 seconds. Omission means no automatic expiration.
Expired originals are immediately invisible; bounded maintenance reclaims their
bytes. Deleted/expired tombstones count toward the file-count budget until their
24-hour retention ends, preventing unlimited metadata growth through deletion.

An optional printable ASCII `Idempotency-Key` (1..255 bytes) is scoped to owner
and dialect for 24 hours. Equal content/MIME/name/expiration options return the
original object without extending its lifetime; different input returns 409.
A deleted/expired original returns 410 during retention. The server never
creates a replacement on an uncertain commit. Clients must retain the same
key for an explicit retry after a lost upload response.

## Bounds and configuration lifecycle

Default limits are 32 MiB/PDF, 4 MiB/text, 20 MiB/image, 16 megapixels/image,
8192 pixels/axis, two concurrent uploads/owner and four/instance. The configured
`max_file_bytes` can lower the 32 MiB ceiling. Decoder allocation is bounded.
Downloads have a four-request instance budget retained while streaming.
Upload/download preparation has a 60-second deadline. Upload limits are scoped
to the Files routes and do not widen or shrink inference JSON ingress.

Default SQL quotas: 1 GiB and 1000 records/owner; 4 GiB and 10000/instance.
Concurrent publication reserves global and owner counters transactionally.
Deletion frees original-byte quota; tombstone cleanup later frees record quota.
Invalid input is 400, missing/invisible IDs 404, replay conflicts 409, expired
replay 410, file-size limits 413, unsupported MIME 415, capacity 429 and storage
unavailability 503. Each dialect uses its own native error envelope.

All `files` settings are startup-only; reload reports `restart_required`.
Schema/marker publication shares the gateway's migration transaction. Previous
SQLite/PostgreSQL output-store formats upgrade without erasing unrelated data;
old binaries reject the new marker. Roll back using the pre-migration backup
and its matching binary. Never drop file tables to repair an active store.

## Inference and Executions

| Input | Managed reference |
| --- | --- |
| Responses document / image | `input_file.file_id` / `input_image.file_id` |
| Messages document / image | `source: {type: "file", file_id: "file_br_…"}` |
| Chat document | `file: {file_id: "file_br_…"}` |
| Chat image | `image_url: {url: "bitrouter-file://file_br_…"}` gateway extension |

Resolution walks only codec-recognized file positions, including supported tool
results and native Messages custom document image blocks. It never scans arbitrary
JSON or text. IDs, kind mismatches, malformed local URIs, unknown, expired, deleted
and foreign-owner files fail before dispatch. Other provider IDs retain ordinary
provider-account affinity; shared-credential Executions still refuse them.

Each preparation accepts at most 16 occurrences and 32 MiB total originals, counting
repeats. Two preparations per instance bound concurrent inline memory. Original
chunks are size/digest verified under a read snapshot before use. Final native JSON,
including base64 and attributes, must fit 48 MiB (Chat/Responses), 32 MiB (Messages),
or the complete 16 MiB remote Executions submission. No size failure triggers an
upstream upload. Route admission reruns for every target. `document_inputs`
compatibility distinguishes `native_inline` (default), `text_only` and
`uploaded_only`; image support is independent. DeepSeek uploaded documents remain
outside this inline scope. Chat inline documents accept PDF only. Plain text stays
a document on Responses/Messages. No text extraction or conversation flattening occurs.

Messages title/context/citations/custom chunk boundaries and cache hints survive
native transport. Unsupported document attributes are refused across protocols.
Responses PDF detail survives native transport and is refused where no matching
slot exists. Images retain their own detail admission. See [file input conversion](file-inputs.md).

Executions `executions/1.0.0-beta.5` admits authorized managed references. Equivalent
PUT first resolves the original execution claim and returns 303, even after file
deletion or restart. The frozen request identity encoder is unchanged. First
submission prepares verified inline bytes in bounded RAM, then atomically validates
the live file descriptors and stores a private immutable metadata manifest with
the execution claim. Deletion winning that transaction prevents admission; deletion
after admission can reclaim the SQL original while the admitted task retains its
prepared bytes. No expanded request is durably duplicated. The task owns the memory
permit independently of the submitting HTTP connection. Current file authority is
rechecked through the execution send gate. File deletion alone does not revoke an
admitted snapshot. Cancellation uses the existing execution lifecycle.

This is an in-process input lease, not a persisted resumable input queue. After a
process loss, recovery returns the original execution facts; it does not reload the
file or rerun inference. Old beta.4 durable attempt records remain readable through
the active beta.5 view. Live beta.4 requests are rejected. Stop admission, drain and
upgrade Executions consumers together; roll back only with a compatible backup.
Control beta.3 / service-api beta.7 add the explicit file permission vocabulary.

Across two Cores, the outer Core resolves and sends self-contained native input;
the inner Core sees no outer file ID/owner/manifest and creates no file resource.
Async inference and provider file replicas remain separate work.

Verification: [official SDK/process and two-Core acceptance](managed-files.test.ts),
[Rust HTTP/store/SDK acceptance](../../../apps/bitrouter/src/files/tests.rs)
and [official SDK process acceptance](managed-files.test.ts).

Native Messages document citation output retains document indices and exact
page/character/content-block locations on the corresponding text block in JSON,
SDK history replay, stream collection and `citations_delta` SSE events. These
closed native shapes are validated; foreign output encoders refuse them.
Responses managed tool-output media retains explicit image/PDF detail. The
Chat inline PDF restriction also applies inside tool results.

Per-target wire-size limits exclude that candidate and permit another target.
If no candidate fits, return 413. Recheck the actual request body after all
shaping, continuation substitution and authentication, before every JSON/SSE send.
Cleanup selects a deterministic prefix capped at 32 records and 32 MiB original
bytes, reserves that exact batch, reduces it on capacity refusal and executes
only those selected rows. The multipart whole-form bound reports 413 as well
as the per-file byte bound. Pre-Files SQLite archives retain current capacity
projection validation during restore and upgrade.

Citation `file_id` remains visible on native output and is omitted on Messages
request history replay; it is not an input file reference. Array/delta metadata
is accepted only at its matching text/stream slot. Responses tool-output cache
breakpoints and explicit filenames are refused, including on managed media. Envelope-only
size overflow remains a pre-send candidate exclusion even for a pinned remote
deployment; ordinary ambiguous remote failures remain terminal.
