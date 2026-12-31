//! Request-local authority for one exact retained execution revision.
//!
//! Public caller metadata is never a proof. Only this module can construct an
//! execution, after authenticating its credential and acquiring bounded capacity.
//! Current authority is checked again at every provider boundary; finalization
//! retains ownership without granting permission to start more provider work.

use sea_orm::ConnectionTrait;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use bitrouter_ai::{
    tenancy::{
        authority::{GrantScope, OwnerKind, Permission, ResourceKind},
        configuration::ResourceRef,
        identity::{
            AttemptId, CorrelationId, CredentialId, ExecutionId, InstallationId, InstanceId,
            PrincipalId, RevisionId, TenantId,
        },
        operation::{DispatchState, ErrorCode},
        ordered::OrderedCandidateSelection,
    },
    types::ApiProtocol,
};
use chrono::Utc;
use http::HeaderMap;

use super::{
    Service,
    error::Failure,
    model::{Caller, Snapshot},
    resources::execution::{RetainedExecutionRevision, RetainedRoute},
};
use crate::gateway::{
    caller::CallerContext, pipeline::types::RoutingTarget, providers::auth::credentials::Credential,
};

pub(super) mod cached;
pub(crate) mod deadline;
pub(super) mod generation_defaults;
mod google_chat;
pub(crate) mod http_continuation;
pub(in crate::tenancy) mod input_tokens;
pub(crate) mod lifecycle;
pub(in crate::tenancy) mod named;
mod oauth;
mod operational;
mod profile;

/// Authenticated ingress identity. The tenant and principal come only from the
/// current credential record, never from caller-controlled headers or JSON.
#[derive(Clone)]
pub(crate) struct Submission {
    purpose: SubmissionPurpose,
    caller: Caller,
    authority: super::authority::live::Lease,
    preparation: super::authority::live::DependencyIntent,
    tenant: TenantId,
    principal: PrincipalId,
    credential: CredentialId,
    binding: DispatchIdentity,
    named: bool,
    deadline: deadline::Deadline,
    cancelled: tokio_util::sync::CancellationToken,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SubmissionPurpose {
    Generation,
    InputCount,
}

/// Validated version-independent identity, separated from frozen public DTOs.
#[derive(Clone)]
struct DispatchIdentity {
    installation_id: InstallationId,
    instance_id: InstanceId,
    capability_revision: RevisionId,
    execution_revision: RevisionId,
    correlation_id: CorrelationId,
    selection: Option<OrderedCandidateSelection>,
}

impl Submission {
    #[cfg(test)]
    pub(in crate::tenancy) fn narrow_deadline_for_test(
        mut self,
        deadline: tokio::time::Instant,
    ) -> Self {
        self.deadline = deadline::Deadline::Execution(Some(self.deadline.min(deadline)));
        self
    }
    pub(super) fn tenant(&self) -> &TenantId {
        &self.tenant
    }

    pub(super) fn deadline(&self) -> tokio::time::Instant {
        // Ingress only accepts a bounded submission. Accidentally recycling an
        // unlimited admitted execution into ingress must fail closed.
        self.deadline
            .instant()
            .unwrap_or_else(tokio::time::Instant::now)
    }
}

/// One invocation, shared with detached execution, stream draining and delivery.
/// No Clone implementation can duplicate the lease or attempt counter.
pub(crate) struct TenantExecution {
    service: Service,
    submission: Submission,
    id: ExecutionId,
    route: Arc<RetainedRoute>,
    #[cfg(feature = "eval-publication")]
    eval_publication: bool,
    journal: std::sync::OnceLock<Arc<super::receipts::journal::Journal>>,
    rejection: Mutex<Option<ErrorCode>>,
    hop: Mutex<Option<Arc<super::operational::Hop>>>,
    http_continuation_rank: std::sync::OnceLock<usize>,
    google_chat: google_chat::Contexts,
    preparation_claimed: AtomicBool,
    managed_files: AtomicBool,
    entered: AtomicBool,
    #[cfg(feature = "eval-publication")]
    observation: std::sync::OnceLock<Arc<super::eval::observation::RequiredObservation>>,
    receipt: std::sync::OnceLock<Arc<super::receipts::owner::Owner>>,
    named_output: std::sync::OnceLock<Arc<super::executions::output::OutputChannel>>,
    reasoning_provenance: std::sync::OnceLock<super::executions::provenance::Index>,
    receipt_ticket: std::sync::OnceLock<lifecycle::AdmissionTicket>,
}

pub(crate) struct OwnedCredential {
    pub(crate) reference: ResourceRef,
    pub(crate) credential: Credential,
}

impl Service {
    fn submission_deadline(&self) -> deadline::Deadline {
        deadline::Deadline::Submission(deadline::after(std::time::Duration::from_secs(
            self.execution_settings.submission_timeout_secs,
        )))
    }

    pub(super) fn dispatch_ready(&self, state: &Snapshot) -> bool {
        // Production construction consumes the exclusive owned database and
        // completes bootstrap before publication. Unix eligibility still requires
        // every live authority, storage and admission fence below.
        #[cfg(test)]
        let qualified = self.dispatch_test_ready.load(Ordering::Acquire);
        #[cfg(not(test))]
        let qualified = cfg!(unix);
        qualified
            && !state.saturated
            && !self.stop.is_cancelled()
            && !self.caches.is_closed()
            && self.admission.receipts_ready()
    }

    pub(super) fn capability_revision(&self, state: &Snapshot) -> Result<RevisionId, ErrorCode> {
        format!(
            "{}-{}-{}",
            self.instance,
            u8::from(state.saturated),
            u8::from(self.dispatch_ready(state))
        )
        .try_into()
        .map_err(|_| ErrorCode::AuthorityUnavailable)
    }

