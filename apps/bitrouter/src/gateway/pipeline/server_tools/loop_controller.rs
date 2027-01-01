//! [`ServerToolLoop`] — the non-streaming controller. It injects router tools
//! into a working prompt, then drives upstream turns through a caller-supplied
//! [`UpstreamTurn`], executing router-owned tool calls and looping until the
//! model stops calling them or a bound is hit.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;

use super::approval::ApprovalPolicy;
use super::candidate::carry_router_results;
use super::classify::{RouterCall, TurnDisposition, classify_turn, permits_tool_execution};
use super::config::ServerToolLoopConfig;
use super::toolset::{RenderedItem, ToolContext, ToolExecution, ToolsetRegistry, merge_metadata};
use crate::gateway::error::{BitrouterError, Result};
use crate::gateway::pipeline::resumption::drop_used_token;
use crate::gateway::pipeline::types::{ExecutionResult, RoutingTarget};
use bitrouter_ai::types::{
    Content, FinishReason, Message, Prompt, ProviderMetadata, Role, ServerToolCall, ServerToolKind,
    ServerToolStatus, Tool, ToolChoice, ToolResultOutput, Usage, UsageOrigin,
};

/// One upstream turn for a working prompt — the loop's callback into the
/// pipeline's `execute_with_fallback`. A trait (rather than a closure) so the
/// resulting future has a concrete, `Send` type when the pipeline spawns the
/// request.
#[async_trait]
pub trait UpstreamTurn: Send + Sync {
    /// Run one upstream turn for `prompt`, which advertises the router tools
    /// named in `router_tools`. Each fallback candidate receives the copy of
    /// `prompt` that [`ServerToolLoop::prompt_for_candidate`] makes for it.
    async fn run(
        &self,
        prompt: &Prompt,
        router_tools: &BTreeSet<String>,
    ) -> Result<ExecutionResult>;
}

/// Drives the server-side tool loop over a [`ToolsetRegistry`].
pub struct ServerToolLoop {
    registry: ToolsetRegistry,
    config: ServerToolLoopConfig,
    approval: Arc<dyn ApprovalPolicy>,
}

/// Response and provenance from a non-streaming server-tool loop. The pipeline
/// distinguishes a provider terminal from a router-synthetic truncation.
pub(crate) struct ServerToolLoopOutcome {
    pub(crate) result: ExecutionResult,
    pub(crate) provider_terminal_exposed: bool,
}

impl ServerToolLoop {
    /// Build a loop over `registry`, bounded by `config`, gated by `approval`.
    pub fn new(
        registry: ToolsetRegistry,
        config: ServerToolLoopConfig,
        approval: Arc<dyn ApprovalPolicy>,
    ) -> Self {
        Self {
            registry,
            config,
            approval,
        }
    }

    /// The loop's bounds.
    pub fn config(&self) -> &ServerToolLoopConfig {
        &self.config
    }

    /// The MCP server backing the toolset that executes `call`, if any — used
    /// to label a streamed router tool call for `mcp_tool_use` rendering.
    pub(crate) fn server_name_for(&self, call: &RouterCall) -> Option<String> {
        self.registry
            .resolve_call(&call.name, &call.provider_metadata)
            .and_then(|set| set.server_name())
            .map(str::to_string)
    }

    /// Whether the loop executes a call to `name` with `provider_metadata`:
    /// the name was advertised on this request and a toolset owns the call.
    pub(crate) fn owns_call(
        &self,
        owned: &std::collections::BTreeSet<String>,
        name: &str,
        provider_metadata: &ProviderMetadata,
    ) -> bool {
        owned.contains(name)
            && self
                .registry
                .resolve_call(name, provider_metadata)
                .is_some()
    }

    /// How the client sees `call`, when its toolset renders natively.
    pub(crate) fn render_call(
        &self,
        call: &RouterCall,
        ctx: &ToolContext,
    ) -> Option<Vec<RenderedItem>> {
        self.registry
            .resolve_call(&call.name, &call.provider_metadata)
            .and_then(|set| set.render_call(call, ctx))
    }

    /// How the client sees each of `calls`, when there are some and every
    /// one renders natively.
    pub(crate) fn render_calls(
        &self,
        calls: &[RouterCall],
        ctx: &ToolContext,
    ) -> Option<Vec<Vec<RenderedItem>>> {
        if calls.is_empty() {
            return None;
        }
        calls
            .iter()
            .map(|call| self.render_call(call, ctx))
            .collect()
    }

    /// How the client sees the result of a natively rendered `call`.
    pub(crate) fn render_result(
        &self,
        call: &RouterCall,
        execution: &ToolExecution,
        ctx: &ToolContext,
    ) -> Vec<RenderedItem> {
        self.registry
            .resolve_call(&call.name, &call.provider_metadata)
            .map(|set| set.render_result(call, execution, ctx))
            .unwrap_or_default()
    }

    /// The prompt one fallback candidate of a turn receives, or `None` when
    /// `target` cannot serve it. The toolsets adapt a copy of `prompt` to
    /// `target` first (see [`super::toolset::RouterToolset::adapt_for_target`]),
    /// which may restore router calls from replayed items. Then the results of
    /// the router calls are carried in the form `target` can send (see
    /// [`carry_router_results`](super::candidate::carry_router_results)): the
    /// calls to the tools named in `router_tools`, which the prompt
    /// advertises, and to the tools whose calls the toolsets restore (see
    /// [`super::toolset::RouterToolset::replayed_tools`]).
    pub(crate) fn prompt_for_candidate(
        &self,
        prompt: &Prompt,
        router_tools: &BTreeSet<String>,
        target: &RoutingTarget,
        ctx: &ToolContext,
    ) -> Result<Option<Prompt>> {
        let mut adapted = prompt.clone();
        if !self.registry.adapt_for_target(&mut adapted, target, ctx)? {
            return Ok(None);
        }
        let replayed = self.registry.replayed_tools(ctx);
        carry_router_results(
            &mut adapted,
            |name| router_tools.contains(name) || replayed.contains(&name),
            &target.api_protocol,
        );
        Ok(Some(adapted))
    }

