//! A running turn: what this process knows about it beyond the stored state,
//! and the transitions it goes through.
//!
//! Every method runs under one hold of the engine's lock. It makes the records
//! of its transition and queues the matching events, so both always have the
//! same order.

use std::collections::VecDeque;
use std::sync::Arc;
use std::task::Waker;

use bitrouter_ai::types::{
    Content, FinishReason, Message, Role, StreamPart, ToolResultOutput, Usage,
};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::engine::{Limits, check_input};
use super::error::{RuntimeError, SteerError};
use super::event::{StopReason, TurnEvent, TurnOutcome};
use super::history::Replacement;
use super::model::ModelReply;
use super::record::{Change, InputKind};
use super::schedule::{Progress, Slot, startable};
use super::shared::Log;
use super::tool::{
    CANCELLED_RUNNING, INTERRUPTED_RUNNING, NOT_RUN_CANCELLED, NOT_RUN_CUT, ToolCall, ToolSpec,
    call_names,
};
use super::usage::add_usage;

/// Tells the model that the turn went on after a process had died.
pub(super) const INTERRUPTED_NOTICE: &str = "Resuming after an unexpected interruption.";

/// One run of a turn: from its prompt or resume until it stops.
pub(super) struct Run {
    id: u64,
    /// Stops everything this run has started.
    pub(super) token: CancellationToken,
    /// Wakes the task that polls the turn.
    pub(super) waker: Option<Waker>,
    /// What the host has not seen yet.
    pub(super) events: VecDeque<TurnEvent>,
    /// No request and no first tool starts before this record is stored.
    gate: u64,
    /// The unanswered calls when the current batch began, in model order.
    calls: Vec<Call>,
    /// No started call had its result when they were last polled.
    quiet: bool,
    /// The replies since the run began.
    replies: u32,
    /// The plain text of the reply under way. `None` while no request is open.
    partial: Option<String>,
    /// The usage of this run, `None` once it is unknown.
    usage: Option<Usage>,
    yield_at: Option<Instant>,
    yields: bool,
    /// A request is open or a tool has started.
    opened: bool,
    stopped: Option<Stopped>,
}

/// What a run starts with.
#[derive(Default)]
pub(super) struct Beginning {
    pub(super) gate: u64,
    pub(super) calls: Vec<Call>,
    pub(super) yield_at: Option<Instant>,
}

/// A call of the current batch.
pub(super) struct Call {
    call: ToolCall,
    spec: ToolSpec,
    /// An earlier run already started the call.
    rerun: bool,
    phase: Phase,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Waiting,
    /// The call starts once the record of its intent is stored.
    Announced {
        intent: u64,
    },
    Running,
    Answered,
}

impl Call {
    pub(super) fn new(call: ToolCall, spec: ToolSpec, rerun: bool) -> Self {
        Self {
            call,
            spec,
            rerun,
            phase: Phase::Waiting,
        }
    }

    fn slot(&self) -> Slot {
        Slot {
            concurrent: self.spec.is_reader(),
            waits: self.spec.waits,
            progress: match self.phase {
                Phase::Waiting => Progress::NotStarted,
                Phase::Announced { .. } | Phase::Running => Progress::Started,
                Phase::Answered => Progress::Finished,
            },
        }
    }

    fn is_active(&self) -> bool {
        matches!(self.phase, Phase::Announced { .. } | Phase::Running)
    }
}

/// A call to start now.
pub(super) struct Launch {
    pub(super) call: ToolCall,
    pub(super) step: u32,
    pub(super) rerun: bool,
}

/// How a run stopped, and what its stream still has to wait for.
struct Stopped {
    result: Result<TurnOutcome, RuntimeError>,
    /// The record that has to be stored before the host learns the result.
    seq: u64,
    /// The run was stopped from outside, so its work may still be under way.
    cut: bool,
}

/// How a turn stops.
pub(super) enum Stop {
    End(StopReason),
    /// The turn fails. The text of the error is what the journal keeps of it.
    Fail(RuntimeError, String),
    Yield,
    HandOff,
}

