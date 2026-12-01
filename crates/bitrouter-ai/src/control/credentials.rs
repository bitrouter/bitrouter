//! Management commands for non-disclosing upstream credential revisions.

use super::Version;
use crate::tenancy::{
    identity::{AuthorityRevision, InstallationId, OperationId, RevisionId},
    validation::nullable,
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
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CredentialPut {
    /// Exact Control contract for this request.
    pub spec_version: Version,
    /// Persistent store to which this command is addressed.
    pub installation_id: InstallationId,
    /// Caller-generated identity for retry and recovery.
    pub operation_id: OperationId,
    /// Null for creation, otherwise the observed managed head.
    #[serde(deserialize_with = "nullable")]
    pub expected_revision: Option<RevisionId>,
    /// Write-only provider secret.
    pub secret: String,
}

redacted_contract_debug!(CredentialPut);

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
