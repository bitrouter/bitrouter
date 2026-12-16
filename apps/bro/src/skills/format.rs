//! Local SKILL.md frontmatter. Name rules follow <https://agentskills.io/specification>.

use serde::Deserialize;
use std::collections::BTreeMap;

/// Format or local discovery failure, independent of harness execution.
#[derive(Debug, thiserror::Error)]
pub(super) enum Error {
    /// The required opening or closing frontmatter fence is missing.
    #[error("SKILL.md has no YAML frontmatter block")]
    MissingFrontmatter,
    /// The frontmatter is not a supported YAML mapping.
    #[error("frontmatter parse error: {0}")]
    Frontmatter(String),
    /// The name is outside the shared Agent Skills grammar.
    #[error("invalid skill name {0:?}")]
    InvalidSkillName(String),
    /// Reading or discovering a local skill failed.
    #[error("io error: {0}")]
    Io(String),
}

/// Result of parsing, validating or discovering a local skill.
pub(super) type Result<T> = std::result::Result<T, Error>;

/// Validate the portable Unicode Agent Skills name grammar.
fn valid_agent_skill_name(name: &str) -> bool {
    (1..=64).contains(&name.chars().count())
        && name.chars().all(|c| {
            c == '-'
                || (c.is_alphanumeric()
                    && !c.is_uppercase()
                    && c.to_lowercase().eq(std::iter::once(c)))
        })
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
}

fn is_valid_skill_description(description: &str) -> bool {
    !description.trim().is_empty() && description.chars().count() <= 1024
}

/// Validate the same name grammar for offline CLI and harness consumers.
pub(super) fn validate_skill_name(name: &str) -> Result<()> {
    if !valid_agent_skill_name(name) {
        return Err(Error::InvalidSkillName(name.into()));
    }
    Ok(())
}

/// Parsed frontmatter from a `SKILL.md` file.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub(super) struct SkillFrontmatter {
    /// Canonical skill name (filesystem slug).
    pub(super) name: String,
    /// Human-readable description.
    pub(super) description: String,
    /// Freeform metadata map (version, author, tags, …).
    #[serde(default)]
    metadata: BTreeMap<String, serde_json::Value>,
}

impl SkillFrontmatter {
    /// Shared content validation, independent of a content-addressed storage path.
    pub(super) fn validate(&self) -> Result<()> {
        validate_skill_name(&self.name)?;
        if !is_valid_skill_description(&self.description) {
            return Err(Error::Frontmatter(
                "description must be 1-1024 characters".into(),
            ));
        }
        Ok(())
    }
}

/// Extract the YAML frontmatter block (the text between the first pair of `---`
/// fence lines) from `SKILL.md` content. Returns `None` when there is no
/// opening fence or no closing fence.
///
/// The closing fence must be a line that is *exactly* `---` (ignoring a
/// trailing `\r`), so a `----` divider or a `---` appearing inside a YAML value
/// does not prematurely terminate the block.
fn extract_frontmatter_block(content: &str) -> Option<&str> {
    let rest = content.strip_prefix("---")?;
    // The opening fence line may carry a trailing `\r`; require it to be
    // followed by a newline so a leading `---word` isn't mistaken for a fence.
    let rest = rest
        .strip_prefix('\n')
        .or_else(|| rest.strip_prefix("\r\n"))?;
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        let text = line.strip_suffix('\n').unwrap_or(line);
        let text = text.strip_suffix('\r').unwrap_or(text);
        if text == "---" {
            return Some(&rest[..offset]);
        }
        offset += line.len();
    }
    None
}

/// Parse the frontmatter from `SKILL.md` content.
pub(super) fn parse_frontmatter(content: &str) -> Result<SkillFrontmatter> {
    let block = extract_frontmatter_block(content).ok_or(Error::MissingFrontmatter)?;
    let parsed = serde_saphyr::from_str::<SkillFrontmatter>(block)
        .map_err(|e| Error::Frontmatter(e.to_string()))?;
    // Unknown fields must remain JSON-compatible, even though BRO retains the original text.
    let raw = serde_saphyr::from_str::<serde_json::Value>(block)
        .map_err(|e| Error::Frontmatter(e.to_string()))?;
    if !raw.is_object() {
        return Err(Error::Frontmatter(
            "frontmatter must be a YAML mapping".to_string(),
        ));
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn parses_name_and_description() -> TestResult {
        let content = "---\nname: my-skill\ndescription: Does a thing.\n---\n\n# Body\n";
        let fm = parse_frontmatter(content)?;
        assert_eq!(fm.name, "my-skill");
        assert_eq!(fm.description, "Does a thing.");
        assert!(fm.metadata.is_empty());
        Ok(())
    }

    #[test]
    fn parsesmetadata_map() -> TestResult {
        let content = "---\nname: s\ndescription: d\nmetadata:\n  version: \"1.2.0\"\n  internal: true\n---\nbody";
        let fm = parse_frontmatter(content)?;
        assert_eq!(
            fm.metadata.get("version"),
            Some(&serde_json::Value::String("1.2.0".to_string()))
        );
        assert_eq!(
            fm.metadata.get("internal"),
            Some(&serde_json::Value::Bool(true))
        );
        Ok(())
    }

    #[test]
    fn four_dash_line_is_not_a_closing_fence() -> TestResult {
        // A `----` divider must not be mistaken for the `---` closing fence;
        // with no exact `---` closer the frontmatter is malformed.
        let content = "---\nname: s\ndescription: d\n----\nmore\n";
        let err = parse_frontmatter(content)
            .err()
            .ok_or("no exact --- fence")?;
        assert!(matches!(err, Error::MissingFrontmatter));
        Ok(())
    }

    #[test]
    fn inner_dashes_do_not_truncate_block() -> TestResult {
        // A `----` value before the real fence must not cut the block short.
        let content = "---\nname: s\ndescription: d\nnote: \"----\"\n---\nbody\n";
        let fm = parse_frontmatter(content)?;
        assert_eq!(fm.name, "s");
        assert_eq!(fm.description, "d");
        Ok(())
    }

    #[test]
    fn missing_frontmatter_is_an_error() -> TestResult {
        let err = parse_frontmatter("# Just a heading\n")
            .err()
            .ok_or("no fence")?;
        assert!(matches!(err, Error::MissingFrontmatter));
        Ok(())
    }

    #[test]
    fn unterminated_frontmatter_is_missing() -> TestResult {
        let err = parse_frontmatter("---\nname: s\n")
            .err()
            .ok_or("no closing fence")?;
        assert!(matches!(err, Error::MissingFrontmatter));
        Ok(())
    }

    #[test]
    fn malformed_yaml_is_a_parse_error() -> TestResult {
        // Missing the required `description` field.
        let err = parse_frontmatter("---\nname: s\n---\n")
            .err()
            .ok_or("incomplete")?;
        assert!(matches!(err, Error::Frontmatter(_)));
        Ok(())
    }

    #[test]
    fn agent_skill_name_grammar() -> TestResult {
        let cases: Vec<(String, bool)> = serde_json::from_str(include_str!(
            "../../../../specs/behavior/bro/skill-names.json"
        ))?;
        for (name, valid) in cases {
            assert_eq!(validate_skill_name(&name).is_ok(), valid, "{name:?}");
        }
        Ok(())
    }

    #[test]
    fn crlf_frontmatter_accepts_unknown_keys() -> TestResult {
        let fm = parse_frontmatter(
            "---\r\nname: review\r\ndescription: test\r\nextra: yes\r\n---\r\nbody",
        )?;
        fm.validate()?;
        assert_eq!(fm.name, "review");
        Ok(())
    }
}
