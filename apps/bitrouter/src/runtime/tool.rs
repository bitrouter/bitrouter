//! The seam to the tools, and the results the runtime makes up itself.

use std::fmt;
use std::sync::Arc;

use async_trait::async_trait;
use bitrouter_ai::types::{Content, Message, ProviderMetadata, ToolResultOutput};
use tokio_util::sync::CancellationToken;

use super::record::TurnId;

/// The result of a call in a reply that was cut off.
pub const NOT_RUN_CUT: &str = "Not run: the reply did not end properly.";

/// The result of a call that had not started when its turn was stopped.
pub const NOT_RUN_CANCELLED: &str = "Not run: the turn was stopped first.";

/// The result of a call that was running when its turn was stopped.
pub const CANCELLED_RUNNING: &str =
    "The turn was stopped while this tool was running, so it may have partly run.";

/// The result of a call that was running when an earlier process stopped.
pub const INTERRUPTED_RUNNING: &str = "The gateway stopped while this tool was running, so it may \
have partly run. Check its effects before running it again.";

/// What the runtime has to know about a tool to order and repeat its calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolSpec {
    /// Running the same call twice has the effect of running it once, so an
    /// interrupted call may run again under its ID.
    pub idempotent: bool,
    /// The call changes something, so no other call may overlap it.
    pub writes: bool,
    /// The call only waits for a result from outside this process. It takes no
    /// slot of the parallel limit.
    ///
    /// A result that is there already has to be returned by the first poll.
    /// As long as the call is pending, the host is told that the turn
    /// [waits](super::control::TurnControl::is_waiting) and may put it down.
    /// Look into a channel of tokio with `try_recv` before awaiting it: once
    /// its task has used up its budget, it is pending even with a value in it.
    pub waits: bool,
}

impl ToolSpec {
    /// A tool that only reads.
    pub fn reader() -> Self {
        Self {
            idempotent: true,
            writes: false,
            waits: false,
        }
    }

    /// A tool whose calls have an effect each time they run.
    pub fn effect() -> Self {
        Self {
            idempotent: false,
            writes: true,
            waits: false,
        }
    }

    /// A reader that only waits for an outside result.
    pub fn waiting() -> Self {
        Self {
            waits: true,
            ..Self::reader()
        }
    }

    /// Whether calls may overlap each other and start before their intent is
    /// stored: losing the record of such a call loses nothing.
    pub(super) fn is_reader(&self) -> bool {
        self.idempotent && !self.writes
    }
}

/// One call of the model.
#[derive(Clone, PartialEq)]
pub struct ToolCall {
    /// The ID of the call. It stays the same when the call runs again.
    pub id: String,
    /// The name of the tool.
    pub name: String,
    /// The arguments as the model wrote them, unchecked.
    pub arguments: String,
    /// The provider's metadata of the call.
    pub provider_metadata: ProviderMetadata,
}

impl fmt::Debug for ToolCall {
    /// Leaves the metadata out: it can hold opaque values of the provider that
    /// do not belong in a log.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ToolCall")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("arguments", &self.arguments)
            .finish_non_exhaustive()
    }
}

/// What a call gets to know about its surroundings.
#[derive(Debug, Clone)]
pub struct CallContext {
    /// Fires when the result is no longer wanted.
    pub cancel: CancellationToken,
    /// The conversation the call belongs to.
    pub conversation_id: Arc<str>,
    /// The turn the call belongs to.
    pub turn_id: TurnId,
    /// The step whose reply made the call.
    pub step: u32,
    /// The call was already started once, by an earlier run of the turn.
    pub rerun: bool,
    /// The conversation before the reply that made the call.
    pub conversation: Arc<[Message]>,
}

/// One executable tool.
///
/// The runtime orders calls, it does not authorize them: checking arguments
/// and permissions is the tool's own work, and a refusal is an error result.
#[async_trait]
pub trait Tool: Send + Sync {
    /// How calls of this tool are ordered and repeated. Asked once per call.
    fn spec(&self) -> ToolSpec;

    /// Run one call. A failure is an error result for the model and does not
    /// fail the turn.
    ///
    /// The future may never be polled again once [`CallContext::cancel`] has
    /// fired: it is dropped. Clean-up that has to await belongs in a task of
    /// the host that holds a clone of the token.
    async fn call(&self, call: ToolCall, context: CallContext) -> ToolResultOutput;
}

/// Finds the tool of a call. The declarations the model sees are part of the
/// conversation's settings, so the toolbox only executes.
pub trait Toolbox: Send + Sync {
    /// The tool that runs `call`. Asked once per call, after the reply that
    /// made it has ended, and again if a later run of the turn finds the call
    /// unanswered. Without a tool the call gets an error result.
    fn resolve(&self, call: &ToolCall) -> Option<Arc<dyn Tool>>;
}

/// A call with the tool that runs it.
pub(super) struct Resolved {
    pub(super) call: ToolCall,
    pub(super) spec: ToolSpec,
    pub(super) tool: Option<Arc<dyn Tool>>,
}

impl Resolved {
    /// Ask the host for the tool of `call`. This runs code of the host, so it
    /// happens outside the engine's lock.
    pub(super) fn new(toolbox: &dyn Toolbox, call: ToolCall) -> Self {
        let tool = toolbox.resolve(&call);
        Self {
            // The answer to an unknown name has no effect, like a reader's.
            spec: tool
                .as_ref()
                .map_or_else(ToolSpec::reader, |tool| tool.spec()),
            call,
            tool,
        }
    }
}

/// The calls in `content` that need a result from this process. A call the
/// provider executed is none of them.
pub(super) fn calls_in(content: &[Content]) -> Vec<ToolCall> {
    content
        .iter()
        .filter_map(|part| match part {
            Content::ToolCall {
                id,
                name,
                arguments,
                provider_executed: false,
                provider_metadata,
                ..
            } => Some(ToolCall {
                id: id.clone(),
                name: name.clone(),
                arguments: arguments.clone(),
                provider_metadata: provider_metadata.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// The IDs and names of the calls that [`calls_in`] returns.
pub(super) fn call_names(content: &[Content]) -> impl Iterator<Item = (&str, &str)> {
    content.iter().filter_map(|part| match part {
        Content::ToolCall {
            id,
            name,
            provider_executed: false,
            ..
        } => Some((id.as_str(), name.as_str())),
        _ => None,
    })
}
