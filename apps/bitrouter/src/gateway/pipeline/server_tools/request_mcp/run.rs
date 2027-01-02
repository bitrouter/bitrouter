//! The turns of a request with MCP.
//!
//! A reply holds every turn. The model's calls of MCP tools are replaced by
//! what the client may see of them, and the turn goes back to the model with
//! the results until it stops calling tools.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::pin::{Pin, pin};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Instant;

use bitrouter_ai::types::{
    Content, FinishReason, Message, Prompt, ProviderMetadata, Role, ServerToolCall, ServerToolKind,
    ServerToolStatus, StreamPart, Tool, ToolCallBoundary, ToolChoice, ToolResultOutput, Usage,
};
use futures::future::join_all;
use futures::stream::FuturesOrdered;
use futures::{Stream, StreamExt};
use serde_json::Value;

use super::declare::{Access, ToolDefinition};
use super::history::fill;
use super::names::{server_marker, tool_name};
use super::wire::{Call, Outcome, Wire};
use super::{Session, TOOL_TIMEOUT, TOTAL_TIMEOUT, declare_used, function, refuse};
use crate::gateway::error::{BitrouterError, Result};
use crate::gateway::mcp::request::Failure;
use crate::gateway::model::stream::collect::collect_generate;
use crate::gateway::pipeline::executor::StreamPartStream;
use crate::gateway::pipeline::resumption::drop_used_token;
use crate::gateway::pipeline::server_tools::classify::{RouterCall, permits_tool_execution};
use crate::gateway::pipeline::server_tools::loop_controller::{
    ServerToolLoop, ServerToolLoopOutcome, UpstreamTurn, add_usage, record_provider_calls,
};
use crate::gateway::pipeline::server_tools::stream::{
    UpstreamStream, cumulative_usage, merge_error_usage,
};
use crate::gateway::pipeline::server_tools::toolset::ToolContext;
use crate::gateway::pipeline::stream::UsageAccumulator;

/// The tools the gateway runs for other reasons, if it has any.
pub(crate) type RouterTools = Option<(Arc<ServerToolLoop>, ToolContext)>;

/// A tool a declared server has.
struct Target {
    server: usize,
    tool: String,
    access: Access,
}

struct Run {
    session: Arc<Session>,
    router: RouterTools,
    router_tools: BTreeSet<String>,
    targets: HashMap<String, Target>,
    /// Every tool whose calls and results come from the gateway.
    owned: BTreeSet<String>,
    /// What the model gets next.
    prompt: Prompt,
    /// Call ids in use. Some upstreams count from the start in each turn.
    ids: HashSet<String>,
    started: Instant,
    rounds: u32,
    calls: u64,
    /// The model must answer without another call.
    last: bool,
}

/// One call of a turn.
struct Planned {
    id: String,
    action: Action,
}

enum Action {
    /// The call is the client's.
    HandBack,
    /// Nobody gets the call.
    Drop,
    Router(RouterCall),
    Mcp {
        server: usize,
        call: Call,
    },
    /// The model called a tool that it may not use.
    Forbidden(Call),
    Ask(Call),
    /// A later request runs the call, along with the client's own results.
    Defer {
        call: Call,
        ask: bool,
    },
}

struct Plan {
    calls: Vec<Planned>,
    /// Why the reply ends after this turn. `None` means it goes on.
    finish: Option<FinishReason>,
}

/// A call that ran.
struct Finished {
    id: String,
    name: String,
    output: ToolResultOutput,
    failed: bool,
    /// What the client sees. Only an MCP call has it.
    item: Option<Value>,
}

/// A piece of an upstream turn, in order.
enum Piece<T> {
    Part(T),
    /// A call, or a fragment of one, by its position among the calls.
    Call(usize, T),
}

/// A piece of the reply.
enum Shown<T> {
    Part(T),
    Item(Value),
    RouterCall(RouterCall),
    RouterResult {
        id: String,
        name: String,
        output: ToolResultOutput,
    },
}

