//! Shape validation only. Remote downloads and media decoding stay upstream.

use serde_json::Value;

pub(crate) fn detail(value: Option<&Value>) -> bool {
    value.is_none_or(|value| matches!(value.as_str(), Some("auto" | "low" | "high" | "original")))
}

pub(crate) fn image_url(value: &str) -> bool {
    if let Some(id) = value.strip_prefix("bitrouter-file://") {
        return id.len() == 40
            && id.starts_with("file_br_")
            && id[8..].bytes().all(|b| b.is_ascii_hexdigit());
    }
    if let Some(data) = value.strip_prefix("data:") {
        return data
            .split_once(";base64,")
            .is_some_and(|(media_type, payload)| {
                media_type.starts_with("image/") && !payload.is_empty()
            });
    }
    ["https://", "http://"].iter().any(|scheme| {
        value.strip_prefix(scheme).is_some_and(|rest| {
            !rest.is_empty() && !rest.starts_with('/') && !rest.chars().any(char::is_whitespace)
        })
    })
}

pub(crate) fn one_payload(value: &Value, names: &[&str]) -> bool {
    names
        .iter()
        .filter(|name| value.get(**name).is_some())
        .count()
        == 1
}

pub(crate) fn image_source(source: &Value) -> bool {
    if !one_payload(source, &["data", "url", "file_id"]) {
        return false;
    }
    match source["type"].as_str() {
        Some("base64") => {
            source["data"].as_str().is_some_and(|data| !data.is_empty())
                && source["media_type"]
                    .as_str()
                    .is_some_and(|media_type| media_type.starts_with("image/"))
        }
        Some("url") => source["url"].as_str().is_some_and(image_url),
        Some("file") => source["file_id"].as_str().is_some_and(|id| !id.is_empty()),
        _ => false,
    }
}

pub(crate) fn document_source(source: &Value) -> bool {
    if source["type"] == "content" {
        return serde_json::from_value::<crate::document::Source>(source.clone()).is_ok();
    }
    if !one_payload(source, &["data", "url", "file_id"]) {
        return false;
    }
    let field = match source["type"].as_str() {
        Some("base64" | "text") => "data",
        Some("url") => "url",
        Some("file") => "file_id",
        _ => return false,
    };
    source[field].is_string()
}
