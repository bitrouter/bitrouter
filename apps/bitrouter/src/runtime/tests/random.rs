//! Random conversations. Whatever happens, what an engine knows is what its
//! journal adds up to.
//!
//! Nothing here runs by itself: a die decides whether the next thing to move
//! is the model, a tool, the journal, a control or the end of the process. So
//! a case repeats exactly, and a turn is only polled when it was woken.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use async_trait::async_trait;
use bitrouter_ai::types::{Content, FinishReason, Message, Role};
use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt};
use tokio::task::unconstrained;

use super::TestResult;
use super::journal::{Fault, MemoryJournal};
use super::script::{Answer, Host, call_content, delta, lock, outline, reply, text_content, user};
use crate::runtime::control::Withdrawn;
use crate::runtime::engine::{Engine, PromptOptions, ResumeOptions};
use crate::runtime::error::RuntimeError;
use crate::runtime::event::{StopReason, TurnEvent};
use crate::runtime::history::{HistoryPolicy, HistoryView, Replacement};
use crate::runtime::model::{HostError, ModelEvent, ModelRequest};
use crate::runtime::record::{Change, TurnId};
use crate::runtime::state::State;
use crate::runtime::turn::Turn;

/// The splitmix64 generator.
struct Dice(u64);

impl Dice {
    fn below(&mut self, sides: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        mixed ^= mixed >> 31;
        // The remainder is smaller than `sides`.
        usize::try_from(mixed % sides.max(1) as u64).unwrap_or(0)
    }

    fn once_in(&mut self, sides: usize) -> bool {
        self.below(sides) == 0
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> Option<T> {
        from.get(self.below(from.len())).copied()
    }

    fn summary(&mut self) -> Replacement {
        Replacement {
            messages: vec![user("summary")],
            // The last one is out of range.
            open_from: self.below(3),
        }
    }
}

/// Replaces the history now and then.
struct Summarizes(Mutex<Dice>);

#[async_trait]
impl HistoryPolicy for Summarizes {
    async fn before_request(&self, _: HistoryView) -> Result<Option<Replacement>, HostError> {
        let mut dice = lock(&self.0);
        match dice.below(12) {
            0 => Err("no summary".into()),
            1 | 2 => Ok(Some(dice.summary())),
            _ => Ok(None),
        }
    }
}

/// A model that says and calls anything. No call ID comes twice.
fn model(mut dice: Dice) -> Host {
    let mut replies = 0;
    let history = Summarizes(Mutex::new(Dice(dice.0 ^ 1)));
    let limits = (1 + dice.below(8), 1 + dice.below(4), dice.below(4000));
    let mut host = Host::answering(move |_| {
        replies += 1;
        if dice.once_in(15) {
            return Answer::Refuse("busy");
        }
        let texts: Vec<String> = (0..dice.below(3))
            .map(|part| format!("text {replies}.{part} "))
            .collect();
        let mut items: Vec<_> = texts.iter().map(|text| Ok(delta(text))).collect();
        let mut content: Vec<Content> = texts.iter().map(|text| text_content(text)).collect();
        let tools = [
            "read",
            "read",
            "write",
            "put",
            "slow_read",
            "slow_write",
            "slow_put",
            "ask",
            "none",
        ];
        for number in 0..dice.below(6) {
            let name = dice.pick(&tools).unwrap_or_default();
            content.push(call_content(&format!("{replies}.{number}"), name));
        }
        let finish = match dice.below(20) {
            0 => FinishReason::Length,
            1 => FinishReason::ContentFilter,
            2 => FinishReason::Other("paused".to_owned()),
            _ => FinishReason::ToolCalls,
        };
        let mut whole = reply(content, finish);
        whole.complete = !dice.once_in(20);
        whole.replaced = dice.once_in(10).then(|| dice.summary());
        items.push(if dice.once_in(15) {
            Err("broken".into())
        } else {
            Ok(ModelEvent::Reply(whole))
        });
        Answer::Paced(items)
    });
    host.history = Some(Arc::new(history));
    host.limits.max_model_turns = u32::try_from(limits.0).unwrap_or(1);
    host.limits.max_parallel_calls = limits.1;
    host.limits.checkpoint_after_bytes = u64::try_from(limits.2).unwrap_or(0);
    host
}

/// Whether a task was woken.
struct Woken(AtomicBool);

impl Wake for Woken {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Something that is polled only after it was woken.
struct Task<T> {
    work: T,
    woken: Arc<Woken>,
}

impl<T> Task<T> {
    fn new(work: T) -> Self {
        let woken = Arc::new(Woken(AtomicBool::new(true)));
        Self { work, woken }
    }

