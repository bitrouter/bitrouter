//! Opt-in recovery of validated native or caller-format execution output.
//! The immutable commitment and bytes share the terminal receipt transaction.
use super::authority::Owner;
use crate::db::migration::execution_outputs::TABLE;
use crate::tenancy::receipts::owner::Identity;
use anyhow::{Result, ensure};
use axum::http::HeaderMap;
use bitrouter_ai::tenancy::identity::ExecutionId;
use chrono::Utc;
use sea_orm::{
    ConnectionTrait, DatabaseTransaction, Statement,
    sea_query::{Alias, Expr, Query},
};
use sha2::{Digest, Sha256};
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};

pub(super) const HEADER: &str = "bitrouter-retain-output";
const FORMAT: &str = "responses-ndjson-v1";
pub(super) const OUTPUT_FORMAT: &str = "execution-output-ndjson-v1";
const LIMIT: usize = 4 * 1024 * 1024;
const LIFETIME_MS: i64 = 15 * 60 * 1000;

pub(super) fn requested(headers: &HeaderMap) -> Option<bool> {
    let mut values = headers.get_all(HEADER).iter();
    match values.next() {
        None => Some(false),
        Some(value) if (value == FORMAT || value == OUTPUT_FORMAT) && values.next().is_none() => {
            Some(true)
        }
        _ => None,
    }
}

#[derive(Default)]
pub(in crate::tenancy) struct Capture {
    active: OnceLock<Mutex<Option<String>>>,
    sealed: OnceLock<Option<Log>>,
    caller_output: OnceLock<()>,
    terminal: AtomicBool,
}

pub(in crate::tenancy) struct Log {
    events: String,
    sha256: String,
}

impl Capture {
    pub(super) fn enable(&self) {
        self.active.get_or_init(|| Mutex::new(Some(String::new())));
    }

    pub(super) fn enable_output(&self) {
        self.caller_output.get_or_init(|| ());
        self.enable();
    }

    pub(super) fn push(&self, data: &str) {
        if self.caller_output.get().is_some() {
            return;
        }
        self.append(data);
    }

    pub(super) fn push_output(&self, output: &bitrouter_ai::executions::Output) {
        if self.caller_output.get().is_none() {
            return;
        }
        if let Ok(data) = serde_json::to_string(output) {
            self.append(&compact(&data));
            if output.terminal.is_some() {
                self.terminal.store(true, Ordering::Release);
            }
        } else if let Some(active) = self.active.get()
            && let Ok(mut slot) = active.lock()
        {
            *slot = None;
        }
    }

    fn append(&self, data: &str) {
        let Some(active) = self.active.get() else {
            return;
        };
        let Ok(mut slot) = active.lock() else { return };
        if let Some(events) = slot.as_mut() {
            if data.is_empty()
                || data.contains(['\r', '\n'])
                || events.len().saturating_add(data.len()) >= LIMIT
            {
                // Never publish a truncated prefix as a complete result.
                *slot = None;
                return;
            }
            events.push_str(data);
            events.push('\n');
        }
    }

    pub(in crate::tenancy) fn seal(&self, success: bool, events: u64, bytes: u64) {
        self.sealed.get_or_init(|| {
            let data = self.active.get()?.lock().ok()?.take()?;
            let complete = if self.caller_output.get().is_some() {
                self.terminal.load(Ordering::Acquire) && !data.is_empty()
            } else {
                events > 0
                    && bytes.checked_add(events)? == data.len() as u64
                    && data.lines().count() as u64 == events
            };
            if !success || !complete {
                return None;
            }
            Some(Log {
                sha256: digest(&data),
                events: data,
            })
        });
    }

    pub(in crate::tenancy) fn log(&self) -> Option<&Log> {
        self.sealed.get()?.as_ref()
    }
}

// RawValue preserves insignificant pretty-print whitespace. Remove only JSON
// whitespace outside strings, without parsing/rounding numeric tokens.
fn compact(json: &str) -> String {
    let mut result = String::with_capacity(json.len());
    let mut quoted = false;
    let mut escaped = false;
    for ch in json.chars() {
        if quoted {
            result.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = false;
            }
        } else if ch == '"' {
            quoted = true;
            result.push(ch);
        } else if !matches!(ch, ' ' | '\t' | '\r' | '\n') {
            result.push(ch);
        }
    }
    result
}

