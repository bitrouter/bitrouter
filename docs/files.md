# Managed files

Enable original file storage in an OSS gateway using SQLite or PostgreSQL:

```yaml
files:
  enabled: true
```

Files defaults to disabled. Restart after changing this setting or its limits;
configuration reload cannot activate it. MySQL is outside the supported Files
backends. Both ordinary gateways and tenant execution hosts support Files.

Upload a PDF, UTF-8 text file or image with the OpenAI Files API:

```sh
curl http://127.0.0.1:4356/v1/files \
  -F purpose=user_data \
  -F file=@report.pdf
```

The returned `file_br_…` ID identifies a persisted original in this instance's
database. Reuse it in later requests and with other compatible models/providers.
Every request sends native inline content to its selected provider. Input tokens
and provider limits still apply on each use.

For example, with the official OpenAI SDK:

```ts
const file = await client.files.create({ file: upload, purpose: "user_data" });
await client.responses.create({
  model: "provider/model",
  input: [{ role: "user", content: [{ type: "input_file", file_id: file.id }] }],
});
```

Use `input_image.file_id` for Responses images. Messages documents and images use
`source: { type: "file", file_id: file.id }`. Chat PDF input uses
`{type:"file",file:{file_id:file.id}}`; Chat images use the gateway extension
`{type:"image_url",image_url:{url:"bitrouter-file://" + file.id}}`.
This URI is accepted by the official SDK as a string; it is expanded before send.
Text files stay native documents on Responses/Messages; Chat inline files support
PDF only, including tool-result media. Explicit Responses image/PDF detail
settings survive managed tool-output resolution. Messages document title/context/citations/custom chunks stay native;
conversion refuses attributes the selected protocol cannot represent.

Only inline-capable targets can use these IDs. DeepSeek uploaded PDF parsing is
outside this feature. Provider file IDs still belong to their issuing accounts.
No upstream upload, extraction index or async task queue is created.

Use the same endpoint and credential for metadata, listing, download and deletion:

```sh
curl http://127.0.0.1:4356/v1/files
curl http://127.0.0.1:4356/v1/files/FILE_ID
curl http://127.0.0.1:4356/v1/files/FILE_ID/content --output original.pdf
curl -X DELETE http://127.0.0.1:4356/v1/files/FILE_ID
```

With authentication enabled, include the same virtual key used for inference.
Keys belonging to the same user share files. The default local `skip_auth` mode
shares originals with every caller that can reach that gateway; launch labels
do not isolate users. Changing the database changes the file installation.
On a tenancy host, use its existing Bearer access credential. File scope is the
installation/tenant/principal, requiring explicit `files.read` and/or `files.write`
in the credential and current role. Existing keys need newly issued grants.
Executions uses beta.5; Control uses beta.3. Upgrade consumers with the server.
Repeating an equivalent Executions PUT after deleting its file returns the
original execution. Recovery never reruns inference under a new ID.

The stable Anthropic Files API uses the same paths with an admitted
`anthropic-version` header, native metadata and `page` pagination. Its upload
omits `purpose`. Unlike upstream Anthropic input files, these originals are
available for download. Legacy Files beta requests are rejected.

Files do not expire unless requested. OpenAI uploads may send
`expires_after[anchor]=created_at` with `expires_after[seconds]`; Anthropic uploads
use `expires_in_seconds`. Both accept one hour through thirty days. An optional
`Idempotency-Key` header permits an explicit retry after a lost upload response;
reuse the same key, filename, content and expiration options. Keys are retained
for 24 hours. Deleting or expiring a file cannot revive it through such a retry.

Defaults: 32 MiB/PDF, 4 MiB/text, 20 MiB/image; PNG, JPEG, WebP and static GIF.
Animated PNG/WebP/GIF are refused. Images are limited to 16 megapixels and 8192 pixels per axis. Original-byte
quotas default to 1 GiB/user and 4 GiB/instance. Each inference allows 16 references and 32 MiB of original bytes; final JSON
including base64 must also fit the target limit (16 MiB across Executions).
Record limits include retained
tombstones for 24 hours. Back up the complete database while stopped or with a
consistent database backup; originals and replay records belong to that backup.
After schema upgrade, rollback requires the original binary and its matching
pre-upgrade backup.

See the [API and storage contract](../specs/behavior/gateway/managed-files.md)
for limits and the Rust SDK's `upload_file`, `files`, `file`, `file_content` and
`delete_file` methods for bounded native clients.

Messages document citation replies preserve page, character and custom-block
locations in JSON, SDK history replay and SSE. Foreign output wires refuse
those locations. A target whose serialized file input is too large is excluded
so routing can try another compatible target; no fitting target returns 413.
The same limit is checked on the final body after shaping and continuation.

On native Messages history replay, citation `file_id` is an output-only field
and is omitted. Responses tool-output cache breakpoints and explicit filenames
are refused because those tool-output attributes have no classified projection.
