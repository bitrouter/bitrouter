//! The state of a conversation: what its records add up to.

use std::collections::BTreeSet;
use std::sync::Arc;

use bitrouter_ai::types::{
    Content, FinishReason, Message, ProviderMetadata, Role, ToolResultOutput, Usage,
};
use serde::{Deserialize, Serialize};

use super::checkpoint::{Checkpoint, FollowUp, Metadata};
use super::event::StopReason;
use super::record::{Change, InputKind, OpenTurn, Record, SPEC_VERSION, TurnId};
use super::tool::{ToolCall, call_names, calls_in};

/// A conversation as its records describe it.
///
/// It changes only through [`apply`](Self::apply), so the state of a running
/// engine and the state read back from a journal cannot drift apart.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct State {
    /// Shared, so that a copy for a request can be made after the engine's
    /// lock is released.
    messages: Arc<Vec<Message>>,
    open: Option<Open>,
    /// Accepted inputs that have no place in the history yet, oldest first.
    waiting: Vec<Input>,
    last_turn: Option<LastTurn>,
    last_usage: Option<Usage>,
    /// The number of turns opened so far.
    turn: u64,
    /// The sequence number of the last record.
    seq: u64,
}

/// The open turn.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Open {
    pub(super) turn_id: TurnId,
    /// The index of the turn's first message.
    pub(super) from: usize,
    /// The replies of the turn.
    pub(super) steps: u32,
    /// How the provider stopped the last reply.
    pub(super) finish_reason: Option<FinishReason>,
    /// The turn ends with a reply without calls. Only a waiting steer keeps it
    /// going.
    pub(super) replied: bool,
    pub(super) standing: Standing,
    /// The input of the follow-up that opened the turn, until the model has
    /// answered it.
    pub(super) follow_up: Option<Vec<Message>>,
    /// How often a process died while it ran the turn.
    pub(super) crashes: u32,
    /// The model knows that the turn was interrupted.
    told: bool,
    /// The calls of the last reply that may have started.
    intents: BTreeSet<String>,
    /// Every steer the turn ever accepted. An ID is not used twice.
    steers: BTreeSet<String>,
}

impl Open {
    fn new(turn_id: TurnId, from: usize) -> Self {
        Self {
            turn_id,
            from,
            steps: 0,
            finish_reason: None,
            replied: false,
            standing: Standing::Running,
            follow_up: None,
            crashes: 0,
            told: false,
            intents: BTreeSet::new(),
            steers: BTreeSet::new(),
        }
    }

    /// Whether the next request has to tell the model about an interruption.
    /// It is told once: repeating the message or moving it would change the
    /// beginning of the prompt that the provider has already seen.
    pub(super) fn owes_notice(&self) -> bool {
        self.crashes > 0 && !self.told
    }

    /// Whether the unanswered call `id` may have started.
    pub(super) fn may_have_started(&self, id: &str) -> bool {
        self.intents.contains(id)
    }

    /// Whether the turn ever accepted a steer with this ID.
    pub(super) fn had_steer(&self, id: &str) -> bool {
        self.steers.contains(id)
    }
}

/// What the last process that ran the open turn did with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Standing {
    /// It is still running the turn, or it died.
    Running,
    /// It stopped the turn on purpose.
    PutDown,
}

/// An accepted input.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Input {
    pub(super) id: String,
    pub(super) kind: InputKind,
    pub(super) messages: Vec<Message>,
}

/// The turn that ended last.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LastTurn {
    pub(super) turn_id: TurnId,
    pub(super) end: TurnEnd,
}

/// How a turn ended.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum TurnEnd {
    Committed {
        stop: StopReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        finish_reason: Option<FinishReason>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
        steps: u32,
    },
    Failed {
        message: String,
    },
}

impl State {
    /// The record that makes `change` the next change of this state.
    pub(super) fn next(&self, change: Change) -> Record {
        Record {
            spec_version: SPEC_VERSION.to_owned(),
            seq: self.seq.saturating_add(1),
            turn: self.turn_of(&change),
            change,
        }
    }

    /// The number of turns opened once `change` has happened.
    fn turn_of(&self, change: &Change) -> u64 {
        let opens = match change {
            Change::ConversationSeeded { open, .. } => open.is_some(),
            Change::TurnProgress { .. } => self.open.is_none(),
            _ => false,
        };
        self.turn.saturating_add(u64::from(opens))
    }