    /// The publication gate spans every sequential owner check and final send.
    /// Individual view locks are released between checks, including aliases.
    pub(in crate::tenancy) fn with_dispatch_guard<T>(
        &self,
        submission: &Submission,
        check: impl FnOnce(&mut super::authority::live::ReadGuard<'_>) -> Result<T, ErrorCode>,
    ) -> Result<T, ErrorCode> {
        let mut guard = self.authority.read()?;
        if self
            .owner_lost
            .as_ref()
            .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
            || !self.live.load(Ordering::Acquire)
        {
            return Err(ErrorCode::AuthorityUnavailable);
        }
        if submission.deadline.expired() || submission.cancelled.is_cancelled() {
            return Err(ErrorCode::CapacityExceeded);
        }
        guard.check(&submission.authority, |view| {
            let state = view.facts();
            if !self.dispatch_ready(state)
                || (submission.purpose == SubmissionPurpose::Generation
                    && submission.binding.selection.is_some()
                    && !self.ordered_dispatch_ready(state))
                || submission.binding.installation_id != state.installation
                || submission.binding.instance_id != self.instance
                || submission.binding.capability_revision != self.capability_revision(state)?
            {
                return Err(ErrorCode::CapabilityMismatch);
            }
            let effective = state.effective(&submission.caller, &submission.tenant, Utc::now())?;
            if effective.credential.principal != submission.principal
                || effective.credential.id != submission.credential
                || !effective.permits(Permission::ExecutionSubmit)
            {
                return Err(ErrorCode::Forbidden);
            }
            Ok(())
        })?;
        check(&mut guard)
    }

    fn with_dispatch_view<T>(
        &self,
        submission: &Submission,
        check: impl FnOnce(&super::authority::live::View) -> Result<T, ErrorCode>,
    ) -> Result<T, ErrorCode> {
        self.with_dispatch_guard(submission, |guard| {
            guard.check(&submission.authority, check)
        })
    }

    fn with_dispatch_authority<T>(
        &self,
        submission: &Submission,
        check: impl FnOnce(&Snapshot) -> Result<T, ErrorCode>,
    ) -> Result<T, ErrorCode> {
        self.with_dispatch_view(submission, |view| check(view.facts()))
    }

    async fn prepare_submission(
        &self,
        submission: &Submission,
        dependencies: &[ResourceRef],
        intent: super::authority::live::DependencyIntent,
    ) -> Result<(), Failure> {
        if self
            .with_dispatch_view(submission, |view| view.covers(dependencies, intent))
            .map_err(Failure::from)?
        {
            return Ok(());
        }
        self.execution_authority_read(
            submission
                .deadline()
                .min(tokio::time::Instant::now() + super::MANAGEMENT_TIMEOUT),
            || {
                // All queued copies together fit one third of the working share.
                // The read permit is acquired before reserving or cloning payloads.
                let bytes = self.authority.load_budget()
                    / self.execution_settings.capacity.management.reads
                    / 3;
                let required = dependencies
                    .len()
                    .checked_mul(512 + std::mem::size_of::<ResourceRef>())
                    .ok_or(ErrorCode::CapacityExceeded)?;
                if required > bytes {
                    return Err(ErrorCode::CapacityExceeded.into());
                }
                let mut copied = Vec::new();
                copied
                    .try_reserve_exact(dependencies.len())
                    .map_err(|_| Failure::from(ErrorCode::CapacityExceeded))?;
                copied.extend_from_slice(dependencies);
                Ok(super::actor::AuthoritySubject::Extend {
                    caller: submission.caller.clone(),
                    lease: submission.authority.clone(),
                    dependencies: copied,
                    intent,
                })
            },
        )
        .await?;
        self.with_dispatch_authority(submission, |_| Ok(()))
            .map_err(Failure::from)
    }

    pub(super) async fn native_submission(
        &self,
        headers: &HeaderMap,
        accepts_api_key: bool,
    ) -> Result<Submission, Failure> {
        let token = native_credential(headers, accepts_api_key)?;
        if headers.contains_key("bitrouter-tenant-id")
            || headers.contains_key("bitrouter-principal-id")
        {
            return Err(ErrorCode::InvalidRequest.into());
        }
        #[cfg(test)]
        if headers.contains_key("x-test-execution-revision") {
            return self.test_submission(token, headers).await;
        }
        self.submission_for_binding(token, None, super::authority::live::DependencyIntent::Fresh)
            .await
    }

    #[cfg(test)]
    pub(in crate::tenancy) async fn submission(
        &self,
        headers: &HeaderMap,
    ) -> Result<Submission, Failure> {
        let token = super::http::bearer(headers)?;
        self.test_submission(token, headers).await
    }

    #[cfg(test)]
    async fn test_submission(
        &self,
        token: &str,
        headers: &HeaderMap,
    ) -> Result<Submission, Failure> {
        let state = self.current()?;
        let revision = one_header(headers, "x-test-execution-revision")?
            .ok_or(ErrorCode::InvalidRequest)?
            .try_into()
            .map_err(|_| ErrorCode::InvalidRequest)?;
        let correlation = one_header(headers, "x-test-correlation-id")?
            .unwrap_or("same-correlation")
            .try_into()
            .map_err(|_| ErrorCode::InvalidRequest)?;
        self.submission_for_binding(
            token,
            Some(DispatchIdentity {
                installation_id: state.installation.clone(),
                instance_id: self.instance.clone(),
                capability_revision: self.capability_revision(&state)?,
                execution_revision: revision,
                correlation_id: correlation,
                selection: None,
            }),
            super::authority::live::DependencyIntent::Fresh,
        )
        .await
    }

    async fn submission_for_binding(
        &self,
        token: &str,
        binding: Option<DispatchIdentity>,
        preparation: super::authority::live::DependencyIntent,
    ) -> Result<Submission, Failure> {
        let authenticated = self
            .authenticate_token(
                token,
                preparation == super::authority::live::DependencyIntent::Fresh,
                binding.is_none(),
            )
            .await?;
        let (tenant, principal, credential, binding) = self
            .authority
            .read()
            .map_err(Failure::from)?
            .check(&authenticated.lease, |view| {
                let state = view.facts();
                let credential = state.credential(&authenticated.caller, Utc::now())?;
                let tenant = &credential.tenant;
                let binding = match binding {
                    Some(binding) => binding,
                    None => {
                        if !state
                            .effective(&authenticated.caller, tenant, Utc::now())?
                            .permits(Permission::ExecutionSubmit)
                        {
                            return Err(ErrorCode::Forbidden);
                        }
                        let execution_revision = self
                            .default_execution_revision(state, tenant)
                            .ok_or(ErrorCode::NotFound)?;
                        DispatchIdentity {
                            installation_id: state.installation.clone(),
                            instance_id: self.instance.clone(),
                            capability_revision: self.capability_revision(state)?,
                            execution_revision,
                            correlation_id: uuid::Uuid::new_v4()
                                .to_string()
                                .try_into()
                                .map_err(|_| ErrorCode::AuthorityUnavailable)?,
                            selection: None,
                        }
                    }
                };
                Ok((
                    tenant.clone(),
                    credential.principal.clone(),
                    credential.id.clone(),
                    binding,
                ))
            })
            .map_err(Failure::from)?;
        let submission = Submission {
            purpose: SubmissionPurpose::Generation,
            caller: authenticated.caller,
            authority: authenticated.lease,
            preparation,
            tenant,
            principal,
            credential,
            binding,
            named: false,
            deadline: self.submission_deadline(),
            cancelled: tokio_util::sync::CancellationToken::new(),
        };
        self.with_dispatch_authority(&submission, |_| Ok(()))
            .map_err(Failure::from)?;
        Ok(submission)
    }

    fn default_execution_revision(
        &self,
        state: &Snapshot,
        tenant: &TenantId,
    ) -> Option<RevisionId> {
        state
            .active_configurations
            .get(tenant)
            .cloned()
            .or_else(|| {
                self.resources
                    .configured()
                    .map(|catalog| catalog.revision.clone())
            })
    }

    pub(super) fn named_submission(
        &self,
        owner: &super::executions::authority::Owner,
        configuration: Option<RevisionId>,
        selection: Option<OrderedCandidateSelection>,
        caller_id: &str,
    ) -> Result<Submission, Failure> {
        let (execution_revision, capability_revision) = self
            .authority
            .read()
            .map_err(Failure::from)?
            .check(&owner.auth.lease, |view| {
                let state = view.facts();
                let revision = configuration
                    .or_else(|| self.default_execution_revision(state, &owner.tenant))
                    .ok_or(ErrorCode::CapabilityMismatch)?;
                Ok((revision, self.capability_revision(state)?))
            })
            .map_err(Failure::from)?;
        if selection.as_ref().is_some_and(|selection| {
            selection.candidate_indices.len()
                > usize::from(self.execution_settings.ordered_attempt_limit)
        }) {
            return Err(ErrorCode::CapacityExceeded.into());
        }
        let submission = Submission {
            purpose: SubmissionPurpose::Generation,
            caller: owner.auth.caller.clone(),
            authority: owner.auth.lease.clone(),
            preparation: super::authority::live::DependencyIntent::Fresh,
            tenant: owner.tenant.clone(),
            principal: owner.principal.clone(),
            credential: owner.credential.clone(),
            binding: DispatchIdentity {
                installation_id: owner.installation.clone(),
                instance_id: self.instance.clone(),
                capability_revision,
                execution_revision,
                correlation_id: caller_id
                    .try_into()
                    .map_err(|_| Failure::from(ErrorCode::InvalidRequest))?,
                selection,
            },
            named: true,
            deadline: self.submission_deadline(),
            cancelled: tokio_util::sync::CancellationToken::new(),
        };
        self.with_dispatch_authority(&submission, |state| {
            if let Some(selection) = &submission.binding.selection {
                let effective =
                    state.effective(&submission.caller, &submission.tenant, Utc::now())?;
                // Only grant scope is loaded on authentication. Lifecycle
                // facts are loaded and checked by prepare_submission/authorize_effect.
                if !permits_resource(&effective, &selection.route) {
                    return Err(ErrorCode::Forbidden);
                }
            }
            Ok(())
        })
        .map_err(Failure::from)?;
        Ok(submission)
    }

    fn file_catalog(
        &self,
        submission: &Submission,
    ) -> Option<&super::resources::execution::catalog::Catalog> {
        self.resources
            .configured()
            .filter(|catalog| catalog.revision == submission.binding.execution_revision)
    }

    /// Whether a native request may continue a response stored by its provider.
    pub(super) fn resumes_stored(&self, submission: &Submission) -> bool {
        self.file_catalog(submission).is_none() && self.http_continuation.state.enabled()
    }

    pub(crate) async fn admit_http_input(
        &self,
        mut submission: Submission,
        input: &crate::gateway::pipeline::types::PipelineInput,
        inbound: &ApiProtocol,
    ) -> Result<Arc<TenantExecution>, Failure> {
        use crate::gateway::pipeline::types::PipelineInput;
        let model = match input {
            PipelineInput::Generation(prompt) => &prompt.model,
            PipelineInput::Decisions(request) => &request.model,
        };
        if submission.binding.selection.is_none()
            && let Some(catalog) = self.file_catalog(&submission)
        {
            submission.binding.selection = Some(
                self.with_dispatch_authority(&submission, |state| {
                    let effective =
                        state.effective(&submission.caller, &submission.tenant, Utc::now())?;
                    catalog.native_selection(
                        model,
                        inbound,
                        self.execution_settings.ordered_attempt_limit,
                        |reference| permits_resource(&effective, reference),
                    )
                })
                .map_err(Failure::from)?,
            );
        }
        if submission.binding.selection.is_some() {
            ordered_prompt(
                input.generation_prompt(),
                submission.named
                    && *inbound == ApiProtocol::Responses
                    && self.http_continuation.state.enabled(),
            )
            .map_err(Failure::from)?;
        }
        self.admit_execution(submission, model, inbound).await
    }

    pub(super) async fn native_models(&self, headers: &HeaderMap) -> Result<Vec<String>, Failure> {
        let submission = self.native_submission(headers, false).await?;
        if let Some(catalog) = self.file_catalog(&submission) {
            return self
                .with_dispatch_authority(&submission, |state| {
                    let effective =
                        state.effective(&submission.caller, &submission.tenant, Utc::now())?;
                    catalog
                        .native_models(self.execution_settings.ordered_attempt_limit, |reference| {
                            permits_resource(&effective, reference)
                        })
                })
                .map_err(Failure::from);
        }
        let revision = self.retained_execution(&submission).await?;
        let dependencies = revision.native_model_dependencies();
        self.prepare_submission(&submission, &dependencies, submission.preparation)
            .await?;
        self.with_dispatch_authority(&submission, |state| {
            Ok(revision.native_models(|reference, dependencies| {
                !state.resource_admission.protected(reference)
                    && authorize_route(state, &submission, dependencies).is_ok()
            }))
        })
        .map_err(Failure::from)
    }

    pub(crate) async fn admit_execution(
        &self,
        submission: Submission,
        raw_model: &str,
        inbound: &ApiProtocol,
    ) -> Result<Arc<TenantExecution>, Failure> {
        self.with_dispatch_authority(&submission, |_| Ok(()))
            .map_err(Failure::from)?;
        let revision = self.retained_execution(&submission).await?;
        let route = if let Some(selection) = &submission.binding.selection {
            if raw_model != selection.route.resource_id.as_str() {
                return Err(ErrorCode::InvalidRequest.into());
            }
            revision.select_ordered(
                &selection.route,
                inbound,
                &selection.candidate_indices,
                selection.admission_mode,
            )
        } else {
            revision.select(raw_model, inbound)
        }
        .map_err(Failure::from)?;
        if submission.named {
            route
                .require_native_execution(inbound)
                .map_err(Failure::from)?;
        }
        self.admit_pinned_execution(submission, revision, route)
            .await
    }

    async fn admit_pinned_execution(
        &self,
        mut submission: Submission,
        revision: super::cache::Pin<RetainedExecutionRevision>,
        route: Arc<RetainedRoute>,
    ) -> Result<Arc<TenantExecution>, Failure> {
        self.prepare_submission(&submission, route.dependencies(), submission.preparation)
            .await?;
        submission.preparation = super::authority::live::DependencyIntent::Owner;
        self.with_dispatch_view(&submission, |view| {
            authorize_effect(view.facts(), &submission, &route)?;
            self.require_static_ordered_credentials(view, &route)
        })
        .map_err(Failure::from)?;
        let configured = revision.is_configured();
        let limits = revision.document().limits.clone();
        route.require_capabilities().map_err(Failure::from)?;
        #[cfg(feature = "eval-publication")]
        let eval_publication = revision.document().eval_publication;
        drop(revision);
        // Bound volumes are refreshed under accounting before count pins/grants.
        // Preserve the existing refusal/test behavior for an unbound volume.
        if self.receipt_volume.is_none()
            && self.db.get_database_backend() == sea_orm::DatabaseBackend::Sqlite
        {
            let free = super::receipts::capacity::free_space(self.receipt_volume.as_deref())
                .map_err(|_| Failure::from(ErrorCode::StorageUnavailable))?;
            self.admission.receipt_probe(free);
        }
        let _count = self
            .pin_unknown_count(&submission.tenant, submission.deadline())
            .await?;
        let lease = if configured {
            self.admission
                .acquire_configured_until(&submission.tenant, false, submission.deadline())
                .await
        } else {
            self.admission
                .acquire_until(&submission.tenant, &limits, submission.deadline())
                .await
        }
        .map_err(Failure::from)?;
        let intent_slot = if route.is_ordered() {
            Some(self.execution_job_slot(submission.deadline()).await?)
        } else {
            None
        };
        let execution = self.finish_admission(
            submission,
            route,
            lease,
            #[cfg(feature = "eval-publication")]
            eval_publication,
        )?;
        self.prepare_ordered_intent(&execution, intent_slot).await?;
        execution.revalidate().map_err(Failure::from)?;
        Ok(execution)
    }

    fn require_static_ordered_credentials(
        &self,
        view: &super::authority::live::View,
        route: &RetainedRoute,
    ) -> Result<(), ErrorCode> {
        if route.is_ordered() {
            for reference in route
                .dependencies()
                .iter()
                .filter(|reference| reference.resource_kind == ResourceKind::Credential)
            {
                if view.oauth(reference)?.is_some() {
                    return Err(ErrorCode::CapabilityMismatch);
                }
            }
        }
        Ok(())
    }

    fn finish_admission(
        &self,
        mut submission: Submission,
        route: Arc<RetainedRoute>,
        lease: super::admission::Lease,
        #[cfg(feature = "eval-publication")] eval_publication: bool,
    ) -> Result<Arc<TenantExecution>, Failure> {
        if submission.purpose != SubmissionPurpose::Generation {
            return Err(ErrorCode::CapabilityMismatch.into());
        }
        // Waiting for capacity never extends a token/binding lifetime. The
        // exact submitted revision remains pinned even after activation changes.
        self.with_dispatch_view(&submission, |view| {
            authorize_effect(view.facts(), &submission, &route)?;
            self.require_static_ordered_credentials(view, &route)
        })
        .map_err(Failure::from)?;
        submission.deadline = submission
            .deadline
            .admit(self.execution_settings.execution_timeout_secs);
        let id = uuid::Uuid::new_v4()
            .to_string()
            .try_into()
            .map_err(|_| Failure::from(ErrorCode::AuthorityUnavailable))?;
        lease.bind_execution(&id).map_err(Failure::from)?;
        let execution = Arc::new(TenantExecution {
            service: self.clone(),
            submission,
            id,
            route,
            #[cfg(feature = "eval-publication")]
            eval_publication,
            journal: std::sync::OnceLock::new(),
            rejection: Mutex::new(None),
            hop: Mutex::new(None),
            http_continuation_rank: std::sync::OnceLock::new(),
            google_chat: Default::default(),
            preparation_claimed: AtomicBool::new(false),
            managed_files: AtomicBool::new(false),
            entered: AtomicBool::new(false),
            #[cfg(feature = "eval-publication")]
            observation: std::sync::OnceLock::new(),
            receipt: std::sync::OnceLock::new(),
            named_output: std::sync::OnceLock::new(),
            reasoning_provenance: std::sync::OnceLock::new(),
            receipt_ticket: std::sync::OnceLock::new(),
        });
        execution
            .journal
            .set(
                super::receipts::journal::Journal::new(&execution)
                    .map_err(|_| Failure::from(ErrorCode::CapabilityMismatch))?,
            )
            .map_err(|_| Failure::from(ErrorCode::AuthorityUnavailable))?;
        let receipt = super::receipts::owner::Owner::new(
            super::receipts::owner::Identity {
                installation: execution.submission.binding.installation_id.clone(),
                tenant: execution.submission.tenant.clone(),
                principal: execution.submission.principal.clone(),
                execution: execution.id.clone(),
                correlation: execution.submission.binding.correlation_id.clone(),
                revision: execution.submission.binding.execution_revision.clone(),
                named: execution.submission.named,
                ordered: execution
                    .route
                    .accepted_selection(
                        execution
                            .submission
                            .binding
                            .selection
                            .as_ref()
                            .and_then(|selection| selection.generation_defaults_digest.as_ref()),
                    )
                    .map_err(Failure::from)?
                    .map(|selection| (selection, self.execution_settings.ordered_attempt_limit)),
            },
            execution.journal().map_err(Failure::from)?.clone(),
            self.completions.clone(),
            Arc::new(lease),
            self.admission.clone(),
            self.cleanup.clone(),
            (
                execution.submission.deadline,
                execution.submission.cancelled.clone(),
                &self.execution_settings,
                self.receipt_observer
                    .timing(&execution.submission.binding.correlation_id),
            ),
        );
        if receipt.identity.ordered.is_some() {
            let stamp = self
                .startup
                .as_ref()
                .ok_or_else(|| Failure::from(ErrorCode::CapabilityMismatch))?
                .bootstrap_stamp(&self.cleanup)
                .map_err(|_| Failure::from(ErrorCode::AuthorityUnavailable))?;
            let intent = super::receipts::ordered::intent::Intent::new(&receipt.identity, stamp)
                .map_err(|_| Failure::from(ErrorCode::CapacityExceeded))?;
            receipt
                .intent
                .set(Arc::new(intent))
                .map_err(|_| Failure::from(ErrorCode::AuthorityUnavailable))?;
        }
        let ticket = self
            .pipelines
            .admit(receipt.clone())
            .map_err(|_| Failure::from(ErrorCode::CapacityExceeded))?;
        execution
            .receipt
            .set(receipt.clone())
            .map_err(|_| Failure::from(ErrorCode::AuthorityUnavailable))?;
        execution
            .receipt_ticket
            .set(ticket)
            .map_err(|_| Failure::from(ErrorCode::AuthorityUnavailable))?;
        receipt.observation.admitted();
        Ok(execution)
    }
}

impl TenantExecution {
    pub(crate) fn uses_managed_files(&self) {
        self.managed_files.store(true, Ordering::Release);
    }

