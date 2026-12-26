//! Real isolated PostgreSQL baseline and refusal campaigns; no old binary.
use super::super::server_fixture::OwnedServer;
use super::*;
use anyhow::{Context, Result, ensure};
use sea_orm::DatabaseConnection;

#[cfg(feature = "db-postgres")]
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL CREATEDB; no fallback"]
async fn postgres_current_baseline_catalog_and_refusal() -> Result<()> {
    campaign(DatabaseBackend::Postgres).await
}

#[cfg(feature = "db-postgres")]
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL CREATEDB; no fallback"]
async fn postgres_pre_sandbox_store_upgrades_but_never_adopts_a_registry() -> Result<()> {
    pre_sandbox_upgrade(DatabaseBackend::Postgres).await
}

async fn relabel(db: &DatabaseConnection, marker: &str) -> Result<()> {
    let update = sea_orm::sea_query::Query::update()
        .table(sea_orm::sea_query::Alias::new("seaql_migrations"))
        .value(sea_orm::sea_query::Alias::new("version"), marker)
        .to_owned();
    db.execute(db.get_database_backend().build(&update)).await?;
    Ok(())
}

async fn pre_sandbox_upgrade(backend: DatabaseBackend) -> Result<()> {
    let old = store_format::pre_sandbox_marker(backend).context("pre-sandbox marker")?;
    let fixture = OwnedServer::new(backend, "BITROUTER_TEST_MIGRATION_DATABASE_URL").await?;
    let checked = async {
        let db = &fixture.database;
        let retained = || async {
            db.query_one(Statement::from_string(
                backend,
                "SELECT id FROM users WHERE id='retained-user'",
            ))
            .await
            .map(|row| row.is_some())
        };
        super::super::Migrator::up(db, None).await?;
        db.execute_unprepared(
            "INSERT INTO users(id,created_at) VALUES ('retained-user','2026-12-16T00:00:00Z')",
        )
        .await?;
        db.execute_unprepared("DROP TABLE sandbox_containers")
            .await?;
        relabel(db, old).await?;
        ensure!(store_format::inspect(db).await? == State::PreSandbox);
        crate::db::current_schema::validate_pre_sandbox(db).await?;
        ensure!(crate::db::current_schema::validate(db).await.is_err());
        crate::db::connect(&fixture.url).await?.close().await?;
        super::super::Migrator::up(db, None).await?;
        ensure!(store_format::inspect(db).await? == State::Current);
        crate::db::current_schema::validate(db).await?;
        ensure!(super::super::sandbox_containers::available(db).await?);
        let ledger = super::super::Migrator::get_migration_models(db).await?;
        ensure!(ledger.len() == 1 && ledger[0].version == store_format::marker(backend));
        super::super::Migrator::up(db, None).await?;
        ensure!(super::super::Migrator::get_migration_models(db).await? == ledger);
        ensure!(retained().await?);

        // The current registry reappears under the previous marker.
        relabel(db, old).await?;
        // PostgreSQL creates the table in the marker transaction, so the
        // previous marker never legitimately holds it.
        ensure!(
            crate::db::current_schema::validate_pre_sandbox(db)
                .await
                .is_err()
        );
        ensure!(super::super::Migrator::up(db, None).await.is_err());
        ensure!(crate::db::connect(&fixture.url).await.is_err());
        ensure!(store_format::inspect(db).await? == State::PreSandbox);
        ensure!(retained().await?);
        Ok(())
    }
    .await;
    fixture.finish(checked).await
}

