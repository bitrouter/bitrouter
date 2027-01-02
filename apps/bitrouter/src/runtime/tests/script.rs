//! Scripted models and tools, and short forms of what they do.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Poll;

use async_trait::async_trait;
use bitrouter_ai::types::{
    Content, FinishReason, GenerationParams, Message, Prompt, ProviderMetadata, Role, StreamPart,
    ToolResultOutput, Usage, UsageOrigin,
};
use futures::{StreamExt, channel::mpsc};
use tokio::sync::oneshot;

use super::journal::MemoryJournal;
use crate::runtime::engine::{Engine, EngineConfig, Limits, Seed, Start};
use crate::runtime::error::RuntimeError;
use crate::runtime::event::TurnEvent;
use crate::runtime::history::HistoryPolicy;
use crate::runtime::model::{HostError, Model, ModelEvent, ModelReply, ModelRequest, ModelStream};
use crate::runtime::tool::{CallContext, Tool, ToolCall, ToolSpec, Toolbox};
use crate::runtime::turn::Turn;

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One item of a scripted reply.
type Item = Result<ModelEvent, HostError>;

/// What the model does with one request.
pub(super) enum Answer {
    /// Open and stream these items.
    Stream(Vec<Item>),
    /// The same, but each step waits for [`ScriptedModel::go_on`].
    Paced(Vec<Item>),
    /// Open and stream what the test sends, until the sender is dropped.
    Live(mpsc::UnboundedReceiver<Item>),
    /// Refuse the request with this text.
    Refuse(&'static str),
    /// Never open.
    Hang,
}

/// The sender of an [`Answer::Live`].
pub(super) type LiveReply = mpsc::UnboundedSender<Item>;

/// A reply that the test writes while the turn runs.
pub(super) fn live() -> (LiveReply, Answer) {
    let (sender, receiver) = mpsc::unbounded();
    (sender, Answer::Live(receiver))
}

/// The usage of every scripted reply.
pub(super) fn step_usage() -> Usage {
    Usage {
        prompt_tokens: 10,
        completion_tokens: 1,
        origin: UsageOrigin::ProviderReported,
        ..Usage::default()
    }
}

pub(super) fn reply(content: Vec<Content>, finish_reason: FinishReason) -> ModelReply {
    ModelReply {
        content,
        finish_reason: Some(finish_reason),
        complete: true,
        usage: Some(step_usage()),
        replaced: None,
    }
}

pub(super) fn text_content(text: &str) -> Content {
    Content::Text {
        text: text.to_owned(),
        provider_metadata: ProviderMetadata::new(),
    }
}

pub(super) fn call_content(id: &str, name: &str) -> Content {
    Content::ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments: "{}".to_owned(),
        provider_executed: false,
        dynamic: false,
        provider_metadata: ProviderMetadata::new(),
    }
}

pub(super) fn result_content(id: &str, text: &str) -> Content {
    Content::ToolResult {
        call_id: id.to_owned(),
        tool_name: None,
        output: output(text),
        dynamic: false,
        provider_metadata: ProviderMetadata::new(),
    }
}

pub(super) fn output(text: &str) -> ToolResultOutput {
    ToolResultOutput::Text {
        value: text.to_owned(),
    }
}

/// The request ends with this reply and nothing before it.
pub(super) fn whole(reply: ModelReply) -> Answer {
    Answer::Stream(vec![Ok(ModelEvent::Reply(reply))])
}

pub(super) fn delta(text: &str) -> ModelEvent {
    ModelEvent::Part(StreamPart::TextDelta {
        text: text.to_owned(),
    })
}

/// A streamed answer without calls.
pub(super) fn says(text: &str) -> Answer {
    Answer::Stream(vec![
        Ok(delta(text)),
        Ok(ModelEvent::Reply(reply(
            vec![text_content(text)],
            FinishReason::Stop,
        ))),
    ])
}

/// A reply with these calls, each an ID and the name of a tool.
pub(super) fn calls(calls: &[(&str, &str)]) -> Answer {
    let content = calls
        .iter()
        .map(|(id, name)| call_content(id, name))
        .collect();
    whole(reply(content, FinishReason::ToolCalls))
}

