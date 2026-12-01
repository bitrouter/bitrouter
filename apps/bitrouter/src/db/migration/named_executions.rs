//! Add the named execution index under the existing owned migration transaction.
use sea_orm::{ConnectionTrait, DatabaseBackend, DbErr, Statement};

pub(crate) const TABLE: &str = "tenancy_named_executions";

pub(crate) async fn available(db: &impl ConnectionTrait) -> Result<bool, DbErr> {
    let backend = db.get_database_backend();
    let sql = match backend {
        DatabaseBackend::Sqlite => {
            "SELECT 1 FROM main.sqlite_schema WHERE name = 'tenancy_named_executions' AND type = 'table'"
        }
        DatabaseBackend::Postgres => {
            "SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = current_schema() AND c.relname = 'tenancy_named_executions' AND c.relkind = 'r'"
        }
        DatabaseBackend::MySql => return Ok(false),
    };
    Ok(db
        .query_one(Statement::from_string(backend, sql))
        .await?
        .is_some())
}

pub(crate) async fn install(db: &impl ConnectionTrait) -> Result<(), DbErr> {
    let backend = db.get_database_backend();
    if backend == DatabaseBackend::MySql || available(db).await? {
        return Ok(());
    }
    let prefix = format!("CREATE TABLE \"{TABLE}\" ");
    let statement = crate::db::current_schema::statements(backend)
        .map_err(|error| DbErr::Custom(error.to_string()))?
        .into_iter()
        .find(|statement| statement.starts_with(&prefix))
        .ok_or_else(|| DbErr::Custom("named execution schema unavailable".into()))?;
    db.execute_unprepared(&statement).await?;
    Ok(())
}

pub(super) async fn upgrade(db: &sea_orm::DatabaseTransaction) -> Result<(), DbErr> {
    use crate::db::store_format;
    use sea_orm::sea_query::{Alias, Expr, Query};

    let backend = db.get_database_backend();
    let old = store_format::pre_executions_marker(backend).ok_or_else(|| {
        DbErr::Custom("no named executions migration for database backend".into())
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
            "named executions migration marker conflict".into(),
        ));
    }
    Ok(())
}