impl Stop {
    /// The text of an error can come from the host, so for an error of the
    /// host this is called without the engine's lock.
    pub(super) fn fail(error: RuntimeError) -> Self {
        let message = error.to_string();
        Self::Fail(error, message)
    }
}

/// What a run without a request under way does next.
pub(super) enum Next {
    /// Wait for an earlier record.
    Store,
    /// Answer the calls. These start now.
    Calls(Vec<Launch>),
    /// Ask the host whether the history is replaced.
    Ask {
        messages: Arc<Vec<Message>>,
        open_from: usize,
        last_usage: Option<Usage>,
    },
    /// Make a request with this history.
    Request {
        messages: Arc<Vec<Message>>,
        step: u32,
    },
}

impl Run {
    pub(super) fn new(id: u64, beginning: Beginning) -> Self {
        Self {
            id,
            token: CancellationToken::new(),
            waker: None,
            events: VecDeque::new(),
            gate: beginning.gate,
            calls: beginning.calls,
            quiet: false,
            replies: 0,
            partial: None,
            usage: Some(Usage::default()),
            yield_at: beginning.yield_at,
            yields: false,
            opened: false,
            stopped: None,
        }
    }

    pub(super) fn is(&self, id: u64) -> bool {
        self.id == id
    }

    /// Whether the run was stopped from outside. What it has started has to be
    /// told at once then, because nobody may poll the turn for a while.
    pub(super) fn is_cut(&self) -> bool {
        self.stopped.as_ref().is_some_and(|stopped| stopped.cut)
    }

    pub(super) fn is_stopped(&self) -> bool {
        self.stopped.is_some()
    }

    pub(super) fn has_failed(&self) -> bool {
        self.stopped
            .as_ref()
            .is_some_and(|stopped| stopped.result.is_err())
    }

    pub(super) fn has_opened(&self) -> bool {
        self.opened
    }

    /// The record that has to be stored before the stream ends.
    pub(super) fn stop_seq(&self) -> u64 {
        self.stopped.as_ref().map_or(0, |stopped| stopped.seq)
    }

    pub(super) fn into_parts(
        self,
    ) -> (
        VecDeque<TurnEvent>,
        Option<Result<TurnOutcome, RuntimeError>>,
    ) {
        (self.events, self.stopped.map(|stopped| stopped.result))
    }

    /// Ask the run to stop before its next request.
    pub(super) fn yield_soon(&mut self) {
        self.yields = true;
    }

    /// No started call has its result yet.
    pub(super) fn no_result(&mut self) {
        self.quiet = true;
    }

    /// Whether the turn only waits for results from outside the process.
    ///
    /// The calls are polled only when the host has taken every event, and
    /// everything that can start has started by then. A call that is only
    /// announced has not asked for its result yet.
    pub(super) fn is_waiting(&self) -> bool {
        self.stopped.is_none()
            && self.quiet
            && self
                .calls
                .iter()
                .filter(|call| call.is_active())
                .all(|call| call.phase == Phase::Running && call.spec.waits)
    }

    /// Decide what comes next while no request is under way. Returns nothing
    /// if the turn stopped. `ask` says that the host still has to be asked
    /// about the history.
    pub(super) fn next(
        &mut self,
        log: &mut Log,
        limits: &Limits,
        ask: bool,
    ) -> Result<Option<Next>, RuntimeError> {
        let unanswered = self.calls.iter().any(|call| call.phase != Phase::Answered);
        let begun = self.calls.iter().any(|call| call.phase != Phase::Waiting);
        // Calls that run already do not wait for a later record.
        if !(unanswered && begun) && !log.is_stored(self.gate) {
            return Ok(Some(Next::Store));
        }
        if unanswered {
            return Ok(Some(Next::Calls(self.start_calls(log, limits)?)));
        }
        self.calls.clear();

        let Some(open) = log.state.open() else {
            return Err(not_open());
        };
        // The first request is always made: a run that yields at once would
        // leave the turn where it was, however often it is resumed.
        let over = if self.replies >= limits.max_model_turns {
            Some(Stop::End(StopReason::MaxModelTurns))
        } else if self.replies > 0
            && (self.yields || self.yield_at.is_some_and(|at| Instant::now() >= at))
        {
            Some(Stop::Yield)
        } else {
            None
        };
        // A turn that the model has answered is never left open: resuming it
        // would ask the model again with nothing new to say.
        let steered = log.state.steers().next().is_some();
        let over = if open.replied && (!steered || over.is_some()) {
            Some(Stop::End(StopReason::EndTurn))
        } else {
            over
        };
        if let Some(stop) = over {
            self.stop(log, stop);
            return Ok(None);
        }
        if ask {
            return Ok(Some(Next::Ask {
                messages: log.state.messages(),
                open_from: open.from,
                last_usage: log.state.last_usage().cloned(),
            }));
        }
        self.request(log).map(Some)
    }

