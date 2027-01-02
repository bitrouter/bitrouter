//! `PipelineBuilder` — the `language_model` sub-builder. Reached through
//! `App::builder().language_model(|lm| ...)`; also driven directly by `Plugin`
//! convenience packages.

use std::any::{TypeId, type_name};
use std::sync::Arc;
use std::time::Duration;

use crate::gateway::error::BitrouterError;
use crate::gateway::error::Result;
use crate::gateway::pipeline::execution::DEFAULT_KEEPALIVE;
use crate::gateway::pipeline::execution::Pipeline;
use crate::gateway::pipeline::executor::Executor;
use crate::gateway::pipeline::hooks::ExecutionHook;
use crate::gateway::pipeline::hooks::ObserveHook;
use crate::gateway::pipeline::hooks::PreRequestHook;
use crate::gateway::pipeline::hooks::RouteHook;
#[cfg(test)]
use crate::gateway::pipeline::hooks::StreamHook;
use crate::gateway::pipeline::operations::HookRegistration;
use crate::gateway::pipeline::operations::HookStage;
use crate::gateway::pipeline::request_checks::RequestCheckerRunner;
use crate::gateway::pipeline::routing::DefaultFallbackPolicy;
use crate::gateway::pipeline::routing::FallbackPolicy;
use crate::gateway::pipeline::routing::ModelSelector;
use crate::gateway::pipeline::routing::RoutingTable;
#[cfg(feature = "server-tools")]
use crate::gateway::pipeline::server_tools::loop_controller::ServerToolLoop;
#[cfg(feature = "server-tools")]
use crate::gateway::pipeline::server_tools::request_mcp::RequestMcp;
use crate::gateway::pipeline::settlement::RequiredFinalizer;
use crate::gateway::pipeline::settlement::SettlementRecorder;
use bitrouter_ai::types::ModelOperation;
use bitrouter_ai::types::OperationScope;

/// Builds a [`Pipeline`] for the `language_model` protocol. Every method takes
/// `&mut self` and returns `&mut Self`, so it composes both inside the
/// `App::builder().language_model(|lm| ...)` closure and in `Plugin::install`.
pub struct PipelineBuilder {
    pub(crate) chat_stream_usage: crate::config::ChatStreamUsage,
    pre_resolution_hooks: Vec<HookRegistration<dyn PreRequestHook>>,
    router_preparation_hooks: Vec<HookRegistration<dyn PreRequestHook>>,
    pre_request_hooks: Vec<HookRegistration<dyn PreRequestHook>>,
    route_hooks: Vec<HookRegistration<dyn RouteHook>>,
    model_selectors: Vec<HookRegistration<dyn ModelSelector>>,
    execution_hooks: Vec<HookRegistration<dyn ExecutionHook>>,
    pub(crate) decision_model: Option<crate::gateway::model::decision::DecisionRuntime>,
    #[cfg(test)]
    stream_hooks: Vec<Arc<dyn StreamHook>>,
    settlement_recorders: Vec<HookRegistration<dyn SettlementRecorder>>,
    required_finalizers: Vec<HookRegistration<dyn RequiredFinalizer>>,
    observe_hooks: Vec<HookRegistration<dyn ObserveHook>>,
    routing_table: Option<Arc<dyn RoutingTable>>,
    fallback_policy: Option<Arc<dyn FallbackPolicy>>,
    executor: Option<Arc<dyn Executor>>,
    #[cfg(feature = "server-tools")]
    server_tool_loop: Option<Arc<ServerToolLoop>>,
    #[cfg(feature = "server-tools")]
    request_mcp: Option<Arc<RequestMcp>>,
    fallback_backoff: Vec<Duration>,
    request_checker_runner: Option<Arc<dyn RequestCheckerRunner>>,
    served_operations: OperationScope,
    requirements: Vec<HookRequirement>,
    owned_drain: bool,
}

struct HookRequirement {
    stage: HookStage,
    type_id: TypeId,
    name: &'static str,
    operations: OperationScope,
}

impl PipelineBuilder {
    /// A fresh builder with default keepalive interval.
    pub fn new() -> Self {
        Self {
            chat_stream_usage: Default::default(),
            pre_resolution_hooks: Vec::new(),
            router_preparation_hooks: Vec::new(),
            pre_request_hooks: Vec::new(),
            route_hooks: Vec::new(),
            model_selectors: Vec::new(),
            decision_model: None,
            execution_hooks: Vec::new(),
            #[cfg(test)]
            stream_hooks: Vec::new(),
            settlement_recorders: Vec::new(),
            required_finalizers: Vec::new(),
            observe_hooks: Vec::new(),
            routing_table: None,
            fallback_policy: None,
            executor: None,
            #[cfg(feature = "server-tools")]
            server_tool_loop: None,
            #[cfg(feature = "server-tools")]
            request_mcp: None,
            fallback_backoff: Vec::new(),
            request_checker_runner: None,
            served_operations: OperationScope::Generation,
            requirements: Vec::new(),
            owned_drain: false,
        }
    }