fn digest(data: &str) -> String {
    hex::encode(Sha256::digest(data.as_bytes()))
}

impl Log {
    pub(in crate::tenancy) fn bytes(&self) -> usize {
        self.events.len() + 512
    }

    pub(in crate::tenancy) async fn record(
        &self,
        tx: &DatabaseTransaction,
        identity: &Identity,
    ) -> Result<()> {
        let now = Utc::now().timestamp_millis();
        let backend = tx.get_database_backend();
        // Clear expired bodies in bounded batches. Expiry is enforced on reads
        // even if the installation has been idle since the last write.
        let cutoff = if backend == sea_orm::DatabaseBackend::Postgres {
            "$1"
        } else {
            "?"
        };
        tx.execute(Statement::from_sql_and_values(backend, format!(
            "UPDATE {TABLE} SET events=NULL,expires_ms=NULL WHERE (installation_id,tenant_id,internal_id) IN
             (SELECT installation_id,tenant_id,internal_id FROM {TABLE} WHERE expires_ms <= {cutoff} ORDER BY expires_ms LIMIT 4)"
        ), [now.into()])).await?;
        let insert = Query::insert()
            .into_table(Alias::new(TABLE))
            .columns(
                [
                    "installation_id",
                    "tenant_id",
                    "internal_id",
                    "sha256",
                    "expires_ms",
                    "events",
                ]
                .map(Alias::new),
            )
            .values([
                identity.installation.as_str().into(),
                identity.tenant.as_str().into(),
                identity.execution.as_str().into(),
                self.sha256.clone().into(),
                (now + LIFETIME_MS).into(),
                self.events.clone().into(),
            ])?
            .to_owned();
        ensure!(
            tx.execute(backend.build(&insert)).await?.rows_affected() == 1,
            "execution output insert failed"
        );
        Ok(())
    }
}

pub(super) struct Saved {
    pub(super) sha256: String,
    pub(super) events: Option<String>,
}

