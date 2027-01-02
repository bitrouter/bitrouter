//! A journal in memory that keeps the promises of the trait literally and
//! nothing more.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use async_trait::async_trait;
use tokio::sync::{Notify, watch};

use crate::runtime::journal::{Append, Cursor, Journal, JournalError, Loaded, Mark};
use crate::runtime::model::HostError;
use crate::runtime::record::{Change, Record, decode};
use crate::runtime::state::State;

/// One stored conversation. Clones share it, as several processes would.
#[derive(Clone)]
pub(super) struct MemoryJournal {
    store: Arc<Mutex<Store>>,
    /// The number of appends that may finish. The others wait.
    open: watch::Sender<usize>,
    /// An append waits, for a while or for good.
    stuck: Arc<Notify>,
}

#[derive(Default)]
struct Store {
    /// Every append that was stored, oldest first. The cursor of an entry is
    /// its position, counted from 1.
    entries: Vec<Append>,
    /// The entries that survive a crash.
    durable: usize,
    checkpoint: Option<(usize, Vec<u8>)>,
    /// How many appends were asked for.
    asked: usize,
    fault: Option<(usize, Fault)>,
    refuses_checkpoints: bool,
}

/// What an append does instead of its work.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Fault {
    /// Store nothing and report an error.
    Fail,
    /// Store nothing and never answer, like a process that dies before the
    /// write.
    Lose,
    /// Store the batch and never answer, like a process that dies after the
    /// write.
    Land,
}

impl MemoryJournal {
    pub(super) fn new() -> Self {
        Self {
            store: Arc::default(),
            open: watch::Sender::new(usize::MAX),
            stuck: Arc::default(),
        }
    }

    /// A journal that holds these records, each in an append of its own.
    pub(super) fn with_records(records: Vec<Record>) -> Result<Self, HostError> {
        let payloads = records
            .into_iter()
            .map(|record| serde_json::to_vec(&serde_json::json!({ "records": [record] })));
        Self::with_payloads(None, payloads.collect::<Result<_, _>>()?)
    }

    /// A journal that holds these appends behind this checkpoint.
    pub(super) fn with_payloads(
        checkpoint: Option<Vec<u8>>,
        payloads: Vec<Vec<u8>>,
    ) -> Result<Self, HostError> {
        let journal = Self::new();
        journal.store().checkpoint = checkpoint.map(|data| (0, data));
        for data in payloads {
            let mut store = journal.store();
            let append = Append {
                expected: store.head(),
                idempotency_key: format!("stored:{}", store.entries.len()),
                data,
                barrier: true,
                marks: Vec::new(),
            };
            store.append(append)?;
        }
        Ok(journal)
    }

    fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Let only the first `count` appends finish.
    pub(super) fn hold_after(&self, count: usize) {
        self.open.send_replace(count);
    }

    /// Let every append finish.
    pub(super) fn release(&self) {
        self.open.send_replace(usize::MAX);
    }

    /// Let one append finish that waits. Returns whether there was one.
    pub(super) fn let_one_finish(&self) -> bool {
        let open = *self.open.borrow();
        let waits = self.asked() > open;
        if waits {
            self.hold_after(open + 1);
        }
        waits
    }

    /// Wait until an append waits, be it held or broken.
    pub(super) async fn stuck(&self) {
        self.stuck.notified().await;
    }

    /// The same conversation as another process sees it, whose appends are
    /// not held.
    pub(super) fn elsewhere(&self) -> Self {
        Self {
            store: Arc::clone(&self.store),
            ..Self::new()
        }
    }

    /// Break the append number `index`, counted from 0.
    pub(super) fn break_at(&self, index: usize, fault: Fault) {
        self.store().fault = Some((index, fault));
    }

    pub(super) fn refuse_checkpoints(&self, refuses: bool) {
        self.store().refuses_checkpoints = refuses;
    }

    /// What a new process finds after this one died: everything up to the last
    /// confirmed barrier, and the rest only if `landed`.
    pub(super) fn after_crash(&self, landed: bool) -> Self {
        let store = self.store();
        let survives = if landed {
            store.entries.len()
        } else {
            store.durable
        };
        let found = Self::new();
        {
            let mut found = found.store();
            found.entries = store.entries.iter().take(survives).cloned().collect();
            found.durable = found.entries.len();
            found.checkpoint = store.checkpoint.clone();
        }
        found
    }

    /// Every stored append.
    pub(super) fn appends(&self) -> Vec<Append> {
        self.store().entries.clone()
    }

    /// How many appends were asked for.
    pub(super) fn asked(&self) -> usize {
        self.store().asked
    }

