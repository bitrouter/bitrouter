//! Bounded and versioned input before the writer can claim an execution.
use axum::http::{HeaderMap, HeaderValue, header};
use bitrouter_ai::executions::{CancelRequest, FenceRequest, Protocol, Routing, Submission};
use chrono::{DateTime, Utc};

use super::identity::{Fingerprint, fingerprint};

pub(super) struct Parsed {
    pub(super) submission: Submission,
    pub(super) fingerprint: Fingerprint,
    pub(super) accept_before: Option<DateTime<Utc>>,
}

pub(super) fn submission(body: &[u8], headers: &HeaderMap) -> Result<Parsed, Invalid> {
    let wire: Submission = serde_json::from_slice(body).map_err(|_| Invalid)?;
    let accept_before = wire
        .limits
        .as_ref()
        .and_then(|limits| limits.accept_before.as_deref())
        .map(|time| {
            if !time.ends_with('Z') {
                return Err(Invalid);
            }
            DateTime::parse_from_rfc3339(time)
                .map(|parsed| parsed.with_timezone(&Utc))
                .map_err(|_| Invalid)
        })
        .transpose()?;
    match wire.routing.as_ref() {
        Some(Routing::Policy { policy }) if policy.is_empty() => return Err(Invalid),
        Some(Routing::Targets { targets }) => {
            let mut seen = std::collections::HashSet::with_capacity(targets.len().min(64));
            if !(1..=64).contains(&targets.len())
                || !targets
                    .iter()
                    .all(|target| !target.is_empty() && seen.insert(target))
            {
                return Err(Invalid);
            }
        }
        _ => {}
    }
    // Validate the original document first, including duplicate keys and exact
    // numeric spelling in the native body. Policy destinations are sets.
    let messages = wire.input.protocol == Protocol::Messages;
    let original = fingerprint(body, headers, messages).map_err(|_| Invalid)?;
    let mut envelope: std::collections::BTreeMap<String, &serde_json::value::RawValue> =
        serde_json::from_slice(body).map_err(|_| Invalid)?;
    let explicit_policy = envelope.remove("protocol_policy").is_some();
    let explicit_evidence = !wire.source_evidence && envelope.remove("source_evidence").is_some();
    let fingerprint = if explicit_policy || explicit_evidence {
        let normalized;
        if !wire.protocol_policy.is_default() {
            normalized =
                serde_json::value::to_raw_value(&wire.protocol_policy).map_err(|_| Invalid)?;
            envelope.insert("protocol_policy".into(), &normalized);
        }
        fingerprint(
            &serde_json::to_vec(&envelope).map_err(|_| Invalid)?,
            headers,
            messages,
        )
        .map_err(|_| Invalid)?
    } else {
        original
    };
    Ok(Parsed {
        submission: wire,
        fingerprint,
        accept_before,
    })
}

pub(super) fn fence(body: &[u8]) -> Result<FenceRequest, Invalid> {
    serde_json::from_slice(body).map_err(|_| Invalid)
}

pub(super) fn cancel(body: &[u8]) -> Result<CancelRequest, Invalid> {
    serde_json::from_slice(body).map_err(|_| Invalid)
}

#[derive(Debug, thiserror::Error)]
#[error("invalid execution envelope")]
pub(super) struct Invalid;

/// Anthropic betas that only change how a request is generated or streamed.
/// Any other value is dropped, not refused: harnesses such as Claude Code
/// send profile and provider-feature betas on every request. A beta that
/// enables a provider-side feature (the Files API, MCP, code execution, web
/// fetch) or a differently priced mode never reaches the shared upstream
/// account; the body checks refuse the members and tools that would need it.
const FORWARDED_BETAS: [&str; 11] = [
    "interleaved-thinking-2025-05-14",
    "fine-grained-tool-streaming-2025-05-14",
    "token-efficient-tools-2025-02-19",
    "output-128k-2025-02-19",
    "prompt-caching-2024-07-31",
    "context-management-2025-06-27",
    "structured-outputs-2025-11-13",
    "effort-2025-11-24",
    "computer-use-2024-10-22",
    "computer-use-2025-01-24",
    "computer-use-2025-11-24",
];

