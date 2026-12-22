//! Shared Messages API version admission for generation and native counts.
use axum::http::HeaderMap;

pub(crate) const DEFAULT_API_VERSION: &str = "2023-06-01";

/// The `anthropic-version` values a Messages submission may name. An absent
/// header means `2023-06-01`. `2026-10-21` only adds request refusals, so a
/// request that passes them means the same under `2023-06-01`.
/// <https://platform.claude.com/docs/en/api/migration-2026-10-21>
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MessagesVersion {
    V2023_06_01,
    V2026_10_21,
}

impl MessagesVersion {
    /// `None` for another value or more than one value.
    pub(crate) fn of(headers: &HeaderMap) -> Option<Self> {
        let mut values = headers.get_all("anthropic-version").iter();
        let version = match values.next().map(|value| value.to_str().map(str::trim)) {
            None | Some(Ok(DEFAULT_API_VERSION)) => Self::V2023_06_01,
            Some(Ok("2026-10-21")) => Self::V2026_10_21,
            Some(_) => return None,
        };
        values.next().is_none().then_some(version)
    }

    /// Whether the native body meets this version's request rules.
    /// `2026-10-21` refuses non-null `temperature`, `top_p` and `top_k`, a
    /// `document` block directly in an `assistant` message, and cited user text.
    pub(crate) fn admits(self, body: &serde_json::Value) -> bool {
        if self == Self::V2023_06_01 {
            return true;
        }
        let sampling = ["temperature", "top_p", "top_k"]
            .iter()
            .any(|name| body.get(name).is_some_and(|value| !value.is_null()));
        !sampling
            && blocks(body, "messages").all(|message| {
                match message.get("role").and_then(serde_json::Value::as_str) {
                    Some("assistant") => {
                        !blocks(message, "content").any(|block| kind(block) == "document")
                    }
                    Some("user") => !blocks(message, "content").any(cited_user_text),
                    _ => true,
                }
            })
    }
}

fn blocks<'a>(
    value: &'a serde_json::Value,
    member: &str,
) -> impl Iterator<Item = &'a serde_json::Value> {
    value
        .get(member)
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
}

fn kind(block: &serde_json::Value) -> &str {
    block
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
}

/// A `text` block with non-empty `citations`, directly in a user message or
/// in a `search_result`, including one inside a `tool_result`.
fn cited_user_text(block: &serde_json::Value) -> bool {
    fn cited(block: &serde_json::Value) -> bool {
        kind(block) == "text"
            && block
                .get("citations")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|citations| !citations.is_empty())
    }
    fn search_result(block: &serde_json::Value) -> bool {
        kind(block) == "search_result" && blocks(block, "content").any(cited)
    }
    cited(block)
        || search_result(block)
        || (kind(block) == "tool_result" && blocks(block, "content").any(search_result))
}