    fn poll<R>(&mut self, poll: impl FnOnce(&mut T, &mut Context<'_>) -> Poll<R>) -> Poll<R> {
        if !self.woken.0.swap(false, Ordering::SeqCst) {
            return Poll::Pending;
        }
        let waker = Waker::from(Arc::clone(&self.woken));
        let polled = poll(&mut self.work, &mut Context::from_waker(&waker));
        if polled.is_ready() {
            self.woken.0.store(true, Ordering::SeqCst);
        }
        polled
    }
}

/// A call that waits for the journal.
struct Waiter {
    call: BoxFuture<'static, Result<Option<Turn>, HostError>>,
    promise: Promise,
}

/// Finds a change that no crash may take away.
type Promise = Box<dyn Fn(&Change) -> bool>;

/// The promise of a call that accepts an input.
fn accepts(id: &str) -> Promise {
    let id = id.to_owned();
    Box::new(
        move |change| matches!(change, Change::InputAccepted { id: accepted, .. } if *accepted == id),
    )
}

/// The promise of a call that takes a steer back.
fn withdraws(id: &str) -> Promise {
    let id = id.to_owned();
    Box::new(move |change| matches!(change, Change::InputWithdrawn { id: back } if *back == id))
}

/// What has to be stored before a call can have an effect.
fn starts(id: &str) -> Promise {
    let id = id.to_owned();
    Box::new(move |change| matches!(change, Change::ToolIntent { calls } if calls.contains(&id)))
}

/// The part of a stream that the journal knows, too.
struct Told {
    after: u64,
    until: u64,
    events: Vec<String>,
}

/// One process that holds the conversation.
struct Process<'a> {
    host: &'a Host,
    journal: MemoryJournal,
    engine: Arc<Engine>,
    turn: Option<Task<Turn>>,
    waiters: Vec<Task<Waiter>>,
    /// The state after each record, as far as the test saw it.
    seen: BTreeMap<u64, State>,
    /// What the current stream told so far.
    telling: Told,
    told: Vec<Told>,
    /// The requests that were looked at.
    requests: usize,
    names: usize,
}

impl<'a> Process<'a> {
    async fn start(
        host: &'a Host,
        journal: MemoryJournal,
        names: usize,
    ) -> Result<Self, HostError> {
        let engine = Arc::new(host.engine_on(&journal).await?);
        let found = state(&engine);
        assert_eq!(found, journal.folded()?, "a checkpoint changes nothing");
        // From here on an append is stored when the die says so.
        journal.hold_after(0);
        Ok(Self {
            host,
            journal,
            engine,
            turn: None,
            waiters: Vec::new(),
            seen: BTreeMap::from([(found.seq(), found)]),
            telling: Told {
                after: 0,
                until: 0,
                events: Vec::new(),
            },
            told: Vec::new(),
            requests: host.model.requests().len(),
            names,
        })
    }

    fn name(&mut self, prefix: &str) -> String {
        self.names += 1;
        format!("{prefix}{}", self.names)
    }

    fn look(&mut self) {
        let state = state(&self.engine);
        let known = self
            .seen
            .entry(state.seq())
            .or_insert_with(|| state.clone());
        assert_eq!(*known, state, "the state changed without a record");
    }

