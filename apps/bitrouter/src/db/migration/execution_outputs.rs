//! Opt-in native output storage follows the named execution lifecycle.
use sea_orm::{ConnectionTrait, DatabaseBackend, DbErr};

pub(crate) const TABLE: &str = "tenancy_execution_outputs";

/// Create the table and its index from the current schema definition.
pub(crate) async fn install(db: &impl ConnectionTrait) -> Result<(), DbErr> {
    let backend = db.get_database_backend();
    if backend == DatabaseBackend::MySql {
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
        return Err(DbErr::Custom("execution output schema unavailable".into()));
    }
    for statement in statements {
        db.execute_unprepared(&statement).await?;
    }
    Ok(())
}

/// Move a store from the provenance format to the current one.
pub(super) async fn upgrade(db: &sea_orm::DatabaseTransaction) -> Result<(), DbErr> {
    use crate::db::store_format;
    use sea_orm::sea_query::{Alias, Expr, Query};

    let backend = db.get_database_backend();
    let old = store_format::pre_output_marker(backend).ok_or_else(|| {
        DbErr::Custom("no execution output migration for database backend".into())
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
            "execution output migration marker conflict".into(),
        ));
    }
    Ok(())
}
