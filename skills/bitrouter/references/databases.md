# Gateway databases

SQLite is always compiled in and defaults to `sqlite://./bitrouter.db`.
Official default builds also support PostgreSQL using `postgres://` or
`postgresql://` URLs. Source builds with `--no-default-features` must add
`--features db-postgres` to use PostgreSQL. Configure `database.url` in the
gateway configuration; commands exposing `--db` accept the same backends.

MySQL support and the `db-mysql` build feature have been removed. MySQL URLs
fail before connecting, without falling back to another database.

Before upgrading a MySQL deployment, stop writers, take a verified backup,
and move the data to SQLite or PostgreSQL using an operator-validated transfer
procedure. BitRouter does not provide an automatic cross-backend data-transfer
command. Changing `database.url` selects a database; it does not copy existing
data. Verify the destination schema and records before directing traffic to it.
Existing supported SQLite and PostgreSQL store formats retain their upgrade paths.
