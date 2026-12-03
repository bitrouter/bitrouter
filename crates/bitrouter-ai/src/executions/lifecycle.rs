//! Separately versioned lifecycle evidence for caller-addressed executions.

use serde::{Deserialize, Serialize};

use super::{Outcome, State, View};

/// Optional first-admission observation on a successful execution response.
pub const ACCEPTED_AT_HEADER: &str = "bitrouter-execution-accepted-at";

/// Version of the independently authorized lifecycle read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Version {
    /// Initial durable observation contract.
    #[serde(rename = "executions-lifecycle/1.0.0-beta.1")]
    Beta1,
}
impl<'de> Deserialize<'de> for Version {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        if String::deserialize(d)? == "executions-lifecycle/1.0.0-beta.1" {
            Ok(Self::Beta1)
        } else {
            Err(serde::de::Error::custom(
                "unsupported execution lifecycle version",
            ))
        }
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
}

impl Facts {
    /// Check versioned receipt linkage and the state-specific evidence shape.
    pub fn matches(&self, id: &str) -> bool {
        // Lifecycle beta.1 embeds exactly the beta.1 execution view.
        self.execution.spec_version == super::Version::Beta1
            && self.execution.matches(id)
            && match self.execution.state {
                State::Fenced => {
                    self.fenced_at.is_some()
                        && self.accepted_at.is_none()
                        && self.ended_at.is_none()
                }
                _ => {
                    self.accepted_at.is_some()
                        && self.fenced_at.is_none()
                        && (self.ended_at.is_some()
                            == self
                                .execution
                                .receipt
                                .as_ref()
                                .is_some_and(|receipt| receipt.state != Outcome::Unknown))
                }
            }
    }
}
