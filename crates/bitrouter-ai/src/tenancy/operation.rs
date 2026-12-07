//! Management operation outcomes and dispatch capability binding.

use serde::{Deserialize, Serialize};

use super::identity::{
    AuthorityRevision, ExecutionId, InstallationId, OperationId, ResourceId, RevisionId,
};
use super::validation::{Validate, ValidationError, nullable, require, text};

/// CAS command shared by credential revocation and managed-writer detach.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mutation {
    /// Stable command identity.
    pub operation_id: OperationId,
    /// Required observed entity revision; never null or implicit latest.
    pub expected_revision: RevisionId,
    /// Addressed store identity.
    pub installation_id: InstallationId,
}

/// Stable public error vocabulary without resource or secret disclosure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    /// Invalid or ambiguous input.
    InvalidRequest,
    /// Missing or invalid authentication.
    Unauthorized,
    /// Current authority does not grant this operation.
    Forbidden,
    /// Tenant lifecycle fences this operation.
    TenantInactive,
    /// Owned resource absent or hidden.
    NotFound,
    /// Observed revision differs from the retained revision.
    RevisionConflict,
    /// This operation ID already identifies a different command.
    OperationConflict,
    /// Result aged out; its ID remains permanently reserved.
    OperationExpired,
    /// Input exceeds a byte limit.
    PayloadTooLarge,
    /// Bounded technical capacity is exhausted.
    CapacityExceeded,
    /// Current authority cannot be established.
    AuthorityUnavailable,
    /// Required durable storage is unavailable.
    StorageUnavailable,
    /// Dispatch metadata no longer matches the serving capability.
    CapabilityMismatch,
}

/// Evidence of whether provider work began; network failure never implies not-started.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchState {
    /// Positive evidence that no provider work began.
    NotStarted,
    /// Provider work began.
    Started,
    /// Evidence is insufficient to decide.
    Unknown,
}

/// Structured tenancy service failure. Default diagnostics omit its free-form message.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Error {
    /// Machine-readable failure class.
    pub code: ErrorCode,
    /// Redacted service explanation, at most 512 characters.
    pub message: String,
    /// Positive dispatch evidence, or unknown.
    pub dispatch_state: DispatchState,
    /// Known management operation, otherwise explicit null.
    #[serde(deserialize_with = "nullable")]
    pub operation_id: Option<OperationId>,
    /// Known execution, otherwise explicit null.
    #[serde(deserialize_with = "nullable")]
    pub execution_id: Option<ExecutionId>,
}
redacted_contract_debug!(Error);

/// Persisted management outcome, distinct from inference idempotency.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationStatus {
    /// Admitted management work has not reached a final result.
    Pending,
    /// Mutation and result committed, then authority published.
    Applied,
    /// Command rejected without its requested mutation.
    Rejected,
    /// Outcome requires explicit recovery; do not replay under a new ID.
    Unknown,
}

/// Nonsecret result, readable only with current authority over its saved context.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationResult {
    /// Original command identity.
    pub operation_id: OperationId,
    /// Persisted outcome.
    pub status: OperationStatus,
    /// Published authority snapshot, required for applied results.
    #[serde(deserialize_with = "nullable")]
    pub authority_revision: Option<AuthorityRevision>,
    /// Affected entity revision, required for applied results.
    #[serde(deserialize_with = "nullable")]
    pub resource_revision: Option<RevisionId>,
    /// Nonsecret affected identity, required for applied results.
    #[serde(deserialize_with = "nullable")]
    pub resource_id: Option<ResourceId>,
    /// Required on rejection, null on success.
    #[serde(deserialize_with = "nullable")]
    pub error: Option<Error>,
}

impl Validate for Mutation {
    fn validate(&self) -> Result<(), ValidationError> {
        Ok(())
    }
}
impl Validate for Error {
    fn validate(&self) -> Result<(), ValidationError> {
        text(&self.message, 512)
    }
}
impl Validate for OperationResult {
    fn validate(&self) -> Result<(), ValidationError> {
        if self.status == OperationStatus::Applied {
            require(
                self.authority_revision.is_some()
                    && self.resource_revision.is_some()
                    && self.resource_id.is_some()
                    && self.error.is_none(),
                "applied operation evidence",
            )?;
        }
        if self.status == OperationStatus::Rejected {
            require(self.error.is_some(), "rejected operation error")?;
        }
        if let Some(error) = &self.error {
            error.validate()?;
        }
        Ok(())
    }
}
