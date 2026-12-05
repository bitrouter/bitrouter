//! One local authority owner, acquired before connecting or migrating SQLite.

use anyhow::{Context, Result, ensure};
use std::{
    fs::{File, OpenOptions},
    path::PathBuf,
    sync::Arc,
};

/// The resolved filename travels with its lease so pool reconnection cannot
/// follow a retargeted symlink or a changed process working directory.
#[derive(Clone)]
pub(crate) struct Lease {
    acquisition: Arc<Acquisition>,
    pub path: PathBuf,
}

struct Acquisition {
    _lock: Option<File>,
    postgres: bool,
    #[cfg(feature = "db-postgres")]
    connected: std::sync::atomic::AtomicBool,
    lost: tokio_util::sync::CancellationToken,
    path: PathBuf,
    exclusive: bool,
    id: String,
    claimed: std::sync::atomic::AtomicBool,
}

/// Consumed only by the connector-produced database bundle. Clones of a lease
/// share the one claim; failed startup never resets it.
pub(crate) struct Claim {
    acquisition: Arc<Acquisition>,
}
impl Claim {
    pub(in crate::tenancy) fn identity(&self) -> &str {
        &self.acquisition.id
    }
}
impl Lease {
    pub(crate) fn postgres() -> Self {
        Self {
            path: PathBuf::new(),
            acquisition: Arc::new(Acquisition {
                _lock: None,
                path: PathBuf::new(),
                postgres: true,
                #[cfg(feature = "db-postgres")]
                connected: std::sync::atomic::AtomicBool::new(false),
                lost: tokio_util::sync::CancellationToken::new(),
                exclusive: true,
                id: uuid::Uuid::new_v4().to_string(),
                claimed: std::sync::atomic::AtomicBool::new(false),
            }),
        }
    }
    #[cfg(feature = "db-postgres")]
    pub(crate) fn connect_postgres_once(&self) -> bool {
        !self
            .acquisition
            .connected
            .swap(true, std::sync::atomic::Ordering::AcqRel)
    }
    pub(crate) fn is_postgres(&self) -> bool {
        self.acquisition.postgres
    }
    #[cfg(feature = "db-postgres")]
    pub(crate) fn lost(&self) -> tokio_util::sync::CancellationToken {
        self.acquisition.lost.clone()
    }
    pub(crate) fn volume(&self) -> Option<&std::path::Path> {
        if self.is_postgres() {
            None
        } else {
            self.path.parent()
        }
    }
    pub(crate) fn claim(&self) -> Result<Claim> {
        ensure!(
            self.acquisition.exclusive
                && self.path == self.acquisition.path
                && !self.acquisition.lost.is_cancelled(),
            "recovery requires the actual exclusive acquisition"
        );
        self.acquisition
            .claimed
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .map_err(|_| anyhow::anyhow!("authority acquisition already claimed"))?;
        Ok(Claim {
            acquisition: self.acquisition.clone(),
        })
    }
    pub(crate) fn exclusive(&self) -> bool {
        self.acquisition.exclusive
            && self.path == self.acquisition.path
            && !self.acquisition.lost.is_cancelled()
    }
}

/// A slow owner ping is reported but does not fence ownership.
#[cfg(feature = "db-postgres")]
const OWNER_PING_WARNING: std::time::Duration = std::time::Duration::from_secs(2);
/// Stays below SQLx's default 30 s pool acquire timeout and the 30 s shutdown
/// bound, so queued tenant work outlives a stalled ping that later answers.
#[cfg(feature = "db-postgres")]
const OWNER_PING_DEADLINE: std::time::Duration = std::time::Duration::from_secs(15);