    fn run(&mut self, turn: Turn, after: u64) {
        self.telling.after = after;
        self.telling.events.clear();
        self.turn = Some(Task::new(turn));
    }

    /// Start or continue a turn, if that is possible.
    fn begin(&mut self, dice: &mut Dice) -> Result<(), HostError> {
        let after = state(&self.engine).seq();
        let turn = if dice.once_in(2) {
            self.engine.resume(ResumeOptions::default()).ok().flatten()
        } else {
            let name = self.name("t");
            let last = state(&self.engine)
                .last_turn()
                .map(|last| last.turn_id.clone());
            let options = PromptOptions {
                turn_id: match last {
                    Some(last) if dice.once_in(4) => Some(last),
                    _ => Some(TurnId::new(name.as_str())?),
                },
                yield_at: None,
            };
            self.engine.prompt(vec![user(&name)], options).ok()
        };
        if let Some(turn) = turn {
            self.run(turn, after);
        }
        Ok(())
    }

    /// Do one thing to the conversation from outside.
    fn meddle(&mut self, dice: &mut Dice) -> Result<(), HostError> {
        if dice.once_in(6) {
            let name = self.name("f");
            let (id, input) = (TurnId::new(name.as_str())?, vec![user(&name)]);
            let engine = Arc::clone(&self.engine);
            let call = async move { Ok(engine.follow_up(id, input).await?) };
            self.wait(call, accepts(&name));
            return Ok(());
        }
        let Some(turn) = &self.turn else {
            return self.begin(dice);
        };
        let control = turn.work.control();
        match dice.below(20) {
            0 => control.cancel(),
            1 => control.hand_off(),
            2 => self.turn = None,
            3 => drop(self.waiters.pop()),
            4 => {
                let engine = Arc::clone(&self.engine);
                let call = async move {
                    engine.close().await?;
                    Ok(None)
                };
                self.wait(call, Box::new(|_| true));
            }
            5 => control.yield_now(),
            6..10 => {
                let waits = state(&self.engine);
                let steers: Vec<&str> = waits.steers().map(|steer| steer.id.as_str()).collect();
                let steer = dice.pick(&steers).unwrap_or("none").to_owned();
                let promise = withdraws(&steer);
                let call = async move {
                    match control.withdraw(&steer).await? {
                        Withdrawn::Withdrawn => Ok(None),
                        Withdrawn::AlreadyPlaced => Err("too late".into()),
                    }
                };
                self.wait(call, promise);
            }
            _ => {
                let id = self.name("s");
                let (promise, input) = (accepts(&id), vec![user(&id)]);
                let call = async move {
                    control.steer(id, input).await?;
                    Ok(None)
                };
                self.wait(call, promise);
            }
        }
        Ok(())
    }

    fn wait(
        &mut self,
        call: impl Future<Output = Result<Option<Turn>, HostError>> + Send + 'static,
        promise: Promise,
    ) {
        let call = call.boxed();
        self.waiters.push(Task::new(Waiter { call, promise }));
    }

    /// Let the model, a tool or the journal go one step on. Returns whether
    /// one of them could.
    fn let_go(&self, dice: &mut Dice) -> bool {
        let running = self.host.tools.running();
        let place = dice.below(running.len());
        let tool = || {
            let id = running.get(place);
            id.is_some_and(|id| self.host.tools.finish(id, "ok").is_ok())
        };
        let model = || self.host.model.go_on();
        let journal = || self.journal.let_one_finish();
        match dice.below(3) {
            0 => tool() || model() || journal(),
            1 => model() || journal() || tool(),
            _ => journal() || tool() || model(),
        }
    }