    pub(crate) fn receipt_owner(
        &self,
    ) -> crate::gateway::error::Result<&Arc<super::receipts::owner::Owner>> {
        self.receipt.get().ok_or_else(|| {
            crate::gateway::error::BitrouterError::internal("admitted receipt owner missing")
        })
    }
    pub(crate) async fn terminal_receipt(
        &self,
        outcome: bitrouter_ai::tenancy::execution::Outcome,
    ) -> crate::gateway::error::Result<()> {
        if let Some(output) = self.named_output() {
            output.before_settlement(outcome).await;
        }
        self.receipt_owner()?
            .finish(outcome)
            .await
            .map_err(|code| {
                self.reject(code);
                crate::gateway::error::BitrouterError::UpstreamUnavailable
            })?;
        // Persisted provider work belongs to the admitted execution. Revoking
        // or rotating its caller blocks another send, not this completion.
        // The receipt await may still cross the execution's original lifetime
        // ceiling; continuation publication has its own tenant-state fence.
        if outcome == bitrouter_ai::tenancy::execution::Outcome::Completed
            && (self.submission.deadline.expired() || self.submission.cancelled.is_cancelled())
        {
            return Err(self.reject(ErrorCode::CapacityExceeded));
        }
        // Test-only caller scheduling AFTER the original durable receipt and
        // lifetime checks; no production ACK, actor, SQL or optional-write gate.
        #[cfg(all(test, unix))]
        self.service.technical_io.after_receipt_ack(&self.id).await;
        Ok(())
    }