async fn campaign(backend: DatabaseBackend) -> Result<()> {
    let fixture = OwnedServer::new(backend, "BITROUTER_TEST_MIGRATION_DATABASE_URL").await?;
    let checked = async {
        let db = &fixture.database;
        ensure!(store_format::inspect(db).await? == State::Empty);
        super::super::Migrator::up(db, None).await?;
        // This compares the real backend catalog with the frozen, independently
        // reviewed schema profile, including keys, collation and constraints.
        crate::db::current_schema::validate(db).await?;
        for table in [
            "acp_capture_connections",
            "acp_canonical_sessions",
            "bro_runtime_ownership",
            "bro_execution_records",
        ] {
            ensure!(
                !SchemaManager::new(db).has_table(table).await?,
                "unexpected table {table}"
            );
        }
        let ledger = super::super::Migrator::get_migration_models(db).await?;
        ensure!(ledger.len() == 1 && ledger[0].version == store_format::marker(backend));
        db.execute_unprepared(
            "INSERT INTO users(id,created_at) VALUES ('retained-user','2026-11-18T00:00:00Z')",
        )
        .await?;
        for _ in 0..2 {
            super::super::Migrator::up(db, None).await?;
            ensure!(super::super::Migrator::get_migration_models(db).await? == ledger);
            ensure!(
                db.query_one(Statement::from_string(
                    backend,
                    "SELECT id FROM users WHERE id='retained-user'"
                ))
                .await?
                .is_some()
            );
        }

        let drop_index = "DROP INDEX idx_requests_user_created";
        db.execute_unprepared(drop_index).await?;
        ensure!(
            super::super::Migrator::up(db, None).await.is_err(),
            "missing current index was adopted"
        );
        ensure!(super::super::Migrator::get_migration_models(db).await? == ledger);
        ensure!(
            db.query_one(Statement::from_string(
                backend,
                "SELECT id FROM users WHERE id='retained-user'"
            ))
            .await?
            .is_some()
        );
        Ok(())
    }
    .await;
    fixture.finish(checked).await?;

    let fixture = OwnedServer::new(backend, "BITROUTER_TEST_MIGRATION_DATABASE_URL").await?;
    let checked = async {
        let db = &fixture.database;
        super::super::Migrator::install(db).await?;
        db.execute_unprepared(
            "INSERT INTO seaql_migrations VALUES ('unsupported-store-format',1)",
        ).await?;
        db.execute_unprepared("CREATE TABLE unrelated_records (id VARCHAR(64) PRIMARY KEY)")
            .await?;
        db.execute_unprepared("INSERT INTO unrelated_records(id) VALUES ('existing-record')")
            .await?;
        let before = super::super::Migrator::get_migration_models(db).await?;
        let catalog = "SELECT table_name FROM information_schema.tables WHERE table_schema=current_schema() ORDER BY table_name";
        let tables = || async {
            db.query_all(Statement::from_string(backend, catalog)).await?.into_iter().map(|row| row.try_get::<String>("","table_name")).collect::<Result<Vec<_>, DbErr>>()
        };
        let original_tables = tables().await?;
        for _ in 0..2 {
            let error = crate::db::connect(&fixture.url).await.err().context("foreign store connected")?;
            ensure!(error.to_string().contains("new empty database"), "{error}");
            let error = crate::db::run_migrations(db).await.err().context("foreign store accepted")?;
            ensure!(tables().await? == original_tables);
            ensure!(error.to_string().contains("new empty database"), "{error}");
            ensure!(super::super::Migrator::get_migration_models(db).await?==before);
            ensure!(db.query_one(Statement::from_string(backend,"SELECT id FROM unrelated_records WHERE id='existing-record'")).await?.is_some());
        }
        Ok(())
    }.await;
    fixture.finish(checked).await?;

    if backend == DatabaseBackend::Postgres {
        postgres_unvalidated_not_null_refusal().await?;
    }

    let mut corruptions = vec![
        "ALTER TABLE tenancy_execution_receipts ALTER COLUMN receipt_format SET DEFAULT 2".to_owned(),
        "ALTER TABLE tenancy_execution_receipts DROP COLUMN receipt_format".to_owned(),
        "ALTER TABLE tenancy_dispatch_intents DROP COLUMN intent_json".to_owned(),
        "CREATE UNIQUE INDEX unexpected_usage_identity ON tenancy_usage_evidence (installation_id,tenant_id,execution_id)".to_owned(),
        "ALTER TABLE tenancy_dispatch_intents ADD CONSTRAINT unexpected_byte_check CHECK (byte_count >= 0)".to_owned(),
    ];
    match backend {
        DatabaseBackend::Postgres => corruptions.extend([
            "ALTER TABLE tenancy_dispatch_intents DROP CONSTRAINT tenancy_dispatch_intents_pkey".to_owned(),
            "ALTER TABLE tenancy_dispatch_intents ALTER COLUMN tenant_id TYPE varchar(128) COLLATE \"default\"".to_owned(),
            "ALTER TABLE tenancy_dispatch_intents ENABLE ROW LEVEL SECURITY".to_owned(),
            "CREATE FUNCTION unexpected_intent_trigger() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN RETURN NEW; END$$; CREATE TRIGGER unexpected_intent_trigger BEFORE INSERT ON tenancy_dispatch_intents FOR EACH ROW EXECUTE FUNCTION unexpected_intent_trigger()".to_owned(),
        ]),
        _ => anyhow::bail!("server campaign backend"),
    }
    for corruption in corruptions {
        let fixture = OwnedServer::new(backend, "BITROUTER_TEST_MIGRATION_DATABASE_URL").await?;
        let checked = async {
            let db = &fixture.database;
            super::super::Migrator::up(db, None).await?;
            let ledger = super::super::Migrator::get_migration_models(db).await?;
            db.execute_unprepared(&corruption)
                .await
                .with_context(|| format!("applying catalog fixture: {corruption}"))?;
            ensure!(
                super::super::Migrator::up(db, None).await.is_err(),
                "current catalog accepted {corruption}"
            );
            ensure!(super::super::Migrator::get_migration_models(db).await? == ledger);
            Ok(())
        }
        .await;
        fixture.finish(checked).await?;
    }

    for marker in [
        None,
        Some("unsupported-store-format"),
        Some("m20990101_future"),
    ] {
        let fixture = OwnedServer::new(backend, "BITROUTER_TEST_MIGRATION_DATABASE_URL").await?;
        let checked = async {
            let db = &fixture.database;
            db.execute_unprepared("CREATE TABLE preserved(value VARCHAR(128) NOT NULL)").await?;
            db.execute_unprepared("INSERT INTO preserved VALUES ('unchanged')").await?;
            if let Some(marker) = marker {
                db.execute_unprepared("CREATE TABLE seaql_migrations(version VARCHAR(255) PRIMARY KEY,applied_at BIGINT NOT NULL)").await?;
                db.execute(Statement::from_sql_and_values(backend,
                    match backend {DatabaseBackend::Postgres=>"INSERT INTO seaql_migrations VALUES ($1,1)",_=>"INSERT INTO seaql_migrations VALUES (?,1)"},[marker.into()])).await?;
            }
            ensure!(super::super::Migrator::up(db,None).await.is_err());
            ensure!(!SchemaManager::new(db).has_table("tenancy_installation").await?);
            ensure!(SchemaManager::new(db).has_table("seaql_migrations").await?==marker.is_some());
            ensure!(db.query_one(Statement::from_string(backend,
                "SELECT value FROM preserved WHERE value='unchanged'")).await?.is_some());
            Ok(())
        }.await;
        fixture.finish(checked).await?;
    }
    Ok(())
}