impl Run {
    /// Learn the tools, run the calls that were just approved, and return the
    /// items that the reply starts with.
    async fn open(
        session: Arc<Session>,
        router: RouterTools,
        base: &Prompt,
    ) -> Result<(Self, Vec<Value>)> {
        let (prompt, router_tools) = match &router {
            Some((tools, ctx)) => tools.inject(base, ctx).await?,
            None => (base.clone(), BTreeSet::new()),
        };
        let mut run = Self {
            ids: prompt
                .messages
                .iter()
                .flat_map(|message| &message.content)
                .filter_map(|content| match content {
                    Content::ToolCall { id, .. } => Some(id.clone()),
                    _ => None,
                })
                .collect(),
            owned: &router_tools | &session.history.names,
            last: session.max_calls == Some(0),
            session,
            router,
            router_tools,
            targets: HashMap::new(),
            prompt,
            started: Instant::now(),
            rounds: 0,
            calls: 0,
        };
        let mut items = run.define_tools().await?;
        items.extend(run.run_approved().await);
        if run.last {
            run.prompt.tool_choice = Some(ToolChoice::None);
        }
        Ok((run, items))
    }

    async fn define_tools(&mut self) -> Result<Vec<Value>> {
        let session = Arc::clone(&self.session);
        let lists = join_all(
            session
                .servers
                .iter()
                .enumerate()
                .map(|(index, _)| session.tools_of(index)),
        )
        .await;
        let mut items = Vec::new();
        let mut functions = Vec::new();
        for (index, (server, list)) in session.servers.iter().zip(lists).enumerate() {
            let (tools, asked) = list?;
            let access: Vec<(ToolDefinition, Access)> = tools
                .into_iter()
                .map(|tool| {
                    let access = server.policy.access(&tool);
                    (tool, access)
                })
                .collect();
            if asked {
                let listed: Vec<&ToolDefinition> = access
                    .iter()
                    .filter(|(_, access)| {
                        session.wire != Wire::Responses || *access != Access::Hidden
                    })
                    .map(|(tool, _)| tool)
                    .collect();
                items.extend(session.wire.listing(&server.label, &listed));
            }
            let mut offered = Vec::new();
            for (tool, access) in access {
                let name = tool_name(&server.label, &tool.name);
                if access != Access::Hidden && !self.targets.contains_key(&name) {
                    offered.push(function(name.clone(), &tool, server.description.as_deref()));
                }
                self.targets.entry(name).or_insert(Target {
                    server: index,
                    tool: tool.name,
                    access,
                });
            }
            if let (
                Some(cache_control),
                Some(Tool::Function {
                    provider_metadata, ..
                }),
            ) = (&server.cache_control, offered.last_mut())
            {
                bitrouter_ai::types::set_provider_metadata(
                    provider_metadata,
                    "anthropic",
                    "cacheControl",
                    cache_control.clone(),
                );
            }
            functions.push((server_marker(&server.label), offered));
        }
        if let Some(name) = self
            .prompt
            .tools
            .iter()
            .map(Tool::name)
            .find(|name| self.targets.contains_key(*name))
        {
            return Err(refuse(format!(
                "the tool name '{name}' belongs to an MCP tool"
            )));
        }
        let tools = std::mem::take(&mut self.prompt.tools);
        for tool in tools {
            match functions
                .iter_mut()
                .find(|(marker, _)| marker == tool.name())
            {
                Some((_, offered)) => self.prompt.tools.append(offered),
                None => self.prompt.tools.push(tool),
            }
        }
        if self.prompt.tools.is_empty() {
            self.prompt.tool_choice = None;
        }
        declare_used(&mut self.prompt, &session.history);
        self.owned.extend(self.targets.keys().cloned());
        Ok(items)
    }

