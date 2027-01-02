//! One conversation: opening it, starting its turns and exporting it.

use std::collections::BTreeMap;
use std::sync::Arc;

use bitrouter_ai::types::{Content, Message, Prompt, Role, ToolResultOutput};
use tokio::time::Instant;

use super::checkpoint::{Checkpoint, Metadata, MetadataDifference};
use super::error::RuntimeError;
use super::event::{StopReason, TurnOutcome};
use super::history::HistoryPolicy;
use super::journal::{Journal, Loaded};
use super::model::Model;
use super::record::{Change, InputKind, OpenTurn, TurnId, decode};
use super::run::{Beginning, Call, Stop};
use super::shared::{Host, Inner, Log, Shared};
use super::state::{LastTurn, Standing, State, TurnEnd};
use super::tool::{INTERRUPTED_RUNNING, Resolved, Tool, ToolCall, Toolbox};
use super::turn::Turn;
use super::writer::Writer;

/// A turn is given up when this many processes have died in it. It is likely
/// that the turn itself kills them.
const MAX_CRASHES: u32 = 3;

/// What an engine is made of.
pub struct EngineConfig {
    /// Identifies the conversation to its tools.
    pub conversation_id: String,
    /// The settings of every request. Its `messages` are empty: the history
    /// belongs to the engine.
    pub settings: Prompt,
    /// Answers the requests.
    pub model: Arc<dyn Model>,
    /// Executes the calls.
    pub toolbox: Arc<dyn Toolbox>,
    /// Bounds the turns.
    pub limits: Limits,
    /// Decides when the history is replaced, if it ever is.
    pub history: Option<Arc<dyn HistoryPolicy>>,
}

/// The bounds of a turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// The model requests of one prompt or resume. The calls of the last reply
    /// still run.
    pub max_model_turns: u32,
    /// The concurrent calls that run at the same time. Calls that only wait do
    /// not count.
    pub max_parallel_calls: usize,
    /// How much a journal grows before the end of a turn saves a checkpoint.
    pub checkpoint_after_bytes: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_model_turns: 10,
            max_parallel_calls: 16,
            checkpoint_after_bytes: 1024 * 1024,
        }
    }
}

/// A conversation that starts from elsewhere.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Seed {
    /// The history.
    pub messages: Vec<Message>,
    /// The turn at its end, if that is not finished. It counts as handed off.
    pub open: Option<OpenTurn>,
}

/// Where a conversation comes from.
pub enum Start {
    /// From messages. Nothing is stored.
    Messages(Seed),
    /// From a checkpoint. Nothing is stored.
    Checkpoint(Checkpoint),
    /// From a journal, which also stores everything that follows.
    Journal {
        /// The journal.
        journal: Arc<dyn Journal>,
        /// The start of a conversation whose journal is still empty.
        seed: Option<Seed>,
    },
}

/// What was found when a conversation was opened.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenReport {
    /// Whether [`Engine::resume`] has something to do.
    pub turn: OpenTurnState,
    /// How the engine that wrote the checkpoint differed from this one.
    pub differences: Vec<MetadataDifference>,
}

/// What [`Engine::resume`] would continue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenTurnState {
    /// Nothing.
    None,
    /// An open turn.
    Open,
    /// A follow-up that has not started.
    FollowUpWaiting,
}

/// How a prompt runs.
#[derive(Debug, Clone, Default)]
pub struct PromptOptions {
    /// The ID of the turn, for a caller that repeats a prompt whose answer it
    /// did not get. Without one the turn gets a random ID.
    pub turn_id: Option<TurnId>,
    /// Stop before the next request after this moment.
    pub yield_at: Option<Instant>,
}

/// How a resume runs.
#[derive(Default)]
pub struct ResumeOptions<'a> {
    /// Asked about every call that may have run and whose tool is not
    /// idempotent. Without it none of them runs again.
    pub on_ambiguous: Option<&'a mut (dyn FnMut(&ToolCall) -> Ambiguous + Send)>,
    /// Stop before the next request after this moment.
    pub yield_at: Option<Instant>,
}

/// What to do with a call that may have run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ambiguous {
    /// Run the call again.
    Rerun,
    /// Tell the model that the call may have partly run.
    Fail,
}

/// One conversation.
///
/// Nothing runs by itself: an operation returns a [`Turn`], and polling it
/// does the work. At most one turn runs at a time. After a hand-off, a failed
/// journal or [`close`](Self::close), only [`messages`](Self::messages) and
/// `close` still work.
pub struct Engine {
    pub(super) shared: Arc<Shared>,
}

/// An open turn that nobody runs.
struct Interrupted {
    turn_id: TurnId,
    /// How often a process died in the turn, including this time.
    crashes: u32,
    /// The unanswered calls, and whether each may have started.
    calls: Vec<(ToolCall, bool)>,
    /// How many runs there had been.
    runs: u64,
}

