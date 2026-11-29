//! Group independent writes on the local SQLite pool and acknowledge commits.

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use sea_orm::sqlx::{self, Connection, Sqlite, SqliteConnection, SqlitePool};
use sea_orm::{DatabaseConnection, DbErr, RuntimeErr, Statement, sea_query::Values};
use sea_query_binder::SqlxValues;
use tokio::sync::{mpsc, oneshot};

const BATCH_SIZE: usize = 32;
const BATCH_DELAY: Duration = Duration::from_millis(1);
const QUEUE_CAPACITY: usize = 512;

#[derive(Clone)]
pub(crate) struct Writer(Arc<Inner>);

struct Inner {
    pool: SqlitePool,
    queue: OnceLock<mpsc::Sender<Write>>,
}

struct Write {
    statement: Statement,
    reply: oneshot::Sender<Result<u64, DbErr>>,
}

impl Writer {
    pub(crate) fn for_local_pool(db: &DatabaseConnection) -> Option<Self> {
        // Recovery reads must follow any statement already dispatched by the
        // writer, including when the caller awaiting its result was cancelled.
        (matches!(db, DatabaseConnection::SqlxSqlitePoolConnection(_))
            && db
                .get_sqlite_connection_pool()
                .options()
                .get_max_connections()
                == 1)
            .then(|| {
                Self(Arc::new(Inner {
                    pool: db.get_sqlite_connection_pool().clone(),
                    queue: OnceLock::new(),
                }))
            })
    }

    fn start(pool: SqlitePool) -> mpsc::Sender<Write> {
        let (send, mut receive) = mpsc::channel(QUEUE_CAPACITY);
        tokio::spawn(async move {
            let mut batch = Vec::with_capacity(BATCH_SIZE);
            while receive.recv_many(&mut batch, BATCH_SIZE).await != 0 {
                if batch.len() < BATCH_SIZE {
                    tokio::time::sleep(BATCH_DELAY).await;
                    while batch.len() < BATCH_SIZE {
                        let Ok(next) = receive.try_recv() else { break };
                        batch.push(next);
                    }
                }
                flush(&pool, &mut batch).await;
            }
        });
        send
    }

    pub(crate) async fn execute(&self, statement: Statement) -> Result<u64, DbErr> {
        let (reply, written) = oneshot::channel();
        self.0
            .queue
            .get_or_init(|| Self::start(self.0.pool.clone()))
            .send(Write { statement, reply })
            .await
            .map_err(|_| DbErr::Custom("SQLite writer closed".to_owned()))?;
        written
            .await
            .map_err(|_| DbErr::Custom("SQLite writer dropped its result".to_owned()))?
    }
}

struct WriteFailure {
    error: DbErr,
    /// An individual statement that failed in a confirmed rollback.
    rolled_back_at: Option<usize>,
}

impl From<sqlx::Error> for WriteFailure {
    fn from(error: sqlx::Error) -> Self {
        Self {
            error: DbErr::Exec(RuntimeErr::SqlxError(error)),
            rolled_back_at: None,
        }
    }
}

async fn commit(pool: &SqlitePool, batch: &[Write]) -> Result<Vec<u64>, WriteFailure> {
    let mut connection = pool.acquire().await?;
    let result = commit_on(&mut connection, batch).await;
    if result.is_err()
        && connection.is_in_transaction()
        && (connection.ping().await.is_err() || connection.is_in_transaction())
    {
        // A consuming SQLx transaction queues rollback on drop. After that
        // command runs, an open transaction or stale transaction depth makes
        // this connection unsafe for a compensating read or a new transaction.
        // https://docs.rs/sqlx/0.8.6/sqlx/pool/struct.PoolConnection.html#method.close_on_drop
        connection.close_on_drop();
    }
    result
}

async fn commit_on(
    connection: &mut SqliteConnection,
    batch: &[Write],
) -> Result<Vec<u64>, WriteFailure> {
    // Acknowledging a released savepoint as a durable commit would let the
    // caller publish success while the enclosing transaction can roll back.
    // SQLx opens a savepoint when this connection already has a transaction.
    // The exclusive borrow keeps its transaction depth stable until begin.
    // https://docs.rs/sqlx/0.8.6/sqlx/trait.Connection.html#method.begin
    if connection.is_in_transaction() {
        return Err(sqlx::Error::InvalidSavePointStatement.into());
    }
    let mut transaction = connection.begin().await?;
    let mut affected = Vec::with_capacity(batch.len());
    for (index, write) in batch.iter().enumerate() {
        // Check after acquiring the single SQLite connection. If the caller
        // drops after this point, its compensating read follows this transaction.
        if write.reply.is_closed() {
            affected.push(0);
            continue;
        }
        // Use SeaORM's SQLite value binder with the statement from its builder.
        // https://docs.rs/sea-orm/1.1.20/src/sea_orm/driver/sqlx_sqlite.rs.html
        let values = write
            .statement
            .values
            .clone()
            .unwrap_or_else(|| Values(Vec::new()));
        let result = sqlx::query_with::<Sqlite, _>(&write.statement.sql, SqlxValues(values))
            .execute(&mut *transaction)
            .await;
        match result {
            Ok(result) => affected.push(result.rows_affected()),
            Err(error) => {
                // Some SQLite errors end the entire transaction. Never execute
                // another member until rollback is confirmed.
                // https://sqlite.org/lang_transaction.html#response_to_errors_within_a_transaction
                return Err(match transaction.rollback().await {
                    Ok(()) => WriteFailure {
                        error: DbErr::Exec(RuntimeErr::SqlxError(error)),
                        rolled_back_at: Some(index),
                    },
                    Err(rollback) => WriteFailure {
                        error: DbErr::Custom(format!("{error}; SQLite batch rollback: {rollback}")),
                        rolled_back_at: None,
                    },
                });
            }
        }
    }
    transaction.commit().await?;
    Ok(affected)
}

