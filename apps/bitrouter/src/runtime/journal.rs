//! The seam to the storage of a conversation.

use async_trait::async_trait;

use super::model::HostError;
use super::record::TurnId;

/// Stores one conversation. The bytes are opaque to the store.
///
/// A store has to keep these promises:
///
/// - Appends are stored in the order in which they were confirmed.
/// - An append whose [`idempotency_key`](Append::idempotency_key) was stored
///   before returns the cursor of that append. This check comes first, because
///   the head has moved on since then.
/// - Otherwise an append whose [`expected`](Append::expected) is not the head
///   fails with [`JournalError::Fenced`]: another writer has taken over.
/// - Confirming an append with [`barrier`](Append::barrier) set promises that
///   it and everything before it is durable. Any other append may be confirmed
///   before it is durable.
///
/// The runtime makes one append at a time and never repeats one that failed. An
/// append that panics has failed.
#[async_trait]
pub trait Journal: Send + Sync {
    /// Load the newest checkpoint and everything after it.
    async fn load(&self) -> Result<Loaded, JournalError>;

    /// Store one batch of records and return its cursor.
    async fn append(&self, append: Append) -> Result<Cursor, JournalError>;

    /// Store a checkpoint that covers everything up to `through`. A later
    /// [`load`](Self::load) starts from it. Failing is harmless, because the
    /// records before it are still there.
    async fn save_checkpoint(&self, through: Cursor, data: Vec<u8>) -> Result<(), JournalError>;
}

/// A stored conversation.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Loaded {
    /// The newest checkpoint.
    pub checkpoint: Option<Vec<u8>>,
    /// The data of the appends after the checkpoint, oldest first.
    pub records: Vec<Vec<u8>>,
    /// The cursor of the last append.
    pub head: Option<Cursor>,
}

/// One batch of records.
#[derive(Debug, Clone, PartialEq)]
pub struct Append {
    /// The head the batch continues, `None` for an empty conversation.
    pub expected: Option<Cursor>,
    /// Identifies the batch when a store repeats the append itself.
    pub idempotency_key: String,
    /// The records.
    pub data: Vec<u8>,
    /// Confirm only once the batch is durable.
    pub barrier: bool,
    /// What the batch means for the turns of the conversation, in order, for
    /// stores that track them without reading the records.
    pub marks: Vec<Mark>,
}

/// A change that a store can follow without reading records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mark {
    /// A process works on the turn from now on: it was opened or resumed.
    TurnStarted(TurnId),
    /// The open turn ended.
    TurnEnded,
    /// The open turn stopped and stays open.
    Yielded,
    /// The open turn was put down and stays open.
    HandedOff,
    /// An input with this ID was accepted.
    InputAccepted(String),
}

/// The position of an append. Only the store knows what it means.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cursor(pub String);

/// The store failed.
#[derive(Debug, thiserror::Error)]
pub enum JournalError {
    /// Another writer continued the conversation.
    #[error("another writer has taken over the conversation")]
    Fenced,
    /// The store could not do its work.
    #[error(transparent)]
    Store(HostError),
}