impl Engine {
    /// Open a conversation. A starting conversation is stored in the journal
    /// before this returns.
    pub async fn open(
        config: EngineConfig,
        start: Start,
    ) -> Result<(Self, OpenReport), RuntimeError> {
        if !config.settings.messages.is_empty() {
            return Err(invalid("the settings of a conversation hold no messages"));
        }
        if config.limits.max_model_turns == 0 || config.limits.max_parallel_calls == 0 {
            return Err(invalid("a turn needs at least one request and one call"));
        }
        let metadata = Metadata::of(&config.settings)?;

        let mut differences = Vec::new();
        let (log, seeded) = match start {
            Start::Messages(seed) => {
                let mut log = Log::new(State::default(), None);
                log.seed(seed)?;
                (log, None)
            }
            Start::Checkpoint(checkpoint) => {
                differences = checkpoint.differences(&metadata);
                (Log::new(checkpoint.into(), None), None)
            }
            Start::Journal { journal, seed } => {
                let loaded = journal
                    .load()
                    .await
                    .map_err(|error| RuntimeError::Journal(Arc::new(error)))?;
                let empty = loaded.head.is_none();
                let head = loaded.head.clone();
                let (state, bytes) = fold(loaded, &metadata, &mut differences)?;
                let writer = Writer::new(journal, head, state.seq(), bytes);
                let mut log = Log::new(state, Some(writer));
                let seeded = match seed {
                    Some(_) if !empty => {
                        return Err(invalid("only an empty journal can start with messages"));
                    }
                    Some(seed) => Some(log.seed(seed)?),
                    None => None,
                };
                (log, seeded)
            }
        };

        let turn = if log.state.open().is_some() {
            OpenTurnState::Open
        } else if log.state.follow_ups().next().is_some() {
            OpenTurnState::FollowUpWaiting
        } else {
            OpenTurnState::None
        };
        let host = Host {
            conversation_id: config.conversation_id.into(),
            settings: config.settings,
            model: config.model,
            toolbox: config.toolbox,
            limits: config.limits,
            history: config.history,
            metadata,
        };
        let shared = Arc::new(Shared::new(host, log));
        if let Some(seq) = seeded {
            shared.stored(seq).await?;
        }
        Ok((Self { shared }, OpenReport { turn, differences }))
    }

    /// Start a turn. Without messages it continues the existing history.
    ///
    /// The ID of the open turn resumes that turn, and the ID of the turn that
    /// ended last returns its stored outcome, both without looking at `input`.
    /// A stored outcome does not say which steers were not placed.
    pub fn prompt(
        &self,
        input: Vec<Message>,
        options: PromptOptions,
    ) -> Result<Turn, RuntimeError> {
        let PromptOptions { turn_id, yield_at } = options;
        let interrupted = {
            let mut inner = self.shared.lock();
            inner.free()?;
            match Interrupted::find(&inner) {
                Some(open) if turn_id.as_ref() == Some(&open.turn_id) => open,
                Some(_) => return Err(RuntimeError::TurnOpen),
                None => return self.begin_prompt(&mut inner, input, turn_id, yield_at),
            }
        };
        self.continue_turn(
            interrupted,
            ResumeOptions {
                on_ambiguous: None,
                yield_at,
            },
        )
    }

    fn begin_prompt(
        &self,
        inner: &mut Inner,
        input: Vec<Message>,
        turn_id: Option<TurnId>,
        yield_at: Option<Instant>,
    ) -> Result<Turn, RuntimeError> {
        let state = &inner.log.state;
        if let Some(last) = state
            .last_turn()
            .filter(|last| turn_id.as_ref() == Some(&last.turn_id))
        {
            return self.stored_turn(last, state.seq());
        }
        if turn_id
            .as_ref()
            .is_some_and(|id| state.has_input(id.as_str()))
        {
            return Err(invalid("a follow-up with this turn ID is waiting"));
        }
        if !input.is_empty() || state.messages().is_empty() {
            check_input(&input).map_err(RuntimeError::InvalidInput)?;
        }

        let turn_id = turn_id.unwrap_or_else(TurnId::generate);
        let id = turn_id.as_str().to_owned();
        inner.log.record(Change::InputAccepted {
            id: id.clone(),
            input: InputKind::Prompt,
            messages: input,
        })?;
        let gate = inner.log.open_turn(&turn_id, id)?;
        Ok(self.run(
            inner,
            turn_id,
            BTreeMap::new(),
            Beginning {
                gate,
                yield_at,
                ..Beginning::default()
            },
        ))
    }

