//! The container registry: durable container records and the live sandboxes
//! behind them.
//!
//! A container belongs to one owner, the HMAC of the creating caller's user
//! under the per-home continuation key, and to one client protocol. Its id is
//! minted when a request is admitted (see [`ClientProtocol::mint_id`]), and
//! the container is created when the request's first sandbox call runs.
//! Lookups that miss on any of id, owner, protocol or liveness return the
//! same [`RegistryError::NotFound`]. Each sandbox call holds a [`Lease`] while
//! it runs; releasing the last lease suspends the container and restarts its
//! idle clock, so a container spends no time running while the model thinks.
//! The reaper destroys containers whose idle time ran out and keeps their
//! records, with the seconds spent in each state, for
//! [`TOMBSTONE_RETENTION_SECS`]. A new container beyond a limit makes room by
//! destroying the least recently used container that is idle, the same way,
//! once the new one exists: no call leases it and no request holds it (see
//! [`Hold`]). A request holds its container from the start of its tool loop
//! until it ends, so a container is not evicted while the model works
//! between two of its request's calls.
//!
//! Each container has a lock of its own, which its lifecycle operations
//! hold; no operation waits for another container. Every driver call is
//! bounded by a timeout, and lifecycle operations run to completion even when
//! the caller stops waiting, so a disconnecting client cannot leave a record
//! out of step with its container.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use sea_orm::{
    ActiveValue::Set, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter, QueryOrder,
};
use tokio::sync::{Mutex, OwnedMutexGuard};
use tokio_util::sync::CancellationToken;

use super::audit::Audit;
use super::docker::DockerDriver;
use super::driver::{Dormancy, SandboxDriver, SandboxError, SandboxHandle};
use super::edit::EditSlots;
use super::exec::{ExecRequest, ExecStatus, Sandbox, later};
use crate::config::server_tools::sandbox::{SandboxDriverSettings, SandboxSettings};
use crate::continuation::ContinuationKeySource;
use crate::gateway::caller::CallerContext;
use bitrouter_ai::types::ApiProtocol;

/// HMAC domain of container owners.
const OWNER_DOMAIN: &[u8] = b"bitrouter.sandbox.owner.v1";
/// How long preparing a new container's working directory may take.
const PREPARE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long creating a container may take, including pulling its image.
const CREATE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long any other driver lifecycle operation may take.
const LIFECYCLE_TIMEOUT: Duration = Duration::from_secs(60);
/// How long the records of destroyed containers are kept.
pub const TOMBSTONE_RETENTION_SECS: i64 = 30 * 24 * 60 * 60;
/// How often the reaper runs.
const REAP_INTERVAL: Duration = Duration::from_secs(60);

/// The durable container record.
pub(crate) mod entity {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "sandbox_containers")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        pub owner: String,
        pub protocol: String,
        pub driver: String,
        pub handle: String,
        pub state: String,
        pub created_at: i64,
        pub state_since: i64,
        pub last_used_at: i64,
        pub expires_at: i64,
        pub running_secs: i64,
        pub suspended_secs: i64,
        pub archived_secs: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// The client protocol a container serves. A container never crosses
/// protocols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientProtocol {
    /// OpenAI Responses: `shell` with a container environment.
    Responses,
    /// Anthropic Messages: `code_execution`.
    Messages,
}

impl ClientProtocol {
    fn as_str(self) -> &'static str {
        match self {
            Self::Responses => "responses",
            Self::Messages => "messages",
        }
    }

    /// The vendor's id shape plus the gateway marker.
    fn id_prefix(self) -> &'static str {
        match self {
            Self::Responses => "cntr_br",
            Self::Messages => "container_br",
        }
    }

    /// Whether `id` has the shape of a gateway container id of this
    /// protocol. Says nothing about whether the container exists.
    pub(crate) fn is_gateway_id(self, id: &str) -> bool {
        id.starts_with(self.id_prefix())
    }

    /// A new gateway container id: the vendor's id shape, the gateway marker
    /// and 128 random bits.
    pub(crate) fn mint_id(self) -> String {
        format!(
            "{}{}",
            self.id_prefix(),
            hex::encode(rand::random::<[u8; 16]>())
        )
    }

    /// The API protocol a client of this protocol speaks.
    pub(crate) fn api_protocol(self) -> ApiProtocol {
        match self {
            Self::Responses => ApiProtocol::Responses,
            Self::Messages => ApiProtocol::Messages,
        }
    }

    /// The working directory of the vendor's hosted tool, where relative
    /// paths resolve: `/mnt/data` for Responses and `/` for Messages.
    pub(crate) fn working_directory(self) -> &'static str {
        match self {
            Self::Responses => "/mnt/data",
            Self::Messages => "/",
        }
    }
}

/// A container's lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Running,
    Suspended,
    Archived,
    Destroyed,
}

impl State {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Suspended => "suspended",
            Self::Archived => "archived",
            Self::Destroyed => "destroyed",
        }
    }

    fn parse(value: &str) -> Result<Self, RegistryError> {
        match value {
            "running" => Ok(Self::Running),
            "suspended" => Ok(Self::Suspended),
            "archived" => Ok(Self::Archived),
            "destroyed" => Ok(Self::Destroyed),
            other => Err(RegistryError::Corrupt(format!("unknown state {other:?}"))),
        }
    }
}

