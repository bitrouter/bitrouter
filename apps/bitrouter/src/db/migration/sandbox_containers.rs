//! Add the hosted sandbox container registry to a store of the previous format.
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseTransaction, DbErr, Statement};

pub(crate) const TABLE: &str = "sandbox_containers";

pub(crate) async fn available(db: &impl ConnectionTrait) -> Result<bool, DbErr> {
    let backend = db.get_database_backend();
    let sql = match backend {
        DatabaseBackend::Sqlite => {
            "SELECT 1 FROM main.sqlite_schema WHERE name = 'sandbox_containers' AND type = 'table'"
        }
        DatabaseBackend::Postgres => {
            "SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = current_schema() AND c.relname = 'sandbox_containers' AND c.relkind = 'r'"
        }
        DatabaseBackend::MySql => {
            "SELECT 1 FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = 'sandbox_containers' AND TABLE_TYPE = 'BASE TABLE'"
        }
    };
    Ok(db
        .query_one(Statement::from_string(backend, sql))
        .await?
        .is_some())
}

/// Create the table and its index from the current schema definition.
///
/// On MySQL this is one atomic CREATE TABLE that commits implicitly, so call
/// it there only outside the migration transaction.
pub(crate) async fn install(db: &impl ConnectionTrait) -> Result<(), DbErr> {
    if available(db).await? {
        return Ok(());
    }
    let statements = crate::db::current_schema::table_statements(db.get_database_backend(), TABLE)
        .map_err(|error| DbErr::Custom(format!("sandbox container schema: {error:#}")))?;
    for statement in statements {
        db.execute_unprepared(&statement).await?;
    }
    Ok(())
}

/// Create the table inside the migration transaction. MySQL DDL would commit
/// that transaction, so there the table must already be staged, and it is
/// adopted only while it is still empty.
pub(super) async fn install_in(tx: &DatabaseTransaction) -> Result<(), DbErr> {
    let backend = tx.get_database_backend();
    if backend != DatabaseBackend::MySql {
        return install(tx).await;
    }
    if !available(tx).await? {
        return Err(DbErr::Custom(
            "sandbox container table was not staged".into(),
        ));
    }
    if tx
        .query_one(Statement::from_string(
            backend,
            "SELECT 1 FROM sandbox_containers LIMIT 1",
        ))
        .await?
        .is_some()
    {
        return Err(DbErr::Custom(
            "staged sandbox container table is not empty".into(),
        ));
    }
    Ok(())
}