/// Decides what the model does with a request.
type Script = Box<dyn FnMut(&ModelRequest) -> Answer + Send>;

/// Answers requests as its script says and keeps them.
pub(super) struct ScriptedModel {
    script: Mutex<Script>,
    requests: Mutex<Vec<ModelRequest>>,
    paced: Mutex<Option<Paced>>,
}

/// A reply that waits for the test.
struct Paced {
    /// Present until the request is open.
    opens: Option<oneshot::Sender<()>>,
    sender: LiveReply,
    items: VecDeque<Item>,
}

impl ScriptedModel {
    /// Let the last request go one step on, if it waits for that: open, send
    /// the next item, or end.
    pub(super) fn go_on(&self) -> bool {
        let mut paced = lock(&self.paced);
        let Some(reply) = paced.as_mut().filter(|reply| !reply.is_dropped()) else {
            return false;
        };
        if let Some(opens) = reply.opens.take() {
            return opens.send(()).is_ok();
        }
        match reply.items.pop_front() {
            Some(item) => reply.sender.unbounded_send(item).is_ok(),
            None => paced.take().is_some(),
        }
    }

    pub(super) fn requests(&self) -> Vec<ModelRequest> {
        self.requests_after(0)
    }

    /// The requests after the first `count`.
    pub(super) fn requests_after(&self, count: usize) -> Vec<ModelRequest> {
        lock(&self.requests).iter().skip(count).cloned().collect()
    }

    /// The history that each request carried.
    pub(super) fn histories(&self) -> Vec<Vec<String>> {
        self.requests()
            .iter()
            .map(|request| outline(&request.prompt.messages))
            .collect()
    }
}

#[async_trait]
impl Model for ScriptedModel {
    async fn open(&self, request: ModelRequest) -> Result<ModelStream, HostError> {
        let answer = (lock(&self.script))(&request);
        lock(&self.requests).push(request);
        match answer {
            Answer::Stream(items) => Ok(futures::stream::iter(items).boxed()),
            Answer::Paced(items) => {
                let (opens, opened) = oneshot::channel();
                let (sender, receiver) = mpsc::unbounded();
                *lock(&self.paced) = Some(Paced {
                    opens: Some(opens),
                    sender,
                    items: items.into(),
                });
                opened.await?;
                Ok(receiver.boxed())
            }
            Answer::Live(items) => Ok(items.boxed()),
            Answer::Refuse(text) => Err(text.into()),
            Answer::Hang => std::future::pending().await,
        }
    }
}

impl Paced {
    /// Whether the runtime has given the request up.
    fn is_dropped(&self) -> bool {
        self.opens
            .as_ref()
            .map_or_else(|| self.sender.is_closed(), oneshot::Sender::is_closed)
    }
}

/// The tools of every test:
///
/// | Name | Effect | Answers |
/// | --- | --- | --- |
/// | `read` | none | at once |
/// | `write` | each time it runs | at once |
/// | `put` | once, however often it runs | at once |
/// | `mail` | none, it only waits | at once, what it waits for is there |
/// | `ask` | none, it only waits | when the test says so |
/// | `order` | each time it runs, and then it waits | when the test says so |
///
/// With `slow_` in front, the first three answer when the test says so, too.
#[derive(Default)]
pub(super) struct ScriptedTools {
    log: Arc<ToolLog>,
}

#[derive(Default)]
struct ToolLog {
    started: Mutex<Vec<(ToolCall, CallContext)>>,
    held: Mutex<BTreeMap<String, oneshot::Sender<ToolResultOutput>>>,
}

struct ScriptedTool {
    spec: ToolSpec,
    held: bool,
    log: Arc<ToolLog>,
}

impl ScriptedTools {
    /// The IDs of all calls that ran, in the order in which they started.
    pub(super) fn started(&self) -> Vec<String> {
        lock(&self.log.started)
            .iter()
            .map(|(call, _)| call.id.clone())
            .collect()
    }

    /// The calls whose effect happened more than once.
    pub(super) fn repeated_effects(&self) -> Vec<String> {
        let mut once = BTreeSet::new();
        lock(&self.log.started)
            .iter()
            .filter(|(call, _)| call.name.ends_with("write") && !once.insert(&call.id))
            .map(|(call, _)| call.id.clone())
            .collect()
    }

