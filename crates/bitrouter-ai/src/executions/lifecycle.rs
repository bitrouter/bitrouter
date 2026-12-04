//! Separately versioned lifecycle evidence for caller-addressed executions.

use serde::{Deserialize, Serialize};

use super::{Outcome, State, View};

/// Optional first-admission observation on a successful execution response.
pub const ACCEPTED_AT_HEADER: &str = "bitrouter-execution-accepted-at";

/// Query parameter that selects the lifecycle read version.
pub const VERSION_QUERY: &str = "spec_version";

/// Version of the independently authorized lifecycle read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub enum Version {
    /// Initial durable observation contract.
    #[default]
    #[serde(rename = "executions-lifecycle/1.0.0-beta.1")]
    Beta1,
    /// Adds output progress and attributed failure evidence.
    #[serde(rename = "executions-lifecycle/1.0.0-beta.2")]
    Beta2,
}

impl Version {
    /// The exact wire string of this version.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Beta1 => "executions-lifecycle/1.0.0-beta.1",
            Self::Beta2 => "executions-lifecycle/1.0.0-beta.2",
        }
    }

    /// Select an exact supported version. Other strings are unsupported.
    pub fn parse(value: &str) -> Option<Self> {
        [Self::Beta1, Self::Beta2]
            .into_iter()
            .find(|version| version.as_str() == value)
    }
}

impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Self::parse(&String::deserialize(d)?)
            .ok_or_else(|| serde::de::Error::custom("unsupported execution lifecycle version"))
    }
}

/// Authenticated namespace of the original execution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Owner {
    /// Persistent service installation.
    pub installation_id: crate::tenancy::identity::InstallationId,
    /// Owning tenant.
    pub tenant_id: crate::tenancy::identity::TenantId,
    /// Stable principal, independent of bearer rotation.
    pub principal_id: crate::tenancy::identity::PrincipalId,
}

/// Valid native output Core observed from the upstream before its terminal.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    /// Valid native output events, including a non-streaming response object.
    #[serde(deserialize_with = "crate::tenancy::number::full_integer")]
    pub events: u64,
    /// UTF-8 bytes of those events' native `data` payloads.
    #[serde(deserialize_with = "crate::tenancy::number::full_integer")]
    pub bytes: u64,
    /// Time Core observed the last of those events, or null without output.
    #[serde(deserialize_with = "super::nullable")]
    pub last_output_at: Option<String>,
}

/// The party a failed or cancelled execution is attributable to.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Party {
    /// The selected upstream deployment errored, disconnected, timed out or
    /// stalled after the execution was accepted.
    Upstream,
    /// The submitting caller cancelled the work.
    Caller,
    /// Core or its operator stopped the work: authority, storage, lifetime,
    /// shutdown or an internal fault.
    Platform,
    /// The request itself was refused, by Core or by the upstream.
    Request,
}

/// Classified cause of a failed or cancelled execution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    /// The upstream answered with a non-success HTTP status.
    UpstreamError,
    /// The upstream connection broke, or its accepted response ended without
    /// a valid native terminal.
    UpstreamDisconnect,
    /// The upstream transport timed out.
    UpstreamTimeout,
    /// The upstream made no output progress within the configured floor.
    UpstreamStall,
    /// Core or the upstream refused the request content or parameters.
    RequestRejected,
    /// The caller cancelled the work.
    CallerCancelled,
    /// Core could not complete the work for a reason of its own.
    PlatformFault,
}

/// Attributed failure evidence for a failed or cancelled execution.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Failure {
    /// Party the failure is attributable to.
    pub party: Party,
    /// Classified cause.
    pub class: FailureClass,
    /// Final HTTP status of the last upstream attempt, if one was observed.
    #[serde(deserialize_with = "status")]
    pub upstream_status: Option<u16>,
    /// UTC RFC 3339 time Core observed the failure.
    pub observed_at: String,
    /// The progress floor that expired, for `upstream_stall` only.
    #[serde(deserialize_with = "crate::tenancy::number::nullable_full_integer")]
    pub progress_floor_secs: Option<u64>,
}

/// Durable observations on the original named execution. Times use UTC RFC 3339.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Facts {
    /// Exact lifecycle evidence contract.
    pub spec_version: Version,
    /// Owner-scoped beta execution and its latest receipt.
    pub execution: View,
    /// Original authenticated namespace.
    pub owner: Owner,
    /// Core's first-admission decision time. This does not certify provider start.
    #[serde(deserialize_with = "super::nullable")]
    pub accepted_at: Option<String>,
    /// Time Core first observed valid native output, if recorded.
    #[serde(deserialize_with = "super::nullable")]
    pub first_output_at: Option<String>,
    /// Core's observation time for a settled terminal. Unknown work has no ended time.
    #[serde(deserialize_with = "super::nullable")]
    pub ended_at: Option<String>,
    /// Core's decision time to durably prevent first admission.
    #[serde(deserialize_with = "super::nullable")]
    pub fenced_at: Option<String>,
    /// Output progress recorded with the terminal receipt. `beta.2` only;
    /// omitted while pending, for unknown work and for unrecorded progress.
    #[serde(
        default,
        deserialize_with = "super::present",
        skip_serializing_if = "Option::is_none"
    )]
    pub output: Option<Output>,
    /// Attribution of a failed or cancelled execution. `beta.2` only; omitted
    /// for other states and for terminals recorded without attribution.
    #[serde(
        default,
        deserialize_with = "super::present",
        skip_serializing_if = "Option::is_none"
    )]
    pub failure: Option<Failure>,
}

