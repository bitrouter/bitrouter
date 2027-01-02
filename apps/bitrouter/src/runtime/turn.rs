//! A turn as its host sees it: a stream that does the work while it is polled.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::poll_fn;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use bitrouter_ai::types::{Message, ToolResultOutput};
use futures::future::BoxFuture;
use futures::stream::FuturesUnordered;
use futures::{FutureExt, StreamExt};
use futures_core::Stream;
use tokio_util::sync::CancellationToken;

use super::control::TurnControl;
use super::engine::Limits;
use super::error::RuntimeError;
use super::event::{StopReason, TurnEvent, TurnOutcome};
use super::history::{HistoryView, Replacement};
use super::model::{HostError, ModelEvent, ModelReply, ModelRequest, ModelStream};
use super::record::TurnId;
use super::run::{Call, Launch, Next, Run, Stop};
use super::shared::{Log, Shared};
use super::tool::{CallContext, Resolved, Tool, calls_in};
use super::writer::{Current, Waiting};

/// A running turn.
///
/// The stream yields the events of the turn and ends once its outcome is
/// stored, or with an error as its last item. Polling it drives the requests,
/// the tools and the journal; nothing happens in between.
///
/// Dropping a turn that has not stopped cancels it.
///
/// With a journal, either poll the stream to its end or call
/// [`Engine::close`](super::engine::Engine::close) afterwards, also if a
/// control has stopped the turn. Only that is sure to store how it stopped.
/// Otherwise the next engine takes the turn for an interrupted one.
#[must_use = "a turn only runs while it is polled"]
pub struct Turn {
    shared: Arc<Shared>,
    id: TurnId,
    run: u64,
    /// Stops the work below.
    token: CancellationToken,
    work: Work,
    /// The tools of the calls that have not started, by call ID.
    tools: BTreeMap<String, Arc<dyn Tool>>,
    running: FuturesUnordered<BoxFuture<'static, (String, ToolResultOutput)>>,
    /// The conversation before the calls, once one of them has started.
    conversation: Option<Arc<[Message]>>,
    /// This turn's share of the append under way.
    append: Option<Waiting>,
    ending: Ending,
    /// The events that were left when [`opened`](Self::opened) reported an
    /// error.
    left: VecDeque<TurnEvent>,
    outcome: Option<TurnOutcome>,
}

