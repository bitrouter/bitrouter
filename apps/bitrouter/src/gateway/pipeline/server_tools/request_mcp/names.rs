//! The names that upstream models see for MCP tools.
//!
//! A name depends only on the server and the tool, so the tools of a request
//! and the calls in its history always agree.

use sha2::{Digest, Sha256};

const PREFIX: &str = "mcp__";
/// <https://platform.openai.com/docs/api-reference/chat/create>
const MAX_LENGTH: usize = 64;

pub(super) fn tool_name(server: &str, tool: &str) -> String {
    // The first separator ends the server. With such a server name it could
    // not, and two tools could share a name.
    let ambiguous = server.contains("__") || server.ends_with('_');
    fit(
        format!("{PREFIX}{server}__{tool}"),
        ambiguous,
        &[server, tool],
    )
}

/// The name that stands for a server until its tools are known.
pub(super) fn server_marker(server: &str) -> String {
    fit(format!("{PREFIX}{server}"), false, &[server])
}

fn fit(name: String, ambiguous: bool, parts: &[&str]) -> String {
    let allowed = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-');
    if !ambiguous && name.len() <= MAX_LENGTH && name.chars().all(allowed) {
        return name;
    }
    let mut digest = Sha256::new();
    for part in parts {
        digest.update(part.as_bytes());
        digest.update([0]);
    }
    let suffix: String = digest
        .finalize()
        .iter()
        .take(4)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let mut fitted: String = name
        .chars()
        .map(|c| if allowed(c) { c } else { '_' })
        .take(MAX_LENGTH - suffix.len() - 1)
        .collect();
    fitted.push('_');
    fitted.push_str(&suffix);
    fitted
}

#[cfg(test)]
mod tests {
    use super::{server_marker, tool_name};

    #[test]
    fn names_are_readable_valid_and_distinct() {
        assert_eq!(tool_name("docs", "search"), "mcp__docs__search");
        assert_eq!(server_marker("docs"), "mcp__docs");
        let tool = "x".repeat(80);
        let names = [
            tool_name("a", "b__c"),
            tool_name("a__b", "c"),
            tool_name("a_", "b"),
            tool_name("a", "_b"),
            tool_name("my docs", "search.all"),
            tool_name("my_docs", "search_all"),
            tool_name("docs", &tool),
            tool_name("docs", &format!("{tool}y")),
            tool_name("文档", "搜索"),
        ];
        for (index, name) in names.iter().enumerate() {
            assert!(name.len() <= 64, "{name}");
            assert!(
                name.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-')),
                "{name}"
            );
            assert!(!names[..index].contains(name), "{name} is not unique");
        }
    }
}
