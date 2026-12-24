//! Resolve only codec-recognized file positions, after caller authentication.
use super::{Error, http::Service};
use crate::gateway::{
    error::{BitrouterError, Result},
    pipeline::{
        context::PipelineContext,
        hooks::{HookDecision, PreRequestHook, RouteHook},
        types::RoutingTarget,
    },
};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use bitrouter_ai::types::{
    ApiProtocol, Content, DataContent, Prompt, ToolResultContentPart, ToolResultOutput,
};
use std::sync::Arc;
use tokio::sync::OwnedSemaphorePermit;

#[derive(Clone)]
pub(crate) struct Preparation(pub Option<Arc<Service>>);

struct Prepared {
    _resolved: Resolved,
    owner: String,
    service: Arc<Service>,
}

fn managed(data: &DataContent) -> Option<&str> {
    match data {
        DataContent::ProviderFile { id } if id.starts_with("file_br_") => Some(id),
        DataContent::Url { url } if url.starts_with("bitrouter-file:") => Some(url),
        _ => None,
    }
}

pub(crate) fn has_references(prompt: &Prompt) -> bool {
    prompt
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .any(|part| match part {
            Content::File { data, .. } => managed(data).is_some(),
            Content::Document { document, .. } => {
                document.file_ids().any(|id| id.starts_with("file_br_"))
                    || document.has_local_urls()
            }
            Content::ResponsesVideo { video } => {
                video.file_id().is_some_and(|id| id.starts_with("file_br_"))
            }
            Content::ToolResult {
                output: ToolResultOutput::Content { value },
                ..
            } => value.iter().any(|part| match part {
                ToolResultContentPart::FileId { id, .. } => id.starts_with("file_br_"),
                ToolResultContentPart::Media { data, .. } => managed(data).is_some(),
                _ => false,
            }),
            _ => false,
        })
}

struct Budget<'a> {
    owner: &'a str,
    chat: bool,
    references: usize,
    bytes: u64,
    files: Vec<super::store::Metadata>,
}

/// Shared bounded resolver, independent of either authentication implementation.
pub(crate) struct Resolver {
    pub(crate) store: super::store::Store,
    pub(crate) writes: Arc<tokio::sync::Semaphore>,
    permits: Arc<tokio::sync::Semaphore>,
}

pub(crate) struct Resolved {
    _permit: OwnedSemaphorePermit,
    pub(crate) manifest: Arc<Manifest>,
}

#[derive(serde::Serialize)]
pub(crate) struct Manifest {
    pub(crate) owner: String,
    pub(crate) files: Vec<super::store::Metadata>,
}

impl Resolver {
    pub(crate) fn new(store: super::store::Store) -> Self {
        Self {
            store,
            permits: Arc::new(tokio::sync::Semaphore::new(2)),
            writes: Arc::new(tokio::sync::Semaphore::new(4)),
        }
    }

