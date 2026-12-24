//! Managed Files participate in the same fenced writer as authority commands.
use super::{
    Service, actor,
    error::Failure,
    executions::authority::{Operation, Owner},
    transaction::Control,
};
use crate::files::{
    self,
    input::{Manifest, Resolved, Resolver},
    store::{Metadata, Store, Upload},
};
use axum::http::HeaderMap;
use bitrouter_ai::{tenancy::operation::ErrorCode, types::Prompt};
use std::{sync::Arc, time::Duration};
use tokio::{
    sync::{OwnedSemaphorePermit, oneshot},
    time::Instant,
};

pub(super) struct Job {
    owner: Option<Arc<Owner>>,
    store: Store,
    action: Action,
    _permit: OwnedSemaphorePermit,
    pub(super) deadline: Instant,
    pub(super) reply: oneshot::Sender<Result<files::Result<Option<Metadata>>, Failure>>,
}

enum Action {
    Upload {
        filename: String,
        mime: String,
        data: Vec<u8>,
        expires: Option<i64>,
        key: Option<String>,
    },
    Delete(String),
    Maintain(i64),
}

impl Owner {
    pub(in crate::tenancy) fn file_key(&self) -> files::Result<String> {
        serde_json::to_string(&(&self.installation, &self.tenant, &self.principal))
            .map(|key| format!("tenant:{key}"))
            .map_err(|_| files::Error::unavailable())
    }
}

impl Service {
    pub(crate) fn files_database(&self) -> sea_orm::DatabaseConnection {
        self.db.clone()
    }
    pub(crate) fn configure_files(&self, resolver: Arc<Resolver>) -> anyhow::Result<()> {
        self.files
            .set(resolver)
            .map_err(|_| anyhow::anyhow!("Files already configured"))
    }
    pub(crate) async fn file_owner(
        &self,
        headers: &HeaderMap,
        write: bool,
    ) -> files::Result<String> {
        Owner::resolve(
            self,
            headers,
            if write {
                Operation::FilesWrite
            } else {
                Operation::FilesRead
            },
        )
        .await?
        .file_key()
    }
    pub(crate) async fn prepare_http_files(
        &self,
        headers: &HeaderMap,
        input: &mut crate::gateway::pipeline::types::PipelineInput,
        chat: bool,
    ) -> files::Result<Option<Resolved>> {
        let crate::gateway::pipeline::types::PipelineInput::Generation(prompt) = input else {
            return Ok(None);
        };
        if !files::input::has_references(prompt) {
            return Ok(None);
        }
        let owner = Arc::new(Owner::resolve(self, headers, Operation::FilesRead).await?);
        self.prepare_files(&owner, prompt, chat).await
    }
    async fn file_command(
        &self,
        headers: Option<&HeaderMap>,
        action: Action,
    ) -> files::Result<Option<Metadata>> {
        let runtime = self.files.get().ok_or_else(files::Error::unavailable)?;
        let permit = runtime.writes.clone().try_acquire_owned().map_err(|_| {
            files::Error::new(
                http::StatusCode::TOO_MANY_REQUESTS,
                "file_capacity_exceeded",
            )
        })?;
        let owner = match headers {
            Some(headers) => Some(Arc::new(
                Owner::resolve(self, headers, Operation::FilesWrite).await?,
            )),
            None => None,
        };
        let (reply, receiver) = oneshot::channel();
        let deadline = Instant::now() + Duration::from_secs(60);
        self.enqueue(
            actor::Job::Files(Box::new(Job {
                owner,
                store: runtime.store.clone(),
                action,
                _permit: permit,
                deadline,
                reply,
            })),
            false,
        )?;
        tokio::time::timeout_at(deadline, receiver)
            .await
            .map_err(|_| files::Error::unavailable())?
            .map_err(|_| files::Error::unavailable())?
            .map_err(files::Error::from)?
    }
    pub(crate) async fn file_upload(
        &self,
        headers: &HeaderMap,
        input: Upload<'_>,
    ) -> files::Result<Metadata> {
        self.file_command(
            Some(headers),
            Action::Upload {
                filename: input.filename.into(),
                mime: input.mime.into(),
                data: input.data.into(),
                expires: input.expires,
                key: input.key.map(str::to_owned),
            },
        )
        .await?
        .ok_or_else(files::Error::unavailable)
    }
    pub(crate) async fn file_delete(&self, headers: &HeaderMap, id: &str) -> files::Result<()> {
        self.file_command(Some(headers), Action::Delete(id.into()))
            .await
            .map(|_| ())
    }
    pub(crate) async fn file_maintain(&self) -> files::Result<()> {
        self.file_command(None, Action::Maintain(chrono::Utc::now().timestamp()))
            .await
            .map(|_| ())
    }
    pub(in crate::tenancy) async fn prepare_files(
        &self,
        owner: &Arc<Owner>,
        prompt: &mut Prompt,
        chat: bool,
    ) -> files::Result<Option<Resolved>> {
        if !files::input::has_references(prompt) {
            return Ok(None);
        }
        owner.check(&self.authority, Operation::FilesRead)?;
        let runtime = self
            .files
            .get()
            .ok_or_else(|| files::Error::new(http::StatusCode::BAD_REQUEST, "files_not_enabled"))?;
        let resolved = runtime.prepare(&owner.file_key()?, prompt, chat).await?;
        owner.check(&self.authority, Operation::FilesRead)?;
        Ok(resolved)
    }
}