/// What the turn waits for, besides its tools.
enum Work {
    /// Nothing. `asked` says that the host was asked about the history before
    /// the next request.
    Idle {
        asked: bool,
    },
    Asking(BoxFuture<'static, Result<Option<Replacement>, HostError>>),
    Opening(BoxFuture<'static, Result<ModelStream, HostError>>),
    Reading {
        stream: ModelStream,
        reply: Option<ModelReply>,
    },
}

/// What a stopped turn waits for.
enum Ending {
    /// The record of its end.
    Storing,
    /// The record of an end that this turn only repeats.
    Repeating(BoxFuture<'static, Result<TurnOutcome, RuntimeError>>),
    /// A checkpoint that covers this many bytes of the journal. Tells whether
    /// it was saved.
    Saving(BoxFuture<'static, bool>, u64),
    /// Nothing more.
    Done,
    /// The engine is free for the next turn, and the result is out.
    Over,
}

impl Turn {
    pub(super) fn new(
        shared: Arc<Shared>,
        id: TurnId,
        run: u64,
        token: CancellationToken,
        tools: BTreeMap<String, Arc<dyn Tool>>,
    ) -> Self {
        Self {
            shared,
            id,
            run,
            token,
            work: Work::Idle { asked: false },
            tools,
            running: FuturesUnordered::new(),
            conversation: None,
            append: None,
            ending: Ending::Storing,
            left: VecDeque::new(),
            outcome: None,
        }
    }

    /// A turn that ended earlier, at the latest with the record `seq`. Its
    /// controls belong to no run.
    ///
    /// The record of a turn that was dropped can still be on its way.
    pub(super) fn ended(shared: Arc<Shared>, id: TurnId, outcome: TurnOutcome, seq: u64) -> Self {
        let waits = Arc::clone(&shared);
        let repeating = async move {
            waits.stored(seq).await?;
            Ok(outcome)
        };
        let mut turn = Self::new(shared, id, 0, CancellationToken::new(), BTreeMap::new());
        turn.ending = Ending::Repeating(repeating.boxed());
        turn
    }

    /// Whether the run that the engine holds is the one of this turn.
    fn has_run(&self) -> bool {
        !matches!(self.ending, Ending::Repeating(_) | Ending::Over)
    }

    /// The ID of the turn.
    pub fn id(&self) -> &TurnId {
        &self.id
    }

    /// The controls of the turn.
    pub fn control(&self) -> TurnControl {
        TurnControl::new(Arc::clone(&self.shared), self.run)
    }

    /// How the turn stopped, once its stream has ended without an error.
    pub fn outcome(&self) -> Option<&TurnOutcome> {
        self.outcome.as_ref()
    }

    /// Drive the turn until its first request is open, a tool has started, or
    /// it has stopped, so that a host can answer a failure before it has
    /// started its own response.
    ///
    /// The stream still yields every event. It does not repeat an error that
    /// this has returned.
    pub async fn opened(&mut self) -> Result<(), RuntimeError> {
        poll_fn(|cx| self.poll_opened(cx)).await
    }

    fn poll_opened(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), RuntimeError>> {
        if !self.has_run() {
            return Poll::Ready(Ok(()));
        }
        ready!(self.poll_until(cx, Run::has_opened));
        let failed = {
            let inner = self.shared.lock();
            inner
                .run
                .as_ref()
                .is_some_and(|run| run.has_failed() && !run.has_opened())
        };
        if failed {
            self.poll_end(cx)
        } else {
            Poll::Ready(Ok(()))
        }
    }

    /// Drive the turn until `reached` holds or the turn has stopped.
    fn poll_until(&mut self, cx: &mut Context<'_>, reached: fn(&Run) -> bool) -> Poll<()> {
        self.register(cx);
        loop {
            self.poll_journal(cx);
            let (stopped, reached) = {
                let inner = self.shared.lock();
                inner
                    .run
                    .as_ref()
                    .map_or((true, true), |run| (run.is_stopped(), reached(run)))
            };
            if stopped {
                self.release();
            }
            if stopped || reached {
                return Poll::Ready(());
            }
            if self.advance(cx).is_pending() && !self.has_other_append() {
                return Poll::Pending;
            }
        }
    }

    /// Whether the journal moved since it was polled. The last step can have
    /// made records, and nothing would wake this task for their append.
    fn has_other_append(&self) -> bool {
        let known = self.append.as_ref().map(Waiting::first_seq);
        self.shared.lock().log.has_other(known)
    }

    /// Let controls and other waiters wake this task. This comes before
    /// anything is looked at, so a change in between is not missed.
    fn register(&mut self, cx: &mut Context<'_>) {
        let waker = cx.waker().clone();
        let replaced = {
            let mut inner = self.shared.lock();
            inner.run.as_mut().and_then(|run| run.waker.replace(waker))
        };
        // Dropping a waker can run code of the host.
        drop(replaced);
    }

    /// Keep the journal going while the turn does other things.
    fn poll_journal(&mut self, cx: &mut Context<'_>) {
        loop {
            let known = self.append.as_ref().map(Waiting::first_seq);
            let current = self.shared.lock().log.append(known);
            match current {
                Current::Idle => self.append = None,
                Current::Known => {}
                Current::Other(append) => self.append = Some(append),
            }
            let Some(append) = &mut self.append else {
                return;
            };
            let first_seq = append.first_seq();
            let Poll::Ready(result) = append.poll_unpin(cx) else {
                return;
            };
            self.append = None;
            self.shared.lock().settle(first_seq, result);
        }
    }

    /// Stop the work that an end of the turn has overtaken.
    fn release(&mut self) {
        if matches!(self.work, Work::Idle { .. }) && self.running.is_empty() {
            return;
        }
        self.token.cancel();
        self.work = Work::Idle { asked: false };
        self.running.clear();
    }

    /// Change the turn, unless it has stopped. An error stops it.
    fn transition<T>(
        &self,
        change: impl FnOnce(&mut Run, &mut Log, &Limits) -> Result<T, RuntimeError>,
    ) -> Option<T> {
        let mut inner = self.shared.lock();
        let (run, log) = inner.live(self.run)?;
        match change(run, log, &self.shared.host.limits) {
            Ok(value) => Some(value),
            Err(error) => {
                run.stop(log, Stop::fail(error));
                None
            }
        }
    }

    /// Tell the run something that makes no record, unless it has stopped.
    fn note(&self, change: impl FnOnce(&mut Run)) {
        self.transition(|run, _, _| {
            change(run);
            Ok(())
        });
    }

    fn fail(&self, error: RuntimeError) {
        let stop = Stop::fail(error);
        self.transition(|run, log, _| {
            run.stop(log, stop);
            Ok(())
        });
    }

    /// Take one step. Pending means that nothing can happen before the model,
    /// a tool, the journal or a control wakes the task.
    fn advance(&mut self, cx: &mut Context<'_>) -> Poll<()> {
        match &mut self.work {
            Work::Idle { asked } => {
                let asked = *asked;
                self.decide(cx, asked)
            }
            Work::Asking(answer) => {
                let answer = ready!(answer.poll_unpin(cx));
                self.work = Work::Idle { asked: true };
                // The request can still succeed with the history as it is.
                if let Ok(Some(replacement)) = answer
                    && replacement.is_usable()
                {
                    self.transition(|run, log, _| run.replace_history(log, replacement));
                }
                Poll::Ready(())
            }
            Work::Opening(stream) => {
                match ready!(stream.poll_unpin(cx)) {
                    Ok(stream) => {
                        self.work = Work::Reading {
                            stream,
                            reply: None,
                        };
                        self.note(Run::request_opened);
                    }
                    Err(error) => {
                        self.work = Work::Idle { asked: false };
                        self.fail(RuntimeError::Model(error));
                    }
                }
                Poll::Ready(())
            }
            Work::Reading { stream, reply } => {
                match ready!(stream.poll_next_unpin(cx)) {
                    Some(Err(error)) => {
                        self.work = Work::Idle { asked: false };
                        self.fail(RuntimeError::Model(error));
                    }
                    Some(Ok(_)) if reply.is_some() => {
                        self.fail(protocol("the stream went on after the reply"));
                    }
                    Some(Ok(ModelEvent::Part(part))) => self.note(|run| run.part(part)),
                    Some(Ok(ModelEvent::Reply(whole))) => *reply = Some(whole),
                    None => {
                        let reply = reply.take();
                        self.work = Work::Idle { asked: false };
                        match reply {
                            Some(reply) => self.end_reply(reply),
                            None => self.fail(protocol("the stream ended without a reply")),
                        }
                    }
                }
                Poll::Ready(())
            }
        }
    }

    /// Go on while no request is under way.
    fn decide(&mut self, cx: &mut Context<'_>, asked: bool) -> Poll<()> {
        let host = &self.shared.host;
        let ask = !asked && host.history.is_some();
        let next = self.transition(|run, log, limits| run.next(log, limits, ask));
        match next.flatten() {
            // The turn has stopped.
            None => Poll::Ready(()),
            Some(Next::Store) => Poll::Pending,
            Some(Next::Calls(launches)) => {
                if !launches.is_empty() {
                    self.launch(launches);
                    return Poll::Ready(());
                }
                let Poll::Ready(Some((call_id, output))) = self.running.poll_next_unpin(cx) else {
                    self.note(Run::no_result);
                    return Poll::Pending;
                };
                let launches =
                    self.transition(|run, log, limits| run.answer(log, limits, call_id, output));
                self.launch(launches.unwrap_or_default());
                Poll::Ready(())
            }
            Some(Next::Ask {
                messages,
                open_from,
                last_usage,
            }) => {
                let view = HistoryView {
                    messages: messages.as_slice().into(),
                    open_from,
                    last_usage,
                    cancel: self.token.child_token(),
                };
                self.work = match host.history.clone() {
                    Some(policy) => {
                        Work::Asking(async move { policy.before_request(view).await }.boxed())
                    }
                    None => Work::Idle { asked: true },
                };
                Poll::Ready(())
            }
            Some(Next::Request { messages, step }) => {
                let mut prompt = host.settings.clone();
                // Copied here rather than under the lock: a history can be
                // long.
                prompt.messages = messages.as_ref().clone();
                let request = ModelRequest {
                    prompt,
                    turn_id: self.id.clone(),
                    step,
                    cancel: self.token.child_token(),
                };
                let model = Arc::clone(&host.model);
                self.conversation = None;
                self.work = Work::Opening(async move { model.open(request).await }.boxed());
                // The request counts from now on, so it is made before the host
                // gets an event on which it may stop the turn.
                let _ = self.advance(cx);
                Poll::Ready(())
            }
        }
    }

    /// Act on a reply whose stream has ended.
    fn end_reply(&mut self, mut reply: ModelReply) {
        // Checked here rather than under the lock: a history can be long.
        reply.replaced = reply.replaced.filter(Replacement::is_usable);
        let calls = if reply.may_run() {
            calls_in(&reply.content)
        } else {
            Vec::new()
        };
        let mut ids = BTreeSet::new();
        if !calls.iter().all(|call| ids.insert(call.id.as_str())) {
            // Neither the history nor the host could tell their results apart.
            self.fail(protocol("two calls of a reply have the same ID"));
            return;
        }
        let mut tools = BTreeMap::new();
        let calls = calls
            .into_iter()
            .map(|call| {
                let Resolved { call, spec, tool } = Resolved::new(&*self.shared.host.toolbox, call);
                tools.extend(tool.map(|tool| (call.id.clone(), tool)));
                Call::new(call, spec, false)
            })
            .collect();
        self.tools = tools;
        let launches = self.transition(|run, log, limits| run.reply(log, limits, reply, calls));
        self.launch(launches.unwrap_or_default());
    }

    /// Start calls. The futures run with the next poll.
    fn launch(&mut self, launches: Vec<Launch>) {
        for Launch { call, step, rerun } in launches {
            let call_id = call.id.clone();
            let Some(tool) = self.tools.remove(&call_id) else {
                let value = format!("unknown tool: {}", call.name);
                let output = ToolResultOutput::ErrorText { value };
                self.running
                    .push(std::future::ready((call_id, output)).boxed());
                continue;
            };
            let context = CallContext {
                cancel: self.token.child_token(),
                conversation_id: Arc::clone(&self.shared.host.conversation_id),
                turn_id: self.id.clone(),
                step,
                rerun,
                conversation: self.conversation(),
            };
            self.running
                .push(async move { (call_id, tool.call(call, context).await) }.boxed());
        }
    }

    /// The conversation before the reply whose calls run, copied once for all
    /// of them.
    fn conversation(&mut self) -> Arc<[Message]> {
        let shared = &self.shared;
        let conversation = self.conversation.get_or_insert_with(|| {
            let (messages, reply) = shared.lock().log.state.before_calls();
            messages.iter().take(reply).cloned().collect()
        });
        Arc::clone(conversation)
    }

    /// Wait until the end of a stopped turn is stored, make the engine free
    /// for the next turn and return the result.
    fn poll_end(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), RuntimeError>> {
        loop {
            self.poll_journal(cx);
            match &mut self.ending {
                Ending::Over => return Poll::Ready(Ok(())),
                Ending::Repeating(outcome) => {
                    let outcome = ready!(outcome.poll_unpin(cx));
                    self.ending = Ending::Over;
                    self.outcome = Some(outcome?);
                    return Poll::Ready(Ok(()));
                }
                Ending::Storing => {
                    if self.poll_stored().is_pending() && !self.has_other_append() {
                        return Poll::Pending;
                    }
                }
                Ending::Saving(saving, bytes) => {
                    let saved = ready!(saving.poll_unpin(cx));
                    if let Some(writer) = &mut self.shared.lock().log.writer
                        && saved
                    {
                        writer.checkpoint_saved(*bytes);
                    }
                    self.ending = Ending::Done;
                }
                Ending::Done => {
                    self.ending = Ending::Over;
                    let (run, failure) = {
                        let mut inner = self.shared.lock();
                        let run = inner.run.take();
                        let seq = run.as_ref().map_or(0, Run::stop_seq);
                        (run, inner.log.failure(seq))
                    };
                    let (events, result) = run.map(Run::into_parts).unwrap_or_default();
                    self.left = events;
                    if let Some(error) = failure {
                        return Poll::Ready(Err(RuntimeError::Journal(error)));
                    }
                    self.outcome = result.transpose()?;
                    return Poll::Ready(Ok(()));
                }
            }
        }
    }

    /// Wait for the record of the stop, and begin a checkpoint if the journal
    /// has grown enough.
    fn poll_stored(&mut self) -> Poll<()> {
        let host = &self.shared.host;
        let mut inner = self.shared.lock();
        let inner = &mut *inner;
        let Some(writer) = &inner.log.writer else {
            self.ending = Ending::Done;
            return Poll::Ready(());
        };
        if writer.failure().is_some() {
            self.ending = Ending::Done;
            return Poll::Ready(());
        }
        if !inner
            .run
            .as_ref()
            .is_none_or(|run| writer.is_stored(run.stop_seq()))
        {
            return Poll::Pending;
        }
        // Only the whole conversation fits into a checkpoint, and the engine
        // may be gone as soon as it is closed.
        let slot = writer
            .checkpoint_due(host.limits.checkpoint_after_bytes)
            .filter(|_| inner.log.state.open().is_none() && !inner.closed);
        let Some(slot) = slot else {
            self.ending = Ending::Done;
            return Poll::Ready(());
        };
        // The checkpoint covers every record so far, so all of them have to be
        // behind its cursor.
        if !writer.is_idle() {
            return Poll::Pending;
        }
        let checkpoint = inner.log.state.checkpoint(&host.metadata);
        let bytes = slot.bytes;
        let saving = async move {
            // Without the checkpoint the records are still there. The end of
            // the next turn tries again.
            let Ok(data) = checkpoint.to_bytes() else {
                return false;
            };
            slot.journal
                .save_checkpoint(slot.through, data)
                .await
                .is_ok()
        };
        self.ending = Ending::Saving(saving.boxed(), bytes);
        Poll::Ready(())
    }
}

impl Stream for Turn {
    type Item = Result<TurnEvent, RuntimeError>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if matches!(this.ending, Ending::Over) {
            return Poll::Ready(this.left.pop_front().map(Ok));
        }
        if this.has_run() {
            ready!(this.poll_until(cx, |run| !run.events.is_empty()));
            let event = this
                .shared
                .lock()
                .run
                .as_mut()
                .and_then(|run| run.events.pop_front());
            if let Some(event) = event {
                return Poll::Ready(Some(Ok(event)));
            }
        }
        match ready!(this.poll_end(cx)) {
            Ok(()) => Poll::Ready(None),
            Err(error) => Poll::Ready(Some(Err(error))),
        }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if !self.has_run() {
            return;
        }
        let run = {
            let mut inner = self.shared.lock();
            if let Some((run, log)) = inner.live(self.run) {
                run.stop(log, Stop::End(StopReason::Cancelled));
            }
            inner.run.take()
        };
        // What the host gave the run is dropped after the lock is released.
        drop(run);
        self.release();
    }
}

fn protocol(reason: &str) -> RuntimeError {
    RuntimeError::Protocol(reason.to_owned())
}