    /// Apply one record. The reason of a refusal says what is wrong with the
    /// record; the state must not be used any further then.
    pub(super) fn apply(&mut self, record: &Record) -> Result<(), String> {
        if record.spec_version != SPEC_VERSION {
            return Err(format!("unsupported version {:?}", record.spec_version));
        }
        if self.seq.checked_add(1) != Some(record.seq) {
            return Err(format!(
                "record {} does not follow record {}",
                record.seq, self.seq
            ));
        }
        let turn = self.turn_of(&record.change);
        if record.turn != turn {
            return Err(format!(
                "record {} names turn {} instead of {turn}",
                record.seq, record.turn
            ));
        }
        self.change(&record.change)
            .map_err(|reason| format!("record {}: {reason}", record.seq))?;
        self.seq = record.seq;
        self.turn = turn;
        Ok(())
    }

    fn change(&mut self, change: &Change) -> Result<(), String> {
        match change {
            Change::ConversationSeeded { messages, open } => self.seed(messages, open.as_ref()),
            Change::InputAccepted {
                id,
                input,
                messages,
            } => self.accept(id, *input, messages),
            Change::InputWithdrawn { id } => self.take_waiting(id).map(drop),
            Change::TurnProgress {
                turn_id,
                messages,
                placed,
            } => self.progress(turn_id, messages, placed),
            Change::StepEnded {
                content,
                finish_reason,
                usage,
            } => self.end_step(content, finish_reason.as_ref(), usage.as_ref()),
            Change::ToolIntent { calls } => {
                let unanswered = self.unanswered_ids();
                if let Some(id) = calls.iter().find(|id| !unanswered.contains(&id.as_str())) {
                    return Err(format!("no unanswered call {id:?} can start"));
                }
                self.open_turn()?.intents.extend(calls.iter().cloned());
                Ok(())
            }
            Change::ToolResult { call_id, output } => self.answer(call_id, output),
            Change::TurnCommitted {
                stop,
                finish_reason,
                usage,
                steps,
            } => self.end_turn(TurnEnd::Committed {
                stop: *stop,
                finish_reason: finish_reason.clone(),
                usage: usage.clone(),
                steps: *steps,
            }),
            Change::TurnFailed { message, .. } => self.end_turn(TurnEnd::Failed {
                message: message.clone(),
            }),
            Change::TurnYielded {} | Change::TurnHandedOff {} => {
                self.open_turn()?.standing = Standing::PutDown;
                Ok(())
            }
            Change::TurnResumed { crashes } => {
                let open = self.open_turn()?;
                open.standing = Standing::Running;
                open.crashes = *crashes;
                Ok(())
            }
            Change::HistoryReplaced {
                messages,
                open_from,
            } => {
                let open = self.open_turn()?;
                if *open_from > messages.len() {
                    return Err("the open turn starts after the last message".to_owned());
                }
                open.from = *open_from;
                self.messages = Arc::new(messages.clone());
                Ok(())
            }
        }
    }

    fn open_turn(&mut self) -> Result<&mut Open, String> {
        self.open
            .as_mut()
            .ok_or_else(|| "no turn is open".to_owned())
    }

    fn seed(&mut self, messages: &[Message], open: Option<&OpenTurn>) -> Result<(), String> {
        if self.seq != 0 {
            return Err("only the first record can start the conversation".to_owned());
        }
        self.messages = Arc::new(messages.to_vec());
        let Some(seeded) = open else { return Ok(()) };
        if seeded.from > messages.len() {
            return Err("the open turn starts after the last message".to_owned());
        }
        self.open = Some(Open {
            standing: Standing::PutDown,
            ..Open::new(seeded.turn_id.clone(), seeded.from)
        });
        let unanswered = self.unanswered_ids();
        if let Some(id) = seeded
            .not_started
            .iter()
            .find(|id| !unanswered.contains(&id.as_str()))
        {
            return Err(format!("call {id:?} is not waiting for a result"));
        }
        let intents = unanswered
            .into_iter()
            .filter(|id| !seeded.not_started.contains(*id))
            .map(str::to_owned)
            .collect();
        self.open_turn()?.intents = intents;
        Ok(())
    }

    fn accept(&mut self, id: &str, kind: InputKind, messages: &[Message]) -> Result<(), String> {
        if self.has_input(id) {
            return Err(format!("input {id:?} waits already"));
        }
        match kind {
            InputKind::Prompt => {}
            InputKind::Steer => {
                if !self.open_turn()?.steers.insert(id.to_owned()) {
                    return Err(format!("the turn already had a steer {id:?}"));
                }
            }
            InputKind::FollowUp => {
                TurnId::new(id).map_err(|error| error.to_string())?;
            }
        }
        self.waiting.push(Input {
            id: id.to_owned(),
            kind,
            messages: messages.to_vec(),
        });
        Ok(())
    }