    /// Retain task handles for an explicit serving or execution lifecycle.
    pub(crate) fn owned_drain(&mut self) -> &mut Self {
        self.owned_drain = true;
        self
    }

    /// Enable operations only after migrating the host's required protections.
    pub fn served_operations(&mut self, operations: OperationScope) -> &mut Self {
        self.served_operations = operations;
        self
    }

    /// Declare required protection independently of whether it was registered.
    /// The concrete type and stage must match an applicable registration.
    pub fn require_hook<H: 'static>(
        &mut self,
        stage: HookStage,
        operations: OperationScope,
    ) -> &mut Self {
        self.requirements.push(HookRequirement {
            stage,
            type_id: TypeId::of::<H>(),
            name: type_name::<H>(),
            operations,
        });
        self
    }

    /// Set the routing table (required).
    pub fn routing_table(&mut self, table: Arc<dyn RoutingTable>) -> &mut Self {
        self.routing_table = Some(table);
        self
    }

    /// Set the executor that performs upstream calls (required).
    pub fn executor(&mut self, executor: Arc<dyn Executor>) -> &mut Self {
        self.executor = Some(executor);
        self
    }

    /// Attach a server-side tool loop (`server_tools`). When set, non-streaming
    /// execution injects the loop's router tools, executes the model's calls to
    /// them, and re-calls the upstream until the model stops calling them.
    #[cfg(feature = "server-tools")]
    pub fn server_tool_loop(&mut self, server_loop: Arc<ServerToolLoop>) -> &mut Self {
        self.server_tool_loop = Some(server_loop);
        self
    }

    /// Serve the MCP servers that requests declare. Without it, such a request
    /// is refused.
    #[cfg(feature = "server-tools")]
    pub(crate) fn request_mcp(&mut self, request_mcp: Arc<RequestMcp>) -> &mut Self {
        self.request_mcp = Some(request_mcp);
        self
    }

    /// Set the delay schedule used before advancing after retryable upstream
    /// failures. The last delay repeats when the fallback chain is longer than
    /// the schedule. Empty (the default) keeps fallback immediate.
    pub fn fallback_backoff(&mut self, schedule: impl IntoIterator<Item = Duration>) -> &mut Self {
        self.fallback_backoff = schedule.into_iter().collect();
        self
    }

    /// Register a local pre-request hook for explicit operations, before configured
    /// native request checks. Checked requests see effective router defaults;
    /// selector rewrites belong in [`Self::router_preparation_hook`].
    pub fn pre_request_hook_for<H: PreRequestHook + 'static>(
        &mut self,
        hook: H,
        supported_operations: OperationScope,
    ) -> &mut Self {
        self.pre_request_hooks.push(HookRegistration::new(
            Arc::new(hook),
            supported_operations,
            TypeId::of::<H>(),
        ));
        self
    }

    /// Register a pre-resolution hook. These hooks run before named-router
    /// binding, defaults, and native request checks.
    /// Production uses this narrow stage for local declarations, auth, session
    /// selector normalization, and continuation preflight.
    pub fn pre_resolution_hook<H: PreRequestHook + 'static>(&mut self, hook: H) -> &mut Self {
        self.pre_resolution_hook_for(hook, OperationScope::Generation)
    }

    /// Register explicit operation support for this stage.
    pub fn pre_resolution_hook_for<H: PreRequestHook + 'static>(
        &mut self,
        hook: H,
        supported_operations: OperationScope,
    ) -> &mut Self {
        self.pre_resolution_hooks.push(HookRegistration::new(
            Arc::new(hook),
            supported_operations,
            TypeId::of::<H>(),
        ));
        self
    }

    /// Register a local router-preparation hook. It runs after the ingress
    /// router identity and request-check bindings are frozen, and before the
    /// effective selector's defaults and ordinary pre-request policy checks.
    /// A selector rewrite changes effective defaults, preferences, and policy,
    /// but never replaces the ingress router identity or checker bindings. A
    /// request without frozen checks cannot gain checks through a rewrite.
    pub fn router_preparation_hook<H: PreRequestHook + 'static>(&mut self, hook: H) -> &mut Self {
        self.router_preparation_hook_for(hook, OperationScope::Generation)
    }

    /// Register explicit operation support for this stage.
    pub fn router_preparation_hook_for<H: PreRequestHook + 'static>(
        &mut self,
        hook: H,
        supported_operations: OperationScope,
    ) -> &mut Self {
        self.router_preparation_hooks.push(HookRegistration::new(
            Arc::new(hook),
            supported_operations,
            TypeId::of::<H>(),
        ));
        self
    }

    /// Attach the host implementation for configured native request checks.
    pub fn request_checker_runner(&mut self, runner: Arc<dyn RequestCheckerRunner>) -> &mut Self {
        self.request_checker_runner = Some(runner);
        self
    }

    /// Register a Stage-2 route hook (runs in registration order).
    pub fn route_hook<H: RouteHook + 'static>(&mut self, hook: H) -> &mut Self {
        self.route_hook_for(hook, OperationScope::Generation)
    }

    /// Register explicit operation support for this stage.
    pub fn route_hook_for<H: RouteHook + 'static>(
        &mut self,
        hook: H,
        supported_operations: OperationScope,
    ) -> &mut Self {
        self.route_hooks.push(HookRegistration::new(
            Arc::new(hook),
            supported_operations,
            TypeId::of::<H>(),
        ));
        self
    }

    /// Register an effective-model selector. It runs only when Stage-0 resolves
    /// a preset with a `policy` binding, before Strategy 1/2/3 routing.
    pub fn model_selector<H: ModelSelector + 'static>(&mut self, hook: Arc<H>) -> &mut Self {
        self.model_selector_for(hook, OperationScope::Generation)
    }

    /// Register explicit operation support for this stage.
    pub fn model_selector_for<H: ModelSelector + 'static>(
        &mut self,
        hook: Arc<H>,
        supported_operations: OperationScope,
    ) -> &mut Self {
        self.model_selectors.push(HookRegistration::new(
            hook,
            supported_operations,
            TypeId::of::<H>(),
        ));
        self
    }

    /// Register explicit operation support for this stage.
    pub fn execution_hook_for<H: ExecutionHook + 'static>(
        &mut self,
        hook: H,
        supported_operations: OperationScope,
    ) -> &mut Self {
        self.execution_hooks.push(HookRegistration::new(
            Arc::new(hook),
            supported_operations,
            TypeId::of::<H>(),
        ));
        self
    }

    /// Register a `SettlementRecorder` into the always-run list.
    pub fn settlement_recorder<H: SettlementRecorder + 'static>(&mut self, hook: H) -> &mut Self {
        self.settlement_recorder_for(hook, OperationScope::Generation)
    }

    /// Register explicit operation support for this stage.
    pub fn settlement_recorder_for<H: SettlementRecorder + 'static>(
        &mut self,
        hook: H,
        supported_operations: OperationScope,
    ) -> &mut Self {
        self.settlement_recorders.push(HookRegistration::new(
            Arc::new(hook),
            supported_operations,
            TypeId::of::<H>(),
        ));
        self
    }

    /// Register a success-critical finalizer whose errors prevent a successful
    /// response terminal from reaching the caller.
    pub fn required_finalizer<H: RequiredFinalizer + 'static>(&mut self, hook: H) -> &mut Self {
        self.required_finalizer_for(hook, OperationScope::Generation)
    }

    /// Register explicit operation support for this stage.
    pub fn required_finalizer_for<H: RequiredFinalizer + 'static>(
        &mut self,
        hook: H,
        supported_operations: OperationScope,
    ) -> &mut Self {
        self.required_finalizers.push(HookRegistration::new(
            Arc::new(hook),
            supported_operations,
            TypeId::of::<H>(),
        ));
        self
    }

    /// Register a cross-cutting `ObserveHook`.
    pub fn observe_hook<H: ObserveHook + 'static>(&mut self, hook: H) -> &mut Self {
        self.observe_hook_for(hook, OperationScope::Generation)
    }

    /// Register explicit operation support for this stage.
    pub fn observe_hook_for<H: ObserveHook + 'static>(
        &mut self,
        hook: H,
        supported_operations: OperationScope,
    ) -> &mut Self {
        self.observe_hooks.push(HookRegistration::new(
            Arc::new(hook),
            supported_operations,
            TypeId::of::<H>(),
        ));
        self
    }

    /// Whether this builder has anything registered (used by `App` to decide
    /// if the `language_model` protocol is enabled).
    pub fn is_configured(&self) -> bool {
        self.routing_table.is_some() || self.executor.is_some()
    }

    /// Finalise into a [`Pipeline`]. Fails if the routing table or executor is
    /// missing.
    pub fn build(self) -> Result<Pipeline> {
        for operation in [ModelOperation::Generation, ModelOperation::Decisions] {
            if self
                .model_selectors
                .iter()
                .filter(|hook| hook.supports(operation))
                .count()
                > 1
            {
                return Err(BitrouterError::bad_request(
                    "one policy selector must own the complete routing action",
                ));
            }
        }
        for requirement in &self.requirements {
            for operation in [ModelOperation::Generation, ModelOperation::Decisions] {
                if !self.served_operations.contains(operation)
                    || !requirement.operations.contains(operation)
                {
                    continue;
                }
                let installed = match requirement.stage {
                    HookStage::PreResolution => {
                        covers(&self.pre_resolution_hooks, requirement.type_id, operation)
                    }
                    HookStage::PreRequest => {
                        covers(&self.pre_request_hooks, requirement.type_id, operation)
                    }
                    HookStage::Route => covers(&self.route_hooks, requirement.type_id, operation),
                    HookStage::Settlement => {
                        covers(&self.settlement_recorders, requirement.type_id, operation)
                    }
                    HookStage::Finalization => {
                        covers(&self.required_finalizers, requirement.type_id, operation)
                    }
                };
                if !installed {
                    return Err(BitrouterError::internal(format!(
                        "required hook '{}' at {:?} does not cover {operation:?}",
                        requirement.name, requirement.stage
                    )));
                }
            }
        }
        if self.required_finalizers.len() > 1 {
            return Err(BitrouterError::internal(
                "language_model pipeline: at most one required finalizer is supported; compose atomic success-critical work behind one finalizer",
            ));
        }
        let routing_table = self.routing_table.ok_or_else(|| {
            BitrouterError::internal("language_model pipeline: routing_table is required")
        })?;
        let executor = self.executor.ok_or_else(|| {
            BitrouterError::internal("language_model pipeline: executor is required")
        })?;
        let fallback_policy = self
            .fallback_policy
            .unwrap_or_else(|| Arc::new(DefaultFallbackPolicy));

        // Same observer-local clock definition as fallback health: own callback
        // start/end, floor milliseconds. First slot is explicit and stable;
        // subsequent start callbacks are included, subsequent end callbacks not.
        let mut observe_hooks = self.observe_hooks;
        observe_hooks.insert(
            0,
            HookRegistration::new(
                Arc::new(super::provider_technical::HopObserver),
                OperationScope::Both,
                TypeId::of::<super::provider_technical::HopObserver>(),
            ),
        );
        Ok(Pipeline {
            pre_resolution_hooks: self.pre_resolution_hooks,
            router_preparation_hooks: self.router_preparation_hooks,
            pre_request_hooks: self.pre_request_hooks,
            route_hooks: self.route_hooks,
            model_selectors: self.model_selectors,
            decision_model: self.decision_model,
            execution_hooks: self.execution_hooks,
            #[cfg(test)]
            stream_hooks: self.stream_hooks,
            settlement_recorders: self.settlement_recorders,
            required_finalizers: self.required_finalizers,
            observe_hooks,
            routing_table,
            fallback_policy,
            executor,
            #[cfg(feature = "server-tools")]
            server_tool_loop: self.server_tool_loop,
            #[cfg(feature = "server-tools")]
            request_mcp: self.request_mcp,
            keepalive_interval: DEFAULT_KEEPALIVE,
            chat_stream_usage: self.chat_stream_usage,
            fallback_backoff: self.fallback_backoff,
            pending_settlements: {
                let mut tasks = super::tasks::Settlements::default();
                if self.owned_drain {
                    tasks.owned = Some(Arc::new(super::owned_tasks::OwnedTasks::default()));
                }
                tasks
            },
            detached_executions: tokio_util::task::TaskTracker::new(),
            request_checker_runner: self.request_checker_runner,
            served_operations: self.served_operations,
        })
    }
}