pub(super) async fn read(
    db: &impl ConnectionTrait,
    owner: &Owner,
    execution: &ExecutionId,
    with_body: bool,
) -> Result<Option<Saved>> {
    let mut query = Query::select();
    query
        .from(Alias::new(TABLE))
        .column(Alias::new("sha256"))
        .and_where(Expr::col(Alias::new("installation_id")).eq(owner.installation.as_str()))
        .and_where(Expr::col(Alias::new("tenant_id")).eq(owner.tenant.as_str()))
        .and_where(Expr::col(Alias::new("internal_id")).eq(execution.as_str()));
    if with_body {
        let length = if db.get_database_backend() == sea_orm::DatabaseBackend::Postgres {
            "octet_length(events)"
        } else {
            "length(CAST(events AS BLOB))"
        };
        query.expr_as(
            Expr::cust_with_values(
                format!(
                    "CASE WHEN expires_ms > {} AND {length} <= {LIMIT} THEN events END",
                    if db.get_database_backend() == sea_orm::DatabaseBackend::Postgres {
                        "$1"
                    } else {
                        "?"
                    }
                ),
                [Utc::now().timestamp_millis()],
            ),
            Alias::new("events"),
        );
    }
    let Some(row) = db
        .query_one(db.get_database_backend().build(&query))
        .await?
    else {
        return Ok(None);
    };
    let sha256: String = row.try_get("", "sha256")?;
    ensure!(
        sha256.len() == 64 && sha256.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid output commitment"
    );
    let events: Option<String> = if with_body {
        row.try_get("", "events")?
    } else {
        None
    };
    ensure!(
        events.as_ref().is_none_or(|data| digest(data) == sha256),
        "invalid stored output"
    );
    Ok(Some(Saved { sha256, events }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn caller_logs_preserve_numeric_tokens_and_string_whitespace() -> Result<()> {
        let data = "{\n \"data\": {\"choices\":[],\"extra\":9007199254740993.0,\"text\":\" a \\\" b \\n 雪 \"},\n \"terminal\":true\n}";
        let output: bitrouter_ai::executions::Output = serde_json::from_str(data)?;
        let capture = Capture::default();
        capture.enable_output();
        capture.push_output(&output);
        capture.seal(true, 17, 999);
        let log = capture
            .log()
            .ok_or_else(|| anyhow::anyhow!("pretty output was not retained"))?;
        assert_eq!(log.events.lines().count(), 1);
        assert!(log.events.contains("9007199254740993.0"));
        let original: serde_json::Value = serde_json::from_str(data)?;
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&log.events)?,
            original
        );
        Ok(())
    }
    #[test]
    fn only_complete_bounded_native_logs_can_be_sealed() {
        for (data, ok, count, len) in [
            ("{}", false, 1, 2),
            ("{}", true, 2, 2),
            ("{}", true, 1, 3),
            ("{}\n{}", true, 1, 5),
        ] {
            let c = Capture::default();
            c.enable();
            c.push(data);
            c.seal(ok, count, len);
            assert!(c.log().is_none());
        }
        let c = Capture::default();
        c.enable();
        c.push(&"x".repeat(LIMIT));
        c.push("{}");
        c.seal(true, 1, 2);
        assert!(c.log().is_none());
    }

    #[tokio::test]
    async fn upgrades_a_pre_output_database_without_retroactive_logs() -> Result<()> {
        use crate::db::{self, store_format};
        let db = db::connect("sqlite::memory:").await?;
        db::run_migrations(&db).await?;
        db.execute_unprepared(&format!(
            "DROP TABLE managed_file_execution_inputs; DROP TABLE managed_file_chunks; DROP TABLE managed_file_operations; DROP TABLE managed_file_usage; DROP TABLE managed_files; DROP TABLE {TABLE}; DROP TABLE {}; UPDATE seaql_migrations SET version='{}'",
            crate::db::migration::sandbox_containers::TABLE,
            store_format::PRE_OUTPUT_SQLITE
        ))
        .await?;
        ensure!(store_format::inspect(&db).await? == store_format::State::PreOutput);
        db::run_migrations(&db).await?;
        ensure!(store_format::inspect(&db).await? == store_format::State::Current);
        db.execute_unprepared(&format!("DROP TABLE {TABLE}"))
            .await?;
        ensure!(db::run_migrations(&db).await.is_err());
        Ok(())
    }

    #[cfg(feature = "db-postgres")]
    #[tokio::test]
    #[ignore = "requires a dedicated PostgreSQL migration database"]
    async fn postgres_output_rollback_and_expiry_preserve_the_commitment() -> Result<()> {
        use crate::db::migration::server_fixture::OwnedServer;
        use sea_orm::{DatabaseBackend, TransactionTrait};
        let fixture = OwnedServer::new(
            DatabaseBackend::Postgres,
            "BITROUTER_TEST_MIGRATION_DATABASE_URL",
        )
        .await?;
        let db = &fixture.database;
        let result = async {
            crate::db::run_migrations(db).await?;
            let mut identity = Identity {
                installation: "installation".try_into()?,
                tenant: "tenant".try_into()?,
                execution: "execution".try_into()?,
                principal: "principal".try_into()?,
                correlation: "correlation".try_into()?,
                revision: "configuration".try_into()?,
                named: true,
                ordered: None,
            };
            let data = "{}\n";
            let log = Log {
                events: data.into(),
                sha256: digest(data),
            };
            let tx = db.begin().await?;
            log.record(&tx, &identity).await?;
            tx.rollback().await?;
            // Reusing the same key proves the first transaction did not leak a row.
            let tx = db.begin().await?;
            log.record(&tx, &identity).await?;
            tx.commit().await?;
            db.execute_unprepared(&format!("UPDATE {TABLE} SET expires_ms=0"))
                .await?;
            identity.execution = "next".try_into()?;
            let tx = db.begin().await?;
            log.record(&tx, &identity).await?;
            tx.commit().await?;
            let row = db
                .query_one(Statement::from_string(
                    DatabaseBackend::Postgres,
                    format!("SELECT sha256,events FROM {TABLE} WHERE internal_id='execution'"),
                ))
                .await?
                .ok_or_else(|| anyhow::anyhow!("missing original commitment"))?;
            ensure!(
                row.try_get::<String>("", "sha256")? == log.sha256
                    && row.try_get::<Option<String>>("", "events")?.is_none()
            );
            Ok(())
        }
        .await;
        fixture.finish(result).await
    }
}
