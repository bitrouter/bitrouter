//! Read-only inventory for installation administrators granting file-pool access.

use std::ops::Bound::{Excluded, Unbounded};

use bitrouter_ai::{
    control::resources::{ResourcePage, ResourcePageQuery},
    tenancy::{
        authority::{OwnerKind, ResourceKey, ResourceKind},
        configuration::ResourceRef,
        identity::AuthorityRevision,
        resources::ResourceStatus,
    },
};

use super::Catalog;
use crate::tenancy::resources::Resources;

impl Resources {
    pub(in crate::tenancy) fn file_pool(&self, owner: OwnerKind, id: &str) -> Option<&Catalog> {
        self.configured()
            .filter(|catalog| owner == OwnerKind::OperatorPool && catalog.pool == id)
    }
}

impl Catalog {
    fn status(&self, reference: &ResourceRef, revision: AuthorityRevision) -> ResourceStatus {
        ResourceStatus {
            format: 1,
            installation_id: self.installation.clone(),
            authority_revision: revision,
            reference: reference.clone(),
            head_revision: Some(reference.revision_id.clone()),
            revoked: false,
        }
    }

    pub(in crate::tenancy) fn head(
        &self,
        key: &ResourceKey,
        revision: AuthorityRevision,
    ) -> Option<ResourceStatus> {
        let reference = self.heads.get(&key.resource_kind)?.get(&key.resource_id)?;
        Some(self.status(reference, revision))
    }

    pub(in crate::tenancy) fn page(
        &self,
        kind: ResourceKind,
        profile: Option<bool>,
        query: &ResourcePageQuery,
        revision: AuthorityRevision,
    ) -> ResourcePage {
        let mut entries = Vec::new();
        let mut next_after = None;
        // File-owned policies are exclusively admission profiles.
        if profile != Some(false)
            && let Some(heads) = self.heads.get(&kind)
        {
            let lower = query.after.as_ref().map_or(Unbounded, Excluded);
            let mut remaining = heads
                .range((lower, Unbounded))
                .map(|(_, reference)| reference);
            entries.extend(
                remaining
                    .by_ref()
                    .take(usize::from(query.limit))
                    .map(|reference| self.status(reference, revision)),
            );
            if remaining.next().is_some() {
                next_after = entries
                    .last()
                    .map(|entry| entry.reference.resource_id.clone());
            }
        }
        ResourcePage {
            installation_id: self.installation.clone(),
            authority_revision: revision,
            entries,
            next_after,
        }
    }
}