/// A registry failure.
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    /// No live container with this id belongs to the caller and protocol.
    #[error("container not found")]
    NotFound,
    /// A new container would exceed a configured limit. The message says
    /// which, for the model to read.
    #[error("{0}")]
    Limit(String),
    /// The sandbox driver failed.
    #[error(transparent)]
    Sandbox(#[from] SandboxError),
    /// The registry's storage failed.
    #[error("container registry storage failed: {0}")]
    Storage(#[from] sea_orm::DbErr),
    /// The owner identity key could not be loaded.
    #[error("container owner identity unavailable: {0}")]
    Identity(String),
    /// A record changed underneath the registry or holds an unknown value.
    #[error("container record conflict: {0}")]
    Corrupt(String),
    /// A container operation stopped before it finished, for example when
    /// the runtime shut down.
    #[error("container operation interrupted: {0}")]
    Interrupted(String),
}

/// What this process knows of one container. The mutex around it is the
/// container's lock.
#[derive(Default)]
struct Slot {
    /// The sandbox with its persistent session, once this process created
    /// or resumed the container.
    sandbox: Option<Arc<Sandbox>>,
    /// How many calls use the container.
    leases: usize,
}

/// A container's lock and what it guards.
type Entry = Arc<Mutex<Slot>>;

/// A container an admission claimed to make room for a new one, with its
/// lock held. Once the new container exists, the claimed one is destroyed
/// (see [`ContainerRegistry::evict`]); a claim dropped before then, as when
/// the creation fails, leaves it as it was.
struct Eviction {
    registry: Arc<ContainerRegistry>,
    id: String,
    slot: OwnedMutexGuard<Slot>,
}

impl Drop for Eviction {
    fn drop(&mut self) {
        self.registry.forget_unused(&self.id, &self.slot);
        self.registry.claims().remove(&self.id);
    }
}

/// Bounds on driver lifecycle operations.
#[derive(Debug, Clone, Copy)]
struct Timeouts {
    create: Duration,
    lifecycle: Duration,
}

/// Container records and the live sandboxes behind them.
pub struct ContainerRegistry {
    db: DatabaseConnection,
    driver: Arc<dyn SandboxDriver>,
    driver_name: &'static str,
    keys: ContinuationKeySource,
    responses_ttl: i64,
    messages_ttl: i64,
    max_containers: u64,
    max_containers_per_user: u64,
    max_concurrent_commands: usize,
    timeouts: Timeouts,
    /// The containers this process knows, each behind its own lock. This
    /// map's own lock is never held across an await.
    entries: std::sync::Mutex<HashMap<String, Entry>>,
    /// Serializes the limit check and the record of each new container, so
    /// concurrent creations claim different containers to make room.
    admission: Mutex<()>,
    /// The containers claimed to make room and not yet destroyed or given
    /// back: they no longer count toward a limit.
    claims: std::sync::Mutex<HashSet<String>>,
    /// For each container that requests hold, when each hold lapses, in
    /// seconds since the Unix epoch (see [`Hold`]).
    holds: std::sync::Mutex<HashMap<String, Vec<i64>>>,
    /// The gateway's slots for working on file text, which every sandbox
    /// shares.
    edit_slots: EditSlots,
}

impl ContainerRegistry {
    /// A registry over `db` whose containers come from `driver`.
    pub(crate) fn new(
        db: DatabaseConnection,
        driver: Arc<dyn SandboxDriver>,
        driver_name: &'static str,
        keys: ContinuationKeySource,
        settings: &SandboxSettings,
    ) -> Self {
        Self {
            db,
            driver,
            driver_name,
            keys,
            responses_ttl: i64::try_from(settings.responses_idle_ttl_secs).unwrap_or(i64::MAX),
            messages_ttl: i64::try_from(settings.messages_idle_ttl_secs).unwrap_or(i64::MAX),
            max_containers: u64::from(settings.max_containers),
            max_containers_per_user: u64::from(settings.max_containers_per_user),
            max_concurrent_commands: usize::try_from(settings.max_concurrent_commands)
                .unwrap_or(usize::MAX),
            timeouts: Timeouts {
                create: CREATE_TIMEOUT,
                lifecycle: LIFECYCLE_TIMEOUT,
            },
            entries: std::sync::Mutex::new(HashMap::new()),
            admission: Mutex::new(()),
            claims: std::sync::Mutex::new(HashSet::new()),
            holds: std::sync::Mutex::new(HashMap::new()),
            edit_slots: EditSlots::default(),
        }
    }

    /// A registry with the driver the settings name.
    pub(crate) fn from_settings(
        db: DatabaseConnection,
        keys: ContinuationKeySource,
        settings: &SandboxSettings,
    ) -> Self {
        let (driver, name): (Arc<dyn SandboxDriver>, &'static str) = match &settings.driver {
            SandboxDriverSettings::Docker {
                image,
                cli,
                run_args,
            } => (
                Arc::new(DockerDriver::new(cli, image, run_args.clone())),
                "docker",
            ),
        };
        Self::new(db, driver, name, keys, settings)
    }

    /// Lease the container `id` that the gateway minted for a request (see
    /// [`ClientProtocol::mint_id`]), creating it for `caller` when no
    /// container has the id yet. Creation holds the container's lock, so
    /// concurrent calls of one request create one container. An existing
    /// container is leased as by [`Self::acquire`]. An id that is not a
    /// gateway id of `protocol` returns [`RegistryError::NotFound`], and a
    /// new container beyond a configured limit, when every container that
    /// counts toward it is in use, [`RegistryError::Limit`].
    pub async fn acquire_or_create(
        self: &Arc<Self>,
        id: &str,
        caller: &CallerContext,
        protocol: ClientProtocol,
        now: i64,
    ) -> Result<Lease, RegistryError> {
        if !protocol.is_gateway_id(id) {
            return Err(RegistryError::NotFound);
        }
        let owner = self.owner(caller)?;
        let (registry, id) = (self.clone(), id.to_owned());
        detached(registry.lease_or_create(id, owner, protocol, now, true)).await
    }

    /// Lease the container `id` for `caller`, resuming it if it is dormant.
    /// Unknown, foreign, wrong-protocol and destroyed ids all return
    /// [`RegistryError::NotFound`].
    pub async fn acquire(
        self: &Arc<Self>,
        id: &str,
        caller: &CallerContext,
        protocol: ClientProtocol,
        now: i64,
    ) -> Result<Lease, RegistryError> {
        let owner = self.owner(caller)?;
        if !self
            .find(id)
            .await?
            .is_some_and(|record| reachable(&record, &owner, protocol))
        {
            return Err(RegistryError::NotFound);
        }
        let (registry, id) = (self.clone(), id.to_owned());
        detached(registry.lease_or_create(id, owner, protocol, now, false)).await
    }

    /// When the container `id` of `caller` and `protocol` expires, in seconds
    /// since the Unix epoch. `None` for every id [`Self::acquire`] does not
    /// find: unknown, foreign, wrong-protocol and destroyed.
    pub async fn expiry(
        &self,
        id: &str,
        caller: &CallerContext,
        protocol: ClientProtocol,
    ) -> Result<Option<i64>, RegistryError> {
        let owner = self.owner(caller)?;
        Ok(self
            .find(id)
            .await?
            .filter(|record| reachable(record, &owner, protocol))
            .map(|record| record.expires_at))
    }

    /// Hold the container `id` for a request until the returned [`Hold`] is
    /// dropped, when the request ends, or at the latest until `until`, in
    /// seconds since the Unix epoch. A held container is in use: admission
    /// never evicts it to make room. The latest time keeps a hold that
    /// outlives its request from keeping the container forever.
    pub fn hold(self: &Arc<Self>, id: &str, until: i64) -> Hold {
        self.holds().entry(id.to_owned()).or_default().push(until);
        Hold {
            registry: self.clone(),
            id: id.to_owned(),
            until,
        }
    }

    /// Whether a request holds the container `id` at `now`.
    fn held(&self, id: &str, now: i64) -> bool {
        self.holds()
            .get(id)
            .is_some_and(|holds| holds.iter().any(|until| *until > now))
    }

    fn holds(&self) -> std::sync::MutexGuard<'_, HashMap<String, Vec<i64>>> {
        self.holds
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn claims(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.claims
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Lease the container `id` under its lock, creating it when `create`
    /// allows and no record has the id.
    async fn lease_or_create(
        self: Arc<Self>,
        id: String,
        owner: String,
        protocol: ClientProtocol,
        now: i64,
        create: bool,
    ) -> Result<Lease, RegistryError> {
        let mut slot = self.lock(&id).await;
        let leased = match self.find(&id).await {
            Ok(Some(record)) => {
                self.lease_record(&mut slot, record, &owner, protocol, now)
                    .await
            }
            Ok(None) if create => self.create(&mut slot, &id, owner, protocol, now).await,
            Ok(None) => Err(RegistryError::NotFound),
            Err(error) => Err(error),
        };
        if leased.is_err() {
            self.forget_unused(&id, &slot);
        }
        leased
    }

    /// Create the container `id` for `owner` and lease it. The record is
    /// written before the driver creates the container under the handle it
    /// names, so a creation that fails, times out or is cut short by a
    /// restart leaves a record, and the container can be found and destroyed
    /// by its handle. The containers admission claimed to make room are
    /// destroyed only once the new one exists; a failed creation leaves them
    /// as they were. The caller holds the container's lock as `slot`.
    async fn create(
        self: &Arc<Self>,
        slot: &mut Slot,
        id: &str,
        owner: String,
        protocol: ClientProtocol,
        now: i64,
    ) -> Result<Lease, RegistryError> {
        let handle = SandboxHandle::new(format!("bitrouter-{id}"));
        let record = entity::ActiveModel {
            id: Set(id.to_owned()),
            owner: Set(owner.clone()),
            protocol: Set(protocol.as_str().to_owned()),
            driver: Set(self.driver_name.to_owned()),
            handle: Set(handle.as_str().to_owned()),
            state: Set(State::Running.as_str().to_owned()),
            created_at: Set(now),
            state_since: Set(now),
            last_used_at: Set(now),
            expires_at: Set(now.saturating_add(self.ttl(protocol))),
            running_secs: Set(0),
            suspended_secs: Set(0),
            archived_secs: Set(0),
        };
        let evictions = self.admit(record, &owner, now).await?;
        if let Err(error) = bounded(self.timeouts.create, self.driver.create(&handle)).await {
            self.abandon_creation(id, &handle).await;
            return Err(error.into());
        }
        futures::future::join_all(
            evictions
                .into_iter()
                .map(|eviction| self.evict(eviction, now)),
        )
        .await;
        let sandbox = self.sandbox(handle);
        slot.sandbox = Some(sandbox.clone());
        prepare(&sandbox, protocol).await;
        Ok(self.lease(slot, id.to_owned(), sandbox))
    }

    /// Record a new container within the configured limits:
    /// `max_containers_per_user` for `owner`, then `max_containers`. Every
    /// container counts until it is destroyed, except one already claimed to
    /// make room. Beyond a limit, idle containers make room (one of
    /// `owner`'s for the per-user limit, anyone's for the gateway's; see
    /// [`Self::make_room`]): they are returned claimed, for the caller to
    /// destroy once the new container exists (see [`Self::evict`]). When no
    /// container can make room, the limit fails the call.
    async fn admit(
        self: &Arc<Self>,
        record: entity::ActiveModel,
        owner: &str,
        now: i64,
    ) -> Result<Vec<Eviction>, RegistryError> {
        let _admission = self.admission.lock().await;
        // The claims as the admission starts: a container whose claim ends
        // while the queries below run is still not counted, rather than
        // counted again and another container evicted in its place.
        let claimed = self.claims().clone();
        let live = || {
            entity::Entity::find()
                .filter(entity::Column::State.ne(State::Destroyed.as_str()))
                .order_by_asc(entity::Column::LastUsedAt)
                .order_by_asc(entity::Column::Id)
        };
        let mut evictions = Vec::new();
        let owned = live()
            .filter(entity::Column::Owner.eq(owner))
            .all(&self.db)
            .await?;
        if !self
            .make_room(
                &owned,
                self.max_containers_per_user,
                now,
                &claimed,
                &mut evictions,
            )
            .await?
        {
            return Err(RegistryError::Limit(format!(
                "sandbox container limit reached: this user already has {} containers \
                 (max_containers_per_user), each in use by a request that is still running. \
                 Try again once one of those requests ends.",
                owned.len()
            )));
        }
        let all = live().all(&self.db).await?;
        if !self
            .make_room(&all, self.max_containers, now, &claimed, &mut evictions)
            .await?
        {
            return Err(RegistryError::Limit(format!(
                "sandbox container limit reached: the gateway already has {} containers \
                 (max_containers), each in use by a request that is still running. Try \
                 again once one of those requests ends.",
                all.len()
            )));
        }
        // Dropping the claims gives them back if the record cannot be
        // written.
        entity::Entity::insert(record)
            .exec_without_returning(&self.db)
            .await?;
        Ok(evictions)
    }

    /// Claim idle containers of `records`, the live containers a limit
    /// counts in least recently used order, until a new container fits
    /// within `limit`, adding them to `evictions`: at most as many as the
    /// count exceeds the limit by, so a count over a lowered limit shrinks.
    /// Containers already claimed, by this admission or by others before it
    /// (`claimed`), no longer count. Whether the new container may be
    /// admitted: it fits, or this admission claimed one of `records`, so
    /// their count does not grow.
    async fn make_room(
        self: &Arc<Self>,
        records: &[entity::Model],
        limit: u64,
        now: i64,
        claimed: &HashSet<String>,
        evictions: &mut Vec<Eviction>,
    ) -> Result<bool, RegistryError> {
        let ours =
            |record: &entity::Model| evictions.iter().any(|eviction| eviction.id == record.id);
        let counted = records
            .iter()
            .filter(|record| !claimed.contains(&record.id) && !ours(record))
            .count() as u64;
        let mut excess = (counted + 1).saturating_sub(limit);
        if excess == 0 {
            return Ok(true);
        }
        for record in records {
            if excess == 0 {
                break;
            }
            if let Some(eviction) = self.claim(record, now).await? {
                evictions.push(eviction);
                excess -= 1;
            }
        }
        Ok(records
            .iter()
            .any(|record| evictions.iter().any(|eviction| eviction.id == record.id)))
    }

    /// Claim the container of `record` to make room, if it is idle: no
    /// request holds it at `now`, no call leases it, no operation holds its
    /// lock and no admission claimed it. Its lock stays held until it is
    /// destroyed or the claim is dropped.
    async fn claim(
        self: &Arc<Self>,
        record: &entity::Model,
        now: i64,
    ) -> Result<Option<Eviction>, RegistryError> {
        if self.held(&record.id, now) || self.claims().contains(&record.id) {
            return Ok(None);
        }
        let Some(slot) = self.try_lock(&record.id) else {
            return Ok(None);
        };
        if slot.leases > 0 {
            return Ok(None);
        }
        // The container may have been destroyed before its lock was taken.
        match self.find(&record.id).await {
            Ok(Some(current)) if current.state != State::Destroyed.as_str() => {}
            Ok(_) => {
                self.forget_unused(&record.id, &slot);
                return Ok(None);
            }
            Err(error) => {
                self.forget_unused(&record.id, &slot);
                return Err(error);
            }
        }
        self.claims().insert(record.id.clone());
        Ok(Some(Eviction {
            registry: self.clone(),
            id: record.id.clone(),
            slot,
        }))
    }

    /// Destroy a container claimed to make room, now that the new one
    /// exists, as the reaper destroys an expired one: its expiry moves to
    /// `now` first, so the reaper destroys it if this process stops before
    /// it is gone. A container a request began to hold since it was claimed
    /// is kept. A failure is logged; the new container is not affected, and
    /// a container left expired is the reaper's.
    async fn evict(&self, mut eviction: Eviction, now: i64) {
        if self.held(&eviction.id, now) {
            return;
        }
        let expired = match self.find(&eviction.id).await {
            Ok(Some(record)) if record.state != State::Destroyed.as_str() => {
                self.expire(&record, now).await
            }
            Ok(_) => return,
            Err(error) => Err(error),
        };
        let destroyed = match expired {
            Ok(()) => self.reap(&mut eviction.slot, &eviction.id, now).await,
            Err(error) => Err(error),
        };
        match destroyed {
            Ok(true) => {}
            Ok(false) => tracing::warn!("a sandbox container claimed to make room changed"),
            Err(error) => tracing::warn!(
                %error,
                "failed to destroy a sandbox container evicted to make room"
            ),
        }
    }

    /// Bring forward the expiry of `record` to `now`, unless it is earlier.
    async fn expire(&self, record: &entity::Model, now: i64) -> Result<(), RegistryError> {
        let update = entity::ActiveModel {
            expires_at: Set(record.expires_at.min(now)),
            ..Default::default()
        };
        let result = entity::Entity::update_many()
            .set(update)
            .filter(entity::Column::Id.eq(record.id.as_str()))
            .filter(entity::Column::State.eq(record.state.as_str()))
            .filter(entity::Column::StateSince.eq(record.state_since))
            .exec(&self.db)
            .await?;
        if result.rows_affected != 1 {
            return Err(RegistryError::Corrupt(format!(
                "container {} changed while it was evicted",
                record.id
            )));
        }
        Ok(())
    }

    /// Remove whatever a failed creation made, and its record, so a later
    /// call can create the container again. When the removal fails too, the
    /// record stays, and the reaper destroys the container once its idle
    /// time runs out.
    async fn abandon_creation(&self, id: &str, handle: &SandboxHandle) {
        if let Err(error) = bounded(self.timeouts.lifecycle, self.driver.destroy(handle)).await {
            tracing::warn!(%error, "failed to remove a sandbox container whose creation failed");
            return;
        }
        if let Err(error) = entity::Entity::delete_by_id(id.to_owned())
            .exec(&self.db)
            .await
        {
            tracing::warn!(%error, "failed to delete the record of a sandbox container whose creation failed");
        }
    }

    /// Lease the container of `record` if it belongs to `owner` and
    /// `protocol` and is not destroyed, resuming it if it is dormant. The
    /// caller holds the container's lock as `slot`.
    async fn lease_record(
        self: &Arc<Self>,
        slot: &mut Slot,
        record: entity::Model,
        owner: &str,
        protocol: ClientProtocol,
        now: i64,
    ) -> Result<Lease, RegistryError> {
        if !reachable(&record, owner, protocol) {
            return Err(RegistryError::NotFound);
        }
        let handle = SandboxHandle::new(record.handle.clone());
        let dormancy = match State::parse(&record.state)? {
            State::Suspended => Some(Dormancy::Suspended),
            State::Archived => Some(Dormancy::Archived),
            // A previous process left it running, and it may have stopped
            // since, for example in a host restart. Resuming brings it to
            // running from whatever state it is actually in.
            State::Running if slot.sandbox.is_none() => Some(Dormancy::Archived),
            State::Running | State::Destroyed => None,
        };
        if let Some(dormancy) = dormancy {
            bounded(
                self.timeouts.lifecycle,
                self.driver.resume(&handle, dormancy),
            )
            .await?;
            self.transition(&record, State::Running, now, false).await?;
        }
        let sandbox = slot
            .sandbox
            .get_or_insert_with(|| self.sandbox(handle))
            .clone();
        Ok(self.lease(slot, record.id, sandbox))
    }

    /// End one lease. The last lease waits until the commands its calls
    /// abandoned are killed, then puts the container to rest (see
    /// [`Self::rest`]) and restarts its idle clock. A suspend would freeze
    /// an abandoned command, and the next resume would let it run on.
    async fn release(&self, id: &str, now: i64) -> Result<(), RegistryError> {
        let Some(entry) = self.entries().get(id).cloned() else {
            return Ok(());
        };
        let mut slot = entry.lock().await;
        slot.leases = slot.leases.saturating_sub(1);
        if slot.leases > 0 {
            return Ok(());
        }
        let Some(sandbox) = slot.sandbox.clone() else {
            return Ok(());
        };
        sandbox.settle().await;
        let record = self.find(id).await?.ok_or(RegistryError::NotFound)?;
        if State::parse(&record.state)? != State::Running {
            return Ok(());
        }
        let next = self
            .rest(&SandboxHandle::new(record.handle.clone()), Some(&sandbox))
            .await;
        self.transition(&record, next, now, true).await
    }

    /// Put an idle container to rest: suspend it, or archive it when the
    /// driver cannot suspend it. An archive loses the persistent session, so
    /// the live `sandbox`, if any, ends it first and its next command starts a
    /// new one. The state the container is left in: still running when it
    /// can be neither suspended nor archived, until the reaper destroys it.
    async fn rest(&self, handle: &SandboxHandle, sandbox: Option<&Sandbox>) -> State {
        let suspend = match bounded(self.timeouts.lifecycle, self.driver.suspend(handle)).await {
            Ok(()) => return State::Suspended,
            Err(error) => error,
        };
        if let Some(sandbox) = sandbox
            && let Err(error) = sandbox.restart_session().await
        {
            tracing::warn!(%error, "failed to end the session of a sandbox container to archive");
        }
        match bounded(self.timeouts.lifecycle, self.driver.archive(handle)).await {
            Ok(()) => {
                tracing::warn!(%suspend, "archived a sandbox container that could not be suspended");
                State::Archived
            }
            Err(archive) => {
                tracing::warn!(
                    %suspend,
                    %archive,
                    "failed to suspend or archive an idle sandbox container"
                );
                State::Running
            }
        }
    }

    /// Destroy containers whose idle time ran out and that no request uses,
    /// then drop records destroyed more than [`TOMBSTONE_RETENTION_SECS`] ago.
    /// A container whose lock is held is in use and waits for a later sweep.
    pub async fn sweep(&self, now: i64) -> Result<(), RegistryError> {
        let expired = entity::Entity::find()
            .filter(entity::Column::State.ne(State::Destroyed.as_str()))
            .filter(entity::Column::ExpiresAt.lte(now))
            .all(&self.db)
            .await?;
        for record in expired {
            let Some(mut slot) = self.try_lock(&record.id) else {
                continue;
            };
            let reaped = self.reap(&mut slot, &record.id, now).await;
            self.forget_unused(&record.id, &slot);
            match reaped {
                Err(RegistryError::Sandbox(error)) => {
                    tracing::warn!(%error, "failed to destroy an expired sandbox container");
                }
                reaped => {
                    reaped?;
                }
            }
        }
        entity::Entity::delete_many()
            .filter(entity::Column::State.eq(State::Destroyed.as_str()))
            .filter(entity::Column::StateSince.lte(now.saturating_sub(TOMBSTONE_RETENTION_SECS)))
            .exec(&self.db)
            .await?;
        Ok(())
    }

    /// Destroy the container `id` if no call uses it and its idle time ran
    /// out by `now`, and say whether it did. The caller holds the
    /// container's lock as `slot`. A failed destroy leaves the record as it
    /// was, for a later sweep.
    async fn reap(&self, slot: &mut Slot, id: &str, now: i64) -> Result<bool, RegistryError> {
        if slot.leases > 0 {
            return Ok(false);
        }
        // A call may have used the container since the sweep listed it.
        let Some(record) = self.find(id).await? else {
            return Ok(false);
        };
        if record.state == State::Destroyed.as_str() || record.expires_at > now {
            return Ok(false);
        }
        let handle = SandboxHandle::new(record.handle.clone());
        bounded(self.timeouts.lifecycle, self.driver.destroy(&handle)).await?;
        slot.sandbox = None;
        self.transition(&record, State::Destroyed, now, false)
            .await
            .map(|()| true)
    }

    /// After a restart no request uses the containers a previous process
    /// left running: put them to rest (see [`Self::rest`]), then sweep. A
    /// container this process already uses is skipped.
    pub async fn recover(&self, now: i64) -> Result<(), RegistryError> {
        let running = entity::Entity::find()
            .filter(entity::Column::State.eq(State::Running.as_str()))
            .all(&self.db)
            .await?;
        for record in running {
            let Some(slot) = self.try_lock(&record.id) else {
                continue;
            };
            let rested = self.rest_unused(&slot, &record.id, now).await;
            self.forget_unused(&record.id, &slot);
            rested?;
        }
        self.sweep(now).await
    }

    /// Put the container `id` to rest if no call uses it and it is recorded
    /// as running. The caller holds the container's lock as `slot`.
    async fn rest_unused(&self, slot: &Slot, id: &str, now: i64) -> Result<(), RegistryError> {
        if slot.leases > 0 {
            return Ok(());
        }
        let Some(record) = self
            .find(id)
            .await?
            .filter(|record| record.state == State::Running.as_str())
        else {
            return Ok(());
        };
        let next = self
            .rest(
                &SandboxHandle::new(record.handle.clone()),
                slot.sandbox.as_deref(),
            )
            .await;
        if next == State::Running {
            return Ok(());
        }
        self.transition(&record, next, now, false).await
    }

    /// In the background, recover the containers a previous process left
    /// running (see [`Self::recover`]), then sweep every minute, until
    /// stopped. Startup never waits for the sandbox driver.
    pub fn spawn_reaper(self: &Arc<Self>) -> Reaper {
        let cancel = CancellationToken::new();
        let (registry, stop) = (self.clone(), cancel.clone());
        let task = tokio::spawn(async move {
            tokio::select! {
                () = stop.cancelled() => return,
                recovered = registry.recover(unix_now()) => {
                    if let Err(error) = recovered {
                        tracing::warn!(%error, "sandbox container recovery failed");
                    }
                }
            }
            loop {
                tokio::select! {
                    () = stop.cancelled() => break,
                    () = tokio::time::sleep(REAP_INTERVAL) => {}
                }
                tokio::select! {
                    () = stop.cancelled() => break,
                    swept = registry.sweep(unix_now()) => {
                        if let Err(error) = swept {
                            tracing::warn!(%error, "sandbox container sweep failed");
                        }
                    }
                }
            }
        });
        Reaper {
            cancel,
            task: std::sync::Mutex::new(Some(task)),
        }
    }

    /// The record of the container `id`.
    async fn find(&self, id: &str) -> Result<Option<entity::Model>, RegistryError> {
        Ok(entity::Entity::find_by_id(id.to_owned())
            .one(&self.db)
            .await?)
    }

    fn entries(&self) -> std::sync::MutexGuard<'_, HashMap<String, Entry>> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The entry of the container `id`, added if this process does not know
    /// it yet.
    fn entry(&self, id: &str) -> Entry {
        self.entries().entry(id.to_owned()).or_default().clone()
    }

    /// Whether `entry` is still the entry of the container `id`: one that
    /// was forgotten while a task waited for its lock is not.
    fn is_current(&self, id: &str, entry: &Entry) -> bool {
        self.entries()
            .get(id)
            .is_some_and(|current| Arc::ptr_eq(current, entry))
    }

    /// Take the lock of the container `id`.
    async fn lock(&self, id: &str) -> OwnedMutexGuard<Slot> {
        loop {
            let entry = self.entry(id);
            let slot = entry.clone().lock_owned().await;
            if self.is_current(id, &entry) {
                return slot;
            }
        }
    }

    /// Take the lock of the container `id` unless an operation or a call
    /// holds it.
    fn try_lock(&self, id: &str) -> Option<OwnedMutexGuard<Slot>> {
        let entry = self.entry(id);
        let slot = entry.clone().try_lock_owned().ok()?;
        self.is_current(id, &entry).then_some(slot)
    }

    /// Forget the container `id` when this process holds nothing of it, so
    /// the entries do not grow with every id ever looked up.
    fn forget_unused(&self, id: &str, slot: &OwnedMutexGuard<Slot>) {
        if slot.sandbox.is_some() || slot.leases > 0 {
            return;
        }
        let mut entries = self.entries();
        if entries
            .get(id)
            .is_some_and(|current| Arc::ptr_eq(current, OwnedMutexGuard::mutex(slot)))
        {
            entries.remove(id);
        }
    }

    fn sandbox(&self, handle: SandboxHandle) -> Arc<Sandbox> {
        Arc::new(Sandbox::new(
            self.driver.clone(),
            handle,
            self.max_concurrent_commands,
            self.edit_slots.clone(),
        ))
    }

    fn lease(self: &Arc<Self>, slot: &mut Slot, id: String, sandbox: Arc<Sandbox>) -> Lease {
        slot.leases += 1;
        Lease {
            registry: self.clone(),
            sandbox,
            id,
            released: false,
        }
    }

    fn owner(&self, caller: &CallerContext) -> Result<String, RegistryError> {
        self.keys
            .identity(OWNER_DOMAIN, &[caller.user_id()])
            .map_err(|error| RegistryError::Identity(error.to_string()))
    }

    fn ttl(&self, protocol: ClientProtocol) -> i64 {
        match protocol {
            ClientProtocol::Responses => self.responses_ttl,
            ClientProtocol::Messages => self.messages_ttl,
        }
    }

    /// Move `record` to `to` at `now`, adding the time spent in its current
    /// state. `touch` restarts the idle clock.
    async fn transition(
        &self,
        record: &entity::Model,
        to: State,
        now: i64,
        touch: bool,
    ) -> Result<(), RegistryError> {
        let elapsed = now.saturating_sub(record.state_since).max(0);
        let mut update = entity::ActiveModel {
            state: Set(to.as_str().to_owned()),
            state_since: Set(now),
            ..Default::default()
        };
        match State::parse(&record.state)? {
            State::Running => {
                update.running_secs = Set(record.running_secs.saturating_add(elapsed));
            }
            State::Suspended => {
                update.suspended_secs = Set(record.suspended_secs.saturating_add(elapsed));
            }
            State::Archived => {
                update.archived_secs = Set(record.archived_secs.saturating_add(elapsed));
            }
            State::Destroyed => {}
        }
        if touch {
            let protocol = match record.protocol.as_str() {
                "responses" => ClientProtocol::Responses,
                "messages" => ClientProtocol::Messages,
                other => {
                    return Err(RegistryError::Corrupt(format!(
                        "unknown protocol {other:?}"
                    )));
                }
            };
            update.last_used_at = Set(now);
            update.expires_at = Set(now.saturating_add(self.ttl(protocol)));
        }
        let result = entity::Entity::update_many()
            .set(update)
            .filter(entity::Column::Id.eq(record.id.as_str()))
            .filter(entity::Column::State.eq(record.state.as_str()))
            .filter(entity::Column::StateSince.eq(record.state_since))
            .exec(&self.db)
            .await?;
        if result.rows_affected != 1 {
            return Err(RegistryError::Corrupt(format!(
                "container {} changed during a state transition",
                record.id
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
impl ContainerRegistry {
    /// Bound driver lifecycle operations by `lifecycle`, and creation by
    /// `create`, instead of the production timeouts.
    pub(super) fn with_timeouts(mut self, create: Duration, lifecycle: Duration) -> Self {
        self.timeouts = Timeouts { create, lifecycle };
        self
    }
}

/// Whether `record` is a live container of `owner` and `protocol`.
fn reachable(record: &entity::Model, owner: &str, protocol: ClientProtocol) -> bool {
    record.owner == owner
        && record.protocol == protocol.as_str()
        && record.state != State::Destroyed.as_str()
}

/// Run a driver operation for at most `limit`. Dropping a Docker client
/// command kills it.
async fn bounded<T>(
    limit: Duration,
    operation: impl Future<Output = Result<T, SandboxError>>,
) -> Result<T, SandboxError> {
    tokio::time::timeout(limit, operation).await.map_err(|_| {
        SandboxError::Unavailable(format!(
            "the sandbox driver did not finish within {} s",
            limit.as_secs()
        ))
    })?
}

/// Run a container operation to completion even if its caller stops
/// waiting, for example because the client disconnected: an operation cut
/// short would leave the record out of step with the container.
async fn detached<T: Send + 'static>(
    operation: impl Future<Output = Result<T, RegistryError>> + Send + 'static,
) -> Result<T, RegistryError> {
    tokio::spawn(operation)
        .await
        .map_err(|error| RegistryError::Interrupted(error.to_string()))?
}

/// A request's use of one container. Call [`Lease::release`] when the
/// response ends; dropping an unreleased lease releases it in the background.
pub struct Lease {
    registry: Arc<ContainerRegistry>,
    sandbox: Arc<Sandbox>,
    id: String,
    released: bool,
}

#[cfg(test)]
impl Lease {
    /// The gateway container id the client sees.
    pub fn id(&self) -> &str {
        &self.id
    }
}

impl Lease {
    /// The sandbox to run commands in.
    pub fn sandbox(&self) -> &Arc<Sandbox> {
        &self.sandbox
    }

    /// End the lease at `now`. The release finishes even if the caller
    /// stops waiting for it.
    pub async fn release(mut self, now: i64) -> Result<(), RegistryError> {
        self.released = true;
        let (registry, id) = (self.registry.clone(), std::mem::take(&mut self.id));
        detached(async move { registry.release(&id, now).await }).await
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        let (registry, id) = (self.registry.clone(), std::mem::take(&mut self.id));
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                if let Err(error) = registry.release(&id, unix_now()).await {
                    tracing::warn!(%error, "failed to release a sandbox container lease");
                }
            });
        }
    }
}

/// A request's hold on its container, from the start of its tool loop until
/// the request ends (see [`ContainerRegistry::hold`]). Dropping it ends the
/// hold.
pub struct Hold {
    registry: Arc<ContainerRegistry>,
    id: String,
    until: i64,
}

impl Drop for Hold {
    fn drop(&mut self) {
        let mut holds = self.registry.holds();
        if let Some(untils) = holds.get_mut(&self.id) {
            if let Some(index) = untils.iter().position(|until| *until == self.until) {
                untils.swap_remove(index);
            }
            if untils.is_empty() {
                holds.remove(&self.id);
            }
        }
    }
}

/// The running reaper task.
pub struct Reaper {
    cancel: CancellationToken,
    task: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Reaper {
    /// Stop the reaper. A recovery or sweep in progress is abandoned, with
    /// its driver call; a later resume starts that container from the state
    /// it is actually in.
    pub async fn stop(&self) {
        self.cancel.cancel();
        let task = self
            .task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(task) = task
            && let Err(error) = task.await
        {
            tracing::warn!(%error, "sandbox reaper task ended abnormally");
        }
    }
}

/// The registry, its reaper and the audit trail of sandbox operations,
/// owned by the assembled application.
pub struct SandboxRuntime {
    registry: Arc<ContainerRegistry>,
    reaper: Reaper,
    audit: Audit,
}

impl SandboxRuntime {
    /// Build the registry and start its reaper, which first puts to rest
    /// the containers a previous process left running. Neither waits for
    /// the sandbox driver. Calls audit their operations in `audit`.
    pub(crate) fn start(
        db: DatabaseConnection,
        keys: ContinuationKeySource,
        settings: &SandboxSettings,
        audit: Audit,
    ) -> Self {
        let registry = Arc::new(ContainerRegistry::from_settings(db, keys, settings));
        let reaper = registry.spawn_reaper();
        Self {
            registry,
            reaper,
            audit,
        }
    }

    /// The container registry.
    pub fn registry(&self) -> &Arc<ContainerRegistry> {
        &self.registry
    }

    /// The audit trail of sandbox operations.
    pub fn audit(&self) -> &Audit {
        &self.audit
    }

    /// Stop the reaper, then wait until the audit trail has written every
    /// operation so far.
    pub async fn stop(&self) {
        self.reaper.stop().await;
        self.audit.flush().await;
    }
}

/// Create a new container's working directory when the image may lack it
/// (`/mnt/data` for Responses). A failure, for example when the image's user
/// may not create it, is logged and otherwise ignored: commands then report
/// the missing directory themselves.
async fn prepare(sandbox: &Sandbox, protocol: ClientProtocol) {
    let directory = protocol.working_directory();
    if directory == "/" {
        return;
    }
    let command = format!("mkdir -p {directory}");
    let request = ExecRequest {
        name: "bitrouter-prepare",
        command: &command,
        cwd: "/",
        timeout: PREPARE_TIMEOUT,
        deadline: later(tokio::time::Instant::now(), PREPARE_TIMEOUT),
        output_cap: 1000,
    };
    match sandbox
        .exec(&request)
        .await
        .map(|executed| executed.outcome)
    {
        Ok(outcome) if outcome.status == ExecStatus::Exited(0) => {}
        Ok(outcome) => tracing::warn!(
            directory,
            stderr = %outcome.stderr.trim(),
            "could not create the working directory of a sandbox container"
        ),
        Err(error) => tracing::warn!(
            directory,
            %error,
            "could not create the working directory of a sandbox container"
        ),
    }
}

/// Seconds since the Unix epoch.
pub fn unix_now() -> i64 {
    chrono::Utc::now().timestamp()
}

#[cfg(test)]
mod tests;
