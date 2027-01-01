//! Read-only dataset selection before migration, authority claims or WAL changes.

use anyhow::{Context, Result, ensure};
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};

pub(crate) const LEGACY_GATEWAY_SQLITE: &str = "m20261118_000006_gateway_sqlite";
pub(crate) const PRE_EXECUTIONS_SQLITE: &str = "m20261124_000008_gateway_sqlite_capacity";
pub(crate) const PRE_PROVENANCE_SQLITE: &str = "m20261201_000011_gateway_sqlite_executions";
pub(crate) const PRE_FILES_SQLITE: &str = "m20261220_000015_gateway_sqlite_execution_outputs";
pub(crate) const PRE_CONVERSATIONS_SQLITE: &str = "m20261222_000017_gateway_sqlite_files";
const PRE_CONVERSATIONS_POSTGRES: &str = "m20261222_000018_gateway_postgres_files";
pub(crate) const GATEWAY_SQLITE: &str = "m20270101_000019_gateway_sqlite_conversations";
pub(crate) const GATEWAY_POSTGRES: &str = "m20270101_000020_gateway_postgres_conversations";

pub(crate) fn pre_conversations_marker(backend: DatabaseBackend) -> &'static str {
    match backend {
        DatabaseBackend::Postgres => PRE_CONVERSATIONS_POSTGRES,
        _ => PRE_CONVERSATIONS_SQLITE,
    }
}

pub(crate) fn pre_files_marker(backend: DatabaseBackend) -> Option<&'static str> {
    match backend {
        DatabaseBackend::Sqlite => Some(PRE_FILES_SQLITE),
        DatabaseBackend::Postgres => Some(PRE_FILES_POSTGRES),
        DatabaseBackend::MySql => None,
    }
}

pub(crate) const PRE_OUTPUT_SQLITE: &str = "m20261209_000013_gateway_sqlite_reasoning_provenance";

#[cfg(all(test, feature = "db-postgres"))]
pub(crate) const LEGACY_GATEWAY_SERVER: &str = "m20261118_000007_gateway_server";
pub(crate) const GATEWAY_SERVER: &str = "m20261124_000009_gateway_server_capacity";
pub(crate) const LEGACY_GATEWAY_POSTGRES: &str = "m20261124_000008_gateway_postgres";
const PRE_EXECUTIONS_POSTGRES: &str = "m20261124_000010_gateway_postgres_capacity";
const PRE_PROVENANCE_POSTGRES: &str = "m20261201_000012_gateway_postgres_executions";
pub(crate) const PRE_FILES_POSTGRES: &str = "m20261220_000016_gateway_postgres_execution_outputs";
pub(crate) const PRE_OUTPUT_POSTGRES: &str =
    "m20261209_000014_gateway_postgres_reasoning_provenance";

pub(crate) fn pre_executions_marker(backend: DatabaseBackend) -> Option<&'static str> {
    match backend {
        DatabaseBackend::Postgres => Some(PRE_EXECUTIONS_POSTGRES),
        _ => Some(PRE_EXECUTIONS_SQLITE),
    }
}

pub(crate) fn pre_output_marker(backend: DatabaseBackend) -> Option<&'static str> {
    match backend {
        DatabaseBackend::Postgres => Some(PRE_OUTPUT_POSTGRES),
        _ => Some(PRE_OUTPUT_SQLITE),
    }
}

pub(crate) fn pre_provenance_marker(backend: DatabaseBackend) -> Option<&'static str> {
    match backend {
        DatabaseBackend::Postgres => Some(PRE_PROVENANCE_POSTGRES),
        _ => Some(PRE_PROVENANCE_SQLITE),
    }
}

pub(crate) fn marker(backend: DatabaseBackend) -> &'static str {
    match backend {
        DatabaseBackend::Postgres => GATEWAY_POSTGRES,
        _ => GATEWAY_SQLITE,
    }
}

pub(crate) fn legacy_marker(backend: DatabaseBackend) -> &'static str {
    match backend {
        DatabaseBackend::Postgres => LEGACY_GATEWAY_POSTGRES,
        _ => LEGACY_GATEWAY_SQLITE,
    }
}

/// Published store formats, oldest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum State {
    Empty,
    Legacy,
    PreExecutions,
    /// Executions without the reasoning provenance index.
    PreProvenance,
    PreOutput,
    PreFiles,
    /// Managed files without stored conversations.
    PreConversations,
    Current,
}

impl State {
    /// Whether stores of this format were published before `table` existed.
    pub(crate) fn lacks(self, table: &str) -> bool {
        use super::migration;
        let last_without = match table {
            migration::capacity::TABLE => State::Legacy,
            migration::named_executions::TABLE => State::PreExecutions,
            migration::reasoning_provenance::TABLE => State::PreProvenance,
            migration::execution_outputs::TABLE => State::PreOutput,
            migration::conversation_turns::TABLE => State::PreConversations,
            _ if table.starts_with("managed_") => State::PreFiles,
            _ => return false,
        };
        self <= last_without
    }
}

