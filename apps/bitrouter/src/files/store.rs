//! Atomic publication, quota reservation and owner-scoped reads.
use sea_orm::sea_query::{Alias, Expr, OnConflict, Order, Query, SimpleExpr};
use sea_orm::{ConnectionTrait, DatabaseConnection, DatabaseTransaction, TransactionTrait};
use serde::Serialize;
use sha2::{Digest, Sha256};

use super::{Error, Result};
use crate::config::files::FilesConfig;

const CHUNK: usize = 256 * 1024;
const FILES: &str = "managed_files";
const USAGE: &str = "managed_file_usage";
const OPERATIONS: &str = "managed_file_operations";
const CHUNKS: &str = "managed_file_chunks";

fn a(name: &str) -> Alias {
    Alias::new(name)
}
fn owner_id(owner: &str, id: &str) -> SimpleExpr {
    Expr::col(a("owner"))
        .eq(owner)
        .and(Expr::col(a("id")).eq(id))
}
fn active(now: i64) -> SimpleExpr {
    Expr::col(a("deleted_at")).is_null().and(
        Expr::col(a("expires_at"))
            .is_null()
            .or(Expr::col(a("expires_at")).gt(now)),
    )
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Metadata {
    pub id: String,
    pub filename: String,
    pub mime_type: String,
    pub bytes: i64,
    pub created_at: i64,
    pub expires_at: Option<i64>,
    pub(crate) digest: String,
    pub(crate) deleted_at: Option<i64>,
}

impl Metadata {
    fn decode(row: sea_orm::QueryResult) -> std::result::Result<Self, sea_orm::DbErr> {
        Ok(Self {
            id: row.try_get("", "id")?,
            filename: row.try_get("", "filename")?,
            mime_type: row.try_get("", "mime_type")?,
            bytes: row.try_get("", "bytes")?,
            created_at: row.try_get("", "created_at")?,
            expires_at: row.try_get("", "expires_at")?,
            digest: row.try_get("", "digest")?,
            deleted_at: row.try_get("", "deleted_at")?,
        })
    }
    pub(crate) fn live(&self) -> bool {
        self.deleted_at.is_none()
            && self
                .expires_at
                .is_none_or(|t| t > chrono::Utc::now().timestamp())
    }
}

#[derive(Clone)]
pub(crate) struct Store {
    pub db: DatabaseConnection,
    config: FilesConfig,
}

pub(crate) struct Upload<'a> {
    pub filename: &'a str,
    pub mime: &'a str,
    pub data: &'a [u8],
    pub expires: Option<i64>,
    /// Already bound to the public API dialect.
    pub key: Option<&'a str>,
}

/// A deterministic prefix of eligible rows, retained through reservation and commit.
pub(crate) struct Maintenance {
    rows: Vec<(String, Metadata)>,
}
impl Maintenance {
    pub(crate) fn encoded_bytes(&self) -> usize {
        8192 + self
            .rows
            .iter()
            .map(|(_, meta)| {
                8192 + if meta.deleted_at.is_none() {
                    meta.bytes as usize
                } else {
                    0
                }
            })
            .sum::<usize>()
    }
    pub(crate) fn reduce(&mut self) -> bool {
        if self.rows.len() <= 1 {
            return false;
        }
        self.rows.truncate(self.rows.len().div_ceil(2));
        true
    }
}

impl Store {
    pub(crate) async fn validate_manifest(
        tx: &DatabaseTransaction,
        manifest: &super::input::Manifest,
    ) -> Result<()> {
        let lock = Query::update()
            .table(a(USAGE))
            .value(a("bytes"), Expr::col(a("bytes")))
            .and_where(Expr::col(a("scope")).eq("instance"))
            .to_owned();
        tx.execute(tx.get_database_backend().build(&lock)).await?;
        for expected in &manifest.files {
            let meta = Self::lookup(tx, &manifest.owner, &expected.id).await?;
            if !meta.live() {
                return Err(Error::missing());
            }
            if meta.digest != expected.digest
                || meta.bytes != expected.bytes
                || meta.mime_type != expected.mime_type
                || meta.filename != expected.filename
            {
                return Err(Error::unavailable());
            }
        }
        Ok(())
    }
    pub fn new(db: DatabaseConnection, config: FilesConfig) -> Self {
        Self { db, config }
    }

