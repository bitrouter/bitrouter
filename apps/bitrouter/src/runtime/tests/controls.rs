//! What the controls do to a turn, at every moment of its life.

use std::future::Future;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;

use bitrouter_ai::types::{FinishReason, ToolResultOutput};
use futures::{StreamExt, poll};
use tokio::task::unconstrained;
use tokio::time::{Duration, timeout};

use super::TestResult;
use super::journal::{Fault, MemoryJournal};
use super::script::{
    Answer, Host, call_content, calls, delta, drain, event_line, finish, live, lock, outline,
    output, reply, says, settle, text_content, user,
};
use crate::runtime::control::{TurnControl, Withdrawn};
use crate::runtime::engine::{Engine, PromptOptions, ResumeOptions, Seed, Start};
use crate::runtime::error::{RuntimeError, SteerError};
use crate::runtime::event::StopReason;
use crate::runtime::model::ModelEvent;
use crate::runtime::record::TurnId;
use crate::runtime::tool::{
    CANCELLED_RUNNING, CallContext, NOT_RUN_CANCELLED, Tool, ToolCall, ToolSpec, Toolbox,
};
use crate::runtime::turn::Turn;

fn options() -> PromptOptions {
    PromptOptions::default()
}

fn stop(turn: &Turn) -> Result<StopReason, &'static str> {
    turn.outcome()
        .map(|outcome| outcome.stop)
        .ok_or("no outcome")
}

fn unplaced(turn: &Turn) -> Vec<String> {
    turn.outcome().map_or_else(Vec::new, |outcome| {
        outcome.unplaced.iter().map(|(id, _)| id.clone()).collect()
    })
}

/// Drive a future on this task until it is done, or fail if it waits for
/// something that only the turn could do.
async fn at_once<T>(future: impl Future<Output = T>) -> Result<T, &'static str> {
    match poll!(pin!(unconstrained(future))) {
        Poll::Ready(value) => Ok(value),
        Poll::Pending => Err("the control waits for the turn"),
    }
}

#[tokio::test]
async fn steers_enter_before_the_next_request_in_order() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([calls(&[("a", "slow_read")]), says("done")]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    let control = turn.control();
    at_once(control.steer("s1".to_owned(), vec![user("early")])).await??;
    assert_eq!(
        settle(&mut turn).await?,
        ["input s1", "step 1", "start a"],
        "a steer before the first poll is in the first request"
    );
    at_once(control.steer("s2".to_owned(), vec![user("two"), user("parts")])).await??;
    at_once(control.steer("s3".to_owned(), vec![user("three")])).await??;
    host.tools.finish("a", "ok")?;
    assert_eq!(
        finish(&mut turn).await?,
        ["end a = ok", "input s2", "input s3", "text done", "step 2"]
    );
    assert_eq!(host.model.histories()[0], ["user: go", "user: early"]);
    assert_eq!(
        host.model.histories()[1][2..],
        [
            "assistant: call a",
            "tool: a = ok",
            "user: two",
            "user: parts",
            "user: three"
        ]
    );
    assert_eq!(engine.shared.lock().log.state.clone(), journal.folded()?);
    Ok(())
}

#[tokio::test]
async fn a_steer_keeps_an_answered_turn_going() -> TestResult {
    let (sender, answer) = live();
    let host = Host::new([answer, says("and more")]);
    let engine = host.engine().await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    settle(&mut turn).await?;
    let control = turn.control();
    control.steer("s1".to_owned(), vec![user("wait")]).await?;
    sender.unbounded_send(Ok(ModelEvent::Reply(reply(
        vec![text_content("done")],
        FinishReason::Stop,
    ))))?;
    drop(sender);
    assert_eq!(
        finish(&mut turn).await?,
        ["step 1", "input s1", "text and more", "step 2"]
    );
    assert!(unplaced(&turn).is_empty());
    Ok(())
}