fn covers<T: ?Sized>(
    hooks: &[HookRegistration<T>],
    type_id: TypeId,
    operation: ModelOperation,
) -> bool {
    hooks
        .iter()
        .any(|hook| hook.type_id == type_id && hook.supports(operation))
}

impl Default for PipelineBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod fixtures {
    use super::*;

    impl PipelineBuilder {
        /// Override fallback classification for a pipeline fixture.
        pub fn fallback_policy(&mut self, policy: Arc<dyn FallbackPolicy>) -> &mut Self {
            self.fallback_policy = Some(policy);
            self
        }

        /// Register a generation pre-request hook for a pipeline fixture.
        pub fn pre_request_hook<H: PreRequestHook + 'static>(&mut self, hook: H) -> &mut Self {
            self.pre_request_hook_for(hook, OperationScope::Generation)
        }

        /// Register a generation execution hook for a pipeline fixture.
        pub fn execution_hook<H: ExecutionHook + 'static>(&mut self, hook: H) -> &mut Self {
            self.execution_hook_for(hook, OperationScope::Generation)
        }

        /// Inject a stream transformation into a pipeline fixture.
        pub fn stream_hook(&mut self, hook: impl StreamHook + 'static) -> &mut Self {
            self.stream_hooks.push(Arc::new(hook));
            self
        }
    }
}