    #[cfg(feature = "eval-publication")]
    pub(crate) fn storage_identity(&self) -> (&InstallationId, &TenantId, &PrincipalId) {
        (
            &self.submission.binding.installation_id,
            &self.submission.tenant,
            &self.submission.principal,
        )
    }

    /// Exact immutable configuration admitted for this execution.
    pub(crate) fn configuration_revision(&self) -> &RevisionId {
        &self.submission.binding.execution_revision
    }

    #[cfg(feature = "eval-publication")]
    pub(crate) fn eval_store(&self) -> crate::eval::store::EvalStore {
        crate::eval::store::EvalStore::for_execution(self.service.db.clone(), self)
    }

    #[cfg(feature = "eval-publication")]
    pub(super) fn eval_origin(&self, origin: &Arc<super::transaction::Proof>) -> bool {
        Arc::ptr_eq(origin, &self.service.cleanup)
    }

    #[cfg(feature = "eval-publication")]
    pub(super) fn observation_matches(
        &self,
        observation: &Arc<super::eval::observation::RequiredObservation>,
    ) -> bool {
        self.observation
            .get()
            .is_some_and(|own| Arc::ptr_eq(own, observation))
    }

    #[cfg(feature = "eval-publication")]
    pub(crate) async fn persist_observation(
        self: &Arc<Self>,
        observation: Arc<super::eval::observation::RequiredObservation>,
        subject: Arc<bitrouter_ai::eval::EvalSubject>,
        deadline: tokio::time::Instant,
    ) -> crate::gateway::error::Result<()> {
        self.service
            .persist_observation(self.clone(), observation, subject, deadline)
            .await
    }