    /// The wall-clock budget, measured from the start of the request, under
    /// which a round of `calls` may start when the request's earlier rounds
    /// had `budget`. Each call's toolset may set its own budget, and the
    /// largest that any round so far has used applies, so a sandbox round's
    /// budget still covers a later round of other tools. A request starts
    /// with the loop's budget.
    pub(crate) fn round_budget(&self, calls: &[RouterCall], budget: Duration) -> Duration {
        calls
            .iter()
            .filter_map(|call| {
                self.registry
                    .resolve_call(&call.name, &call.provider_metadata)
            })
            .filter_map(|set| set.limits().total_budget)
            .fold(budget, Duration::max)
    }

    /// Clone `base`, advertise the registry's router tools on it (failing on a
    /// name collision with a caller tool), and return the working prompt plus
    /// the set of router-owned tool names.
    ///
    /// A caller may *declare* a router tool as a provider-defined tool (e.g. an
    /// `{type: "<provider>:<tool>"}` server-tool entry). Such declarations are
    /// dropped from the working prompt for any tool the registry is actually
    /// advertising this request: the toolset re-advertises that tool as an
    /// executable function tool, and the raw provider-defined form must not reach
    /// the upstream — it has no portable wire form and a same-protocol upstream
    /// would reject an unknown server tool. Dropping them also avoids a spurious
    /// self-collision below.
    ///
    /// The strip predicate is membership in the advertised set (`owned`), matched
    /// by the declaration's tail name: a toolset may own a declaration under a
    /// namespaced name (e.g. `bitrouter:fusion`) while advertising the bare
    /// executable (`fusion`), and the namespaced declaration must still be
    /// stripped. Crucially, a provider-defined tool the registry *could* own but
    /// is **not** advertising this request (e.g. a caller's native `web_search`
    /// when `bitrouter:web_search` was not declared) is left untouched, so the
    /// caller never silently loses a genuine provider tool.
    pub(crate) async fn inject(
        &self,
        base: &Prompt,
        ctx: &ToolContext,
    ) -> Result<(Prompt, BTreeSet<String>)> {
        // A no-tool request must not acquire executable capabilities from the
        // server configuration. Both streaming and non-streaming paths use this
        // ownership set, so even an unexpected upstream call is handed back
        // without invoking a tool or listing a remote toolset.
        if base.tool_choice == Some(ToolChoice::None) {
            return Ok((base.clone(), Default::default()));
        }
        let (injected, owned) = self.registry.list_all(ctx).await?;
        let mut working = base.clone();
        working.tools.retain(|t| {
            !(matches!(t, Tool::ProviderDefined { .. }) && owned.contains(tool_tail(t.name())))
        });
        for tool in &injected {
            if working.tools.iter().any(|t| t.name() == tool.name()) {
                return Err(BitrouterError::bad_request(format!(
                    "router tool name collides with a caller tool: {}",
                    tool.name()
                )));
            }
        }
        working.tools.extend(injected);
        Ok((working, owned))
    }

    /// Execute router tools across bounded upstream turns, accumulating usage
    /// and identifying whether the final result is a provider terminal.
    ///
    /// Only the last upstream turn reaches the client, except that a round in
    /// which every call renders natively is kept and prepended in order, with
    /// its calls rendered (see [`Self::rendered_round`]). A turn that mixes
    /// client calls with router calls that all render natively runs those
    /// first and is the last turn, rendered the same way. A truncated
    /// response drops the calls that did not run, and a turn whose finish
    /// forbids running tools (such as `length`) returns without the router's
    /// calls. The toolsets' response
    /// metadata is merged into the result, per provider namespace.
    pub(crate) async fn run_with_provenance(
        &self,
        base: &Prompt,
        ctx: &ToolContext,
        upstream: &dyn UpstreamTurn,
    ) -> Result<ServerToolLoopOutcome> {
        let mut outcome = self.run_rounds(base, ctx, upstream).await?;
        let metadata = self.response_metadata(ctx).await;
        if !metadata.is_empty() {
            let generation = outcome.result.result.generation_mut().ok_or_else(|| {
                BitrouterError::internal("server tool loop requires a generation result")
            })?;
            merge_metadata(&mut generation.provider_metadata, metadata);
        }
        Ok(outcome)
    }

