//! The errors of the runtime.

use std::sync::Arc;

use super::journal::JournalError;
use super::model::HostError;

/// An operation or a turn failed.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    /// A model request failed. Holds the error of the host's model unchanged.
    #[error(transparent)]
    Model(HostError),
    /// The journal failed. The engine cannot continue: what it holds in memory
    /// may be ahead of what is stored.
    #[error("the journal failed: {0}")]
    Journal(#[source] Arc<JournalError>),
    /// The stored conversation cannot be read.
    #[error("the stored conversation is invalid: {0}")]
    InvalidJournal(String),
    /// The caller passed something the operation does not accept.
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// The model broke the rules of its stream.
    #[error("the model broke its contract: {0}")]
    Protocol(String),
    /// The turn that was asked for again had failed with this text.
    #[error("the turn failed: {0}")]
    TurnFailed(String),
    /// The turn was stopped because process after process died in it. The
    /// steers that still waited in it are gone.
    #[error("the turn was interrupted too often and was stopped")]
    CrashLoop,
    /// A turn is running.
    #[error("a turn is running")]
    TurnRunning,
    /// A turn is open. It has to be resumed first.
    #[error("a turn is open")]
    TurnOpen,
    /// The conversation was handed off. Another engine continues it.
    #[error("the conversation was handed off")]
    HandedOff,
    /// The engine is closed.
    #[error("the engine is closed")]
    Closed,
}

/// A steer was not accepted.
#[derive(Debug, thiserror::Error)]
pub enum SteerError {
    /// The turn has stopped, so the model will not see the steer.
    #[error("the turn has stopped")]
    TurnStopped,
    /// The turn already had an input with this ID.
    #[error("the turn already had an input with this ID")]
    DuplicateId,
    /// The input is not acceptable.
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// The acceptance could not be stored.
    #[error(transparent)]
    Runtime(RuntimeError),
}