    pub(in crate::tenancy) fn set_named_output(
        &self,
        output: Arc<super::executions::output::OutputChannel>,
    ) -> Result<(), ErrorCode> {
        self.named_output
            .set(output)
            .map_err(|_| ErrorCode::CapabilityMismatch)
    }

    pub(crate) fn named_output(&self) -> Option<&Arc<super::executions::output::OutputChannel>> {
        self.named_output.get()
    }

    /// Set before dispatch when the submission replays Responses reasoning.
    pub(in crate::tenancy) fn set_reasoning_provenance(
        &self,
        index: super::executions::provenance::Index,
    ) -> Result<(), ErrorCode> {
        self.reasoning_provenance
            .set(index)
            .map_err(|_| ErrorCode::CapabilityMismatch)
    }

    /// Recorded origins of the replayed reasoning, when dispatch must check them.
    pub(crate) fn reasoning_provenance(&self) -> Option<&super::executions::provenance::Index> {
        self.reasoning_provenance.get()
    }

    /// The upstream credential a send to `target` would use, as receipts name it.
    /// Admission asks before the execution reaches `target`, so this grants no
    /// send and does not depend on the current candidate.
    pub(crate) fn reasoning_origin(
        &self,
        target: &RoutingTarget,
    ) -> Result<super::executions::provenance::Origin, ErrorCode> {
        let target = super::receipts::journal::project_target(
            self.installation_id(),
            self.route.reference(),
            &self.route.match_candidate(target)?,
            &target.provider_name,
            &target.service_id,
            target.account_label.as_deref(),
        )
        .map_err(super::receipts::journal_error)?;
        Ok(super::executions::provenance::Origin::of(&target))
    }

