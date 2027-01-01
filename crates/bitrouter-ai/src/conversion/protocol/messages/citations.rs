//! Validated native citation locations, retained on their original text block.
//! No other wire has a faithful representation for these document offsets.

use serde::Deserialize;
use serde_json::Value;

use crate::conversion::error::{ModelError, Result};
use crate::types::{
    Content, ProviderMetadata, Source, StreamPart, provider_namespace, set_provider_metadata,
};

const KEY: &str = "documentCitations";
const DELTA: &str = "citationDelta";

/// Closed native location shapes. Validation retains the original JSON so
/// optional nullable fields keep their original presence on native replay.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Citation {
    /// Offsets into a plain-text document.
    CharLocation {
        cited_text: String,
        document_index: u32,
        document_title: Option<String>,
        start_char_index: u32,
        end_char_index: u32,
        file_id: Option<String>,
    },
    /// One-based PDF page numbers, with an exclusive end.
    PageLocation {
        cited_text: String,
        document_index: u32,
        document_title: Option<String>,
        start_page_number: u32,
        end_page_number: u32,
        file_id: Option<String>,
    },
    /// Zero-based custom document block indices, with an exclusive end.
    ContentBlockLocation {
        cited_text: String,
        document_index: u32,
        document_title: Option<String>,
        start_block_index: u32,
        end_block_index: u32,
        file_id: Option<String>,
    },
    /// Locations within a search-result content block.
    SearchResultLocation {
        cited_text: String,
        search_result_index: u32,
        source: String,
        title: Option<String>,
        start_block_index: u32,
        end_block_index: u32,
    },
    /// A web citation accompanying the same text block.
    WebSearchResultLocation {
        cited_text: String,
        encrypted_index: String,
        title: Option<String>,
        url: String,
    },
}

fn invalid() -> ModelError {
    ModelError::invalid_request("invalid native Messages citation")
}

fn validate(value: &Value) -> Result<()> {
    if value.to_string().len() > 1024 * 1024 {
        return Err(invalid());
    }
    let citation: Citation = serde_json::from_value(value.clone()).map_err(|_| invalid())?;
    let valid = match citation {
        Citation::CharLocation {
            start_char_index: start,
            end_char_index: end,
            ..
        }
        | Citation::ContentBlockLocation {
            start_block_index: start,
            end_block_index: end,
            ..
        }
        | Citation::SearchResultLocation {
            start_block_index: start,
            end_block_index: end,
            ..
        } => start < end,
        Citation::PageLocation {
            start_page_number: start,
            end_page_number: end,
            ..
        } => start > 0 && start < end,
        Citation::WebSearchResultLocation { url, .. } => {
            url.starts_with("https://") || url.starts_with("http://")
        }
    };
    if valid { Ok(()) } else { Err(invalid()) }
}

/// Whether metadata contains native citation semantics that cannot be omitted.
pub fn present(metadata: &ProviderMetadata) -> bool {
    provider_namespace(metadata, "anthropic")
        .is_some_and(|fields| fields.contains_key(KEY) || fields.contains_key(DELTA))
}

/// Validate a retained text citation array at every encoding boundary.
pub fn text(metadata: &ProviderMetadata) -> Result<Option<&Value>> {
    if provider_namespace(metadata, "anthropic").is_some_and(|fields| fields.contains_key(DELTA)) {
        return Err(invalid());
    }
    let Some(value) = provider_namespace(metadata, "anthropic").and_then(|fields| fields.get(KEY))
    else {
        return Ok(None);
    };
    let values = value.as_array().ok_or_else(invalid)?;
    if values.len() > 1024 {
        return Err(invalid());
    }
    for value in values {
        validate(value)?;
    }
    Ok(Some(value))
}

pub(super) fn parse(block: &Value, mut metadata: ProviderMetadata) -> Result<ProviderMetadata> {
    if block["type"] != "text" {
        return Ok(metadata);
    }
    let Some(value) = block.get("citations").filter(|value| !value.is_null()) else {
        return Ok(metadata);
    };
    let values = value.as_array().ok_or_else(invalid)?;
    if values
        .iter()
        .any(|value| value["type"] != "web_search_result_location")
    {
        if values.len() > 1024 {
            return Err(invalid());
        }
        for value in values {
            validate(value)?;
        }
        set_provider_metadata(
            &mut metadata,
            "anthropic",
            KEY,
            Value::Array(values.clone()),
        );
    }
    Ok(metadata)
}

