//! SQLite pool construction with a lifetime-bound file ownership lease.

use std::sync::Arc;

use anyhow::{Context, Result};
use sea_orm::sqlx::{ConnectOptions as _, Sqlite, sqlite::SqliteConnectOptions};
use sea_orm::{ConnectOptions, DatabaseConnection};

/// Queries still use SeaORM. Its underlying pool's lifecycle hook retains the
/// lease across every pool clone and checked-out transaction, including close
/// and cancellation. A close-event observer would release too early: that event
/// announces the start of closing, before active transactions have settled.
/// https://docs.rs/sqlx/0.8.6/sqlx/pool/struct.PoolOptions.html#method.after_connect
pub(super) async fn connect(
    url: &str,
    mut options: ConnectOptions,
    owner: Option<&crate::tenancy::ownership::Lease>,
) -> Result<(DatabaseConnection, bool)> {
    let source = url
        .strip_prefix("sqlite://")
        .or_else(|| url.strip_prefix("sqlite:"))
        .context("SQLite URL must have exactly one scheme prefix")?;
    anyhow::ensure!(
        !source.starts_with("sqlite:"),
        "repeated SQLite URI schemes are unsupported"
    );
    let mut sqlite = url
        .parse::<SqliteConnectOptions>()?
        .disable_statement_logging();
    let parameters = url.split_once('?').map_or("", |(_, query)| query);
    anyhow::ensure!(
        url::form_urlencoded::parse(parameters.as_bytes())
            .filter(|(key, _)| key == "mode")
            .count()
            <= 1,
        "SQLite URL has duplicate mode parameters"
    );
    let has_mode = |mode: &str| {
        url::form_urlencoded::parse(parameters.as_bytes())
            .any(|(key, value)| key == "mode" && value == mode)
    };
    let literal_memory = source.split('?').next() == Some(":memory:");
    anyhow::ensure!(
        literal_memory
            || !sqlite
                .get_filename()
                .as_os_str()
                .as_encoded_bytes()
                .starts_with(b"file:"),
        "SQLite URLs require a file path, not a nested file: URI"
    );
    let memory = literal_memory || has_mode("memory");
    let readonly = has_mode("ro");
    let lease = if let Some(owner) = owner {
        let resolved =
            crate::tenancy::ownership::resolve_path(sqlite.get_filename(), has_mode("rwc"))?;
        anyhow::ensure!(
            resolved == owner.path,
            "database path changed after acquiring authority ownership"
        );
        Some(owner.clone())
    } else if cfg!(unix) && !memory && !readonly {
        Some(crate::tenancy::ownership::acquire_writer(
            sqlite.get_filename(),
            has_mode("rwc"),
        )?)
    } else {
        None
    };
    if let Some(lease) = &lease {
        sqlite = sqlite.filename(&lease.path);
    } else if cfg!(unix) && !memory {
        let path = crate::tenancy::ownership::resolve_path(sqlite.get_filename(), has_mode("rwc"))?;
        sqlite = sqlite.filename(path);
    }
    if !memory && !readonly {
        check_file_format(&sqlite).await?;
    }
    // Preserve SeaORM's single-connection SQLite default.
    options.max_connections(1);
    let lease = lease.map(Arc::new);
    let mut pool_options = options.sqlx_pool_options::<Sqlite>();
    if memory {
        // The database lives only as long as its connection. SQLx's default
        // idle timeout and maximum lifetime would replace it with an empty one.
        // https://www.sqlite.org/inmemorydb.html
        pool_options = pool_options.idle_timeout(None).max_lifetime(None);
    }
    let pool = pool_options
        .after_connect(move |_, _| {
            let lease = lease.clone();
            Box::pin(async move {
                // Both the hook stored in PoolOptions and each in-flight
                // connection attempt retain the same lease.
                drop(lease);
                Ok(())
            })
        })
        .connect_with(sqlite)
        .await?;
    Ok((DatabaseConnection::from(pool), readonly))
}

/// Inspect an existing file before opening writable connections. SQLite can
/// create a WAL during connection setup, before the first catalog query. A
/// stopped file can be inspected without any journal files. A live or dirty
/// WAL may contain current state unavailable in the main file.
async fn check_file_format(sqlite: &SqliteConnectOptions) -> Result<()> {
    let path = sqlite.get_filename();
    if !path.try_exists()? {
        return Ok(());
    }

    let immutable = !has_wal(path)?;
    let inspected = inspect_read_only(sqlite, immutable).await;
    // If another writer started during the immutable probe, use SQLite's
    // journal-aware read-only view before deciding whether the role is valid.
    let inspected = if immutable && has_wal(path)? {
        inspect_read_only(sqlite, false).await
    } else {
        inspected
    };
    inspected.context("selecting current database format before opening it for writes")
}

async fn inspect_read_only(sqlite: &SqliteConnectOptions, immutable: bool) -> Result<()> {
    let pool = sea_orm::sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlite
                .clone()
                .read_only(true)
                .create_if_missing(false)
                .immutable(immutable),
        )
        .await?;
    let db = DatabaseConnection::from(pool);
    let inspected = super::store_format::inspect(&db).await;
    db.close().await?;
    inspected?;
    Ok(())
}

fn has_wal(path: &std::path::Path) -> std::io::Result<bool> {
    let mut journal = path.as_os_str().to_os_string();
    journal.push("-wal");
    std::path::Path::new(&journal).try_exists()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use sea_orm::ConnectionTrait as _;

    use super::*;

    #[tokio::test]
    async fn in_memory_databases_outlive_pool_expiry() -> Result<()> {
        // Limits that expire at once stand in for SQLx's defaults of 10 idle
        // minutes and 30 minutes in total.
        let expiry = Duration::from_millis(1);
        for url in [
            "sqlite::memory:",
            "sqlite://:memory:",
            "sqlite://pool-expiry?mode=memory",
        ] {
            let mut options = ConnectOptions::new(url);
            options.idle_timeout(expiry).max_lifetime(expiry);
            let (db, _) = connect(url, options, None).await?;
            db.execute_unprepared("CREATE TABLE kept (id INTEGER)")
                .await?;
            tokio::time::sleep(Duration::from_millis(50)).await;
            db.execute_unprepared("INSERT INTO kept (id) VALUES (1)")
                .await
                .with_context(|| format!("{url} lost its tables"))?;
            db.close().await?;
        }
        Ok(())
    }
}