    /// Persist the actual armed attempts of a caller-addressed execution.
    pub(crate) async fn record_named_send(
        &self,
        target: &RoutingTarget,
        oauth: Option<&super::oauth::ModelStamp>,
    ) -> Result<(), ErrorCode> {
        if let Some(output) = self.named_output() {
            output.record_possible_attempts(&self.service, self).await?;
            self.with_send_authority(|view| self.validate_oauth_model(view, target, oauth))?;
        }
        Ok(())
    }

    pub(crate) fn discovered_deployment(
        &self,
        target: &RoutingTarget,
    ) -> Result<Option<bitrouter_ai::executions::deployment::Deployment>, ErrorCode> {
        self.route.discovered_deployment(target)
    }

    pub(in crate::tenancy) fn named_origin(
        &self,
        index: u16,
    ) -> Option<(bitrouter_ai::tenancy::ordered::GenerationProtocol, u16)> {
        self.route.named_origin(index)
    }

    pub(in crate::tenancy) fn named_selection(&self) -> Option<&OrderedCandidateSelection> {
        self.submission.binding.selection.as_ref()
    }

    pub(crate) fn check_named_delivery(
        &self,
    ) -> crate::gateway::error::Result<&Arc<super::executions::output::OutputChannel>> {
        self.check_delivery().map_err(|code| self.reject(code))?;
        self.named_output()
            .ok_or(crate::gateway::error::BitrouterError::UpstreamUnavailable)
    }

    pub(crate) fn installation_id(&self) -> &InstallationId {
        &self.submission.binding.installation_id
    }

    pub(super) fn tenant(&self) -> &TenantId {
        &self.submission.tenant
    }

    pub(crate) fn id(&self) -> &ExecutionId {
        &self.id
    }

    pub(crate) fn remaining(&self) -> Option<std::time::Duration> {
        self.submission
            .deadline
            .instant()
            .map(|deadline| deadline.saturating_duration_since(tokio::time::Instant::now()))
    }

    pub(crate) fn caller(&self) -> CallerContext {
        CallerContext::new(
            self.submission.credential.as_str(),
            self.submission.principal.as_str(),
        )
    }

    pub(crate) fn route(&self) -> &Arc<RetainedRoute> {
        &self.route
    }

    /// Paid completion keeps its admitted caller authority. Output still obeys
    /// the execution lifetime and explicit revocation of its resource graph.
    pub(crate) fn check_delivery(&self) -> Result<(), ErrorCode> {
        if self.submission.deadline.expired() || self.submission.cancelled.is_cancelled() {
            return Err(ErrorCode::CapacityExceeded);
        }
        self.service
            .authority
            .read()?
            .check(&self.submission.authority, |view| {
                if self
                    .route
                    .dependencies()
                    .iter()
                    .any(|reference| view.facts().resource_lifecycle.revoked(reference))
                {
                    return Err(ErrorCode::Forbidden);
                }
                Ok(())
            })
    }

