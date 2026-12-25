//! Typed native document semantics, independent of managed resource ownership.
use crate::types::{Content, DataContent, ProviderMetadata};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Document {
    pub source: Source,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub citations: Option<Citations>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Citations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Source {
    Base64 { media_type: String, data: String },
    Url { url: String },
    File { file_id: String },
    Text { media_type: String, data: String },
    Content { content: DocumentContent },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DocumentContent {
    Text(String),
    Blocks(Vec<Block>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Block {
    Text {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    Image {
        source: ImageSource,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum ImageSource {
    Base64 { media_type: String, data: String },
    Url { url: String },
    File { file_id: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum CacheControl {
    Ephemeral {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttl: Option<CacheTtl>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum CacheTtl {
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "1h")]
    OneHour,
}

impl Document {
    pub fn from_wire(block: &serde_json::Value) -> Option<Self> {
        let mut fields = block.as_object()?.clone();
        if fields.remove("type")?.as_str()? != "document" {
            return None;
        }
        fields.remove("cache_control");
        let document: Self = serde_json::from_value(serde_json::Value::Object(fields)).ok()?;
        document.validate().then_some(document)
    }

    pub fn validate(&self) -> bool {
        let url = |url: &str| {
            ["https://", "http://"].iter().any(|scheme| {
                url.strip_prefix(scheme).is_some_and(|rest| {
                    !rest.is_empty()
                        && !rest.starts_with('/')
                        && !rest.chars().any(char::is_whitespace)
                })
            })
        };
        let image = |source: &ImageSource| match source {
            ImageSource::Base64 { media_type, data } => {
                !data.is_empty()
                    && matches!(
                        media_type.as_str(),
                        "image/png" | "image/jpeg" | "image/webp" | "image/gif"
                    )
            }
            ImageSource::File { file_id } => !file_id.is_empty(),
            ImageSource::Url { url: value } => url(value),
        };
        match &self.source {
            Source::Base64 { media_type, data } => {
                media_type == "application/pdf" && !data.is_empty()
            }
            Source::Text { media_type, .. } => media_type == "text/plain",
            Source::File { file_id } => !file_id.is_empty(),
            Source::Url { url: value } => url(value),
            Source::Content {
                content: DocumentContent::Blocks(blocks),
            } => {
                !blocks.is_empty()
                    && blocks.iter().all(|block| match block {
                        Block::Image { source, .. } => image(source),
                        _ => true,
                    })
            }
            Source::Content {
                content: DocumentContent::Text(_),
            } => true,
        }
    }

    /// A simple document has a lossless file projection; structured chunking,
    /// citation controls and document context require native document semantics.
    pub fn file_projection(&self, metadata: &ProviderMetadata) -> Option<Content> {
        if self.context.is_some() || self.citations.is_some() {
            return None;
        }
        let (media_type, data) = match &self.source {
            Source::Base64 { media_type, data } => (
                media_type.clone(),
                DataContent::Base64 { data: data.clone() },
            ),
            Source::Url { url } => (
                "application/pdf".into(),
                DataContent::Url { url: url.clone() },
            ),
            Source::File { file_id } => (
                "application/octet-stream".into(),
                DataContent::ProviderFile {
                    id: file_id.clone(),
                },
            ),
            Source::Text { data, .. } => (
                "text/plain".into(),
                DataContent::Base64 {
                    data: STANDARD.encode(data),
                },
            ),
            Source::Content { .. } => return None,
        };
        Some(Content::File {
            media_type,
            data,
            filename: self.title.clone(),
            provider_metadata: metadata.clone(),
        })
    }

    pub fn image_count(&self) -> usize {
        match &self.source {
            Source::Content {
                content: DocumentContent::Blocks(blocks),
            } => blocks
                .iter()
                .filter(|b| matches!(b, Block::Image { .. }))
                .count(),
            _ => 0,
        }
    }
    pub fn has_images(&self) -> bool {
        self.image_count() > 0
    }

    pub fn file_ids(&self) -> impl Iterator<Item = &str> {
        let primary = match &self.source {
            Source::File { file_id } => Some(file_id.as_str()),
            _ => None,
        };
        let blocks = match &self.source {
            Source::Content {
                content: DocumentContent::Blocks(blocks),
            } => blocks.as_slice(),
            _ => &[],
        };
        primary
            .into_iter()
            .chain(blocks.iter().filter_map(|block| match block {
                Block::Image {
                    source: ImageSource::File { file_id },
                    ..
                } => Some(file_id.as_str()),
                _ => None,
            }))
    }

    pub fn has_local_urls(&self) -> bool {
        matches!(&self.source,Source::Url {url} if url.starts_with("bitrouter-file:"))
            || matches!(&self.source,Source::Content {content:DocumentContent::Blocks(blocks)} if blocks.iter().any(|b|matches!(b,Block::Image {source:ImageSource::Url {url},..} if url.starts_with("bitrouter-file:"))))
    }
}

#[cfg(all(test, feature = "conversion"))]
mod tests {
    use crate::conversion::protocol::{
        InboundAdapter, OutboundAdapter, chat_completions::ChatCompletionsAdapter,
        messages::MessagesAdapter, responses::ResponsesAdapter,
    };
    use serde_json::json;

    #[test]
    fn native_document_options_and_custom_chunks_round_trip() -> anyhow::Result<()> {
        for source in [
            json!({"type":"text","media_type":"text/plain","data":"原文\nsecond line"}),
            json!({"type":"content","content":[
                {"type":"text","text":"First chunk"},
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":"aW1hZ2U="}},
                {"type":"text","text":"Second chunk","cache_control":{"type":"ephemeral","ttl":"1h"}}
            ]}),
        ] {
            let block = json!({"type":"document","source":source,"title":"Report","context":"For this task","citations":{"enabled":true},"cache_control":{"type":"ephemeral"}});
            let prompt=MessagesAdapter.parse_request(json!({"model":"m","max_tokens":32,"messages":[{"role":"user","content":[block.clone()]}]}))?;
            let roundtrip = MessagesAdapter.render_request(&prompt)?;
            assert_eq!(roundtrip["messages"][0]["content"][0], block);
            assert!(ResponsesAdapter.render_request(&prompt).is_err());
            assert!(ChatCompletionsAdapter.render_request(&prompt).is_err());
        }
        Ok(())
    }

    #[test]
    fn unsupported_document_members_are_refused() {
        for block in [
            json!({"type":"document","source":{"type":"file","file_id":""},"context":"retain"}),
            json!({"type":"document","source":{"type":"content","content":[{"type":"image","source":{"type":"file","file_id":""}}]}}),
            json!({"type":"document","source":{"type":"text","media_type":"text/plain","data":"text"},"context":3}),
            json!({"type":"document","source":{"type":"content","content":[{"type":"text","text":"a","unknown":true}]}}),
            json!({"type":"document","source":{"type":"text","media_type":"text/plain","data":"text"},"citations":{"enabled":true,"unknown":true}}),
        ] {
            assert!(
                MessagesAdapter
                    .parse_request(
                        json!({"model":"m","messages":[{"role":"user","content":[block]}]})
                    )
                    .is_err()
            );
        }
    }

    #[test]
    fn pdf_detail_is_retained_only_on_responses() -> anyhow::Result<()> {
        let part = json!({"type":"input_file","file_data":"data:application/pdf;base64,JVBERi0xLjQ=","detail":"high","filename":"report.pdf"});
        let prompt = ResponsesAdapter.parse_request(
            json!({"model":"m","input":[{"role":"user","content":[part.clone()]}]}),
        )?;
        assert_eq!(
            ResponsesAdapter.render_request(&prompt)?["input"][0]["content"][0],
            part
        );
        assert!(MessagesAdapter.render_request(&prompt).is_err());
        assert!(ChatCompletionsAdapter.render_request(&prompt).is_err());
        Ok(())
    }

    #[test]
    fn a_gateway_image_uri_requires_resolution_before_any_upstream_codec() -> anyhow::Result<()> {
        let prompt=ChatCompletionsAdapter.parse_request(json!({"model":"m","messages":[{"role":"user","content":[{"type":"image_url","image_url":{"url":"bitrouter-file://file_br_0123456789abcdef0123456789abcdef"}}]}]}))?;
        assert!(ChatCompletionsAdapter.render_request(&prompt).is_err());
        assert!(ResponsesAdapter.render_request(&prompt).is_err());
        assert!(MessagesAdapter.render_request(&prompt).is_err());
        Ok(())
    }
}
