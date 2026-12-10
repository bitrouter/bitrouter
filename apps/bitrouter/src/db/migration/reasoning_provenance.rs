//! Add the reasoning provenance index under the existing owned migration transaction.
use sea_orm::{ConnectionTrait, DatabaseBackend, DbErr, Statement};

pub(crate) const TABLE: &str = "tenancy_reasoning_provenance";

pub(crate) async fn available(db: &impl ConnectionTrait) -> Result<bool, DbErr> {
    let backend = db.get_database_backend();
    let sql = match backend {
        DatabaseBackend::Sqlite => {
            "SELECT 1 FROM main.sqlite_schema WHERE name = 'tenancy_reasoning_provenance' AND type = 'table'"
        }
        DatabaseBackend::Postgres => {
            "SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = current_schema() AND c.relname = 'tenancy_reasoning_provenance' AND c.relkind = 'r'"
        }
        DatabaseBackend::MySql => return Ok(false),
    };
    Ok(db
        .query_one(Statement::from_string(backend, sql))
        .await?
        .is_some())
}

/// Create the table and its index from the current schema definition.
pub(crate) async fn install(db: &impl ConnectionTrait) -> Result<(), DbErr> {
    let backend = db.get_database_backend();
    if backend == DatabaseBackend::MySql || available(db).await? {
        return Ok(());
    }
    let table = format!("CREATE TABLE \"{TABLE}\" ");
    let index = format!("ON \"{TABLE}\" ");
    let statements = crate::db::current_schema::statements(backend)
        .map_err(|error| DbErr::Custom(error.to_string()))?
        .into_iter()
        .filter(|statement| {
            statement.starts_with(&table)
                || (statement.starts_with("CREATE INDEX ") && statement.contains(&index))
        })
        .collect::<Vec<_>>();
    if !statements
        .iter()
        .any(|statement| statement.starts_with(&table))
    {
        return Err(DbErr::Custom(
            "reasoning provenance schema unavailable".into(),
        ));
    }
    for statement in statements {
        db.execute_unprepared(&statement).await?;
    }
    Ok(())
}

/// Move a store from the Executions format to the current one.
pub(super) async fn upgrade(db: &sea_orm::DatabaseTransaction) -> Result<(), DbErr> {
    use crate::db::store_format;
    use sea_orm::sea_query::{Alias, Expr, Query};

    let backend = db.get_database_backend();
    let old = store_format::pre_provenance_marker(backend).ok_or_else(|| {
        DbErr::Custom("no reasoning provenance migration for database backend".into())
    })?;
    install(db).await?;
    let update = Query::update()
        .table(Alias::new("seaql_migrations"))
        .value(Alias::new("version"), store_format::marker(backend))
        .value(Alias::new("applied_at"), chrono::Utc::now().timestamp())
        .and_where(Expr::col(Alias::new("version")).eq(old))
        .to_owned();
    if db.execute(backend.build(&update)).await?.rows_affected() != 1 {
        return Err(DbErr::Custom(
            "reasoning provenance migration marker conflict".into(),
        ));
    }
    Ok(())
}