    /// All model, refresh and auxiliary sends share the same owner checks.
    fn with_send_authority<T>(
        &self,
        check: impl FnOnce(&super::authority::live::View) -> Result<T, ErrorCode>,
    ) -> Result<T, ErrorCode> {
        self.service.with_dispatch_guard(&self.submission, |guard| {
            guard.check(&self.submission.authority, |view| {
                let rejection = self
                    .rejection
                    .lock()
                    .map_err(|_| ErrorCode::AuthorityUnavailable)?;
                if let Some(code) = *rejection {
                    return Err(code);
                }
                authorize_effect(view.facts(), &self.submission, &self.route)?;
                if self.managed_files.load(Ordering::Acquire) {
                    let effective = view.facts().effective(
                        &self.submission.caller,
                        &self.submission.tenant,
                        Utc::now(),
                    )?;
                    if !effective.permits(Permission::FilesRead)
                        || !effective.covers(&super::mutation::tenant_scope())
                    {
                        return Err(ErrorCode::Forbidden);
                    }
                }
                check(view)
            })
        })
    }

    pub(crate) fn revalidate(&self) -> Result<(), ErrorCode> {
        self.with_send_authority(|_| Ok(()))
    }

    pub(crate) async fn credential(
        &self,
        target: &RoutingTarget,
    ) -> Result<OwnedCredential, ErrorCode> {
        self.revalidate()?;
        let reference = self.route.match_candidate(target)?;
        let credential = self
            .service
            .retained_credential(&self.submission, &reference, &target.api_base)
            .await
            .map_err(|failure| failure.0.code)?;
        #[cfg(test)]
        self.service
            .receipt_credential_read_for_test(&self.id)
            .await;
        self.revalidate()?;
        Ok(OwnedCredential {
            reference,
            credential,
        })
    }

    pub(crate) fn journal(&self) -> Result<&Arc<super::receipts::journal::Journal>, ErrorCode> {
        self.journal.get().ok_or(ErrorCode::AuthorityUnavailable)
    }

    /// Exact static identity is validated and a slot is reserved before auth.
    pub(crate) fn reserve_attempt(
        &self,
        target: &RoutingTarget,
    ) -> Result<super::receipts::journal::AttemptPermit, ErrorCode> {
        self.revalidate()?;
        let stamp = super::receipts::journal::TargetStamp::for_execution(self, target)
            .map_err(super::receipts::journal_error)?;
        let mut permit = self
            .journal()?
            .reserve(stamp)
            .map_err(super::receipts::journal_error)?;
        permit.bind_operational(self.bound_hop(target)?);
        if let Some(owner) = self
            .receipt
            .get()
            .filter(|owner| owner.named_lifecycle.is_some())
        {
            permit.bind_producer(super::executions::provenance::Producer::new(
                self.service.reasoning_in_flight.clone(),
                owner,
            ));
        }
        Ok(permit)
    }

    /// Verify the original PostgreSQL owner before the final synchronous send gate.
    pub(crate) async fn verify_database_owner(&self) -> Result<(), ErrorCode> {
        if self.service.db.get_database_backend() != sea_orm::DatabaseBackend::Postgres {
            return Ok(());
        }
        self.revalidate()?;
        // Borrowed store-consumer fixtures predate the owning-process profile.
        // The owned backend suite supplies a real lease and exercises this gate.
        #[cfg(test)]
        if self.service.owner_lost.is_none() {
            return Ok(());
        }
        let statement =
            sea_orm::Statement::from_string(sea_orm::DatabaseBackend::Postgres, "SELECT 1");
        let query = self.service.db.query_one(statement);
        let lost = self
            .service
            .owner_lost
            .as_ref()
            .ok_or(ErrorCode::AuthorityUnavailable)?;
        let result = tokio::select! {
            biased;
            _ = lost.cancelled() => { self.service.cleanup.quarantine(); return Err(ErrorCode::StorageUnavailable); },
            result = query => result,
        };
        match result {
            Ok(Some(_)) => self.revalidate(),
            Err(sea_orm::DbErr::ConnectionAcquire(sea_orm::ConnAcquireErr::Timeout)) => {
                Err(ErrorCode::CapacityExceeded)
            }
            _ => {
                self.service.cleanup.quarantine();
                Err(ErrorCode::StorageUnavailable)
            }
        }
    }

    /// The last synchronous current-grant check and arming share one authority lock.
    #[cfg(test)]
    pub(crate) fn arm_attempt(
        &self,
        target: &RoutingTarget,
        permit: &mut super::receipts::journal::AttemptPermit,
        authenticated: &super::receipts::journal::TargetStamp,
    ) -> Result<AttemptId, ErrorCode> {
        self.arm_attempt_with_oauth(target, permit, authenticated, None)
    }

    pub(crate) fn arm_attempt_with_oauth(
        &self,
        target: &RoutingTarget,
        permit: &mut super::receipts::journal::AttemptPermit,
        authenticated: &super::receipts::journal::TargetStamp,
        oauth: Option<&super::oauth::ModelStamp>,
    ) -> Result<AttemptId, ErrorCode> {
        if self.route.is_ordered()
            && !self
                .receipt
                .get()
                .is_some_and(|owner| owner.intent_ready.load(Ordering::Acquire))
        {
            return Err(ErrorCode::AuthorityUnavailable);
        }
        let actual = super::receipts::journal::TargetStamp::for_execution(self, target)
            .map_err(super::receipts::journal_error)?;
        if !actual.matches(authenticated) {
            return Err(ErrorCode::Forbidden);
        }
        self.with_send_authority(|view| {
            self.validate_oauth_model(view, target, oauth)?;
            let hop = self.bound_hop(target)?;
            if self.profiled()
                && let Some(hop) = &hop
            {
                hop.consume()?;
            }
            let id = permit
                .arm(authenticated)
                .map_err(super::receipts::journal_error)?;
            if let Some(hop) = hop {
                hop.armed(id.clone());
            }
            Ok(id)
        })
    }