async fn flush(pool: &SqlitePool, batch: &mut Vec<Write>) {
    // SQLite WAL synchronizes each FULL-mode commit. Share that sync across
    // requests and preserve the database's existing durability setting.
    // https://sqlite.org/wal.html#performance_considerations
    match commit(pool, batch).await {
        Ok(affected) => {
            for (write, rows) in batch.drain(..).zip(affected) {
                drop(write.reply.send(Ok(rows)));
            }
        }
        Err(WriteFailure {
            error,
            rolled_back_at: Some(failed),
        }) => {
            let mut error = Some(error);
            for (index, write) in batch.drain(..).enumerate() {
                let result = if index == failed {
                    Err(error.take().unwrap_or_else(|| {
                        DbErr::Custom("SQLite batch statement failed".to_owned())
                    }))
                } else {
                    // A confirmed rollback lets unrelated writes make progress
                    // even if one member conflicts with an existing row.
                    commit(pool, std::slice::from_ref(&write))
                        .await
                        .map_err(|failure| failure.error)
                        .and_then(|affected| {
                            affected.into_iter().next().ok_or_else(|| {
                                DbErr::Custom("SQLite batch write has no result".to_owned())
                            })
                        })
                };
                drop(write.reply.send(result));
            }
        }
        Err(WriteFailure { error, .. }) => {
            // A failed commit can be ambiguous. Let each caller resolve its
            // own ownership using the existing generation checks.
            let message = error.to_string();
            for write in batch.drain(..) {
                drop(write.reply.send(Err(DbErr::Custom(message.clone()))));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::{ConnectionTrait, DatabaseBackend::Sqlite};

    #[tokio::test]
    async fn a_batch_requires_a_top_level_transaction() -> anyhow::Result<()> {
        let db = crate::db::connect("sqlite::memory:").await?;
        let mut connection = db.get_sqlite_connection_pool().acquire().await?;
        let mut enclosing = connection.begin().await?;
        let result = commit_on(&mut enclosing, &[]).await;
        assert!(matches!(
            result,
            Err(WriteFailure {
                error: DbErr::Exec(RuntimeErr::SqlxError(
                    sqlx::Error::InvalidSavePointStatement
                )),
                rolled_back_at: None,
            })
        ));
        enclosing.rollback().await?;
        Ok(())
    }

    #[tokio::test]
    async fn a_failed_statement_preserves_unrelated_writes_and_skips_cancelled_writes()
    -> anyhow::Result<()> {
        let db = crate::db::connect("sqlite::memory:").await?;
        db.execute(Statement::from_string(
            Sqlite,
            "CREATE TABLE test_batch (id INTEGER PRIMARY KEY)",
        ))
        .await?;
        let mut batch = Vec::new();
        let mut receipts = Vec::new();
        for id in [1, 1, 2, 3] {
            let (reply, receipt) = oneshot::channel();
            batch.push(Write {
                statement: Statement::from_sql_and_values(
                    Sqlite,
                    "INSERT INTO test_batch (id) VALUES (?)",
                    [id.into()],
                ),
                reply,
            });
            receipts.push(receipt);
        }
        drop(receipts.pop());

        flush(db.get_sqlite_connection_pool(), &mut batch).await;
        for (receipt, success) in receipts.into_iter().zip([true, false, true]) {
            assert_eq!(receipt.await?.is_ok(), success);
        }
        let rows = db
            .query_all(Statement::from_string(
                Sqlite,
                "SELECT id FROM test_batch ORDER BY id",
            ))
            .await?
            .into_iter()
            .map(|row| row.try_get_by_index::<i32>(0))
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(rows, [1, 2]);
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_automatic_rollback_does_not_leave_a_stale_transaction() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let database = format!(
            "sqlite://{}?mode=rwc",
            directory.path().join("batch.db").display()
        );
        let db = crate::db::connect(&database).await?;
        db.execute(Statement::from_string(
            Sqlite,
            "CREATE TABLE test_batch (id INTEGER PRIMARY KEY)",
        ))
        .await?;
        db.execute(Statement::from_string(
            Sqlite,
            "CREATE TRIGGER abort_test_write BEFORE INSERT ON test_batch WHEN NEW.id = 1
             BEGIN SELECT RAISE(ROLLBACK, 'abort whole transaction'); END",
        ))
        .await?;
        let writer = Writer::for_local_pool(&db)
            .ok_or_else(|| anyhow::anyhow!("expected a single-connection SQLite pool"))?;
        let insert = |id: i32| {
            Statement::from_sql_and_values(
                Sqlite,
                "INSERT INTO test_batch (id) VALUES (?)",
                [id.into()],
            )
        };

        assert!(writer.execute(insert(1)).await.is_err());
        assert_eq!(writer.execute(insert(2)).await?, 1);
        let independent = sea_orm::Database::connect(database).await?;
        let row = independent
            .query_one(Statement::from_string(Sqlite, "SELECT id FROM test_batch"))
            .await?
            .ok_or_else(|| anyhow::anyhow!("successful batch was not committed"))?;
        assert_eq!(row.try_get_by_index::<i32>(0)?, 2);
        Ok(())
    }
}