    /// Poll everything that was woken.
    fn poll(&mut self) -> TestResult {
        for mut waiter in std::mem::take(&mut self.waiters) {
            let polled = waiter.poll(|waiter, cx| waiter.call.poll_unpin(cx));
            self.look();
            match polled {
                Poll::Pending => self.waiters.push(waiter),
                Poll::Ready(Ok(Some(turn))) => {
                    let after = state(&self.engine).seq();
                    self.run(turn, after);
                }
                Poll::Ready(Ok(None)) => assert!(
                    self.journal.has_durable(waiter.work.promise)?,
                    "a promise can be forgotten"
                ),
                Poll::Ready(Err(_)) => {}
            }
        }
        while let Some(turn) = &mut self.turn {
            match turn.poll(Turn::poll_next_unpin) {
                Poll::Pending => break,
                Poll::Ready(Some(Ok(event))) => self.hear(&event)?,
                Poll::Ready(last) => {
                    if last.is_none() {
                        self.hear_end()?;
                    }
                    self.turn = None;
                }
            }
            self.look();
        }
        for request in self.host.model.requests_after(self.requests) {
            self.requests += 1;
            self.check_request(&request)?;
        }
        Ok(())
    }

    /// A request starts when no crash can take its turn, its run and the
    /// beginning of its history away.
    fn check_request(&self, request: &ModelRequest) -> TestResult {
        let live = state(&self.engine);
        let durable = self.journal.after_crash(false).folded()?;
        let open = durable.open().ok_or("no open turn")?;
        assert_eq!(open.turn_id, request.turn_id);
        assert_eq!(durable.messages().first(), request.prompt.messages.first());
        // The model can have refused the request already.
        if let Some(live) = live.open() {
            assert_eq!((open.standing, open.crashes), (live.standing, live.crashes));
        }
        Ok(())
    }

    fn hear(&mut self, event: &TurnEvent) -> TestResult {
        match event {
            TurnEvent::Model(_) => {}
            TurnEvent::ToolStart { call, .. } => {
                let harmless = !["write", "slow_write", "put", "slow_put"].contains(&&*call.name);
                assert!(
                    harmless || self.journal.has_durable(starts(&call.id))?,
                    "{} runs, but nobody will know",
                    call.id
                );
            }
            TurnEvent::StepEnd { .. } => self.telling.events.push("step".to_owned()),
            TurnEvent::ToolEnd { call_id, output } => {
                self.telling.events.push(format!("{call_id}: {output:?}"));
            }
            TurnEvent::HistoryReplaced { .. } => self.telling.events.push("replaced".to_owned()),
            // The input that opens a turn is told later than it is recorded.
            TurnEvent::Input { id, .. } if !id.starts_with('s') => {}
            TurnEvent::Input { id, .. } => self.telling.events.push(id.clone()),
        }
        Ok(())
    }

    /// The stream ended without an error.
    fn hear_end(&mut self) -> TestResult {
        let stored = self.journal.after_crash(false).folded()?;
        let Some(turn) = &self.turn else {
            return Ok(());
        };
        let outcome = turn.work.outcome().ok_or("no outcome")?;
        let stays = outcome.handed_off || outcome.stop == StopReason::Yielded;
        assert_eq!(stored.open().is_some(), stays, "{outcome:?}");
        assert!(stored.steers().next().is_none());
        for (steer, _) in &outcome.unplaced {
            assert!(self.journal.has_durable(withdraws(steer))?);
        }
        self.told.push(Told {
            after: self.telling.after,
            until: stored.seq(),
            events: std::mem::take(&mut self.telling.events),
        });
        Ok(())
    }

    /// Compare what the test saw with what was stored.
    fn check(&self) -> TestResult {
        let records = self.journal.records()?;
        let mut state = State::default();
        for record in &records {
            state.apply(record)?;
            if let Some(seen) = self.seen.get(&record.seq) {
                assert_eq!(*seen, state);
            }
        }
        for told in &self.told {
            let stored: Vec<String> = records
                .iter()
                .filter(|record| told.after < record.seq && record.seq <= told.until)
                .flat_map(|record| lines(&record.change))
                .collect();
            assert_eq!(told.events, stored);
        }
        Ok(())
    }