/// Move a store from the reasoning provenance format to the current one.
pub(super) async fn upgrade(tx: &DatabaseTransaction) -> Result<(), DbErr> {
    use crate::db::store_format;
    use sea_orm::sea_query::{Alias, Expr, Query};

    let backend = tx.get_database_backend();
    let old = store_format::pre_sandbox_marker(backend).ok_or_else(|| {
        DbErr::Custom("no sandbox container migration for database backend".into())
    })?;
    install_in(tx).await?;
    let update = Query::update()
        .table(Alias::new("seaql_migrations"))
        .value(Alias::new("version"), store_format::marker(backend))
        .value(Alias::new("applied_at"), chrono::Utc::now().timestamp())
        .and_where(Expr::col(Alias::new("version")).eq(old))
        .to_owned();
    if tx.execute(backend.build(&update)).await?.rows_affected() != 1 {
        return Err(DbErr::Custom(
            "sandbox container migration marker conflict".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::store_format::{self, State};
    use anyhow::{Context, Result, ensure};
    use sea_orm::DatabaseConnection;

    async fn version(db: &DatabaseConnection) -> Result<String> {
        Ok(db
            .query_one(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT version FROM seaql_migrations",
            ))
            .await?
            .context("format ledger")?
            .try_get("", "version")?)
    }

    async fn relabel(db: &DatabaseConnection, marker: &str) -> Result<()> {
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "UPDATE seaql_migrations SET version = ?",
            [marker.into()],
        ))
        .await?;
        Ok(())
    }

    async fn insert(
        db: &DatabaseConnection,
        id: &str,
        protocol: &str,
        state: &str,
        running: i64,
    ) -> Result<(), DbErr> {
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO sandbox_containers(id,owner,protocol,driver,handle,state,created_at,state_since,last_used_at,expires_at,running_secs) VALUES(?,?,?,'docker',?,?,1,1,1,1201,?)",
            [
                id.into(),
                "0".repeat(64).into(),
                protocol.into(),
                "f".repeat(64).into(),
                state.into(),
                running.into(),
            ],
        ))
        .await
        .map(drop)
    }

    #[tokio::test]
    async fn fresh_store_installs_the_registry_at_the_current_format() -> Result<()> {
        let db = crate::db::connect("sqlite::memory:").await?;
        crate::db::run_migrations(&db).await?;
        ensure!(store_format::inspect(&db).await? == State::Current);
        ensure!(version(&db).await? == store_format::GATEWAY_SQLITE);
        ensure!(available(&db).await?);
        ensure!(
            db.query_one(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT 1 FROM main.sqlite_schema WHERE type='index' AND name='idx_sandbox_containers_state_expires_at' AND tbl_name='sandbox_containers'",
            ))
            .await?
            .is_some()
        );
        insert(&db, "cntr_br0", "responses", "running", 0).await?;
        insert(&db, "container_br0", "messages", "destroyed", 7).await?;
        ensure!(insert(&db, "cntr_br1", "chat", "running", 0).await.is_err());
        ensure!(
            insert(&db, "cntr_br2", "responses", "paused", 0)
                .await
                .is_err()
        );
        ensure!(
            insert(&db, "cntr_br3", "responses", "running", -1)
                .await
                .is_err()
        );
        ensure!(
            insert(&db, "cntr_br0", "responses", "running", 0)
                .await
                .is_err()
        );
        let row = db
            .query_one(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT suspended_secs,archived_secs FROM sandbox_containers WHERE id='cntr_br0'",
            ))
            .await?
            .context("inserted container")?;
        ensure!(row.try_get::<i64>("", "suspended_secs")? == 0);
        ensure!(row.try_get::<i64>("", "archived_secs")? == 0);
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn pre_sandbox_store_upgrades_in_place_and_keeps_its_data() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let url = format!(
            "sqlite://{}?mode=rwc",
            directory.path().join("gateway.db").display()
        );
        let db = crate::db::connect(&url).await?;
        crate::db::run_migrations(&db).await?;
        db.execute_unprepared(&format!(
            "DROP TABLE {TABLE}; INSERT INTO users(id,created_at) VALUES ('kept','2026-12-16T00:00:00Z')"
        ))
        .await?;
        relabel(&db, store_format::PRE_SANDBOX_SQLITE).await?;
        ensure!(store_format::inspect(&db).await? == State::PreSandbox);
        db.close().await?;

        let db = crate::db::connect(&url).await?;
        crate::db::run_migrations(&db).await?;
        ensure!(store_format::inspect(&db).await? == State::Current);
        ensure!(version(&db).await? == store_format::GATEWAY_SQLITE);
        ensure!(available(&db).await?);
        insert(&db, "cntr_br0", "responses", "suspended", 3).await?;
        crate::db::run_migrations(&db).await?;
        ensure!(version(&db).await? == store_format::GATEWAY_SQLITE);
        ensure!(
            db.query_one(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT 1 FROM users WHERE id='kept'",
            ))
            .await?
            .is_some()
        );
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn older_formats_land_on_the_current_format_with_the_registry() -> Result<()> {
        for (marker, state, dropped) in [
            (
                store_format::PRE_OUTPUT_SQLITE,
                State::PreOutput,
                vec![super::super::execution_outputs::TABLE],
            ),
            (
                store_format::PRE_PROVENANCE_SQLITE,
                State::PreProvenance,
                vec![
                    super::super::execution_outputs::TABLE,
                    super::super::reasoning_provenance::TABLE,
                ],
            ),
            (
                store_format::PRE_EXECUTIONS_SQLITE,
                State::PreExecutions,
                vec![
                    super::super::execution_outputs::TABLE,
                    super::super::named_executions::TABLE,
                    super::super::reasoning_provenance::TABLE,
                ],
            ),
        ] {
            let db = crate::db::connect("sqlite::memory:").await?;
            crate::db::run_migrations(&db).await?;
            for table in dropped.into_iter().chain([TABLE]) {
                db.execute_unprepared(&format!("DROP TABLE {table}"))
                    .await?;
            }
            relabel(&db, marker).await?;
            ensure!(store_format::inspect(&db).await? == state);
            crate::db::run_migrations(&db).await?;
            ensure!(store_format::inspect(&db).await? == State::Current);
            ensure!(version(&db).await? == store_format::GATEWAY_SQLITE);
            ensure!(available(&db).await?);
            db.close().await?;
        }

        let db = crate::db::connect("sqlite::memory:").await?;
        for statement in crate::db::current_schema::legacy_statements(DatabaseBackend::Sqlite)? {
            db.execute_unprepared(&statement).await?;
        }
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "INSERT INTO seaql_migrations(version,applied_at) VALUES (?,1)",
            [store_format::LEGACY_GATEWAY_SQLITE.into()],
        ))
        .await?;
        ensure!(store_format::inspect(&db).await? == State::Legacy);
        ensure!(!available(&db).await?);
        crate::db::run_migrations(&db).await?;
        ensure!(store_format::inspect(&db).await? == State::Current);
        ensure!(version(&db).await? == store_format::GATEWAY_SQLITE);
        ensure!(available(&db).await?);
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn marker_and_registry_must_agree() -> Result<()> {
        // The current marker without the registry is a partial store.
        let db = crate::db::connect("sqlite::memory:").await?;
        crate::db::run_migrations(&db).await?;
        db.execute_unprepared(&format!("DROP TABLE {TABLE}"))
            .await?;
        ensure!(store_format::inspect(&db).await.is_err());
        ensure!(crate::db::run_migrations(&db).await.is_err());
        ensure!(version(&db).await? == store_format::GATEWAY_SQLITE);
        db.close().await?;

        // SQLite DDL is transactional, so the previous marker never holds it.
        let db = crate::db::connect("sqlite::memory:").await?;
        crate::db::run_migrations(&db).await?;
        relabel(&db, store_format::PRE_SANDBOX_SQLITE).await?;
        ensure!(store_format::inspect(&db).await.is_err());
        ensure!(crate::db::run_migrations(&db).await.is_err());
        ensure!(version(&db).await? == store_format::PRE_SANDBOX_SQLITE);
        db.close().await?;
        Ok(())
    }
}