    /// The rounds of [`Self::run_with_provenance`].
    async fn run_rounds(
        &self,
        base: &Prompt,
        ctx: &ToolContext,
        upstream: &dyn UpstreamTurn,
    ) -> Result<ServerToolLoopOutcome> {
        let (mut working, owned) = self.inject(base, ctx).await?;

        let mut total = Usage::default();
        let mut had_usage = false;
        let start = Instant::now();
        let mut budget = self.config.total_budget;
        let mut consecutive_errors = 0u32;
        let mut rounds = 0u32;
        let mut server_calls: Vec<ServerToolCall> = Vec::new();
        let mut kept: Vec<Content> = Vec::new();

        loop {
            let mut result = upstream.run(&working, &owned).await?;
            let generation = result.result.generation_mut().ok_or_else(|| {
                BitrouterError::internal("server tool loop requires a generation result")
            })?;
            if let Some(usage) = &generation.usage {
                add_usage(&mut total, usage);
                had_usage = true;
            }

            // A partial call can have valid JSON and an owned name. Keep its
            // provider response and usage, but never turn it into a side
            // effect: the turn returns without the router's calls, which the
            // client never declared, as a stream does.
            let disposition = if permits_tool_execution(generation.finish_reason.as_ref()) {
                classify_turn(&generation.content, |name, metadata| {
                    self.owns_call(&owned, name, metadata)
                })
            } else {
                drop_router_calls(&mut generation.content, |name, metadata| {
                    self.owns_call(&owned, name, metadata)
                });
                TurnDisposition::HandBack(Vec::new())
            };
            // A mixed turn runs its router calls first when they all render
            // natively, then returns with the client's calls; other mixed
            // turns return whole.
            let (calls, renderings, hands_back) = match disposition {
                TurnDisposition::HandBack(calls) => match self.render_calls(&calls, ctx) {
                    Some(renderings) => (calls, Some(renderings), true),
                    None => (Vec::new(), None, true),
                },
                TurnDisposition::Done => (Vec::new(), None, true),
                TurnDisposition::Execute(calls) => {
                    let renderings = self.render_calls(&calls, ctx);
                    (calls, renderings, false)
                }
            };
            if calls.is_empty() {
                if had_usage {
                    generation.usage = Some(total);
                }
                record_provider_calls(&mut server_calls, &generation.content);
                prepend(&mut generation.content, &mut kept);
                result.server_tool_calls = std::mem::take(&mut server_calls);
                return Ok(ServerToolLoopOutcome {
                    result,
                    provider_terminal_exposed: true,
                });
            }
            budget = self.round_budget(&calls, budget);
            if rounds >= self.config.max_iterations || start.elapsed() >= budget {
                // Nothing of this turn runs, so none of its calls reaches the
                // client without a result, as in a stream.
                drop_pending_calls(&mut generation.content);
                prepend(&mut generation.content, &mut kept);
                result.server_tool_calls = std::mem::take(&mut server_calls);
                return Ok(ServerToolLoopOutcome {
                    result: truncate(result, total, had_usage, "max_tool_iterations")?,
                    provider_terminal_exposed: false,
                });
            }
            record_provider_calls(&mut server_calls, &generation.content);
            let executions = self.execute_round(&calls, ctx).await;
            let had_error = executions.iter().any(|(_, error)| *error);
            record_router_calls(&mut server_calls, &calls, had_error);
            let round_kept = renderings.is_some();
            if let Some(renderings) = renderings {
                let round =
                    self.rendered_round(&generation.content, &calls, renderings, &executions, ctx);
                if hands_back {
                    // The client's calls stay in place among the rendered
                    // ones; the client answers them.
                    generation.content = round;
                    if had_usage {
                        generation.usage = Some(total);
                    }
                    prepend(&mut generation.content, &mut kept);
                    result.server_tool_calls = std::mem::take(&mut server_calls);
                    return Ok(ServerToolLoopOutcome {
                        result,
                        provider_terminal_exposed: true,
                    });
                }
                kept.extend(round);
            }
            let tool_results = calls
                .iter()
                .zip(executions)
                .map(|(call, (execution, _))| Content::ToolResult {
                    call_id: call.id.clone(),
                    tool_name: Some(call.name.clone()),
                    output: execution.output,
                    dynamic: false,
                    provider_metadata: execution.provider_metadata,
                })
                .collect();
            consecutive_errors = if had_error { consecutive_errors + 1 } else { 0 };
            append_turn(&mut working, generation.content.clone(), tool_results);
            relax_tool_choice(&mut working, &owned);
            rounds += 1;
            if consecutive_errors >= self.config.max_consecutive_errors {
                // A kept round already shows this turn; otherwise its text
                // follows without the calls, whose results stay out.
                if round_kept {
                    generation.content.clear();
                } else {
                    drop_pending_calls(&mut generation.content);
                }
                prepend(&mut generation.content, &mut kept);
                result.server_tool_calls = std::mem::take(&mut server_calls);
                return Ok(ServerToolLoopOutcome {
                    result: truncate(result, total, had_usage, "tool_errors")?,
                    provider_terminal_exposed: false,
                });
            }
        }
    }

    /// A round's content as the client sees it, as a stream shows it: each
    /// executed call replaced by its rendered calls, then every rendered
    /// result in call order. Other content, such as the client's calls of a
    /// mixed turn, keeps its place.
    fn rendered_round(
        &self,
        content: &[Content],
        calls: &[RouterCall],
        renderings: Vec<Vec<RenderedItem>>,
        executions: &[(ToolExecution, bool)],
        ctx: &ToolContext,
    ) -> Vec<Content> {
        let mut rendered: HashMap<&str, Vec<Content>> = HashMap::new();
        let mut results = Vec::new();
        for ((call, rendering), (execution, _)) in calls.iter().zip(renderings).zip(executions) {
            let items = rendering
                .into_iter()
                .map(RenderedItem::into_content)
                .collect();
            rendered.insert(call.id.as_str(), items);
            results.extend(
                self.render_result(call, execution, ctx)
                    .into_iter()
                    .map(RenderedItem::into_content),
            );
        }
        let mut round = Vec::with_capacity(content.len() + results.len());
        for block in content {
            match block {
                Content::ToolCall { id, .. } if rendered.contains_key(id.as_str()) => {
                    round.extend(rendered.remove(id.as_str()).unwrap_or_default());
                }
                other => round.push(other.clone()),
            }
        }
        round.extend(results);
        round
    }

    /// Response-level provider metadata every toolset adds to the client
    /// response, such as a container its calls ran in.
    pub(crate) async fn response_metadata(&self, ctx: &ToolContext) -> ProviderMetadata {
        self.registry.response_metadata(ctx).await
    }

    /// Execute one router-owned call: the approval gate, then the owning
    /// toolset under its timeout. Returns the result and whether it errored.
    /// Shared by the non-streaming loop and the stream stitcher.
    pub(crate) async fn call_one(
        &self,
        call: &RouterCall,
        ctx: &ToolContext,
    ) -> (ToolExecution, bool) {
        let Some(set) = self
            .registry
            .resolve_call(&call.name, &call.provider_metadata)
        else {
            return (
                ToolExecution::plain(ToolResultOutput::ErrorText {
                    value: format!("no toolset owns '{}'", call.name),
                }),
                true,
            );
        };
        if !self.approval.allow(call, ctx.caller()).await {
            return (
                set.failed(
                    call,
                    ToolResultOutput::ExecutionDenied {
                        reason: Some("denied by approval policy".to_string()),
                    },
                ),
                false,
            );
        }
        let timeout = set
            .limits()
            .tool_timeout
            .unwrap_or(self.config.tool_timeout);
        match tokio::time::timeout(timeout, set.execute(call, ctx)).await {
            Ok(Ok(execution)) => (execution, false),
            Ok(Err(err)) => (
                set.failed(
                    call,
                    ToolResultOutput::ErrorText {
                        value: err.to_string(),
                    },
                ),
                true,
            ),
            Err(_) => (
                set.failed(
                    call,
                    ToolResultOutput::ErrorText {
                        value: format!("tool '{}' timed out", call.name),
                    },
                ),
                true,
            ),
        }
    }