    async fn lookup(db: &impl ConnectionTrait, owner: &str, id: &str) -> Result<Metadata> {
        let q = Query::select()
            .column(sea_orm::sea_query::Asterisk)
            .from(a(FILES))
            .and_where(owner_id(owner, id))
            .to_owned();
        db.query_one(db.get_database_backend().build(&q))
            .await?
            .map(Metadata::decode)
            .transpose()?
            .ok_or_else(Error::missing)
    }

    pub async fn metadata(&self, owner: &str, id: &str) -> Result<Metadata> {
        let meta = Self::lookup(&self.db, owner, id).await?;
        if !meta.live() {
            return Err(Error::missing());
        }
        Ok(meta)
    }

    async fn reserve(
        &self,
        tx: &DatabaseTransaction,
        scope: &str,
        bytes: i64,
        max_bytes: u64,
        max_files: u64,
    ) -> Result<()> {
        let backend = tx.get_database_backend();
        let q = Query::insert()
            .into_table(a(USAGE))
            .columns([a("scope"), a("bytes"), a("files")])
            .values([scope.into(), 0_i64.into(), 0_i64.into()])
            .map_err(|_| Error::unavailable())?
            .on_conflict(OnConflict::column(a("scope")).do_nothing().to_owned())
            .to_owned();
        tx.execute(backend.build(&q)).await?;
        let q = Query::update()
            .table(a(USAGE))
            .value(a("bytes"), Expr::col(a("bytes")).add(bytes))
            .value(a("files"), Expr::col(a("files")).add(1_i64))
            .and_where(Expr::col(a("scope")).eq(scope))
            .and_where(Expr::col(a("bytes")).lte(max_bytes as i64 - bytes))
            .and_where(Expr::col(a("files")).lt(max_files as i64))
            .to_owned();
        if tx.execute(backend.build(&q)).await?.rows_affected() != 1 {
            return Err(Error::capacity());
        }
        Ok(())
    }

    pub async fn upload(&self, owner: &str, input: Upload<'_>) -> Result<Metadata> {
        let tx = self.db.begin().await?;
        let meta = self.upload_on(&tx, owner, input).await?;
        tx.commit().await?;
        Ok(meta)
    }