#[tokio::test]
async fn a_steer_that_was_not_placed_comes_back() -> TestResult {
    let text = || vec![text_content("cut")];
    let mut incomplete = reply(text(), FinishReason::Stop);
    incomplete.complete = false;
    for last in [
        incomplete,
        reply(text(), FinishReason::Length),
        reply(text(), FinishReason::ContentFilter),
        reply(
            vec![call_content("a", "read")],
            FinishReason::Other("odd".to_owned()),
        ),
    ] {
        let journal = MemoryJournal::new();
        let (sender, answer) = live();
        let host = Host::new([answer, says("next")]);
        let engine = host.engine_on(&journal).await?;
        let mut turn = engine.prompt(vec![user("go")], options())?;
        settle(&mut turn).await?;
        let control = turn.control();
        control.steer("s1".to_owned(), vec![user("one")]).await?;
        control.steer("s2".to_owned(), vec![user("two")]).await?;
        sender.unbounded_send(Ok(ModelEvent::Reply(last)))?;
        drop(sender);
        finish(&mut turn).await?;
        assert_eq!(unplaced(&turn), ["s1", "s2"]);
        assert_eq!(host.model.requests().len(), 1);

        let mut next = engine.prompt(vec![user("again")], options())?;
        finish(&mut next).await?;
        let history = host.model.histories().pop().ok_or("no request")?;
        assert_eq!(history.last().map(String::as_str), Some("user: again"));
        assert!(
            !history.contains(&"user: one".to_owned()),
            "it does not enter the next turn"
        );
        assert_eq!(engine.shared.lock().log.state.clone(), journal.folded()?);
    }
    Ok(())
}

#[tokio::test]
async fn a_steer_is_checked_and_counts_once() -> TestResult {
    let (_sender, answer) = live();
    let host = Host::new([answer]);
    let engine = host.engine().await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    settle(&mut turn).await?;
    let control = turn.control();
    assert!(matches!(
        control.steer("s1".to_owned(), Vec::new()).await,
        Err(SteerError::InvalidInput(_))
    ));
    control.steer("s1".to_owned(), vec![user("a")]).await?;
    assert!(matches!(
        control.steer("s1".to_owned(), vec![user("a")]).await,
        Err(SteerError::DuplicateId)
    ));
    assert_eq!(control.withdraw("s1").await?, Withdrawn::Withdrawn);
    assert_eq!(control.withdraw("s1").await?, Withdrawn::AlreadyPlaced);
    assert!(
        matches!(
            control.steer("s1".to_owned(), vec![user("a")]).await,
            Err(SteerError::DuplicateId)
        ),
        "a withdrawn ID is used up as well"
    );
    engine
        .follow_up(TurnId::new("t2")?, vec![user("later")])
        .await?;
    assert!(
        matches!(
            control.steer("t2".to_owned(), vec![user("b")]).await,
            Err(SteerError::DuplicateId)
        ),
        "a follow-up that waits has this ID"
    );
    control.cancel();
    assert!(matches!(
        control.steer("s2".to_owned(), vec![user("b")]).await,
        Err(SteerError::TurnStopped)
    ));
    assert_eq!(control.withdraw("s2").await?, Withdrawn::AlreadyPlaced);
    Ok(())
}

#[tokio::test]
async fn a_steer_can_be_taken_back_until_a_request_carries_it() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([calls(&[("a", "slow_read")]), Answer::Hang]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    settle(&mut turn).await?;
    let control = turn.control();
    control.steer("s1".to_owned(), vec![user("one")]).await?;
    control.steer("s2".to_owned(), vec![user("two")]).await?;
    assert_eq!(
        at_once(control.withdraw("s1")).await??,
        Withdrawn::Withdrawn,
        "the task that polls the turn can wait for it"
    );
    host.tools.finish("a", "ok")?;
    assert_eq!(settle(&mut turn).await?, ["end a = ok", "input s2"]);
    assert_eq!(control.withdraw("s2").await?, Withdrawn::AlreadyPlaced);
    drop(turn);
    engine.close().await?;
    assert_eq!(engine.shared.lock().log.state.clone(), journal.folded()?);
    Ok(())
}

