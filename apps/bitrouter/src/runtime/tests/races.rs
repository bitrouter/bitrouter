//! Controls that arrive at the worst moment, and engines that are replaced.

use std::fmt;
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;

use async_trait::async_trait;
use bitrouter_ai::types::{FinishReason, ToolResultOutput};
use futures::poll;
use tokio::task::unconstrained;
use tokio::time::Duration;

use super::TestResult;
use super::journal::MemoryJournal;
use super::script::{
    Answer, Host, call_content, calls, drain, finish, live, outline, reply, says, settle,
    text_content, user,
};
use crate::runtime::control::{TurnControl, Withdrawn};
use crate::runtime::engine::{Engine, EngineConfig, PromptOptions, ResumeOptions, Seed, Start};
use crate::runtime::error::{RuntimeError, SteerError};
use crate::runtime::event::StopReason;
use crate::runtime::journal::JournalError;
use crate::runtime::model::ModelEvent;
use crate::runtime::record::TurnId;
use crate::runtime::tool::{
    CANCELLED_RUNNING, CallContext, NOT_RUN_CANCELLED, Tool, ToolCall, ToolSpec, Toolbox,
};

fn options() -> PromptOptions {
    PromptOptions::default()
}

fn is_fenced(error: &RuntimeError) -> bool {
    matches!(error, RuntimeError::Journal(error) if matches!(**error, JournalError::Fenced))
}

#[tokio::test]
async fn a_steer_is_in_time_until_the_reply_has_ended() -> TestResult {
    let journal = MemoryJournal::new();
    let (sender, answer) = live();
    let host = Host::new([answer, says("done")]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    let control = turn.control();
    let answer = reply(vec![text_content("yes")], FinishReason::Stop);
    sender.unbounded_send(Ok(ModelEvent::Reply(answer)))?;
    assert!(settle(&mut turn).await?.is_empty());

    // The model has answered, but the request is still open.
    control.steer("s1".to_owned(), vec![user("and?")]).await?;
    drop(sender);
    journal.hold_after(journal.asked());
    assert_eq!(
        settle(&mut turn).await?,
        ["step 1", "input s1", "text done", "step 2"]
    );

    // The turn has ended, but that is not stored yet.
    let late = control.steer("s2".to_owned(), vec![user("and?")]).await;
    assert!(matches!(late, Err(SteerError::TurnStopped)), "{late:?}");
    assert_eq!(control.withdraw("s1").await?, Withdrawn::AlreadyPlaced);
    journal.release();
    finish(&mut turn).await?;
    let outcome = turn.outcome().ok_or("no outcome")?;
    assert_eq!(outcome.stop, StopReason::EndTurn);
    assert!(outcome.unplaced.is_empty());
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_control_waits_for_the_journal_and_never_for_the_turn() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([calls(&[("a", "slow_read")]), says("done")]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    settle(&mut turn).await?;
    let control = turn.control();

    // This task polls the turn, so nobody does while it waits here.
    let slow = |journal: &MemoryJournal| {
        let (journal, stored) = (journal.clone(), journal.asked());
        journal.hold_after(stored);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            journal.release();
        })
    };
    let before = journal.appends().len();
    let release = slow(&journal);
    control.steer("s1".to_owned(), vec![user("one")]).await?;
    assert_eq!(journal.appends().len(), before + 1);
    release.await?;
    let release = slow(&journal);
    assert_eq!(control.withdraw("s1").await?, Withdrawn::Withdrawn);
    assert_eq!(journal.appends().len(), before + 2);
    release.await?;
    let release = slow(&journal);
    let follow_up = engine.follow_up(TurnId::new("t2")?, vec![user("then")]);
    assert!(follow_up.await?.is_none());
    assert_eq!(journal.appends().len(), before + 3);
    release.await?;

    host.tools.finish("a", "ok")?;
    finish(&mut turn).await?;
    assert_eq!(host.model.histories()[1].len(), 3, "the steer is gone");
    Ok(())
}

#[tokio::test]
async fn the_first_stop_wins() -> TestResult {
    type Stop = fn(&TurnControl);
    let cancel: Stop = TurnControl::cancel;
    let hand_off: Stop = TurnControl::hand_off;
    for (first, second, handed_off) in [
        (cancel, hand_off, false),
        (hand_off, cancel, true),
        (cancel, cancel, false),
    ] {
        let journal = MemoryJournal::new();
        let host = Host::new([calls(&[("a", "slow_write")])]);
        let engine = host.engine_on(&journal).await?;
        let mut turn = engine.prompt(vec![user("go")], options())?;
        settle(&mut turn).await?;
        let control = turn.control();
        first(&control);
        second(&control);
        control.yield_now();
        finish(&mut turn).await?;
        let outcome = turn.outcome().ok_or("no outcome")?;
        assert_eq!(outcome.stop, StopReason::Cancelled);
        assert_eq!(outcome.handed_off, handed_off);
        let stored = journal.folded()?;
        assert_eq!(stored.open().is_some(), handed_off);
        assert_eq!(engine.checkpoint().is_err(), handed_off);

        // The end is final for every control, and for the engine, too.
        cancel(&control);
        hand_off(&control);
        drop(turn);
        engine.close().await?;
        assert_eq!(journal.folded()?, stored);
    }
    Ok(())
}