    pub(crate) async fn upload_on(
        &self,
        tx: &DatabaseTransaction,
        owner: &str,
        input: Upload<'_>,
    ) -> Result<Metadata> {
        let digest = hex::encode(Sha256::digest(input.data));
        let fingerprint = hex::encode(Sha256::digest(
            serde_json::to_vec(&(input.filename, input.mime, &digest, input.expires))
                .map_err(|_| Error::invalid())?,
        ));
        let key = input
            .key
            .map(|key| hex::encode(Sha256::digest(key.as_bytes())));
        let now = chrono::Utc::now().timestamp();
        // A bounded global counter is also the cross-process publication lock.
        // Reserve before checking the idempotency record to serialize equal keys.
        let q = Query::insert()
            .into_table(a(USAGE))
            .columns([a("scope"), a("bytes"), a("files")])
            .values(["instance".into(), 0_i64.into(), 0_i64.into()])
            .map_err(|_| Error::unavailable())?
            .on_conflict(OnConflict::column(a("scope")).do_nothing().to_owned())
            .to_owned();
        tx.execute(tx.get_database_backend().build(&q)).await?;
        let q = Query::update()
            .table(a(USAGE))
            .value(a("bytes"), Expr::col(a("bytes")))
            .and_where(Expr::col(a("scope")).eq("instance"))
            .to_owned();
        tx.execute(tx.get_database_backend().build(&q)).await?;
        if let Some(key) = &key {
            let q = Query::select()
                .column(sea_orm::sea_query::Asterisk)
                .from(a(OPERATIONS))
                .and_where(Expr::col(a("owner")).eq(owner))
                .and_where(Expr::col(a("key_digest")).eq(key))
                .to_owned();
            if let Some(row) = tx.query_one(tx.get_database_backend().build(&q)).await? {
                let created: i64 = row.try_get("", "created_at")?;
                if created + 86400 > now {
                    if row.try_get::<String>("", "fingerprint")? != fingerprint {
                        return Err(Error::new(
                            http::StatusCode::CONFLICT,
                            "idempotency_conflict",
                        ));
                    }
                    let old =
                        Self::lookup(tx, owner, &row.try_get::<String>("", "file_id")?).await?;
                    return if old.live() {
                        Ok(old)
                    } else {
                        Err(Error::new(http::StatusCode::GONE, "file_gone"))
                    };
                }
                let q = Query::delete()
                    .from_table(a(OPERATIONS))
                    .and_where(Expr::col(a("owner")).eq(owner))
                    .and_where(Expr::col(a("key_digest")).eq(key))
                    .to_owned();
                tx.execute(tx.get_database_backend().build(&q)).await?;
            }
        }
        self.reserve(
            tx,
            "instance",
            input.data.len() as i64,
            self.config.instance_bytes,
            self.config.instance_files,
        )
        .await?;
        self.reserve(
            tx,
            &format!("owner:{owner}"),
            input.data.len() as i64,
            self.config.owner_bytes,
            self.config.owner_files,
        )
        .await?;
        let meta = Metadata {
            id: format!("file_br_{}", uuid::Uuid::new_v4().simple()),
            filename: input.filename.into(),
            mime_type: input.mime.into(),
            bytes: input.data.len() as i64,
            digest,
            created_at: now,
            expires_at: input.expires.map(|seconds| now + seconds),
            deleted_at: None,
        };
        let q = Query::insert()
            .into_table(a(FILES))
            .columns([
                a("owner"),
                a("id"),
                a("filename"),
                a("mime_type"),
                a("bytes"),
                a("digest"),
                a("created_at"),
                a("expires_at"),
            ])
            .values([
                owner.into(),
                meta.id.clone().into(),
                meta.filename.clone().into(),
                meta.mime_type.clone().into(),
                meta.bytes.into(),
                meta.digest.clone().into(),
                now.into(),
                meta.expires_at.into(),
            ])
            .map_err(|_| Error::unavailable())?
            .to_owned();
        tx.execute(tx.get_database_backend().build(&q)).await?;
        for (sequence, chunk) in input.data.chunks(CHUNK).enumerate() {
            let q = Query::insert()
                .into_table(a(CHUNKS))
                .columns([a("owner"), a("file_id"), a("sequence"), a("body")])
                .values([
                    owner.into(),
                    meta.id.clone().into(),
                    (sequence as i32).into(),
                    chunk.to_vec().into(),
                ])
                .map_err(|_| Error::unavailable())?
                .to_owned();
            tx.execute(tx.get_database_backend().build(&q)).await?;
        }
        if let Some(key) = key {
            let q = Query::insert()
                .into_table(a(OPERATIONS))
                .columns([
                    a("owner"),
                    a("key_digest"),
                    a("fingerprint"),
                    a("file_id"),
                    a("created_at"),
                ])
                .values([
                    owner.into(),
                    key.into(),
                    fingerprint.into(),
                    meta.id.clone().into(),
                    now.into(),
                ])
                .map_err(|_| Error::unavailable())?
                .to_owned();
            tx.execute(tx.get_database_backend().build(&q)).await?;
        }
        // On an uncertain commit never create another file in this call. A
        // caller retry with the same key resolves the original publication.
        Ok(meta)
    }

    pub async fn content(&self, owner: &str, id: &str) -> Result<(Metadata, Vec<u8>)> {
        let tx = if self.db.get_database_backend() == sea_orm::DatabaseBackend::Postgres {
            self.db
                .begin_with_config(
                    Some(sea_orm::IsolationLevel::RepeatableRead),
                    Some(sea_orm::AccessMode::ReadOnly),
                )
                .await?
        } else {
            self.db.begin().await?
        };
        let meta = Self::lookup(&tx, owner, id).await?;
        if !meta.live() {
            return Err(Error::missing());
        }
        if meta.bytes < 1 || meta.bytes as u64 > 32 * 1024 * 1024 {
            return Err(Error::unavailable());
        }
        let mut data = Vec::with_capacity(meta.bytes as usize);
        let mut digest = Sha256::new();
        // Fetch one bounded chunk per query; no unbounded ORM result allocation.
        for sequence in 0..(meta.bytes as usize).div_ceil(CHUNK) {
            let q = Query::select()
                .columns([a("body")])
                .from(a(CHUNKS))
                .and_where(Expr::col(a("owner")).eq(owner))
                .and_where(Expr::col(a("file_id")).eq(id))
                .and_where(Expr::col(a("sequence")).eq(sequence as i32))
                .to_owned();
            let row = tx
                .query_one(tx.get_database_backend().build(&q))
                .await?
                .ok_or_else(Error::unavailable)?;
            let chunk: Vec<u8> = row.try_get("", "body")?;
            let expected = CHUNK.min(meta.bytes as usize - data.len());
            if chunk.len() != expected {
                return Err(Error::unavailable());
            }
            digest.update(&chunk);
            data.extend(chunk);
        }
        if hex::encode(digest.finalize()) != meta.digest {
            return Err(Error::unavailable());
        }
        tx.commit().await?;
        Ok((meta, data))
    }

