//! The streaming stitcher: merge the N upstream streams of a tool loop into one
//! caller-visible [`StreamPart`] stream. Router tool calls are intercepted
//! (their raw fragments and call boundaries suppressed), executed, and re-emitted as
//! `ServerToolCall` + `ServerToolResult` parts; a turn that mixes client calls
//! with router calls that all render natively runs those and hands back the
//! client calls in place; intermediate terminals are
//! suppressed; received usage is published as cumulative snapshots; the
//! toolsets' response metadata, such as a container, precedes the terminal; and
//! a single terminal `Finish` closes the merged stream. Keep-alive during tool execution is the
//! SSE layer's job (a gap in this part stream), not a `StreamPart`.

#[cfg(test)]
use bitrouter_ai::conversion::protocol::SseEvent;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use futures::StreamExt;

use super::classify::{RouterCall, permits_tool_execution};
use super::loop_controller::{ServerToolLoop, add_usage, relax_tool_choice};
use super::toolset::{RenderedItem, ToolContext};
use crate::gateway::error::{BitrouterError, Result};
use crate::gateway::model::stream::collect::collect_generate;
use crate::gateway::pipeline::executor::StreamPartStream;
use crate::gateway::pipeline::resumption::drop_used_token;
use crate::gateway::pipeline::stream::UsageAccumulator;
use bitrouter_ai::types::{
    Content, FinishReason, Message, Prompt, ProviderMetadata, Role, StreamPart, ToolCallBoundary,
    Usage,
};

/// One upstream streaming turn for a working prompt — the loop's callback into
/// the pipeline's streaming execution. A trait (not a closure) so the merged
/// stream has a concrete, `Send`, `'static` type.
#[async_trait]
pub trait UpstreamStream: Send + Sync {
    /// Open one upstream stream for `prompt`, which advertises the router
    /// tools named in `router_tools`. Each fallback candidate receives the
    /// copy of `prompt` that
    /// [`ServerToolLoop::prompt_for_candidate`](super::loop_controller::ServerToolLoop::prompt_for_candidate)
    /// makes for it.
    async fn run(
        &self,
        prompt: &Prompt,
        router_tools: &BTreeSet<String>,
    ) -> Result<StreamPartStream>;
}

/// Marks the pipeline's actual provider turn, whose HTTP EOF closes routing
/// custody independently of the enclosing logical server-tool request.
pub(crate) struct ProviderToolTurn {
    /// The router tools the turn's prompt advertises, from which each
    /// fallback candidate's copy of the prompt is made.
    pub(crate) router_tools: BTreeSet<String>,
}

/// A tool call reconstructed from streamed `ToolCallDelta` fragments.
struct BufferedCall {
    id: String,
    name: String,
    args: String,
    provider_metadata: ProviderMetadata,
    boundaries: Vec<ToolCallBoundary>,
}

/// A call returned to the client as the upstream streamed it: its arguments
/// and metadata, then its boundaries.
fn handed_back(call: &BufferedCall) -> Vec<StreamPart> {
    std::iter::once(StreamPart::ToolCallDelta {
        id: call.id.clone(),
        name: Some(call.name.clone()),
        arguments: call.args.clone(),
        provider_metadata: call.provider_metadata.clone(),
    })
    .chain(
        call.boundaries
            .iter()
            .map(|boundary| StreamPart::ToolCallEnd {
                id: call.id.clone(),
                boundary: boundary.clone(),
            }),
    )
    .collect()
}

fn invalid_tool_lifecycle(message: &str) -> BitrouterError {
    BitrouterError::UpstreamInvalidResponse {
        message: message.to_owned(),
        usage: None,
    }
}

fn native_responses_context(prompt: &Prompt) -> bool {
    prompt
        .messages
        .iter()
        .flat_map(|message| &message.content)
        .any(|content| matches!(content, Content::ResponsesItem { .. }))
        || bitrouter_ai::conversion::protocol::responses::has_persistent_reasoning(prompt)
}

fn cumulative_usage(
    completed: &Usage,
    had_completed: bool,
    current: &UsageAccumulator,
) -> Option<Usage> {
    if current.final_unavailable() {
        return None;
    }
    let received = current.finalized();
    if !had_completed && received.is_none() {
        return None;
    }
    let mut total = completed.clone();
    if let Some(received) = received {
        add_usage(&mut total, &received);
    }
    Some(total)
}

/// Settlement gives embedded error usage precedence over accumulated stream
/// usage. Expose the same logical total on both paths at the loop boundary.
fn merge_error_usage(
    error: &mut BitrouterError,
    completed: &Usage,
    had_completed: bool,
    current: &mut UsageAccumulator,
) -> Option<Usage> {
    if current.final_unavailable() {
        if let BitrouterError::UpstreamInvalidResponse { usage, .. } = error {
            *usage = None;
        }
        return None;
    }
    let BitrouterError::UpstreamInvalidResponse {
        usage: Some(embedded),
        ..
    } = error
    else {
        return None;
    };
    current.observe(&StreamPart::Usage {
        usage: embedded.as_ref().clone(),
    });
    let total = cumulative_usage(completed, had_completed, current)?;
    **embedded = total.clone();
    Some(total)
}

impl ServerToolLoop {
    /// The toolsets' response metadata as the part a stream carries before
    /// its terminal, when there is any.
    async fn response_metadata_part(&self, ctx: &ToolContext) -> Option<StreamPart> {
        let provider_metadata = self.response_metadata(ctx).await;
        (!provider_metadata.is_empty())
            .then_some(StreamPart::ResponseMetadata { provider_metadata })
    }