pub(super) fn part(block: usize, citation: &Value, ordinal: usize) -> Result<StreamPart> {
    validate(citation)?;
    let mut metadata = ProviderMetadata::new();
    set_provider_metadata(
        &mut metadata,
        "anthropic",
        DELTA,
        serde_json::json!({"block":block.to_string(), "citation":citation}),
    );
    Ok(StreamPart::Source {
        source: Source::Document {
            id: format!("citation_{block}_{ordinal}"),
            media_type: "application/octet-stream".into(),
            title: citation
                .get("document_title")
                .or_else(|| citation.get("title"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into(),
            filename: None,
        },
        provider_metadata: metadata,
    })
}

/// Read a validated stream location and its originating text-block identity.
pub fn delta(metadata: &ProviderMetadata) -> Result<Option<(&str, &Value)>> {
    if provider_namespace(metadata, "anthropic").is_some_and(|fields| fields.contains_key(KEY)) {
        return Err(invalid());
    }
    let Some(value) =
        provider_namespace(metadata, "anthropic").and_then(|fields| fields.get(DELTA))
    else {
        return Ok(None);
    };
    let fields = value
        .as_object()
        .filter(|fields| fields.len() == 2)
        .ok_or_else(invalid)?;
    let block = fields
        .get("block")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    let citation = fields.get("citation").ok_or_else(invalid)?;
    validate(citation)?;
    Ok(Some((block, citation)))
}

/// Attach a decoded delta to the collector's currently open matching text.
/// Returns false for ordinary sources, which retain their existing projection.
pub fn collect(metadata: &ProviderMetadata, active: Option<(&str, &mut Content)>) -> Result<bool> {
    let Some((block, citation)) = delta(metadata)? else {
        return Ok(false);
    };
    let Some((
        id,
        Content::Text {
            provider_metadata, ..
        },
    )) = active
    else {
        return Err(invalid());
    };
    if id != block {
        return Err(invalid());
    }
    // The collector creates fresh text metadata and only appends validated
    // deltas here. Never clone or revalidate the entire preceding array.
    let fields = provider_metadata
        .entry("anthropic".into())
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .ok_or_else(invalid)?;
    if fields.contains_key(DELTA) {
        return Err(invalid());
    }
    let values = fields
        .entry(KEY)
        .or_insert_with(|| serde_json::json!([]))
        .as_array_mut()
        .ok_or_else(invalid)?;
    if values.len() >= 1024 {
        return Err(invalid());
    }
    values.push(citation.clone());
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn location_validation_rejects_unknown_fields_negative_and_reversed_ranges() -> Result<()> {
        let valid = json!({"type":"char_location","cited_text":"source","document_index":0,"document_title":null,"start_char_index":0,"end_char_index":6});
        validate(&valid)?;
        for (field, value) in [
            ("document_index", json!(-1)),
            ("start_char_index", json!(7)),
            ("end_char_index", json!(0)),
            ("foreign", json!({"anything":"cannot escape"})),
        ] {
            let mut invalid = valid.clone();
            invalid[field] = value;
            assert!(validate(&invalid).is_err());
        }
        let delta = part(3, &valid, 0)?;
        let StreamPart::Source {
            provider_metadata, ..
        } = delta
        else {
            return Err(invalid());
        };
        assert!(collect(&provider_metadata, None).is_err());
        Ok(())
    }
}

/// Validate native citation metadata and its canonical placement.
/// Only a text block can carry a completed native location array.
pub fn validate_content(content: &Content) -> Result<bool> {
    if let Content::ToolResult {output:crate::types::ToolResultOutput::Content {value},..} = content
        && value.iter().any(|part|matches!(part,crate::types::ToolResultContentPart::Media {provider_metadata,..} if present(provider_metadata))) { return Err(invalid()); }
    let metadata = match content {
        Content::Text {
            provider_metadata, ..
        } => {
            text(provider_metadata)?;
            return Ok(present(provider_metadata));
        }
        Content::Reasoning {
            provider_metadata, ..
        }
        | Content::File {
            provider_metadata, ..
        }
        | Content::Document {
            provider_metadata, ..
        }
        | Content::ToolCall {
            provider_metadata, ..
        }
        | Content::ToolResult {
            provider_metadata, ..
        }
        | Content::Source {
            provider_metadata, ..
        }
        | Content::ToolApprovalRequest {
            provider_metadata, ..
        }
        | Content::ToolApprovalResponse {
            provider_metadata, ..
        }
        | Content::McpToolListing {
            provider_metadata, ..
        } => provider_metadata,
        _ => return Ok(false),
    };
    if present(metadata) {
        Err(invalid())
    } else {
        Ok(false)
    }
}

#[cfg(test)]
mod placement_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn native_metadata_rejects_wrong_slots_and_simultaneous_shapes() -> Result<()> {
        let citation = json!({"type":"content_block_location","cited_text":"chunk","document_index":1,"document_title":null,"start_block_index":0,"end_block_index":1});
        let metadata = parse(
            &json!({"type":"text","citations":[citation]}),
            ProviderMetadata::new(),
        )?;
        let content = Content::Text {
            text: "answer".into(),
            provider_metadata: metadata.clone(),
        };
        assert!(validate_content(&content)?);
        let StreamPart::Source {
            source,
            provider_metadata: delta_metadata,
        } = part(0, &citation, 0)?
        else {
            return Err(invalid());
        };
        assert!(
            validate_content(&Content::Source {
                source: source.clone(),
                provider_metadata: metadata.clone()
            })
            .is_err()
        );
        assert!(
            validate_content(&Content::Source {
                source,
                provider_metadata: delta_metadata.clone()
            })
            .is_err()
        );
        assert!(text(&delta_metadata).is_err());
        assert!(delta(&metadata).is_err());
        assert!(
            validate_content(&Content::ToolApprovalRequest {
                approval_id: "approval".into(),
                tool_call_id: "call".into(),
                provider_metadata: metadata.clone()
            })
            .is_err()
        );
        assert!(
            validate_content(&Content::ToolResult {
                call_id: "call".into(),
                tool_name: None,
                output: crate::types::ToolResultOutput::Content {
                    value: vec![crate::types::ToolResultContentPart::Media {
                        media_type: "image/png".into(),
                        data: crate::types::DataContent::Base64 {
                            data: String::new()
                        },
                        filename: None,
                        provider_metadata: metadata.clone()
                    }]
                },
                dynamic: false,
                provider_metadata: ProviderMetadata::new()
            })
            .is_err()
        );
        let mut both = metadata;
        set_provider_metadata(
            &mut both,
            "anthropic",
            DELTA,
            json!({"block":"0","citation":citation}),
        );
        assert!(text(&both).is_err());
        assert!(delta(&both).is_err());
        // Document request citations are configuration, never location arrays.
        assert!(!present(&parse(
            &json!({"type":"document","citations":{"enabled":true}}),
            ProviderMetadata::new()
        )?));
        Ok(())
    }
}