    /// The kinds of the changes in each append.
    pub(super) fn batches(&self) -> Result<Vec<Vec<&'static str>>, HostError> {
        self.appends()
            .iter()
            .map(|append| {
                let records = decode(&append.data)?;
                Ok(records.iter().map(|record| kind(&record.change)).collect())
            })
            .collect()
    }

    /// The marks of all appends in order.
    pub(super) fn marks(&self) -> Vec<Mark> {
        self.appends()
            .into_iter()
            .flat_map(|append| append.marks)
            .collect()
    }

    pub(super) fn checkpoint(&self) -> Option<Vec<u8>> {
        self.store().checkpoint.clone().map(|(_, data)| data)
    }

    /// Every stored record.
    pub(super) fn records(&self) -> Result<Vec<Record>, HostError> {
        let mut records = Vec::new();
        for append in self.appends() {
            records.extend(decode(&append.data)?);
        }
        Ok(records)
    }

    /// Whether a change like this is stored where no crash can take it away.
    pub(super) fn has_durable(&self, like: impl Fn(&Change) -> bool) -> Result<bool, HostError> {
        let store = self.store();
        // What a test asks for is mostly new.
        for append in store.entries.iter().take(store.durable).rev() {
            if decode(&append.data)?
                .iter()
                .any(|record| like(&record.change))
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// The state that all stored records add up to, without any checkpoint.
    pub(super) fn folded(&self) -> Result<State, HostError> {
        let mut state = State::default();
        for record in self.records()? {
            state.apply(&record)?;
        }
        Ok(state)
    }
}

impl Store {
    fn head(&self) -> Option<Cursor> {
        (!self.entries.is_empty()).then(|| Cursor(self.entries.len().to_string()))
    }

    fn append(&mut self, append: Append) -> Result<Cursor, JournalError> {
        let known = self
            .entries
            .iter()
            .position(|entry| entry.idempotency_key == append.idempotency_key);
        if let Some(position) = known {
            return Ok(Cursor((position + 1).to_string()));
        }
        if append.expected != self.head() {
            return Err(JournalError::Fenced);
        }
        let barrier = append.barrier;
        self.entries.push(append);
        if barrier {
            self.durable = self.entries.len();
        }
        Ok(Cursor(self.entries.len().to_string()))
    }
}

#[async_trait]
impl Journal for MemoryJournal {
    async fn load(&self) -> Result<Loaded, JournalError> {
        let store = self.store();
        let (covered, checkpoint) = store
            .checkpoint
            .clone()
            .map_or((0, None), |(covered, data)| (covered, Some(data)));
        Ok(Loaded {
            checkpoint,
            records: store
                .entries
                .iter()
                .skip(covered)
                .map(|entry| entry.data.clone())
                .collect(),
            head: store.head(),
        })
    }

    async fn append(&self, append: Append) -> Result<Cursor, JournalError> {
        let index = {
            let mut store = self.store();
            store.asked += 1;
            store.asked - 1
        };
        let mut open = self.open.subscribe();
        if *open.borrow() <= index {
            self.stuck.notify_one();
        }
        if open.wait_for(|open| *open > index).await.is_err() {
            return Err(JournalError::Store("the journal is gone".into()));
        }
        {
            let mut store = self.store();
            let fault = store.fault.filter(|(at, _)| *at == index);
            match fault.map(|(_, fault)| fault) {
                None => return store.append(append),
                Some(Fault::Fail) => return Err(JournalError::Store("the disk is full".into())),
                Some(Fault::Land) => store.append(append).map(drop)?,
                Some(Fault::Lose) => {}
            }
        }
        self.stuck.notify_one();
        std::future::pending().await
    }

    async fn save_checkpoint(&self, through: Cursor, data: Vec<u8>) -> Result<(), JournalError> {
        let mut store = self.store();
        if store.refuses_checkpoints {
            return Err(JournalError::Store("no checkpoints today".into()));
        }
        let covered = through
            .0
            .parse()
            .map_err(|error| JournalError::Store(Box::new(error)))?;
        store.checkpoint = Some((covered, data));
        Ok(())
    }
}

fn kind(change: &Change) -> &'static str {
    match change {
        Change::ConversationSeeded { .. } => "conversation_seeded",
        Change::InputAccepted { .. } => "input_accepted",
        Change::InputWithdrawn { .. } => "input_withdrawn",
        Change::TurnProgress { .. } => "turn_progress",
        Change::StepEnded { .. } => "step_ended",
        Change::ToolIntent { .. } => "tool_intent",
        Change::ToolResult { .. } => "tool_result",
        Change::TurnCommitted { .. } => "turn_committed",
        Change::TurnFailed { .. } => "turn_failed",
        Change::TurnYielded {} => "turn_yielded",
        Change::TurnHandedOff {} => "turn_handed_off",
        Change::TurnResumed { .. } => "turn_resumed",
        Change::HistoryReplaced { .. } => "history_replaced",
    }
}