#[tokio::test]
async fn a_turn_that_was_put_down_and_dropped_is_not_cancelled() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([calls(&[("a", "slow_read")]), says("done")]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    settle(&mut turn).await?;
    turn.control().hand_off();
    drop(turn);
    assert!(host.tools.running().is_empty());
    engine.close().await?;

    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.resume(ResumeOptions::default())?.ok_or("no turn")?;
    assert_eq!(settle(&mut turn).await?, ["start a again"]);
    host.tools.finish("a", "ok")?;
    finish(&mut turn).await?;
    assert_eq!(
        outline(&engine.messages()),
        [
            "user: go",
            "assistant: call a",
            "tool: a = ok",
            "assistant: done"
        ],
        "nobody was interrupted"
    );
    Ok(())
}

#[tokio::test]
async fn an_error_of_the_host_may_look_at_the_conversation() -> TestResult {
    /// An error whose text says how far the conversation is.
    struct Detailed(Arc<Engine>);

    impl fmt::Display for Detailed {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "gone after {} messages", self.0.messages().len())
        }
    }

    impl fmt::Debug for Detailed {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            fmt::Display::fmt(self, f)
        }
    }

    impl std::error::Error for Detailed {}

    let (sender, answer) = live();
    let engine = Arc::new(Host::new([answer]).engine().await?);
    let mut turn = engine.prompt(vec![user("go")], options())?;
    sender.unbounded_send(Err(Box::new(Detailed(Arc::clone(&engine)))))?;
    let (_, error) = drain(&mut turn).await;
    let error = error.ok_or("no error")?;
    assert!(matches!(&error, RuntimeError::Model(error) if error.is::<Detailed>()));
    assert_eq!(error.to_string(), "gone after 1 messages");
    Ok(())
}

#[tokio::test]
async fn a_tool_that_panics_takes_only_its_turn_along() -> TestResult {
    struct Panics;

    #[async_trait]
    impl Tool for Panics {
        fn spec(&self) -> ToolSpec {
            ToolSpec::effect()
        }

        async fn call(&self, _: ToolCall, _: CallContext) -> ToolResultOutput {
            std::panic::resume_unwind(Box::new("a bug"))
        }
    }

    impl Toolbox for Panics {
        fn resolve(&self, _: &ToolCall) -> Option<Arc<dyn Tool>> {
            Some(Arc::new(Self))
        }
    }

    let host = Host::new([calls(&[("a", "buggy")]), says("fine")]);
    let config = EngineConfig {
        toolbox: Arc::new(Panics),
        ..host.config()
    };
    let (engine, _) = Engine::open(config, Start::Messages(Seed::default())).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    let task = tokio::spawn(async move { finish(&mut turn).await.map(drop) });
    assert!(task.await.is_err_and(|error| error.is_panic()));

    let mut next = engine.prompt(vec![user("so?")], options())?;
    finish(&mut next).await?;
    assert_eq!(
        host.model.histories()[1],
        [
            "user: go".to_owned(),
            "assistant: call a".to_owned(),
            format!("tool: a = error: {CANCELLED_RUNNING}"),
            "user: so?".to_owned(),
        ]
    );
    Ok(())
}

#[tokio::test]
async fn closing_does_not_start_a_call_whose_intent_is_being_written() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([calls(&[("a", "write")])]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    journal.hold_after(1);
    assert_eq!(settle(&mut turn).await?, ["step 1"]);
    assert_eq!(journal.asked(), 2);
    let mut close = pin!(unconstrained(engine.close()));
    assert!(poll!(&mut close).is_pending());
    journal.release();
    close.await?;
    assert!(journal.folded()?.open().is_none());

    assert_eq!(
        finish(&mut turn).await?,
        [format!("end a = error: {NOT_RUN_CANCELLED}")]
    );
    assert!(host.tools.started().is_empty());
    Ok(())
}

