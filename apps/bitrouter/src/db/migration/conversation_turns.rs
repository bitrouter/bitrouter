//! Conversations that the gateway continues, added to stores with managed files.
use sea_orm::{ConnectionTrait, DatabaseTransaction, DbErr};

use crate::db::{current_schema, store_format};

pub(crate) const TABLE: &str = "conversation_turns";

/// Create the table and its indexes from the current schema definition.
pub(crate) async fn install(db: &impl ConnectionTrait) -> Result<(), DbErr> {
    let table = format!("CREATE TABLE \"{TABLE}\" ");
    let index = format!(" ON \"{TABLE}\" ");
    for statement in current_schema::statements(db.get_database_backend())
        .map_err(|error| DbErr::Custom(error.to_string()))?
        .into_iter()
        .filter(|statement| statement.starts_with(&table) || statement.contains(&index))
    {
        db.execute_unprepared(&statement).await?;
    }
    Ok(())
}

pub(super) async fn upgrade(db: &DatabaseTransaction) -> Result<(), DbErr> {
    use sea_orm::sea_query::{Alias, Expr, Query};

    let backend = db.get_database_backend();
    install(db).await?;
    let update = Query::update()
        .table(Alias::new("seaql_migrations"))
        .value(Alias::new("version"), store_format::marker(backend))
        .value(Alias::new("applied_at"), chrono::Utc::now().timestamp())
        .and_where(
            Expr::col(Alias::new("version")).eq(store_format::pre_conversations_marker(backend)),
        )
        .to_owned();
    if db.execute(backend.build(&update)).await?.rows_affected() != 1 {
        return Err(DbErr::Custom(
            "conversation migration marker conflict".into(),
        ));
    }
    Ok(())
}
