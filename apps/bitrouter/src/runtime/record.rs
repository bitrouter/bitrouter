//! The stored form of every change of a conversation.

use std::collections::BTreeSet;
use std::fmt;

use bitrouter_ai::types::{
    Content, FinishReason, Message, ProviderMetadata, ToolResultOutput, Usage,
};
use serde::{Deserialize, Serialize};

use super::error::RuntimeError;
use super::event::StopReason;

/// The version of the stored format. Only this version is read: a record of
/// another version can mean something else under the same name.
pub const SPEC_VERSION: &str = "1.0.0-beta.1";

/// The longest turn ID.
const MAX_TURN_ID: usize = 128;

/// Identifies a turn. The same ID asks for the same turn again, so that a
/// caller can repeat a request without starting a second turn.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct TurnId(String);

impl TurnId {
    /// Accept 1 to 128 letters, digits, `.`, `_` and `-`.
    pub fn new(id: impl Into<String>) -> Result<Self, RuntimeError> {
        let id = id.into();
        let allowed = |byte: u8| byte.is_ascii_alphanumeric() || b"._-".contains(&byte);
        if id.is_empty() || id.len() > MAX_TURN_ID || !id.bytes().all(allowed) {
            return Err(RuntimeError::InvalidInput(
                "a turn ID has 1 to 128 letters, digits, '.', '_' or '-'".to_owned(),
            ));
        }
        Ok(Self(id))
    }

    /// Make a new random ID.
    pub fn generate() -> Self {
        Self(format!("turn_{}", uuid::Uuid::new_v4().simple()))
    }

    /// The ID as text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TurnId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl TryFrom<String> for TurnId {
    type Error = RuntimeError;

    fn try_from(id: String) -> Result<Self, Self::Error> {
        Self::new(id)
    }
}

impl From<TurnId> for String {
    fn from(id: TurnId) -> Self {
        id.0
    }
}

/// One change of a conversation.
///
/// Nothing is flattened, because serde cannot refuse unknown members of a
/// flattened type, and a member this version does not know may change the
/// meaning of the record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    /// Always [`SPEC_VERSION`].
    pub spec_version: String,
    /// The position of the record in the conversation, from 1 and without
    /// gaps.
    pub seq: u64,
    /// The number of turns opened so far, including one this record opens.
    pub turn: u64,
    /// What changed.
    pub change: Change,
}

/// What a record changes.
///
/// A kind without members is an empty struct variant: serde ignores the extra
/// members of a unit variant instead of refusing them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Change {
    /// The conversation starts with messages from elsewhere.
    ConversationSeeded {
        /// The messages.
        messages: Vec<Message>,
        /// The turn the messages end in, if it is not finished.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        open: Option<OpenTurn>,
    },
    /// An input waits for its place in the history.
    InputAccepted {
        /// The ID of the input. A prompt and a follow-up have the ID of their
        /// turn.
        id: String,
        /// What the input is.
        input: InputKind,
        /// The messages.
        messages: Vec<Message>,
    },
    /// A waiting input is taken back.
    InputWithdrawn {
        /// The ID of the input.
        id: String,
    },
    /// New messages for the model. Opens the turn if none is open.
    TurnProgress {
        /// The turn.
        turn_id: TurnId,
        /// The messages the runtime adds itself.
        messages: Vec<Message>,
        /// The waiting inputs that follow them.
        placed: Vec<String>,
    },
    /// The model replied.
    StepEnded {
        /// The content, verbatim.
        content: Vec<Content>,
        /// Why the provider stopped, verbatim.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        finish_reason: Option<FinishReason>,
        /// The usage of the request, if it is known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
    },
    /// Calls start.
    ToolIntent {
        /// The IDs of the calls.
        calls: Vec<String>,
    },
    /// A call has its result.
    ToolResult {
        /// The ID of the call.
        call_id: String,
        /// The result.
        output: ToolResultOutput,
    },
    /// The turn ended.
    TurnCommitted {
        /// Why it stopped.
        stop: StopReason,
        /// Why the provider stopped its last reply.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        finish_reason: Option<FinishReason>,
        /// The usage of the run that ended the turn, if it is known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
        /// The replies of the turn.
        steps: u32,
    },
    /// The turn ended with an error. What it added to the history stays.
    TurnFailed {
        /// The text of the error.
        message: String,
        /// The turn was stopped because process after process died in it.
        crash_loop: bool,
    },
    /// The turn stopped before a request and stays open.
    TurnYielded {},
    /// The turn was put down and stays open.
    TurnHandedOff {},
    /// A process continues the open turn.
    TurnResumed {
        /// How often a process died while it ran the turn.
        crashes: u32,
    },
    /// Another history takes the place of the current one.
    HistoryReplaced {
        /// The whole new history.
        messages: Vec<Message>,
        /// The index of the first message of the open turn.
        open_from: usize,
    },
}