async fn postgres_unvalidated_not_null_refusal() -> Result<()> {
    let fixture = OwnedServer::new(
        DatabaseBackend::Postgres,
        "BITROUTER_TEST_MIGRATION_DATABASE_URL",
    )
    .await?;
    let checked = async {
        let db = &fixture.database;
        let version = db
            .query_one(Statement::from_string(
                DatabaseBackend::Postgres,
                "SELECT current_setting('server_version_num')::integer AS version",
            ))
            .await?
            .context("PostgreSQL version")?
            .try_get::<i32>("", "version")?;
        if version < 180_000 {
            return Ok(());
        }
        super::super::Migrator::up(db, None).await?;
        db.execute(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "INSERT INTO tenancy_installation(singleton,installation_id,schema_version,authority_revision,operation_ids,safety_operation_ids,saturated,created_at) VALUES(1,'not-null-owner',$1,7,0,0,false,'2026-11-18T00:00:00Z')",
            [crate::tenancy::AUTHORITY_SCHEMA_VERSION.into()],
        )).await?;
        // PG18 retains attnotnull=true even while existing NULL rows have not
        // been validated. A column-flag-only validator would accept this shape.
        db.execute_unprepared(
            "ALTER TABLE users ALTER COLUMN created_at DROP NOT NULL;
             INSERT INTO users(id,created_at) VALUES ('unvalidated-user',NULL);
             ALTER TABLE users ADD CONSTRAINT fixture_created_at_not_null NOT NULL created_at NOT VALID",
        ).await?;
        let state = db.query_one(Statement::from_string(DatabaseBackend::Postgres,
            "SELECT a.attnotnull,k.convalidated FROM pg_attribute a JOIN pg_class t ON t.oid=a.attrelid JOIN pg_namespace n ON n.oid=t.relnamespace JOIN pg_constraint k ON k.conrelid=t.oid AND a.attnum=ANY(k.conkey) WHERE n.nspname=current_schema() AND t.relname='users' AND a.attname='created_at' AND k.contype='n'"
        )).await?.context("not-null constraint")?;
        ensure!(state.try_get::<bool>("", "attnotnull")?);
        ensure!(!state.try_get::<bool>("", "convalidated")?);
        let ledger = super::super::Migrator::get_migration_models(db).await?;
        let authority = postgres_authority_snapshot(db).await?;
        let error = super::super::Migrator::up(db, None)
            .await
            .err()
            .context("unvalidated not-null constraint selected a current dataset")?;
        ensure!(error.to_string().contains("unsupported table storage or mutation hooks: users"));
        ensure!(super::super::Migrator::get_migration_models(db).await? == ledger);
        ensure!(postgres_authority_snapshot(db).await? == authority);
        let row = db.query_one(Statement::from_string(DatabaseBackend::Postgres,
            "SELECT created_at FROM users WHERE id='unvalidated-user'"
        )).await?.context("retained NULL row disappeared")?;
        ensure!(row.try_get::<Option<String>>("", "created_at")?.is_none());
        // A repaired and validated not-null constraint remains supported.
        db.execute_unprepared(
            "DELETE FROM users WHERE id='unvalidated-user';
             ALTER TABLE users VALIDATE CONSTRAINT fixture_created_at_not_null",
        ).await?;
        super::super::Migrator::up(db, None).await?;
        ensure!(super::super::Migrator::get_migration_models(db).await? == ledger);
        ensure!(postgres_authority_snapshot(db).await? == authority);
        Ok(())
    }.await;
    fixture.finish(checked).await
}

