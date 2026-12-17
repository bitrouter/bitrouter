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
//! [`TOMBSTONE_RETENTION_SECS`].

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use sea_orm::{ActiveValue::Set, ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use tokio_util::sync::CancellationToken;

use super::docker::DockerDriver;
use super::driver::{Dormancy, SandboxDriver, SandboxError, SandboxHandle};
use super::exec::{ExecRequest, ExecStatus, Sandbox};
use crate::config::server_tools::sandbox::{SandboxDriverSettings, SandboxSettings};
use crate::continuation::ContinuationKeySource;
use crate::gateway::caller::CallerContext;
use bitrouter_ai::types::ApiProtocol;

/// HMAC domain of container owners.
const OWNER_DOMAIN: &[u8] = b"bitrouter.sandbox.owner.v1";
/// How long preparing a new container's working directory may take.
const PREPARE_TIMEOUT: Duration = Duration::from_secs(30);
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
}

/// One live container: the sandbox with its persistent session, and how many
/// requests use it.
struct Live {
    sandbox: Arc<Sandbox>,
    leases: usize,
}

/// Container records and the live sandboxes behind them.
pub struct ContainerRegistry {
    db: DatabaseConnection,
    driver: Arc<dyn SandboxDriver>,
    driver_name: &'static str,
    keys: ContinuationKeySource,
    responses_ttl: i64,
    messages_ttl: i64,
    live: tokio::sync::Mutex<HashMap<String, Live>>,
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
            live: tokio::sync::Mutex::new(HashMap::new()),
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
    /// container has the id yet. Creation happens under the registry lock, so
    /// concurrent calls of one request create one container. An existing
    /// container is leased as by [`Self::acquire`]. An id that is not a
    /// gateway id of `protocol` returns [`RegistryError::NotFound`].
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
        let mut live = self.live.lock().await;
        match entity::Entity::find_by_id(id.to_owned())
            .one(&self.db)
            .await?
        {
            Some(record) => {
                self.lease_record(&mut live, record, &owner, protocol, now)
                    .await
            }
            None => {
                let lease = self.create(&mut live, id, owner, protocol, now).await?;
                prepare(lease.sandbox(), protocol).await;
                Ok(lease)
            }
        }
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
        let mut live = self.live.lock().await;
        let record = entity::Entity::find_by_id(id.to_owned())
            .one(&self.db)
            .await?
            .ok_or(RegistryError::NotFound)?;
        self.lease_record(&mut live, record, &owner, protocol, now)
            .await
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
        Ok(entity::Entity::find_by_id(id.to_owned())
            .one(&self.db)
            .await?
            .filter(|record| reachable(record, &owner, protocol))
            .map(|record| record.expires_at))
    }

    /// Create a container with the id `id` for `owner`, record it and lease
    /// it. The caller holds the registry lock as `live`.
    async fn create(
        self: &Arc<Self>,
        live: &mut HashMap<String, Live>,
        id: &str,
        owner: String,
        protocol: ClientProtocol,
        now: i64,
    ) -> Result<Lease, RegistryError> {
        let handle = self.driver.create().await?;
        let record = entity::ActiveModel {
            id: Set(id.to_owned()),
            owner: Set(owner),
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
        if let Err(error) = entity::Entity::insert(record)
            .exec_without_returning(&self.db)
            .await
        {
            if let Err(cleanup) = self.driver.destroy(&handle).await {
                tracing::warn!(%cleanup, "failed to remove an unrecorded sandbox container");
            }
            return Err(error.into());
        }
        Ok(self.lease(live, id.to_owned(), handle))
    }

    /// Lease the container of `record` if it belongs to `owner` and
    /// `protocol` and is not destroyed, resuming it if it is dormant. The
    /// caller holds the registry lock as `live`.
    async fn lease_record(
        self: &Arc<Self>,
        live: &mut HashMap<String, Live>,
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
            State::Running | State::Destroyed => None,
            State::Suspended => Some(Dormancy::Suspended),
            State::Archived => Some(Dormancy::Archived),
        };
        if let Some(dormancy) = dormancy {
            self.driver.resume(&handle, dormancy).await?;
            self.transition(&record, State::Running, now, false).await?;
        }
        Ok(self.lease(live, record.id, handle))
    }

    /// End one lease. The last lease puts the container to rest (see
    /// [`Self::rest`]) and restarts its idle clock.
    async fn release(&self, id: &str, now: i64) -> Result<(), RegistryError> {
        let mut live = self.live.lock().await;
        let Some(entry) = live.get_mut(id) else {
            return Ok(());
        };
        entry.leases = entry.leases.saturating_sub(1);
        if entry.leases > 0 {
            return Ok(());
        }
        let sandbox = entry.sandbox.clone();
        let record = entity::Entity::find_by_id(id.to_owned())
            .one(&self.db)
            .await?
            .ok_or(RegistryError::NotFound)?;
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
        let suspend = match self.driver.suspend(handle).await {
            Ok(()) => return State::Suspended,
            Err(error) => error,
        };
        if let Some(sandbox) = sandbox
            && let Err(error) = sandbox.restart_session().await
        {
            tracing::warn!(%error, "failed to end the session of a sandbox container to archive");
        }
        match self.driver.archive(handle).await {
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
    pub async fn sweep(&self, now: i64) -> Result<(), RegistryError> {
        let mut live = self.live.lock().await;
        let expired = entity::Entity::find()
            .filter(entity::Column::State.ne(State::Destroyed.as_str()))
            .filter(entity::Column::ExpiresAt.lte(now))
            .all(&self.db)
            .await?;
        for record in expired {
            if live.get(&record.id).is_some_and(|entry| entry.leases > 0) {
                continue;
            }
            if let Err(error) = self
                .driver
                .destroy(&SandboxHandle::new(record.handle.clone()))
                .await
            {
                tracing::warn!(%error, "failed to destroy an expired sandbox container");
                continue;
            }
            live.remove(&record.id);
            self.transition(&record, State::Destroyed, now, false)
                .await?;
        }
        entity::Entity::delete_many()
            .filter(entity::Column::State.eq(State::Destroyed.as_str()))
            .filter(entity::Column::StateSince.lte(now.saturating_sub(TOMBSTONE_RETENTION_SECS)))
            .exec(&self.db)
            .await?;
        Ok(())
    }

    /// After a restart no request uses any container: put the ones left
    /// running to rest (see [`Self::rest`]), then sweep.
    pub async fn recover(&self, now: i64) -> Result<(), RegistryError> {
        {
            let _live = self.live.lock().await;
            let running = entity::Entity::find()
                .filter(entity::Column::State.eq(State::Running.as_str()))
                .all(&self.db)
                .await?;
            for record in running {
                let next = self
                    .rest(&SandboxHandle::new(record.handle.clone()), None)
                    .await;
                if next != State::Running {
                    self.transition(&record, next, now, false).await?;
                }
            }
        }
        self.sweep(now).await
    }

    /// Run [`Self::sweep`] every minute until stopped.
    pub fn spawn_reaper(self: &Arc<Self>) -> Reaper {
        let cancel = CancellationToken::new();
        let (registry, stop) = (self.clone(), cancel.clone());
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    () = stop.cancelled() => break,
                    () = tokio::time::sleep(REAP_INTERVAL) => {
                        if let Err(error) = registry.sweep(unix_now()).await {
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

    fn lease(
        self: &Arc<Self>,
        live: &mut HashMap<String, Live>,
        id: String,
        handle: SandboxHandle,
    ) -> Lease {
        let entry = live.entry(id.clone()).or_insert_with(|| Live {
            sandbox: Arc::new(Sandbox::new(self.driver.clone(), handle)),
            leases: 0,
        });
        entry.leases += 1;
        Lease {
            registry: self.clone(),
            sandbox: entry.sandbox.clone(),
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

/// Whether `record` is a live container of `owner` and `protocol`.
fn reachable(record: &entity::Model, owner: &str, protocol: ClientProtocol) -> bool {
    record.owner == owner
        && record.protocol == protocol.as_str()
        && record.state != State::Destroyed.as_str()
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

    /// End the lease at `now`.
    pub async fn release(mut self, now: i64) -> Result<(), RegistryError> {
        self.released = true;
        self.registry.release(&self.id, now).await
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

/// The running reaper task.
pub struct Reaper {
    cancel: CancellationToken,
    task: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Reaper {
    /// Stop the reaper and wait for a sweep in progress to finish.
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

/// The registry and its reaper, owned by the assembled application.
pub struct SandboxRuntime {
    registry: Arc<ContainerRegistry>,
    reaper: Reaper,
}

impl SandboxRuntime {
    /// Build the registry, suspend containers a previous process left
    /// running, and start the reaper.
    pub(crate) async fn start(
        db: DatabaseConnection,
        keys: ContinuationKeySource,
        settings: &SandboxSettings,
    ) -> Self {
        let registry = Arc::new(ContainerRegistry::from_settings(db, keys, settings));
        if let Err(error) = registry.recover(unix_now()).await {
            tracing::warn!(%error, "sandbox container recovery failed");
        }
        let reaper = registry.spawn_reaper();
        Self { registry, reaper }
    }

    /// The container registry.
    pub fn registry(&self) -> &Arc<ContainerRegistry> {
        &self.registry
    }

    /// Stop the reaper.
    pub async fn stop(&self) {
        self.reaper.stop().await;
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
        output_cap: 1000,
    };
    match sandbox.exec(&request).await {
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