    /// Execute a turn's calls, returning their results in call order. Calls
    /// run concurrently, except that an exclusive call runs alone: after every
    /// earlier call has finished and before any later one starts.
    pub(crate) async fn execute_round(
        &self,
        calls: &[RouterCall],
        ctx: &ToolContext,
    ) -> Vec<(ToolExecution, bool)> {
        let mut results = Vec::with_capacity(calls.len());
        let mut batch: Vec<&RouterCall> = Vec::new();
        for call in calls {
            let exclusive = self
                .registry
                .resolve_call(&call.name, &call.provider_metadata)
                .is_some_and(|set| set.exclusive(call));
            if exclusive {
                results.extend(
                    futures::future::join_all(batch.drain(..).map(|call| self.call_one(call, ctx)))
                        .await,
                );
                results.push(self.call_one(call, ctx).await);
            } else {
                batch.push(call);
            }
        }
        results.extend(
            futures::future::join_all(batch.into_iter().map(|call| self.call_one(call, ctx))).await,
        );
        results
    }
}

/// Drop the calls of a turn that the loop stopped before they ran: a
/// truncated response holds no call without its result.
fn drop_pending_calls(content: &mut Vec<Content>) {
    content.retain(|block| {
        !matches!(
            block,
            Content::ToolCall {
                provider_executed: false,
                ..
            }
        )
    });
}

/// Drop the calls of a turn that cannot run that the router owns, as `owns`
/// decides: the client never declared them. Its own calls and the turn's
/// other content stay.
fn drop_router_calls(content: &mut Vec<Content>, owns: impl Fn(&str, &ProviderMetadata) -> bool) {
    content.retain(|block| match block {
        Content::ToolCall {
            name,
            provider_executed: false,
            provider_metadata,
            ..
        } => !owns(name, provider_metadata),
        _ => true,
    });
}

/// Record a round of router `calls`.
fn record_router_calls(out: &mut Vec<ServerToolCall>, calls: &[RouterCall], had_error: bool) {
    // v1: status uses the turn's aggregate error flag, not per-call.
    // Denied calls and a single failing call among siblings are both
    // surfaced as Error/Ok at turn granularity; per-call status
    // (including ServerToolStatus::Denied) is a later refinement.
    out.extend(calls.iter().map(|call| ServerToolCall {
        name: call.name.clone(),
        kind: ServerToolKind::Router,
        call_id: Some(call.id.clone()),
        status: if had_error {
            ServerToolStatus::Error
        } else {
            ServerToolStatus::Ok
        },
        result_count: 0,
    }));
}

/// After a round of router calls, a forced choice that round met becomes
/// `auto`, so the model can answer: `required`, or the name of a tool in
/// `owned`. A choice of one of the client's tools stays.
pub(super) fn relax_tool_choice(prompt: &mut Prompt, owned: &std::collections::BTreeSet<String>) {
    let met = match &prompt.tool_choice {
        Some(ToolChoice::Required) => true,
        Some(ToolChoice::Tool { name }) => owned.contains(name),
        _ => false,
    };
    if met {
        prompt.tool_choice = Some(ToolChoice::Auto);
    }
}

/// Put the kept earlier rounds before `content`.
fn prepend(content: &mut Vec<Content>, kept: &mut Vec<Content>) {
    if !kept.is_empty() {
        let mut all = std::mem::take(kept);
        all.append(content);
        *content = all;
    }
}

/// The bare tail of a (possibly namespaced) tool name: the final `:`/`.`
/// segment. Matches a `bitrouter:fusion` declaration against the advertised
/// bare `fusion`, while leaving an unrelated provider tail (e.g.
/// `web_search_20250305`) distinct from `web_search`.
pub(super) fn tool_tail(name: &str) -> &str {
    name.rsplit([':', '.']).next().unwrap_or(name)
}

/// Append the model's tool-call turn and the tool-result turn to the working
/// prompt so the next upstream call sees the results.
fn append_turn(working: &mut Prompt, assistant_content: Vec<Content>, tool_results: Vec<Content>) {
    working.messages.push(Message {
        prefix: None,
        role: Role::Assistant,
        content: assistant_content,
    });
    working.messages.push(Message {
        prefix: None,
        role: Role::Tool,
        content: tool_results,
    });
    drop_used_token(working);
}

/// Combine independent writes. Legacy counts use the default five-minute class.
pub(crate) fn add_cache_writes(total: &mut Usage, add: &Usage) {
    use bitrouter_ai::types::CacheCreation;
    if total.cache_creation.is_some() || add.cache_creation.is_some() {
        let partition = |usage: &Usage| {
            usage.cache_creation.unwrap_or(CacheCreation {
                ephemeral_5m_input_tokens: usage.cache_write_tokens,
                ephemeral_1h_input_tokens: 0,
            })
        };
        let left = partition(total);
        let right = partition(add);
        total.cache_creation = Some(CacheCreation {
            ephemeral_5m_input_tokens: left
                .ephemeral_5m_input_tokens
                .saturating_add(right.ephemeral_5m_input_tokens),
            ephemeral_1h_input_tokens: left
                .ephemeral_1h_input_tokens
                .saturating_add(right.ephemeral_1h_input_tokens),
        });
    }
    total.cache_write_tokens = total
        .cache_write_tokens
        .saturating_add(add.cache_write_tokens);
}

/// Sum the per-iteration usage into the running total.
pub(crate) fn add_usage(total: &mut Usage, add: &Usage) {
    let total_was_empty = total.prompt_tokens == 0
        && total.completion_tokens == 0
        && total.reasoning_tokens == 0
        && total.cache_read_tokens == 0
        && total.cache_write_tokens == 0
        && total.web_search_count == 0
        && total.origin == UsageOrigin::Unknown
        && total.raw.is_none();
    total.prompt_tokens = total.prompt_tokens.saturating_add(add.prompt_tokens);
    total.completion_tokens = total
        .completion_tokens
        .saturating_add(add.completion_tokens);
    total.reasoning_tokens = total.reasoning_tokens.saturating_add(add.reasoning_tokens);
    total.cache_read_tokens = total
        .cache_read_tokens
        .saturating_add(add.cache_read_tokens);
    add_cache_writes(total, add);
    total.web_search_count = total.web_search_count.saturating_add(add.web_search_count);
    total.origin = if total_was_empty {
        add.origin
    } else {
        combined_usage_origin(total.origin, add.origin)
    };
    if total_was_empty {
        total.raw = add.raw.clone();
    } else if let Some(raw) = add.raw.as_deref() {
        let mut fragments = match total.raw.take() {
            Some(existing) => existing
                .get("provider_usage_fragments")
                .and_then(serde_json::Value::as_array)
                .cloned()
                .unwrap_or_else(|| vec![*existing]),
            None => Vec::new(),
        };
        fragments.push(raw.clone());
        total.raw = Some(Box::new(serde_json::json!({
            "provider_usage_fragments": fragments
        })));
    }
}

