//! What an engine, its turn and the turn's controls share.
//!
//! One short lock guards all of it. It is never held across an await, and no
//! code of the host runs under it: futures, tools, wakers and tokens are only
//! touched after it is released. So the host can use the engine and the
//! controls from inside everything the runtime calls.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Waker;

use bitrouter_ai::types::Prompt;
use tokio_util::sync::CancellationToken;

use super::checkpoint::Metadata;
use super::engine::{Limits, Seed};
use super::error::RuntimeError;
use super::history::HistoryPolicy;
use super::journal::JournalError;
use super::model::Model;
use super::record::{Change, TurnId};
use super::run::{Beginning, Run};
use super::state::State;
use super::tool::Toolbox;
use super::writer::{Appended, Current, Storage, Writer};

/// The parts that never change.
pub(super) struct Host {
    pub(super) conversation_id: Arc<str>,
    pub(super) settings: Prompt,
    pub(super) model: Arc<dyn Model>,
    pub(super) toolbox: Arc<dyn Toolbox>,
    pub(super) limits: Limits,
    pub(super) history: Option<Arc<dyn HistoryPolicy>>,
    pub(super) metadata: Metadata,
}

pub(super) struct Shared {
    pub(super) host: Host,
    inner: Mutex<Inner>,
}

/// The parts behind the lock.
pub(super) struct Inner {
    pub(super) log: Log,
    /// The running turn. It stays until its stream has ended or was dropped,
    /// even if the turn itself has stopped before.
    pub(super) run: Option<Run>,
    /// How many runs there were. Numbers the next one.
    runs: u64,
    pub(super) closed: bool,
    pub(super) handed_off: bool,
}

/// The conversation and its journal.
pub(super) struct Log {
    pub(super) state: State,
    pub(super) writer: Option<Writer>,
}

impl Log {
    pub(super) fn new(state: State, writer: Option<Writer>) -> Self {
        Self { state, writer }
    }

    /// Start the conversation with messages from elsewhere.
    pub(super) fn seed(&mut self, seed: Seed) -> Result<u64, RuntimeError> {
        let Seed { messages, open } = seed;
        self.record(Change::ConversationSeeded { messages, open })
            .map_err(|error| match error {
                // The fault is the caller's, there is no stored conversation.
                RuntimeError::InvalidJournal(reason) => RuntimeError::InvalidInput(reason),
                error => error,
            })
    }

    /// Open a turn with the input `id`, which waits. No request of the turn
    /// starts before this is stored.
    pub(super) fn open_turn(&mut self, turn_id: &TurnId, id: String) -> Result<u64, RuntimeError> {
        let change = Change::TurnProgress {
            turn_id: turn_id.clone(),
            messages: Vec::new(),
            placed: vec![id],
        };
        self.record_as(change, true)
    }

    /// Make `change` the next change of the conversation and queue it for the
    /// journal. Returns its sequence number.
    pub(super) fn record(&mut self, change: Change) -> Result<u64, RuntimeError> {
        let barrier = change.is_barrier();
        self.record_as(change, barrier)
    }

    /// Like [`record`](Self::record), for a caller that knows better whether
    /// work has to wait for the record.
    pub(super) fn record_as(&mut self, change: Change, barrier: bool) -> Result<u64, RuntimeError> {
        let turns = self.state.turns();
        let record = self.state.next(change);
        self.state
            .apply(&record)
            .map_err(RuntimeError::InvalidJournal)?;
        let seq = record.seq;
        if let Some(writer) = &mut self.writer {
            let starts =
                matches!(record.change, Change::TurnResumed { .. }) || self.state.turns() > turns;
            let started: Option<TurnId> = self
                .state
                .open()
                .filter(|_| starts)
                .map(|open| open.turn_id.clone());
            writer.push(record, barrier, started);
        }
        Ok(seq)
    }

    /// Whether the record `seq` is stored, as far as the conversation is
    /// stored at all.
    pub(super) fn is_stored(&self, seq: u64) -> bool {
        self.writer
            .as_ref()
            .is_none_or(|writer| writer.is_stored(seq))
    }

    /// Why the record `seq` will never be stored, if that is so.
    pub(super) fn failure(&self, seq: u64) -> Option<Arc<JournalError>> {
        self.writer
            .as_ref()
            .filter(|writer| !writer.is_stored(seq))
            .and_then(Writer::failure)
            .cloned()
    }

    /// Whether the journal does something that a waiter with a share of
    /// `known` does not wait for.
    pub(super) fn has_other(&self, known: Option<u64>) -> bool {
        self.writer
            .as_ref()
            .is_some_and(|writer| writer.has_other(known))
    }

