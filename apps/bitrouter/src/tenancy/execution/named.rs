//! Plan the pinned route and qualify the submitted request before claiming its ID.
use super::super::executions::routing::protocols;
use super::*;
use crate::gateway::{model::protocol::target_admission, pipeline::types::PipelineInput};
use bitrouter_ai::{
    executions::{Protocol, conversion::ProtocolPolicy},
    tenancy::ordered::GenerationProtocol,
};

pub(in crate::tenancy) enum Refusal {
    Service(Failure),
    Policy,
    Unrepresentable,
    Encoder,
}

impl From<Failure> for Refusal {
    fn from(value: Failure) -> Self {
        Self::Service(value)
    }
}

impl From<ErrorCode> for Refusal {
    fn from(value: ErrorCode) -> Self {
        Self::Service(value.into())
    }
}

/// No execution ID, lease, receipt, capacity reservation or attempt is created.
pub(in crate::tenancy) struct AdmissionPlan {
    submission: Submission,
    executor: Arc<crate::gateway::pipeline::executor::HttpExecutor>,
    route: Arc<RetainedRoute>,
    revision: super::super::cache::Pin<RetainedExecutionRevision>,
    discovered: bool,
    attempt_limit: usize,
}

impl AdmissionPlan {
    pub(in crate::tenancy) fn qualify(
        &mut self,
        input: &PipelineInput,
        caller: ProtocolPolicy,
        x: Protocol,
        semantic_beta: bool,
    ) -> Result<(), Refusal> {
        let route = Arc::get_mut(&mut self.route).ok_or(Refusal::Encoder)?;
        let mut effective = input.clone();
        route.apply_generation_defaults(&mut effective);
        let prompt = effective
            .generation_prompt_mut()
            .ok_or(Refusal::Unrepresentable)?;
        crate::gateway::pipeline::context::apply_prompt_defaults(prompt, &route.overrides());
        let dispatch = self.executor.outbound_dispatch();
        route.qualify_named(self.discovered, self.attempt_limit, |target| {
            let y = match target.api_protocol {
                ApiProtocol::ChatCompletions => Protocol::ChatCompletions,
                ApiProtocol::Responses => Protocol::Responses,
                ApiProtocol::Messages => Protocol::Messages,
                _ => return Err(Refusal::Policy),
            };
            if !self
                .revision
                .document()
                .protocol_policy
                .permits_with(&caller, x, y)
            {
                return Err(Refusal::Policy);
            }
            if !prompt.stream && self.executor.requires_upstream_streaming(target) {
                return Err(Refusal::Unrepresentable);
            }
            if x != y && (semantic_beta || foreign_options(prompt)) {
                return Err(Refusal::Unrepresentable);
            }

            let (adapter, _) = dispatch
                .lookup(&target.api_protocol)
                .ok_or(Refusal::Unrepresentable)?;
            let model = target.model_target();
            crate::gateway::catalog::execution::validate_generation(target, prompt)
                .map_err(|_| Refusal::Unrepresentable)?;
            let mut projected = prompt.clone();
            // Reusable provider reasoning is credential-scoped. The execution
            // rechecks its actual provenance at send time. Do a no-authority
            // projection until the execution can establish the handle's origin.
            let (replay, dropped) = crate::tenancy::executions::provenance::project(
                &mut projected,
                &Default::default(),
                None,
            );
            if x != y && dropped > 0 {
                return Err(Refusal::Unrepresentable);
            }
            let report = target_admission(adapter.as_ref(), &projected, &model, &replay);
            if !report.issues.is_empty() {
                return Err(Refusal::Unrepresentable);
            }
            if y == Protocol::Responses && !prompt.params.stop.is_empty()
                || y != Protocol::Messages && prompt.params.top_k.is_some()
                || y != Protocol::ChatCompletions
                    && (prompt.params.seed.is_some()
                        || prompt.params.frequency_penalty.is_some()
                        || prompt.params.presence_penalty.is_some())
            {
                return Err(Refusal::Unrepresentable);
            }
            projected.model.clone_from(&model.service_id);
            adapter
                .render_request_with(&projected, &model, &replay)
                .map_err(|error| match error {
                    crate::gateway::model::error::ModelError::Incompatible { .. }
                    | crate::gateway::model::error::ModelError::InvalidRequest { .. } => {
                        Refusal::Unrepresentable
                    }
                    _ => Refusal::Encoder,
                })?;
            Ok(())
        })?;
        if self.discovered
            && let Some(binding) = self.submission.binding.selection.as_mut()
        {
            binding.candidate_indices = route.ordered_ordinals().ok_or(Refusal::Encoder)?.to_vec();
        }
        Ok(())
    }