    fn take_waiting(&mut self, id: &str) -> Result<Input, String> {
        let position = self
            .waiting
            .iter()
            .position(|input| input.id == id)
            .ok_or_else(|| format!("no input {id:?} is waiting"))?;
        Ok(self.waiting.remove(position))
    }

    fn progress(
        &mut self,
        turn_id: &TurnId,
        messages: &[Message],
        placed: &[String],
    ) -> Result<(), String> {
        let inputs = placed
            .iter()
            .map(|id| self.take_waiting(id))
            .collect::<Result<Vec<_>, _>>()?;
        let from = self.messages.len();
        let open = self
            .open
            .get_or_insert_with(|| Open::new(turn_id.clone(), from));
        if open.turn_id != *turn_id {
            return Err(format!("turn {} is still open", open.turn_id));
        }
        open.replied = false;
        open.told |= !messages.is_empty();
        if let Some(input) = inputs
            .iter()
            .find(|input| input.kind == InputKind::FollowUp)
        {
            open.follow_up = Some(input.messages.clone());
        }
        let history = Arc::make_mut(&mut self.messages);
        history.extend_from_slice(messages);
        history.extend(inputs.into_iter().flat_map(|input| input.messages));
        Ok(())
    }

    fn end_step(
        &mut self,
        content: &[Content],
        finish_reason: Option<&FinishReason>,
        usage: Option<&Usage>,
    ) -> Result<(), String> {
        let open = self.open_turn()?;
        open.steps = open.steps.saturating_add(1);
        open.finish_reason = finish_reason.cloned();
        open.replied = call_names(content).next().is_none();
        open.follow_up = None;
        open.intents.clear();
        self.last_usage = usage.cloned();
        // A provider refuses an assistant message without content.
        if !content.is_empty() {
            Arc::make_mut(&mut self.messages).push(Message {
                role: Role::Assistant,
                content: content.to_vec(),
                prefix: None,
            });
        }
        Ok(())
    }

    /// Put a result into the Tool messages behind its reply, in the order of
    /// the calls. A reopened conversation can already have other messages
    /// there, and a result must not end up behind them.
    fn answer(&mut self, call_id: &str, output: &ToolResultOutput) -> Result<(), String> {
        let unanswered = self.unanswered_ids().contains(&call_id);
        let Some((reply, content)) = self.last_calls().filter(|_| unanswered) else {
            return Err(format!("no unanswered call {call_id:?} has a result"));
        };
        let order: Vec<String> = call_names(content).map(|(id, _)| id.to_owned()).collect();
        let tool_name = call_names(content)
            .find(|(id, _)| *id == call_id)
            .map(|(_, name)| name.to_owned());
        let place = |id: &str| order.iter().position(|call| call == id);
        let position = place(call_id);
        let result = Content::ToolResult {
            call_id: call_id.to_owned(),
            tool_name,
            output: output.clone(),
            dynamic: false,
            provider_metadata: ProviderMetadata::new(),
        };
        let history = Arc::make_mut(&mut self.messages);
        let mut last = None;
        for message in history
            .iter_mut()
            .skip(reply + 1)
            .take_while(|message| message.role == Role::Tool)
        {
            let later = message.content.iter().position(
                |part| matches!(part, Content::ToolResult { call_id, .. } if place(call_id) > position),
            );
            if let Some(later) = later {
                message.content.insert(later, result);
                return Ok(());
            }
            last = Some(message);
        }
        match last {
            Some(message) => message.content.push(result),
            None => history.insert(
                reply + 1,
                Message {
                    role: Role::Tool,
                    content: vec![result],
                    prefix: None,
                },
            ),
        }
        Ok(())
    }

    fn end_turn(&mut self, end: TurnEnd) -> Result<(), String> {
        if let Some(id) = self.unanswered_ids().first() {
            return Err(format!("the turn ends without a result for call {id:?}"));
        }
        let turn_id = self.open_turn()?.turn_id.clone();
        self.open = None;
        self.last_turn = Some(LastTurn { turn_id, end });
        // A steer belongs to its turn and must not enter the next one.
        self.waiting.retain(|input| input.kind != InputKind::Steer);
        Ok(())
    }

    /// The last message of the open turn with calls: its index and content.
    ///
    /// An old history can use a call ID again, so neither calls before this
    /// message nor results before it count.
    fn last_calls(&self) -> Option<(usize, &[Content])> {
        let open = self.open.as_ref()?;
        self.messages
            .iter()
            .enumerate()
            .skip(open.from)
            .rev()
            .find(|(_, message)| {
                message.role == Role::Assistant && call_names(&message.content).next().is_some()
            })
            .map(|(index, message)| (index, message.content.as_slice()))
    }