    #[cfg(test)]
    pub(crate) fn admit_send(&self, target: &RoutingTarget) -> Result<AttemptId, ErrorCode> {
        let mut permit = self.reserve_attempt(target)?;
        let stamp = permit.stamp().clone();
        self.arm_attempt(target, &mut permit, &stamp)
    }

    /// Authority failures stop fallback and remain available to the HTTP layer
    /// as typed tenancy failures without exposing secret-bearing diagnostics.
    pub(crate) fn reject(&self, code: ErrorCode) -> crate::gateway::error::BitrouterError {
        if let Ok(mut rejection) = self.rejection.lock() {
            rejection.get_or_insert(code);
        }
        crate::gateway::error::BitrouterError::Forbidden(
            "tenant execution is no longer eligible".into(),
        )
    }

    /// Keep internal eligibility failures non-retryable, while exposing their
    /// actual tenancy class at HTTP ingress. A reserved send cannot prove that
    /// no provider work began; full per-attempt evidence is a separate stage.
    pub(crate) fn failure(&self) -> Option<Failure> {
        let code = self.receipt.get().and_then(|owner| owner.failure()).or(
            match self.rejection.lock() {
                Ok(rejection) => *rejection,
                Err(_) => Some(ErrorCode::AuthorityUnavailable),
            },
        )?;
        let mut failure = Failure::new(code, None);
        failure.0.execution_id = Some(self.id.clone());
        failure.0.dispatch_state = self
            .journal()
            .and_then(|journal| journal.dispatch().map_err(super::receipts::journal_error))
            .unwrap_or(DispatchState::Unknown);
        Some(failure)
    }
}

fn authorize_effect(
    state: &Snapshot,
    submission: &Submission,
    route: &RetainedRoute,
) -> Result<(), ErrorCode> {
    use bitrouter_ai::tenancy::admission::AdmissionMode;
    let mode = route.admission_mode();
    if state.resource_admission.protected(route.reference()) && mode != AdmissionMode::Profiled {
        return Err(ErrorCode::CapabilityMismatch);
    }
    authorize_route(state, submission, route.dependencies())?;
    if mode == AdmissionMode::Profiled {
        if !route.is_ordered()
            || !submission
                .binding
                .selection
                .as_ref()
                .is_some_and(|selection| {
                    selection.admission_mode == mode && &selection.route == route.reference()
                })
        {
            return Err(ErrorCode::CapabilityMismatch);
        }
        for pinned in route
            .dependencies()
            .iter()
            .filter(|reference| reference.resource_kind == ResourceKind::Policy)
        {
            state
                .resource_admission
                .current_profile(pinned)
                .ok_or(ErrorCode::Forbidden)?;
        }
        // Runtime admission is consumed separately at the actual arm boundary.
        // Authority-only reads and queue admission never spend rate capacity.
    }
    Ok(())
}

fn authorize_route(
    state: &Snapshot,
    submission: &Submission,
    dependencies: &[ResourceRef],
) -> Result<(), ErrorCode> {
    let effective = state.effective(&submission.caller, &submission.tenant, Utc::now())?;
    if dependencies.is_empty() {
        return Err(ErrorCode::Forbidden);
    }
    for reference in dependencies {
        if state.resource_lifecycle.revoked(reference) {
            return Err(ErrorCode::Forbidden);
        }
        if reference.owner_kind == OwnerKind::Tenant
            && reference.owner_id.as_str() != submission.tenant.as_str()
        {
            return Err(ErrorCode::Forbidden);
        }
        if !permits_resource(&effective, reference) {
            return Err(ErrorCode::Forbidden);
        }
    }
    Ok(())
}

fn permits_resource(effective: &super::authority::Effective<'_>, reference: &ResourceRef) -> bool {
    let permission = if reference.resource_kind == ResourceKind::Credential {
        Permission::CredentialUse
    } else {
        Permission::ExecutionSubmit
    };
    effective.permits(permission)
        && effective.covers(&GrantScope::Resources {
            resources: vec![reference.key()],
        })
}

/// Shared credential selection for native Messages and the Files dialects.
pub(in crate::tenancy) fn native_credential(
    headers: &HeaderMap,
    accepts_api_key: bool,
) -> Result<&str, Failure> {
    if accepts_api_key && let Some(key) = one_header(headers, "x-api-key")? {
        if headers.contains_key("authorization")
            || key.is_empty()
            || key.bytes().any(|b| b.is_ascii_whitespace())
        {
            return Err(ErrorCode::InvalidRequest.into());
        }
        Ok(key)
    } else {
        super::http::bearer(headers)
    }
}

fn one_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, Failure> {
    let mut values = headers.get_all(name).iter();
    let value = values
        .next()
        .map(|v| v.to_str())
        .transpose()
        .map_err(|_| Failure::from(ErrorCode::InvalidRequest))?;
    if values.next().is_some() {
        return Err(ErrorCode::InvalidRequest.into());
    }
    Ok(value)
}

fn ordered_prompt(
    prompt: Option<&bitrouter_ai::types::Prompt>,
    http_continuation: bool,
) -> Result<(), ErrorCode> {
    let prompt = prompt.ok_or(ErrorCode::CapabilityMismatch)?;
    if [
        "previous_response_id",
        "conversation",
        "context_management",
        "cachedContent",
    ]
    .iter()
    .any(|field| {
        if *field == "previous_response_id" && http_continuation {
            return prompt
                .params
                .supplemental_extra
                .get(*field)
                .is_some_and(|value| !value.is_null());
        }
        [&prompt.params.extra, &prompt.params.supplemental_extra]
            .iter()
            .any(|values| values.get(*field).is_some_and(|value| !value.is_null()))
    }) {
        return Err(ErrorCode::CapabilityMismatch);
    }
    Ok(())
}