    /// Give the model everything that waits for it.
    fn request(&mut self, log: &mut Log) -> Result<Next, RuntimeError> {
        let Some(open) = log.state.open() else {
            return Err(not_open());
        };
        let step = open.steps.saturating_add(1);
        let notice = open
            .owes_notice()
            .then(|| Message::text(Role::User, INTERRUPTED_NOTICE));
        let turn_id = open.turn_id.clone();
        let follow_up = open
            .follow_up
            .clone()
            .map(|messages| (turn_id.as_str().to_owned(), messages));
        let steers = waiting_steers(log);
        if notice.is_some() || !steers.is_empty() {
            log.record(Change::TurnProgress {
                turn_id,
                messages: notice.into_iter().collect(),
                placed: steers.iter().map(|(id, _)| id.clone()).collect(),
            })?;
        }
        self.events.extend(
            follow_up
                .into_iter()
                .chain(steers)
                .map(|(id, messages)| TurnEvent::Input { id, messages }),
        );
        self.partial = Some(String::new());
        Ok(Next::Request {
            messages: log.state.messages(),
            step,
        })
    }

    /// The model accepted the request.
    pub(super) fn request_opened(&mut self) {
        self.opened = true;
    }

    /// Pass on a fragment of the reply.
    pub(super) fn part(&mut self, part: StreamPart) {
        if let (Some(partial), StreamPart::TextDelta { text }) = (&mut self.partial, &part) {
            partial.push_str(text);
        }
        self.events.push_back(TurnEvent::Model(part));
    }

    /// The model replied. `calls` are the calls to run, none if the reply does
    /// not allow it. Returns the calls that start now.
    pub(super) fn reply(
        &mut self,
        log: &mut Log,
        limits: &Limits,
        reply: ModelReply,
        calls: Vec<Call>,
    ) -> Result<Vec<Launch>, RuntimeError> {
        if let Some(replacement) = reply.replaced {
            self.replace_history(log, replacement)?;
        }
        let stop = match &reply.finish_reason {
            Some(FinishReason::Length) => Some(StopReason::MaxOutputTokens),
            Some(FinishReason::ContentFilter) => Some(StopReason::Refused),
            _ if !calls.is_empty() => None,
            _ => {
                let steered = log.state.steers().next().is_some();
                let answer = reply.complete && call_names(&reply.content).next().is_none();
                (!answer || !steered).then_some(StopReason::EndTurn)
            }
        };
        self.partial = None;
        self.replies = self.replies.saturating_add(1);
        self.usage = match (self.usage.take(), &reply.usage) {
            (Some(mut total), Some(usage)) => {
                add_usage(&mut total, usage);
                Some(total)
            }
            _ => None,
        };
        let content: Arc<[Content]> = reply.content.as_slice().into();
        log.record(Change::StepEnded {
            content: reply.content,
            finish_reason: reply.finish_reason.clone(),
            usage: reply.usage,
        })?;
        self.events.push_back(TurnEvent::StepEnd {
            step: log.state.open().map_or(0, |open| open.steps),
            finish_reason: reply.finish_reason,
            usage: self.usage.clone(),
            content,
        });
        if let Some(stop) = stop {
            self.stop(log, Stop::End(stop));
            return Ok(Vec::new());
        }
        self.calls = calls;
        self.start_calls(log, limits)
    }

