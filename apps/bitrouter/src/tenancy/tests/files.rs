//! Actual Files maintenance reduces a reserved batch under physical pressure.
use super::*;
use crate::files::{
    input::Resolver,
    store::{Store, Upload},
};
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use std::sync::Arc;

#[tokio::test]
async fn maintenance_reduces_batch_after_capacity_refusal_and_keeps_actor_live() -> Result<()> {
    let fixture = Fixture::new().await?;
    let store = Store::new(fixture.db.clone(), Default::default());
    for index in 0..4 {
        store
            .upload(
                "owner",
                Upload {
                    filename: "source.txt",
                    mime: "text/plain",
                    data: b"x",
                    expires: None,
                    key: Some(&format!("cleanup-{index}")),
                },
            )
            .await?;
    }
    fixture.db.execute_unprepared("UPDATE managed_files SET bytes=8388608,expires_at=1; UPDATE managed_file_usage SET bytes=33554432;").await?;
    fixture
        .service
        .configure_files(Arc::new(Resolver::new(store.clone())))?;
    let batch = store.maintenance_batch(Utc::now().timestamp()).await?;
    let free = crate::tenancy::storage::estimate(9 * 1024 * 1024)
        .map_err(|code| anyhow::anyhow!("{code:?}"))?;
    ensure!(
        crate::tenancy::storage::estimate(batch.encoded_bytes() as u64)
            .map_err(|code| anyhow::anyhow!("{code:?}"))?
            > free
    );
    fixture.service.admission.receipt_probe(free);
    fixture.service.file_maintain().await?;
    let row = fixture
        .db
        .query_one(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT count(*) AS count FROM managed_files WHERE deleted_at IS NOT NULL",
        ))
        .await?
        .context("cleaned file count")?;
    ensure!(row.try_get::<i64>("", "count")? == 1);
    // A second job proves ordinary capacity refusal did not fence the writer.
    fixture.service.file_maintain().await?;
    let row = fixture
        .db
        .query_one(Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT count(*) AS count FROM managed_files WHERE deleted_at IS NOT NULL",
        ))
        .await?
        .context("cleaned file count")?;
    ensure!(row.try_get::<i64>("", "count")? == 2);
    fixture.service.shutdown().await?;
    fixture.db.close().await?;
    Ok(())
}
