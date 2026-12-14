//! Directed conversion permissions for caller-addressed executions.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser::SerializeMap};

use super::Protocol;

/// Batch preflight results in the caller's original target order.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PreflightResponse {
    /// Executions wire revision.
    pub spec_version: super::Version,
    /// Exactly one result for each authorized submitted target.
    pub results: Vec<Eligibility>,
}

/// One read-only compatibility decision for the exact submitted deployment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Eligibility {
    /// Original immutable deployment reference.
    pub deployment: String,
    /// Deployment's native protocol.
    pub target_protocol: Protocol,
    /// Whether the request can run under both policies.
    pub eligible: bool,
    /// Reason for an ineligible target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Diagnostic>,
}

/// Origin of an execution failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Invalid request, policy, scope or deployment.
    Admission,
    /// Preparing the native provider request.
    RequestConversion,
    /// Reading an actual provider result.
    Upstream,
    /// Producing caller-format model output.
    ResponseConversion,
    /// Lifecycle, cancellation or internal execution failure.
    Execution,
}

/// Safe machine-readable execution error. The message contains no provider bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Diagnostic {
    /// Origin of this observation.
    pub stage: Stage,
    /// Stable wire error code.
    pub code: String,
    /// Safe summary.
    pub message: String,
    /// Actual attempt when known.
    #[serde(deserialize_with = "super::nullable")]
    pub attempt_id: Option<String>,
    /// Actual upstream HTTP status for an upstream failure.
    #[serde(deserialize_with = "super::nullable")]
    pub upstream_status: Option<u16>,
}

impl Diagnostic {
    /// Validate evidence that can be checked without access to the original execution.
    pub fn valid(&self) -> bool {
        !self.code.is_empty()
            && !self.message.is_empty()
            && self.attempt_id.as_ref().is_none_or(|id| !id.is_empty())
            && (self.stage != Stage::Upstream || self.attempt_id.is_some())
            && self
                .upstream_status
                .is_none_or(|status| self.stage == Stage::Upstream && (100..=599).contains(&status))
    }
}

/// The one outer terminal error when the generation cannot be presented.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionError {
    /// Always true.
    pub terminal: super::Terminal,
    /// Original caller-supplied execution ID.
    pub execution_id: String,
    /// Associated attempt when known.
    #[serde(deserialize_with = "super::nullable")]
    pub attempt_id: Option<String>,
    /// Classified failure.
    pub error: Diagnostic,
}

/// Result of producing the caller's protocol, independently of the provider attempt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Presentation {
    /// Caller-format protocol.
    pub protocol: Protocol,
    /// Whether the caller-format result could be produced.
    pub state: PresentationState,
    /// Conversion error, if independently observed.
    #[serde(deserialize_with = "super::nullable")]
    pub error: Option<Diagnostic>,
}

/// State of the caller-format result.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresentationState {
    /// A valid caller-format result and terminal were produced.
    Completed,
    /// The result could not be produced.
    Failed,
    /// Cancelled before producing a result.
    Cancelled,
    /// No settled result observed.
    Unknown,
}

/// A private bounded chunk of the decoded HTTP entity in the upstream protocol.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceChunk {
    /// Original caller ID.
    pub execution_id: String,
    /// Actual upstream attempt.
    pub attempt_id: String,
    /// Contiguous, zero-based chunk number.
    pub seq: u64,
    /// Original bytes encoded with standard padded base64.
    pub data_b64: String,
}
redacted_contract_debug!(SourceChunk);

/// Digest and completeness of one opted-in attempt's original source bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SourceDigest {
    /// Number of original decoded bytes included in the digest.
    pub byte_count: u64,
    /// Lowercase hex SHA-256 over the ordered bytes.
    pub sha256: String,
    /// The complete source up to its validated terminal was captured.
    pub complete: bool,
}

impl SourceDigest {
    /// Whether the digest has its canonical wire encoding.
    pub fn valid(&self) -> bool {
        self.sha256.len() == 64
            && self
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }
}

/// Upper bound on allowed (submitted protocol, native target protocol) pairs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub enum ProtocolPolicy {
    /// All supported protocol pairs, subject to per-request admission.
    AllCompatible {},
    /// Only native pairs with the same protocol.
    SameProtocol {},
    /// Only explicitly listed, directed pairs.
    Allowlist {
        /// The permitted destinations for each listed input protocol.
        routes: Routes,
    },
}

impl Default for ProtocolPolicy {
    fn default() -> Self {
        Self::AllCompatible {}
    }
}

