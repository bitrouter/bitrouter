use std::sync::Arc;

use super::super::fake::FakeDriver;
use super::*;
use crate::config::server_tools::sandbox::SandboxSettings;
use crate::continuation::{ContinuationKey, ContinuationKeySource};

type TestResult = anyhow::Result<()>;

const T0: i64 = 1_800_000_000;
const MESSAGES_TTL: i64 = 3600;
const RESPONSES_TTL: i64 = 1200;

async fn database() -> anyhow::Result<DatabaseConnection> {
    let db = crate::db::connect("sqlite::memory:").await?;
    crate::db::run_migrations(&db).await?;
    Ok(db)
}

fn registry_over(
    db: DatabaseConnection,
    driver: Arc<FakeDriver>,
) -> anyhow::Result<Arc<ContainerRegistry>> {
    let keys = ContinuationKeySource::fixed(ContinuationKey::from_bytes([7; 32])?);
    let settings: SandboxSettings =
        serde_saphyr::from_str("driver: {kind: docker, image: unused}\nnetwork: none\n")?;
    Ok(Arc::new(ContainerRegistry::new(
        db, driver, "fake", keys, &settings,
    )))
}

async fn registry() -> anyhow::Result<(Arc<ContainerRegistry>, Arc<FakeDriver>)> {
    let driver = Arc::new(FakeDriver::default());
    Ok((registry_over(database().await?, driver.clone())?, driver))
}

async fn record(registry: &ContainerRegistry, id: &str) -> anyhow::Result<Option<entity::Model>> {
    Ok(entity::Entity::find_by_id(id.to_owned())
        .one(&registry.db)
        .await?)
}

async fn stored(registry: &ContainerRegistry, id: &str) -> anyhow::Result<entity::Model> {
    record(registry, id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("no record for {id}"))
}

fn alice() -> CallerContext {
    CallerContext::new("key-1", "alice")
}

fn bob() -> CallerContext {
    CallerContext::new("key-3", "bob")
}

fn not_found(result: Result<Lease, RegistryError>) -> bool {
    matches!(result, Err(RegistryError::NotFound))
}

#[tokio::test]
async fn a_created_container_is_recorded_running_for_its_owner_and_protocol() -> TestResult {
    let (registry, driver) = registry().await?;
    let messages = registry
        .create(&alice(), ClientProtocol::Messages, T0)
        .await?;
    let responses = registry
        .create(&alice(), ClientProtocol::Responses, T0)
        .await?;

    let suffix = |id: &str, prefix: &str| id.strip_prefix(prefix).map(str::to_owned);
    for (lease, prefix) in [(&messages, "container_br"), (&responses, "cntr_br")] {
        let random = suffix(lease.id(), prefix).unwrap_or_default();
        assert_eq!(random.len(), 32, "{}", lease.id());
        assert!(random.bytes().all(|byte| byte.is_ascii_hexdigit()));
    }
    let record = stored(&registry, messages.id()).await?;
    assert_eq!(record.owner.len(), 64);
    assert_eq!(
        (
            record.protocol.as_str(),
            record.driver.as_str(),
            record.handle.as_str()
        ),
        ("messages", "fake", "fake-0")
    );
    assert_eq!(record.state, "running");
    assert_eq!(
        (record.created_at, record.expires_at),
        (T0, T0 + MESSAGES_TTL)
    );
    assert_eq!(
        stored(&registry, responses.id()).await?.expires_at,
        T0 + RESPONSES_TTL
    );
    assert_eq!(driver.calls(), ["create fake-0", "create fake-1"]);
    messages.release(T0).await?;
    responses.release(T0).await?;
    Ok(())
}

#[tokio::test]
async fn only_the_owning_user_on_the_same_protocol_finds_a_container() -> TestResult {
    let (registry, _driver) = registry().await?;
    let lease = registry
        .create(&alice(), ClientProtocol::Messages, T0)
        .await?;
    let id = lease.id().to_owned();
    lease.release(T0 + 10).await?;

    assert!(not_found(
        registry
            .acquire(&id, &bob(), ClientProtocol::Messages, T0 + 20)
            .await
    ));
    assert!(not_found(
        registry
            .acquire(&id, &alice(), ClientProtocol::Responses, T0 + 20)
            .await
    ));
    let unknown = format!("container_br{}", "0".repeat(32));
    assert!(not_found(
        registry
            .acquire(&unknown, &alice(), ClientProtocol::Messages, T0 + 20)
            .await
    ));
    // Another key of the same user, as after a rotation, still owns it.
    let rotated = CallerContext::new("key-2", "alice");
    let lease = registry
        .acquire(&id, &rotated, ClientProtocol::Messages, T0 + 20)
        .await?;
    lease.release(T0 + 30).await?;
    Ok(())
}