async fn postgres_authority_snapshot(db: &DatabaseConnection) -> Result<String> {
    db.query_one(Statement::from_string(
        DatabaseBackend::Postgres,
        "SELECT row_to_json(i)::text AS authority FROM tenancy_installation i",
    ))
    .await?
    .context("authority snapshot")?
    .try_get("", "authority")
    .map_err(Into::into)
}

/// Earlier gateways could inherit case/accent folding or PAD SPACE semantics.
/// Refusal must preserve the real settlement and the already-issued marker.

#[cfg(feature = "db-postgres")]
#[tokio::test]
#[ignore = "requires dedicated PostgreSQL CREATEDB; no fallback"]
async fn postgres_previous_server_format_is_refused_without_writes() -> Result<()> {
    for marker in [
        store_format::LEGACY_GATEWAY_SERVER,
        store_format::GATEWAY_SERVER,
    ] {
        let fixture = OwnedServer::new(
            DatabaseBackend::Postgres,
            "BITROUTER_TEST_MIGRATION_DATABASE_URL",
        )
        .await?;
        let result = async {
            let db = &fixture.database;
            for statement in crate::db::current_schema::generic_postgres_statements(marker == store_format::GATEWAY_SERVER)? {
                db.execute_unprepared(&statement).await?;
            }
            db.execute(Statement::from_sql_and_values(DatabaseBackend::Postgres,
                "INSERT INTO seaql_migrations(version,applied_at) VALUES($1,$2)",
                [marker.into(), 1_i64.into()])).await?;
            db.execute_unprepared("INSERT INTO users(id,created_at) VALUES('preserved-user','2026-11-18T00:00:00Z')").await?;
            let before = db.query_all(Statement::from_string(DatabaseBackend::Postgres, "SELECT table_name FROM information_schema.tables WHERE table_schema='public' ORDER BY table_name")).await?;
            ensure!(super::super::Migrator::up(db, None).await.is_err());
            ensure!(crate::db::connect_owned_tenancy(&fixture.url).await.is_err());
            ensure!(crate::db::connect(&fixture.url).await.is_err());
            let after = db.query_all(Statement::from_string(DatabaseBackend::Postgres, "SELECT table_name FROM information_schema.tables WHERE table_schema='public' ORDER BY table_name")).await?;
            ensure!(before.len() == after.len());
            for (before, after) in before.iter().zip(after) {
                ensure!(before.try_get::<String>("", "table_name")? == after.try_get::<String>("", "table_name")?);
            }
            let row = db.query_one(Statement::from_string(DatabaseBackend::Postgres, "SELECT version FROM seaql_migrations")).await?.context("retained old ledger")?;
            ensure!(row.try_get::<String>("", "version")? == marker);
            ensure!(db.query_one(Statement::from_string(DatabaseBackend::Postgres, "SELECT id FROM users WHERE id='preserved-user'")).await?.is_some());
            Ok(())
        }.await;
        fixture.finish(result).await?;
    }
    Ok(())
}
