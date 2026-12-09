//! Bounded and versioned input before the writer can claim an execution.
use axum::http::{HeaderMap, header};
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
    let fingerprint = fingerprint(body, headers, wire.input.protocol == Protocol::Messages)
        .map_err(|_| Invalid)?;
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

pub(super) fn native_headers(headers: &HeaderMap, protocol: Protocol) -> HeaderMap {
    let mut result = HeaderMap::new();
    if protocol == Protocol::Messages {
        for name in ["anthropic-version", "anthropic-beta"] {
            for value in headers.get_all(name) {
                result.append(name, value.clone());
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
    fn equivalent_upgrade_reuses_the_persisted_beta_one_hash() -> anyhow::Result<()> {
        // Frozen by the beta.1 encoder for the original admitted request, and
        // reused unchanged by beta.2 admissions.
        const ORIGINAL: &str = "1f72d4386c132bed0d5db28f984d7028a5c27614fdef8f2752f4a2741aa36a27";
        let old = r#"{"spec_version":"executions/1.0.0-beta.1","input":{"protocol":"chat_completions","body":{"model":"m","spec_version":"native-1"}}}"#;
        let current = old.replacen("beta.1", "beta.3", 1);
        let headers = HeaderMap::new();
        for retired in ["beta.1", "beta.2"] {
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
        headers.append("anthropic-beta", "native".parse()?);
        headers.append("authorization", "Bearer ignored-here".parse()?);
        let body = br#"{
          "spec_version":"executions/1.0.0-beta.3",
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
        assert!(fence(br#"{"spec_version":"executions/1.0.0-beta.3"}"#).is_ok());
        assert!(fence(br#"{"spec_version":"executions/1.0.0-beta.3","other":0}"#).is_err());
        Ok(())
    }
}