/// Select the product schema before enabling WAL or acquiring write authority.
pub(crate) async fn inspect(db: &impl ConnectionTrait) -> Result<State> {
    let marker = marker(db.get_database_backend());
    let state = inspect_marker(db, marker).await?;
    if db.get_database_backend() == DatabaseBackend::Sqlite {
        validate_sqlite(db, state, true).await?;
    }
    Ok(state)
}

/// Recheck the archive's exact inventory marker inside the original read transaction.
pub(crate) async fn inspect_archive(db: &impl ConnectionTrait, marker: &str) -> Result<()> {
    ensure!(
        db.get_database_backend() == DatabaseBackend::Sqlite
            && matches!(
                marker,
                GATEWAY_SQLITE
                    | PRE_CONVERSATIONS_SQLITE
                    | PRE_FILES_SQLITE
                    | PRE_OUTPUT_SQLITE
                    | PRE_PROVENANCE_SQLITE
                    | PRE_EXECUTIONS_SQLITE
                    | LEGACY_GATEWAY_SQLITE
            ),
        "unsupported archive database role"
    );
    let state = inspect_marker(db, marker).await?;
    ensure!(state != State::Empty, "archive is empty");
    validate_sqlite(db, state, false).await
}

async fn validate_sqlite(db: &impl ConnectionTrait, state: State, serving: bool) -> Result<()> {
    match state {
        State::Empty => Ok(()),
        format => super::sqlite_schema::validate_format(db, serving, format).await,
    }
}