impl ProtocolPolicy {
    /// Whether the directed pair passes this policy before request admission.
    pub fn permits(&self, input: Protocol, target: Protocol) -> bool {
        match self {
            Self::AllCompatible {} => true,
            Self::SameProtocol {} => input == target,
            Self::Allowlist { routes } => routes.0[slot(input)][slot(target)],
        }
    }

    /// Whether both the immutable publisher policy and caller constraint permit the pair.
    pub fn permits_with(&self, caller: &Self, input: Protocol, target: Protocol) -> bool {
        self.permits(input, target) && caller.permits(input, target)
    }

    /// The default has no effect on an immutable configuration's encoding.
    pub fn is_default(&self) -> bool {
        matches!(self, Self::AllCompatible {})
    }
}

/// Canonical, nonempty adjacency list. Each origin and destination occurs once.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Routes([[bool; 3]; 3]);

const PROTOCOLS: [Protocol; 3] = [
    Protocol::ChatCompletions,
    Protocol::Responses,
    Protocol::Messages,
];

// The wire set is closed. Adding a protocol requires reviewing policy encoding.
const fn slot(protocol: Protocol) -> usize {
    match protocol {
        Protocol::ChatCompletions => 0,
        Protocol::Responses => 1,
        Protocol::Messages => 2,
    }
}

impl Serialize for Routes {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        for origin in PROTOCOLS {
            let row = self.0[slot(origin)];
            if row.contains(&true) {
                let targets: Vec<_> = PROTOCOLS.into_iter().filter(|p| row[slot(*p)]).collect();
                map.serialize_entry(&origin, &targets)?;
            }
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for Routes {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Rows;
        impl<'de> de::Visitor<'de> for Rows {
            type Value = Routes;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a nonempty map of distinct directed protocol routes")
            }

            fn visit_map<A: de::MapAccess<'de>>(self, mut map: A) -> Result<Routes, A::Error> {
                let mut rows = [[false; 3]; 3];
                while let Some((protocol, targets)) = map.next_entry::<Protocol, Vec<Protocol>>()? {
                    let row = &mut rows[slot(protocol)];
                    if targets.is_empty() || row.contains(&true) {
                        return Err(de::Error::custom("empty or duplicate protocol route"));
                    }
                    for target in targets {
                        if std::mem::replace(&mut row[slot(target)], true) {
                            return Err(de::Error::custom("duplicate protocol destination"));
                        }
                    }
                }
                if !rows.iter().any(|row| row.contains(&true)) {
                    return Err(de::Error::custom("empty protocol allowlist"));
                }
                Ok(Routes(rows))
            }
        }
        d.deserialize_map(Rows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Protocol::{ChatCompletions, Messages, Responses};

    #[test]
    fn policies_intersect_without_implicit_edges() -> serde_json::Result<()> {
        let caller: ProtocolPolicy = serde_json::from_str(
            r#"{"mode":"allowlist","routes":{"responses":["messages","responses"]}}"#,
        )?;
        let all = ProtocolPolicy::default();
        let same = ProtocolPolicy::SameProtocol {};
        for x in [ChatCompletions, Responses, Messages] {
            for y in [ChatCompletions, Responses, Messages] {
                assert!(all.permits(x, y));
                assert_eq!(same.permits(x, y), x == y);
                assert_eq!(
                    all.permits_with(&caller, x, y),
                    x == Responses && y != ChatCompletions
                );
                assert_eq!(
                    same.permits_with(&caller, x, y),
                    x == Responses && y == Responses
                );
            }
        }
        let reordered: ProtocolPolicy = serde_json::from_str(
            r#"{"routes":{"responses":["responses","messages"]},"mode":"allowlist"}"#,
        )?;
        assert_eq!(
            serde_json::to_vec(&reordered)?,
            serde_json::to_vec(&caller)?
        );
        Ok(())
    }

    #[test]
    fn rejects_ambiguous_or_empty_policies() {
        for invalid in [
            r#"null"#,
            r#"{"mode":"same_protocol","extra":true}"#,
            r#"{"mode":"future"}"#,
            r#"{"mode":"allowlist","routes":{}}"#,
            r#"{"mode":"allowlist","routes":{"responses":[]}}"#,
            r#"{"mode":"allowlist","routes":{"responses":["messages","messages"]}}"#,
            r#"{"mode":"allowlist","routes":{"responses":["messages"],"responses":["responses"]}}"#,
            r#"{"mode":"allowlist","routes":{"responses":["unknown"]}}"#,
        ] {
            assert!(
                serde_json::from_str::<ProtocolPolicy>(invalid).is_err(),
                "{invalid}"
            );
        }
    }
}