    pub(crate) async fn prepare(
        &self,
        owner: &str,
        prompt: &mut Prompt,
        chat: bool,
    ) -> super::Result<Option<Resolved>> {
        if !has_references(prompt) {
            return Ok(None);
        }
        let permit = self
            .permits
            .clone()
            .try_acquire_owned()
            .map_err(|_| Error::capacity())?;
        let files = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            self.resolve_prompt(owner, prompt, chat),
        )
        .await
        .map_err(|_| {
            Error::new(
                http::StatusCode::GATEWAY_TIMEOUT,
                "file_preparation_timeout",
            )
        })??;
        Ok(Some(Resolved {
            _permit: permit,
            manifest: Arc::new(Manifest {
                owner: owner.into(),
                files,
            }),
        }))
    }

    async fn resolve_file(
        &self,
        media: &mut String,
        data: &mut DataContent,
        filename: &mut Option<String>,
        original_name: bool,
        budget: &mut Budget<'_>,
    ) -> super::Result<()> {
        let Some(reference) = managed(data) else {
            return Ok(());
        };
        let is_uri = reference.starts_with("bitrouter-file:");
        let id = if is_uri {
            if !budget.chat {
                return Err(Error::invalid());
            }
            reference
                .strip_prefix("bitrouter-file://")
                .ok_or_else(Error::invalid)?
        } else {
            reference
        };
        if id.len() != 40
            || !id.starts_with("file_br_")
            || !id[8..].bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(Error::invalid());
        }
        budget.references += 1;
        if budget.references > 16 {
            return Err(Error::large());
        }
        let meta = self.store.metadata(budget.owner, id).await?;
        budget.bytes = budget
            .bytes
            .checked_add(meta.bytes as u64)
            .ok_or_else(Error::large)?;
        if budget.bytes > 32 * 1024 * 1024 {
            return Err(Error::large());
        }
        let image = media.starts_with("image/") || is_uri;
        if image != meta.mime_type.starts_with("image/") {
            return Err(Error::invalid());
        }
        let (meta, bytes) = self.store.content(budget.owner, id).await?;
        budget.files.push(meta.clone());
        *media = meta.mime_type;
        if !image && original_name && filename.is_none() {
            *filename = Some(meta.filename);
        }
        *data = DataContent::Base64 {
            data: STANDARD.encode(bytes),
        };
        Ok(())
    }

    async fn resolve_document(
        &self,
        document: &mut bitrouter_ai::document::Document,
        budget: &mut Budget<'_>,
    ) -> super::Result<()> {
        use bitrouter_ai::document::{Block, DocumentContent, ImageSource, Source};
        if document.has_local_urls() {
            return Err(Error::invalid());
        }
        if let Source::File { file_id } = &document.source
            && file_id.starts_with("file_br_")
        {
            let mut media = "application/octet-stream".into();
            let mut data = DataContent::ProviderFile {
                id: file_id.clone(),
            };
            self.resolve_file(&mut media, &mut data, &mut document.title, true, budget)
                .await?;
            let DataContent::Base64 { data } = data else {
                return Err(Error::unavailable());
            };
            document.source = if media == "text/plain" {
                Source::Text {
                    media_type: media,
                    data: String::from_utf8(
                        STANDARD.decode(data).map_err(|_| Error::unavailable())?,
                    )
                    .map_err(|_| Error::unavailable())?,
                }
            } else {
                Source::Base64 {
                    media_type: media,
                    data,
                }
            };
        }
        if let Source::Content {
            content: DocumentContent::Blocks(blocks),
        } = &mut document.source
        {
            for block in blocks {
                if let Block::Image {
                    source: ImageSource::File { file_id },
                    cache_control,
                } = block
                    && file_id.starts_with("file_br_")
                {
                    let mut media = "image/*".into();
                    let mut data = DataContent::ProviderFile {
                        id: file_id.clone(),
                    };
                    self.resolve_file(&mut media, &mut data, &mut None, false, budget)
                        .await?;
                    let DataContent::Base64 { data } = data else {
                        return Err(Error::unavailable());
                    };
                    *block = Block::Image {
                        source: ImageSource::Base64 {
                            media_type: media,
                            data,
                        },
                        cache_control: cache_control.clone(),
                    };
                }
            }
        }
        Ok(())
    }

    async fn resolve_prompt(
        &self,
        owner: &str,
        prompt: &mut Prompt,
        chat: bool,
    ) -> super::Result<Vec<super::store::Metadata>> {
        let mut budget = Budget {
            owner,
            chat,
            references: 0,
            bytes: 0,
            files: Vec::new(),
        };
        for message in &mut prompt.messages {
            for part in &mut message.content {
                match part {
                    Content::Document { document, .. } => {
                        self.resolve_document(document, &mut budget).await?
                    }
                    Content::File {
                        media_type,
                        data,
                        filename,
                        ..
                    } => {
                        self.resolve_file(media_type, data, filename, true, &mut budget)
                            .await?
                    }
                    Content::ResponsesVideo { video }
                        if video.file_id().is_some_and(|id| id.starts_with("file_br_")) =>
                    {
                        return Err(Error::invalid());
                    }
                    Content::ToolResult {
                        output: ToolResultOutput::Content { value },
                        ..
                    } => {
                        for part in value {
                            match part {
                                ToolResultContentPart::Media {
                                    media_type,
                                    data,
                                    filename,
                                    ..
                                } => {
                                    self.resolve_file(
                                        media_type,
                                        data,
                                        filename,
                                        false,
                                        &mut budget,
                                    )
                                    .await?
                                }
                                ToolResultContentPart::FileId { media_type, id }
                                    if id.starts_with("file_br_") =>
                                {
                                    let mut media = media_type
                                        .clone()
                                        .unwrap_or_else(|| "application/octet-stream".into());
                                    let mut data = DataContent::ProviderFile { id: id.clone() };
                                    let mut filename = None;
                                    self.resolve_file(
                                        &mut media,
                                        &mut data,
                                        &mut filename,
                                        false,
                                        &mut budget,
                                    )
                                    .await?;
                                    *part = ToolResultContentPart::Media {
                                        media_type: media,
                                        data,
                                        filename,
                                        provider_metadata: Default::default(),
                                    };
                                }
                                _ => (),
                            }
                        }
                    }
                    _ => (),
                }
            }
        }
        Ok(budget.files)
    }
}