fn combined_usage_origin(left: UsageOrigin, right: UsageOrigin) -> UsageOrigin {
    match (left, right) {
        (UsageOrigin::Unknown, _) | (_, UsageOrigin::Unknown) => UsageOrigin::Unknown,
        (UsageOrigin::Estimated, _) | (_, UsageOrigin::Estimated) => UsageOrigin::Estimated,
        (UsageOrigin::ProviderReported, UsageOrigin::ProviderReported) => {
            UsageOrigin::ProviderReported
        }
        (UsageOrigin::AuthoritativeReceipt, UsageOrigin::AuthoritativeReceipt) => {
            UsageOrigin::AuthoritativeReceipt
        }
        _ => UsageOrigin::Unknown,
    }
}

/// Record provider-executed tool calls found in a turn's content.
fn record_provider_calls(out: &mut Vec<ServerToolCall>, content: &[Content]) {
    for c in content {
        if let Content::ToolCall {
            name,
            id,
            provider_executed: true,
            ..
        } = c
        {
            out.push(ServerToolCall {
                name: name.clone(),
                kind: ServerToolKind::Provider,
                call_id: Some(id.clone()),
                status: ServerToolStatus::Ok,
                // result_count is populated in a later stage; provider result
                // extraction is not wired here yet.
                result_count: 0,
            });
        }
    }
}