#[cfg(feature = "db-postgres")]
pub(super) async fn monitor_postgres(
    db: &sea_orm::DatabaseConnection,
    owner: &Lease,
    stop: tokio_util::sync::CancellationToken,
    proof: Arc<super::transaction::Proof>,
) {
    use sea_orm::sqlx::Connection;
    let pool = db.get_postgres_connection_pool();
    let lost = owner.lost();
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = stop.cancelled() => break,
            _ = lost.cancelled() => { proof.quarantine(); break; },
            _ = interval.tick() => {
                // Busy transactions retain the session. Waiting for that pool
                // slot is not evidence of lost ownership and is never timed.
                let Some(mut connection) = pool.try_acquire() else { continue; };
                // Session advisory locks end only with their backend session, so
                // a reply on this socket proves ownership was retained. Dropping
                // an unanswered ping desynchronizes the protocol, so the same ping
                // is awaited; only an error or the deadline proves loss.
                let answered = {
                    let mut ping = connection.ping();
                    match tokio::time::timeout(OWNER_PING_WARNING, &mut ping).await {
                        Ok(result) => result.is_ok(),
                        Err(_) => {
                            tracing::warn!(
                                reason = "tenancy_owner_ping_slow",
                                "tenancy owner session ping is slow; awaiting the same session"
                            );
                            let late = tokio::time::timeout(
                                OWNER_PING_DEADLINE - OWNER_PING_WARNING,
                                &mut ping,
                            )
                            .await;
                            if matches!(late, Ok(Ok(()))) {
                                tracing::info!("tenancy owner session answered late; ownership retained");
                            }
                            matches!(late, Ok(Ok(())))
                        }
                    }
                };
                if !answered {
                    lost.cancel();
                    proof.quarantine();
                    // Bound shutdown of the already fenced session. A timeout
                    // drops its socket; it cannot restore authority or permit reconnect.
                    if !matches!(tokio::time::timeout(std::time::Duration::from_secs(1), connection.close()).await, Ok(Ok(()))) {
                        tracing::warn!("lost tenancy owner session close was unconfirmed");
                    }
                    break;
                }
            }
        }
    }
}

pub(crate) fn path(database_url: &str) -> Result<PathBuf> {
    let value = database_url
        .strip_prefix("sqlite://")
        .or_else(|| database_url.strip_prefix("sqlite:"))
        .context("local tenancy requires a SQLite file database")?;
    let (file, query) = value.split_once('?').unwrap_or((value, ""));
    // This first local authority profile deliberately accepts literal file
    // paths only. SQLx decodes percent escapes and supports memory/cache modes;
    // accepting those without locking the identical decoded file is unsafe.
    // https://github.com/launchbadge/sqlx/blob/v0.8.6/sqlx-sqlite/src/options/parse.rs
    ensure!(
        !file.is_empty()
            && file != ":memory:"
            && !file.starts_with("file:")
            && !file.starts_with("sqlite:")
            && !file.contains('%')
            && !file.contains('\0'),
        "tenancy requires a literal SQLite file path"
    );
    ensure!(
        query.is_empty() || query == "mode=rwc" || query == "mode=rw",
        "tenancy SQLite URLs accept only mode=rw or mode=rwc"
    );
    Ok(PathBuf::from(file))
}

pub(crate) fn acquire(database_url: &str) -> Result<Lease> {
    let path = path(database_url)?;
    acquire_path(&path, !database_url.ends_with("?mode=rw"))
}

/// Use an already resolved private snapshot path without reinterpreting URI
/// escapes. Production configuration still goes through `path` validation.
pub(crate) fn acquire_path(path: &std::path::Path, create: bool) -> Result<Lease> {
    ensure!(
        cfg!(unix),
        "local tenancy file ownership is currently qualified on Unix hosts only"
    );
    lock_path(path, create, true)
}

/// Shared writer leases prevent a running legacy writer from overlapping the
/// initial transition to exclusive authority ownership. The database pool owns
/// the lease, including transactions surviving the last application handle.
pub(crate) fn acquire_writer(path: &std::path::Path, create: bool) -> Result<Lease> {
    lock_path(path, create, false)
}