    /// Start every call that may start now.
    fn start_calls(&mut self, log: &mut Log, limits: &Limits) -> Result<Vec<Launch>, RuntimeError> {
        let slots: Vec<Slot> = self.calls.iter().map(Call::slot).collect();
        let starting = startable(&slots, limits.max_parallel_calls);
        let mut ids = Vec::with_capacity(starting.len());
        let mut readers = true;
        for call in starting.iter().filter_map(|index| self.calls.get(*index)) {
            ids.push(call.call.id.clone());
            readers &= call.spec.is_reader();
        }
        if !ids.is_empty() {
            let intent = log.record_as(Change::ToolIntent { calls: ids }, !readers)?;
            for index in starting {
                if let Some(call) = self.calls.get_mut(index) {
                    call.phase = Phase::Announced { intent };
                }
            }
        }

        let step = log.state.open().map_or(0, |open| open.steps);
        let mut launches = Vec::new();
        for call in &mut self.calls {
            let Phase::Announced { intent } = call.phase else {
                continue;
            };
            // A reader may run ahead of its record. Losing that record loses
            // nothing, because the call can run again. Any other call has to
            // be known before it can have an effect.
            if !call.spec.is_reader() && !log.is_stored(intent) {
                continue;
            }
            call.phase = Phase::Running;
            self.quiet = false;
            self.opened = true;
            self.events.push_back(TurnEvent::ToolStart {
                call: call.call.clone(),
                step,
                rerun: call.rerun,
            });
            launches.push(Launch {
                call: call.call.clone(),
                step,
                rerun: call.rerun,
            });
        }
        Ok(launches)
    }

    /// A tool returned. Returns the calls that start now.
    pub(super) fn answer(
        &mut self,
        log: &mut Log,
        limits: &Limits,
        call_id: String,
        output: ToolResultOutput,
    ) -> Result<Vec<Launch>, RuntimeError> {
        if let Some(call) = self.calls.iter_mut().find(|call| call.call.id == call_id) {
            call.phase = Phase::Answered;
        }
        self.quiet = false;
        self.record_result(log, call_id, output)?;
        self.start_calls(log, limits)
    }

    /// Give a call its result.
    pub(super) fn record_result(
        &mut self,
        log: &mut Log,
        call_id: String,
        output: ToolResultOutput,
    ) -> Result<(), RuntimeError> {
        log.record(Change::ToolResult {
            call_id: call_id.clone(),
            output: output.clone(),
        })?;
        self.events
            .push_back(TurnEvent::ToolEnd { call_id, output });
        Ok(())
    }

    /// Put another history in place of the current one. The caller has checked
    /// that it is usable.
    pub(super) fn replace_history(
        &mut self,
        log: &mut Log,
        replacement: Replacement,
    ) -> Result<(), RuntimeError> {
        let Replacement {
            messages,
            open_from,
        } = replacement;
        self.gate = log.record(Change::HistoryReplaced {
            messages: messages.clone(),
            open_from,
        })?;
        self.events
            .push_back(TurnEvent::HistoryReplaced { messages });
        Ok(())
    }

    /// Accept a steer. Returns the record that has to be stored before the
    /// caller is told.
    pub(super) fn accept_steer(
        &mut self,
        log: &mut Log,
        id: String,
        messages: Vec<Message>,
    ) -> Result<u64, SteerError> {
        // Follow-ups share the namespace: a record names an input by its ID
        // alone.
        let used =
            log.state.has_input(&id) || log.state.open().is_some_and(|open| open.had_steer(&id));
        if used {
            return Err(SteerError::DuplicateId);
        }
        check_input(&messages).map_err(SteerError::InvalidInput)?;
        log.record(Change::InputAccepted {
            id,
            input: InputKind::Steer,
            messages,
        })
        .map_err(SteerError::Runtime)
    }

    /// Stop the turn. This also ends it, unless it yields or is handed off.
    pub(super) fn stop(&mut self, log: &mut Log, stop: Stop) {
        match self.record_stop(log, stop) {
            Ok(stopped) => self.stopped = Some(stopped),
            Err(error) => self.abort(error),
        }
    }