#[async_trait]
impl PreRequestHook for Preparation {
    async fn check(&self, ctx: &mut PipelineContext) -> Result<HookDecision> {
        let Some(prompt) = ctx.generation_prompt() else {
            return Ok(HookDecision::Allow);
        };
        if !has_references(prompt) {
            return Ok(HookDecision::Allow);
        }
        let service = self.0.as_ref().ok_or_else(|| BitrouterError::FileInput {
            status: 400,
            code: "files_not_enabled",
        })?;
        let owner = service.owner(ctx.headers()).await?;
        let mut prompt = prompt.clone();
        let resolved = service
            .resolver
            .prepare(
                &owner,
                &mut prompt,
                ctx.inbound_protocol() == Some(ApiProtocol::ChatCompletions),
            )
            .await?
            .ok_or_else(Error::unavailable)?;
        if service.owner(ctx.headers()).await? != owner {
            return Err(BitrouterError::Unauthorized(
                "file authority changed".into(),
            ));
        }
        ctx.apply_routing_prompt(prompt)?;
        ctx.insert_extension(Arc::new(Prepared {
            _resolved: resolved,
            owner,
            service: service.clone(),
        }));
        Ok(HookDecision::Allow)
    }

    async fn revalidate_context(&self, ctx: &PipelineContext) -> Result<HookDecision> {
        self.recheck(ctx).await?;
        Ok(HookDecision::Allow)
    }
}

impl Preparation {
    async fn recheck(&self, ctx: &PipelineContext) -> Result<()> {
        if let Some(prepared) = ctx.extension::<Prepared>() {
            let service = self
                .0
                .as_ref()
                .ok_or_else(|| BitrouterError::internal("missing file service"))?;
            if service.owner(ctx.headers()).await? != prepared.owner {
                return Err(BitrouterError::Unauthorized(
                    "file authority changed".into(),
                ));
            }
        }
        Ok(())
    }
}

pub(crate) async fn authorize_send(ctx: &PipelineContext) -> Result<()> {
    if let Some(prepared) = ctx.extension::<Prepared>()
        && prepared.service.owner(ctx.headers()).await? != prepared.owner
    {
        return Err(BitrouterError::Unauthorized(
            "file authority changed".into(),
        ));
    }
    Ok(())
}

#[async_trait]
impl RouteHook for Preparation {
    async fn resolve(
        &self,
        _chain: &mut Vec<RoutingTarget>,
        ctx: &mut PipelineContext,
    ) -> Result<()> {
        self.recheck(ctx).await
    }
    async fn revalidate_context(
        &self,
        _chain: &[RoutingTarget],
        ctx: &PipelineContext,
    ) -> Result<()> {
        self.recheck(ctx).await
    }
}

/// Count the final native JSON, including attributes and base64 expansion.
/// This is a local preflight; it performs no I/O and allocates no second body.
pub(crate) fn check_wire(
    prompt: &Prompt,
    target: &RoutingTarget,
    body: &serde_json::Value,
) -> Result<()> {
    if !has_file_inputs(prompt) {
        return Ok(());
    }
    let limit = wire_limit(target);
    struct Count {
        remaining: usize,
    }
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.remaining = self
                .remaining
                .checked_sub(bytes.len())
                .ok_or_else(|| std::io::Error::other("native file input exceeds wire budget"))?;
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Count { remaining: limit }, body).map_err(|_| BitrouterError::FileInput {
        status: 413,
        code: "file_too_large",
    })
}

fn has_file_inputs(prompt: &Prompt) -> bool {
    prompt.messages.iter().flat_map(|m| &m.content).any(|part| {
        matches!(
            part,
            Content::File { .. }
                | Content::Document { .. }
                | Content::ToolResult {
                    output: ToolResultOutput::Content { .. },
                    ..
                }
        )
    })
}
fn wire_limit(target: &RoutingTarget) -> usize {
    if target.executions.is_some() {
        16 * 1024 * 1024
    } else if target.api_protocol == ApiProtocol::Messages {
        32 * 1024 * 1024
    } else {
        48 * 1024 * 1024
    }
}

/// Count the actual body after shaping, continuation and authentication, before any send.
pub(crate) fn check_request(
    prompt: &Prompt,
    target: &RoutingTarget,
    request: &reqwest::Request,
) -> Result<()> {
    if !has_file_inputs(prompt) {
        return Ok(());
    }
    let bytes = request
        .body()
        .and_then(reqwest::Body::as_bytes)
        .ok_or_else(|| BitrouterError::internal("file input body cannot be bounded"))?;
    if bytes.len() > wire_limit(target) {
        return Err(BitrouterError::FileInput {
            status: 413,
            code: "file_too_large",
        });
    }
    Ok(())
}