    /// Run what the client has just approved.
    async fn run_approved(&mut self) -> Vec<Value> {
        let session = Arc::clone(&self.session);
        let calls = session.history.pending.iter().map(|call| async {
            let server = session
                .servers
                .iter()
                .position(|server| server.label == call.server);
            let outcome = session.call(server, call).await;
            session.wire.finished(call, &outcome)
        });
        let items = join_all(calls).await;
        for (call, item) in session.history.pending.iter().zip(&items) {
            fill(&mut self.prompt.messages, &call.id, || {
                session.wire.output(item)
            });
        }
        items
    }

    /// Decide about every call of a turn. Ids that are in use are replaced.
    fn plan(
        &mut self,
        content: &mut [Content],
        finish: Option<&FinishReason>,
        complete: bool,
    ) -> Plan {
        let wire = self.session.wire;
        let usable = complete
            && permits_tool_execution(finish)
            && !self.last
            && self.prompt.tool_choice != Some(ToolChoice::None);
        let mut calls = Vec::new();
        let mut run = 0u64;
        for part in content {
            let Content::ToolCall {
                id,
                name,
                arguments,
                provider_executed: false,
                ..
            } = part
            else {
                continue;
            };
            *id = self.unused_id(id);
            let target = self.targets.get(name);
            let action = if name.is_empty() || (!usable && (target.is_some())) {
                Action::Drop
            } else if let Some(target) = target {
                let call = Call {
                    id: id.clone(),
                    server: self
                        .session
                        .servers
                        .get(target.server)
                        .map_or_else(String::new, |server| server.label.clone()),
                    tool: target.tool.clone(),
                    arguments: arguments.clone(),
                    approval: None,
                };
                match target.access {
                    Access::Hidden => Action::Forbidden(call),
                    Access::Ask => Action::Ask(call),
                    Access::Run => {
                        run += 1;
                        let limit = self.session.max_calls.unwrap_or(u64::MAX);
                        if self.calls.saturating_add(run) > limit {
                            Action::Drop
                        } else {
                            Action::Mcp {
                                server: target.server,
                                call,
                            }
                        }
                    }
                }
            } else if self.router_tools.contains(name) {
                if usable {
                    Action::Router(RouterCall {
                        id: id.clone(),
                        name: name.clone(),
                        arguments: arguments.clone(),
                    })
                } else {
                    Action::Drop
                }
            } else {
                Action::HandBack
            };
            calls.push(Planned {
                id: id.clone(),
                action,
            });
        }
        let has = |matches: fn(&Action) -> bool| calls.iter().any(|call| matches(&call.action));
        let client = has(|action| matches!(action, Action::HandBack));
        let ask = has(|action| matches!(action, Action::Ask(_)));
        let runs = has(|action| {
            matches!(
                action,
                Action::Mcp { .. } | Action::Router(_) | Action::Forbidden(_)
            )
        });
        let finish = if client && usable {
            Some(FinishReason::ToolCalls)
        } else if ask {
            Some(match wire {
                Wire::Responses => FinishReason::Stop,
                Wire::Messages { .. } => FinishReason::ToolCalls,
            })
        } else if runs {
            None
        } else {
            Some(match finish {
                Some(FinishReason::ToolCalls) if !client => FinishReason::Stop,
                Some(finish) => finish.clone(),
                None => FinishReason::Stop,
            })
        };
        for call in &mut calls {
            call.action = match std::mem::replace(&mut call.action, Action::Drop) {
                // The client answers a mixed turn with results of its own
                // tools, and a Messages turn has all its results in one place.
                Action::Mcp { call, .. } if client && wire != Wire::Responses => {
                    Action::Defer { call, ask: false }
                }
                Action::Ask(call) if client && wire != Wire::Responses => {
                    Action::Defer { call, ask: true }
                }
                // Nobody would send the result of a router tool again.
                Action::Router(_) if client => Action::HandBack,
                Action::Router(_) if ask => Action::Drop,
                action => action,
            };
        }
        Plan { calls, finish }
    }

