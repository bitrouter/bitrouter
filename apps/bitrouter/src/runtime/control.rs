//! Steering a turn while it runs.

use std::sync::Arc;

use bitrouter_ai::types::Message;

use super::error::{RuntimeError, SteerError};
use super::event::StopReason;
use super::record::Change;
use super::run::Stop;
use super::shared::Shared;

/// Controls one running turn from any task, also from the one that polls it.
///
/// Every control takes effect before it returns or first waits, whether or not
/// the turn is being polled. Once the turn has stopped, a control does
/// nothing: it never reaches a later turn.
#[derive(Clone)]
pub struct TurnControl {
    shared: Arc<Shared>,
    run: u64,
}

impl TurnControl {
    pub(super) fn new(shared: Arc<Shared>, run: u64) -> Self {
        Self { shared, run }
    }

    /// End the turn now.
    ///
    /// Running tools and the model request are told to stop and not waited
    /// for. Every unanswered call gets an error result, and the text of an
    /// unfinished reply that was already emitted stays in the history.
    ///
    /// The end is stored by polling the [`Turn`](super::turn::Turn) to its end
    /// or by [`Engine::close`](super::engine::Engine::close).
    pub fn cancel(&self) {
        self.stop(Stop::End(StopReason::Cancelled));
    }

    /// Put the turn down now, so that another engine can continue it from the
    /// journal. This engine accepts no more work.
    ///
    /// Running tools and the model request are told to stop and not waited
    /// for. Their calls stay unanswered.
    ///
    /// This is stored by polling the [`Turn`](super::turn::Turn) to its end or
    /// by [`Engine::close`](super::engine::Engine::close). Until then another
    /// engine takes the turn for an interrupted one. Without a journal the
    /// [follow-ups](super::engine::Engine::follow_up) that wait are lost.
    pub fn hand_off(&self) {
        self.stop(Stop::HandOff);
    }

    fn stop(&self, stop: Stop) {
        self.shared.change(|inner| {
            let hands_off = matches!(stop, Stop::HandOff);
            if let Some((run, log)) = inner.live(self.run) {
                run.stop(log, stop);
                inner.handed_off |= hands_off;
            }
        });
    }

    /// Stop the turn before its next request and leave it open. Calls that the
    /// model made get their results first. A turn that the model has answered
    /// ends instead.
    pub fn yield_now(&self) {
        self.shared.change(|inner| {
            if let Some((run, _)) = inner.live(self.run) {
                run.yield_soon();
            }
        });
    }

    /// Add messages to the turn before its next request. Returns once the
    /// steer is accepted, and with a journal once that is durable.
    ///
    /// A steer that the model did not see when the turn stops leaves the
    /// conversation and comes back in
    /// [`TurnOutcome::unplaced`](super::event::TurnOutcome::unplaced). If the
    /// turn ends with an error, the host knows such a steer by the missing
    /// [`TurnEvent::Input`](super::event::TurnEvent::Input). It is lost if the
    /// process dies before the host has learned of it. `id` is used once per
    /// turn.
    pub async fn steer(&self, id: String, input: Vec<Message>) -> Result<(), SteerError> {
        let seq = self.shared.change(|inner| {
            let (run, log) = inner.live(self.run).ok_or(SteerError::TurnStopped)?;
            run.accept_steer(log, id, input)
        })?;
        self.shared.stored(seq).await.map_err(SteerError::Runtime)
    }

    /// Take a steer back that the model has not seen.
    pub async fn withdraw(&self, id: &str) -> Result<Withdrawn, RuntimeError> {
        let withdrawn = self.shared.change(|inner| {
            inner
                .live(self.run)
                .filter(|(_, log)| log.state.steers().any(|steer| steer.id == id))
                .map(|(_, log)| log.record(Change::InputWithdrawn { id: id.to_owned() }))
                .transpose()
        })?;
        match withdrawn {
            Some(seq) => {
                self.shared.stored(seq).await?;
                Ok(Withdrawn::Withdrawn)
            }
            None => Ok(Withdrawn::AlreadyPlaced),
        }
    }

    /// Whether the turn only waits for tools that get their result from
    /// outside this process, and the host has seen every event so far.
    ///
    /// The turn cannot continue by itself then. It says so once it has polled
    /// every call and found no result, which leaves the stream pending. A host
    /// that asks each time right after that does not miss the moment.
    pub fn is_waiting(&self) -> bool {
        self.shared
            .lock()
            .live(self.run)
            .is_some_and(|(run, _)| run.is_waiting())
    }
}

/// What became of a steer that was taken back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Withdrawn {
    /// The model will not see the steer.
    Withdrawn,
    /// The steer is part of the history, or no steer with this ID waits in a
    /// running turn.
    AlreadyPlaced,
}
