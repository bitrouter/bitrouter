//! File resources share the gateway's atomic schema publication.
use sea_orm::{ConnectionTrait, DatabaseBackend, DatabaseTransaction, DbErr};

pub(crate) async fn install(db: &impl ConnectionTrait) -> Result<(), DbErr> {
    if db.get_database_backend() == DatabaseBackend::MySql {
        return Ok(());
    }
    for statement in crate::db::current_schema::statements(db.get_database_backend())
        .map_err(|error| DbErr::Custom(error.to_string()))?
        .into_iter()
        .filter(|s| s.starts_with("CREATE TABLE \"managed_") || s.contains("ON \"managed_"))
    {
        db.execute_unprepared(&statement).await?;
    }
    Ok(())
}

pub(super) async fn upgrade(db: &DatabaseTransaction) -> Result<(), DbErr> {
    use sea_orm::sea_query::{Alias, Expr, Query};
    let backend = db.get_database_backend();
    let old = crate::db::store_format::pre_files_marker(backend)
        .ok_or_else(|| DbErr::Custom("Files requires SQLite or PostgreSQL".into()))?;
    install(db).await?;
    let update = Query::update()
        .table(Alias::new("seaql_migrations"))
        .value(
            Alias::new("version"),
            crate::db::store_format::marker(backend),
        )
        .value(Alias::new("applied_at"), chrono::Utc::now().timestamp())
        .and_where(Expr::col(Alias::new("version")).eq(old))
        .to_owned();
    if db.execute(backend.build(&update)).await?.rows_affected() != 1 {
        return Err(DbErr::Custom("Files migration marker conflict".into()));
    }
    Ok(())
}
