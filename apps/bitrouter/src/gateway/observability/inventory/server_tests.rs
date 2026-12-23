//! Real database locking and visibility checks. Each campaign uses fresh request IDs.
use super::*;
use anyhow::{Context, ensure};

use std::time::Duration;

async fn database(scheme: &str) -> Result<DatabaseConnection> {
    let source =
        std::env::var("BITROUTER_TEST_DATABASE_URL").context("dedicated test database required")?;
    let url = url::Url::parse(&source)?;
    ensure!(
        url.scheme() == scheme && !url.path().trim_matches('/').is_empty(),
        "expected dedicated {scheme} database"
    );
    let db = crate::db::connect(&source).await?;
    crate::db::run_migrations(&db).await?;
    Ok(db)
}

async fn cleanup(
    db: DatabaseConnection,
    store: &GatewayRecords,
    key: &str,
    result: Result<()>,
) -> Result<()> {
    let deleted = records::Entity::delete_by_id(store.id(INVENTORY_KIND, key)?)
        .exec(&db)
        .await;
    let closed = db.close().await;
    result?;
    deleted?;
    closed?;
    Ok(())
}

async fn parallel_admission(scheme: &str) -> Result<()> {
    let db = database(scheme).await?;
    let id = uuid::Uuid::new_v4().to_string();
    let first = GatewayInventory::new(db.clone());
    let second = GatewayInventory::new(db.clone());
    let store = first.service_store()?;
    let key = digest(&id)?;
    let result = tokio::time::timeout(Duration::from_secs(30), async {
        let (one, two) = tokio::join!(
            first.begin(&id, "first", &id),
            second.begin("other-authenticated-principal", "second", &id)
        );
        let winner = match (one?, two?) {
            (BeginResult::Tracked(row), BeginResult::Duplicate)
            | (BeginResult::Duplicate, BeginResult::Tracked(row)) => row,
            _ => anyhow::bail!("expected exactly one admitted attempt"),
        };
        let saved = GatewayInventory::new(db.clone())
            .request(&winner.route_scope_id, &id)
            .await?
            .context("no stored admission")?;
        ensure!(serde_json::to_vec(&saved)? == serde_json::to_vec(&winner)?);
        ensure!(matches!(
            second.begin(&id, "restart", &id).await?,
            BeginResult::Duplicate
        ));
        Ok(())
    })
    .await
    .context("parallel admission timed out")
    .and_then(|r| r);
    cleanup(db, &store, &key, result).await
}

#[cfg(feature = "db-postgres")]
#[tokio::test]
#[ignore = "requires a dedicated PostgreSQL BITROUTER_TEST_DATABASE_URL"]
async fn db_server_postgres_competing_gateway_controllers_share_one_durable_reservation()
-> Result<()> {
    parallel_admission("postgres").await
}