    pub async fn list(
        &self,
        owner: &str,
        after: Option<&str>,
        descending: bool,
        limit: u64,
    ) -> Result<Vec<Metadata>> {
        let mut q = Query::select()
            .column(sea_orm::sea_query::Asterisk)
            .from(a(FILES))
            .and_where(Expr::col(a("owner")).eq(owner))
            .and_where(active(chrono::Utc::now().timestamp()))
            .to_owned();
        if let Some(id) = after {
            let cursor = Self::lookup(&self.db, owner, id).await?;
            let compare = |column: &str, value: sea_orm::Value| {
                if descending {
                    Expr::col(a(column)).lt(value)
                } else {
                    Expr::col(a(column)).gt(value)
                }
            };
            q.and_where(
                compare("created_at", cursor.created_at.into()).or(Expr::col(a("created_at"))
                    .eq(cursor.created_at)
                    .and(compare("id", cursor.id.into()))),
            );
        }
        let order = if descending { Order::Desc } else { Order::Asc };
        q.order_by(a("created_at"), order.clone())
            .order_by(a("id"), order)
            .limit(limit);
        self.db
            .query_all(self.db.get_database_backend().build(&q))
            .await?
            .into_iter()
            .map(|row| Metadata::decode(row).map_err(Error::from))
            .collect()
    }

    pub async fn delete(&self, owner: &str, id: &str) -> Result<()> {
        let tx = self.db.begin().await?;
        self.delete_on(&tx, owner, id).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn delete_on(
        &self,
        tx: &DatabaseTransaction,
        owner: &str,
        id: &str,
    ) -> Result<()> {
        let lock = Query::update()
            .table(a(USAGE))
            .value(a("bytes"), Expr::col(a("bytes")))
            .and_where(Expr::col(a("scope")).eq("instance"))
            .to_owned();
        tx.execute(tx.get_database_backend().build(&lock)).await?;
        let now = chrono::Utc::now().timestamp();
        let q = Query::update()
            .table(a(FILES))
            .value(a("deleted_at"), now)
            .and_where(owner_id(owner, id))
            .and_where(active(now))
            .to_owned();
        if tx
            .execute(tx.get_database_backend().build(&q))
            .await?
            .rows_affected()
            != 1
        {
            return Err(Error::missing());
        }
        let meta = Self::lookup(tx, owner, id).await?;
        let q = Query::delete()
            .from_table(a(CHUNKS))
            .and_where(Expr::col(a("owner")).eq(owner))
            .and_where(Expr::col(a("file_id")).eq(id))
            .to_owned();
        tx.execute(tx.get_database_backend().build(&q)).await?;
        for scope in ["instance".to_owned(), format!("owner:{owner}")] {
            let q = Query::update()
                .table(a(USAGE))
                .value(a("bytes"), Expr::col(a("bytes")).sub(meta.bytes))
                .and_where(Expr::col(a("scope")).eq(scope))
                .to_owned();
            tx.execute(tx.get_database_backend().build(&q)).await?;
        }
        Ok(())
    }

    /// Bound each cleanup write by bytes as well as record count.
    pub(crate) async fn maintenance_batch(&self, now: i64) -> Result<Maintenance> {
        let q = Query::select()
            .column(sea_orm::sea_query::Asterisk)
            .from(a(FILES))
            .and_where(
                Expr::col(a("deleted_at"))
                    .lt(now - 86400)
                    .or(Expr::col(a("deleted_at"))
                        .is_null()
                        .and(Expr::col(a("expires_at")).lte(now))),
            )
            .order_by(a("created_at"), Order::Asc)
            .order_by(a("owner"), Order::Asc)
            .order_by(a("id"), Order::Asc)
            .limit(32)
            .to_owned();
        let mut batch = Maintenance { rows: Vec::new() };
        let mut original_bytes = 0_usize;
        for row in self
            .db
            .query_all(self.db.get_database_backend().build(&q))
            .await?
        {
            let owner = row.try_get("", "owner")?;
            let meta = Metadata::decode(row)?;
            let bytes = if meta.deleted_at.is_none() {
                usize::try_from(meta.bytes).map_err(|_| Error::unavailable())?
            } else {
                0
            };
            if original_bytes + bytes > 32 * 1024 * 1024 {
                break;
            }
            original_bytes += bytes;
            batch.rows.push((owner, meta));
        }
        Ok(batch)
    }

    pub async fn maintain(&self) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        let batch = self.maintenance_batch(now).await?;
        let tx = self.db.begin().await?;
        self.maintain_on(&tx, now, &batch).await?;
        tx.commit().await?;
        Ok(())
    }