    /// Answer a repeated prompt without running anything.
    fn stored_turn(&self, last: &LastTurn, seq: u64) -> Result<Turn, RuntimeError> {
        match &last.end {
            TurnEnd::Committed {
                stop,
                finish_reason,
                usage,
                steps,
            } => Ok(Turn::ended(
                Arc::clone(&self.shared),
                last.turn_id.clone(),
                TurnOutcome {
                    stop: *stop,
                    handed_off: false,
                    usage: usage.clone(),
                    finish_reason: finish_reason.clone(),
                    steps: *steps,
                    unplaced: Vec::new(),
                },
                seq,
            )),
            TurnEnd::Failed { message } => Err(RuntimeError::TurnFailed(message.clone())),
        }
    }

    /// Continue the open turn, or else start the oldest follow-up that waits.
    /// Returns nothing if there is neither.
    pub fn resume(&self, options: ResumeOptions<'_>) -> Result<Option<Turn>, RuntimeError> {
        let interrupted = {
            let mut inner = self.shared.lock();
            inner.free()?;
            match Interrupted::find(&inner) {
                Some(open) => open,
                None => return self.begin_follow_up(&mut inner, options.yield_at),
            }
        };
        self.continue_turn(interrupted, options).map(Some)
    }

    fn begin_follow_up(
        &self,
        inner: &mut Inner,
        yield_at: Option<Instant>,
    ) -> Result<Option<Turn>, RuntimeError> {
        let Some(input) = inner.log.state.follow_ups().next() else {
            return Ok(None);
        };
        let id = input.id.clone();
        let turn_id = TurnId::new(id.as_str())?;
        let gate = inner.log.open_turn(&turn_id, id)?;
        Ok(Some(self.run(
            inner,
            turn_id,
            BTreeMap::new(),
            Beginning {
                gate,
                yield_at,
                ..Beginning::default()
            },
        )))
    }

    fn continue_turn(
        &self,
        interrupted: Interrupted,
        mut options: ResumeOptions<'_>,
    ) -> Result<Turn, RuntimeError> {
        let gives_up = interrupted.crashes >= MAX_CRASHES;
        let mut tools = BTreeMap::new();
        let mut calls = Vec::new();
        let mut lost = Vec::new();
        for (call, started) in interrupted.calls.into_iter().filter(|_| !gives_up) {
            let Resolved { call, spec, tool } = Resolved::new(&*self.shared.host.toolbox, call);
            let runs = match &tool {
                _ if !started => true,
                Some(_) => {
                    spec.idempotent
                        || options
                            .on_ambiguous
                            .as_mut()
                            .is_some_and(|ask| ask(&call) == Ambiguous::Rerun)
                }
                // Nobody knows what the call may have done, and it cannot run
                // again.
                None => false,
            };
            if runs {
                tools.extend(tool.map(|tool| (call.id.clone(), tool)));
                calls.push(Call::new(call, spec, started));
            } else {
                lost.push(call.id);
            }
        }

        let mut inner = self.shared.lock();
        inner.free()?;
        // The host was asked without the lock. What it said may be about a
        // state that another caller has changed meanwhile.
        if inner.runs() != interrupted.runs {
            return Err(RuntimeError::TurnRunning);
        }
        let gate = inner.log.record(Change::TurnResumed {
            crashes: interrupted.crashes,
        })?;
        let turn = self.run(
            &mut inner,
            interrupted.turn_id,
            tools,
            Beginning {
                gate,
                calls,
                yield_at: options.yield_at,
            },
        );
        if let Some((run, log)) = inner.running() {
            for call_id in lost {
                let value = INTERRUPTED_RUNNING.to_owned();
                if let Err(error) =
                    run.record_result(log, call_id, ToolResultOutput::ErrorText { value })
                {
                    run.stop(log, Stop::fail(error));
                    break;
                }
            }
            if gives_up {
                run.stop(log, Stop::fail(RuntimeError::CrashLoop));
            }
        }
        drop(inner);
        Ok(turn)
    }

    fn run(
        &self,
        inner: &mut Inner,
        turn_id: TurnId,
        tools: BTreeMap<String, Arc<dyn Tool>>,
        beginning: Beginning,
    ) -> Turn {
        let (run, token) = inner.begin(beginning);
        Turn::new(Arc::clone(&self.shared), turn_id, run, token, tools)
    }

