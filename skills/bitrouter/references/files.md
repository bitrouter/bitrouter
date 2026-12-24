# Files resources

Files defaults to disabled. Enable with `files: { enabled: true }` and restart.
Use SQLite or PostgreSQL; MySQL cannot enable Files. Configuration reload cannot
apply Files settings. The resource API lives on the inference listener at
`/v1/files`, with OpenAI user_data and stable Anthropic dialects. Ordinary gateway virtual keys resolve stable user owners. Tenancy hosts use
the existing principal-scoped authority with explicit files.read/files.write. Local skip_auth callers
share one local owner; launch tags never create file authorization scopes.

Only PDF, UTF-8 text and PNG/JPEG/WebP/static GIF originals are supported.
No upstream Files upload, retrieval index, Batch or async inference is created.
Use IDs with Responses input_file/input_image file_id, Messages document/image
source type:file, Chat PDF file.file_id, or the Chat image extension
bitrouter-file://file_br_…. Supported tool-result positions are resolved too.
Only native inline-capable targets are eligible; DeepSeek uploaded PDF parsing
is excluded. Messages context/citations/custom chunks are native-only; unsupported
cross-protocol attributes are refused. Chat inline documents require PDF.
Executions beta.5 freezes first-admission file descriptors with the execution
claim. Repeated equivalent PUT returns the original, even after file deletion.
An inner Core receives only native inline data and creates no file resource.
Control beta.3 / service-api beta.7 add explicit file permissions; old credentials
do not acquire them automatically. Upgrade clients and servers together.

Uploads return `file_br_…`. List, retrieve, download and delete through the
same credential. Persist originals by backing up the complete gateway database.
Default limits: 32 MiB PDF, 4 MiB text, 20 MiB image; 1 GiB/1000 records per
owner and 4 GiB/10000 records per installation. Retained tombstones count toward
record quotas for 24 hours. Use an explicit Idempotency-Key for upload retries;
never automatically retry an uncertain inference or change its execution ID.

Inference is bounded to 16 references / 32 MiB originals and two concurrent
preparations. Final encoded body limits include base64: 48 MiB Chat/Responses,
32 MiB Messages, 16 MiB complete remote Executions submission.

Native Messages citation locations survive JSON, SDK replay and SSE; foreign
output wires refuse them. Wire limits apply after final request shaping; an
oversized target is excluded before trying the next route (all too large: 413).
Cleanup reserves a byte-bounded batch and shrinks it under storage pressure.

Responses tool-output cache breakpoints and explicit filenames are refused.