    fn unused_id(&mut self, id: &str) -> String {
        let base = if id.is_empty() { "call" } else { id };
        let mut unused = base.to_owned();
        let mut count = 1u64;
        while !self.ids.insert(unused.clone()) {
            count += 1;
            unused = format!("{base}_{count}");
        }
        unused
    }

    /// Start the calls that run now. Results come in the order of the calls.
    fn start(&self, plan: &Plan) -> FuturesOrdered<Pin<Box<dyn Future<Output = Finished> + Send>>> {
        let mut running: FuturesOrdered<Pin<Box<dyn Future<Output = Finished> + Send>>> =
            FuturesOrdered::new();
        for planned in &plan.calls {
            match &planned.action {
                Action::Mcp { server, call } => {
                    let (session, server, call) =
                        (Arc::clone(&self.session), *server, call.clone());
                    running.push_back(Box::pin(async move {
                        let outcome = session.call(Some(server), &call).await;
                        session.finish(&call, &outcome)
                    }));
                }
                Action::Forbidden(call) => {
                    let finished = self.session.finish(
                        call,
                        &Outcome::Failed(Failure::Refused("The tool is not enabled".into())),
                    );
                    running.push_back(Box::pin(async move { finished }));
                }
                Action::Router(call) => {
                    let (router, call) = (self.router.clone(), call.clone());
                    running.push_back(Box::pin(async move {
                        let (output, failed) = match &router {
                            Some((tools, ctx)) => tools.call_one(&call, ctx).await,
                            None => (
                                ToolResultOutput::ErrorText {
                                    value: "The tool is not available".into(),
                                },
                                true,
                            ),
                        };
                        Finished {
                            id: call.id,
                            name: call.name,
                            output,
                            failed,
                            item: None,
                        }
                    }));
                }
                _ => {}
            }
        }
        running
    }