pub(crate) fn resolve_path(path: &std::path::Path, create: bool) -> Result<PathBuf> {
    // Never open the database outside SQLite. On POSIX, closing any descriptor
    // for an inode can release this process's SQLite byte-range locks, even if
    // another descriptor owns an active transaction.
    // https://www.sqlite.org/howtocorrupt.html#_posix_advisory_locks_canceled_by_a_separate_thread_doing_close_
    Ok(match std::fs::symlink_metadata(path) {
        Ok(_) => {
            let canonical = path
                .canonicalize()
                .context("resolve tenancy authority path")?;
            let metadata = std::fs::metadata(&canonical)?;
            ensure!(
                metadata.is_file(),
                "tenancy database must be a regular file"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                ensure!(
                    metadata.nlink() == 1,
                    "hard-linked SQLite authority files are unsupported"
                );
            }
            canonical
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && create => {
            let parent = path
                .parent()
                .filter(|parent| !parent.as_os_str().is_empty())
                .unwrap_or_else(|| std::path::Path::new("."));
            parent
                .canonicalize()
                .context("resolve authority database directory")?
                .join(path.file_name().context("authority path has no filename")?)
        }
        Err(error) => return Err(error).context("inspect authority database path"),
    })
}

fn lock_path(path: &std::path::Path, create: bool, exclusive: bool) -> Result<Lease> {
    let canonical = resolve_path(path, create)?;
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut lock_name = std::ffi::OsString::from(".");
    lock_name.push(
        canonical
            .file_name()
            .context("authority path has no filename")?,
    );
    lock_name.push(".tenancy-owner.lock");
    // The sidecar may be created even when mode=rw requires the database to
    // exist. Never create a missing database merely to obtain an owner lease.
    let lock = options
        .open(canonical.with_file_name(lock_name))
        .context("open tenancy ownership lock")?;
    // Lock a separate canonical-path file: file-wide locks on the database can
    // interfere with SQLite's byte-range locks on some Unix hosts. Canonical
    // symlink aliases share this lock; hard-linked database aliases are rejected.
    // Never unlink the lock file while an owner may still hold its descriptor.
    // https://doc.rust-lang.org/std/fs/struct.File.html#method.try_lock
    // https://www.sqlite.org/lockingv3.html
    if exclusive {
        lock.try_lock()
            .context("another process owns or writes this tenancy authority file")?;
    } else {
        lock.try_lock_shared()
            .context("another process owns this tenancy authority file")?;
    }
    Ok(Lease {
        acquisition: Arc::new(Acquisition {
            _lock: Some(lock),
            postgres: false,
            #[cfg(feature = "db-postgres")]
            connected: std::sync::atomic::AtomicBool::new(false),
            lost: tokio_util::sync::CancellationToken::new(),
            path: canonical.clone(),
            exclusive,
            id: uuid::Uuid::new_v4().to_string(),
            claimed: std::sync::atomic::AtomicBool::new(false),
        }),
        path: canonical,
    })
}

/// Ordinary CLI/embedding connections may not reopen a provisioned tenant store
/// after configuration has disabled its authority owner.
pub(crate) async fn has_installation(db: &sea_orm::DatabaseConnection) -> Result<bool> {
    use sea_orm::{
        ConnectionTrait,
        sea_query::{Alias, Asterisk, Query},
    };
    use sea_orm_migration::SchemaManager;
    if !SchemaManager::new(db)
        .has_table("tenancy_installation")
        .await?
    {
        return Ok(false);
    }
    let query = Query::select()
        .column(Asterisk)
        .from(Alias::new("tenancy_installation"))
        .limit(1)
        .to_owned();
    Ok(db
        .query_one(db.get_database_backend().build(&query))
        .await?
        .is_some())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ownership_follows_file_aliases_and_preserves_sqlite_transactions() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("authority.sqlite");
        let url = format!("sqlite://{}", database.display());
        let owner = acquire(&url)?;
        let db = crate::db::connect_tenancy(&url, &owner).await?;
        let alias = directory.path().join("alias.sqlite");
        std::os::unix::fs::symlink(&database, &alias)?;
        ensure!(acquire(&format!("sqlite://{}", alias.display())).is_err());
        crate::db::run_migrations(&db).await?;
        crate::auth::db::upsert_user(&db, "old-user").await?;
        db.close().await?;
        ensure!(acquire(&url).is_err());
        drop(owner);
        let replacement = acquire(&url)?;
        drop(replacement);
        Ok(())
    }

    #[test]
    fn ambiguous_sqlite_paths_and_nonpersistent_modes_are_rejected() {
        for url in [
            "postgres://host/db",
            "sqlite::memory:",
            "sqlite://file:memory",
            "sqlite://",
            "sqlite://a%2fb.db",
            "sqlite://test.db?mode=memory",
            "sqlite://test.db?mode=ro",
            "sqlite://test.db?cache=shared",
            "sqlite:sqlite:authority.db",
            "sqlite:sqlite::memory:",
        ] {
            assert!(path(url).is_err(), "unexpected accepted path mode");
        }
    }

    #[tokio::test]
    async fn nested_uris_and_duplicate_modes_cannot_bypass_ownership() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("authority.sqlite");
        let owner = acquire_path(&database, true)?;
        let url = format!("sqlite://{}", database.display());
        let db = crate::db::connect_tenancy(&url, &owner).await?;
        for hostile in [
            format!(
                "sqlite://file:{}%3Fmode=rw?mode=memory&mode=ro",
                database.display()
            ),
            format!("sqlite://file:{}?mode=memory", database.display()),
            format!("sqlite://%66ile:{}?mode=ro", database.display()),
            format!("{url}?mode=rw&mode=ro"),
            format!("sqlite:sqlite:{}", database.display()),
            "sqlite:sqlite::memory:".into(),
        ] {
            ensure!(
                crate::db::connect(&hostile).await.is_err(),
                "ambiguous SQLite URI was accepted"
            );
        }
        db.close().await?;
        drop(owner);
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_lock_probe_child() -> Result<()> {
        use sea_orm::{ConnectOptions, ConnectionTrait, Database, DatabaseBackend, Statement};
        let Some(url) = std::env::var_os("BITROUTER_TEST_SQLITE_LOCK_PROBE") else {
            return Ok(());
        };
        let mut options = ConnectOptions::new(url.to_str().context("invalid probe URL")?);
        options.sqlx_logging(false).map_sqlx_sqlite_opts(|options| {
            options.busy_timeout(std::time::Duration::from_millis(100))
        });
        let db = Database::connect(options).await?;
        let attempted = db
            .execute(Statement::from_string(
                DatabaseBackend::Sqlite,
                "INSERT INTO lock_probe (id) VALUES (2)",
            ))
            .await;
        let error = attempted
            .err()
            .context("ownership probing released an active transaction lock")?;
        ensure!(
            error.to_string().contains("database is locked"),
            "unexpected lock probe failure: {error}"
        );
        db.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn ownership_probe_preserves_posix_transaction_locks() -> Result<()> {
        use sea_orm::{ConnectionTrait, DatabaseBackend, Statement, TransactionTrait};
        let directory = tempfile::tempdir()?;
        let url = format!(
            "sqlite://{}",
            directory.path().join("transaction.sqlite").display()
        );
        let db = crate::db::connect(&url).await?;
        db.execute(Statement::from_string(
            DatabaseBackend::Sqlite,
            "PRAGMA journal_mode=DELETE",
        ))
        .await?;
        db.execute(Statement::from_string(
            DatabaseBackend::Sqlite,
            "CREATE TABLE lock_probe (id INTEGER)",
        ))
        .await?;
        let transaction = db.begin().await?;
        transaction
            .execute(Statement::from_string(
                DatabaseBackend::Sqlite,
                "INSERT INTO lock_probe (id) VALUES (1)",
            ))
            .await?;
        ensure!(acquire(&url).is_err());
        let child = tokio::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "tenancy::ownership::tests::sqlite_lock_probe_child",
                "--nocapture",
            ])
            .env_clear()
            .env("BITROUTER_TEST_SQLITE_LOCK_PROBE", format!("{url}?mode=rw"))
            .kill_on_drop(true)
            .output();
        let output = tokio::time::timeout(std::time::Duration::from_secs(10), child).await??;
        ensure!(
            output.status.success(),
            "SQLite transaction lock probe failed: {} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        transaction.rollback().await?;
        db.close().await?;
        Ok(())
    }

    #[test]
    fn read_write_mode_never_creates_a_missing_database() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("absent.sqlite");
        let url = format!("sqlite://{}?mode=rw", database.display());
        ensure!(acquire(&url).is_err());
        ensure!(!database.exists());
        std::fs::write(&database, [])?;
        let owner = acquire(&url)?;
        drop(owner);
        Ok(())
    }

    #[tokio::test]
    async fn legacy_writer_and_checked_out_transaction_exclude_initial_owner() -> Result<()> {
        use sea_orm::TransactionTrait;
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("legacy.sqlite");
        let url = format!("sqlite://{}", database.display());
        let db = crate::db::connect(&url).await?;
        crate::db::run_migrations(&db).await?;
        ensure!(acquire(&url).is_err());
        // An independent ordinary writer may coexist, but no exclusive owner.
        let second = crate::db::connect(&url).await?;
        second.close().await?;
        let transaction = db.begin().await?;
        let closing = tokio::spawn(db.close());
        ensure!(acquire(&url).is_err());
        transaction.commit().await?;
        closing.await??;
        let owner = acquire(&url)?;
        ensure!(crate::db::connect(&url).await.is_err());
        drop(owner);
        Ok(())
    }

    #[tokio::test]
    async fn readonly_queries_preserve_legacy_data_in_an_owned_store() -> Result<()> {
        use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
        let directory = tempfile::tempdir()?;
        let database = directory.path().join("authority.sqlite");
        let url = format!("sqlite://{}", database.display());
        let owner = acquire(&url)?;
        let db = crate::db::connect_tenancy(&url, &owner).await?;
        crate::db::run_migrations(&db).await?;
        crate::auth::db::upsert_user(&db, "legacy-user").await?;
        let service = super::super::Service::open(db.clone(), Some(owner)).await?;
        let reader = crate::db::connect(&format!("{url}?mode=ro")).await?;
        let row = reader
            .query_one(Statement::from_string(
                DatabaseBackend::Sqlite,
                "SELECT id FROM users WHERE id='legacy-user'",
            ))
            .await?
            .context("legacy record was not readable")?;
        ensure!(row.try_get::<String>("", "id")? == "legacy-user");
        ensure!(
            reader
                .execute(Statement::from_string(
                    DatabaseBackend::Sqlite,
                    "DELETE FROM users",
                ))
                .await
                .is_err()
        );
        reader.close().await?;
        service.shutdown().await?;
        // Closing the actor does not abandon pools or transactions that remain
        // live elsewhere in the host.
        ensure!(acquire(&url).is_err());
        drop(service);
        db.close().await?;
        let next = acquire(&url)?;
        drop(next);
        // Disabling tenancy must not reopen the existing authority as legacy.
        ensure!(crate::db::connect(&url).await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn pool_reconnection_keeps_the_leased_path_after_alias_retargeting() -> Result<()> {
        use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
        let directory = tempfile::tempdir()?;
        let original = directory.path().join("original.sqlite");
        let alias = directory.path().join("alias.sqlite");
        let initial = crate::db::connect(&format!("sqlite://{}", original.display())).await?;
        initial.close().await?;
        std::os::unix::fs::symlink(&original, &alias)?;
        let pool = crate::db::connect(&format!("sqlite://{}", alias.display())).await?;
        pool.execute(Statement::from_string(
            DatabaseBackend::Sqlite,
            "CREATE TABLE path_probe (id INTEGER)",
        ))
        .await?;
        let protected = directory.path().join("protected.sqlite");
        let owner = acquire_path(&protected, true)?;
        let authority =
            crate::db::connect_tenancy(&format!("sqlite://{}", protected.display()), &owner)
                .await?;
        authority
            .execute(Statement::from_string(
                DatabaseBackend::Sqlite,
                "CREATE TABLE path_probe (id INTEGER)",
            ))
            .await?;
        std::fs::remove_file(&alias)?;
        std::os::unix::fs::symlink(&protected, &alias)?;
        // Close the physical connection while retaining the original pool.
        // Its next acquire must use the resolved filename, not the new alias.
        ensure!(matches!(
            pool,
            sea_orm::DatabaseConnection::SqlxSqlitePoolConnection(_)
        ));
        pool.get_sqlite_connection_pool()
            .acquire()
            .await?
            .close()
            .await?;
        pool.execute(Statement::from_string(
            DatabaseBackend::Sqlite,
            "INSERT INTO path_probe (id) VALUES (1)",
        ))
        .await?;
        let query = Statement::from_string(
            DatabaseBackend::Sqlite,
            "SELECT COUNT(*) AS count FROM path_probe",
        );
        let original_count = pool
            .query_one(query.clone())
            .await?
            .context("count missing")?
            .try_get::<i64>("", "count")?;
        let protected_count = authority
            .query_one(query)
            .await?
            .context("count missing")?
            .try_get::<i64>("", "count")?;
        ensure!(original_count == 1 && protected_count == 0);
        pool.close().await?;
        authority.close().await?;
        drop(owner);
        Ok(())
    }
}

#[cfg(all(test, unix))]
mod claim_tests {
    use super::*;
    #[tokio::test]
    async fn actual_connector_claim_is_one_way_across_lease_clones() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("authority.db");
        let bundle =
            crate::db::connect_owned_tenancy(&format!("sqlite://{}", path.display())).await?;
        let (db, lease, claim) = bundle.claim()?;
        let alias = lease.clone();
        ensure!(alias.claim().is_err());
        let mut changed = lease.clone();
        changed.path = root.path().join("different.db");
        ensure!(changed.claim().is_err());
        db.close().await?;
        ensure!(acquire_path(&path, false).is_err());
        drop((claim, lease, alias, changed));
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                match acquire_path(&path, false) {
                    Ok(next) => {
                        let claimed = next.claim()?;
                        drop(claimed);
                        return Ok::<_, anyhow::Error>(());
                    }
                    Err(error)
                        if matches!(
                            error.downcast_ref::<std::fs::TryLockError>(),
                            Some(std::fs::TryLockError::WouldBlock)
                        ) =>
                    {
                        tokio::task::yield_now().await
                    }
                    Err(error) => return Err(error),
                }
            }
        })
        .await??;
        Ok(())
    }
}

#[cfg(all(test, not(unix)))]
mod unsupported_claim_tests {
    use super::*;
    #[tokio::test]
    async fn native_recovery_connector_refuses_before_creating_non_unix_authority() -> Result<()> {
        let root = tempfile::tempdir()?;
        let path = root.path().join("unsupported-authority.db");
        let error = crate::db::connect_owned_tenancy(&format!("sqlite://{}", path.display()))
            .await
            .err()
            .context("non-Unix exclusive acquisition was accepted")?;
        ensure!(error.to_string().contains("Unix hosts only"));
        ensure!(
            std::fs::read_dir(root.path())?.next().is_none(),
            "unsupported profile created a database or ownership sidecar"
        );
        Ok(())
    }
}