    /// Accept an input for a turn of its own.
    ///
    /// Returns the turn if it can start at once. Otherwise the input waits for
    /// its place behind the turns before it, [`resume`](Self::resume) starts
    /// it, and this returns once its acceptance is durable.
    ///
    /// Without a journal an input that waits ends with this engine, for example
    /// after a hand-off. Only a [`checkpoint`](Self::checkpoint) contains it. So
    /// the host keeps the input until it gets
    /// [`TurnEvent::Input`](super::event::TurnEvent::Input) with the ID of the
    /// turn.
    pub async fn follow_up(
        &self,
        turn_id: TurnId,
        input: Vec<Message>,
    ) -> Result<Option<Turn>, RuntimeError> {
        check_input(&input).map_err(RuntimeError::InvalidInput)?;
        let (turn, accepted) = self.shared.change(|inner| {
            inner.usable()?;
            let state = &inner.log.state;
            let used = state.has_input(turn_id.as_str())
                || state.open().is_some_and(|open| open.turn_id == turn_id)
                || state
                    .last_turn()
                    .is_some_and(|last| last.turn_id == turn_id);
            if used {
                return Err(invalid("the turn ID is in use"));
            }
            let starts = inner.run.is_none()
                && state.open().is_none()
                && state.follow_ups().next().is_none();
            let accepted = inner.log.record(Change::InputAccepted {
                id: turn_id.into(),
                input: InputKind::FollowUp,
                messages: input,
            })?;
            let turn = if starts {
                self.begin_follow_up(inner, None)?
            } else {
                None
            };
            Ok((turn, accepted))
        })?;
        if turn.is_none() {
            self.shared.stored(accepted).await?;
        }
        Ok(turn)
    }

    /// Export the conversation, including the follow-ups that wait. Fails
    /// while a turn is open.
    pub fn checkpoint(&self) -> Result<Checkpoint, RuntimeError> {
        let inner = self.shared.lock();
        inner.free()?;
        if inner.log.state.open().is_some() {
            return Err(RuntimeError::TurnOpen);
        }
        Ok(inner.log.state.checkpoint(&self.shared.host.metadata))
    }

    /// The history as it is now.
    pub fn messages(&self) -> Vec<Message> {
        let messages = self.shared.lock().log.state.messages();
        // Copied after the lock is released: a history can be long.
        messages.as_ref().clone()
    }

    /// Finish the work of this engine: cancel a turn that still runs, and
    /// store everything that is not stored yet.
    ///
    /// This does not wait for the turn. Its stream ends by itself.
    pub async fn close(&self) -> Result<(), RuntimeError> {
        let seq = self.shared.change(|inner| {
            inner.closed = true;
            if let Some((run, log)) = inner.running() {
                run.stop(log, Stop::End(StopReason::Cancelled));
            }
            inner.log.state.seq()
        });
        self.shared.stored(seq).await
    }
}

impl Interrupted {
    fn find(inner: &Inner) -> Option<Self> {
        let state = &inner.log.state;
        let open = state.open()?;
        // Whoever put the turn down has said so. A turn without a word of that
        // was running when its process died.
        let died = open.standing == Standing::Running;
        Some(Self {
            turn_id: open.turn_id.clone(),
            crashes: open.crashes.saturating_add(u32::from(died)),
            calls: state
                .unanswered()
                .into_iter()
                .map(|call| {
                    let started = open.may_have_started(&call.id);
                    (call, started)
                })
                .collect(),
            runs: inner.runs(),
        })
    }
}

/// Rebuild the state of a stored conversation. Also returns how much was
/// stored behind the last checkpoint.
fn fold(
    loaded: Loaded,
    metadata: &Metadata,
    differences: &mut Vec<MetadataDifference>,
) -> Result<(State, u64), RuntimeError> {
    let invalid = |reason: String| RuntimeError::InvalidJournal(reason);
    if loaded.head.is_none() != (loaded.checkpoint.is_none() && loaded.records.is_empty()) {
        return Err(invalid("the head does not match the records".to_owned()));
    }
    let mut state = match loaded.checkpoint {
        Some(data) => {
            let checkpoint = Checkpoint::from_bytes(&data)?;
            *differences = checkpoint.differences(metadata);
            checkpoint.into()
        }
        None => State::default(),
    };
    let mut bytes = 0u64;
    for data in &loaded.records {
        bytes = bytes.saturating_add(u64::try_from(data.len()).unwrap_or(u64::MAX));
        for record in decode(data).map_err(|error| invalid(error.to_string()))? {
            state.apply(&record).map_err(invalid)?;
        }
    }
    Ok((state, bytes))
}

/// Check messages that come from outside. What the model said and what tools
/// returned only enter the history through the model and the tools.
pub(super) fn check_input(messages: &[Message]) -> Result<(), String> {
    if messages.is_empty() {
        return Err("the input holds no message".to_owned());
    }
    for message in messages {
        if matches!(message.role, Role::Assistant | Role::Tool) {
            return Err("the input holds a message of the model or a tool".to_owned());
        }
        if message
            .content
            .iter()
            .any(|part| matches!(part, Content::ToolResult { .. }))
        {
            return Err("the input holds a tool result".to_owned());
        }
    }
    Ok(())
}

fn invalid(reason: &str) -> RuntimeError {
    RuntimeError::InvalidInput(reason.to_owned())
}
