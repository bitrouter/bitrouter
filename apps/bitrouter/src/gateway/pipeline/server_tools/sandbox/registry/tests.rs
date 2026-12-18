use std::sync::Arc;

use super::super::fake::{Commands, FakeDriver};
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
    // The driver created it under a handle the registry chose and recorded.
    let record = stored(&registry, &id).await?;
    assert_eq!(
        (record.handle, record.state.as_str()),
        (format!("bitrouter-{id}"), "running")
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
            record.handle.clone()
        ),
        ("messages", "fake", format!("bitrouter-{}", messages.id()))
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

/// Wait up to three seconds for the container `id` to be recorded in
/// `state`, as background work settles.
async fn settles_in(registry: &ContainerRegistry, id: &str, state: &str) -> anyhow::Result<bool> {
    for _ in 0..150 {
        if record(registry, id)
            .await?
            .is_some_and(|record| record.state == state)
        {
            return Ok(true);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(false)
}

/// A registry over a new database and fake driver, with `settings` added
/// to the minimal sandbox section.
async fn registry_with(
    settings: &str,
) -> anyhow::Result<(Arc<ContainerRegistry>, Arc<FakeDriver>)> {
    let keys = ContinuationKeySource::fixed(ContinuationKey::from_bytes([7; 32])?);
    let settings: SandboxSettings = serde_saphyr::from_str(&format!(
        "driver: {{kind: docker, image: unused}}\nnetwork: none\n{settings}"
    ))?;
    let driver = Arc::new(FakeDriver::default());
    let registry =
        ContainerRegistry::new(database().await?, driver.clone(), "fake", keys, &settings);
    Ok((Arc::new(registry), driver))
}

#[tokio::test]
async fn a_release_the_client_abandons_still_puts_its_container_to_rest() -> TestResult {
    let (registry, driver) = registry().await?;
    driver.slow_suspend(Duration::from_millis(100));
    let first = create(&registry, ClientProtocol::Messages).await?;
    let second = create(&registry, ClientProtocol::Messages).await?;
    let (first_id, second_id) = (first.id().to_owned(), second.id().to_owned());
    // The second release suspends its container while the first is
    // abandoned, waiting or suspending.
    let other = tokio::spawn(second.release(T0));
    tokio::time::sleep(Duration::from_millis(20)).await;
    let abandoned = tokio::time::timeout(Duration::from_millis(20), first.release(T0))
        .await
        .is_err();
    assert!(abandoned);
    other.await??;
    assert!(settles_in(&registry, &first_id, "suspended").await?);
    registry.sweep(T0 + MESSAGES_TTL).await?;
    for id in [&first_id, &second_id] {
        assert_eq!(stored(&registry, id).await?.state, "destroyed", "{id}");
    }
    Ok(())
}

#[tokio::test]
async fn a_wedged_container_holds_up_no_other_container() -> TestResult {
    let (registry, driver) = registry().await?;
    driver.wedge_suspend();
    // Its release now hangs in suspend, in the background.
    drop(create(&registry, ClientProtocol::Messages).await?);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let other = tokio::time::timeout(
        Duration::from_secs(2),
        registry.acquire_or_create(
            &ClientProtocol::Messages.mint_id(),
            &bob(),
            ClientProtocol::Messages,
            T0,
        ),
    )
    .await;
    assert!(matches!(other, Ok(Ok(_))), "another container was held up");
    Ok(())
}

#[tokio::test]
async fn a_driver_call_that_never_returns_times_out() -> TestResult {
    let (registry, driver) = registry().await?;
    let registry = Arc::new(
        Arc::into_inner(registry)
            .ok_or_else(|| anyhow::anyhow!("the registry is shared"))?
            .with_timeouts(Duration::from_secs(1), Duration::from_millis(200)),
    );
    driver.wedge_suspend();
    let lease = create(&registry, ClientProtocol::Messages).await?;
    let id = lease.id().to_owned();
    let released = tokio::time::timeout(Duration::from_secs(2), lease.release(T0 + 10)).await;
    assert!(matches!(released, Ok(Ok(()))), "{released:?}");
    // The suspend gave up, so the container was archived instead.
    assert_eq!(stored(&registry, &id).await?.state, "archived");
    assert_eq!(
        driver.calls(),
        ["create fake-0", "suspend fake-0", "archive fake-0"]
    );
    Ok(())
}

#[tokio::test]
async fn recovery_runs_in_the_background_and_the_reaper_stops_at_once() -> TestResult {
    let db = database().await?;
    let before = registry_over(db.clone(), Arc::new(FakeDriver::default()))?;
    let lease = create(&before, ClientProtocol::Messages).await?;
    // The process ends without releasing.
    std::mem::forget(lease);

    let driver = Arc::new(FakeDriver::default());
    driver.wedge_suspend();
    let after = registry_over(db, driver.clone())?;
    let reaper = after.spawn_reaper();
    // Recovery is wedged in the background, suspending the old container.
    for _ in 0..150 {
        if !driver.calls().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(driver.calls(), ["suspend fake-0"]);
    // Calls on other containers proceed meanwhile.
    let other = tokio::time::timeout(
        Duration::from_secs(2),
        after.acquire_or_create(
            &ClientProtocol::Messages.mint_id(),
            &bob(),
            ClientProtocol::Messages,
            T0,
        ),
    )
    .await;
    assert!(matches!(other, Ok(Ok(_))), "recovery held up a call");
    assert!(
        tokio::time::timeout(Duration::from_secs(2), reaper.stop())
            .await
            .is_ok(),
        "stopping waited for recovery"
    );
    Ok(())
}

#[tokio::test]
async fn a_container_a_previous_process_left_running_resumes_from_its_actual_state() -> TestResult {
    let db = database().await?;
    let before = registry_over(db.clone(), Arc::new(FakeDriver::default()))?;
    let lease = create(&before, ClientProtocol::Messages).await?;
    let id = lease.id().to_owned();
    std::mem::forget(lease);

    // It may have stopped since, for example in a host restart, so the
    // first call resumes it before using it.
    let driver = Arc::new(FakeDriver::default());
    let after = registry_over(db, driver.clone())?;
    let lease = after
        .acquire(&id, &alice(), ClientProtocol::Messages, T0 + 30)
        .await?;
    lease.release(T0 + 40).await?;
    assert_eq!(driver.calls(), ["resume fake-0 Archived", "suspend fake-0"]);
    assert_eq!(stored(&after, &id).await?.running_secs, 40);
    Ok(())
}

#[tokio::test]
async fn a_creation_the_client_abandons_is_recorded_first_and_finishes() -> TestResult {
    let (registry, driver) = registry().await?;
    driver.slow_create(Duration::from_millis(200));
    let id = ClientProtocol::Messages.mint_id();
    let abandoned = tokio::time::timeout(
        Duration::from_millis(20),
        registry.acquire_or_create(&id, &alice(), ClientProtocol::Messages, T0),
    )
    .await
    .is_err();
    assert!(abandoned);
    // The record names the container before the driver creates it.
    assert_eq!(
        stored(&registry, &id).await?.handle,
        format!("bitrouter-{id}")
    );
    // The creation finishes; its lease, which no call received, is
    // released.
    assert!(settles_in(&registry, &id, "suspended").await?);
    assert_eq!(driver.calls(), ["create fake-0", "suspend fake-0"]);
    Ok(())
}

#[tokio::test]
async fn a_failed_creation_removes_what_it_made_and_a_later_call_creates_it_again() -> TestResult {
    let (registry, driver) = registry().await?;
    driver.fail_next_create();
    let (id, alice) = (ClientProtocol::Messages.mint_id(), alice());
    let acquire = || registry.acquire_or_create(&id, &alice, ClientProtocol::Messages, T0);
    assert!(matches!(acquire().await, Err(RegistryError::Sandbox(_))));
    assert_eq!(driver.calls(), ["create fake-0", "destroy fake-0"]);
    assert!(record(&registry, &id).await?.is_none());

    acquire().await?.release(T0).await?;
    assert_eq!(stored(&registry, &id).await?.state, "suspended");
    assert_eq!(
        driver.calls(),
        [
            "create fake-0",
            "destroy fake-0",
            "create fake-0",
            "suspend fake-0"
        ]
    );
    Ok(())
}

fn limit(result: Result<Lease, RegistryError>, setting: &str) -> bool {
    matches!(result, Err(RegistryError::Limit(message)) if message.contains(setting))
}

/// Create a container for `caller` at `now` under a freshly minted id.
async fn create_at(
    registry: &Arc<ContainerRegistry>,
    caller: &CallerContext,
    now: i64,
) -> Result<Lease, RegistryError> {
    registry
        .acquire_or_create(
            &ClientProtocol::Messages.mint_id(),
            caller,
            ClientProtocol::Messages,
            now,
        )
        .await
}

/// The containers not destroyed.
async fn live(registry: &ContainerRegistry) -> anyhow::Result<Vec<entity::Model>> {
    Ok(entity::Entity::find()
        .filter(entity::Column::State.ne("destroyed"))
        .all(&registry.db)
        .await?)
}

#[tokio::test]
async fn a_user_whose_containers_are_all_in_use_gets_no_new_container() -> TestResult {
    let (registry, _driver) = registry().await?;
    let mut leases = Vec::new();
    for _ in 0..8 {
        leases.push(create(&registry, ClientProtocol::Messages).await?);
    }
    assert!(limit(
        create(&registry, ClientProtocol::Responses).await,
        "max_containers_per_user"
    ));
    // Existing containers still serve, and other users still get new ones.
    let id = leases[0].id().to_owned();
    registry
        .acquire(&id, &alice(), ClientProtocol::Messages, T0)
        .await?
        .release(T0)
        .await?;
    create_at(&registry, &bob(), T0).await?.release(T0).await?;
    // Once a call ends, its idle container makes room.
    let ended = leases.remove(3);
    let ended_id = ended.id().to_owned();
    ended.release(T0 + 1).await?;
    create(&registry, ClientProtocol::Messages)
        .await?
        .release(T0 + 2)
        .await?;
    assert_eq!(stored(&registry, &ended_id).await?.state, "destroyed");
    for lease in leases {
        lease.release(T0 + 3).await?;
    }
    Ok(())
}

/// At the per-user limit, the user's least recently used idle container is
/// destroyed to make room, as the reaper destroys an expired one; later
/// references to it find nothing, as for an expired container.
#[tokio::test]
async fn the_least_recently_used_idle_container_makes_room() -> TestResult {
    let (registry, driver) = registry().await?;
    let mut ids = Vec::new();
    for index in 0..8 {
        let lease = create_at(&registry, &alice(), T0 + index).await?;
        ids.push(lease.id().to_owned());
        lease.release(T0 + index).await?;
    }
    // The first container is used again, so the second is now the least
    // recently used.
    registry
        .acquire(&ids[0], &alice(), ClientProtocol::Messages, T0 + 20)
        .await?
        .release(T0 + 20)
        .await?;
    let new = create_at(&registry, &alice(), T0 + 30).await?;
    let evicted = stored(&registry, &ids[1]).await?;
    assert_eq!(evicted.state, "destroyed");
    assert_eq!(evicted.suspended_secs, 29);
    assert_eq!(
        driver
            .calls()
            .iter()
            .filter(|call| call.starts_with("destroy"))
            .collect::<Vec<_>>(),
        ["destroy fake-1"]
    );
    // It was destroyed once the new container existed.
    let calls = driver.calls();
    let at = |call: &str| calls.iter().position(|made| made == call);
    assert!(
        matches!(
            (at("create fake-8"), at("destroy fake-1")),
            (Some(created), Some(destroyed)) if created < destroyed
        ),
        "{calls:?}"
    );
    assert_eq!(live(&registry).await?.len(), 8);
    assert!(not_found(
        registry
            .acquire(&ids[1], &alice(), ClientProtocol::Messages, T0 + 40)
            .await
    ));
    assert!(not_found(
        registry
            .acquire_or_create(&ids[1], &alice(), ClientProtocol::Messages, T0 + 40)
            .await
    ));
    assert_eq!(
        registry
            .expiry(&ids[1], &alice(), ClientProtocol::Messages)
            .await?,
        None
    );
    new.release(T0 + 40).await?;
    // The others are untouched.
    for id in ids.iter().filter(|id| **id != ids[1]) {
        assert_eq!(stored(&registry, id).await?.state, "suspended", "{id}");
    }
    Ok(())
}

/// A container a call leases, or one whose lock an operation holds, is
/// never evicted; when no container is idle, the limit fails the call.
#[tokio::test]
async fn a_container_in_use_is_never_evicted() -> TestResult {
    let (registry, driver) = registry_with("max_containers_per_user: 2\n").await?;
    let held = create_at(&registry, &alice(), T0).await?;
    let idle = create_at(&registry, &alice(), T0 + 1).await?;
    let idle_id = idle.id().to_owned();
    idle.release(T0 + 1).await?;
    // The held container is the least recently used, but a call uses it.
    let second = create_at(&registry, &alice(), T0 + 2).await?;
    assert_eq!(stored(&registry, &idle_id).await?.state, "destroyed");
    assert_eq!(stored(&registry, held.id()).await?.state, "running");
    assert!(limit(
        create_at(&registry, &alice(), T0 + 3).await,
        "max_containers_per_user"
    ));
    // An operation in flight holds the lock of a container no call leases.
    let second_id = second.id().to_owned();
    second.release(T0 + 4).await?;
    let operation = registry
        .try_lock(&second_id)
        .ok_or_else(|| anyhow::anyhow!("the container is locked"))?;
    assert!(limit(
        create_at(&registry, &alice(), T0 + 5).await,
        "max_containers_per_user"
    ));
    drop(operation);
    create_at(&registry, &alice(), T0 + 6)
        .await?
        .release(T0 + 6)
        .await?;
    assert_eq!(stored(&registry, &second_id).await?.state, "destroyed");
    assert_eq!(stored(&registry, held.id()).await?.state, "running");
    assert_eq!(
        driver
            .calls()
            .iter()
            .filter(|call| call.starts_with("destroy"))
            .count(),
        2
    );
    held.release(T0 + 7).await?;
    Ok(())
}

#[tokio::test]
async fn the_gateway_limit_counts_every_user_and_evicts_anyones_idle_container() -> TestResult {
    let (registry, _driver) = registry_with("max_containers: 2\n").await?;
    let _first = create_at(&registry, &alice(), T0).await?;
    let second = create_at(&registry, &bob(), T0).await?;
    let carol = CallerContext::new("key-4", "carol");
    assert!(limit(
        create_at(&registry, &carol, T0).await,
        "max_containers"
    ));
    // Once bob's call ends, his idle container makes room for carol's.
    let second_id = second.id().to_owned();
    second.release(T0 + 1).await?;
    let third = create_at(&registry, &carol, T0 + 2).await?;
    assert_eq!(stored(&registry, &second_id).await?.state, "destroyed");
    assert!(not_found(
        registry
            .acquire(&second_id, &bob(), ClientProtocol::Messages, T0 + 3)
            .await
    ));
    assert_eq!(live(&registry).await?.len(), 2);
    third.release(T0 + 3).await?;
    Ok(())
}

/// Concurrent creations at the limit evict one idle container each, never
/// one in use, and stay within the limit.
#[tokio::test]
async fn concurrent_creations_evict_only_idle_containers() -> TestResult {
    let (registry, driver) = registry_with("max_containers_per_user: 3\n").await?;
    let mut idle = Vec::new();
    for index in 0..3 {
        let lease = create_at(&registry, &alice(), T0 + index).await?;
        idle.push(lease.id().to_owned());
        lease.release(T0 + index).await?;
    }
    let alice = alice();
    let creations = (0..5).map(|_| create_at(&registry, &alice, T0 + 10));
    let results = futures::future::join_all(creations).await;
    let created = results.iter().filter(|result| result.is_ok()).count();
    assert_eq!(created, 3);
    for id in &idle {
        assert_eq!(stored(&registry, id).await?.state, "destroyed", "{id}");
    }
    assert_eq!(live(&registry).await?.len(), 3);
    let destroys = driver
        .calls()
        .iter()
        .filter(|call| call.starts_with("destroy"))
        .count();
    assert_eq!(destroys, 3);
    for result in results {
        match result {
            Ok(lease) => lease.release(T0 + 20).await?,
            Err(error) => assert!(limit(Err(error), "max_containers_per_user")),
        }
    }
    Ok(())
}

/// When the container claimed to make room cannot be destroyed, the new
/// container still serves its call, and the claimed one stays expired for
/// the reaper.
#[tokio::test]
async fn an_eviction_that_cannot_destroy_leaves_the_reaper_a_due_container() -> TestResult {
    let (registry, driver) = registry_with("max_containers_per_user: 1\n").await?;
    let idle = create_at(&registry, &alice(), T0).await?;
    let idle_id = idle.id().to_owned();
    idle.release(T0).await?;
    driver.fail_next_destroy();
    let new = create_at(&registry, &alice(), T0 + 10).await?;
    assert_eq!(stored(&registry, new.id()).await?.state, "running");
    let claimed = stored(&registry, &idle_id).await?;
    assert_eq!(
        (claimed.state.as_str(), claimed.expires_at),
        ("suspended", T0 + 10)
    );
    registry.sweep(T0 + 10).await?;
    assert_eq!(stored(&registry, &idle_id).await?.state, "destroyed");
    new.release(T0 + 11).await?;
    Ok(())
}

/// The container claimed to make room is destroyed only once the new one
/// exists: when the creation fails, the claimed container stays as it was,
/// unexpired and usable, and the call that needed room fails.
#[tokio::test]
async fn a_failed_creation_leaves_the_container_claimed_to_make_room() -> TestResult {
    let (registry, driver) = registry_with("max_containers_per_user: 1\n").await?;
    let idle = create_at(&registry, &alice(), T0).await?;
    let idle_id = idle.id().to_owned();
    idle.release(T0).await?;
    driver.fail_next_create();
    let failed = create_at(&registry, &alice(), T0 + 10).await;
    assert!(matches!(failed, Err(RegistryError::Sandbox(_))));
    let kept = stored(&registry, &idle_id).await?;
    assert_eq!(
        (kept.state.as_str(), kept.expires_at),
        ("suspended", T0 + MESSAGES_TTL)
    );
    // The failed creation removed only what it made.
    assert_eq!(
        driver.calls(),
        [
            "create fake-0",
            "suspend fake-0",
            "create fake-1",
            "destroy fake-1"
        ]
    );
    registry
        .acquire(&idle_id, &alice(), ClientProtocol::Messages, T0 + 11)
        .await?
        .release(T0 + 11)
        .await?;
    // A creation that succeeds destroys it after the new one exists.
    create_at(&registry, &alice(), T0 + 20)
        .await?
        .release(T0 + 20)
        .await?;
    assert_eq!(stored(&registry, &idle_id).await?.state, "destroyed");
    let calls = driver.calls();
    assert_eq!(
        calls[calls.len() - 3..],
        ["create fake-2", "destroy fake-0", "suspend fake-2"]
    );
    Ok(())
}

/// A container whose request still runs, between two of its calls while
/// the model works, holds no lease but is in use: no creation evicts it,
/// even when it is the least recently used. When every container is held
/// or leased, the limit fails the call. Once the request ends, its
/// container is idle again.
#[tokio::test]
async fn a_container_its_request_holds_is_never_evicted() -> TestResult {
    let (registry, _driver) = registry_with("max_containers_per_user: 2\n").await?;
    let held = create_at(&registry, &alice(), T0).await?;
    let held_id = held.id().to_owned();
    let hold = registry.hold(&held_id, T0 + 1000);
    held.release(T0).await?;
    let idle = create_at(&registry, &alice(), T0 + 1).await?;
    let idle_id = idle.id().to_owned();
    idle.release(T0 + 1).await?;

    // The held container is the least recently used, but its request runs.
    let leased = create_at(&registry, &alice(), T0 + 2).await?;
    assert_eq!(stored(&registry, &idle_id).await?.state, "destroyed");
    assert_eq!(stored(&registry, &held_id).await?.state, "suspended");
    assert!(limit(
        create_at(&registry, &alice(), T0 + 3).await,
        "max_containers_per_user"
    ));
    // Its request goes on to its next call.
    registry
        .acquire(&held_id, &alice(), ClientProtocol::Messages, T0 + 4)
        .await?
        .release(T0 + 4)
        .await?;

    drop(hold);
    let next = create_at(&registry, &alice(), T0 + 5).await?;
    assert_eq!(stored(&registry, &held_id).await?.state, "destroyed");
    next.release(T0 + 5).await?;
    leased.release(T0 + 5).await?;
    Ok(())
}

/// A hold lapses at its latest time, so a hold that outlives its request
/// cannot keep a container forever; while another hold of the container
/// lasts, it stays in use.
#[tokio::test]
async fn a_hold_lapses_at_its_latest_time() -> TestResult {
    let (registry, _driver) = registry_with("max_containers_per_user: 1\n").await?;
    let first = create_at(&registry, &alice(), T0).await?;
    let id = first.id().to_owned();
    first.release(T0).await?;
    let (_short, long) = (registry.hold(&id, T0 + 10), registry.hold(&id, T0 + 20));
    assert!(limit(
        create_at(&registry, &alice(), T0 + 15).await,
        "max_containers_per_user"
    ));
    drop(long);
    assert!(limit(
        create_at(&registry, &alice(), T0 + 5).await,
        "max_containers_per_user"
    ));
    create_at(&registry, &alice(), T0 + 10)
        .await?
        .release(T0 + 10)
        .await?;
    assert_eq!(stored(&registry, &id).await?.state, "destroyed");
    Ok(())
}

/// After a restart with a lower limit, a creation evicts as many idle
/// containers as it takes to bring the count within the limit. When too
/// few are idle, it evicts those and the count does not grow.
#[tokio::test]
async fn a_count_over_a_lowered_limit_shrinks() -> TestResult {
    let db = database().await?;
    let roomy = registry_over(db.clone(), Arc::new(FakeDriver::default()))?;
    let mut ids = Vec::new();
    for index in 0..6 {
        let lease = create_at(&roomy, &alice(), T0 + index).await?;
        ids.push(lease.id().to_owned());
        lease.release(T0 + index).await?;
    }
    let keys = ContinuationKeySource::fixed(ContinuationKey::from_bytes([7; 32])?);
    let settings: SandboxSettings = serde_saphyr::from_str(
        "driver: {kind: docker, image: unused}\nnetwork: none\nmax_containers_per_user: 2\n",
    )?;
    let driver = Arc::new(FakeDriver::default());
    let lowered = Arc::new(ContainerRegistry::new(
        db,
        driver.clone(),
        "fake",
        keys,
        &settings,
    ));
    // Two of the six are in use: a lease and a request's hold.
    let leased = lowered
        .acquire(&ids[0], &alice(), ClientProtocol::Messages, T0 + 10)
        .await?;
    let hold = lowered.hold(&ids[1], T0 + 1000);

    // Six plus the new one need five to go, and four are idle.
    let new = create_at(&lowered, &alice(), T0 + 20).await?;
    let sorted_ids = |records: Vec<entity::Model>| {
        let mut ids: Vec<String> = records.into_iter().map(|record| record.id).collect();
        ids.sort();
        ids
    };
    let mut expected = vec![ids[0].clone(), ids[1].clone(), new.id().to_owned()];
    expected.sort();
    assert_eq!(sorted_ids(live(&lowered).await?), expected);
    // Once both end, the next creation brings the count within the limit.
    leased.release(T0 + 30).await?;
    drop(hold);
    new.release(T0 + 31).await?;
    let last = create_at(&lowered, &alice(), T0 + 40).await?;
    assert_eq!(live(&lowered).await?.len(), 2);
    assert_eq!(stored(&lowered, &ids[0]).await?.state, "destroyed");
    assert_eq!(stored(&lowered, &ids[1]).await?.state, "destroyed");
    last.release(T0 + 40).await?;
    Ok(())
}

#[tokio::test]
async fn concurrent_creations_stay_within_the_limit() -> TestResult {
    let (registry, driver) = registry_with("max_containers_per_user: 3\n").await?;
    let creations = (0..10).map(|_| create(&registry, ClientProtocol::Messages));
    let results = futures::future::join_all(creations).await;
    let created = results.iter().filter(|result| result.is_ok()).count();
    assert_eq!(created, 3);
    assert!(
        results
            .into_iter()
            .filter(|result| result.is_err())
            .all(|result| limit(result, "max_containers_per_user"))
    );
    let creates = driver.calls();
    assert_eq!(
        creates
            .iter()
            .filter(|call| call.starts_with("create"))
            .count(),
        3,
        "{creates:?}"
    );
    Ok(())
}

/// A registry over a fake driver whose commands finish at once.
async fn quick_registry() -> anyhow::Result<(Arc<ContainerRegistry>, Arc<FakeDriver>)> {
    let driver = Arc::new(FakeDriver::with_commands(Commands::Quick));
    Ok((registry_over(database().await?, driver.clone())?, driver))
}

fn command(command: &str) -> ExecRequest<'_> {
    ExecRequest {
        name: "call_1",
        command,
        cwd: "/",
        timeout: Duration::from_secs(5),
        deadline: later(tokio::time::Instant::now(), Duration::from_secs(10)),
        output_cap: 100,
    }
}

/// A container paused while its record says running, as when a suspend
/// succeeded but its record could not be updated, refuses the next command,
/// which never started: the container is resumed and the command runs once.
#[tokio::test]
async fn a_container_paused_behind_a_running_record_resumes_and_runs_the_command_once() -> TestResult
{
    let (registry, driver) = quick_registry().await?;
    let lease = create(&registry, ClientProtocol::Messages).await?;
    let id = lease.id().to_owned();
    driver.pause_behind_the_registry();
    let executed = lease.sandbox().exec(&command("echo once")).await?;
    assert_eq!(executed.outcome.status, ExecStatus::Exited(0));
    assert_eq!(driver.ran(), ["echo once"]);
    assert_eq!(driver.calls(), ["create fake-0", "resume fake-0 Suspended"]);
    assert_eq!(stored(&registry, &id).await?.state, "running");
    lease.release(T0 + 10).await?;
    assert_eq!(stored(&registry, &id).await?.state, "suspended");
    Ok(())
}

/// A refusal after the command started repeats only the refused script,
/// here the read of its outputs: the command itself never runs again.
#[tokio::test]
async fn a_refusal_after_a_command_started_never_runs_it_again() -> TestResult {
    let (registry, driver) = quick_registry().await?;
    let lease = create(&registry, ClientProtocol::Messages).await?;
    driver.pause_once_a_command_starts();
    let executed = lease.sandbox().exec(&command("echo once")).await?;
    assert_eq!(executed.outcome.status, ExecStatus::Exited(0));
    assert_eq!(driver.ran(), ["echo once"]);
    assert_eq!(driver.calls(), ["create fake-0", "resume fake-0 Suspended"]);
    lease.release(T0 + 10).await?;
    Ok(())
}

/// A failure that does not prove the script never started resumes nothing
/// and is not retried.
#[tokio::test]
async fn another_failure_resumes_nothing() -> TestResult {
    let (registry, driver) = registry().await?;
    let lease = create(&registry, ClientProtocol::Messages).await?;
    let failed = lease.sandbox().exec(&command("echo once")).await;
    assert!(
        matches!(&failed, Err(SandboxError::Unavailable(_))),
        "{failed:?}"
    );
    assert_eq!(driver.calls(), ["create fake-0"]);
    lease.release(T0 + 10).await?;
    Ok(())
}

/// A command whose container is resumed only after the command's stop time
/// does not start.
#[tokio::test]
async fn a_command_whose_container_resumes_after_its_stop_time_does_not_start() -> TestResult {
    let (registry, driver) = quick_registry().await?;
    let lease = create(&registry, ClientProtocol::Messages).await?;
    driver.pause_behind_the_registry();
    driver.slow_resume(Duration::from_millis(200));
    let request = ExecRequest {
        deadline: later(tokio::time::Instant::now(), Duration::from_millis(50)),
        ..command("echo late")
    };
    let failed = lease.sandbox().exec(&request).await;
    assert!(
        matches!(&failed, Err(SandboxError::Unavailable(message)) if message.contains("did not start")),
        "{failed:?}"
    );
    assert!(driver.ran().is_empty());
    lease.release(T0 + 10).await?;
    Ok(())
}

/// Code in the sandbox can print the refusal of a paused container after
/// running the command, as a replaced `sh` can. The driver reads the
/// container as running, so the refusal is not believed: nothing resumes
/// and the command does not run again; the call fails.
#[tokio::test]
async fn a_refusal_the_container_state_does_not_confirm_runs_nothing_again() -> TestResult {
    let (registry, driver) = quick_registry().await?;
    let lease = create(&registry, ClientProtocol::Messages).await?;
    driver.forge_a_refusal();
    let failed = lease.sandbox().exec(&command("echo once")).await;
    assert!(
        matches!(&failed, Err(SandboxError::Unavailable(message)) if message.contains("neither suspended nor stopped")),
        "{failed:?}"
    );
    assert_eq!(driver.ran(), ["echo once"]);
    assert_eq!(driver.calls(), ["create fake-0"]);
    lease.release(T0 + 10).await?;
    Ok(())
}

/// Commands refused at once by a container paused behind the registry's
/// back share one confirmed resume, and each runs once.
#[tokio::test]
async fn scripts_refused_at_once_share_one_resume() -> TestResult {
    let (registry, driver) = quick_registry().await?;
    let lease = create(&registry, ClientProtocol::Messages).await?;
    driver.pause_behind_the_registry();
    let requests: Vec<ExecRequest<'_>> = ["echo 1", "echo 2", "echo 3"]
        .into_iter()
        .map(command)
        .collect();
    let executed =
        futures::future::join_all(requests.iter().map(|request| lease.sandbox().exec(request)))
            .await;
    for executed in executed {
        assert_eq!(executed?.outcome.status, ExecStatus::Exited(0));
    }
    let mut ran = driver.ran();
    ran.sort();
    assert_eq!(ran, ["echo 1", "echo 2", "echo 3"]);
    assert_eq!(driver.calls(), ["create fake-0", "resume fake-0 Suspended"]);
    lease.release(T0 + 10).await?;
    Ok(())
}
