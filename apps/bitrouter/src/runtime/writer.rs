//! The queue between the records of a conversation and its journal.

use std::future::{Future, poll_fn};
use std::panic::AssertUnwindSafe;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};

use futures::FutureExt;
use futures::future::{BoxFuture, Shared};
use futures::task::AtomicWaker;

use super::journal::{Append, Cursor, Journal, JournalError, Mark};
use super::record::{Change, Record, TurnId, encode};

/// What an append returns to everyone who waits for it.
pub(super) type Appended = Result<Stored, Arc<JournalError>>;

/// A stored batch.
#[derive(Debug, Clone)]
pub(super) struct Stored {
    cursor: Cursor,
    bytes: u64,
}

/// Writes the records of one conversation, one append at a time.
///
/// Records made while an append is under way join the next one. An append is
/// lazy: it moves only while somebody polls it, and everybody who waits for
/// the journal polls the same one.
pub(super) struct Writer {
    journal: Arc<dyn Journal>,
    /// Distinguishes this writer's idempotency keys from those of any other
    /// writer of the conversation.
    id: String,
    head: Option<Cursor>,
    queue: Vec<Record>,
    barrier: bool,
    marks: Vec<Mark>,
    in_flight: Option<InFlight>,
    /// The last record that is confirmed.
    confirmed: u64,
    /// The bytes appended since the last checkpoint.
    bytes: u64,
    /// The first failure. It is final: what an append that failed has stored
    /// is unknown, so nothing can continue it.
    failed: Option<Arc<JournalError>>,
}

struct InFlight {
    first_seq: u64,
    last_seq: u64,
    append: Shared<BoxFuture<'static, Appended>>,
    wake_up: Arc<WakeUp>,
}

impl InFlight {
    fn share(&self) -> Waiting {
        Waiting {
            first_seq: self.first_seq,
            append: self.append.clone(),
            wake_up: Arc::clone(&self.wake_up),
        }
    }
}

/// The store's wake-up of an append.
///
/// It reaches everybody who waits at that moment. Somebody who joins later,
/// but before the append is polled again, has to learn of it as well: the
/// others may never poll it.
#[derive(Default)]
struct WakeUp {
    /// There was a wake-up since the append was last polled.
    due: AtomicBool,
    waiting: AtomicWaker,
}

impl Wake for WakeUp {
    fn wake(self: Arc<Self>) {
        self.due.store(true, Ordering::SeqCst);
        self.waiting.wake();
    }
}

/// One waiter's share of the append under way.
pub(super) struct Waiting {
    first_seq: u64,
    append: Shared<BoxFuture<'static, Appended>>,
    wake_up: Arc<WakeUp>,
}

impl Waiting {
    /// Names the append.
    pub(super) fn first_seq(&self) -> u64 {
        self.first_seq
    }
}

impl Future for Waiting {
    type Output = Appended;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let result = self.append.poll_unpin(cx);
        if result.is_pending() && self.wake_up.due.load(Ordering::SeqCst) {
            cx.waker().wake_by_ref();
        }
        result
    }
}

/// How far the journal is for somebody who waits for a record.
pub(super) enum Storage {
    Stored,
    Failed(Arc<JournalError>),
    Waiting(Waiting),
}

/// The append under way, for a waiter that may already have a share of it.
pub(super) enum Current {
    Idle,
    Known,
    Other(Waiting),
}

impl Writer {
    /// Continue a conversation whose last record is `seq`, of which `bytes`
    /// are stored behind the last checkpoint.
    pub(super) fn new(
        journal: Arc<dyn Journal>,
        head: Option<Cursor>,
        seq: u64,
        bytes: u64,
    ) -> Self {
        Self {
            journal,
            id: uuid::Uuid::new_v4().simple().to_string(),
            head,
            queue: Vec::new(),
            barrier: false,
            marks: Vec::new(),
            in_flight: None,
            confirmed: seq,
            bytes,
            failed: None,
        }
    }

    /// Queue a record. Nothing is appended before somebody waits, so all
    /// records of one transition land in the same batch. `started` names the
    /// turn that this process works on from this record on.
    pub(super) fn push(&mut self, record: Record, barrier: bool, started: Option<TurnId>) {
        if self.failed.is_some() {
            return;
        }
        self.barrier |= barrier;
        self.marks.extend(started.map(Mark::TurnStarted));
        self.marks.extend(mark(&record.change));
        self.queue.push(record);
    }

    /// Whether the record `seq` is confirmed.
    pub(super) fn is_stored(&self, seq: u64) -> bool {
        self.confirmed >= seq
    }

    /// Why the journal failed.
    pub(super) fn failure(&self) -> Option<&Arc<JournalError>> {
        self.failed.as_ref()
    }

    /// Whether a waiter with a share of `known` misses something: another
    /// append, or records that have none yet.
    pub(super) fn has_other(&self, known: Option<u64>) -> bool {
        self.in_flight
            .as_ref()
            .map_or(!self.queue.is_empty(), |in_flight| {
                known != Some(in_flight.first_seq)
            })
    }

    /// Whether everything recorded so far is confirmed.
    pub(super) fn is_idle(&self) -> bool {
        self.in_flight.is_none() && self.queue.is_empty()
    }