impl Change {
    /// Whether the record has to be durable before the work it precedes: a
    /// request, a tool, the answer to a caller, or the end of the turn's
    /// stream.
    ///
    /// An intent is not one by itself: that depends on the tools, which the
    /// record does not describe.
    pub(super) fn is_barrier(&self) -> bool {
        match self {
            Self::ConversationSeeded { .. }
            | Self::InputAccepted { .. }
            | Self::InputWithdrawn { .. }
            | Self::TurnCommitted { .. }
            | Self::TurnFailed { .. }
            | Self::TurnYielded {}
            | Self::TurnHandedOff {}
            | Self::TurnResumed { .. }
            | Self::HistoryReplaced { .. } => true,
            // Opening a turn is one, which depends on the state.
            Self::TurnProgress { .. }
            | Self::StepEnded { .. }
            | Self::ToolIntent { .. }
            | Self::ToolResult { .. } => false,
        }
    }
}

/// What an accepted input is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputKind {
    /// Opens a turn at once.
    Prompt,
    /// Joins the open turn before its next request.
    Steer,
    /// Opens a turn of its own later.
    FollowUp,
}

/// An unfinished turn at the end of a starting conversation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenTurn {
    /// The turn.
    pub turn_id: TurnId,
    /// The index of the turn's first message.
    pub from: usize,
    /// The unanswered calls that never started. Every other unanswered call
    /// may have run.
    pub not_started: BTreeSet<String>,
}

/// The data of one append.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    records: Vec<Record>,
}

/// Write the data of one append.
///
/// The data is read again before it is stored, because one record that cannot
/// be read makes the whole conversation unreadable. Content of a provider or a
/// tool can be such a case: JSON is written at any depth, but not read.
pub(super) fn encode(records: Vec<Record>) -> Result<Vec<u8>, serde_json::Error> {
    for record in &records {
        match &record.change {
            Change::StepEnded { content, .. } => check_depth(content)?,
            Change::ToolResult { call_id, output } => check_depth(&[Content::ToolResult {
                call_id: call_id.clone(),
                tool_name: None,
                output: output.clone(),
                dynamic: false,
                provider_metadata: ProviderMetadata::new(),
            }])?,
            _ => {}
        }
    }
    let data = serde_json::to_vec(&Batch { records })?;
    decode(&data)?;
    Ok(data)
}

/// The levels of JSON around the content of a message in the record of a
/// replaced history. Content is nested deeper nowhere.
const LEVELS_AROUND_CONTENT: usize = 6;

/// Check that content can be read again wherever it goes. What a reply or a
/// tool adds is stored at the top of its own record first, and later inside a
/// whole history. If only the first of them could be read, no history with
/// this content could be stored any more.
pub(super) fn check_depth(content: &[Content]) -> Result<(), serde_json::Error> {
    let mut data = vec![b'['; LEVELS_AROUND_CONTENT];
    serde_json::to_writer(&mut data, content)?;
    data.extend([b']'; LEVELS_AROUND_CONTENT]);
    serde_json::from_slice::<serde_json::Value>(&data).map(drop)
}

/// Read the data of one append.
pub(super) fn decode(data: &[u8]) -> Result<Vec<Record>, serde_json::Error> {
    serde_json::from_slice::<Batch>(data).map(|batch| batch.records)
}