    pub(crate) async fn maintain_on(
        &self,
        tx: &DatabaseTransaction,
        now: i64,
        batch: &Maintenance,
    ) -> Result<()> {
        let lock = Query::update()
            .table(a(USAGE))
            .value(a("bytes"), Expr::col(a("bytes")))
            .and_where(Expr::col(a("scope")).eq("instance"))
            .to_owned();
        tx.execute(tx.get_database_backend().build(&lock)).await?;
        for (owner, expected) in &batch.rows {
            let id = &expected.id;
            let meta = match Self::lookup(tx, owner, id).await {
                Ok(meta) => meta,
                Err(error) if error.status == http::StatusCode::NOT_FOUND => continue,
                Err(error) => return Err(error),
            };
            // A concurrent ordinary-mode delete only reduces the reserved work.
            if meta.bytes != expected.bytes {
                return Err(Error::unavailable());
            }
            if meta.deleted_at.is_some_and(|t| t < now - 86400) {
                let q = Query::delete()
                    .from_table(a(OPERATIONS))
                    .and_where(Expr::col(a("owner")).eq(owner.as_str()))
                    .and_where(Expr::col(a("file_id")).eq(id.as_str()))
                    .to_owned();
                tx.execute(tx.get_database_backend().build(&q)).await?;
                let q = Query::delete()
                    .from_table(a(FILES))
                    .and_where(owner_id(owner, id))
                    .to_owned();
                tx.execute(tx.get_database_backend().build(&q)).await?;
                for scope in ["instance".to_owned(), format!("owner:{owner}")] {
                    let q = Query::update()
                        .table(a(USAGE))
                        .value(a("files"), Expr::col(a("files")).sub(1_i64))
                        .and_where(Expr::col(a("scope")).eq(scope))
                        .to_owned();
                    tx.execute(tx.get_database_backend().build(&q)).await?;
                }
            } else if meta.deleted_at.is_none() && meta.expires_at.is_some_and(|t| t <= now) {
                let q = Query::update()
                    .table(a(FILES))
                    .value(a("deleted_at"), now)
                    .and_where(owner_id(owner, id))
                    .to_owned();
                tx.execute(tx.get_database_backend().build(&q)).await?;
                let q = Query::delete()
                    .from_table(a(CHUNKS))
                    .and_where(Expr::col(a("owner")).eq(owner.as_str()))
                    .and_where(Expr::col(a("file_id")).eq(id.as_str()))
                    .to_owned();
                tx.execute(tx.get_database_backend().build(&q)).await?;
                for scope in ["instance".to_owned(), format!("owner:{owner}")] {
                    let q = Query::update()
                        .table(a(USAGE))
                        .value(a("bytes"), Expr::col(a("bytes")).sub(meta.bytes))
                        .and_where(Expr::col(a("scope")).eq(scope))
                        .to_owned();
                    tx.execute(tx.get_database_backend().build(&q)).await?;
                }
            }
        }
        Ok(())
    }
}