#[tokio::test]
async fn steers_come_back_when_no_step_is_left() -> TestResult {
    // A turn that the model has answered ends as answered, any other at the
    // limit.
    for (content, stop) in [
        (text_content("yes"), StopReason::EndTurn),
        (call_content("a", "read"), StopReason::MaxModelTurns),
    ] {
        let (sender, answer) = live();
        let mut host = Host::new([answer]);
        host.limits.max_model_turns = 1;
        let engine = host.engine().await?;
        let mut turn = engine.prompt(vec![user("go")], options())?;
        settle(&mut turn).await?;
        let control = turn.control();
        control.steer("s1".to_owned(), vec![user("and?")]).await?;
        let last = reply(vec![content], FinishReason::ToolCalls);
        sender.unbounded_send(Ok(ModelEvent::Reply(last)))?;
        drop(sender);
        finish(&mut turn).await?;
        let outcome = turn.outcome().ok_or("no outcome")?;
        assert_eq!(outcome.stop, stop);
        assert_eq!(outcome.unplaced, [("s1".to_owned(), vec![user("and?")])]);
        assert_eq!(engine.checkpoint()?.messages, engine.messages().into());
    }
    Ok(())
}

#[tokio::test]
async fn one_of_two_engines_resumes_a_turn() -> TestResult {
    let journal = MemoryJournal::new();
    let dead = Host::new([calls(&[("a", "slow_read"), ("b", "write")])]);
    let engine = dead.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    settle(&mut turn).await?;
    let journal = journal.after_crash(true);

    let (first, second) = (Host::new([says("done")]), Host::new([says("twice")]));
    let winner = first.engine_on(&journal).await?;
    let loser = second.engine_on(&journal).await?;
    let mut won = winner.resume(ResumeOptions::default())?.ok_or("no turn")?;
    let mut lost = loser.resume(ResumeOptions::default())?.ok_or("no turn")?;
    assert_eq!(settle(&mut won).await?, ["start a again"]);

    let (events, error) = drain(&mut lost).await;
    assert!(events.is_empty(), "{events:?}");
    assert!(error.as_ref().is_some_and(is_fenced), "{error:?}");
    assert!(second.tools.started().is_empty() && second.model.requests().is_empty());
    for refused in [
        loser.prompt(vec![user("more")], options()).map(drop),
        loser.resume(ResumeOptions::default()).map(drop),
        loser.checkpoint().map(drop),
        loser.close().await,
    ] {
        assert!(refused.as_ref().is_err_and(is_fenced), "{refused:?}");
    }

    first.tools.finish("a", "ok")?;
    finish(&mut won).await?;
    assert_eq!(winner.shared.lock().log.state.clone(), journal.folded()?);
    Ok(())
}

#[tokio::test]
async fn a_replaced_engine_learns_it_before_an_effect() -> TestResult {
    let journal = MemoryJournal::new();
    let old = Host::new([calls(&[("a", "write")])]);
    let engine = old.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], options())?;
    // The reply and the intent are on their way while another process takes
    // over.
    journal.hold_after(1);
    settle(&mut turn).await?;
    let journal_of_new = journal.elsewhere();
    let new = Host::new([calls(&[("b", "write")]), says("done")]);
    let taken = new.engine_on(&journal_of_new).await?;
    let mut goes_on = taken.resume(ResumeOptions::default())?.ok_or("no turn")?;
    finish(&mut goes_on).await?;

    journal.release();
    let (_, error) = drain(&mut turn).await;
    assert!(error.as_ref().is_some_and(is_fenced), "{error:?}");
    assert!(old.tools.started().is_empty());
    assert_eq!(new.tools.started(), ["b"]);
    assert_eq!(taken.shared.lock().log.state.clone(), journal.folded()?);
    Ok(())
}

#[tokio::test]
async fn a_replaced_engine_promises_nothing() -> TestResult {
    /// One call to an engine that has been replaced.
    async fn fenced<T>(call: impl Future<Output = Result<T, RuntimeError>>) -> bool {
        call.await.as_ref().err().is_some_and(is_fenced)
    }
    for call in 0..3 {
        let journal = MemoryJournal::new();
        let old = Host::new([Answer::Hang]);
        let engine = old.engine_on(&journal).await?;
        let mut turn = engine.prompt(vec![user("go")], options())?;
        let control = turn.control();
        settle(&mut turn).await?;
        control.steer("s0".to_owned(), vec![user("one")]).await?;

        let new = Host::new([says("done")]);
        let taken = new.engine_on(&journal).await?;
        let mut goes_on = taken.resume(ResumeOptions::default())?.ok_or("no turn")?;
        finish(&mut goes_on).await?;

        assert!(match call {
            0 => {
                let steer = control.steer("s1".to_owned(), vec![user("two")]).await;
                matches!(steer, Err(SteerError::Runtime(error)) if is_fenced(&error))
            }
            1 => fenced(control.withdraw("s0")).await,
            _ => fenced(engine.follow_up(TurnId::new("t2")?, vec![user("then")])).await,
        });
        // The turn stops at once, although its model never answers.
        assert!(old.model.requests()[0].cancel.is_cancelled());
        let (_, error) = drain(&mut turn).await;
        assert!(error.as_ref().is_some_and(is_fenced), "{error:?}");
    }
    Ok(())
}