    /// The reply's view of a turn. Runs the calls and adds them to `finished`.
    fn show<'a, T: Send + 'a>(
        &'a self,
        plan: &'a Plan,
        pieces: Vec<Piece<T>>,
        finished: &'a mut Vec<Finished>,
    ) -> impl Stream<Item = Shown<T>> + Send + 'a {
        let wire = self.session.wire;
        async_stream::stream! {
            let mut running = self.start(plan);
            let mut shown = HashSet::new();
            for piece in pieces {
                let (index, part) = match piece {
                    Piece::Part(part) => {
                        yield Shown::Part(part);
                        continue;
                    }
                    Piece::Call(index, part) => (index, part),
                };
                let Some(planned) = plan.calls.get(index) else {
                    continue;
                };
                if matches!(planned.action, Action::HandBack) {
                    yield Shown::Part(part);
                    continue;
                }
                if !shown.insert(index) {
                    continue;
                }
                match &planned.action {
                    Action::HandBack | Action::Drop => {}
                    Action::Ask(call) | Action::Defer { call, ask: true } => {
                        yield Shown::Item(wire.approval_request(call));
                    }
                    Action::Defer { call, ask: false } => {
                        if let Some(item) = wire.started(call) {
                            yield Shown::Item(item);
                        }
                    }
                    Action::Router(call) => {
                        yield Shown::RouterCall(call.clone());
                        // A Messages result follows all the calls of its turn.
                        if wire == Wire::Responses
                            && let Some(done) = running.next().await
                        {
                            yield show_result(&done);
                            finished.push(done);
                        }
                    }
                    Action::Mcp { call, .. } | Action::Forbidden(call) => {
                        if let Some(item) = wire.started(call) {
                            yield Shown::Item(item);
                        } else if let Some(done) = running.next().await {
                            yield show_result(&done);
                            finished.push(done);
                        }
                    }
                }
            }
            while let Some(done) = running.next().await {
                yield show_result(&done);
                finished.push(done);
            }
        }
    }

    /// Give the turn and its results to the model. Returns a reason when the
    /// reply ends here all the same.
    fn advance(
        &mut self,
        mut content: Vec<Content>,
        plan: &Plan,
        finished: Vec<Finished>,
    ) -> Option<FinishReason> {
        if let Some(finish) = &plan.finish {
            return Some(finish.clone());
        }
        let ran: HashSet<&str> = finished.iter().map(|done| done.id.as_str()).collect();
        content.retain(|part| match part {
            Content::ToolCall {
                id,
                provider_executed: false,
                ..
            } => ran.contains(id.as_str()),
            _ => true,
        });
        self.calls = self.calls.saturating_add(
            plan.calls
                .iter()
                .filter(|call| matches!(call.action, Action::Mcp { .. }))
                .count() as u64,
        );
        let results = finished
            .into_iter()
            .map(|done| Content::ToolResult {
                call_id: done.id,
                tool_name: Some(done.name),
                output: done.output,
                dynamic: false,
                provider_metadata: ProviderMetadata::new(),
            })
            .collect();
        for (role, content) in [(Role::Assistant, content), (Role::Tool, results)] {
            self.prompt.messages.push(Message {
                role,
                content,
                prefix: None,
            });
        }
        drop_used_token(&mut self.prompt);
        // The model has done what the choice asked for.
        if matches!(
            self.prompt.tool_choice,
            Some(ToolChoice::Required | ToolChoice::Tool { .. })
        ) {
            self.prompt.tool_choice = Some(ToolChoice::Auto);
        }
        self.rounds += 1;
        let stopped =
            self.rounds >= self.session.max_rounds || self.started.elapsed() >= TOTAL_TIMEOUT;
        if stopped && self.session.wire != Wire::Responses {
            // The client can send the reply back to go on.
            return Some(FinishReason::Other("pause_turn".into()));
        }
        // Responses has no such state, so the model has to answer now.
        if stopped || self.session.max_calls.is_some_and(|max| self.calls >= max) {
            self.last = true;
            self.prompt.tool_choice = Some(ToolChoice::None);
        }
        None
    }
}

impl Session {
    /// The tools of a server, and whether it was asked for them.
    async fn tools_of(&self, index: usize) -> Result<(Vec<ToolDefinition>, bool)> {
        let Some(server) = self.servers.get(index) else {
            return Ok((Vec::new(), false));
        };
        let known = server
            .tools
            .as_ref()
            .or_else(|| self.history.listings.get(&server.label));
        if let Some(tools) = known {
            return Ok((tools.clone(), false));
        }
        let listed = async {
            let connection = self.connections.get(index, &server.endpoint).await?;
            connection.list().await
        };
        match listed.await {
            Ok(tools) => Ok((
                tools.into_iter().map(ToolDefinition::listed).collect(),
                true,
            )),
            Err(failure) => {
                let message = format!(
                    "Error retrieving tool list from MCP server: '{}'. {failure}",
                    server.label
                );
                Err(match self.wire {
                    Wire::Responses => BitrouterError::ToolServer { message },
                    Wire::Messages { .. } => refuse(message),
                })
            }
        }
    }

    async fn call(&self, server: Option<usize>, call: &Call) -> Outcome {
        let arguments = match call.arguments.trim() {
            "" => Ok(Default::default()),
            arguments => serde_json::from_str(arguments),
        };
        let Ok(arguments) = arguments else {
            return Outcome::Failed(Failure::Refused(
                "The arguments are not a JSON object".into(),
            ));
        };
        let Some((index, server)) =
            server.and_then(|index| Some((index, self.servers.get(index)?)))
        else {
            return Outcome::Failed(Failure::Refused("The server is not declared".into()));
        };
        let called = async {
            let connection = self.connections.get(index, &server.endpoint).await?;
            self.called.0.store(true, Ordering::Relaxed);
            connection.call(&call.tool, arguments).await
        };
        match tokio::time::timeout(TOOL_TIMEOUT, called).await {
            Ok(Ok(result)) => Outcome::Done(result),
            Ok(Err(failure)) => Outcome::Failed(failure),
            Err(_) => Outcome::Failed(Failure::Unreachable("The tool did not finish in time")),
        }
    }