/// The Messages API version Core's codec speaks.
const MESSAGES_VERSION: &str = "2023-06-01";

/// The `anthropic-version` values a Messages submission may name. An absent
/// header means `2023-06-01`. `2026-10-21` only adds request refusals, so a
/// request that passes them means the same under `2023-06-01`.
/// <https://platform.claude.com/docs/en/api/migration-2026-10-21>
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MessagesVersion {
    V2023_06_01,
    V2026_10_21,
}

impl MessagesVersion {
    /// `None` for another value or more than one value.
    pub(super) fn of(headers: &HeaderMap) -> Option<Self> {
        let mut values = headers.get_all("anthropic-version").iter();
        let version = match values.next().map(|value| value.to_str().map(str::trim)) {
            None | Some(Ok(MESSAGES_VERSION)) => Self::V2023_06_01,
            Some(Ok("2026-10-21")) => Self::V2026_10_21,
            Some(_) => return None,
        };
        values.next().is_none().then_some(version)
    }

    /// Whether the native body meets this version's request rules.
    /// `2026-10-21` refuses non-null `temperature`, `top_p` and `top_k`, a
    /// `document` block directly in an `assistant` message, and cited user text.
    pub(super) fn admits(self, body: &serde_json::Value) -> bool {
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

/// The request identity keeps the raw `anthropic-version` and `anthropic-beta`
/// values. Only the forwarded copy changes, so a later allowlist change cannot
/// change the identity of an admitted execution. Every admitted version means
/// the same as `2023-06-01` once its rules pass. The forwarded copy therefore
/// names that version, which every Messages upstream accepts.
pub(super) fn native_headers(headers: &HeaderMap, protocol: Protocol) -> HeaderMap {
    let mut result = HeaderMap::new();
    if protocol == Protocol::Messages {
        if headers.contains_key("anthropic-version") {
            result.insert(
                "anthropic-version",
                HeaderValue::from_static(MESSAGES_VERSION),
            );
        }
        for value in headers.get_all("anthropic-beta") {
            let betas = value
                .to_str()
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|beta| FORWARDED_BETAS.contains(beta))
                .collect::<Vec<_>>()
                .join(",");
            if let Ok(value) = HeaderValue::from_str(&betas)
                && !betas.is_empty()
            {
                result.append("anthropic-beta", value);
            }
        }
    }
    result
}

pub(super) fn accepts_events(headers: &HeaderMap) -> bool {
    let mut values = headers.get_all(header::ACCEPT).iter().peekable();
    if values.peek().is_none() {
        return true;
    }
    // More specific media ranges override wildcards, including an explicit q=0.
    // https://www.rfc-editor.org/rfc/rfc9110.html#section-12.5.1
    let mut candidates = [None::<bool>; 6];
    for value in values {
        let Ok(value) = value.to_str() else {
            return false;
        };
        for entry in value.split(',') {
            let mut parts = entry.split(';').map(str::trim);
            let kind = parts.next().unwrap_or_default();
            let index = if kind.eq_ignore_ascii_case("text/event-stream") {
                2
            } else if kind.eq_ignore_ascii_case("text/*") {
                1
            } else if kind == "*/*" {
                0
            } else {
                continue;
            };
            let mut accepted = true;
            let mut charset = false;
            let mut matches = true;
            for parameter in parts {
                let Some((name, value)) = parameter.split_once('=') else {
                    matches = false;
                    break;
                };
                if name.trim().eq_ignore_ascii_case("q") {
                    accepted = quality(value.trim()).is_some_and(|value| value > 0);
                    break;
                }
                // SSE is UTF-8. A nonmatching media parameter does not block
                // a less specific range from accepting this representation.
                if !name.trim().eq_ignore_ascii_case("charset")
                    || !value.trim().trim_matches('"').eq_ignore_ascii_case("utf-8")
                    || charset
                {
                    matches = false;
                    break;
                }
                charset = true;
            }
            if matches {
                let current = candidates[2 * index + usize::from(charset)].get_or_insert(false);
                *current |= accepted;
            }
        }
    }
    candidates
        .into_iter()
        .rev()
        .flatten()
        .next()
        .unwrap_or(false)
}

fn quality(raw: &str) -> Option<u16> {
    let (integer, fraction) = raw.split_once('.').unwrap_or((raw, ""));
    if !matches!(integer, "0" | "1")
        || fraction.len() > 3
        || !fraction.bytes().all(|digit| digit.is_ascii_digit())
    {
        return None;
    }
    let fraction_value = fraction
        .bytes()
        .fold(0u16, |value, digit| value * 10 + u16::from(digit - b'0'));
    if integer == "1" {
        (fraction_value == 0).then_some(1000)
    } else {
        Some(fraction_value * 10u16.pow(3 - fraction.len() as u32))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwards_only_allowlisted_betas_and_keeps_raw_identity() -> anyhow::Result<()> {
        let body = br#"{"spec_version":"executions/1.0.0-beta.4","input":{"protocol":"messages","body":{"model":"m"}}}"#;
        let mut claude_code = HeaderMap::new();
        claude_code.insert("anthropic-version", "2023-06-01".parse()?);
        claude_code.append(
            "anthropic-beta",
            "claude-code-20250219,context-management-2025-06-27".parse()?,
        );
        claude_code.append(
            "anthropic-beta",
            " interleaved-thinking-2025-05-14 ".parse()?,
        );
        let forwarded = native_headers(&claude_code, Protocol::Messages);
        assert_eq!(
            forwarded
                .get_all("anthropic-beta")
                .iter()
                .collect::<Vec<_>>(),
            [
                "context-management-2025-06-27",
                "interleaved-thinking-2025-05-14"
            ]
        );
        assert_eq!(forwarded.get_all("anthropic-version").iter().count(), 1);

        let mut dropped = HeaderMap::new();
        dropped.insert(
            "anthropic-beta",
            "files-api-2025-04-14,context-1m-2025-08-07".parse()?,
        );
        assert!(native_headers(&dropped, Protocol::Messages).is_empty());
        assert!(native_headers(&claude_code, Protocol::Responses).is_empty());

        // Identity keeps the raw values: a dropped beta still distinguishes
        // two submissions.
        let mut filtered = HeaderMap::new();
        filtered.insert("anthropic-version", "2023-06-01".parse()?);
        filtered.insert(
            "anthropic-beta",
            "context-management-2025-06-27,interleaved-thinking-2025-05-14".parse()?,
        );
        let identity = |headers: &HeaderMap| -> anyhow::Result<Fingerprint> {
            Ok(submission(body, headers)
                .map_err(|_| anyhow::anyhow!("invalid submission"))?
                .fingerprint)
        };
        assert_ne!(identity(&claude_code)?, identity(&filtered)?);
        Ok(())
    }

    #[test]
    fn admits_two_messages_versions_and_forwards_the_codec_version() -> anyhow::Result<()> {
        let headers = |values: &[&str]| -> anyhow::Result<HeaderMap> {
            let mut headers = HeaderMap::new();
            for value in values {
                headers.append("anthropic-version", value.parse()?);
            }
            Ok(headers)
        };
        for (values, version) in [
            (&[][..], Some(MessagesVersion::V2023_06_01)),
            (&["2023-06-01"][..], Some(MessagesVersion::V2023_06_01)),
            (&[" 2026-10-21 "][..], Some(MessagesVersion::V2026_10_21)),
            (&["2027-01-01"][..], None),
            (&["2023-06-01", "2023-06-01"][..], None),
        ] {
            assert_eq!(
                MessagesVersion::of(&headers(values)?),
                version,
                "{values:?}"
            );
        }
        let current = headers(&["2026-10-21"])?;
        let forwarded = native_headers(&current, Protocol::Messages);
        assert_eq!(
            forwarded
                .get_all("anthropic-version")
                .iter()
                .collect::<Vec<_>>(),
            ["2023-06-01"]
        );
        assert!(native_headers(&HeaderMap::new(), Protocol::Messages).is_empty());

        let body = br#"{"spec_version":"executions/1.0.0-beta.4","input":{"protocol":"messages","body":{"model":"m"}}}"#;
        let identity = |headers: &HeaderMap| -> anyhow::Result<Fingerprint> {
            Ok(submission(body, headers)
                .map_err(|_| anyhow::anyhow!("invalid submission"))?
                .fingerprint)
        };
        assert_ne!(identity(&current)?, identity(&headers(&["2023-06-01"])?)?);
        Ok(())
    }

    #[test]
    fn version_2026_10_21_refuses_only_its_new_request_shapes() {
        use serde_json::json;
        let text = json!({"type":"text","text":"t"});
        let cited = json!({"type":"text","text":"t","citations":[{"type":"char_location"}]});
        let uncited = json!({"type":"text","text":"t","citations":[]});
        let search = |text: &serde_json::Value| json!({"type":"search_result","source":"s","title":"t","content":[text],"citations":{"enabled":true}});
        let document = json!({"type":"document","source":{"type":"text","media_type":"text/plain","data":"d"}});
        let user = |block: serde_json::Value| json!({"role":"user","content":[block]});
        let assistant = |block: serde_json::Value| json!({"role":"assistant","content":[block]});
        let request = |messages: Vec<serde_json::Value>| json!({"model":"m","messages":messages});
        let mut sampled = request(vec![user(text.clone())]);
        sampled["top_k"] = json!(5);
        let mut null_sampling = request(vec![user(text.clone())]);
        null_sampling["temperature"] = serde_json::Value::Null;
        let mut default_sampling = request(vec![user(text.clone())]);
        default_sampling["temperature"] = json!(1);
        let tool_result = |block: serde_json::Value| json!({"type":"tool_result","tool_use_id":"toolu_1","content":[block]});
        let fetched = json!({"type":"web_fetch_tool_result","tool_use_id":"srvtoolu_1",
            "content":{"type":"web_fetch_result","url":"u","content":document.clone()}});
        for (body, admitted) in [
            (request(vec![user(text.clone())]), true),
            (
                json!({"model":"m","messages":[{"role":"user","content":"hi"}]}),
                true,
            ),
            (null_sampling, true),
            (sampled, false),
            (default_sampling, false),
            (request(vec![assistant(document.clone())]), false),
            (request(vec![user(document.clone())]), true),
            (request(vec![assistant(fetched)]), true),
            (request(vec![user(cited.clone())]), false),
            (request(vec![user(uncited)]), true),
            (request(vec![assistant(cited.clone())]), true),
            (request(vec![user(search(&cited))]), false),
            (request(vec![user(search(&text))]), true),
            (request(vec![user(tool_result(search(&cited)))]), false),
            (request(vec![user(tool_result(cited.clone()))]), true),
        ] {
            assert!(MessagesVersion::V2023_06_01.admits(&body), "{body}");
            assert_eq!(
                MessagesVersion::V2026_10_21.admits(&body),
                admitted,
                "{body}"
            );
        }
    }

    #[test]
    fn equivalent_upgrade_reuses_the_persisted_beta_one_hash() -> anyhow::Result<()> {
        // Frozen by the beta.1 encoder for the original admitted request, and
        // reused unchanged by beta.2 admissions.
        const ORIGINAL: &str = "1f72d4386c132bed0d5db28f984d7028a5c27614fdef8f2752f4a2741aa36a27";
        let old = r#"{"spec_version":"executions/1.0.0-beta.1","input":{"protocol":"chat_completions","body":{"model":"m","spec_version":"native-1"}}}"#;
        let current = old.replacen("beta.1", "beta.4", 1);
        let headers = HeaderMap::new();
        for retired in ["beta.1", "beta.2", "beta.3"] {
            let retired = old.replacen("beta.1", retired, 1);
            assert!(submission(retired.as_bytes(), &headers).is_err());
        }
        let hash = |request: &str| -> anyhow::Result<String> {
            Ok(hex::encode(
                submission(request.as_bytes(), &headers)
                    .map_err(|_| anyhow::anyhow!("invalid current submission"))?
                    .fingerprint,
            ))
        };
        assert_eq!(hash(&current)?, ORIGINAL);
        assert_ne!(hash(&current.replace("native-1", "native-2"))?, ORIGINAL);
        Ok(())
    }

    #[test]
    fn conversion_policy_hashes_the_set_and_preserves_historical_default() -> anyhow::Result<()> {
        use serde_json::json;
        let mut body = json!({"spec_version":bitrouter_ai::executions::SPEC_VERSION,"input":{"protocol":"responses","body":{"model":"m"}}});
        let fingerprint = |body: &serde_json::Value| -> anyhow::Result<Fingerprint> {
            Ok(submission(&serde_json::to_vec(body)?, &HeaderMap::new())?.fingerprint)
        };
        let default = fingerprint(&body)?;
        body["source_evidence"] = json!(false);
        body["protocol_policy"] = json!({"mode":"all_compatible"});
        assert_eq!(default, fingerprint(&body)?);
        body["protocol_policy"] =
            json!({"mode":"allowlist","routes":{"responses":["messages","responses"]}});
        let allowlist = fingerprint(&body)?;
        assert_ne!(default, allowlist);
        body["protocol_policy"]["routes"]["responses"] = json!(["responses", "messages"]);
        assert_eq!(allowlist, fingerprint(&body)?);
        body["source_evidence"] = json!(true);
        assert_ne!(allowlist, fingerprint(&body)?);
        Ok(())
    }

    #[test]
    fn accepts_only_positive_quality_matching_sse() -> anyhow::Result<()> {
        let mut headers = HeaderMap::new();
        assert!(accepts_events(&headers));
        for (value, accepted) in [
            ("application/json", false),
            ("text/*;q=0.2, application/json", true),
            ("*/*, text/event-stream;q=0", false),
            ("text/event-stream; charset=utf-8; q=0.1", true),
            ("text/event-stream;q=1.001", false),
            ("text/event-stream;charset=iso-8859-1, */*;q=1", true),
            (
                "text/event-stream;q=1,text/event-stream;charset=utf-8;q=0",
                false,
            ),
        ] {
            headers.insert(header::ACCEPT, value.parse()?);
            assert_eq!(accepts_events(&headers), accepted, "{value}");
        }
        Ok(())
    }

    #[test]
    fn preserves_original_body_and_checks_the_closed_envelope() -> anyhow::Result<()> {
        let mut headers = HeaderMap::new();
        headers.append("anthropic-beta", "interleaved-thinking-2025-05-14".parse()?);
        headers.append("authorization", "Bearer ignored-here".parse()?);
        let body = br#"{
          "spec_version":"executions/1.0.0-beta.4",
          "routing":{"targets":["dep"]},
          "limits":{"accept_before":"2026-12-01T10:15:16Z"},
          "input":{"protocol":"messages","body":{"model":"m","other":9007199254740993.0}}
        }"#;
        let parsed = submission(body, &headers)?;
        assert_eq!(parsed.submission.input.protocol, Protocol::Messages);
        assert_eq!(
            parsed.accept_before.map(|time| time.timestamp()),
            Some(1796120116)
        );
        assert_ne!(
            parsed.fingerprint,
            submission(body, &HeaderMap::new())?.fingerprint
        );
        assert_eq!(native_headers(&headers, Protocol::Messages).len(), 1);
        assert!(native_headers(&headers, Protocol::ChatCompletions).is_empty());
        assert!(fence(br#"{"spec_version":"executions/1.0.0-beta.4"}"#).is_ok());
        assert!(fence(br#"{"spec_version":"executions/1.0.0-beta.4","other":0}"#).is_err());
        Ok(())
    }
}