    /// The calls that have a result behind the message `reply`.
    fn answered(&self, reply: usize) -> BTreeSet<&str> {
        self.messages
            .iter()
            .skip(reply + 1)
            .flat_map(|message| &message.content)
            .filter_map(|part| match part {
                Content::ToolResult { call_id, .. } => Some(call_id.as_str()),
                _ => None,
            })
            .collect()
    }

    /// The IDs of the [`unanswered`](Self::unanswered) calls.
    fn unanswered_ids(&self) -> Vec<&str> {
        let Some((reply, content)) = self.last_calls() else {
            return Vec::new();
        };
        let mut seen = self.answered(reply);
        call_names(content)
            .map(|(id, _)| id)
            .filter(|id| seen.insert(id))
            .collect()
    }

    /// The calls that still need a result, in the order of the model. Of
    /// several calls with the same ID only the first counts, because a result
    /// cannot tell them apart.
    pub(super) fn unanswered(&self) -> Vec<ToolCall> {
        let mut ids = self.unanswered_ids().into_iter().peekable();
        let content = self.last_calls().map_or(&[][..], |(_, content)| content);
        calls_in(content)
            .into_iter()
            .filter(|call| ids.next_if(|id| *id == call.id).is_some())
            .collect()
    }

    /// The history, and how many of its messages precede the reply whose calls
    /// run.
    pub(super) fn before_calls(&self) -> (Arc<Vec<Message>>, usize) {
        let reply = self.last_calls().map_or(0, |(reply, _)| reply);
        (Arc::clone(&self.messages), reply)
    }

    /// The whole history.
    pub(super) fn messages(&self) -> Arc<Vec<Message>> {
        Arc::clone(&self.messages)
    }

    /// The open turn.
    pub(super) fn open(&self) -> Option<&Open> {
        self.open.as_ref()
    }

    /// The turn that ended last.
    pub(super) fn last_turn(&self) -> Option<&LastTurn> {
        self.last_turn.as_ref()
    }

    /// The usage of the last reply of the conversation.
    pub(super) fn last_usage(&self) -> Option<&Usage> {
        self.last_usage.as_ref()
    }

    /// The number of turns opened so far.
    pub(super) fn turns(&self) -> u64 {
        self.turn
    }

    /// The sequence number of the last record.
    pub(super) fn seq(&self) -> u64 {
        self.seq
    }

    /// Whether an input with this ID waits for its place.
    pub(super) fn has_input(&self, id: &str) -> bool {
        self.waiting.iter().any(|input| input.id == id)
    }

    /// The steers that the model has not seen, in the order of acceptance.
    pub(super) fn steers(&self) -> impl Iterator<Item = &Input> {
        self.waiting
            .iter()
            .filter(|input| input.kind == InputKind::Steer)
    }

    /// The follow-ups that have not started, in the order of acceptance.
    pub(super) fn follow_ups(&self) -> impl Iterator<Item = &Input> {
        self.waiting
            .iter()
            .filter(|input| input.kind == InputKind::FollowUp)
    }

    /// Export the conversation. An open turn has no place in a checkpoint, so
    /// the caller checks for one first.
    pub(super) fn checkpoint(&self, metadata: &Metadata) -> Checkpoint {
        Checkpoint {
            spec_version: SPEC_VERSION.to_owned(),
            runtime_version: metadata.runtime_version.clone(),
            tool_schema_hash: metadata.tool_schema_hash.clone(),
            model: metadata.model.clone(),
            messages: Arc::clone(&self.messages),
            follow_ups: self
                .follow_ups()
                .map(|input| FollowUp {
                    turn_id: input.id.clone(),
                    messages: input.messages.clone(),
                })
                .collect(),
            last_turn: self.last_turn.clone().map(Box::new),
            last_usage: self.last_usage.clone().map(Box::new),
            turn: self.turn,
            seq: self.seq,
        }
    }
}

impl From<Checkpoint> for State {
    fn from(checkpoint: Checkpoint) -> Self {
        Self {
            messages: checkpoint.messages,
            open: None,
            waiting: checkpoint
                .follow_ups
                .into_iter()
                .map(|follow_up| Input {
                    id: follow_up.turn_id,
                    kind: InputKind::FollowUp,
                    messages: follow_up.messages,
                })
                .collect(),
            last_turn: checkpoint.last_turn.map(|last| *last),
            last_usage: checkpoint.last_usage.map(|usage| *usage),
            turn: checkpoint.turn,
            seq: checkpoint.seq,
        }
    }
}
