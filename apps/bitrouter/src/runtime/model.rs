//! The seam to the language model.

use std::pin::Pin;

use async_trait::async_trait;
use bitrouter_ai::types::{Content, FinishReason, Prompt, StreamPart, Usage};
use futures_core::Stream;
use tokio_util::sync::CancellationToken;

use super::history::Replacement;
use super::record::TurnId;

/// An error of the host. The runtime passes it on unchanged, so the host can
/// downcast what it gets back.
pub type HostError = Box<dyn std::error::Error + Send + Sync>;

/// Answers model requests.
///
/// Routing, retries, fallback and metering happen inside the implementation.
/// The runtime opens one request per step and only adds up the reported usage.
///
/// Neither the future of [`open`](Self::open) nor the returned stream is
/// polled again once [`ModelRequest::cancel`] has fired: both are dropped.
/// Clean-up that has to await belongs in a task of the host that holds a clone
/// of the token.
#[async_trait]
pub trait Model: Send + Sync {
    /// Open one provider request. An error fails the turn and reaches the host
    /// unchanged.
    async fn open(&self, request: ModelRequest) -> Result<ModelStream, HostError>;
}

/// One model request.
#[derive(Debug, Clone)]
pub struct ModelRequest {
    /// The conversation's settings with its complete history.
    pub prompt: Prompt,
    /// The turn that makes the request.
    pub turn_id: TurnId,
    /// The step of the turn, counted from 1.
    pub step: u32,
    /// Fires when the answer is no longer wanted.
    pub cancel: CancellationToken,
}

/// The answer to one request: any number of parts, then exactly one
/// [`ModelEvent::Reply`] as the last item. The runtime reads the stream to its
/// end before it acts on the reply.
///
/// A reply that broke off is not a reply. The stream ends with an error then,
/// which fails the turn. Whether a reply that the provider itself calls failed,
/// with [`FinishReason::Error`], is an error or a reply is up to the model. As
/// a reply it ends the turn like any other that makes no calls.
pub type ModelStream = Pin<Box<dyn Stream<Item = Result<ModelEvent, HostError>> + Send>>;

/// One item of a [`ModelStream`].
#[derive(Debug, Clone, PartialEq)]
pub enum ModelEvent {
    /// A fragment of the reply, passed on to the host in order.
    Part(StreamPart),
    /// The whole reply.
    Reply(ModelReply),
}

/// A whole reply.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelReply {
    /// The content, verbatim and in the provider's order.
    pub content: Vec<Content>,
    /// Why the provider stopped, verbatim.
    ///
    /// The calls of the reply run only after [`FinishReason::Stop`] and
    /// [`FinishReason::ToolCalls`]. [`FinishReason::Length`] ends the turn with
    /// [`MaxOutputTokens`](super::event::StopReason::MaxOutputTokens),
    /// [`FinishReason::ContentFilter`] with
    /// [`Refused`](super::event::StopReason::Refused), and anything else with
    /// [`EndTurn`](super::event::StopReason::EndTurn).
    pub finish_reason: Option<FinishReason>,
    /// The host certifies that the reply ended properly. Only then may its
    /// calls run: a call that was cut off can still hold valid arguments.
    pub complete: bool,
    /// The usage of the request. `None` means unknown, never zero.
    pub usage: Option<Usage>,
    /// The history the provider put in place of the request's before it wrote
    /// this reply. Ignored if it breaks a rule of [`Replacement`].
    pub replaced: Option<Replacement>,
}

impl ModelReply {
    /// Whether the calls of the reply may run.
    pub(super) fn may_run(&self) -> bool {
        self.complete
            && matches!(
                self.finish_reason,
                Some(FinishReason::Stop | FinishReason::ToolCalls)
            )
    }
}
