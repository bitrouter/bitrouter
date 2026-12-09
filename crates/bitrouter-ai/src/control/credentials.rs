//! Management commands for non-disclosing upstream credential revisions.

use super::Version;
use crate::tenancy::{
    identity::{AuthorityRevision, InstallationId, OperationId, RevisionId},
    validation::{ValidationError, nullable},
};
use serde::{Deserialize, Serialize};

/// Issue a bound credential or installation-managed audit credential through Control.
#[derive(Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "credential",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum AccessCredentialCreate {
    /// A credential bounded by one tenant binding.
    Bound(crate::tenancy::authority::CredentialCreate),
    /// A read-only audit credential issued by the installation administrator.
    AuditReader(crate::tenancy::authority::AuditReaderCreate),
}

redacted_contract_debug!(AccessCredentialCreate);

impl crate::tenancy::validation::Validate for AccessCredentialCreate {
    fn validate(&self) -> Result<(), crate::tenancy::validation::ValidationError> {
        match self {
            Self::Bound(input) => input.validate(),
            Self::AuditReader(input) => input.validate(),
        }
    }
}

/// Create an upstream credential slot or rotate its managed head.
///
/// The JSON body carries exactly one of `secret` or `secret_env`.
#[derive(Serialize, Deserialize)]
#[serde(try_from = "CredentialPutWire")]
pub struct CredentialPut {
    /// Exact Control contract for this request.
    pub spec_version: Version,
    /// Persistent store to which this command is addressed.
    pub installation_id: InstallationId,
    /// Caller-generated identity for retry and recovery.
    pub operation_id: OperationId,
    /// Null for creation, otherwise the observed managed head.
    pub expected_revision: Option<RevisionId>,
    /// Where Core takes the provider secret from.
    #[serde(flatten)]
    pub source: CredentialSource,
}

redacted_contract_debug!(CredentialPut);

/// Origin of an upstream credential's provider secret.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialSource {
    /// Write-only provider secret, sealed in the store and never returned.
    Secret(String),
    /// Operator pools only: the name of a Core process environment variable
    /// allowed by `tenancy.secret_env`. Core reads the value for each send and
    /// retains only the name; Control reads return neither.
    SecretEnv(String),
}

redacted_contract_debug!(CredentialSource);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CredentialPutWire {
    spec_version: Version,
    installation_id: InstallationId,
    operation_id: OperationId,
    #[serde(deserialize_with = "nullable")]
    expected_revision: Option<RevisionId>,
    #[serde(default, deserialize_with = "present")]
    secret: Option<String>,
    #[serde(default, deserialize_with = "present")]
    secret_env: Option<String>,
}

// An explicit null is neither source; only an absent member means "not this one".
fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

impl TryFrom<CredentialPutWire> for CredentialPut {
    type Error = ValidationError;

    fn try_from(wire: CredentialPutWire) -> Result<Self, Self::Error> {
        let source = match (wire.secret, wire.secret_env) {
            (Some(secret), None) => CredentialSource::Secret(secret),
            (None, Some(name)) => CredentialSource::SecretEnv(name),
            _ => return Err(ValidationError("credential source")),
        };
        Ok(Self {
            spec_version: wire.spec_version,
            installation_id: wire.installation_id,
            operation_id: wire.operation_id,
            expected_revision: wire.expected_revision,
            source,
        })
    }
}

/// Revoke one retained credential revision for future upstream sends.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialRevoke {
    /// Exact Control contract for this request.
    pub spec_version: Version,
    /// Persistent store to which this command is addressed.
    pub installation_id: InstallationId,
    /// Caller-generated identity for retry and recovery.
    pub operation_id: OperationId,
    /// Reject writers operating on an older authority snapshot.
    pub expected_authority_revision: AuthorityRevision,
}