#[tokio::test]
async fn the_last_release_suspends_and_restarts_the_idle_clock() -> TestResult {
    let (registry, driver) = registry().await?;
    let first = registry
        .create(&alice(), ClientProtocol::Messages, T0)
        .await?;
    let id = first.id().to_owned();
    let second = registry
        .acquire(&id, &alice(), ClientProtocol::Messages, T0 + 5)
        .await?;

    first.release(T0 + 10).await?;
    assert_eq!(stored(&registry, &id).await?.state, "running");
    second.release(T0 + 20).await?;
    let record = stored(&registry, &id).await?;
    assert_eq!(record.state, "suspended");
    assert_eq!(record.running_secs, 20);
    assert_eq!(
        (record.last_used_at, record.expires_at),
        (T0 + 20, T0 + 20 + MESSAGES_TTL)
    );

    let lease = registry
        .acquire(&id, &alice(), ClientProtocol::Messages, T0 + 50)
        .await?;
    let record = stored(&registry, &id).await?;
    assert_eq!(record.state, "running");
    assert_eq!(record.suspended_secs, 30);
    assert_eq!(
        driver.calls(),
        ["create fake-0", "suspend fake-0", "resume fake-0 Suspended"]
    );
    lease.release(T0 + 60).await?;
    Ok(())
}

#[tokio::test]
async fn a_failed_suspend_keeps_the_container_running_with_a_fresh_clock() -> TestResult {
    let (registry, driver) = registry().await?;
    driver.fail_suspend();
    let lease = registry
        .create(&alice(), ClientProtocol::Messages, T0)
        .await?;
    let id = lease.id().to_owned();
    lease.release(T0 + 10).await?;
    let record = stored(&registry, &id).await?;
    assert_eq!(record.state, "running");
    assert_eq!(record.running_secs, 10);
    assert_eq!(record.expires_at, T0 + 10 + MESSAGES_TTL);
    Ok(())
}

#[tokio::test]
async fn the_sweep_destroys_idle_containers_and_later_drops_their_records() -> TestResult {
    let (registry, driver) = registry().await?;
    let idle = registry
        .create(&alice(), ClientProtocol::Messages, T0)
        .await?;
    let idle_id = idle.id().to_owned();
    idle.release(T0).await?;
    let busy = registry
        .create(&alice(), ClientProtocol::Messages, T0)
        .await?;
    let busy_id = busy.id().to_owned();

    registry.sweep(T0 + MESSAGES_TTL - 1).await?;
    assert_eq!(stored(&registry, &idle_id).await?.state, "suspended");

    let expired = T0 + MESSAGES_TTL;
    registry.sweep(expired).await?;
    let record = stored(&registry, &idle_id).await?;
    assert_eq!(record.state, "destroyed");
    assert_eq!(record.suspended_secs, MESSAGES_TTL);
    assert_eq!(stored(&registry, &busy_id).await?.state, "running");
    assert!(driver.calls().contains(&"destroy fake-0".to_owned()));
    assert!(!driver.calls().contains(&"destroy fake-1".to_owned()));
    assert!(not_found(
        registry
            .acquire(&idle_id, &alice(), ClientProtocol::Messages, expired)
            .await
    ));

    registry
        .sweep(expired + TOMBSTONE_RETENTION_SECS - 1)
        .await?;
    assert!(record_exists(&registry, &idle_id).await?);
    busy.release(expired + TOMBSTONE_RETENTION_SECS - 1).await?;
    registry.sweep(expired + TOMBSTONE_RETENTION_SECS).await?;
    assert!(!record_exists(&registry, &idle_id).await?);
    Ok(())
}

async fn record_exists(registry: &ContainerRegistry, id: &str) -> anyhow::Result<bool> {
    Ok(record(registry, id).await?.is_some())
}

#[tokio::test]
async fn recovery_suspends_containers_a_previous_process_left_running() -> TestResult {
    let db = database().await?;
    let before = registry_over(db.clone(), Arc::new(FakeDriver::default()))?;
    let lease = before
        .create(&alice(), ClientProtocol::Messages, T0)
        .await?;
    let id = lease.id().to_owned();
    // The process ends without releasing.
    std::mem::forget(lease);

    let driver = Arc::new(FakeDriver::default());
    let after = registry_over(db, driver.clone())?;
    after.recover(T0 + 30).await?;
    let record = stored(&after, &id).await?;
    assert_eq!(record.state, "suspended");
    assert_eq!(record.running_secs, 30);
    assert_eq!(driver.calls(), ["suspend fake-0"]);
    Ok(())
}
