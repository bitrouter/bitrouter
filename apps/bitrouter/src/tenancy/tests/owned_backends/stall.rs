//! Stall the live owner session without closing it, as a network pause would.
use super::*;
use sea_orm::{DatabaseBackend, DatabaseConnection, Statement};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Forwards TCP to PostgreSQL and withholds bytes in both directions while paused.
struct Proxy {
    address: std::net::SocketAddr,
    paused: tokio::sync::watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

impl Proxy {
    async fn start(upstream: String) -> Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let (paused, _) = tokio::sync::watch::channel(false);
        let gate = paused.clone();
        let task = tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let Ok(server) = tokio::net::TcpStream::connect(&upstream).await else {
                    continue;
                };
                let (client_read, client_write) = client.into_split();
                let (server_read, server_write) = server.into_split();
                tokio::spawn(pump(client_read, server_write, gate.subscribe()));
                tokio::spawn(pump(server_read, client_write, gate.subscribe()));
            }
        });
        Ok(Self {
            address,
            paused,
            task,
        })
    }

    fn pause(&self, paused: bool) {
        self.paused.send_replace(paused);
    }
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn pump(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    mut paused: tokio::sync::watch::Receiver<bool>,
) {
    let mut buffer = vec![0; 16 * 1024];
    loop {
        let Ok(read) = from.read(&mut buffer).await else {
            return;
        };
        if read == 0
            || paused.wait_for(|paused| !*paused).await.is_err()
            || to.write_all(&buffer[..read]).await.is_err()
        {
            return;
        }
    }
}

async fn pid(db: &DatabaseConnection) -> Result<i32> {
    db.query_one(Statement::from_string(
        DatabaseBackend::Postgres,
        "SELECT pg_backend_pid() AS pid",
    ))
    .await?
    .context("owned PostgreSQL session")?
    .try_get("", "pid")
    .map_err(Into::into)
}

async fn locked(admin: &DatabaseConnection, owner: i32) -> Result<bool> {
    let row = admin
        .query_one(Statement::from_sql_and_values(
            DatabaseBackend::Postgres,
            "SELECT count(*)::bigint AS locks FROM pg_catalog.pg_locks WHERE pid=$1 AND locktype='advisory' AND mode='ExclusiveLock' AND granted",
            [owner.into()],
        ))
        .await?
        .context("owned PostgreSQL advisory lock")?;
    Ok(row.try_get::<i64>("", "locks")? == 1)
}

pub(super) async fn exercise() -> Result<()> {
    let isolated = crate::db::migration::server_fixture::OwnedServer::new(
        DatabaseBackend::Postgres,
        "BITROUTER_TEST_MIGRATION_DATABASE_URL",
    )
    .await?;
    let outcome: Result<()> = async {
        let mut url = url::Url::parse(&isolated.url)?;
        let upstream = format!(
            "{}:{}",
            url.host_str().context("PostgreSQL fixture host")?,
            url.port().unwrap_or(5432)
        );
        let proxy = Proxy::start(upstream).await?;
        url.set_host(Some("127.0.0.1"))?;
        url.set_port(Some(proxy.address.port()))
            .map_err(|()| anyhow::anyhow!("proxy port rejected"))?;
        let owned = crate::db::connect_owned_tenancy(url.as_str()).await?;
        owned.migrate().await?;
        let owner = owned.owner();
        let db = owned.database().clone();
        let service =
            Service::open_owned_profile(owned, &Default::default(), &Default::default()).await?;
        let expected = pid(&db).await?;
        ensure!(locked(&isolated.database, expected).await?);

        // Each one-second monitor tick pings, so one ping waits over two seconds.
        proxy.pause(true);
        tokio::time::sleep(Duration::from_secs(4)).await;
        proxy.pause(false);
        let actual = tokio::time::timeout(crate::tenancy::MANAGEMENT_TIMEOUT, pid(&db))
            .await
            .context("owner session unavailable after the stall")??;
        tokio::time::sleep(Duration::from_millis(1500)).await;
        ensure!(
            actual == expected && !owner.lost().is_cancelled() && service.current().is_ok(),
            "a slow ping on the live owner session fenced ownership"
        );
        ensure!(locked(&isolated.database, expected).await?);

        // A session that never answers still fences after the bounded deadline.
        proxy.pause(true);
        tokio::time::timeout(Duration::from_secs(20), owner.lost().cancelled())
            .await
            .context("a stalled owner session was never fenced")?;
        proxy.pause(false);
        ensure!(service.current().is_err());
        let error = service
            .shutdown()
            .await
            .err()
            .context("shutdown after owner loss reported success")?;
        ensure!(
            error.to_string().contains("owner session was lost"),
            "unexpected owner-loss shutdown error: {error}"
        );
        service.stop.cancel();
        tokio::time::timeout(Duration::from_secs(5), db.close())
            .await
            .context("lost owner pool did not close")??;
        drop((service, owner, proxy));
        Ok(())
    }
    .await;
    isolated.finish(outcome).await
}