#[tokio::test]
async fn cancelling_during_a_reply_keeps_the_text_that_was_seen() -> TestResult {
    let journal = MemoryJournal::new();
    let (sender, answer) = live();
    let host = Host::new([answer, says("ok")]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    settle(&mut turn).await?;
    sender.unbounded_send(Ok(delta("hel")))?;
    sender.unbounded_send(Ok(delta("lo")))?;
    assert_eq!(settle(&mut turn).await?, ["text hel", "text lo"]);
    sender.unbounded_send(Ok(delta(" never seen")))?;

    turn.control().cancel();
    assert!(host.model.requests()[0].cancel.is_cancelled());
    turn.control().cancel();
    assert!(finish(&mut turn).await?.is_empty());
    assert!(sender.is_closed(), "the stream is dropped");
    let outcome = turn.outcome().ok_or("no outcome")?;
    assert_eq!(outcome.stop, StopReason::Cancelled);
    assert!(!outcome.handed_off);
    assert_eq!(outcome.usage, None, "nobody knows what the request used");

    let mut next = engine.prompt(vec![user("so?")], options())?;
    finish(&mut next).await?;
    assert_eq!(
        host.model.histories()[1],
        ["user: go", "assistant: hello", "user: so?"]
    );
    assert_eq!(engine.shared.lock().log.state.clone(), journal.folded()?);
    Ok(())
}

#[tokio::test]
async fn cancelling_while_a_request_opens_stops_it() -> TestResult {
    let host = Host::new([Answer::Hang]);
    let engine = host.engine().await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    settle(&mut turn).await?;
    turn.control().cancel();
    assert!(host.model.requests()[0].cancel.is_cancelled());
    finish(&mut turn).await?;
    assert_eq!(stop(&turn)?, StopReason::Cancelled);
    assert_eq!(outline(&engine.messages()), ["user: go"]);
    Ok(())
}

#[tokio::test]
async fn cancelling_answers_every_call() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([calls(&[
        ("a", "slow_read"),
        ("b", "read"),
        ("c", "slow_write"),
    ])]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    settle(&mut turn).await?;
    turn.control().cancel();
    assert!(host.tools.context("a")?.cancel.is_cancelled());
    assert_eq!(
        finish(&mut turn).await?,
        [
            format!("end a = error: {CANCELLED_RUNNING}"),
            format!("end c = error: {NOT_RUN_CANCELLED}"),
        ]
    );
    assert!(host.tools.running().is_empty(), "the tools are dropped");
    assert_eq!(
        outline(&engine.messages())[2],
        format!("tool: a = error: {CANCELLED_RUNNING}, b = ok, c = error: {NOT_RUN_CANCELLED}")
    );
    assert_eq!(engine.shared.lock().log.state.clone(), journal.folded()?);
    Ok(())
}

#[tokio::test]
async fn a_call_whose_intent_is_being_written_did_not_run() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([calls(&[("a", "write")])]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    journal.hold_after(1);
    assert_eq!(settle(&mut turn).await?, ["step 1"]);
    turn.control().cancel();
    assert_eq!(
        settle(&mut turn).await?,
        [format!("end a = error: {NOT_RUN_CANCELLED}")]
    );
    assert!(turn.outcome().is_none(), "the end is not stored yet");
    journal.release();
    finish(&mut turn).await?;
    assert_eq!(stop(&turn)?, StopReason::Cancelled);
    assert!(host.tools.started().is_empty());
    Ok(())
}

#[tokio::test]
async fn dropping_a_turn_cancels_it() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([calls(&[("a", "slow_write")]), says("ok")]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    settle(&mut turn).await?;
    let control = turn.control();
    let context = host.tools.context("a")?;
    drop(turn);
    assert!(context.cancel.is_cancelled());
    control.hand_off();
    control.cancel();

    // The engine is free at once, and the next turn stores the end of the
    // dropped one.
    let mut next = engine.prompt(vec![user("so?")], options())?;
    finish(&mut next).await?;
    assert_eq!(
        host.model.histories()[1][2],
        format!("tool: a = error: {CANCELLED_RUNNING}")
    );
    assert_eq!(engine.shared.lock().log.state.clone(), journal.folded()?);
    Ok(())
}

#[tokio::test]
async fn a_control_does_not_reach_the_next_turn() -> TestResult {
    let host = Host::new([says("one"), calls(&[("a", "slow_read")]), says("two")]);
    let engine = host.engine().await?;
    let mut first = engine.prompt(vec![user("go")], options())?;
    finish(&mut first).await?;
    let old = first.control();

    let mut second = engine.prompt(vec![user("more")], options())?;
    settle(&mut second).await?;
    old.cancel();
    old.hand_off();
    old.yield_now();
    assert!(matches!(
        old.steer("s1".to_owned(), vec![user("x")]).await,
        Err(SteerError::TurnStopped)
    ));
    drop(first);
    host.tools.finish("a", "ok")?;
    finish(&mut second).await?;
    assert_eq!(stop(&second)?, StopReason::EndTurn);
    Ok(())
}

#[tokio::test]
async fn a_hand_off_leaves_the_turn_open_for_another_engine() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([calls(&[("a", "slow_read"), ("b", "write")])]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    settle(&mut turn).await?;
    let control = turn.control();
    control.steer("s1".to_owned(), vec![user("late")]).await?;
    control.hand_off();
    control.cancel();
    assert!(
        finish(&mut turn).await?.is_empty(),
        "no results are made up"
    );
    let outcome = turn.outcome().ok_or("no outcome")?;
    assert!(outcome.handed_off);
    assert_eq!(outcome.stop, StopReason::Cancelled);
    assert_eq!(unplaced(&turn), ["s1"]);
    assert!(matches!(
        engine.prompt(vec![user("more")], options()),
        Err(RuntimeError::HandedOff)
    ));
    assert!(matches!(engine.checkpoint(), Err(RuntimeError::HandedOff)));
    assert_eq!(engine.messages().len(), 2);
    engine.close().await?;

    let other = Host::new([says("done")]);
    let engine = other.engine_on(&journal).await?;
    let mut turn = engine
        .resume(ResumeOptions::default())?
        .ok_or("no turn to resume")?;
    assert_eq!(settle(&mut turn).await?, ["start a again"]);
    other.tools.finish("a", "ok")?;
    assert_eq!(
        finish(&mut turn).await?,
        ["end a = ok", "start b", "end b = ok", "text done", "step 2"]
    );
    assert!(
        !outline(&engine.messages())
            .iter()
            .any(|line| line.contains("interruption")),
        "a turn that was put down was not interrupted"
    );
    Ok(())
}

#[tokio::test]
async fn closing_ends_a_turn_that_runs() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([calls(&[("a", "slow_read")])]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    settle(&mut turn).await?;
    at_once(engine.close()).await??;
    assert!(journal.folded()?.open().is_none());
    assert_eq!(
        finish(&mut turn).await?,
        [format!("end a = error: {CANCELLED_RUNNING}")]
    );
    assert_eq!(stop(&turn)?, StopReason::Cancelled);
    assert!(matches!(
        engine.resume(ResumeOptions::default()),
        Err(RuntimeError::Closed)
    ));
    assert_eq!(engine.messages().len(), 3);
    Ok(())
}

#[tokio::test]
async fn a_turn_that_only_waits_says_so_once_everything_was_delivered() -> TestResult {
    let host = Host::new([
        calls(&[("a", "ask"), ("b", "slow_read"), ("c", "slow_write")]),
        says("done"),
    ]);
    let engine = host.engine().await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    let control = turn.control();
    assert!(!control.is_waiting());
    for event in ["step 1", "start a", "start b"] {
        let next = turn.next().await.ok_or("no event")??;
        assert_eq!(event_line(&next), event);
        assert!(!control.is_waiting(), "a reader still runs");
    }
    assert!(settle(&mut turn).await?.is_empty());
    host.tools.finish("b", "ok")?;
    assert!(!control.is_waiting());
    let event = turn.next().await.ok_or("no event")??;
    assert_eq!(event_line(&event), "end b = ok");
    assert!(settle(&mut turn).await?.is_empty());
    assert!(
        control.is_waiting(),
        "a call behind the one that waits cannot start"
    );
    control.yield_now();
    assert!(settle(&mut turn).await?.is_empty());
    assert!(control.is_waiting(), "a yield does not end the wait");

    host.tools.finish("a", "ok")?;
    let event = turn.next().await.ok_or("no event")??;
    assert_eq!(event_line(&event), "end a = ok");
    assert!(!control.is_waiting());
    settle(&mut turn).await?;
    host.tools.finish("c", "ok")?;
    finish(&mut turn).await?;
    assert_eq!(stop(&turn)?, StopReason::Yielded);
    assert!(!control.is_waiting());
    Ok(())
}

#[tokio::test]
async fn a_result_that_is_there_already_is_not_waited_for() -> TestResult {
    let host = Host::new([
        calls(&[("a", "ask"), ("b", "mail")]),
        calls(&[("c", "mail")]),
        says("done"),
    ]);
    let engine = host.engine().await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    let control = turn.control();
    for event in ["step 1", "start a", "start b", "end b = ok"] {
        let next = turn.next().await.ok_or("no event")??;
        assert_eq!(event_line(&next), event);
        assert!(!control.is_waiting(), "nobody looked for the result yet");
    }
    assert!(settle(&mut turn).await?.is_empty());
    assert!(control.is_waiting());

    host.tools.finish("a", "ok")?;
    while let Some(event) = turn.next().await {
        event?;
        assert!(!control.is_waiting());
    }
    assert_eq!(stop(&turn)?, StopReason::EndTurn);
    Ok(())
}

#[tokio::test]
async fn a_call_that_has_not_started_is_not_waited_for() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([calls(&[("a", "order")])]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    let control = turn.control();
    // The reply and the intent of its call do not get stored.
    journal.hold_after(1);
    assert_eq!(settle(&mut turn).await?, ["step 1"]);
    assert!(!control.is_waiting());
    journal.release();
    assert_eq!(settle(&mut turn).await?, ["start a"]);
    assert!(control.is_waiting());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_control_wakes_a_turn_that_another_task_polls() -> TestResult {
    let limit = Duration::from_secs(5);
    let journal = MemoryJournal::new();

    let host = Host::new([Answer::Hang]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    let control = turn.control();
    let driver = tokio::spawn(async move {
        let (events, error) = drain(&mut turn).await;
        (events, error.is_some(), stop(&turn))
    });
    tokio::task::yield_now().await;
    control.cancel();
    let (_, failed, stopped) = timeout(limit, driver).await??;
    assert!(!failed);
    assert_eq!(stopped?, StopReason::Cancelled);

    // The same when nothing but the journal is waited for, and the append is
    // seen by another task first.
    let host = Host::new([calls(&[("a", "write")]), says("done")]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    let control = turn.control();
    journal.hold_after(journal.asked() + 1);
    let driver = tokio::spawn(async move { finish(&mut turn).await });
    while journal.asked() < 4 {
        tokio::task::yield_now().await;
    }
    let steer =
        tokio::spawn(async move { control.steer("s1".to_owned(), vec![user("also")]).await });
    tokio::task::yield_now().await;
    journal.release();
    timeout(limit, steer).await???;
    assert_eq!(
        timeout(limit, driver).await???,
        [
            "step 1",
            "start a",
            "end a = ok",
            "input s1",
            "text done",
            "step 2"
        ]
    );
    Ok(())
}

#[tokio::test]
async fn a_stop_that_cannot_be_stored_ends_with_the_journal_error() -> TestResult {
    let journal = MemoryJournal::new();
    journal.break_at(1, Fault::Fail);
    let (_sender, answer) = live();
    let host = Host::new([answer]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    settle(&mut turn).await?;
    turn.control().cancel();
    let (_, error) = drain(&mut turn).await;
    assert!(matches!(error, Some(RuntimeError::Journal(_))), "{error:?}");
    assert!(turn.outcome().is_none());
    Ok(())
}

#[tokio::test]
async fn a_stop_that_is_stored_keeps_its_outcome() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([calls(&[("a", "slow_read")])]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    settle(&mut turn).await?;
    journal.break_at(journal.asked() + 1, Fault::Fail);
    turn.control().cancel();
    // The first one is stored together with the end of the turn.
    for (id, accepted) in [("t2", true), ("t3", false)] {
        let waits = engine.follow_up(TurnId::new(id)?, vec![user(id)]).await;
        assert_eq!(waits.is_ok(), accepted);
    }
    finish(&mut turn).await?;
    assert_eq!(stop(&turn)?, StopReason::Cancelled);
    Ok(())
}

#[tokio::test]
async fn a_turn_that_ends_by_itself_cancels_nothing() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([calls(&[("a", "read")]), says("done")]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    // The opening, the reply with its intent and the result.
    journal.hold_after(3);
    settle(&mut turn).await?;
    let mut follow_up = pin!(engine.follow_up(TurnId::new("t2")?, vec![user("later")]));
    assert!(poll!(&mut follow_up).is_pending());
    journal.release();
    finish(&mut turn).await?;
    follow_up.await?;
    assert!(!host.tools.context("a")?.cancel.is_cancelled());
    assert!(!host.model.requests()[1].cancel.is_cancelled());
    Ok(())
}

#[tokio::test]
async fn a_tool_may_use_the_controls_of_its_own_turn() -> TestResult {
    /// A tool that stops the turn it runs in.
    #[derive(Clone, Default)]
    struct Cancels(Arc<Mutex<Option<TurnControl>>>);

    #[async_trait::async_trait]
    impl Tool for Cancels {
        fn spec(&self) -> ToolSpec {
            ToolSpec::effect()
        }

        async fn call(&self, _: ToolCall, _: CallContext) -> ToolResultOutput {
            if let Some(control) = &*lock(&self.0) {
                control.cancel();
            }
            output("too late")
        }
    }

    impl Toolbox for Cancels {
        fn resolve(&self, _: &ToolCall) -> Option<Arc<dyn Tool>> {
            Some(Arc::new(self.clone()))
        }
    }

    let cancels = Cancels::default();
    let host = Host::new([calls(&[("a", "stop")])]);
    let mut config = host.config();
    config.toolbox = Arc::new(cancels.clone());
    let (engine, _) = Engine::open(config, Start::Messages(Seed::default())).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    *lock(&cancels.0) = Some(turn.control());
    assert_eq!(
        finish(&mut turn).await?,
        [
            "step 1".to_owned(),
            "start a".to_owned(),
            format!("end a = error: {CANCELLED_RUNNING}")
        ],
        "the first stop wins over the result"
    );
    assert_eq!(stop(&turn)?, StopReason::Cancelled);
    Ok(())
}