    /// What somebody who waits for the record `seq` has to do.
    pub(super) fn storage(&mut self, seq: u64) -> Storage {
        if self.is_stored(seq) {
            return Storage::Stored;
        }
        if let Some(error) = &self.failed {
            return Storage::Failed(Arc::clone(error));
        }
        self.start();
        // Without an append under way everything is confirmed.
        self.in_flight
            .as_ref()
            .map_or(Storage::Stored, |in_flight| {
                Storage::Waiting(in_flight.share())
            })
    }

    /// The append under way, started if records wait. `known` names the one
    /// the caller has a share of.
    pub(super) fn current(&mut self, known: Option<u64>) -> Current {
        self.start();
        match &self.in_flight {
            None => Current::Idle,
            Some(in_flight) if known == Some(in_flight.first_seq) => Current::Known,
            Some(in_flight) => Current::Other(in_flight.share()),
        }
    }

    /// Take note of the result of the append `first_seq` and start the next
    /// one. Every waiter reports the result, and the first report counts.
    /// Returns the error if this report made the journal fail.
    pub(super) fn settle(&mut self, first_seq: u64, result: Appended) -> Option<Arc<JournalError>> {
        let in_flight = self
            .in_flight
            .take_if(|in_flight| in_flight.first_seq == first_seq)?;
        match result {
            Ok(stored) => {
                self.confirmed = in_flight.last_seq;
                self.head = Some(stored.cursor);
                self.bytes = self.bytes.saturating_add(stored.bytes);
                self.start();
                None
            }
            Err(error) => {
                self.queue.clear();
                self.marks.clear();
                self.failed = Some(Arc::clone(&error));
                Some(error)
            }
        }
    }

    fn start(&mut self) {
        if self.in_flight.is_some() {
            return;
        }
        let records = std::mem::take(&mut self.queue);
        let (Some(first), Some(last)) = (records.first(), records.last()) else {
            return;
        };
        let (first_seq, last_seq) = (first.seq, last.seq);
        let journal = Arc::clone(&self.journal);
        let expected = self.head.clone();
        let idempotency_key = format!("{}:{first_seq}", self.id);
        let barrier = std::mem::take(&mut self.barrier);
        let marks = std::mem::take(&mut self.marks);
        let append = async move {
            // Writing the JSON happens here rather than where the records are
            // made, so that it does not hold the engine's lock.
            let data =
                encode(records).map_err(|error| Arc::new(JournalError::Store(Box::new(error))))?;
            let bytes = u64::try_from(data.len()).unwrap_or(u64::MAX);
            let cursor = journal
                .append(Append {
                    expected,
                    idempotency_key,
                    data,
                    barrier,
                    marks,
                })
                .await
                .map_err(Arc::new)?;
            Ok(Stored { cursor, bytes })
        };
        // A panic would reach everybody who waits, now and later. For them it
        // is a store that has failed.
        let mut append = AssertUnwindSafe(append)
            .catch_unwind()
            .map(|result| {
                result.unwrap_or_else(|_| {
                    Err(Arc::new(JournalError::Store("the store panicked".into())))
                })
            })
            .boxed();
        let wake_up = Arc::new(WakeUp::default());
        let woken = Arc::clone(&wake_up);
        let append = poll_fn(move |cx| {
            woken.waiting.register(cx.waker());
            woken.due.store(false, Ordering::SeqCst);
            append.poll_unpin(&mut Context::from_waker(&Waker::from(Arc::clone(&woken))))
        });
        self.in_flight = Some(InFlight {
            first_seq,
            last_seq,
            append: append.boxed().shared(),
            wake_up,
        });
    }

    /// Where a checkpoint of the current state belongs, if more than `after`
    /// bytes were appended since the last one.
    pub(super) fn checkpoint_due(&self, after: u64) -> Option<CheckpointSlot> {
        let through = self.head.clone().filter(|_| self.bytes > after)?;
        Some(CheckpointSlot {
            journal: Arc::clone(&self.journal),
            through,
            bytes: self.bytes,
        })
    }

    /// A checkpoint that covers `bytes` was saved.
    pub(super) fn checkpoint_saved(&mut self, bytes: u64) {
        self.bytes = self.bytes.saturating_sub(bytes);
    }
}

/// A place for a checkpoint.
pub(super) struct CheckpointSlot {
    pub(super) journal: Arc<dyn Journal>,
    pub(super) through: Cursor,
    pub(super) bytes: u64,
}

/// What `change` means for a store that only tracks turns, apart from a start.
fn mark(change: &Change) -> Option<Mark> {
    match change {
        Change::InputAccepted { id, .. } => Some(Mark::InputAccepted(id.clone())),
        Change::TurnCommitted { .. } | Change::TurnFailed { .. } => Some(Mark::TurnEnded),
        Change::TurnYielded {} => Some(Mark::Yielded),
        // A turn that came with the starting conversation was put down by
        // whoever wrote that conversation.
        Change::TurnHandedOff {} | Change::ConversationSeeded { open: Some(_), .. } => {
            Some(Mark::HandedOff)
        }
        _ => None,
    }
}
