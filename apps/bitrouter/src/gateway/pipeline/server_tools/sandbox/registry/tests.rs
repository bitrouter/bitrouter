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

/// Create a container for alice at `T0` under a freshly minted id.
async fn create(
    registry: &Arc<ContainerRegistry>,
    protocol: ClientProtocol,
) -> Result<Lease, RegistryError> {
    registry
        .acquire_or_create(&protocol.mint_id(), &alice(), protocol, T0)
        .await
}

#[test]
fn minted_ids_carry_the_marker_and_128_random_bits() {
    for (protocol, prefix) in [
        (ClientProtocol::Responses, "cntr_br"),
        (ClientProtocol::Messages, "container_br"),
    ] {
        let id = protocol.mint_id();
        let random = id.strip_prefix(prefix).unwrap_or_default();
        assert_eq!(random.len(), 32, "{id}");
        assert!(random.bytes().all(|byte| byte.is_ascii_hexdigit()), "{id}");
        assert!(protocol.is_gateway_id(&id));
        assert_ne!(id, protocol.mint_id());
    }
    assert!(!ClientProtocol::Messages.is_gateway_id(&ClientProtocol::Responses.mint_id()));
}

#[tokio::test]
async fn a_minted_id_is_created_once_even_by_concurrent_calls() -> TestResult {
    let (registry, driver) = registry().await?;
    let (id, alice) = (ClientProtocol::Messages.mint_id(), alice());
    let acquire = || registry.acquire_or_create(&id, &alice, ClientProtocol::Messages, T0);
    let (first, second) = tokio::join!(acquire(), acquire());
    let (first, second) = (first?, second?);
    assert_eq!((first.id(), second.id()), (id.as_str(), id.as_str()));
    assert!(Arc::ptr_eq(first.sandbox(), second.sandbox()));
    assert_eq!(driver.calls(), ["create fake-0"]);
    let record = stored(&registry, &id).await?;
    assert_eq!(
        (record.handle.as_str(), record.state.as_str()),
        ("fake-0", "running")
    );

    // Both calls share one lease count: the second release suspends.
    first.release(T0 + 1).await?;
    assert_eq!(stored(&registry, &id).await?.state, "running");
    second.release(T0 + 2).await?;
    assert_eq!(stored(&registry, &id).await?.state, "suspended");

    // A later call of the request resumes the same container.
    let later = registry
        .acquire_or_create(&id, &alice, ClientProtocol::Messages, T0 + 3)
        .await?;
    later.release(T0 + 4).await?;
    assert_eq!(
        driver.calls(),
        [
            "create fake-0",
            "suspend fake-0",
            "resume fake-0 Suspended",
            "suspend fake-0"
        ]
    );
    Ok(())
}

#[tokio::test]
async fn a_minted_id_never_reaches_another_owner_or_protocol() -> TestResult {
    let (registry, driver) = registry().await?;
    let id = ClientProtocol::Messages.mint_id();
    registry
        .acquire_or_create(&id, &alice(), ClientProtocol::Messages, T0)
        .await?
        .release(T0)
        .await?;
    assert!(not_found(
        registry
            .acquire_or_create(&id, &bob(), ClientProtocol::Messages, T0)
            .await
    ));
    // The wrong protocol's shape is refused before any lookup.
    assert!(not_found(
        registry
            .acquire_or_create(&id, &alice(), ClientProtocol::Responses, T0)
            .await
    ));
    assert!(not_found(
        registry
            .acquire_or_create("cntr_abc", &alice(), ClientProtocol::Responses, T0)
            .await
    ));
    assert_eq!(driver.calls(), ["create fake-0", "suspend fake-0"]);
    Ok(())
}

#[tokio::test]
async fn a_client_reference_is_only_acquired() -> TestResult {
    let (registry, driver) = registry().await?;
    let unknown = ClientProtocol::Responses.mint_id();
    assert!(not_found(
        registry
            .acquire(&unknown, &alice(), ClientProtocol::Responses, T0)
            .await
    ));
    assert!(record(&registry, &unknown).await?.is_none());
    assert!(driver.calls().is_empty());
    Ok(())
}

#[tokio::test]
async fn a_created_container_is_recorded_running_for_its_owner_and_protocol() -> TestResult {
    let (registry, driver) = registry().await?;
    let messages = create(&registry, ClientProtocol::Messages).await?;
    let responses = create(&registry, ClientProtocol::Responses).await?;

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
    let lease = create(&registry, ClientProtocol::Messages).await?;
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
    let first = create(&registry, ClientProtocol::Messages).await?;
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
async fn a_container_that_cannot_be_suspended_is_archived_and_resumed_from_its_files() -> TestResult
{
    let (registry, driver) = registry().await?;
    driver.fail_suspend();
    let lease = create(&registry, ClientProtocol::Messages).await?;
    let id = lease.id().to_owned();
    lease.release(T0 + 10).await?;
    let record = stored(&registry, &id).await?;
    assert_eq!(record.state, "archived");
    assert_eq!(record.running_secs, 10);
    assert_eq!(record.expires_at, T0 + 10 + MESSAGES_TTL);

    let lease = registry
        .acquire(&id, &alice(), ClientProtocol::Messages, T0 + 40)
        .await?;
    let record = stored(&registry, &id).await?;
    assert_eq!(record.state, "running");
    assert_eq!(record.archived_secs, 30);
    assert_eq!(
        driver.calls(),
        [
            "create fake-0",
            "suspend fake-0",
            "archive fake-0",
            "resume fake-0 Archived"
        ]
    );
    lease.release(T0 + 50).await?;
    Ok(())
}

#[tokio::test]
async fn a_container_that_can_be_neither_suspended_nor_archived_keeps_running_with_a_fresh_clock()
-> TestResult {
    let (registry, driver) = registry().await?;
    driver.fail_suspend();
    driver.fail_archive();
    let lease = create(&registry, ClientProtocol::Messages).await?;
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
    let idle = create(&registry, ClientProtocol::Messages).await?;
    let idle_id = idle.id().to_owned();
    idle.release(T0).await?;
    let busy = create(&registry, ClientProtocol::Messages).await?;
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
    let lease = create(&before, ClientProtocol::Messages).await?;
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

#[tokio::test]
async fn recovery_archives_containers_it_cannot_suspend() -> TestResult {
    let db = database().await?;
    let before = registry_over(db.clone(), Arc::new(FakeDriver::default()))?;
    let lease = create(&before, ClientProtocol::Responses).await?;
    let id = lease.id().to_owned();
    std::mem::forget(lease);

    let driver = Arc::new(FakeDriver::default());
    driver.fail_suspend();
    let after = registry_over(db, driver.clone())?;
    after.recover(T0 + 30).await?;
    let record = stored(&after, &id).await?;
    assert_eq!(record.state, "archived");
    assert_eq!(record.running_secs, 30);
    assert_eq!(driver.calls(), ["suspend fake-0", "archive fake-0"]);
    Ok(())
}
