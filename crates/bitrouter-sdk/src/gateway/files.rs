//! Explicit file resource operations; no automatic mutation retries.
use super::GatewayClient;
use crate::{
    error::{Error, Result},
    transport,
};
use bitrouter_ai::files::{FileDeleted, FileList, FileObject};

#[derive(Clone, Debug, Default)]
pub struct UploadOptions {
    /// BitRouter upload replay key; remembered for 24 hours.
    pub idempotency_key: Option<String>,
    /// Lifetime from creation, between one hour and thirty days.
    pub expires_after_seconds: Option<u64>,
}

/// A gateway-only Chat image part. Core resolves the URI before provider send.
pub fn chat_image(file_id: &str, detail: Option<&str>) -> Result<serde_json::Value> {
    valid_id(file_id)?;
    if detail.is_some_and(|v| !matches!(v, "auto" | "low" | "high" | "original")) {
        return Err(Error::Request("invalid image detail"));
    }
    let mut image = serde_json::json!({"type":"image_url","image_url":{"url":format!("bitrouter-file://{file_id}")}});
    if let Some(detail) = detail {
        image["image_url"]["detail"] = detail.into();
    }
    Ok(image)
}

impl GatewayClient {
    /// Persist one original in BitRouter. Bytes are never broadcast to providers.
    pub async fn upload_file(
        &self,
        filename: &str,
        mime_type: &str,
        data: Vec<u8>,
        options: &UploadOptions,
    ) -> Result<FileObject> {
        if data.is_empty()
            || data.len() > 32 * 1024 * 1024
            || filename.is_empty()
            || filename.len() > 512
            || filename.chars().any(char::is_control)
        {
            return Err(Error::Request("invalid file size or filename"));
        }
        let part = reqwest::multipart::Part::bytes(data)
            .file_name(filename.to_owned())
            .mime_str(mime_type)
            .map_err(|_| Error::Request("invalid file MIME type"))?;
        let mut form = reqwest::multipart::Form::new()
            .text("purpose", "user_data")
            .part("file", part);
        if let Some(seconds) = options.expires_after_seconds {
            if !(3600..=2592000).contains(&seconds) {
                return Err(Error::Request("invalid file lifetime"));
            }
            form = form
                .text("expires_after[anchor]", "created_at")
                .text("expires_after[seconds]", seconds.to_string());
        }
        let mut request = self.http.post(self.url("v1/files")?).multipart(form);
        if let Some(key) = &options.idempotency_key {
            if key.is_empty() || key.len() > 255 || !key.bytes().all(|b| (32..127).contains(&b)) {
                return Err(Error::Request("invalid upload idempotency key"));
            }
            request = request.header("idempotency-key", key);
        }
        let file: FileObject = self
            .json(request.send().await.map_err(Error::transport)?)
            .await?;
        validate_file(&file)?;
        Ok(file)
    }

    pub async fn file(&self, id: &str) -> Result<FileObject> {
        valid_id(id)?;
        let file: FileObject = self
            .json(
                self.http
                    .get(self.url(&format!("v1/files/{id}"))?)
                    .send()
                    .await
                    .map_err(Error::transport)?,
            )
            .await?;
        validate_file(&file)?;
        if file.id != id {
            return Err(Error::Response("file response identity mismatch"));
        }
        Ok(file)
    }

    /// Fetch one bounded page, in newest-first order.
    pub async fn files(&self, after: Option<&str>, limit: u16) -> Result<FileList> {
        if !(1..=1000).contains(&limit) {
            return Err(Error::Request("invalid file page size"));
        }
        let mut url = self.url("v1/files")?;
        url.query_pairs_mut()
            .append_pair("limit", &limit.to_string());
        if let Some(id) = after {
            valid_id(id)?;
            url.query_pairs_mut().append_pair("after", id);
        }
        let files: FileList = self
            .json(self.http.get(url).send().await.map_err(Error::transport)?)
            .await?;
        if files.object != "list" || files.data.len() > usize::from(limit) {
            return Err(Error::Response("invalid Files page"));
        }
        for file in &files.data {
            validate_file(file)?;
        }
        Ok(files)
    }

    /// Download the original under this client's response-byte bound.
    pub async fn file_content(&self, id: &str) -> Result<Vec<u8>> {
        valid_id(id)?;
        let response = self
            .http
            .get(self.url(&format!("v1/files/{id}/content"))?)
            .send()
            .await
            .map_err(Error::transport)?;
        let response = transport::successful(response, self.options.max_response_bytes).await?;
        transport::body(response, self.options.max_response_bytes).await
    }

    pub async fn delete_file(&self, id: &str) -> Result<FileDeleted> {
        valid_id(id)?;
        let file: FileDeleted = self
            .json(
                self.http
                    .delete(self.url(&format!("v1/files/{id}"))?)
                    .send()
                    .await
                    .map_err(Error::transport)?,
            )
            .await?;
        if file.id != id || file.object != "file" || !file.deleted {
            return Err(Error::Response("invalid file deletion response"));
        }
        Ok(file)
    }
}

fn valid_id(id: &str) -> Result<()> {
    if !id.starts_with("file_br_")
        || id.len() != 40
        || !id[8..].bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(Error::Request("invalid managed file ID"));
    }
    Ok(())
}

fn validate_file(file: &FileObject) -> Result<()> {
    valid_id(&file.id).map_err(|_| Error::Response("invalid managed file ID"))?;
    if file.object != "file" || file.purpose != "user_data" || file.bytes > 32 * 1024 * 1024 {
        return Err(Error::Response("invalid managed file metadata"));
    }
    Ok(())
}
