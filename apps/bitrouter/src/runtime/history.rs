//! Replacing the history of a conversation, for example by a summary.

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use bitrouter_ai::types::{Content, Message, Usage};
use tokio_util::sync::CancellationToken;

use super::model::HostError;
use super::record::check_depth;

/// Decides before each model request whether the history is replaced.
///
/// The runtime applies a replacement, it does not decide when one is due and
/// does not write summaries.
///
/// The future may never be polled again once [`HistoryView::cancel`] has
/// fired: it is dropped.
#[async_trait]
pub trait HistoryPolicy: Send + Sync {
    /// The history to use from now on, or `None` to keep it. An error and a
    /// history that breaks a rule of [`Replacement`] also keep it: the request
    /// can still succeed then.
    ///
    /// Waiting steers are not part of the view. They enter after the
    /// replacement, so that it cannot cover them.
    async fn before_request(&self, view: HistoryView) -> Result<Option<Replacement>, HostError>;
}

/// The history a policy decides about.
#[derive(Debug, Clone)]
pub struct HistoryView {
    /// The whole history.
    pub messages: Arc<[Message]>,
    /// The index of the first message of the open turn.
    pub open_from: usize,
    /// The usage of the last reply of the conversation, if it is known.
    pub last_usage: Option<Usage>,
    /// Fires when the answer is no longer wanted.
    pub cancel: CancellationToken,
}

/// A history that takes the place of the current one.
///
/// The open turn has to be able to continue on it: from
/// [`open_from`](Self::open_from) on, every call has its result behind it,
/// unless the provider executed it, and every result has its call before it.
/// And no JSON in it is nested so deep that it could not be read again.
///
/// A replacement that breaks one of these rules is ignored. The turn goes on
/// with its history, and the only sign is that no
/// [`HistoryReplaced`](super::event::TurnEvent::HistoryReplaced) follows.
#[derive(Debug, Clone, PartialEq)]
pub struct Replacement {
    /// The whole new history.
    pub messages: Vec<Message>,
    /// The index of the first message of the open turn in the new history, at
    /// most the number of its messages.
    pub open_from: usize,
}

impl Replacement {
    /// Whether the open turn can continue on this history and the journal can
    /// hold it. A provider refuses a call without its result, and a result
    /// without its call.
    pub(super) fn is_usable(&self) -> bool {
        let Some(open) = self.messages.get(self.open_from..) else {
            return false;
        };
        let mut provider_executed = BTreeSet::new();
        let mut unanswered = BTreeSet::new();
        for part in open.iter().flat_map(|message| &message.content) {
            match part {
                Content::ToolCall {
                    id,
                    provider_executed: true,
                    ..
                } => {
                    provider_executed.insert(id);
                }
                Content::ToolCall { id, .. } if !unanswered.insert(id) => return false,
                // One result answers one call, also if the ID is used again.
                Content::ToolResult { call_id, .. }
                    if !unanswered.remove(call_id) && !provider_executed.contains(call_id) =>
                {
                    return false;
                }
                _ => {}
            }
        }
        unanswered.is_empty()
            && self
                .messages
                .iter()
                .all(|message| check_depth(&message.content).is_ok())
    }
}