    /// What the call `id` got to know when it last started.
    pub(super) fn context(&self, id: &str) -> Result<CallContext, HostError> {
        lock(&self.log.started)
            .iter()
            .rev()
            .find(|(call, _)| call.id == id)
            .map(|(_, context)| context.clone())
            .ok_or_else(|| format!("the call {id} did not run").into())
    }

    /// Let a slow call return.
    pub(super) fn finish(&self, id: &str, text: &str) -> Result<(), HostError> {
        lock(&self.log.held)
            .remove(id)
            .and_then(|held| held.send(output(text)).ok())
            .ok_or_else(|| format!("the call {id} does not run").into())
    }

    /// The slow calls whose futures still exist.
    pub(super) fn running(&self) -> Vec<String> {
        lock(&self.log.held)
            .iter()
            .filter(|(_, held)| !held.is_closed())
            .map(|(id, _)| id.clone())
            .collect()
    }
}

impl Toolbox for ScriptedTools {
    fn resolve(&self, call: &ToolCall) -> Option<Arc<dyn Tool>> {
        let quick = call.name.strip_prefix("slow_");
        let spec = match quick.unwrap_or(&call.name) {
            "read" => ToolSpec::reader(),
            "write" => ToolSpec::effect(),
            "put" => ToolSpec {
                idempotent: true,
                writes: true,
                waits: false,
            },
            "mail" | "ask" => ToolSpec::waiting(),
            "order" => ToolSpec {
                waits: true,
                ..ToolSpec::effect()
            },
            _ => return None,
        };
        let held = quick.is_some() || ["ask", "order"].contains(&call.name.as_str());
        Some(Arc::new(ScriptedTool {
            spec,
            held,
            log: Arc::clone(&self.log),
        }))
    }
}

#[async_trait]
impl Tool for ScriptedTool {
    fn spec(&self) -> ToolSpec {
        self.spec
    }

    async fn call(&self, call: ToolCall, context: CallContext) -> ToolResultOutput {
        let id = call.id.clone();
        lock(&self.log.started).push((call, context));
        if !self.held {
            return output("ok");
        }
        let (sender, receiver) = oneshot::channel();
        lock(&self.log.held).insert(id, sender);
        receiver.await.unwrap_or_else(|_| output("gone"))
    }
}

/// Everything an engine needs from its host.
pub(super) struct Host {
    pub(super) model: Arc<ScriptedModel>,
    pub(super) tools: Arc<ScriptedTools>,
    pub(super) limits: Limits,
    pub(super) history: Option<Arc<dyn HistoryPolicy>>,
}

impl Host {
    /// A model that gives these answers in order.
    pub(super) fn new(script: impl IntoIterator<Item = Answer>) -> Self {
        let mut script: VecDeque<Answer> = script.into_iter().collect();
        Self::answering(move |_| {
            script
                .pop_front()
                .unwrap_or(Answer::Refuse("the script has no answer for this request"))
        })
    }

    /// A model that answers what it is asked.
    pub(super) fn answering(script: impl FnMut(&ModelRequest) -> Answer + Send + 'static) -> Self {
        Self {
            model: Arc::new(ScriptedModel {
                script: Mutex::new(Box::new(script)),
                requests: Mutex::default(),
                paced: Mutex::default(),
            }),
            tools: Arc::default(),
            limits: Limits::default(),
            history: None,
        }
    }

    pub(super) fn config(&self) -> EngineConfig {
        EngineConfig {
            conversation_id: "conversation".to_owned(),
            settings: settings(),
            model: self.model.clone(),
            toolbox: self.tools.clone(),
            limits: self.limits,
            history: self.history.clone(),
        }
    }

    /// An engine with an empty conversation that is not stored.
    pub(super) async fn engine(&self) -> Result<Engine, RuntimeError> {
        self.engine_from(Seed::default()).await
    }

    /// An engine with this conversation, which is not stored.
    pub(super) async fn engine_from(&self, seed: Seed) -> Result<Engine, RuntimeError> {
        let (engine, _) = Engine::open(self.config(), Start::Messages(seed)).await?;
        Ok(engine)
    }