    fn finish(&self, call: &Call, outcome: &Outcome) -> Finished {
        let item = self.wire.finished(call, outcome);
        Finished {
            id: call.id.clone(),
            name: tool_name(&call.server, &call.tool),
            output: self.wire.output(&item),
            failed: outcome.is_error(),
            item: Some(item),
        }
    }
}

fn show_result<T>(done: &Finished) -> Shown<T> {
    match &done.item {
        Some(item) => Shown::Item(item.clone()),
        None => Shown::RouterResult {
            id: done.id.clone(),
            name: done.name.clone(),
            output: done.output.clone(),
        },
    }
}

/// Serve a request whose reply is one JSON document.
pub(crate) async fn run(
    session: Arc<Session>,
    router: RouterTools,
    base: &Prompt,
    upstream: &dyn UpstreamTurn,
) -> Result<ServerToolLoopOutcome> {
    let wire = session.wire;
    let (mut run, items) = Run::open(session, router, base).await?;
    let mut reply: Vec<Content> = items.iter().flat_map(|item| wire.content(item)).collect();
    let mut total: Option<Usage> = None;
    let mut records = Vec::new();
    loop {
        let mut result = upstream.run(&run.prompt, &run.owned).await?;
        let generation = result
            .result
            .generation_mut()
            .ok_or_else(|| BitrouterError::internal("an MCP request needs a generation result"))?;
        if let Some(usage) = &generation.usage {
            add_usage(total.get_or_insert_default(), usage);
        }
        record_provider_calls(&mut records, &generation.content);
        let mut content = std::mem::take(&mut generation.content);
        let plan = run.plan(&mut content, generation.finish_reason.as_ref(), true);
        let mut calls = 0;
        let pieces = content
            .iter()
            .map(|part| match part {
                Content::ToolCall {
                    provider_executed: false,
                    ..
                } => {
                    calls += 1;
                    Piece::Call(calls - 1, part.clone())
                }
                part => Piece::Part(part.clone()),
            })
            .collect();
        let mut finished = Vec::new();
        {
            let mut shown = pin!(run.show(&plan, pieces, &mut finished));
            while let Some(shown) = shown.next().await {
                match shown {
                    Shown::Part(part) => reply.push(part),
                    Shown::Item(item) => reply.extend(wire.content(&item)),
                    // As without MCP: a JSON reply has no router tools in it.
                    Shown::RouterCall(_) | Shown::RouterResult { .. } => {}
                }
            }
        }
        records.extend(finished.iter().map(|done| ServerToolCall {
            name: done.name.clone(),
            kind: ServerToolKind::Router,
            call_id: Some(done.id.clone()),
            status: if done.failed {
                ServerToolStatus::Error
            } else {
                ServerToolStatus::Ok
            },
            result_count: 0,
        }));
        if let Some(finish) = run.advance(content, &plan, finished) {
            generation.content = reply;
            generation.finish_reason = Some(finish);
            if total.is_some() {
                generation.usage = total;
            }
            result.server_tool_calls = records;
            return Ok(ServerToolLoopOutcome {
                result,
                provider_terminal_exposed: false,
            });
        }
    }
}