impl Facts {
    /// Check versioned receipt linkage and the state-specific evidence shape.
    pub fn matches(&self, id: &str) -> bool {
        let terminal = self
            .execution
            .receipt
            .as_ref()
            .is_some_and(|receipt| receipt.state != Outcome::Unknown);
        self.execution.matches(id)
            && match self.execution.state {
                State::Fenced => {
                    self.fenced_at.is_some()
                        && self.accepted_at.is_none()
                        && self.ended_at.is_none()
                }
                _ => {
                    self.accepted_at.is_some()
                        && self.fenced_at.is_none()
                        && (self.ended_at.is_some() == terminal)
                }
            }
            && match self.spec_version {
                Version::Beta1 => self.output.is_none() && self.failure.is_none(),
                Version::Beta2 => {
                    (terminal || self.output.is_none())
                        && self.failure.as_ref().is_none_or(|failure| {
                            matches!(self.execution.state, State::Failed | State::Cancelled)
                                && (failure.class == FailureClass::UpstreamStall)
                                    == failure.progress_floor_secs.is_some()
                        })
                }
            }
    }
}

fn status<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u16>, D::Error> {
    crate::tenancy::number::nullable_full_integer(d)?
        .map(|value| u16::try_from(value).map_err(serde::de::Error::custom))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(version: &str, state: &str, extra: &str) -> String {
        let receipt = if state == "accepted" {
            "null".to_owned()
        } else {
            format!(
                r#"{{"spec_version":"executions/1.0.0-beta.1","execution_id":"ex_1","revision":1,"state":"{state}","attempts":[{{"attempt_id":"a1","deployment":"dep","outcome":"{state}","usage":null}}]}}"#
            )
        };
        let ended = if state == "accepted" {
            "null"
        } else {
            r#""2026-12-03T00:00:02Z""#
        };
        format!(
            r#"{{"spec_version":"{version}","execution":{{"spec_version":"executions/1.0.0-beta.1","execution_id":"ex_1","state":"{state}","receipt":{receipt}}},"owner":{{"installation_id":"inst_1","tenant_id":"tenant_1","principal_id":"principal_1"}},"accepted_at":"2026-12-03T00:00:00Z","first_output_at":null,"ended_at":{ended},"fenced_at":null{extra}}}"#
        )
    }

    const OUTPUT: &str =
        r#","output":{"events":2,"bytes":40,"last_output_at":"2026-12-03T00:00:01Z"}"#;
    const STALL: &str = r#","failure":{"party":"upstream","class":"upstream_stall","upstream_status":200,"observed_at":"2026-12-03T00:00:02Z","progress_floor_secs":30}"#;

    #[test]
    fn beta1_reads_stay_exact_and_beta2_adds_evidence() -> Result<(), serde_json::Error> {
        let beta1: Facts = serde_json::from_str(&facts(Version::Beta1.as_str(), "failed", ""))?;
        assert!(beta1.matches("ex_1"));
        let encoded = serde_json::to_value(&beta1)?;
        assert!(encoded.get("output").is_none() && encoded.get("failure").is_none());
        let with_evidence = format!("{OUTPUT}{STALL}");
        let refused: Facts =
            serde_json::from_str(&facts(Version::Beta1.as_str(), "failed", &with_evidence))?;
        assert!(!refused.matches("ex_1"));
        let beta2: Facts =
            serde_json::from_str(&facts(Version::Beta2.as_str(), "failed", &with_evidence))?;
        assert!(beta2.matches("ex_1"));
        let failure = beta2.failure.as_ref().map(|failure| failure.party);
        assert_eq!(failure, Some(Party::Upstream));
        assert_eq!(beta2.output.as_ref().map(|output| output.events), Some(2));
        Ok(())
    }

    #[test]
    fn beta2_rejects_inconsistent_evidence() -> Result<(), serde_json::Error> {
        for (state, extra) in [
            ("succeeded", STALL.to_owned()),
            ("accepted", OUTPUT.to_owned()),
            (
                "failed",
                STALL.replace(
                    r#""progress_floor_secs":30"#,
                    r#""progress_floor_secs":null"#,
                ),
            ),
            ("failed", STALL.replace("upstream_stall", "upstream_error")),
        ] {
            let parsed: Facts =
                serde_json::from_str(&facts(Version::Beta2.as_str(), state, &extra))?;
            assert!(!parsed.matches("ex_1"), "{state} {extra}");
        }
        for invalid in [
            r#","failure":null"#,
            r#","output":{"events":-1,"bytes":1,"last_output_at":null}"#,
            r#","failure":{"party":"seller","class":"upstream_error","upstream_status":null,"observed_at":"t","progress_floor_secs":null}"#,
        ] {
            assert!(
                serde_json::from_str::<Facts>(&facts(Version::Beta2.as_str(), "failed", invalid))
                    .is_err(),
                "{invalid}"
            );
        }
        assert!(serde_json::from_str::<Version>(r#""executions-lifecycle/1.0.0-beta.3""#).is_err());
        Ok(())
    }
}