    /// Stop the turn without a record of it.
    pub(super) fn abort(&mut self, error: RuntimeError) {
        // An earlier stop keeps its result. Its stream waits for its record,
        // which tells it whether the journal failed first.
        self.stopped.get_or_insert(Stopped {
            result: Err(error),
            seq: 0,
            cut: true,
        });
    }

    fn record_stop(&mut self, log: &mut Log, stop: Stop) -> Result<Stopped, RuntimeError> {
        // The usage of a request without a reply is unknown.
        let usage = self.usage.take().filter(|_| self.partial.is_none());
        if matches!(stop, Stop::End(_) | Stop::Fail(..)) {
            self.settle_turn(log, &stop)?;
        }

        let steers = waiting_steers(log);
        for (id, _) in &steers {
            log.record(Change::InputWithdrawn { id: id.clone() })?;
        }

        let Some(open) = log.state.open() else {
            return Err(not_open());
        };
        let outcome = |stop| TurnOutcome {
            stop,
            handed_off: false,
            usage,
            finish_reason: open.finish_reason.clone(),
            steps: open.steps,
            unplaced: steers,
        };
        let (change, result, cut) = match stop {
            Stop::End(reason) => {
                let outcome = outcome(reason);
                let change = Change::TurnCommitted {
                    stop: reason,
                    finish_reason: outcome.finish_reason.clone(),
                    usage: outcome.usage.clone(),
                    steps: outcome.steps,
                };
                (change, Ok(outcome), reason == StopReason::Cancelled)
            }
            Stop::Fail(error, message) => {
                let change = Change::TurnFailed {
                    message,
                    crash_loop: matches!(error, RuntimeError::CrashLoop),
                };
                (change, Err(error), false)
            }
            Stop::Yield => (
                Change::TurnYielded {},
                Ok(outcome(StopReason::Yielded)),
                false,
            ),
            Stop::HandOff => {
                let outcome = TurnOutcome {
                    handed_off: true,
                    ..outcome(StopReason::Cancelled)
                };
                (Change::TurnHandedOff {}, Ok(outcome), true)
            }
        };
        let seq = log.record(change)?;
        Ok(Stopped { result, seq, cut })
    }

    /// Leave a history that another turn can continue on: keep the text the
    /// host has already seen of an unfinished reply, and answer every call.
    fn settle_turn(&mut self, log: &mut Log, stop: &Stop) -> Result<(), RuntimeError> {
        let text = self.partial.take().filter(|text| !text.is_empty());
        if let Some(text) = text {
            let Some(open) = log.state.open() else {
                return Err(not_open());
            };
            log.record(Change::TurnProgress {
                turn_id: open.turn_id.clone(),
                messages: vec![Message::text(Role::Assistant, text)],
                placed: Vec::new(),
            })?;
        }
        for call in log.state.unanswered() {
            let may_have_started = log
                .state
                .open()
                .is_some_and(|open| open.may_have_started(&call.id));
            let value = match stop {
                Stop::End(reason) if *reason != StopReason::Cancelled => NOT_RUN_CUT,
                Stop::Fail(RuntimeError::CrashLoop, _) if may_have_started => INTERRUPTED_RUNNING,
                _ if self.has_started(&call.id) => CANCELLED_RUNNING,
                _ => NOT_RUN_CANCELLED,
            }
            .to_owned();
            self.record_result(log, call.id, ToolResultOutput::ErrorText { value })?;
        }
        Ok(())
    }

    /// Whether this or an earlier run started the call. Unlike the stored
    /// intent, this knows that a call whose intent is still being written did
    /// not run.
    fn has_started(&self, id: &str) -> bool {
        self.calls
            .iter()
            .any(|call| call.call.id == id && (call.rerun || call.phase == Phase::Running))
    }
}

/// The steers that the model has not seen.
fn waiting_steers(log: &Log) -> Vec<(String, Vec<Message>)> {
    log.state
        .steers()
        .map(|input| (input.id.clone(), input.messages.clone()))
        .collect()
}

/// A run only exists while its turn is open.
fn not_open() -> RuntimeError {
    RuntimeError::InvalidJournal("the running turn is not open".to_owned())
}
