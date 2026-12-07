//! Resource definitions addressed by Control owner and resource paths.

use serde::{Deserialize, Serialize};

use crate::tenancy::{
    identity::{AuthorityRevision, InstallationId, OperationId, ResourceId, RevisionId},
    resources::{Definition, ResourceStatus},
    validation::{Validate, ValidationError, nullable, require},
};

/// Create or replace the managed head of a resource addressed by the request URL.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceWrite {
    /// Stable operation identity for retry and recovery.
    pub operation_id: OperationId,
    /// The observed managed head or explicit null when creating.
    #[serde(deserialize_with = "nullable")]
    pub expected_revision: Option<RevisionId>,
    /// Persistent authority store.
    pub installation_id: InstallationId,
    /// Immutable resource content accepted by the endpoint.
    pub definition: Definition,
}

redacted_contract_debug!(ResourceWrite);

impl Validate for ResourceWrite {
    fn validate(&self) -> Result<(), ValidationError> {
        self.definition.validate()
    }
}

/// Position in the stable paginated resource directory.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourcePageQuery {
    /// Snapshot from the previous page, required after the first page.
    pub authority_revision: Option<u64>,
    /// Continue after this resource ID.
    pub after: Option<ResourceId>,
    /// Maximum number of resource IDs examined on this page, in 1..=100.
    #[serde(default = "page_limit")]
    pub limit: u16,
}

fn page_limit() -> u16 {
    32
}

impl Validate for ResourcePageQuery {
    fn validate(&self) -> Result<(), ValidationError> {
        require(
            (1..=100).contains(&self.limit)
                && (self.after.is_none() || self.authority_revision.is_some())
                && self
                    .authority_revision
                    .is_none_or(|revision| revision <= AuthorityRevision::MAX),
            "resource page query",
        )
    }
}

/// Stable page of managed resource heads at one authority revision.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourcePage {
    /// Addressed authority store.
    pub installation_id: InstallationId,
    /// Revision to reuse with the next page cursor.
    pub authority_revision: AuthorityRevision,
    /// Nonsecret status of managed heads in the requested collection.
    pub entries: Vec<ResourceStatus>,
    /// Last scanned resource ID when another page is available.
    #[serde(deserialize_with = "nullable")]
    pub next_after: Option<ResourceId>,
}
impl Validate for ResourcePage {
    fn validate(&self) -> Result<(), ValidationError> {
        require(self.entries.len() <= 100, "resource page bound")?;
        for entry in &self.entries {
            entry.validate()?;
            require(
                entry.installation_id == self.installation_id
                    && entry.authority_revision == self.authority_revision
                    && entry.head_revision.as_ref() == Some(&entry.reference.revision_id),
                "resource page identity",
            )?;
        }
        Ok(())
    }
}
