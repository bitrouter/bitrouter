//! The agent runtime: one conversation, its turns, and the tools it runs.
//!
//! An [`engine::Engine`] holds one conversation in memory. A turn is a pull
//! based event stream: polling the [`turn::Turn`] drives the model requests,
//! the tools and the journal, and nothing runs while nobody polls it. The
//! runtime spawns no task of its own.
//!
//! - **Every change is a record.** The conversation changes only by applying a
//!   [`record::Record`]. The running engine and the reader of a stored journal
//!   apply the same records, so a conversation that is opened again continues
//!   from exactly the state that the last engine had stored.
//! - **Transitions are atomic.** Records that belong together are made under
//!   one hold of the engine's lock and are never split across two appends, so
//!   storage never holds half a transition.
//! - **Controls act at once.** [`control::TurnControl`] changes the shared
//!   state itself and wakes the turn. It never waits for the turn to be polled,
//!   so the task that polls a turn can also control it.
//! - **The host stays outside.** The runtime knows no transport, no wire
//!   protocol and no caller. A [`model::Model`] answers requests, a
//!   [`tool::Toolbox`] executes calls and a [`journal::Journal`] stores bytes.

pub mod checkpoint;
pub mod control;
pub mod engine;
pub mod error;
pub mod event;
pub mod history;
pub mod journal;
pub mod model;
pub mod record;
mod run;
mod schedule;
mod shared;
mod state;
pub mod tool;
pub mod turn;
pub mod usage;
mod writer;

#[cfg(test)]
mod tests;