/// Serve a request whose reply is a stream. The first upstream turn opens
/// before this returns, so its failure keeps its HTTP status.
pub(crate) async fn run_stream(
    session: Arc<Session>,
    router: RouterTools,
    base: &Prompt,
    upstream: Arc<dyn UpstreamStream>,
) -> Result<StreamPartStream> {
    let wire = session.wire;
    let (mut run, items) = Run::open(session, router, base).await?;
    let mut opened = Some(upstream.run(&run.prompt, &run.owned).await?);
    Ok(Box::pin(async_stream::stream! {
        for part in items.iter().flat_map(|item| parts(wire, item)) {
            yield Ok(part);
        }
        let mut total = Usage::default();
        let mut has_usage = false;
        let mut usage_unavailable = false;
        let mut response_started = false;
        loop {
            let mut turn_usage = UsageAccumulator::default();
            if usage_unavailable {
                turn_usage.observe(&StreamPart::UsageUnavailable);
            }
            let turn = match opened.take() {
                Some(turn) => Ok(turn),
                None => upstream.run(&run.prompt, &run.owned).await,
            };
            let mut turn = match turn {
                Ok(turn) => turn,
                Err(mut error) => {
                    if let Some(usage) = merge_error_usage(&mut error, &total, has_usage, &mut turn_usage) {
                        yield Ok(StreamPart::Usage { usage });
                    }
                    yield Err(error);
                    return;
                }
            };
            let mut received: Vec<StreamPart> = Vec::new();
            // From the first call on, the order of the turn is kept.
            let mut held: Vec<Piece<StreamPart>> = Vec::new();
            let mut call_ids: Vec<String> = Vec::new();
            let mut finish = None;
            let mut complete = true;
            while let Some(item) = turn.next().await {
                let part = match item {
                    Ok(part) => part,
                    Err(mut error) => {
                        if let Some(usage) = merge_error_usage(&mut error, &total, has_usage, &mut turn_usage) {
                            yield Ok(StreamPart::Usage { usage });
                        }
                        yield Err(error);
                        return;
                    }
                };
                let usage = match &part {
                    StreamPart::Usage { .. } => Some(part.clone()),
                    StreamPart::ResponseCompleted { usage: Some(usage), .. } => {
                        Some(StreamPart::Usage { usage: usage.clone() })
                    }
                    _ => None,
                };
                if let Some(usage) = usage {
                    turn_usage.observe(&usage);
                    if let Some(usage) = cumulative_usage(&total, has_usage, &turn_usage) {
                        yield Ok(StreamPart::Usage { usage });
                    }
                }
                received.push(part.clone());
                match part {
                    StreamPart::Usage { .. } => {}
                    StreamPart::UsageUnavailable => {
                        usage_unavailable = true;
                        turn_usage.observe(&StreamPart::UsageUnavailable);
                        yield Ok(StreamPart::UsageUnavailable);
                    }
                    StreamPart::Finish { reason } => finish = Some(reason),
                    StreamPart::ResponseCompleted { status, finish_reason, .. } => {
                        complete &= status == "completed";
                        finish = Some(finish_reason.unwrap_or(FinishReason::Stop));
                    }
                    // The reply has an id of its own, and positions in an
                    // upstream response mean nothing in it.
                    StreamPart::ResponseStarted { .. } => {
                        if !std::mem::replace(&mut response_started, true) {
                            yield Ok(part);
                        }
                    }
                    StreamPart::ResponsesOutputItemStart { .. }
                    | StreamPart::MessagesResumption { .. } => {}
                    StreamPart::ToolCallDelta { ref id, .. } => {
                        let index = call_ids.iter().position(|call| call == id).unwrap_or_else(|| {
                            call_ids.push(id.clone());
                            call_ids.len() - 1
                        });
                        held.push(Piece::Call(index, part));
                    }
                    StreamPart::ToolCallEnd { ref id, ref boundary } => {
                        complete &= is_complete(boundary);
                        if let Some(index) = call_ids.iter().position(|call| call == id) {
                            held.push(Piece::Call(index, part));
                        }
                    }
                    part if held.is_empty() => yield Ok(part),
                    part => held.push(Piece::Part(part)),
                }
            }
            if let Some(usage) = turn_usage.finalized() {
                add_usage(&mut total, &usage);
                has_usage = true;
            }
            // A turn without a call is the answer, and the client has it.
            let mut content = Vec::new();
            if !held.is_empty() && finish.is_some() {
                let received = futures::stream::iter(received.into_iter().map(Ok::<_, BitrouterError>));
                content = match collect_generate(received).await {
                    Ok(turn) => turn.content,
                    Err(error) => {
                        yield Err(error);
                        return;
                    }
                };
            }
            let plan = run.plan(&mut content, finish.as_ref(), complete);
            for piece in &mut held {
                if let Piece::Call(index, StreamPart::ToolCallDelta { id, .. } | StreamPart::ToolCallEnd { id, .. }) = piece
                    && let Some(planned) = plan.calls.get(*index)
                {
                    id.clone_from(&planned.id);
                }
            }
            let mut finished = Vec::new();
            {
                let mut shown = pin!(run.show(&plan, held, &mut finished));
                while let Some(shown) = shown.next().await {
                    match shown {
                        Shown::Part(part) => yield Ok(part),
                        Shown::Item(item) => {
                            for part in parts(wire, &item) {
                                yield Ok(part);
                            }
                        }
                        Shown::RouterCall(call) => yield Ok(StreamPart::ServerToolCall {
                            id: call.id,
                            name: call.name,
                            arguments: call.arguments,
                            server_name: None,
                            dynamic: true,
                            provider_metadata: ProviderMetadata::new(),
                        }),
                        Shown::RouterResult { id, name, output } => yield Ok(StreamPart::ServerToolResult {
                            call_id: id,
                            tool_name: Some(name),
                            output,
                            dynamic: true,
                            provider_metadata: ProviderMetadata::new(),
                        }),
                    }
                }
            }
            if let Some(reason) = run.advance(content, &plan, finished) {
                if has_usage && !usage_unavailable {
                    yield Ok(StreamPart::Usage { usage: total });
                }
                yield Ok(StreamPart::Finish { reason });
                return;
            }
        }
    }))
}