/// Finish a bounded loop: replace usage with the accumulated total and set a
/// truncation finish reason.
fn truncate(
    mut result: ExecutionResult,
    total: Usage,
    had_usage: bool,
    reason: &str,
) -> Result<ExecutionResult> {
    let generation = result.result.generation_mut().ok_or_else(|| {
        BitrouterError::internal("server tool truncation requires a generation result")
    })?;
    if had_usage {
        generation.usage = Some(total);
    }
    generation.finish_reason = Some(FinishReason::Other(reason.to_string()));
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::caller::CallerContext;
    use crate::gateway::pipeline::server_tools::approval::AllowAll;
    use crate::gateway::pipeline::server_tools::toolset::RouterToolset;
    use bitrouter_ai::types::{GenerateResult, Tool};
    use std::collections::VecDeque;
    use std::sync::Mutex;

    #[test]
    fn aggregated_cache_write_ttls_keep_legacy_writes_in_the_default_class() {
        use bitrouter_ai::types::CacheCreation;
        let legacy = Usage {
            prompt_tokens: 4,
            cache_write_tokens: 4,
            ..Default::default()
        };
        let mixed = Usage {
            prompt_tokens: 248,
            cache_write_tokens: 248,
            cache_creation: Some(CacheCreation {
                ephemeral_5m_input_tokens: 148,
                ephemeral_1h_input_tokens: 100,
            }),
            ..Default::default()
        };
        for (first, second) in [(&legacy, &mixed), (&mixed, &legacy)] {
            let mut total = Usage::default();
            add_usage(&mut total, first);
            add_usage(&mut total, second);
            assert_eq!(total.cache_write_tokens, 252);
            assert_eq!(
                total.cache_creation,
                Some(CacheCreation {
                    ephemeral_5m_input_tokens: 152,
                    ephemeral_1h_input_tokens: 100,
                })
            );
            assert!(total.normalized_buckets().is_ok());
        }
    }

    #[test]
    fn aggregated_usage_retains_provenance_and_every_raw_fragment() {
        let first_raw = serde_json::json!({"input_tokens": 10, "output_tokens": 2});
        let second_raw = serde_json::json!({"input_tokens": 20, "output_tokens": 3});
        let mut total = Usage::default();

        add_usage(
            &mut total,
            &Usage {
                prompt_tokens: 10,
                completion_tokens: 2,
                web_search_count: 1,
                origin: bitrouter_ai::types::UsageOrigin::ProviderReported,
                raw: Some(Box::new(first_raw.clone())),
                ..Default::default()
            },
        );
        add_usage(
            &mut total,
            &Usage {
                prompt_tokens: 20,
                completion_tokens: 3,
                cache_read_tokens: 5,
                web_search_count: 2,
                origin: bitrouter_ai::types::UsageOrigin::ProviderReported,
                raw: Some(Box::new(second_raw.clone())),
                ..Default::default()
            },
        );

        assert_eq!(total.prompt_tokens, 30);
        assert_eq!(total.completion_tokens, 5);
        assert_eq!(total.cache_read_tokens, 5);
        assert_eq!(total.web_search_count, 3);
        assert_eq!(
            total.origin,
            bitrouter_ai::types::UsageOrigin::ProviderReported
        );
        assert_eq!(
            total.raw.as_deref(),
            Some(&serde_json::json!({"provider_usage_fragments": [first_raw, second_raw]}))
        );
    }

    #[test]
    fn estimated_fragment_conservatively_marks_aggregate_estimated() {
        let mut total = Usage::default();
        add_usage(
            &mut total,
            &Usage {
                prompt_tokens: 1,
                origin: bitrouter_ai::types::UsageOrigin::ProviderReported,
                raw: Some(Box::new(serde_json::json!({"input_tokens": 1}))),
                ..Default::default()
            },
        );
        add_usage(
            &mut total,
            &Usage {
                completion_tokens: 1,
                origin: bitrouter_ai::types::UsageOrigin::Estimated,
                ..Default::default()
            },
        );

        assert_eq!(total.origin, bitrouter_ai::types::UsageOrigin::Estimated);
    }

    struct MockToolset {
        names: Vec<String>,
        fail: bool,
    }

    #[async_trait]
    impl RouterToolset for MockToolset {
        async fn list_tools(&self, _ctx: &ToolContext) -> Result<Vec<Tool>> {
            Ok(self
                .names
                .iter()
                .map(|n| Tool::Function {
                    name: n.clone(),
                    description: None,
                    parameters: serde_json::json!({ "type": "object" }),
                    strict: None,
                    provider_metadata: ProviderMetadata::new(),
                })
                .collect())
        }
        async fn call_tool(
            &self,
            name: &str,
            _arguments: &str,
            _ctx: &ToolContext,
        ) -> Result<ToolResultOutput> {
            if self.fail {
                Err(BitrouterError::Internal(format!("{name} boom")))
            } else {
                Ok(ToolResultOutput::Text {
                    value: format!("ran {name}"),
                })
            }
        }
        fn owns(&self, name: &str) -> bool {
            self.names.iter().any(|n| n == name)
        }
    }

    /// Replays canned upstream results, recording each working prompt it saw.
    struct ScriptedUpstream {
        responses: Mutex<VecDeque<ExecutionResult>>,
        seen: Mutex<Vec<Prompt>>,
    }

    impl ScriptedUpstream {
        fn new(responses: Vec<ExecutionResult>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                seen: Mutex::new(Vec::new()),
            }
        }
        fn seen(&self) -> Vec<Prompt> {
            self.seen.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl UpstreamTurn for ScriptedUpstream {
        async fn run(&self, prompt: &Prompt, _: &BTreeSet<String>) -> Result<ExecutionResult> {
            self.seen.lock().unwrap().push(prompt.clone());
            Ok(self.responses.lock().unwrap().pop_front().unwrap())
        }
    }

    fn loop_with(names: &[&str], fail: bool, config: ServerToolLoopConfig) -> ServerToolLoop {
        let toolset = Arc::new(MockToolset {
            names: names.iter().map(|s| s.to_string()).collect(),
            fail,
        });
        ServerToolLoop::new(
            ToolsetRegistry::new(vec![toolset]),
            config,
            Arc::new(AllowAll),
        )
    }

    fn tool_ctx() -> ToolContext {
        ToolContext::new(CallerContext::local(), Default::default())
    }

    fn base_prompt() -> Prompt {
        Prompt {
            model: "m".to_string(),
            system: None,
            system_provider_metadata: ProviderMetadata::new(),
            messages: vec![Message::text(Role::User, "hi")],
            tools: Vec::new(),
            params: Default::default(),
            response_format: None,
            tool_choice: None,
            stream: false,
        }
    }

    fn exec(content: Vec<Content>) -> ExecutionResult {
        ExecutionResult {
            provider_id: "p".to_string(),
            model_id: "m".to_string(),
            account_label: None,
            result: (GenerateResult {
                content,
                usage: Some(Usage {
                    prompt_tokens: 1,
                    completion_tokens: 1,
                    reasoning_tokens: 0,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    web_search_count: 0,
                    ..Default::default()
                }),
                finish_reason: Some(FinishReason::Stop),
                response_id: None,
                stop_details: None,
                provider_metadata: ProviderMetadata::new(),
            })
            .into(),
            request_duration_ms: 0,
            upstream_duration_ms: None,
            server_tool_calls: Vec::new(),
        }
    }

    fn tool_call(name: &str) -> Content {
        Content::ToolCall {
            id: format!("{name}-1"),
            name: name.to_string(),
            arguments: "{}".to_string(),
            provider_executed: false,
            dynamic: false,
            provider_metadata: ProviderMetadata::new(),
        }
    }

    fn text(s: &str) -> Content {
        Content::Text {
            text: s.to_string(),
            provider_metadata: ProviderMetadata::new(),
        }
    }

    #[tokio::test]
    async fn no_tool_choice_does_not_inject_or_execute_server_tools() -> Result<()> {
        let loop_ = loop_with(&["search"], false, ServerToolLoopConfig::default());
        let mut base = base_prompt();
        base.tool_choice = Some(ToolChoice::None);
        let upstream = ScriptedUpstream::new(vec![exec(vec![tool_call("search")])]);
        let outcome = loop_
            .run_with_provenance(&base, &tool_ctx(), &upstream)
            .await?;
        assert!(outcome.provider_terminal_exposed);
        let result = outcome.result;
        let seen = upstream.seen();
        assert_eq!(seen.len(), 1);
        assert!(seen.iter().all(|prompt| prompt.tools.is_empty()));
        assert!(result.server_tool_calls.is_empty());
        assert!(matches!(
            result
                .result
                .generation()
                .ok_or_else(|| crate::gateway::error::BitrouterError::internal(
                    "expected generation fixture"
                ))?
                .content
                .first(),
            Some(Content::ToolCall { .. })
        ));
        Ok(())
    }

    #[tokio::test]
    async fn inject_replaces_caller_provider_defined_with_function() {
        // A caller declared `search` as a provider-defined (server) tool; the
        // registry owns `search`, so inject drops the raw declaration and
        // advertises the executable function form in its place.
        let loop_ = loop_with(&["search"], false, ServerToolLoopConfig::default());
        let mut base = base_prompt();
        base.tools.push(Tool::ProviderDefined {
            id: "demo.search".to_string(),
            name: "search".to_string(),
            args: serde_json::json!({ "engine": "x" }),
            provider_metadata: ProviderMetadata::new(),
        });
        let (working, owned) = loop_.inject(&base, &tool_ctx()).await.unwrap();
        assert!(owned.contains("search"));
        let search: Vec<&Tool> = working
            .tools
            .iter()
            .filter(|t| t.name() == "search")
            .collect();
        assert_eq!(search.len(), 1, "exactly one `search` tool remains");
        assert!(
            matches!(search[0], Tool::Function { .. }),
            "the remaining `search` is the executable function form"
        );
    }

    #[tokio::test]
    async fn inject_strips_namespaced_declaration_owned_under_a_bare_name() {
        // A toolset that owns by tail-match (like the Fusion toolset) advertises
        // the bare `fusion` but also owns the namespaced `bitrouter:fusion`. The
        // namespaced provider-defined declaration must be stripped so it never
        // reaches the upstream as an unknown server tool.
        struct TailToolset;
        #[async_trait]
        impl RouterToolset for TailToolset {
            async fn list_tools(&self, _c: &ToolContext) -> Result<Vec<Tool>> {
                Ok(vec![Tool::Function {
                    name: "fusion".to_string(),
                    description: None,
                    parameters: serde_json::json!({ "type": "object" }),
                    strict: None,
                    provider_metadata: ProviderMetadata::new(),
                }])
            }
            async fn call_tool(
                &self,
                _n: &str,
                _a: &str,
                _c: &ToolContext,
            ) -> Result<ToolResultOutput> {
                Ok(ToolResultOutput::Text {
                    value: "x".to_string(),
                })
            }
            fn owns(&self, name: &str) -> bool {
                name.rsplit([':', '.']).next().unwrap_or(name) == "fusion"
            }
        }

        let loop_ = ServerToolLoop::new(
            ToolsetRegistry::new(vec![Arc::new(TailToolset)]),
            ServerToolLoopConfig::default(),
            Arc::new(AllowAll),
        );
        let mut base = base_prompt();
        base.tools.push(Tool::ProviderDefined {
            id: "bitrouter.fusion".to_string(),
            name: "bitrouter:fusion".to_string(),
            args: serde_json::json!({}),
            provider_metadata: ProviderMetadata::new(),
        });
        let (working, _owned) = loop_.inject(&base, &tool_ctx()).await.unwrap();
        // Only the advertised bare `fusion` function remains.
        assert_eq!(working.tools.len(), 1);
        assert!(
            matches!(&working.tools[0], Tool::Function { name, .. } if name == "fusion"),
            "namespaced declaration stripped; executable function advertised"
        );
    }

    #[tokio::test]
    async fn inject_keeps_caller_provider_tool_the_registry_is_not_advertising() {
        // A toolset that *owns* `search` by tail-match but advertises nothing
        // this request (e.g. a declaration-gated tool like web_search with no
        // declaration). A caller's genuine provider-defined `search` must NOT be
        // stripped — otherwise the caller silently loses a real provider tool.
        struct SilentOwner;
        #[async_trait]
        impl RouterToolset for SilentOwner {
            async fn list_tools(&self, _c: &ToolContext) -> Result<Vec<Tool>> {
                Ok(Vec::new())
            }
            async fn call_tool(
                &self,
                _n: &str,
                _a: &str,
                _c: &ToolContext,
            ) -> Result<ToolResultOutput> {
                Ok(ToolResultOutput::Text {
                    value: "x".to_string(),
                })
            }
            fn owns(&self, name: &str) -> bool {
                name.rsplit([':', '.']).next().unwrap_or(name) == "search"
            }
        }

        let loop_ = ServerToolLoop::new(
            ToolsetRegistry::new(vec![Arc::new(SilentOwner)]),
            ServerToolLoopConfig::default(),
            Arc::new(AllowAll),
        );
        let mut base = base_prompt();
        base.tools.push(Tool::ProviderDefined {
            id: "demo.search".to_string(),
            name: "search".to_string(),
            args: serde_json::json!({}),
            provider_metadata: ProviderMetadata::new(),
        });
        let (working, owned) = loop_.inject(&base, &tool_ctx()).await.unwrap();
        assert!(owned.is_empty(), "nothing advertised this request");
        assert_eq!(
            working.tools.len(),
            1,
            "caller's provider tool is preserved"
        );
        assert!(
            matches!(&working.tools[0], Tool::ProviderDefined { name, .. } if name == "search")
        );
    }

    #[tokio::test]
    async fn inject_refuses_a_caller_function_named_like_a_router_tool() {
        // A caller function cannot share a name with an advertised router
        // tool: the request is malformed, so it is refused with 400.
        let loop_ = loop_with(&["search"], false, ServerToolLoopConfig::default());
        let mut base = base_prompt();
        base.tools.push(Tool::Function {
            name: "search".to_string(),
            description: None,
            parameters: serde_json::json!({ "type": "object" }),
            strict: None,
            provider_metadata: ProviderMetadata::new(),
        });
        let error = loop_.inject(&base, &tool_ctx()).await.err();
        assert!(
            matches!(&error, Some(BitrouterError::BadRequest { message }) if message.contains("search")),
            "{error:?}"
        );
        assert_eq!(error.map(|error| error.status()), Some(400));
    }

    #[tokio::test]
    async fn a_resumption_token_reaches_only_the_first_turn() -> Result<()> {
        let loop_ = loop_with(&["search"], false, ServerToolLoopConfig::default());
        let upstream = ScriptedUpstream::new(vec![
            exec(vec![tool_call("search")]),
            exec(vec![text("the answer")]),
        ]);
        let mut base = base_prompt();
        base.params.extra_protocol = Some(bitrouter_ai::types::ApiProtocol::Messages);
        base.params.extra.insert(
            "resumption".into(),
            serde_json::json!({"type":"enabled","token":"opaque"}),
        );
        loop_
            .run_with_provenance(&base, &tool_ctx(), &upstream)
            .await?;
        let sent: Vec<_> = upstream
            .seen()
            .iter()
            .map(|prompt| prompt.params.extra["resumption"].clone())
            .collect();
        assert_eq!(
            sent,
            [
                serde_json::json!({"type":"enabled","token":"opaque"}),
                serde_json::json!({"type":"enabled"}),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn executes_router_call_then_returns_text()
    -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let loop_ = loop_with(&["search"], false, ServerToolLoopConfig::default());
        let upstream = ScriptedUpstream::new(vec![
            exec(vec![tool_call("search")]),
            exec(vec![text("the answer")]),
        ]);
        let outcome = loop_
            .run_with_provenance(&base_prompt(), &tool_ctx(), &upstream)
            .await?;
        assert!(outcome.provider_terminal_exposed);
        let result = outcome.result;
        let seen = upstream.seen();
        assert_eq!(seen.len(), 2);
        // The injected router tool is on the outbound prompt...
        assert!(seen[0].tools.iter().any(|t| t.name() == "search"));
        // ...and the tool-result turn is present on the second call.
        assert!(
            seen[1]
                .messages
                .iter()
                .any(|m| matches!(m.role, Role::Tool))
        );
        assert!(
            matches!(&result.result.generation().ok_or_else(|| crate::gateway::error::BitrouterError::internal("expected generation fixture"))?.content[0], Content::Text { text, .. } if text == "the answer")
        );
        // usage summed across the two iterations.
        assert_eq!(
            result
                .result
                .generation()
                .ok_or_else(|| crate::gateway::error::BitrouterError::internal(
                    "expected generation fixture"
                ))?
                .usage
                .as_ref()
                .ok_or_else(|| crate::gateway::error::BitrouterError::internal(
                    "usage fixture missing"
                ))?
                .prompt_tokens,
            2
        );

        Ok(())
    }

    #[tokio::test]
    async fn hands_back_a_mixed_turn_without_executing()
    -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let loop_ = loop_with(&["search"], false, ServerToolLoopConfig::default());
        let upstream = ScriptedUpstream::new(vec![exec(vec![
            tool_call("search"),
            tool_call("client_fn"),
        ])]);
        let outcome = loop_
            .run_with_provenance(&base_prompt(), &tool_ctx(), &upstream)
            .await?;
        assert!(outcome.provider_terminal_exposed);
        let result = outcome.result;
        assert_eq!(upstream.seen().len(), 1);
        assert!(matches!(
            &result
                .result
                .generation()
                .ok_or_else(|| crate::gateway::error::BitrouterError::internal(
                    "expected generation fixture"
                ))?
                .content[0],
            Content::ToolCall { .. }
        ));

        Ok(())
    }

    #[tokio::test]
    async fn tool_error_is_fed_back_and_loop_continues()
    -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let loop_ = loop_with(&["search"], true, ServerToolLoopConfig::default());
        let upstream = ScriptedUpstream::new(vec![
            exec(vec![tool_call("search")]),
            exec(vec![text("recovered")]),
        ]);
        let outcome = loop_
            .run_with_provenance(&base_prompt(), &tool_ctx(), &upstream)
            .await?;
        assert!(outcome.provider_terminal_exposed);
        let result = outcome.result;
        let seen = upstream.seen();
        assert_eq!(seen.len(), 2);
        // The fed-back tool result is an error block.
        let tool_msg = seen[1]
            .messages
            .iter()
            .find(|m| matches!(m.role, Role::Tool));
        assert!(matches!(
            tool_msg.and_then(|m| m.content.first()),
            Some(Content::ToolResult {
                output: ToolResultOutput::ErrorText { .. },
                ..
            })
        ));
        assert!(
            matches!(&result.result.generation().ok_or_else(|| crate::gateway::error::BitrouterError::internal("expected generation fixture"))?.content[0], Content::Text { text, .. } if text == "recovered")
        );

        Ok(())
    }

    #[tokio::test]
    async fn terminates_at_max_iterations()
    -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let config = ServerToolLoopConfig {
            max_iterations: 1,
            ..Default::default()
        };
        let loop_ = loop_with(&["search"], false, config);
        let upstream = ScriptedUpstream::new(vec![
            exec(vec![tool_call("search")]),
            exec(vec![tool_call("search")]),
        ]);
        let outcome = loop_
            .run_with_provenance(&base_prompt(), &tool_ctx(), &upstream)
            .await?;
        assert!(!outcome.provider_terminal_exposed);
        let result = outcome.result;
        // round 0 executes (rounds 0 < 1), round 1 hits the cap.
        assert_eq!(upstream.seen().len(), 2);
        assert_eq!(
            result
                .result
                .generation()
                .ok_or_else(|| crate::gateway::error::BitrouterError::internal(
                    "expected generation fixture"
                ))?
                .finish_reason,
            Some(FinishReason::Other("max_tool_iterations".to_string()))
        );

        Ok(())
    }

    #[tokio::test]
    async fn run_records_executed_router_call() -> Result<()> {
        // Turn 1: model requests a router-owned tool ("subagent").
        // Turn 2: model returns final text — loop terminates Done.
        let loop_ = loop_with(&["subagent"], false, ServerToolLoopConfig::default());
        let upstream = ScriptedUpstream::new(vec![
            exec(vec![tool_call("subagent")]),
            exec(vec![text("done")]),
        ]);
        let outcome = loop_
            .run_with_provenance(&base_prompt(), &tool_ctx(), &upstream)
            .await?;
        assert!(outcome.provider_terminal_exposed);
        let result = outcome.result;
        let calls = &result.server_tool_calls;
        assert_eq!(calls.len(), 1, "exactly one server-tool call recorded");
        assert_eq!(calls[0].name, "subagent");
        assert_eq!(calls[0].kind, ServerToolKind::Router);
        assert_eq!(calls[0].status, ServerToolStatus::Ok);
        Ok(())
    }

    #[tokio::test]
    async fn run_records_intermediate_provider_call() -> Result<()> {
        // Turn 1: model issues BOTH a router-owned call ("subagent", provider_executed=false)
        // AND a provider-executed call ("web_search", provider_executed=true).
        // classify_turn skips provider_executed blocks when deciding disposition, so
        // the turn classifies as Execute.  Before this fix the provider-executed call
        // was silently dropped; after the fix it must appear in server_tool_calls.
        // Turn 2: model returns final text — loop terminates Done.
        let loop_ = loop_with(&["subagent"], false, ServerToolLoopConfig::default());

        let provider_call = Content::ToolCall {
            id: "web_search-1".to_string(),
            name: "web_search".to_string(),
            arguments: "{}".to_string(),
            provider_executed: true,
            dynamic: false,
            provider_metadata: ProviderMetadata::new(),
        };

        let upstream = ScriptedUpstream::new(vec![
            exec(vec![tool_call("subagent"), provider_call]),
            exec(vec![text("done")]),
        ]);
        let outcome = loop_
            .run_with_provenance(&base_prompt(), &tool_ctx(), &upstream)
            .await?;
        assert!(outcome.provider_terminal_exposed);
        let result = outcome.result;

        let calls = &result.server_tool_calls;

        // Expect exactly two recorded entries: one Router ("subagent") and one
        // Provider ("web_search").
        assert_eq!(
            calls.len(),
            2,
            "both the router call and the provider call must be recorded"
        );

        let router_entry = calls
            .iter()
            .find(|c| c.name == "subagent")
            .expect("Router entry for 'subagent' must be present");
        assert_eq!(router_entry.kind, ServerToolKind::Router);
        assert_eq!(router_entry.status, ServerToolStatus::Ok);

        let provider_entry = calls
            .iter()
            .find(|c| c.name == "web_search")
            .expect("Provider entry for 'web_search' must be present (intermediate-turn fix)");
        assert_eq!(provider_entry.kind, ServerToolKind::Provider);
        assert_eq!(provider_entry.status, ServerToolStatus::Ok);
        Ok(())
    }
}

#[cfg(test)]
#[path = "loop_finish_tests.rs"]
mod finish_tests;

#[cfg(test)]
#[path = "round_tests.rs"]
mod round_tests;
