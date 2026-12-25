//! Files wire dialects share one owner and storage service.
use super::{
    Error, Result,
    store::{Metadata, Store, Upload},
};
use crate::{auth::AuthHook, config::files::FilesConfig};
use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, FromRequest, Multipart, Request},
    http::{HeaderMap, Method, StatusCode, header},
    response::{IntoResponse, Response},
    routing::any,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};
use tokio::sync::Semaphore;

pub(crate) struct Service {
    pub(super) store: Store,
    auth: AuthHook,
    local: bool,
    config: FilesConfig,
    uploads: Arc<Semaphore>,
    reads: Arc<Semaphore>,
    pub(crate) resolver: Arc<super::input::Resolver>,
    tenant: Option<crate::tenancy::Service>,
    owners: Mutex<HashMap<String, Weak<Semaphore>>>,
}

impl Service {
    pub(crate) fn new(
        db: sea_orm::DatabaseConnection,
        config: FilesConfig,
        local: bool,
    ) -> anyhow::Result<Arc<Self>> {
        Self::new_inner(db, config, local, None)
    }

    fn new_inner(
        db: sea_orm::DatabaseConnection,
        config: FilesConfig,
        local: bool,
        tenant: Option<crate::tenancy::Service>,
    ) -> anyhow::Result<Arc<Self>> {
        use sea_orm::ConnectionTrait;
        config.validate()?;
        anyhow::ensure!(
            db.get_database_backend() != sea_orm::DatabaseBackend::MySql,
            "Files requires SQLite or PostgreSQL"
        );
        let resolver = Arc::new(super::input::Resolver::new(Store::new(
            db.clone(),
            config.clone(),
        )));
        if let Some(tenant) = &tenant {
            tenant.configure_files(resolver.clone())?;
        }
        let service = Arc::new(Self {
            resolver,
            store: Store::new(db.clone(), config.clone()),
            auth: AuthHook::new(db),
            local,
            config,
            uploads: Arc::new(Semaphore::new(4)),
            reads: Arc::new(Semaphore::new(4)),
            tenant,
            owners: Mutex::new(HashMap::new()),
        });
        let weak = Arc::downgrade(&service);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(30)).await;
                let Some(service) = weak.upgrade() else { break };
                if service.maintain().await.is_err() {
                    tracing::warn!("Files lifecycle maintenance failed");
                }
            }
        });
        Ok(service)
    }

    pub(crate) fn mount(self: &Arc<Self>, router: Router) -> Router {
        let files = ["/v1/files", "/v1/files/{id}", "/v1/files/{id}/content"]
            .into_iter()
            .fold(Router::new(), |router, path| {
                let service = self.clone();
                router.route(
                    path,
                    any(move |request: Request| {
                        let service = service.clone();
                        async move { service.handle(request).await }
                    }),
                )
            });
        router.merge(files.layer(DefaultBodyLimit::max(
            self.config.max_file_bytes as usize + 16 * 1024,
        )))
    }

    pub(super) async fn owner(&self, headers: &HeaderMap) -> Result<String> {
        self.owner_for(headers, false).await
    }

    async fn owner_for(&self, headers: &HeaderMap, write: bool) -> Result<String> {
        if let Some(tenant) = &self.tenant {
            return tenant.file_owner(headers, write).await;
        }
        let caller = self
            .auth
            .resource_caller(headers, self.local)
            .await
            .map_err(|_| Error::unavailable())?
            .ok_or_else(|| Error::new(StatusCode::UNAUTHORIZED, "authentication_required"))?;
        Ok(if caller.is_local() {
            "local".into()
        } else {
            format!("user:{}", caller.user_id())
        })
    }

    pub(crate) fn for_tenant(
        service: crate::tenancy::Service,
        config: FilesConfig,
    ) -> anyhow::Result<Arc<Self>> {
        Self::new_inner(service.files_database(), config, false, Some(service))
    }

    async fn maintain(&self) -> Result<()> {
        match &self.tenant {
            Some(tenant) => tenant.file_maintain().await,
            None => self.store.maintain().await,
        }
    }

    async fn handle(&self, request: Request) -> Response {
        let anthropic = request.headers().contains_key("anthropic-version");
        let headers = request.headers().clone();
        let write = matches!(*request.method(), Method::POST | Method::DELETE);
        match tokio::time::timeout(Duration::from_secs(60), self.dispatch(request, anthropic)).await
        {
            Ok(Ok(response)) => match self.owner_for(&headers, write).await {
                Ok(_) => response,
                Err(error) => error.response(anthropic),
            },
            Ok(Err(error)) => error.response(anthropic),
            Err(_) => Error::new(StatusCode::GATEWAY_TIMEOUT, "file_preparation_timeout")
                .response(anthropic),
        }
    }

    async fn dispatch(&self, request: Request, anthropic: bool) -> Result<Response> {
        let headers = request.headers().clone();
        let owner = self
            .owner_for(
                &headers,
                matches!(*request.method(), Method::POST | Method::DELETE),
            )
            .await?;
        if crate::gateway::model::protocol::messages::version::MessagesVersion::of(&headers)
            .is_none()
            || headers.get_all("anthropic-beta").iter().any(|v| {
                v.to_str()
                    .is_ok_and(|s| s.split(',').any(|s| s.trim().starts_with("files-api-")))
            })
        {
            return Err(Error::invalid());
        }
        let path = request.uri().path().trim_end_matches('/');
        let suffix = path.strip_prefix("/v1/files").ok_or_else(Error::invalid)?;
        if suffix.is_empty() {
            return match *request.method() {
                Method::POST => self.upload(request, &owner, anthropic).await,
                Method::GET => self.list(request, &owner, anthropic).await,
                _ => Err(Error::new(
                    StatusCode::METHOD_NOT_ALLOWED,
                    "method_not_allowed",
                )),
            };
        }
        let content = suffix.ends_with("/content");
        let id = suffix
            .trim_start_matches('/')
            .strip_suffix("/content")
            .unwrap_or(suffix.trim_start_matches('/'));
        if !id.starts_with("file_br_")
            || id.len() != 40
            || !id[8..].bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(Error::missing());
        }
        match (request.method().clone(), content) {
            (Method::GET, false) => Ok(Json(metadata(
                &self.store.metadata(&owner, id).await?,
                anthropic,
            ))
            .into_response()),
            (Method::GET, true) => {
                let permit = self
                    .reads
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| Error::capacity())?;
                let (meta, bytes) = self.store.content(&owner, id).await?;
                if self.owner(&headers).await? != owner {
                    return Err(Error::new(
                        StatusCode::UNAUTHORIZED,
                        "authentication_required",
                    ));
                }
                let bytes = axum::body::Bytes::from(bytes);
                let body = async_stream::stream! {
                    let _permit = permit;
                    for chunk in bytes.chunks(64 * 1024) {
                        yield Ok::<_,std::convert::Infallible>(axum::body::Bytes::copy_from_slice(chunk));
                    }
                };
                let mut response = Response::new(Body::from_stream(body));
                response.headers_mut().insert(
                    header::CONTENT_TYPE,
                    meta.mime_type.parse().map_err(|_| Error::unavailable())?,
                );
                response.headers_mut().insert(
                    header::CONTENT_DISPOSITION,
                    header::HeaderValue::from_static("attachment; filename=\"download\""),
                );
                response.headers_mut().insert(
                    header::CACHE_CONTROL,
                    header::HeaderValue::from_static("private, no-store"),
                );
                response.headers_mut().insert(
                    "x-content-type-options",
                    header::HeaderValue::from_static("nosniff"),
                );
                Ok(response)
            }
            (Method::DELETE, false) => {
                if let Some(tenant) = &self.tenant {
                    tenant.file_delete(&headers, id).await?;
                } else {
                    self.store.delete(&owner, id).await?;
                }
                Ok(Json(if anthropic {
                    json!({"id":id,"type":"file_deleted"})
                } else {
                    json!({"id":id,"object":"file","deleted":true})
                })
                .into_response())
            }
            _ => Err(Error::new(
                StatusCode::METHOD_NOT_ALLOWED,
                "method_not_allowed",
            )),
        }
    }

    async fn upload(&self, request: Request, owner: &str, anthropic: bool) -> Result<Response> {
        let auth_headers = request.headers().clone();
        let upload_permit = self
            .uploads
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::capacity())?;
        let owner_slots = {
            let mut slots = self.owners.lock().map_err(|_| Error::unavailable())?;
            slots.retain(|_, v| v.strong_count() > 0);
            match slots.get(owner).and_then(Weak::upgrade) {
                Some(v) => v,
                None => {
                    let v = Arc::new(Semaphore::new(2));
                    slots.insert(owner.to_owned(), Arc::downgrade(&v));
                    v
                }
            }
        };
        let owner_permit = owner_slots
            .try_acquire_owned()
            .map_err(|_| Error::capacity())?;
        let mut keys = request.headers().get_all("idempotency-key").iter();
        let key = keys
            .next()
            .map(|v| v.to_str().map(str::to_owned))
            .transpose()
            .map_err(|_| Error::invalid())?;
        if keys.next().is_some()
            || key.as_ref().is_some_and(|k| {
                k.is_empty() || k.len() > 255 || !k.bytes().all(|b| (32..127).contains(&b))
            })
        {
            return Err(Error::invalid());
        }
        let key =
            key.map(|key| format!("{}:{key}", if anthropic { "anthropic" } else { "openai" }));
        let mut form = Multipart::from_request(request, &())
            .await
            .map_err(|_| Error::invalid())?;
        let mut filename = None;
        let mut declared = None;
        let mut bytes = None;
        let mut options = HashMap::new();
        while let Some(mut field) = form.next_field().await.map_err(multipart_error)? {
            let name = field.name().ok_or_else(Error::invalid)?.to_owned();
            if name == "file" {
                if bytes.is_some() {
                    return Err(Error::invalid());
                }
                let file = field.file_name().ok_or_else(Error::invalid)?.to_owned();
                if file.is_empty() || file.len() > 512 || file.chars().any(char::is_control) {
                    return Err(Error::invalid());
                }
                filename = Some(file);
                declared = field.content_type().map(str::to_owned);
                let mut data = Vec::new();
                while let Some(chunk) = field.chunk().await.map_err(multipart_error)? {
                    if data.len() + chunk.len() > self.config.max_file_bytes as usize {
                        return Err(Error::large());
                    }
                    data.extend_from_slice(&chunk);
                }
                bytes = Some(data);
            } else {
                if ![
                    "purpose",
                    "expires_after[anchor]",
                    "expires_after[seconds]",
                    "expires_in_seconds",
                ]
                .contains(&name.as_str())
                    || options.contains_key(&name)
                {
                    return Err(Error::invalid());
                }
                let mut value = Vec::new();
                while let Some(chunk) = field.chunk().await.map_err(multipart_error)? {
                    if value.len() + chunk.len() > 64 {
                        return Err(Error::invalid());
                    }
                    value.extend_from_slice(&chunk);
                }
                options.insert(
                    name,
                    String::from_utf8(value).map_err(|_| Error::invalid())?,
                );
            }
        }
        match options.get("purpose").map(String::as_str) {
            Some("user_data") => (),
            None if anthropic => (),
            _ => return Err(Error::invalid()),
        }
        if anthropic {
            if options.contains_key("purpose")
                || options.contains_key("expires_after[anchor]")
                || options.contains_key("expires_after[seconds]")
            {
                return Err(Error::invalid());
            }
        } else if options.contains_key("expires_in_seconds") {
            return Err(Error::invalid());
        }
        let expires = if anthropic {
            options
                .get("expires_in_seconds")
                .map(|v| v.parse::<i64>().map_err(|_| Error::invalid()))
                .transpose()?
        } else {
            match (
                options.get("expires_after[anchor]"),
                options.get("expires_after[seconds]"),
            ) {
                (None, None) => None,
                (Some(anchor), Some(seconds)) if anchor == "created_at" => {
                    let seconds = seconds.parse::<i64>().map_err(|_| Error::invalid())?;
                    if !(3600..=2592000).contains(&seconds) {
                        return Err(Error::invalid());
                    }
                    Some(seconds)
                }
                _ => return Err(Error::invalid()),
            }
        };
        if expires.is_some_and(|v| !(3600..=2592000).contains(&v)) {
            return Err(Error::invalid());
        }
        let bytes = bytes.ok_or_else(Error::invalid)?;
        // Decoder allocations and CPU are bounded by the upload permits and media limits.
        let (bytes, mime, _upload_permit, _owner_permit) = tokio::task::spawn_blocking(move || {
            let mime = super::media::validate(&bytes, declared.as_deref())?;
            Ok::<_, Error>((bytes, mime, upload_permit, owner_permit))
        })
        .await
        .map_err(|_| Error::unavailable())??;
        // Authentication is checked again after the potentially slow body upload.
        // The current credential cannot gain another owner through form fields.
        if self.owner_for(&auth_headers, true).await? != owner {
            return Err(Error::new(
                StatusCode::UNAUTHORIZED,
                "authentication_required",
            ));
        }
        let input = Upload {
            filename: filename.as_deref().ok_or_else(Error::invalid)?,
            mime,
            data: &bytes,
            expires,
            key: key.as_deref(),
        };
        let meta = match &self.tenant {
            Some(tenant) => tenant.file_upload(&auth_headers, input).await?,
            None => self.store.upload(owner, input).await?,
        };
        Ok(Json(metadata(&meta, anthropic)).into_response())
    }

    async fn list(&self, request: Request, owner: &str, anthropic: bool) -> Result<Response> {
        let mut params = HashMap::new();
        for (name, value) in
            url::form_urlencoded::parse(request.uri().query().unwrap_or_default().as_bytes())
        {
            let valid = if anthropic {
                ["limit", "page"].contains(&name.as_ref())
            } else {
                ["limit", "after", "order", "purpose"].contains(&name.as_ref())
            };
            if !valid
                || params
                    .insert(name.into_owned(), value.into_owned())
                    .is_some()
            {
                return Err(Error::invalid());
            }
        }
        if params.get("purpose").is_some_and(|v| v != "user_data") {
            return Err(Error::invalid());
        }
        let limit = params
            .get("limit")
            .map(|v| v.parse::<u64>())
            .transpose()
            .map_err(|_| Error::invalid())?
            .unwrap_or(if anthropic { 20 } else { 100 });
        if !(1..=1000).contains(&limit) {
            return Err(Error::invalid());
        }
        let descending = match params.get("order").map(String::as_str) {
            None | Some("desc") => true,
            Some("asc") => false,
            _ => return Err(Error::invalid()),
        };
        let after = if anthropic {
            params
                .get("page")
                .map(|v| v.strip_prefix("page_").ok_or_else(Error::invalid))
                .transpose()?
        } else {
            params.get("after").map(String::as_str)
        };
        let mut files = self.store.list(owner, after, descending, limit + 1).await?;
        let has_more = files.len() > limit as usize;
        files.truncate(limit as usize);
        let last = files.last().map(|m| m.id.clone());
        let first = files.first().map(|m| m.id.clone());
        let data: Vec<_> = files.iter().map(|m| metadata(m, anthropic)).collect();
        Ok(Json(if anthropic {json!({"data":data,"next_page":if has_more {last.map(|s|format!("page_{s}"))}else{None}})}
            else {json!({"object":"list","data":data,"has_more":has_more,"first_id":first,"last_id":last})}).into_response())
    }
}

fn metadata(file: &Metadata, anthropic: bool) -> Value {
    let mut value = if anthropic {
        json!({"id":file.id,"type":"file","filename":file.filename,"mime_type":file.mime_type,"size_bytes":file.bytes,
        "created_at":time(file.created_at),"downloadable":true})
    } else {
        json!({"id":file.id,"object":"file","filename":file.filename,"bytes":file.bytes,"created_at":file.created_at,"purpose":"user_data","status":"processed"})
    };
    if let Some(expires) = file.expires_at {
        value["expires_at"] = if anthropic {
            json!(time(expires))
        } else {
            json!(expires)
        };
    }
    value
}

fn time(seconds: i64) -> String {
    chrono::DateTime::from_timestamp(seconds, 0)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

fn multipart_error(error: axum::extract::multipart::MultipartError) -> Error {
    if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
        Error::large()
    } else {
        Error::invalid()
    }
}