    /// Let everything go on until nothing is left to do.
    fn finish(&mut self, dice: &mut Dice) -> TestResult {
        loop {
            self.poll()?;
            if self.let_go(dice) {
                continue;
            }
            assert!(
                self.turn.is_none() && self.waiters.is_empty(),
                "somebody waits for something that has happened"
            );
            let after = state(&self.engine).seq();
            match self.engine.resume(ResumeOptions::default()) {
                Ok(Some(turn)) => self.run(turn, after),
                // After a hand-off the next process goes on.
                Ok(None) | Err(RuntimeError::HandedOff) => return Ok(()),
                Err(RuntimeError::Closed) => {
                    assert_eq!(state(&self.engine), self.journal.folded()?);
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}

fn state(engine: &Engine) -> State {
    engine.shared.lock().log.state.clone()
}

/// What a stream tells about a change, in the words of the test.
fn lines(change: &Change) -> Vec<String> {
    match change {
        Change::StepEnded { .. } => vec!["step".to_owned()],
        Change::ToolResult { call_id, output } => vec![format!("{call_id}: {output:?}")],
        Change::HistoryReplaced { .. } => vec!["replaced".to_owned()],
        Change::TurnProgress { placed, .. } => placed
            .iter()
            .filter(|id| id.starts_with('s'))
            .cloned()
            .collect(),
        _ => Vec::new(),
    }
}

/// Every call of the history has its result directly behind it, in order.
fn is_whole(messages: &[Message]) -> bool {
    let mut open = VecDeque::new();
    for message in messages {
        if !open.is_empty() && message.role != Role::Tool {
            return false;
        }
        for part in &message.content {
            match part {
                Content::ToolCall { id, .. } => open.push_back(id),
                Content::ToolResult { call_id, .. } if open.pop_front() != Some(call_id) => {
                    return false;
                }
                _ => {}
            }
        }
    }
    open.is_empty()
}

/// Play one conversation through several processes. Returns the kinds of its
/// records.
async fn play(seed: u64) -> Result<BTreeSet<&'static str>, HostError> {
    let mut dice = Dice(seed);
    let host = model(Dice(!seed));
    let mut journal = MemoryJournal::new();
    let mut names = 0;
    for (meddles, breaks) in [(true, true), (true, true), (true, false), (false, false)] {
        let mut process = Process::start(&host, journal, names).await?;
        if breaks {
            let fault = dice.pick(&[Fault::Fail, Fault::Lose, Fault::Land]);
            let fault = fault.ok_or("no fault")?;
            process.journal.break_at(dice.below(25), fault);
        }
        let steps = if meddles { dice.below(80) } else { 0 };
        for _ in 0..steps {
            if dice.once_in(4) {
                process.meddle(&mut dice)?;
            } else {
                process.let_go(&mut dice);
            }
            process.look();
            process.poll()?;
        }
        if !breaks {
            process.finish(&mut dice)?;
        }
        process.check()?;
        names = process.names;
        journal = process.journal.after_crash(dice.once_in(2));
    }

    let end = journal.folded()?;
    assert!(end.open().is_none() && end.steers().next().is_none());
    assert!(is_whole(&end.messages()), "{:?}", outline(&end.messages()));
    for request in host.model.requests() {
        let messages = request.prompt.messages;
        assert!(is_whole(&messages), "{:?}", outline(&messages));
    }
    assert!(host.tools.repeated_effects().is_empty());
    Ok(journal.batches()?.into_iter().flatten().collect())
}

#[tokio::test]
async fn whatever_happens_is_in_the_journal() -> TestResult {
    let mut kinds = BTreeSet::new();
    for seed in 0..200 {
        // The last one that is printed is the one that failed.
        println!("seed {seed}");
        kinds.extend(unconstrained(play(seed)).await?);
    }
    // Only a conversation that comes from elsewhere is missing.
    assert_eq!(kinds.len(), 12, "{kinds:?}");
    Ok(())
}