fn is_complete(boundary: &ToolCallBoundary) -> bool {
    match boundary {
        ToolCallBoundary::MessagesBlock { complete } | ToolCallBoundary::Turn { complete } => {
            *complete
        }
        ToolCallBoundary::ResponsesItem { status, .. } => {
            status.as_deref().is_none_or(|status| status == "completed")
        }
        ToolCallBoundary::Arguments => true,
    }
}

/// The stream parts of a visible MCP item.
fn parts(wire: Wire, item: &Value) -> Vec<StreamPart> {
    wire.content(item)
        .into_iter()
        .filter_map(|content| {
            Some(match content {
                Content::McpToolListing {
                    server_name,
                    tools,
                    provider_metadata,
                } => StreamPart::McpToolListing {
                    server_name,
                    tools,
                    provider_metadata,
                },
                Content::ToolApprovalRequest {
                    approval_id,
                    tool_call_id,
                    provider_metadata,
                } => StreamPart::ToolApprovalRequest {
                    approval_id,
                    tool_call_id,
                    provider_metadata,
                },
                Content::ToolCall {
                    id,
                    name,
                    arguments,
                    dynamic,
                    provider_metadata,
                    ..
                } => StreamPart::ServerToolCall {
                    id,
                    name,
                    arguments,
                    server_name: ["server_label", "server_name"]
                        .iter()
                        .find_map(|field| item[*field].as_str())
                        .map(str::to_owned),
                    dynamic,
                    provider_metadata,
                },
                Content::ToolResult {
                    call_id,
                    tool_name,
                    output,
                    dynamic,
                    provider_metadata,
                } => StreamPart::ServerToolResult {
                    call_id,
                    tool_name,
                    output,
                    dynamic,
                    provider_metadata,
                },
                _ => return None,
            })
        })
        .collect()
}