    /// Run the loop over streaming upstream turns, returning one merged stream.
    /// Mirrors [`ServerToolLoop::run_with_provenance`] but for the streaming path.
    pub async fn run_stream(
        self: Arc<Self>,
        base: &Prompt,
        ctx: &ToolContext,
        upstream: Arc<dyn UpstreamStream>,
    ) -> Result<StreamPartStream> {
        let (working, owned) = self.inject(base, ctx).await?;
        // `Result<StreamPartStream>` is the boundary between fallible request
        // setup and an HTTP response whose status may already be committed.
        // Open the first upstream turn eagerly so an HTTP 429/auth/availability
        // failure can still retain its real downstream status. Later turns are
        // driven inside the stream because earlier narration/tool activity may
        // already have reached the caller.
        let first_upstream_stream = upstream.run(&working, &owned).await?;
        let ctx = ctx.clone();
        let loop_ = self;

        let stream = async_stream::stream! {
            let mut working = working;
            let mut first_upstream_stream = Some(first_upstream_stream);
            let mut total = Usage::default();
            let mut had_usage = false;
            let mut usage_unavailable = false;
            let start = Instant::now();
            let mut budget = loop_.config().total_budget;
            let mut rounds = 0u32;
            let mut consecutive_errors = 0u32;

            loop {
                let mut upstream_stream = match first_upstream_stream.take() {
                    Some(stream) => stream,
                    None => match upstream.run(&working, &owned).await {
                        Ok(stream) => stream,
                        Err(mut error) => {
                            let mut opening_usage = UsageAccumulator::default();
                            if usage_unavailable {opening_usage.observe(&StreamPart::UsageUnavailable);}
                            if let Some(usage) = merge_error_usage(&mut error, &total, had_usage, &mut opening_usage) {
                                yield Ok(StreamPart::Usage { usage });
                            } else if had_usage && !usage_unavailable {
                                yield Ok(StreamPart::Usage { usage: total });
                            }
                            yield Err(error);
                            return;
                        }
                    },
                };

                let mut buffered: Vec<BufferedCall> = Vec::new();
                // Every part of this upstream turn, so continuation history can
                // replay the turn as received (reasoning, signatures, native
                // call metadata), like the non-streaming loop.
                let mut turn_parts: Vec<StreamPart> = Vec::new();
                let mut finish: Option<FinishReason> = None;
                let mut response_completion = None;
                let mut turn_usage = UsageAccumulator::default();
                let mut native_context = native_responses_context(&working);
                if usage_unavailable {turn_usage.observe(&StreamPart::UsageUnavailable);}

                // Forward narration in real time; buffer tool-call deltas;
                // select one cumulative usage snapshot for this upstream turn;
                // capture (but suppress) the terminal. Publish completed turns
                // plus the current selected snapshot before polling again so
                // downstream custody retains received usage on error or drop.
                // Commit the current turn to the total only once at EOF.
                while let Some(item) = upstream_stream.next().await {
                    let part = match item {
                        Ok(p) => p,
                        Err(mut error) => {
                            if let Some(usage) = merge_error_usage(&mut error, &total, had_usage, &mut turn_usage) {
                                yield Ok(StreamPart::Usage { usage });
                            }
                            yield Err(error);
                            return;
                        }
                    };
                    turn_parts.push(part.clone());
                    match part {
                        StreamPart::ResponsesItem { item } => {
                            // Calls are buffered and router history is rebuilt.
                            // Refuse this combination before effects rather than
                            // moving or dropping native items.
                            if !buffered.is_empty() {
                                yield Err(invalid_tool_lifecycle("native Responses context cannot be combined with buffered tool calls"));
                                return;
                            }
                            native_context = true;
                            yield Ok(StreamPart::ResponsesItem { item });
                        }
                        // A native output position numbers an item of one
                        // upstream generation, from zero in each turn. The
                        // joined stream keeps that numbering only for the first
                        // turn up to its first call: calls surface after their
                        // turn, and a later turn's positions would collide with
                        // items already sent. The client encoder numbers the
                        // remaining items itself.
                        StreamPart::ResponsesOutputItemStart { .. }
                            if rounds > 0 || !buffered.is_empty() => {}
                        StreamPart::UsageUnavailable => {
                            usage_unavailable=true;
                            turn_usage.observe(&StreamPart::UsageUnavailable);
                            yield Ok(StreamPart::UsageUnavailable);
                        },
                        StreamPart::Usage { usage } => {
                            turn_usage.observe(&StreamPart::Usage { usage });
                            if let Some(usage) = cumulative_usage(&total, had_usage, &turn_usage) {
                                yield Ok(StreamPart::Usage { usage });
                            }
                        }
                        StreamPart::Finish { reason } => finish = Some(reason),
                        StreamPart::ResponseCompleted {
                            id,
                            source_protocol,
                            status,
                            incomplete_details,
                            usage,
                            finish_reason,
                            response_output_commitment,
                        } => {
                            // The Responses decoder carries usage only here (never
                            // a standalone `Usage` part), so it must be folded in
                            // or the loop under-bills a Responses upstream.
                            if let Some(u) = usage {
                                turn_usage.observe(&StreamPart::Usage { usage: u });
                                if let Some(usage) = cumulative_usage(&total, had_usage, &turn_usage) {
                                    yield Ok(StreamPart::Usage { usage });
                                }
                            }
                            if finish.is_none() {
                                finish = Some(FinishReason::Stop);
                            }
                            response_completion =
                                Some((id, source_protocol, status, finish_reason, incomplete_details, response_output_commitment));
                        }
                        StreamPart::ToolCallDelta {
                            id,
                            name,
                            arguments,
                            provider_metadata,
                        } => {
                            if native_context {
                                yield Err(invalid_tool_lifecycle("native Responses context cannot enter the streaming router tool loop"));
                                return;
                            }
                            match buffered.iter_mut().find(|b| b.id == id) {
                            Some(b) => {
                                if let Some(n) = name.as_deref().filter(|n| !n.is_empty()) {
                                    if !b.name.is_empty() {
                                        yield Err(invalid_tool_lifecycle("duplicate router tool call ID"));
                                        return;
                                    }
                                    b.name = n.to_owned();
                                }
                                if !b.boundaries.is_empty() {
                                    yield Err(invalid_tool_lifecycle("router tool arguments followed a close boundary"));
                                    return;
                                }
                                b.args.push_str(&arguments);
                                b.provider_metadata.extend(provider_metadata);
                            }
                            None => buffered.push(BufferedCall {
                                id,
                                name: name.unwrap_or_default(),
                                args: arguments,
                                provider_metadata,
                                boundaries: Vec::new(),
                            }),
                            }
                        },
                        StreamPart::ToolCallEnd { id, boundary } => {
                            let Some(call) = buffered.iter_mut().find(|call| call.id == id) else {
                                yield Err(invalid_tool_lifecycle("router tool boundary has no matching call"));
                                return;
                            };
                            call.boundaries.push(boundary);
                        }
                        other => yield Ok(other),
                    }
                }

                if let Some(usage) = turn_usage.finalized() {
                    add_usage(&mut total, &usage);
                    had_usage = true;
                }

                // Drop malformed calls whose name never arrived — they are
                // neither router- nor client-executable, and would otherwise
                // force a spurious hand-back of an empty-named tool call.
                buffered.retain(|b| !b.name.is_empty());

                let can_execute = permits_tool_execution(finish.as_ref())
                    && response_completion.as_ref().is_none_or(|(_, _, status, _, _, _)| status == "completed")
                    && buffered.iter().all(|call| call.boundaries.iter().all(|boundary| match boundary {
                        ToolCallBoundary::MessagesBlock { complete } | ToolCallBoundary::Turn { complete } => *complete,
                        ToolCallBoundary::ResponsesItem { status, .. } => {
                            status.as_deref().is_none_or(|status| status == "completed")
                        }
                        ToolCallBoundary::Arguments => true,
                    }));
                // A toolset decides which calls it executes; by default a call
                // with provider metadata is native-typed and the client's.
                let has_client = buffered
                    .iter()
                    .any(|b| !loop_.owns_call(&owned, &b.name, &b.provider_metadata));
                let router: Vec<RouterCall> = buffered
                    .iter()
                    .filter(|b| can_execute && loop_.owns_call(&owned, &b.name, &b.provider_metadata))
                    .map(|b| RouterCall {
                        id: b.id.clone(),
                        name: b.name.clone(),
                        arguments: b.args.clone(),
                        provider_metadata: b.provider_metadata.clone(),
                    })
                    .collect();

                // A mixed turn runs its router calls first when they all
                // render natively, then returns with the client's calls.
                // Other mixed turns return whole and run nothing.
                let mixed = if has_client {
                    loop_.render_calls(&router, &ctx)
                } else {
                    None
                };
                let runs = !router.is_empty() && (!has_client || mixed.is_some());

                // Bound the loop.
                if runs {
                    budget = loop_.round_budget(&router, budget);
                    if rounds >= loop_.config().max_iterations || start.elapsed() >= budget {
                        // Nothing of this turn runs, so none of its calls is
                        // surfaced.
                        if let Some(part) = loop_.response_metadata_part(&ctx).await {
                            yield Ok(part);
                        }
                        if had_usage && !usage_unavailable {
                            yield Ok(StreamPart::Usage { usage: total });
                        }
                        yield Ok(StreamPart::Finish {
                            reason: FinishReason::Other("max_tool_iterations".to_string()),
                        });
                        return;
                    }
                }

                // Rebuild the assistant turn before any tool runs, so a turn
                // that cannot be collected is refused without side effects.
                let assistant_content = if runs {
                    match collect_generate::<_, BitrouterError>(
                        futures::stream::iter(std::mem::take(&mut turn_parts).into_iter().map(Ok)),
                    )
                    .await
                    {
                        Ok(generation) => generation.content,
                        Err(error) => {
                            yield Err(error);
                            return;
                        }
                    }
                } else {
                    Vec::new()
                };

                // Terminal turns: a client-owned call present (hand the
                // turn back), or no router calls at all (final answer).
                if !runs || mixed.is_some() {
                    if let Some(renderings) = mixed {
                        // The turn's calls in their order: the router's
                        // rendered, the client's as received. Then the
                        // router's results.
                        let mut renderings: std::collections::HashMap<&str, Vec<RenderedItem>> = router
                            .iter()
                            .map(|call| call.id.as_str())
                            .zip(renderings)
                            .collect();
                        for b in &buffered {
                            match renderings.remove(b.id.as_str()) {
                                Some(items) => {
                                    for item in items {
                                        yield Ok(item.into_part());
                                    }
                                }
                                None => {
                                    for part in handed_back(b) {
                                        yield Ok(part);
                                    }
                                }
                            }
                        }
                        let executions = loop_.execute_round(&router, &ctx).await;
                        for (call, (execution, _)) in router.iter().zip(executions) {
                            for item in loop_.render_result(call, &execution, &ctx) {
                                yield Ok(item.into_part());
                            }
                        }
                    } else if has_client {
                        // A turn that cannot run returns without the
                        // router's calls, which the client never declared.
                        for b in buffered.iter().filter(|b| {
                            can_execute || !loop_.owns_call(&owned, &b.name, &b.provider_metadata)
                        }) {
                            for part in handed_back(b) {
                                yield Ok(part);
                            }
                        }
                    }
                    if let Some(part) = loop_.response_metadata_part(&ctx).await {
                        yield Ok(part);
                    }
                    if had_usage && !usage_unavailable {
                        yield Ok(StreamPart::Usage { usage: total });
                    }
                    if let Some((id, source_protocol, status, finish_reason, incomplete_details, response_output_commitment)) =
                        response_completion
                    {
                        // Preserve typed proof that this exposed terminal came
                        // from the final provider Responses completion. Usage
                        // remains on the consolidated `Usage` part above so
                        // cross-protocol framing stays unchanged.
                        yield Ok(StreamPart::ResponseCompleted {
                            id,
                            source_protocol,
                            status,
                            incomplete_details,
                            usage: None,
                            finish_reason,
                            response_output_commitment,
                        });
                    } else {
                        yield Ok(StreamPart::Finish {
                            reason: finish.unwrap_or(FinishReason::Stop),
                        });
                    }
                    return;
                }

                // Surface every call, run the round (concurrently where the
                // toolsets allow), then surface the results in call order.
                // A natively rendered call shows its toolset's items; others
                // show the default router item.
                let mut rendered = Vec::with_capacity(router.len());
                for call in &router {
                    match loop_.render_call(call, &ctx) {
                        Some(items) => {
                            for item in items {
                                yield Ok(item.into_part());
                            }
                            rendered.push(true);
                        }
                        None => {
                            yield Ok(StreamPart::ServerToolCall {
                                id: call.id.clone(),
                                name: call.name.clone(),
                                arguments: call.arguments.clone(),
                                server_name: loop_.server_name_for(call),
                                dynamic: true,
                                provider_metadata: Default::default(),
                            });
                            rendered.push(false);
                        }
                    }
                }
                let executions = loop_.execute_round(&router, &ctx).await;
                let round_error = executions.iter().any(|(_, error)| *error);
                let mut tool_results = Vec::with_capacity(router.len());
                for ((call, (execution, _)), native) in router.iter().zip(executions).zip(rendered) {
                    if native {
                        for item in loop_.render_result(call, &execution, &ctx) {
                            yield Ok(item.into_part());
                        }
                    } else {
                        yield Ok(StreamPart::ServerToolResult {
                            call_id: call.id.clone(),
                            tool_name: Some(call.name.clone()),
                            output: execution.output.clone(),
                            dynamic: true,
                            provider_metadata: Default::default(),
                        });
                    }
                    tool_results.push(Content::ToolResult {
                        call_id: call.id.clone(),
                        tool_name: Some(call.name.clone()),
                        output: execution.output,
                        dynamic: false,
                        provider_metadata: execution.provider_metadata,
                    });
                }

                // Append the assistant tool-call turn + tool results so the next
                // upstream turn sees them.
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
                relax_tool_choice(&mut working, &owned);
                drop_used_token(&mut working);

                rounds += 1;
                consecutive_errors = if round_error { consecutive_errors + 1 } else { 0 };
                if consecutive_errors >= loop_.config().max_consecutive_errors {
                    if let Some(part) = loop_.response_metadata_part(&ctx).await {
                        yield Ok(part);
                    }
                    if had_usage && !usage_unavailable {
                        yield Ok(StreamPart::Usage { usage: total });
                    }
                    yield Ok(StreamPart::Finish {
                        reason: FinishReason::Other("tool_errors".to_string()),
                    });
                    return;
                }
            }
        };

        Ok(Box::pin(stream))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway::caller::CallerContext;
    use crate::gateway::pipeline::server_tools::approval::AllowAll;
    use crate::gateway::pipeline::server_tools::config::ServerToolLoopConfig;
    use crate::gateway::pipeline::server_tools::toolset::{RouterToolset, ToolsetRegistry};
    use bitrouter_ai::types::{ApiProtocol, Tool, ToolResultOutput};
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct OneTool;

    #[async_trait]
    impl RouterToolset for OneTool {
        async fn list_tools(&self, _ctx: &ToolContext) -> Result<Vec<Tool>> {
            Ok(vec![Tool::Function {
                name: "search".to_string(),
                description: None,
                parameters: serde_json::json!({ "type": "object" }),
                strict: None,
                provider_metadata: ProviderMetadata::new(),
            }])
        }
        async fn call_tool(
            &self,
            _name: &str,
            _arguments: &str,
            _ctx: &ToolContext,
        ) -> Result<ToolResultOutput> {
            Ok(ToolResultOutput::Text {
                value: "ran".to_string(),
            })
        }
        fn owns(&self, name: &str) -> bool {
            name == "search"
        }
        fn server_name(&self) -> Option<&str> {
            Some("docs")
        }
    }

    struct CountingTool(Arc<AtomicUsize>);

    #[tokio::test]
    async fn native_responses_context_and_tool_calls_refuse_before_effects_or_reordering()
    -> anyhow::Result<()> {
        use serde_json::json;
        for name in ["search", "client_tool"] {
            for native_first in [false, true] {
                let calls = Arc::new(AtomicUsize::new(0));
                let loop_ = Arc::new(ServerToolLoop::new(
                    ToolsetRegistry::new(vec![Arc::new(CountingTool(calls.clone()))]),
                    ServerToolLoopConfig::default(),
                    Arc::new(AllowAll),
                ));
                let call = StreamPart::ToolCallDelta {
                    id: "c".into(),
                    name: Some(name.into()),
                    arguments: "{}".into(),
                    provider_metadata: Default::default(),
                };
                let native = StreamPart::ResponsesItem {
                    item: json!({
                        "type":"current_time_reminder","id":"ctr_1","current_time":"2026-12-07T14:00:00Z"
                    }),
                };
                let mut script = if native_first {
                    vec![native, call]
                } else {
                    vec![call, native]
                };
                script.push(StreamPart::Finish {
                    reason: FinishReason::ToolCalls,
                });
                let upstream = Arc::new(ScriptedStream {
                    scripts: Mutex::new(VecDeque::from([script])),
                });
                let mut stream = loop_
                    .run_stream(&base_prompt(), &tool_ctx(), upstream)
                    .await?;
                let mut rejected = false;
                while let Some(part) = stream.next().await {
                    match part {
                        Ok(part) => assert!(
                            !part.is_terminal()
                                && !matches!(
                                    part,
                                    StreamPart::ServerToolCall { .. }
                                        | StreamPart::ToolCallDelta { .. }
                                )
                        ),
                        Err(BitrouterError::UpstreamInvalidResponse { .. }) => rejected = true,
                        Err(error) => return Err(error.into()),
                    }
                }
                assert!(rejected, "{name}, native_first={native_first}");
                assert_eq!(calls.load(Ordering::SeqCst), 0);
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn retained_native_context_refuses_router_effects_without_a_new_timing_item()
    -> anyhow::Result<()> {
        use serde_json::json;
        for history in [false, true] {
            let mut prompt = base_prompt();
            if history {
                prompt.messages.push(Message {
                    role: Role::Assistant,
                    prefix: None,
                    content: vec![Content::ResponsesItem {
                        item: json!({
                            "type":"reasoning_deadline","id":"rd_1",
                            "deadline":"2026-12-08T14:00:00Z","reason":"activated"
                        }),
                    }],
                });
            } else {
                prompt.params.extra_protocol = Some(ApiProtocol::Responses);
                prompt.params.extra.insert(
                    "reasoning".into(),
                    json!({
                        "experimental":{"persistent":{"deadline":"24h"}}
                    }),
                );
            }
            let calls = Arc::new(AtomicUsize::new(0));
            let loop_ = Arc::new(ServerToolLoop::new(
                ToolsetRegistry::new(vec![Arc::new(CountingTool(calls.clone()))]),
                ServerToolLoopConfig::default(),
                Arc::new(AllowAll),
            ));
            let upstream = Arc::new(ScriptedStream {
                scripts: Mutex::new(VecDeque::from([vec![
                    StreamPart::ToolCallDelta {
                        id: "c".into(),
                        name: Some("search".into()),
                        arguments: "{}".into(),
                        provider_metadata: Default::default(),
                    },
                    StreamPart::Finish {
                        reason: FinishReason::ToolCalls,
                    },
                ]])),
            });
            let mut stream = loop_.run_stream(&prompt, &tool_ctx(), upstream).await?;
            let mut rejected = false;
            while let Some(part) = stream.next().await {
                match part {
                    Ok(part) => assert!(
                        !part.is_terminal() && !matches!(part, StreamPart::ServerToolCall { .. })
                    ),
                    Err(BitrouterError::UpstreamInvalidResponse { .. }) => rejected = true,
                    Err(error) => return Err(error.into()),
                }
            }
            assert!(rejected);
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        }
        Ok(())
    }

    #[tokio::test]
    async fn native_responses_without_tool_calls_stay_ordered_through_the_stitcher()
    -> anyhow::Result<()> {
        let item = serde_json::json!({"type":"clock_call","id":"clock_1","call_id":"c"});
        let script = vec![
            StreamPart::ResponsesItem { item: item.clone() },
            StreamPart::TextDelta {
                text: "done".into(),
            },
            StreamPart::Finish {
                reason: FinishReason::Stop,
            },
        ];
        let upstream = Arc::new(ScriptedStream {
            scripts: Mutex::new(VecDeque::from([script.clone()])),
        });
        let mut stream = loop_()
            .run_stream(&base_prompt(), &tool_ctx(), upstream)
            .await?;
        let mut parts = Vec::new();
        while let Some(part) = stream.next().await {
            parts.push(part?);
        }
        assert_eq!(parts, script);
        Ok(())
    }

    /// Replays scripted turns and records the prompt each turn received.
    struct RecordingStream {
        scripts: Mutex<VecDeque<Vec<StreamPart>>>,
        prompts: Mutex<Vec<Prompt>>,
    }

    #[async_trait]
    impl UpstreamStream for RecordingStream {
        async fn run(
            &self,
            prompt: &Prompt,
            _: &std::collections::BTreeSet<String>,
        ) -> Result<StreamPartStream> {
            self.prompts.lock().unwrap().push(prompt.clone());
            let parts = self.scripts.lock().unwrap().pop_front().unwrap();
            Ok(Box::pin(futures::stream::iter(parts.into_iter().map(Ok))))
        }
    }

    #[tokio::test]
    async fn router_turn_history_keeps_signed_reasoning_before_the_call() -> anyhow::Result<()> {
        let first = vec![
            StreamPart::ReasoningStart {
                id: "r1".into(),
                source_protocol: Some(ApiProtocol::Messages),
            },
            StreamPart::ReasoningDelta {
                text: "need docs".into(),
                source_kind: None,
            },
            StreamPart::ReasoningEnd {
                id: "r1".into(),
                signature: Some("sig-1".into()),
                native: None,
            },
            StreamPart::TextDelta {
                text: "searching".into(),
            },
            StreamPart::ToolCallDelta {
                id: "c1".into(),
                name: Some("search".into()),
                arguments: "{}".into(),
                provider_metadata: Default::default(),
            },
            StreamPart::Finish {
                reason: FinishReason::ToolCalls,
            },
        ];
        let second = vec![
            StreamPart::TextDelta {
                text: "done".into(),
            },
            StreamPart::Finish {
                reason: FinishReason::Stop,
            },
        ];
        let upstream = Arc::new(RecordingStream {
            scripts: Mutex::new(VecDeque::from([first, second])),
            prompts: Mutex::new(Vec::new()),
        });
        let stream = loop_()
            .run_stream(&base_prompt(), &tool_ctx(), upstream.clone())
            .await?;
        collect(stream).await;

        let prompts = upstream.prompts.lock().unwrap();
        assert_eq!(prompts.len(), 2);
        let assistant = prompts[1]
            .messages
            .iter()
            .find(|message| message.role == Role::Assistant)
            .map(|message| message.content.clone())
            .unwrap_or_default();
        let mut signed = ProviderMetadata::new();
        bitrouter_ai::types::set_provider_metadata(
            &mut signed,
            "anthropic",
            "signature",
            "sig-1".into(),
        );
        assert_eq!(
            assistant,
            vec![
                Content::Reasoning {
                    text: "need docs".into(),
                    provider_metadata: signed,
                    native: None,
                },
                Content::Text {
                    text: "searching".into(),
                    provider_metadata: ProviderMetadata::new(),
                },
                Content::ToolCall {
                    id: "c1".into(),
                    name: "search".into(),
                    arguments: "{}".into(),
                    provider_executed: false,
                    dynamic: false,
                    provider_metadata: ProviderMetadata::new(),
                },
            ]
        );
        Ok(())
    }

    #[async_trait]
    impl RouterToolset for CountingTool {
        async fn list_tools(&self, ctx: &ToolContext) -> Result<Vec<Tool>> {
            OneTool.list_tools(ctx).await
        }

        async fn call_tool(
            &self,
            name: &str,
            arguments: &str,
            ctx: &ToolContext,
        ) -> Result<ToolResultOutput> {
            self.0.fetch_add(1, Ordering::SeqCst);
            OneTool.call_tool(name, arguments, ctx).await
        }

        fn owns(&self, name: &str) -> bool {
            OneTool.owns(name)
        }
    }

    struct RawMessages(Vec<bitrouter_ai::conversion::protocol::SseEvent>);

    #[async_trait]
    impl UpstreamStream for RawMessages {
        async fn run(&self, _: &Prompt, _: &BTreeSet<String>) -> Result<StreamPartStream> {
            use crate::gateway::model::protocol::{OutboundAdapter, messages::MessagesAdapter};
            let events = self.0.clone();
            Ok(Box::pin(async_stream::try_stream! {
                let mut decoder = MessagesAdapter.stream_decoder();
                for event in events {
                    for part in decoder.decode(&event)? {
                        yield part;
                    }
                }
                for part in decoder.finish()? {
                    yield part;
                }
            }))
        }
    }

    #[tokio::test]
    async fn duplicate_messages_identity_cannot_execute_router_owned_tool() -> anyhow::Result<()> {
        use serde_json::json;

        let event = |kind: &str, mut value: serde_json::Value| {
            value["type"] = json!(kind);
            SseEvent {
                event: Some(kind.to_owned()),
                data: value.to_string(),
            }
        };
        let start = |index| {
            event(
                "content_block_start",
                json!({
                    "index":index,"content_block":{"type":"tool_use","id":"reused","name":"search","input":{}}
                }),
            )
        };
        let delta = |index, text| {
            event(
                "content_block_delta",
                json!({
                    "index":index,"delta":{"type":"input_json_delta","partial_json":text}
                }),
            )
        };
        let stop = |index| event("content_block_stop", json!({"index":index}));
        let call = |args: &str| StreamPart::ToolCallDelta {
            id: "reused".into(),
            name: Some("search".into()),
            arguments: args.into(),
            provider_metadata: Default::default(),
        };
        let raw = RawMessages(vec![
            event("message_start", json!({"message":{"id":"msg_duplicate"}})),
            start(0),
            delta(0, r#"{"safe":"#),
            stop(0),
            start(1),
            delta(1, "true}"),
            stop(1),
            event("message_delta", json!({"delta":{"stop_reason":"tool_use"}})),
            event("message_stop", json!({})),
        ]);
        let canonical = ScriptedStream {
            scripts: Mutex::new(VecDeque::from([vec![
                call(r#"{"safe":"#),
                call("true}"),
                StreamPart::Finish {
                    reason: FinishReason::ToolCalls,
                },
            ]])),
        };
        let upstreams: [Arc<dyn UpstreamStream>; 2] = [Arc::new(raw), Arc::new(canonical)];
        for upstream in upstreams {
            let calls = Arc::new(AtomicUsize::new(0));
            let loop_ = Arc::new(ServerToolLoop::new(
                ToolsetRegistry::new(vec![Arc::new(CountingTool(calls.clone()))]),
                ServerToolLoopConfig::default(),
                Arc::new(AllowAll),
            ));
            let mut stream = loop_
                .run_stream(&base_prompt(), &tool_ctx(), upstream)
                .await?;
            let mut rejected = false;
            while let Some(item) = stream.next().await {
                match item {
                    Ok(part) => assert!(
                        !part.is_terminal() && !matches!(part, StreamPart::ServerToolCall { .. })
                    ),
                    Err(BitrouterError::UpstreamInvalidResponse { .. }) => rejected = true,
                    Err(error) => return Err(error.into()),
                }
            }
            assert!(rejected);
            assert_eq!(calls.load(Ordering::SeqCst), 0);
        }
        Ok(())
    }

    #[test]
    fn unavailable_turn_never_exposes_a_completed_subtotal_as_final_usage() {
        let completed = Usage {
            prompt_tokens: 100,
            completion_tokens: 10,
            ..Default::default()
        };
        let current = Usage {
            prompt_tokens: 10,
            completion_tokens: 5,
            ..Default::default()
        };
        let mut accumulator = UsageAccumulator::default();
        accumulator.observe(&StreamPart::Usage {
            usage: current.clone(),
        });
        accumulator.observe(&StreamPart::UsageUnavailable);
        assert!(cumulative_usage(&completed, true, &accumulator).is_none());
        let mut error = BitrouterError::UpstreamInvalidResponse {
            message: "unrelated content failure".into(),
            usage: Some(Box::new(current)),
        };
        assert!(merge_error_usage(&mut error, &completed, true, &mut accumulator).is_none());
        assert!(matches!(
            error,
            BitrouterError::UpstreamInvalidResponse { usage: None, .. }
        ));
    }

    struct FailingUsageStream {
        turns: Mutex<VecDeque<Vec<Result<StreamPart>>>>,
    }

    #[async_trait]
    impl UpstreamStream for FailingUsageStream {
        async fn run(&self, _: &Prompt, _: &BTreeSet<String>) -> Result<StreamPartStream> {
            let turn = self
                .turns
                .lock()
                .map_err(|_| BitrouterError::UpstreamUnavailable)?
                .pop_front()
                .ok_or(BitrouterError::UpstreamUnavailable)?;
            Ok(Box::pin(futures::stream::iter(turn)))
        }
    }

    #[tokio::test]
    async fn received_usage_survives_stitcher_error_and_cross_turn_accounting() -> anyhow::Result<()>
    {
        use bitrouter_ai::types::UsageOrigin;
        let usage = |input, output| StreamPart::Usage {
            usage: Usage {
                prompt_tokens: input,
                completion_tokens: output,
                origin: UsageOrigin::ProviderReported,
                ..Default::default()
            },
        };
        for prior_turn in [false, true] {
            let mut turns = VecDeque::new();
            if prior_turn {
                turns.push_back(vec![
                    Ok(usage(10, 2)),
                    Ok(usage(10, 3)),
                    Ok(StreamPart::ToolCallDelta {
                        id: "c1".into(),
                        name: Some("search".into()),
                        arguments: "{}".into(),
                        provider_metadata: Default::default(),
                    }),
                    Ok(StreamPart::Finish {
                        reason: FinishReason::ToolCalls,
                    }),
                ]);
            }
            turns.push_back(vec![
                Ok(usage(40, 7)),
                Ok(usage(40, 7)),
                Err(BitrouterError::UpstreamUnavailable),
            ]);
            let mut stream = loop_()
                .run_stream(
                    &base_prompt(),
                    &tool_ctx(),
                    Arc::new(FailingUsageStream {
                        turns: Mutex::new(turns),
                    }),
                )
                .await?;
            let mut received = Vec::new();
            let mut errors = 0;
            while let Some(part) = stream.next().await {
                match part {
                    Ok(StreamPart::Usage { usage }) => {
                        assert_eq!(usage.origin, UsageOrigin::ProviderReported);
                        received.push((usage.prompt_tokens, usage.completion_tokens));
                    }
                    Ok(part) => assert!(!part.is_terminal()),
                    Err(BitrouterError::UpstreamUnavailable) => {
                        assert_eq!(
                            received.last().copied(),
                            Some(if prior_turn { (50, 10) } else { (40, 7) })
                        );
                        errors += 1;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            assert_eq!(errors, 1);
        }
        Ok(())
    }

    struct EmbeddedUsageStream {
        turns: Mutex<VecDeque<Result<Vec<Result<StreamPart>>>>>,
    }

    #[async_trait]
    impl UpstreamStream for EmbeddedUsageStream {
        async fn run(&self, _: &Prompt, _: &BTreeSet<String>) -> Result<StreamPartStream> {
            let parts = self
                .turns
                .lock()
                .map_err(|_| BitrouterError::UpstreamUnavailable)?
                .pop_front()
                .ok_or(BitrouterError::UpstreamUnavailable)??;
            Ok(Box::pin(futures::stream::iter(parts)))
        }
    }

    #[tokio::test]
    async fn embedded_usage_matches_cumulative_snapshot_on_drain_and_open_error()
    -> anyhow::Result<()> {
        use bitrouter_ai::types::UsageOrigin;
        use serde_json::json;
        let usage = |input, output| Usage {
            prompt_tokens: input,
            completion_tokens: output,
            origin: UsageOrigin::ProviderReported,
            raw: Some(Box::new(
                json!({"prompt_tokens":input,"completion_tokens":output}),
            )),
            ..Default::default()
        };
        for prior_turn in [false, true] {
            for opening in [false, true] {
                // A first-turn opening failure remains the eager setup error;
                // cross-turn opening failures occur inside the owned stream.
                if opening && !prior_turn {
                    continue;
                }
                for repeated_snapshot in [false, true] {
                    let mut turns = VecDeque::new();
                    if prior_turn {
                        turns.push_back(Ok(vec![
                            Ok(StreamPart::Usage {
                                usage: usage(10, 3),
                            }),
                            Ok(StreamPart::ToolCallDelta {
                                id: "c1".into(),
                                name: Some("search".into()),
                                arguments: "{}".into(),
                                provider_metadata: Default::default(),
                            }),
                            Ok(StreamPart::Finish {
                                reason: FinishReason::ToolCalls,
                            }),
                        ]));
                    }
                    let error = BitrouterError::UpstreamInvalidResponse {
                        message: "fixture embedded error".into(),
                        usage: Some(Box::new(usage(40, 7))),
                    };
                    if opening {
                        turns.push_back(Err(error));
                    } else {
                        let mut parts = Vec::new();
                        if repeated_snapshot {
                            parts.push(Ok(StreamPart::Usage {
                                usage: usage(40, 7),
                            }));
                            parts.push(Ok(StreamPart::Usage {
                                usage: usage(40, 7),
                            }));
                        }
                        parts.push(Err(error));
                        turns.push_back(Ok(parts));
                    }
                    let calls = Arc::new(AtomicUsize::new(0));
                    let loop_ = Arc::new(ServerToolLoop::new(
                        ToolsetRegistry::new(vec![Arc::new(CountingTool(calls.clone()))]),
                        ServerToolLoopConfig::default(),
                        Arc::new(AllowAll),
                    ));
                    let mut stream = loop_
                        .run_stream(
                            &base_prompt(),
                            &tool_ctx(),
                            Arc::new(EmbeddedUsageStream {
                                turns: Mutex::new(turns),
                            }),
                        )
                        .await?;
                    let mut latest = None;
                    let mut errors = 0;
                    while let Some(part) = stream.next().await {
                        match part {
                            Ok(StreamPart::Usage { usage }) => latest = Some(usage),
                            Ok(part) => assert!(!part.is_terminal()),
                            Err(BitrouterError::UpstreamInvalidResponse {
                                usage: Some(embedded),
                                ..
                            }) => {
                                let expected = if prior_turn { (50, 10) } else { (40, 7) };
                                assert_eq!(
                                    (embedded.prompt_tokens, embedded.completion_tokens),
                                    expected
                                );
                                let latest = latest.as_ref().ok_or_else(|| {
                                    anyhow::anyhow!("missing cumulative snapshot")
                                })?;
                                assert_eq!(
                                    (latest.prompt_tokens, latest.completion_tokens),
                                    expected
                                );
                                assert_eq!(embedded.origin, UsageOrigin::ProviderReported);
                                assert_eq!(embedded.raw, latest.raw);
                                let raw = embedded
                                    .raw
                                    .as_deref()
                                    .ok_or_else(|| anyhow::anyhow!("missing raw evidence"))?;
                                assert_eq!(
                                    raw,
                                    &if prior_turn {
                                        json!({"provider_usage_fragments":[{"prompt_tokens":10,"completion_tokens":3},{"prompt_tokens":40,"completion_tokens":7}]})
                                    } else {
                                        json!({"prompt_tokens":40,"completion_tokens":7})
                                    }
                                );
                                errors += 1;
                            }
                            Err(error) => return Err(error.into()),
                        }
                    }
                    assert_eq!(errors, 1);
                    assert_eq!(calls.load(Ordering::SeqCst), usize::from(prior_turn));
                }
            }
        }
        Ok(())
    }

    struct ScriptedStream {
        scripts: Mutex<VecDeque<Vec<StreamPart>>>,
    }

    #[async_trait]
    impl UpstreamStream for ScriptedStream {
        async fn run(&self, _: &Prompt, _: &BTreeSet<String>) -> Result<StreamPartStream> {
            let parts = self.scripts.lock().unwrap().pop_front().unwrap();
            Ok(Box::pin(futures::stream::iter(parts.into_iter().map(Ok))))
        }
    }

    /// Calls the router tool on its first turn, recording each `resumption`.
    #[derive(Default)]
    struct ResumptionStream(Mutex<Vec<serde_json::Value>>);

    #[async_trait]
    impl UpstreamStream for ResumptionStream {
        async fn run(&self, prompt: &Prompt, _: &BTreeSet<String>) -> Result<StreamPartStream> {
            let mut seen = self
                .0
                .lock()
                .map_err(|_| BitrouterError::internal("recorder poisoned"))?;
            seen.push(prompt.params.extra["resumption"].clone());
            let parts = if seen.len() == 1 {
                vec![
                    StreamPart::ToolCallDelta {
                        id: "c".into(),
                        name: Some("search".into()),
                        arguments: "{}".into(),
                        provider_metadata: Default::default(),
                    },
                    StreamPart::Finish {
                        reason: FinishReason::ToolCalls,
                    },
                ]
            } else {
                vec![StreamPart::Finish {
                    reason: FinishReason::Stop,
                }]
            };
            Ok(Box::pin(futures::stream::iter(parts.into_iter().map(Ok))))
        }
    }

    #[tokio::test]
    async fn a_resumption_token_reaches_only_the_first_turn() -> Result<()> {
        use serde_json::json;
        let loop_ = Arc::new(ServerToolLoop::new(
            ToolsetRegistry::new(vec![Arc::new(OneTool)]),
            ServerToolLoopConfig::default(),
            Arc::new(AllowAll),
        ));
        let mut base = base_prompt();
        base.params.extra_protocol = Some(ApiProtocol::Messages);
        base.params.extra.insert(
            "resumption".into(),
            json!({"type":"enabled","token":"opaque"}),
        );
        let upstream = Arc::new(ResumptionStream::default());
        let mut stream = loop_
            .run_stream(&base, &tool_ctx(), upstream.clone())
            .await?;
        while let Some(part) = stream.next().await {
            part?;
        }
        let seen = upstream
            .0
            .lock()
            .map_err(|_| BitrouterError::internal("recorder poisoned"))?;
        assert_eq!(
            *seen,
            [
                json!({"type":"enabled","token":"opaque"}),
                json!({"type":"enabled"})
            ]
        );
        Ok(())
    }

    struct FailingStartStream;

    #[async_trait]
    impl UpstreamStream for FailingStartStream {
        async fn run(&self, _: &Prompt, _: &BTreeSet<String>) -> Result<StreamPartStream> {
            Err(crate::gateway::error::BitrouterError::UpstreamRateLimited {
                retry_after: Some(9),
                detail: None,
            })
        }
    }

    struct FailingSecondTurnStream {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl UpstreamStream for FailingSecondTurnStream {
        async fn run(&self, _: &Prompt, _: &BTreeSet<String>) -> Result<StreamPartStream> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                let parts = vec![
                    StreamPart::ToolCallDelta {
                        id: "c1".into(),
                        name: Some("search".into()),
                        arguments: "{}".into(),
                        provider_metadata: Default::default(),
                    },
                    StreamPart::Finish {
                        reason: FinishReason::ToolCalls,
                    },
                ];
                return Ok(Box::pin(futures::stream::iter(parts.into_iter().map(Ok))));
            }
            Err(crate::gateway::error::BitrouterError::UpstreamTimeout)
        }
    }

    fn loop_() -> Arc<ServerToolLoop> {
        Arc::new(ServerToolLoop::new(
            ToolsetRegistry::new(vec![Arc::new(OneTool)]),
            ServerToolLoopConfig::default(),
            Arc::new(AllowAll),
        ))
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
            stream: true,
        }
    }

    async fn collect(stream: StreamPartStream) -> Vec<StreamPart> {
        let mut stream = stream;
        let mut out = Vec::new();
        while let Some(item) = stream.next().await {
            out.push(item.unwrap());
        }
        out
    }

    #[tokio::test]
    async fn no_tool_choice_hands_back_streamed_calls_without_a_second_turn() -> Result<()> {
        let mut prompt = base_prompt();
        prompt.tool_choice = Some(bitrouter_ai::types::ToolChoice::None);
        let upstream = Arc::new(FailingSecondTurnStream {
            calls: AtomicUsize::new(0),
        });
        let mut stream = loop_()
            .run_stream(&prompt, &tool_ctx(), upstream.clone())
            .await?;
        let mut parts = Vec::new();
        while let Some(part) = stream.next().await {
            parts.push(part?);
        }
        assert_eq!(upstream.calls.load(Ordering::SeqCst), 1);
        assert!(
            parts
                .iter()
                .any(|part| matches!(part, StreamPart::ToolCallDelta { .. }))
        );
        assert!(
            !parts
                .iter()
                .any(|part| matches!(part, StreamPart::ServerToolCall { .. }))
        );
        Ok(())
    }

    #[tokio::test]
    async fn first_upstream_failure_is_returned_before_stream_start() {
        let result = loop_()
            .run_stream(&base_prompt(), &tool_ctx(), Arc::new(FailingStartStream))
            .await;

        assert!(matches!(
            result,
            Err(crate::gateway::error::BitrouterError::UpstreamRateLimited {
                retry_after: Some(9),
                ..
            })
        ));
    }

    #[tokio::test]
    async fn later_turn_failure_remains_an_in_stream_error() {
        let result = loop_()
            .run_stream(
                &base_prompt(),
                &tool_ctx(),
                Arc::new(FailingSecondTurnStream {
                    calls: AtomicUsize::new(0),
                }),
            )
            .await;
        assert!(
            result.is_ok(),
            "first turn unexpectedly failed: {:?}",
            result.as_ref().err()
        );
        let Ok(mut stream) = result else {
            return;
        };
        let mut terminal_error = None;
        while let Some(item) = stream.next().await {
            if let Err(error) = item {
                terminal_error = Some(error);
                break;
            }
        }

        assert!(matches!(
            terminal_error,
            Some(crate::gateway::error::BitrouterError::UpstreamTimeout)
        ));
    }

    #[tokio::test]
    async fn stitches_router_tool_call_into_one_continuous_stream() {
        let scripts = vec![
            vec![
                StreamPart::TextDelta {
                    text: "searching ".into(),
                },
                StreamPart::ToolCallDelta {
                    id: "c1".into(),
                    name: Some("search".into()),
                    arguments: "{}".into(),
                    provider_metadata: Default::default(),
                },
                StreamPart::Finish {
                    reason: FinishReason::ToolCalls,
                },
            ],
            vec![
                StreamPart::TextDelta {
                    text: "answer".into(),
                },
                StreamPart::Finish {
                    reason: FinishReason::Stop,
                },
            ],
        ];
        let upstream = Arc::new(ScriptedStream {
            scripts: Mutex::new(scripts.into()),
        });
        let parts = collect(
            loop_()
                .run_stream(&base_prompt(), &tool_ctx(), upstream)
                .await
                .unwrap(),
        )
        .await;

        // Exactly one terminal Finish.
        assert_eq!(
            parts
                .iter()
                .filter(|p| matches!(p, StreamPart::Finish { .. }))
                .count(),
            1
        );
        // The router call is surfaced as ServerToolCall + ServerToolResult...
        assert!(
            parts
                .iter()
                .any(|p| matches!(p, StreamPart::ServerToolCall { name, server_name, .. } if name == "search" && server_name.as_deref() == Some("docs")))
        );
        assert!(
            parts
                .iter()
                .any(|p| matches!(p, StreamPart::ServerToolResult { .. }))
        );
        // ...and the raw router ToolCallDelta is NOT forwarded.
        assert!(
            !parts
                .iter()
                .any(|p| matches!(p, StreamPart::ToolCallDelta { .. }))
        );
        // Both turns' text streamed through, in order.
        let text: String = parts
            .iter()
            .filter_map(|p| match p {
                StreamPart::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "searching answer");
    }

    /// One upstream Responses generation of `output`, streamed as the native
    /// events and decoded as the pipeline decodes it.
    fn responses_turn(id: &str, output: Vec<serde_json::Value>) -> anyhow::Result<Vec<StreamPart>> {
        use crate::gateway::model::protocol::OutboundAdapter;
        use crate::gateway::model::protocol::responses::ResponsesAdapter;
        use serde_json::json;

        let mut events = vec![json!({
            "type": "response.created",
            "response": {"id": id, "status": "in_progress", "output": []},
        })];
        for (index, item) in output.iter().enumerate() {
            let item_id = &item["id"];
            if item["type"] == "message" {
                let text = &item["content"][0]["text"];
                events.extend([
                    json!({"type": "response.output_item.added", "output_index": index,
                        "item": {"id": item_id, "type": "message", "role": "assistant",
                            "status": "in_progress", "content": []}}),
                    json!({"type": "response.content_part.added", "output_index": index,
                        "item_id": item_id, "content_index": 0,
                        "part": {"type": "output_text", "text": ""}}),
                    json!({"type": "response.output_text.delta", "output_index": index,
                        "item_id": item_id, "content_index": 0, "delta": text}),
                    json!({"type": "response.output_text.done", "output_index": index,
                        "item_id": item_id, "content_index": 0, "text": text}),
                    json!({"type": "response.content_part.done", "output_index": index,
                        "item_id": item_id, "content_index": 0, "part": item["content"][0]}),
                ]);
            } else {
                let mut opened = item.clone();
                opened["status"] = json!("in_progress");
                opened["arguments"] = json!("");
                events.extend([
                    json!({"type": "response.output_item.added", "output_index": index,
                        "item": opened}),
                    json!({"type": "response.function_call_arguments.delta",
                        "output_index": index, "item_id": item_id,
                        "delta": item["arguments"]}),
                    json!({"type": "response.function_call_arguments.done",
                        "output_index": index, "item_id": item_id,
                        "arguments": item["arguments"]}),
                ]);
            }
            events.push(json!({
                "type": "response.output_item.done",
                "output_index": index,
                "item": item,
            }));
        }
        events.push(json!({
            "type": "response.completed",
            "response": {"id": id, "status": "completed", "output": output,
                "usage": {"input_tokens": 3, "output_tokens": 2, "total_tokens": 5}},
        }));
        let mut decoder = ResponsesAdapter.stream_decoder();
        let mut parts = Vec::new();
        for event in events {
            parts.extend(decoder.decode(&SseEvent {
                event: None,
                data: event.to_string(),
            })?);
        }
        parts.extend(decoder.finish()?);
        Ok(parts)
    }

    /// A Responses upstream numbers each generation's output items from
    /// zero. A Responses client of the loop still sees one dense numbering
    /// across the turns, with parallel calls surfaced in place.
    #[tokio::test]
    async fn responses_output_positions_stay_dense_across_turns() -> anyhow::Result<()> {
        use crate::gateway::model::protocol::InboundAdapter;
        use crate::gateway::model::protocol::responses::ResponsesAdapter;
        use anyhow::Context as _;
        use bitrouter_ai::conversion::stream::SseFrame;
        use serde_json::json;

        let call = |item: &str, call: &str| {
            json!({"id": item, "type": "function_call", "call_id": call, "name": "search",
                "arguments": "{}", "status": "completed"})
        };
        let answer = json!({
            "id": "msg_4",
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "content": [{"type": "output_text", "text": "done", "annotations": []}],
        });
        let upstream = Arc::new(ScriptedStream {
            scripts: Mutex::new(VecDeque::from([
                responses_turn("resp_1", vec![call("fc_1", "c1"), call("fc_2", "c2")])?,
                responses_turn("resp_2", vec![call("fc_3", "c3")])?,
                responses_turn("resp_3", vec![answer])?,
            ])),
        });
        let parts = collect(
            loop_()
                .run_stream(&base_prompt(), &tool_ctx(), upstream)
                .await?,
        )
        .await;
        let mut encoder = ResponsesAdapter.stream_encoder("gateway-id", "m");
        let mut frames = Vec::new();
        for part in &parts {
            frames.extend(encoder.encode(part)?);
        }
        frames.extend(encoder.finish()?);
        let events = frames
            .into_iter()
            .filter_map(|frame| match frame {
                SseFrame::Event { data, .. } => Some(serde_json::from_str(&data)),
                _ => None,
            })
            .collect::<std::result::Result<Vec<serde_json::Value>, _>>()?;
        let added: Vec<_> = events
            .iter()
            .filter(|event| event["type"] == "response.output_item.added")
            .map(|event| event["output_index"].clone())
            .collect();
        assert_eq!(added, [json!(0), json!(1), json!(2), json!(3)]);
        let completed = events
            .iter()
            .find(|event| event["type"] == "response.completed")
            .context("the stream did not complete")?;
        let output = completed["response"]["output"]
            .as_array()
            .context("missing output")?;
        assert_eq!(output.len(), 4);
        assert_eq!(output[3]["content"][0]["text"], "done");
        Ok(())
    }

    #[tokio::test]
    async fn hands_back_a_client_tool_call() {
        let scripts = vec![vec![
            StreamPart::ToolCallDelta {
                id: "x".into(),
                name: Some("client_fn".into()),
                arguments: "{}".into(),
                provider_metadata: Default::default(),
            },
            StreamPart::Finish {
                reason: FinishReason::ToolCalls,
            },
        ]];
        let upstream = Arc::new(ScriptedStream {
            scripts: Mutex::new(scripts.into()),
        });
        let parts = collect(
            loop_()
                .run_stream(&base_prompt(), &tool_ctx(), upstream)
                .await
                .unwrap(),
        )
        .await;

        // The client tool call is forwarded for the caller to execute...
        assert!(
            parts
                .iter()
                .any(|p| matches!(p, StreamPart::ToolCallDelta { name, .. } if name.as_deref() == Some("client_fn")))
        );
        // ...nothing was executed server-side.
        assert!(
            !parts
                .iter()
                .any(|p| matches!(p, StreamPart::ServerToolCall { .. }))
        );
        assert_eq!(
            parts
                .iter()
                .filter(|p| matches!(p, StreamPart::Finish { .. }))
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn accumulates_usage_from_response_completed() {
        // A Responses-style upstream carries usage only on ResponseCompleted
        // (never a standalone Usage part); the stitcher must still emit a
        // consolidated Usage so settlement bills the authoritative count.
        let scripts = vec![vec![
            StreamPart::TextDelta { text: "hi".into() },
            StreamPart::ResponseCompleted {
                id: "r1".into(),
                source_protocol: ApiProtocol::Responses,
                status: "completed".into(),
                usage: Some(Usage {
                    prompt_tokens: 7,
                    completion_tokens: 3,
                    ..Default::default()
                }),
                incomplete_details: None,
                finish_reason: None,
                response_output_commitment: None,
            },
        ]];
        let upstream = Arc::new(ScriptedStream {
            scripts: Mutex::new(scripts.into()),
        });
        let parts = collect(
            loop_()
                .run_stream(&base_prompt(), &tool_ctx(), upstream)
                .await
                .unwrap(),
        )
        .await;

        let usage = parts
            .iter()
            .rev()
            .find_map(|p| match p {
                StreamPart::Usage { usage } => Some(usage),
                _ => None,
            })
            .expect("a consolidated Usage part is emitted");
        assert_eq!(usage.prompt_tokens, 7);
        assert_eq!(usage.completion_tokens, 3);
    }

    #[tokio::test]
    async fn deduplicates_cumulative_usage_within_one_upstream_turn() {
        // Some OpenAI-compatible providers emit a cumulative usage snapshot
        // with the finish chunk and then an enriched trailing snapshot. The
        // server-tool stitcher must select one snapshot for this turn, while
        // retaining details that exist only on the authoritative final frame.
        let scripts = vec![vec![
            StreamPart::Usage {
                usage: Usage {
                    prompt_tokens: 5_140,
                    completion_tokens: 61,
                    ..Default::default()
                },
            },
            StreamPart::Usage {
                usage: Usage {
                    prompt_tokens: 5_140,
                    completion_tokens: 61,
                    cache_read_tokens: 4_608,
                    ..Default::default()
                },
            },
            StreamPart::Finish {
                reason: FinishReason::Stop,
            },
        ]];
        let upstream = Arc::new(ScriptedStream {
            scripts: Mutex::new(scripts.into()),
        });
        let parts = collect(
            loop_()
                .run_stream(&base_prompt(), &tool_ctx(), upstream)
                .await
                .unwrap(),
        )
        .await;

        let usage = parts
            .iter()
            .rev()
            .find_map(|part| match part {
                StreamPart::Usage { usage } => Some(usage),
                _ => None,
            })
            .expect("one consolidated usage part is emitted");
        assert_eq!(usage.prompt_tokens, 5_140);
        assert_eq!(usage.completion_tokens, 61);
        assert_eq!(usage.cache_read_tokens, 4_608);
    }

    #[tokio::test]
    async fn sums_selected_usage_across_real_tool_rounds() {
        let scripts = vec![
            vec![
                StreamPart::Usage {
                    usage: Usage {
                        prompt_tokens: 10,
                        completion_tokens: 2,
                        ..Default::default()
                    },
                },
                StreamPart::Usage {
                    usage: Usage {
                        prompt_tokens: 10,
                        completion_tokens: 3,
                        ..Default::default()
                    },
                },
                StreamPart::ToolCallDelta {
                    id: "c1".into(),
                    name: Some("search".into()),
                    arguments: "{}".into(),
                    provider_metadata: Default::default(),
                },
                StreamPart::Finish {
                    reason: FinishReason::ToolCalls,
                },
            ],
            vec![
                StreamPart::Usage {
                    usage: Usage {
                        prompt_tokens: 20,
                        completion_tokens: 4,
                        ..Default::default()
                    },
                },
                StreamPart::Usage {
                    usage: Usage {
                        prompt_tokens: 20,
                        completion_tokens: 5,
                        cache_read_tokens: 8,
                        ..Default::default()
                    },
                },
                StreamPart::Finish {
                    reason: FinishReason::Stop,
                },
            ],
        ];
        let upstream = Arc::new(ScriptedStream {
            scripts: Mutex::new(scripts.into()),
        });
        let parts = collect(
            loop_()
                .run_stream(&base_prompt(), &tool_ctx(), upstream)
                .await
                .unwrap(),
        )
        .await;

        let usage = parts
            .iter()
            .rev()
            .find_map(|part| match part {
                StreamPart::Usage { usage } => Some(usage),
                _ => None,
            })
            .expect("one cross-round usage total is emitted");
        assert_eq!(usage.prompt_tokens, 30);
        assert_eq!(usage.completion_tokens, 8);
        assert_eq!(usage.cache_read_tokens, 8);
    }
}