impl actor::Worker {
    pub(super) async fn execute_files(
        &self,
        job: &Job,
        control: &Control,
    ) -> Result<files::Result<Option<Metadata>>, Failure> {
        self.current()?;
        if let Some(owner) = &job.owner {
            owner.check(&self.authority, Operation::FilesWrite)?;
        }
        let mut maintenance = match &job.action {
            Action::Maintain(now) => Some(
                job.store
                    .maintenance_batch(*now)
                    .await
                    .map_err(|_| Failure::from(ErrorCode::StorageUnavailable))?,
            ),
            _ => None,
        };
        let size = match &job.action {
            Action::Upload { data, .. } => data.len().saturating_mul(2) + 8192,
            Action::Delete(id) => {
                let key = job
                    .owner
                    .as_ref()
                    .ok_or_else(|| Failure::from(ErrorCode::Forbidden))?
                    .file_key()
                    .map_err(|_| Failure::from(ErrorCode::StorageUnavailable))?;
                match job.store.metadata(&key, id).await {
                    Ok(meta) => meta.bytes as usize + 8192,
                    Err(error) => return Ok(Err(error)),
                }
            }
            Action::Maintain(_) => 0,
        };
        loop {
            let bytes = maintenance
                .as_ref()
                .map_or(size, |batch| batch.encoded_bytes());
            match control.reserve_write(bytes, maintenance.is_some()) {
                Ok(()) => break,
                Err(ErrorCode::CapacityExceeded)
                    if maintenance.as_mut().is_some_and(|batch| batch.reduce()) =>
                {
                    continue;
                }
                Err(code) => return Err(code.into()),
            }
        }
        let tx = control
            .begin_write(&self.db)
            .await
            .map_err(|_| self.unavailable(ErrorCode::StorageUnavailable))?;
        let result = async {
            if let Some(owner) = &job.owner {
                owner
                    .check(&self.authority, Operation::FilesWrite)
                    .map_err(files::Error::from)?;
            }
            let key = job
                .owner
                .as_ref()
                .map(|owner| owner.file_key())
                .transpose()?;
            match &job.action {
                Action::Upload {
                    filename,
                    mime,
                    data,
                    expires,
                    key: operation_key,
                } => job
                    .store
                    .upload_on(
                        &tx,
                        key.as_deref().ok_or_else(files::Error::unavailable)?,
                        Upload {
                            filename,
                            mime,
                            data,
                            expires: *expires,
                            key: operation_key.as_deref(),
                        },
                    )
                    .await
                    .map(Some),
                Action::Delete(id) => job
                    .store
                    .delete_on(
                        &tx,
                        key.as_deref().ok_or_else(files::Error::unavailable)?,
                        id,
                    )
                    .await
                    .map(|_| None),
                Action::Maintain(now) => job
                    .store
                    .maintain_on(
                        &tx,
                        *now,
                        maintenance.as_ref().ok_or_else(files::Error::unavailable)?,
                    )
                    .await
                    .map(|_| None),
            }
        }
        .await;
        if result.is_ok() {
            if let Some(owner) = &job.owner
                && let Err(error) = owner.check(&self.authority, Operation::FilesWrite)
            {
                control
                    .rollback(tx)
                    .await
                    .map_err(|_| self.unavailable(ErrorCode::StorageUnavailable))?;
                return Err(error);
            }
            control
                .commit(tx)
                .await
                .map_err(|_| self.unavailable(ErrorCode::StorageUnavailable))?;
        } else {
            control
                .rollback(tx)
                .await
                .map_err(|_| self.unavailable(ErrorCode::StorageUnavailable))?;
        }
        Ok(result)
    }
}

/// Only a trusted resolver creates this manifest; the wire cannot supply it.
pub(in crate::tenancy) async fn admit_manifest(
    tx: &sea_orm::DatabaseTransaction,
    owner: &Owner,
    id: &str,
    manifest: &Manifest,
) -> files::Result<()> {
    if owner.file_key()? != manifest.owner {
        return Err(files::Error::invalid());
    }
    Store::validate_manifest(tx, manifest).await?;
    use sea_orm::{
        ConnectionTrait,
        sea_query::{Alias, Query},
    };
    let encoded = serde_json::to_string(manifest).map_err(|_| files::Error::unavailable())?;
    let q = Query::insert()
        .into_table(Alias::new("managed_file_execution_inputs"))
        .columns([
            Alias::new("owner"),
            Alias::new("execution_id"),
            Alias::new("manifest"),
        ])
        .values([manifest.owner.clone().into(), id.into(), encoded.into()])
        .map_err(|_| files::Error::unavailable())?
        .to_owned();
    tx.execute(tx.get_database_backend().build(&q)).await?;
    Ok(())
}
