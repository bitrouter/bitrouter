//! Shared projections between model values and provider wire fields.

use std::collections::HashMap;

use crate::types::{
    ApiProtocol, DataContent, GenerationParams, ToolResultContentPart, ToolResultOutput,
};

/// Interpret an untyped provider tool result, preserving string versus JSON shape.
pub(crate) fn parse_untyped_tool_result(value: &serde_json::Value) -> ToolResultOutput {
    match value {
        serde_json::Value::String(s) => ToolResultOutput::Text { value: s.clone() },
        other => ToolResultOutput::Json {
            value: other.clone(),
        },
    }
}

/// Project a tool result onto string-only provider wires. Media references are
/// omitted and execution denials retain the established fallback text.
pub fn render_tool_result_output(output: &ToolResultOutput) -> String {
    match output {
        ToolResultOutput::Text { value } | ToolResultOutput::ErrorText { value } => value.clone(),
        ToolResultOutput::Json { value } | ToolResultOutput::ErrorJson { value } => {
            value.to_string()
        }
        ToolResultOutput::Content { value } => value
            .iter()
            .filter_map(|p| match p {
                ToolResultContentPart::Text { text } => Some(text.as_str()),
                // Media bytes and provider file references have no string form
                // on a string-only tool wire; both drop out of the collapse.
                ToolResultContentPart::Media { .. }
                | ToolResultContentPart::FileId { .. }
                | ToolResultContentPart::ToolReference { .. } => None,
            })
            .collect(),
        // A denied execution collapses to its reason, or the AI SDK's default
        // denial sentinel when none was given.
        // <https://github.com/vercel/ai/blob/8e650ab809ac47de5d16f26bf544a9a73b0d39a3/packages/openai/src/responses/convert-to-openai-responses-input.ts>
        ToolResultOutput::ExecutionDenied { reason } => reason
            .clone()
            .unwrap_or_else(|| "Tool call execution denied.".to_string()),
    }
}

/// Render the URL field used by the existing Chat and Responses media codecs.
/// A provider file reference has no URL form and yields `None`; callers render
/// it as a `file_id` where the wire has one.
pub(crate) fn data_to_url(data: &DataContent, media_type: &str) -> Option<String> {
    match data {
        DataContent::Base64 { data } => Some(format!("data:{media_type};base64,{data}")),
        DataContent::Url { url } => Some(url.clone()),
        DataContent::ProviderFile { .. } => None,
    }
}

/// Infer an IANA media type from the extension of a file name or URL path, for
/// wire forms that carry a file without its type.
pub(crate) fn media_type_from_path(path: &str) -> Option<&'static str> {
    let name = path.split(['?', '#']).next()?.rsplit('/').next()?;
    let (_, extension) = name.rsplit_once('.')?;
    let media_type = match extension.to_ascii_lowercase().as_str() {
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "json" => "application/json",
        "xml" => "application/xml",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => return None,
    };
    Some(media_type)
}

/// Decode inline base64 bytes as UTF-8 text, for wire forms that carry plain
/// text documents as text rather than bytes.
pub(crate) fn text_from_base64(data: &str) -> Option<String> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .ok()?;
    String::from_utf8(bytes).ok()
}

/// Decode the existing URL-or-data-URI representation without changing its
/// historical fallback to a URL for other inputs.
pub(crate) fn data_from_url(value: &str) -> (Option<String>, DataContent) {
    if let Some(rest) = value.strip_prefix("data:")
        && let Some((meta, payload)) = rest.split_once(',')
        && meta.contains(";base64")
    {
        let media_type = meta
            .split(';')
            .next()
            .filter(|m| !m.is_empty())
            .map(str::to_string);
        return (
            media_type,
            DataContent::Base64 {
                data: payload.to_string(),
            },
        );
    }
    (
        None,
        DataContent::Url {
            url: value.to_string(),
        },
    )
}

/// Fill a missing provider citation identity with the established URL/index key.
pub fn synthesize_source_id(url: &str, index: usize) -> String {
    format!("{url}#{index}")
}

/// Build a JSON object from unordered wire members. The names are sorted
/// because map order is random: two renderings of one request would otherwise
/// differ in their bytes.
pub(crate) fn sorted_object(
    members: HashMap<String, serde_json::Value>,
) -> serde_json::Map<String, serde_json::Value> {
    let mut object: serde_json::Map<_, _> = members.into_iter().collect();
    object.sort_keys();
    object
}

/// Select source-owned extras only for their original protocol, together with
/// server defaults, sorted by name so that every rendering has the same bytes.
/// A server default follows the source value of the same name, which wins in
/// the renderers.
pub fn extras_for_protocol<'a>(
    params: &'a GenerationParams,
    protocol: &'a ApiProtocol,
) -> impl Iterator<Item = (&'a String, &'a serde_json::Value)> + 'a {
    let source_matches = params
        .extra_protocol
        .as_ref()
        .is_some_and(|source| source == protocol);
    let mut extras: Vec<_> = params
        .extra
        .iter()
        .filter(|_| source_matches)
        .chain(&params.supplemental_extra)
        .collect();
    extras.sort_by_key(|(name, _)| *name);
    extras.into_iter()
}

/// Read one outbound field, preferring source-wire data over server defaults.
pub fn extra_value_for_protocol<'a>(
    params: &'a GenerationParams,
    protocol: &ApiProtocol,
    key: &str,
) -> Option<&'a serde_json::Value> {
    let source_value = params
        .extra_protocol
        .as_ref()
        .is_some_and(|source| source == protocol)
        .then(|| params.extra.get(key))
        .flatten();
    source_value.or_else(|| params.supplemental_extra.get(key))
}