    /// The append under way, for a waiter with a share of `known`.
    pub(super) fn append(&mut self, known: Option<u64>) -> Current {
        self.writer
            .as_mut()
            .map_or(Current::Idle, |writer| writer.current(known))
    }
}

/// What has to happen once the lock is released.
struct Signals {
    token: Option<CancellationToken>,
    waker: Option<Waker>,
}

impl Signals {
    fn send(self) {
        if let Some(token) = self.token {
            token.cancel();
        }
        if let Some(waker) = self.waker {
            waker.wake();
        }
    }
}

impl Inner {
    /// Refuse work that the engine can no longer do.
    pub(super) fn usable(&self) -> Result<(), RuntimeError> {
        if self.closed {
            return Err(RuntimeError::Closed);
        }
        let failure = self.log.writer.as_ref().and_then(Writer::failure);
        if let Some(error) = failure {
            return Err(RuntimeError::Journal(Arc::clone(error)));
        }
        if self.handed_off {
            return Err(RuntimeError::HandedOff);
        }
        Ok(())
    }

    /// Refuse to start a turn while another one runs.
    pub(super) fn free(&self) -> Result<(), RuntimeError> {
        self.usable()?;
        if self.run.is_some() {
            return Err(RuntimeError::TurnRunning);
        }
        Ok(())
    }

    /// How many runs there were.
    pub(super) fn runs(&self) -> u64 {
        self.runs
    }

    /// Start a run. Returns its number and the token that stops its work.
    pub(super) fn begin(&mut self, beginning: Beginning) -> (u64, CancellationToken) {
        self.runs = self.runs.saturating_add(1);
        let run = self.run.insert(Run::new(self.runs, beginning));
        (self.runs, run.token.clone())
    }

    /// The run that has not stopped.
    pub(super) fn running(&mut self) -> Option<(&mut Run, &mut Log)> {
        let run = self.run.as_mut().filter(|run| !run.is_stopped())?;
        Some((run, &mut self.log))
    }

    /// The run `id`, unless it has stopped. Everything that changes a turn
    /// goes through here, so neither a control of an earlier run nor a driver
    /// that comes back too late can change anything.
    pub(super) fn live(&mut self, id: u64) -> Option<(&mut Run, &mut Log)> {
        self.running().filter(|(run, _)| run.is(id))
    }

    /// Take note of the result of an append. A failure stops the turn: it
    /// cannot be recorded, and nothing may start that the journal would not
    /// know.
    pub(super) fn settle(&mut self, first_seq: u64, result: Appended) {
        let failed = self
            .log
            .writer
            .as_mut()
            .and_then(|writer| writer.settle(first_seq, result));
        if let (Some(error), Some(run)) = (failed, &mut self.run) {
            run.abort(RuntimeError::Journal(error));
        }
    }

    fn signals(&mut self) -> Signals {
        let Some(run) = &mut self.run else {
            return Signals {
                token: None,
                waker: None,
            };
        };
        Signals {
            token: run.is_cut().then(|| run.token.clone()),
            waker: run.waker.take(),
        }
    }
}

impl Shared {
    pub(super) fn new(host: Host, log: Log) -> Self {
        Self {
            host,
            inner: Mutex::new(Inner {
                log,
                run: None,
                runs: 0,
                closed: false,
                handed_off: false,
            }),
        }
    }

    /// Every transition leaves the state whole, also if a later line of the
    /// same task panics, so a poisoned lock is as good as any other.
    pub(super) fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Change something from outside the turn. Wakes the task that polls the
    /// turn, and stops its work if the change stopped the turn.
    ///
    /// Everything that makes records outside the turn goes through here: the
    /// woken turn takes its share of their append, so they are stored even if
    /// the caller stops waiting for that.
    pub(super) fn change<T>(&self, change: impl FnOnce(&mut Inner) -> T) -> T {
        let (result, signals) = {
            let mut inner = self.lock();
            let result = change(&mut inner);
            (result, inner.signals())
        };
        signals.send();
        result
    }

    /// Wait until the record `seq` is stored. This drives the journal itself,
    /// so it does not depend on anybody polling the turn.
    pub(super) async fn stored(&self, seq: u64) -> Result<(), RuntimeError> {
        loop {
            let storage = match &mut self.lock().log.writer {
                None => Storage::Stored,
                Some(writer) => writer.storage(seq),
            };
            let waiting = match storage {
                Storage::Stored => return Ok(()),
                Storage::Failed(error) => return Err(RuntimeError::Journal(error)),
                Storage::Waiting(waiting) => waiting,
            };
            let first_seq = waiting.first_seq();
            let result = waiting.await;
            self.change(|inner| inner.settle(first_seq, result));
        }
    }
}