    /// An engine on this journal.
    pub(super) async fn engine_on(&self, journal: &MemoryJournal) -> Result<Engine, RuntimeError> {
        let start = Start::Journal {
            journal: Arc::new(journal.clone()),
            seed: None,
        };
        let (engine, _) = Engine::open(self.config(), start).await?;
        Ok(engine)
    }
}

pub(super) fn settings() -> Prompt {
    Prompt {
        model: "scripted".to_owned(),
        system: None,
        system_provider_metadata: ProviderMetadata::new(),
        messages: Vec::new(),
        tools: Vec::new(),
        tool_choice: None,
        params: GenerationParams::default(),
        response_format: None,
        stream: true,
    }
}

pub(super) fn user(text: &str) -> Message {
    Message::text(Role::User, text)
}

pub(super) fn message(role: Role, content: Vec<Content>) -> Message {
    Message {
        role,
        content,
        prefix: None,
    }
}

/// Poll the turn until it waits for something or its stream has ended.
pub(super) async fn until_it_waits(turn: &mut Turn) -> Vec<Result<TurnEvent, RuntimeError>> {
    let mut items = Vec::new();
    // A long run of ready work must not look like waiting.
    while let Poll::Ready(Some(item)) = futures::poll!(tokio::task::unconstrained(turn.next())) {
        items.push(item);
    }
    items
}

/// Like [`until_it_waits`], with the events in short form.
pub(super) async fn settle(turn: &mut Turn) -> Result<Vec<String>, RuntimeError> {
    until_it_waits(turn)
        .await
        .into_iter()
        .map(|item| item.map(|event| event_line(&event)))
        .collect()
}

/// Poll the turn to its end. Returns the events in short form, and the error
/// it ended with.
pub(super) async fn drain(turn: &mut Turn) -> (Vec<String>, Option<RuntimeError>) {
    let mut events = Vec::new();
    while let Some(item) = turn.next().await {
        match item {
            Ok(event) => events.push(event_line(&event)),
            Err(error) => return (events, Some(error)),
        }
    }
    (events, None)
}

/// Poll the turn to an end without an error.
pub(super) async fn finish(turn: &mut Turn) -> Result<Vec<String>, RuntimeError> {
    let (events, error) = drain(turn).await;
    error.map_or(Ok(events), Err)
}

pub(super) fn event_line(event: &TurnEvent) -> String {
    match event {
        TurnEvent::Model(StreamPart::TextDelta { text }) => format!("text {text}"),
        TurnEvent::Model(part) => format!("part {part:?}"),
        TurnEvent::StepEnd { step, .. } => format!("step {step}"),
        TurnEvent::ToolStart { call, rerun, .. } if *rerun => format!("start {} again", call.id),
        TurnEvent::ToolStart { call, .. } => format!("start {}", call.id),
        TurnEvent::ToolEnd { call_id, output } => format!("end {call_id} = {}", value(output)),
        TurnEvent::Input { id, .. } => format!("input {id}"),
        TurnEvent::HistoryReplaced { messages } => format!("replaced by {}", messages.len()),
    }
}

/// A conversation in short form, one line per message.
pub(super) fn outline(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .map(|message| {
            let role = match message.role {
                Role::Assistant => "assistant",
                Role::Tool => "tool",
                Role::User => "user",
                _ => "other",
            };
            let parts: Vec<String> = message
                .content
                .iter()
                .map(|part| match part {
                    Content::Text { text, .. } => text.clone(),
                    Content::ToolCall { id, .. } => format!("call {id}"),
                    Content::ToolResult {
                        call_id, output, ..
                    } => format!("{call_id} = {}", value(output)),
                    part => format!("{part:?}"),
                })
                .collect();
            format!("{role}: {}", parts.join(", "))
        })
        .collect()
}

fn value(output: &ToolResultOutput) -> String {
    match output {
        ToolResultOutput::Text { value } => value.clone(),
        ToolResultOutput::ErrorText { value } => format!("error: {value}"),
        output => format!("{output:?}"),
    }
}
