//! Indexed authentication under the existing read-transaction supervisor.

use bitrouter_ai::tenancy::{authority::ResourceKind, configuration::ResourceRef};

use super::{AuthorityRead, AuthoritySubject, Control, ErrorCode, Failure, Worker};
use crate::tenancy::{
    authority::live::{Authenticated, DependencyIntent, OAuthFact, View},
    model::Caller,
    oauth,
    store::directory,
};

impl Worker {
    pub(super) async fn read_authority(
        &self,
        read: &AuthorityRead,
        control: &Control,
    ) -> Result<Authenticated, Failure> {
        if !self.live.0.load(std::sync::atomic::Ordering::Acquire) {
            return Err(ErrorCode::AuthorityUnavailable.into());
        }
        control
            .check_read()
            .map_err(|_| Failure::from(ErrorCode::AuthorityUnavailable))?;
        #[cfg(test)]
        self.authority
            .read_jobs
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let AuthoritySubject::Token {
            hash,
            reuse: true,
            active: false,
        } = &read.subject
            && let Some(authenticated) = self
                .authority
                .try_reuse_token(hash)
                .map_err(Failure::from)?
        {
            control
                .check_read()
                .map_err(|_| Failure::from(ErrorCode::AuthorityUnavailable))?;
            self.authority
                .read()
                .map_err(Failure::from)?
                .check(&authenticated.lease, |view| {
                    view.facts()
                        .principal(&authenticated.caller, chrono::Utc::now())
                        .map(|_| ())
                })
                .map_err(Failure::from)?;
            return Ok(authenticated);
        }
        let (header, publication) = {
            let guard = self.authority.read().map_err(Failure::from)?;
            (guard.header().clone(), guard.read_publication())
        };
        let bytes = self.authority.load_budget();
        let references = read_dependencies(&self.authority, &read.subject, bytes / 3)?;
        let transaction = control
            .begin(&self.db)
            .await
            .map_err(|_| self.unavailable(ErrorCode::StorageUnavailable))?;
        let result = async {
            control
                .check_read()
                .map_err(|_| Failure::from(ErrorCode::AuthorityUnavailable))?;
            let (caller, native_tenant) = match &read.subject {
                AuthoritySubject::Token { hash, active, .. } => {
                    let credential =
                        directory::credential_by_hash_in(&transaction, hash, bytes / 48)
                            .await
                            .map_err(|error| self.directory_failure(error))?
                            .ok_or(ErrorCode::Unauthorized)?;
                    (
                        Caller::Credential(credential.id),
                        active.then_some(credential.tenant),
                    )
                }
                AuthoritySubject::Caller(caller)
                | AuthoritySubject::Tenant { caller, .. }
                | AuthoritySubject::PoolResource { caller, .. }
                | AuthoritySubject::Extend { caller, .. }
                | AuthoritySubject::Profiles { caller, .. } => (caller.clone(), None),
            };
            let active = match &read.subject {
                AuthoritySubject::Tenant { tenant, active, .. } => Some((tenant, *active)),
                _ => native_tenant.as_ref().map(|tenant| (tenant, true)),
            };
            let mut facts = match active {
                Some((tenant, active)) => {
                    directory::load_tenant_in(
                        &transaction,
                        &header,
                        &caller,
                        tenant,
                        active,
                        bytes / 3,
                    )
                    .await
                }
                None => directory::load_caller_in(&transaction, &header, &caller, bytes / 3).await,
            }
            .map_err(|error| self.directory_failure(error))?;
            let resource = match &read.subject {
                AuthoritySubject::Tenant { resource, .. } => resource.as_ref(),
                AuthoritySubject::PoolResource { resource, .. } => Some(resource),
                _ => None,
            };
            if let Some(reference) = resource {
                directory::load_dependencies_in(
                    &transaction,
                    &mut facts,
                    std::slice::from_ref(reference),
                    bytes / 3,
                )
                .await
                .map_err(|error| self.directory_failure(error))?;
                if let Some(head) = crate::tenancy::resources::lifecycle::head(
                    &transaction,
                    &header.installation,
                    &reference.key(),
                )
                .await
                .map_err(|error| self.directory_failure(error))?
                {
                    if head.authority_revision > header.revision {
                        return Err(self.directory_failure(directory::InvalidRecord.into()));
                    }
                    facts.snapshot.resource_lifecycle.insert(head);
                }
            }
            facts
                .snapshot
                .principal(&caller, chrono::Utc::now())
                .map_err(Failure::from)?;
            let retained_references: Vec<_> = references
                .iter()
                .filter(|reference| {
                    !self
                        .resources
                        .configured()
                        .is_some_and(|catalog| catalog.contains(reference))
                })
                .cloned()
                .collect();
            directory::load_dependencies_in(
                &transaction,
                &mut facts,
                &retained_references,
                bytes / 3,
            )
            .await
            .map_err(|error| self.directory_failure(error))?;
            // Retain only metadata. The canonical reader validates the bounded
            // encrypted row and drops its payload before reading the next slot.
            let oauth_count = references
                .iter()
                .filter(|reference| reference.resource_kind == ResourceKind::Credential)
                .count();
            let oauth_bytes = oauth_count
                .checked_mul(32 * 1024)
                .and_then(|n| {
                    n.checked_add(if oauth_count == 0 {
                        0
                    } else {
                        4 * oauth::profile::PAYLOAD_BYTES
                    })
                })
                .ok_or(ErrorCode::CapacityExceeded)?;
            if oauth_bytes > bytes / 3 {
                return Err(ErrorCode::CapacityExceeded.into());
            }
            let mut oauth = Vec::new();
            oauth
                .try_reserve_exact(oauth_count)
                .map_err(|_| Failure::from(ErrorCode::CapacityExceeded))?;
            for reference in &references {
                control
                    .check_read()
                    .map_err(|_| Failure::from(ErrorCode::AuthorityUnavailable))?;
                if reference.resource_kind != ResourceKind::Credential {
                    continue;
                }
                let row = oauth::storage::lookup(&transaction, &header.installation, reference)
                    .await
                    .map_err(|error| self.directory_failure(error))?;
                oauth.push(OAuthFact {
                    reference: reference.clone(),
                    slot: oauth::storage::slot(&header.installation, reference)
                        .map_err(|_| self.unavailable(ErrorCode::StorageUnavailable))?,
                    metadata: row.map(|row| row.metadata),
                });
            }
            control
                .check_read()
                .map_err(|_| Failure::from(ErrorCode::AuthorityUnavailable))?;
            let admission_references: Vec<_> = facts
                .snapshot
                .resource_lifecycle
                .records()
                .map(|r| r.reference.clone())
                .chain(facts.snapshot.resource_lifecycle.absences().cloned())
                .collect();
            facts.snapshot.resource_admission = std::sync::Arc::new(
                self.resources
                    .admission_in(
                        &transaction,
                        header.revision,
                        &admission_references
                            .iter()
                            .filter(|reference| {
                                !self
                                    .resources
                                    .configured()
                                    .is_some_and(|catalog| catalog.contains(reference))
                            })
                            .cloned()
                            .collect::<Vec<_>>(),
                        &[],
                        &[],
                    )
                    .await
                    .map_err(|error| self.directory_failure(error))?,
            );
            if let Some(catalog) = self.resources.configured() {
                catalog.extend_facts(&mut facts.snapshot, &references);
            }
            let view = View::new(facts.snapshot, oauth).map_err(Failure::from)?;
            Ok::<_, Failure>((caller, view))
        }
        .await;
        // A cancelled waiter still owns its permit and transaction until this
        // acknowledged rollback. Registration never runs with SQL in flight.
        control
            .rollback(transaction)
            .await
            .map_err(|_| self.unavailable(ErrorCode::StorageUnavailable))?;
        let (caller, view) = result?;
        if !self.live.0.load(std::sync::atomic::Ordering::Acquire) {
            return Err(ErrorCode::AuthorityUnavailable.into());
        }
        let lease = if let AuthoritySubject::Extend { lease, .. } = &read.subject {
            self.authority
                .replace(lease, view, publication)
                .map_err(Failure::from)?;
            lease.clone()
        } else {
            self.authority
                .register(view, publication)
                .map_err(Failure::from)?
        };
        self.authority
            .read()
            .map_err(Failure::from)?
            .check(&lease, |view| {
                view.facts()
                    .principal(&caller, chrono::Utc::now())
                    .map(|_| ())
            })
            .map_err(Failure::from)?;
        control
            .check_read()
            .map_err(|_| Failure::from(ErrorCode::AuthorityUnavailable))?;
        if let AuthoritySubject::Extend {
            dependencies,
            intent: DependencyIntent::Fresh,
            ..
        } = &read.subject
        {
            self.authority
                .retain_prepared(&caller, &lease, dependencies)
                .map_err(Failure::from)?;
        }
        Ok(Authenticated {
            caller,
            lease,
            observed_revision: header.revision,
        })
    }