    pub(in crate::tenancy) async fn admit(
        self,
        service: &Service,
    ) -> Result<Arc<TenantExecution>, Failure> {
        service
            .admit_pinned_execution(self.submission, self.revision, self.route)
            .await
    }
}

/// Native extensions are only forwarded by the codec that owns their wire.
/// A client constraint which would disappear must fail before a provider send.
fn foreign_options(prompt: &bitrouter_ai::types::Prompt) -> bool {
    prompt.params.extra.iter().any(|(key, value)| {
        !value.is_null() && !(key == "background" && value.as_bool() == Some(false))
    }) || prompt
        .params
        .chat_stream_options
        .as_ref()
        .is_some_and(|options| {
            options.include_usage.is_some()
                || options.include_obfuscation.is_some()
                || !options.extra.is_empty()
        })
}

impl Service {
    pub(in crate::tenancy) async fn plan_named(
        &self,
        mut submission: Submission,
        input: &PipelineInput,
        x: Protocol,
        mut origins: Vec<(GenerationProtocol, u16)>,
    ) -> Result<AdmissionPlan, Refusal> {
        let prompt = input.generation_prompt().ok_or(Refusal::Unrepresentable)?;
        let (inbound, ingress) = protocols(x);
        let discovered =
            submission.binding.selection.is_none() && self.file_catalog(&submission).is_some();
        if discovered && let Some(catalog) = self.file_catalog(&submission) {
            // The configured catalog is already an ordered route with an
            // authority-filtered candidate set; retain its fundable subset.
            let selected = self.with_dispatch_authority(&submission, |state| {
                let effective =
                    state.effective(&submission.caller, &submission.tenant, Utc::now())?;
                let mut first = None;
                let mut missing = ErrorCode::CapabilityMismatch;
                for p in [
                    x,
                    Protocol::ChatCompletions,
                    Protocol::Responses,
                    Protocol::Messages,
                ] {
                    let (wire, root) = protocols(p);
                    if origins.iter().any(|(r, _)| *r == root) {
                        continue;
                    }
                    match catalog.named_native_selection(&prompt.model, &wire, |r| {
                        permits_resource(&effective, r)
                    }) {
                        Ok(s) => {
                            origins.extend(s.candidate_indices.iter().map(|i| (root, *i)));
                            first.get_or_insert(s);
                        }
                        Err(
                            e @ (ErrorCode::NotFound
                            | ErrorCode::Forbidden
                            | ErrorCode::CapabilityMismatch
                            | ErrorCode::InvalidRequest),
                        ) => missing = e,
                        Err(e) => return Err(e),
                    }
                }
                let mut selection = first.ok_or(missing)?;

                selection.candidate_indices = if origins.iter().all(|(root, _)| *root == ingress) {
                    origins.iter().map(|(_, index)| *index).collect()
                } else {
                    (0..u16::try_from(origins.len()).map_err(|_| ErrorCode::CapacityExceeded)?)
                        .collect()
                };
                Ok(selection)
            })?;
            submission.binding.selection = Some(selected);
        }
        let revision = self.retained_execution(&submission).await?;
        let route = if let Some(selected) = submission.binding.selection.as_ref() {
            ordered_prompt(
                Some(prompt),
                x == Protocol::Responses && self.http_continuation.state.enabled(),
            )?;
            if prompt.model != selected.route.resource_id.as_str() {
                return Err(ErrorCode::InvalidRequest.into());
            }
            revision.select_named_targets(selected, &inbound, &origins)?
        } else {
            Arc::new(revision.named_discovery(&prompt.model, &inbound)?)
        };
        self.prepare_submission(&submission, route.dependencies(), submission.preparation)
            .await?;
        submission.preparation = super::super::authority::live::DependencyIntent::Owner;
        self.with_dispatch_view(&submission, |view| {
            authorize_effect(view.facts(), &submission, &route)?;
            self.require_static_ordered_credentials(view, &route)
        })?;
        route.require_capabilities()?;
        Ok(AdmissionPlan {
            submission,
            executor: self.executor.clone(),
            route,
            revision,
            discovered,
            attempt_limit: usize::from(self.execution_settings.ordered_attempt_limit),
        })
    }
}
