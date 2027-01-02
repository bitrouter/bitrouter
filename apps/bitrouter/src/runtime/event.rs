//! What a turn reports while it runs and when it stops.

use std::sync::Arc;

use bitrouter_ai::types::{Content, FinishReason, Message, StreamPart, ToolResultOutput, Usage};
use serde::{Deserialize, Serialize};

use super::tool::ToolCall;

/// One event of a turn, in the order in which the turn changed.
///
/// What an earlier run of the turn already stored is not reported again, with
/// the exception that [`Input`](Self::Input) describes.
#[derive(Debug, Clone, PartialEq)]
pub enum TurnEvent {
    /// A fragment of the model's reply, as the model reported it.
    Model(StreamPart),
    /// A reply ended.
    StepEnd {
        /// The step of the turn, counted from 1.
        step: u32,
        /// Why the provider stopped, verbatim.
        finish_reason: Option<FinishReason>,
        /// The usage since this prompt or resume. `None` once the usage of one
        /// step is unknown.
        usage: Option<Usage>,
        /// The content of the reply, verbatim.
        content: Arc<[Content]>,
    },
    /// A call started.
    ToolStart {
        /// The call.
        call: ToolCall,
        /// The step whose reply made the call.
        step: u32,
        /// An earlier run of the turn already started the call.
        rerun: bool,
    },
    /// A call has its result. A call that never started has no
    /// [`ToolStart`](Self::ToolStart) before this.
    ToolEnd {
        /// The ID of the call.
        call_id: String,
        /// The result, as the model reads it.
        output: ToolResultOutput,
    },
    /// A steer or a follow-up entered the turn, and the request that carries
    /// it was made.
    ///
    /// After a resume the absence of this event does not mean that the model
    /// did not see a steer: an earlier run may have placed it. A follow-up is
    /// reported by every run until the model has answered it.
    Input {
        /// The ID the input was accepted with.
        id: String,
        /// The messages of the input.
        messages: Vec<Message>,
    },
    /// The history was replaced.
    HistoryReplaced {
        /// The history from now on.
        messages: Vec<Message>,
    },
}

/// Why a turn stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    /// The last reply made no call that may run.
    ///
    /// This is not a success by itself. A reply that did not end properly, or
    /// whose provider reported an error, also ends the turn like this. What
    /// the provider said is in [`TurnOutcome::finish_reason`].
    EndTurn,
    /// The provider cut the last reply at the output limit.
    MaxOutputTokens,
    /// The turn used up its model requests.
    MaxModelTurns,
    /// The provider refused or filtered the last reply.
    Refused,
    /// The turn was cancelled or handed off.
    Cancelled,
    /// The turn stopped before a request and stays open.
    Yielded,
}

/// How a turn stopped.
#[derive(Debug, Clone, PartialEq)]
pub struct TurnOutcome {
    /// Why the turn stopped.
    pub stop: StopReason,
    /// The turn was handed off: it stays open for another engine.
    pub handed_off: bool,
    /// The usage since this prompt or resume: zero if no request was made,
    /// `None` once the usage of one request is unknown. The usage of a request
    /// that was stopped before its reply is unknown.
    pub usage: Option<Usage>,
    /// Why the provider stopped the last reply of the turn, verbatim.
    pub finish_reason: Option<FinishReason>,
    /// The replies of the turn, including those before this resume.
    pub steps: u32,
    /// The steers the model did not see, in the order they were accepted. They
    /// no longer wait in the conversation, and nothing else returns them: the
    /// outcome of a prompt that is repeated after the turn has ended lists
    /// none.
    pub unplaced: Vec<(String, Vec<Message>)>,
}