async fn inspect_marker(db: &impl ConnectionTrait, marker: &str) -> Result<State> {
    let backend = db.get_database_backend();
    if backend == DatabaseBackend::Sqlite {
        ensure!(
            db.query_one(Statement::from_string(
                backend,
                "SELECT 1 FROM temp.sqlite_schema WHERE lower(name)='seaql_migrations' LIMIT 1"
            ))
            .await?
            .is_none(),
            "temporary store format ledger is unsupported"
        );
    }
    let catalog = match backend {
        DatabaseBackend::Postgres => {
            "SELECT c.relname AS name,c.relkind::text AS type FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE n.nspname=current_schema() AND c.relkind IN ('r','p','v','m','f','S')"
        }
        _ => "SELECT name,type FROM main.sqlite_schema WHERE name NOT LIKE 'sqlite_%'",
    };
    if backend == DatabaseBackend::Postgres {
        let shared = db
            .query_one(Statement::from_string(
                backend,
                format!("SELECT 1 FROM ({catalog}) AS catalog WHERE starts_with(name, 'gateway_shared_') LIMIT 1"),
            ))
            .await?;
        ensure!(
            shared.is_none(),
            "database contains a retired shared gateway store; select a single-instance database"
        );
    }
    if db
        .query_one(Statement::from_string(
            backend,
            format!("SELECT 1 FROM ({catalog}) AS catalog LIMIT 1"),
        ))
        .await?
        .is_none()
    {
        return Ok(State::Empty);
    }
    // Format selection needs six fixed names, not the complete schema inventory.
    // Bound this working set for borrowed audit readers; full schema validation
    // remains with the baseline validators. The extra row detects duplicates.
    let objects = db
        .query_all(Statement::from_string(
            backend,
            format!("SELECT name,type FROM ({catalog}) AS catalog WHERE name IN ('seaql_migrations','tenancy_installation','tenancy_configurations','tenancy_resource_revisions','tenancy_execution_receipts','tenancy_dispatch_intents') ORDER BY name LIMIT 7"),
        ))
        .await?;
    ensure!(objects.len() <= 6, "duplicate store format catalog entries");
    let ledger = objects
        .iter()
        .find(|row| {
            row.try_get::<String>("", "name")
                .is_ok_and(|name| name == "seaql_migrations")
        })
        .context("nonempty store has no current format ledger; use a fresh database")?;
    let kind: String = ledger.try_get("", "type")?;
    ensure!(
        match backend {
            DatabaseBackend::Postgres => kind == "r",
            _ => kind == "table",
        },
        "store format ledger is not a table"
    );
    let sql = if backend == DatabaseBackend::Sqlite {
        "SELECT CASE WHEN typeof(version)='text' AND length(CAST(version AS BLOB))<=256 THEN version ELSE NULL END AS version, CASE WHEN typeof(applied_at)='integer' THEN applied_at ELSE NULL END AS applied_at FROM main.seaql_migrations LIMIT 2"
    } else {
        "SELECT version,applied_at FROM seaql_migrations LIMIT 2"
    };
    let rows = db.query_all(Statement::from_string(backend, sql)).await?;
    ensure!(
        rows.len() == 1,
        "incomplete or unsupported store format ledger"
    );
    let version: String = rows[0].try_get("", "version")?;
    let legacy = legacy_marker(backend);
    let previous = pre_executions_marker(backend);
    let pre_provenance = pre_provenance_marker(backend);
    if version != marker
        && version != legacy
        && Some(version.as_str()) != previous
        && Some(version.as_str()) != pre_provenance
        && Some(version.as_str()) != pre_output_marker(backend)
        && Some(version.as_str()) != pre_files_marker(backend)
        && version != pre_conversations_marker(backend)
    {
        if backend == DatabaseBackend::Sqlite {
            anyhow::bail!("unsupported database role or format; use a fresh gateway database");
        }
        anyhow::bail!(
            "unsupported server database role or format; retain the stopped database and its original binary for recovery, and initialize this gateway in a new empty database"
        );
    }
    let _: i64 = rows[0].try_get("", "applied_at")?;
    // Resource compiler/content authentication belongs to point reads and the
    // explicit integrity audit. Format selection never predicates over history.
    for required in [
        "tenancy_installation",
        "tenancy_configurations",
        "tenancy_resource_revisions",
        "tenancy_execution_receipts",
        "tenancy_dispatch_intents",
    ] {
        ensure!(
            objects.iter().any(|row| row
                .try_get::<String>("", "name")
                .is_ok_and(|name| name == required)),
            "partial current store schema"
        );
    }
    let headers = db
        .query_all(Statement::from_string(
            backend,
            "SELECT singleton,schema_version FROM tenancy_installation LIMIT 2",
        ))
        .await?;
    ensure!(headers.len() <= 1, "duplicate authority identity");
    if let Some(header) = headers.first() {
        ensure!(
            header.try_get::<i32>("", "singleton")? == 1
                && header.try_get::<i32>("", "schema_version")?
                    == crate::tenancy::AUTHORITY_SCHEMA_VERSION,
            "unsupported authority format"
        );
    }
    Ok(if version == legacy {
        State::Legacy
    } else if Some(version.as_str()) == previous {
        State::PreExecutions
    } else if Some(version.as_str()) == pre_provenance {
        State::PreProvenance
    } else if Some(version.as_str()) == pre_output_marker(backend) {
        State::PreOutput
    } else if Some(version.as_str()) == pre_files_marker(backend) {
        State::PreFiles
    } else if version == pre_conversations_marker(backend) {
        State::PreConversations
    } else {
        State::Current
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unmarked_and_foreign_stores_refuse_without_creating_a_ledger() -> Result<()> {
        let db = crate::db::connect("sqlite::memory:").await?;
        ensure!(inspect(&db).await? == State::Empty);
        db.execute_unprepared("CREATE TABLE foreign_rows (value TEXT NOT NULL); INSERT INTO foreign_rows VALUES ('keep')").await?;
        ensure!(inspect(&db).await.is_err());
        ensure!(
            db.query_one(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT value FROM foreign_rows WHERE value='keep'"
            ))
            .await?
            .is_some()
        );
        ensure!(
            !sea_orm_migration::SchemaManager::new(&db)
                .has_table("seaql_migrations")
                .await?
        );
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn refuses_development_gateway_with_principal_keyed_request_admission() -> Result<()> {
        let db = crate::db::connect("sqlite::memory:").await?;
        super::super::run_migrations(&db).await?;
        ensure!(inspect(&db).await? == State::Current);
        let old = "m20261118_000003_gateway_sqlite";
        let result = db
            .execute(Statement::from_sql_and_values(
                DatabaseBackend::Sqlite,
                "UPDATE seaql_migrations SET version = ? WHERE version = ?",
                [old.into(), GATEWAY_SQLITE.into()],
            ))
            .await?;
        ensure!(result.rows_affected() == 1);
        ensure!(inspect(&db).await.is_err());
        let row = db
            .query_one(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT version FROM seaql_migrations",
            ))
            .await?
            .context("missing version after rejection")?;
        ensure!(row.try_get::<String>("", "version")? == old);
        Ok(())
    }

    #[tokio::test]
    async fn partial_future_and_old_markers_never_select_a_dataset() -> Result<()> {
        for marker in [
            None,
            Some("unsupported-store-format"),
            Some("m20261118_000001_model_policy_store"),
            Some(GATEWAY_SQLITE),
            Some("m20261118_000004_bro_sqlite"),
            Some("m20990101_future"),
        ] {
            let db = crate::db::connect("sqlite::memory:").await?;
            db.execute_unprepared("CREATE TABLE seaql_migrations (version TEXT PRIMARY KEY, applied_at BIGINT NOT NULL)").await?;
            if let Some(marker) = marker {
                db.execute(Statement::from_sql_and_values(
                    DatabaseBackend::Sqlite,
                    "INSERT INTO seaql_migrations VALUES (?, 1)",
                    [marker.into()],
                ))
                .await?;
            }
            ensure!(inspect(&db).await.is_err());
            ensure!(
                !sea_orm_migration::SchemaManager::new(&db)
                    .has_table("tenancy_installation")
                    .await?
            );
            db.close().await?;
        }
        Ok(())
    }
}