    pub(super) fn directory_failure(&self, error: anyhow::Error) -> Failure {
        if error.is::<directory::CapacityExceeded>() {
            ErrorCode::CapacityExceeded.into()
        } else if error.is::<directory::InvalidRecord>() {
            // Every caller releases its authority guard before entering SQL.
            // Mark held views invalid without changing persisted authority or
            // refunding their still-pinned memory. The caller still owns rollback.
            if self.authority.invalidate_retained_views().is_err() {
                return self.unavailable(ErrorCode::AuthorityUnavailable);
            }
            ErrorCode::AuthorityUnavailable.into()
        } else {
            self.unavailable(ErrorCode::StorageUnavailable)
        }
    }
}

fn read_dependencies(
    authority: &crate::tenancy::authority::live::Authority,
    subject: &AuthoritySubject,
    bytes: usize,
) -> Result<Vec<ResourceRef>, Failure> {
    if let AuthoritySubject::Profiles { references, .. } = subject {
        if references
            .len()
            .checked_mul(512 + std::mem::size_of::<ResourceRef>())
            .is_none_or(|n| n > bytes)
        {
            return Err(ErrorCode::CapacityExceeded.into());
        }
        return Ok(references.clone());
    }
    let AuthoritySubject::Extend {
        lease,
        dependencies,
        intent,
        ..
    } = subject
    else {
        return Ok(Vec::new());
    };
    authority
        .read()
        .map_err(Failure::from)?
        .check(lease, |view| {
            let lifecycle = &view.facts().resource_lifecycle;
            let inherited = if *intent == DependencyIntent::Owner {
                lifecycle
                    .records()
                    .count()
                    .checked_add(lifecycle.absences().count())
                    .ok_or(ErrorCode::CapacityExceeded)?
            } else {
                0
            };
            let count = inherited
                .checked_add(dependencies.len())
                .ok_or(ErrorCode::CapacityExceeded)?;
            // Three bounded opaque IDs, the vector entry and sort workspace.
            if count
                .checked_mul(512 + std::mem::size_of::<ResourceRef>())
                .is_none_or(|n| n > bytes)
            {
                return Err(ErrorCode::CapacityExceeded);
            }
            let mut references = Vec::new();
            references
                .try_reserve_exact(count)
                .map_err(|_| ErrorCode::CapacityExceeded)?;
            if *intent == DependencyIntent::Owner {
                references.extend(lifecycle.records().map(|row| row.reference.clone()));
                references.extend(lifecycle.absences().cloned());
            }
            references.extend_from_slice(dependencies);
            references.sort_unstable_by(|left, right| {
                (
                    left.owner_kind as u8,
                    left.owner_id.as_str(),
                    left.resource_kind as u8,
                    left.resource_id.as_str(),
                    left.revision_id.as_str(),
                )
                    .cmp(&(
                        right.owner_kind as u8,
                        right.owner_id.as_str(),
                        right.resource_kind as u8,
                        right.resource_id.as_str(),
                        right.revision_id.as_str(),
                    ))
            });
            references.dedup();
            Ok(references)
        })
        .map_err(Failure::from)
}

#[cfg(test)]
mod tests;
