//! Semantic request identity, derived before native parsing can round a number.
use std::collections::BTreeMap;

use axum::http::HeaderMap;
use serde::{
    Deserialize, Deserializer,
    de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor},
};
use serde_json::value::RawValue;
use sha2::{Digest, Sha256};

// Frozen with the first persisted execution IDs. Independent of the live wire tag.
const IDENTITY_REVISION: &[u8] = b"executions/1.0.0-beta.1";

pub(super) type Fingerprint = [u8; 32];

pub(super) fn fingerprint(
    body: &[u8],
    headers: &HeaderMap,
    messages: bool,
) -> Result<Fingerprint, serde_json::Error> {
    let raw: &RawValue = serde_json::from_slice(body)?;
    let mut hash = Sha256::new();
    hash.update(IDENTITY_REVISION);
    hash.update([0]);
    hash.update(digest(raw, 0)?);
    if let Some(format) = headers.get(super::retained::HEADER) {
        hash.update(b"\0retain-output:");
        hash.update(format.as_bytes());
    }
    if messages {
        for name in ["anthropic-version", "anthropic-beta"] {
            let values = headers.get_all(name);
            length(&mut hash, values.iter().count());
            for value in values.iter() {
                let value = value.to_str().map_err(de::Error::custom)?;
                bytes(&mut hash, value.trim_matches([' ', '\t']).as_bytes());
            }
        }
    }
    Ok(hash.finalize().into())
}

fn length(hash: &mut Sha256, count: usize) {
    hash.update((count as u64).to_be_bytes());
}

fn bytes(hash: &mut Sha256, bytes: &[u8]) {
    length(hash, bytes.len());
    hash.update(bytes);
}

/// Number tokens are valid JSON at this point. Hash a signed coefficient and
/// base-ten exponent, with no leading or trailing coefficient zeros. Exponents
/// stay fixed-width even for scientific notation with a huge magnitude.
/// https://www.rfc-editor.org/rfc/rfc8259#section-6
fn number(hash: &mut Sha256, raw: &str) -> Option<()> {
    let (negative, raw) = match raw.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, raw),
    };
    let (coefficient, exponent) = raw.split_once(['e', 'E']).unwrap_or((raw, "0"));
    let (whole, fraction) = coefficient.split_once('.').unwrap_or((coefficient, ""));
    let digits: Vec<_> = whole.bytes().chain(fraction.bytes()).collect();
    let Some(first) = digits.iter().position(|digit| *digit != b'0') else {
        hash.update(b"0");
        return Some(());
    };
    let last = digits.iter().rposition(|digit| *digit != b'0')?;
    let exponent = exponent
        .parse::<i64>()
        .ok()?
        .checked_sub(i64::try_from(fraction.len()).ok()?)?
        .checked_add(i64::try_from(digits.len() - last - 1).ok()?)?;
    hash.update([if negative { b'-' } else { b'+' }]);
    bytes(hash, &digits[first..=last]);
    hash.update(exponent.to_be_bytes());
    Some(())
}

fn digest(raw: &RawValue, depth: usize) -> Result<Fingerprint, serde_json::Error> {
    if depth >= 128 {
        return Err(de::Error::custom("execution JSON nesting limit"));
    }
    let mut hash = Sha256::new();
    let mut decoder = serde_json::Deserializer::from_str(raw.get());
    match raw.get().as_bytes().first() {
        Some(b'-' | b'0'..=b'9') => {
            hash.update(b"N");
            number(&mut hash, raw.get()).ok_or_else(|| {
                <serde_json::Error as de::Error>::custom("unrepresentable execution number")
            })?;
        }
        Some(b'{' | b'[') => {
            return decoder.deserialize_any(Children { depth: depth + 1 });
        }
        Some(b'"') => {
            hash.update(b"S");
            bytes(&mut hash, String::deserialize(&mut decoder)?.as_bytes());
        }
        Some(b'n' | b't' | b'f') => hash.update(raw.get()),
        _ => return Err(de::Error::custom("invalid execution JSON token")),
    }
    Ok(hash.finalize().into())
}

struct Children {
    depth: usize,
}

impl<'de> DeserializeSeed<'de> for Children {
    type Value = Fingerprint;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        let raw = <&RawValue>::deserialize(d)?;
        digest(raw, self.depth).map_err(de::Error::custom)
    }
}

impl<'de> Visitor<'de> for Children {
    type Value = Fingerprint;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("JSON arrays and objects without duplicate keys")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
        let mut members = BTreeMap::new();
        while let Some(key) = map.next_key::<String>()? {
            let std::collections::btree_map::Entry::Vacant(entry) = members.entry(key) else {
                return Err(de::Error::custom("duplicate execution JSON key"));
            };
            let value = map.next_value_seed(Children { depth: self.depth })?;
            // Wire validation has already selected an equivalent submission grammar.
            // Preserve the original persisted hash domain and top-level member.
            // Native objects can independently carry a semantic spec_version.
            if self.depth == 1 && entry.key() == "spec_version" {
                let mut hash = Sha256::new();
                hash.update(b"S");
                bytes(&mut hash, IDENTITY_REVISION);
                entry.insert(hash.finalize().into());
            } else {
                entry.insert(value);
            }
        }
        let mut hash = Sha256::new();
        hash.update(b"O");
        for (key, value) in members {
            bytes(&mut hash, key.as_bytes());
            hash.update(value);
        }
        Ok(hash.finalize().into())
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut seq: S) -> Result<Self::Value, S::Error> {
        let mut hash = Sha256::new();
        hash.update(b"A");
        while let Some(value) = seq.next_element_seed(Children { depth: self.depth })? {
            hash.update(value);
        }
        Ok(hash.finalize().into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_decimal_and_object_spelling_without_rounding() -> anyhow::Result<()> {
        let hash = |body: &str| fingerprint(body.as_bytes(), &HeaderMap::new(), false);
        assert_eq!(
            hash(r#"{"x":1,"a":["a",0.012,-0.0]}"#)?,
            hash(r#"{ "a":["\u0061",12e-3,0], "x":1.00e+0 }"#)?,
        );
        assert_ne!(
            hash(r#"{"x":9007199254740992.0}"#)?,
            hash(r#"{"x":9007199254740993.0}"#)?
        );
        assert_ne!(hash(r#"{"x":[1,2]}"#)?, hash(r#"{"x":[2,1]}"#)?);
        assert!(hash(r#"{"x":[{"a":1,"\u0061":2}]}"#).is_err());
        assert!(hash(r#"{"x":1e9999999999999999999999}"#).is_err());
        Ok(())
    }

    #[test]
    fn headers_are_ordered_and_only_material_for_messages() -> anyhow::Result<()> {
        let mut left = HeaderMap::new();
        left.append("anthropic-beta", " alpha ".parse()?);
        left.append("anthropic-beta", "beta".parse()?);
        let mut right = HeaderMap::new();
        right.append("anthropic-beta", "beta".parse()?);
        right.append("anthropic-beta", "alpha".parse()?);
        let body = b"{}";
        assert_ne!(
            fingerprint(body, &left, true)?,
            fingerprint(body, &right, true)?
        );
        assert_eq!(
            fingerprint(body, &left, false)?,
            fingerprint(body, &right, false)?
        );
        right.clear();
        right.append("anthropic-beta", "alpha".parse()?);
        right.append("anthropic-beta", "beta".parse()?);
        assert_eq!(
            fingerprint(body, &left, true)?,
            fingerprint(body, &right, true)?
        );
        Ok(())
    }
}
