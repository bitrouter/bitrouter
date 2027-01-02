//! A caller that did not get its answer asks again with the same turn ID.

use futures::{StreamExt, poll};
use tokio::task::unconstrained;

use super::TestResult;
use super::journal::MemoryJournal;
use super::script::{Answer, Host, calls, drain, finish, says, settle, user};
use crate::runtime::engine::{Engine, PromptOptions, ResumeOptions, Start};
use crate::runtime::error::RuntimeError;
use crate::runtime::event::StopReason;
use crate::runtime::record::TurnId;
use crate::runtime::turn::Turn;

fn ask(engine: &Engine) -> Result<Turn, RuntimeError> {
    let options = PromptOptions {
        turn_id: Some(TurnId::new("t1")?),
        yield_at: None,
    };
    engine.prompt(vec![user("go")], options)
}

#[tokio::test]
async fn an_ended_turn_is_answered_by_whoever_knows_the_conversation() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([calls(&[("a", "read")]), says("done")]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = ask(&engine)?;
    finish(&mut turn).await?;

    let from_journal = Host::new([]).engine_on(&journal).await?;
    let start = Start::Checkpoint(engine.checkpoint()?);
    let (from_checkpoint, _) = Engine::open(Host::new([]).config(), start).await?;
    for engine in [from_journal, from_checkpoint] {
        let mut again = ask(&engine)?;
        assert!(finish(&mut again).await?.is_empty());
        assert_eq!(again.outcome(), turn.outcome());
        assert_eq!(engine.messages().len(), 4, "nothing was added");
    }
    Ok(())
}

#[tokio::test]
async fn a_failed_turn_stays_failed() -> TestResult {
    let refuses = MemoryJournal::new();
    let engine = Host::new([Answer::Refuse("down")])
        .engine_on(&refuses)
        .await?;
    drain(&mut ask(&engine)?).await;

    // Three processes die in the same turn, and the fourth gives it up.
    let mut kills = MemoryJournal::new();
    for _ in 0..4 {
        let engine = Host::new([Answer::Hang]).engine_on(&kills).await?;
        let mut turn = ask(&engine)?;
        drop(settle(&mut turn).await);
        kills = kills.after_crash(true);
    }

    for (journal, text) in [(refuses, "down"), (kills, "interrupted too often")] {
        let host = Host::new([]);
        let engine = host.engine_on(&journal).await?;
        let again = ask(&engine).map(drop);
        assert!(
            matches!(&again, Err(RuntimeError::TurnFailed(reason)) if reason.contains(text)),
            "{again:?}"
        );
        assert!(engine.resume(ResumeOptions::default())?.is_none());
        assert!(host.model.requests().is_empty());
    }
    Ok(())
}

#[tokio::test]
async fn an_outcome_is_not_told_before_it_is_stored() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([calls(&[("a", "slow_write")])]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = ask(&engine)?;
    settle(&mut turn).await?;
    journal.hold_after(journal.asked());
    // Nobody waits for the end of a turn that is dropped.
    drop(turn);

    let mut again = ask(&engine)?;
    again.opened().await?;
    assert!(poll!(unconstrained(again.next())).is_pending());
    assert!(again.outcome().is_none());
    assert!(
        journal.folded()?.open().is_some(),
        "a crash repeats the turn"
    );

    journal.release();
    assert!(finish(&mut again).await?.is_empty());
    let outcome = again.outcome().ok_or("no outcome")?;
    assert_eq!(outcome.stop, StopReason::Cancelled);
    assert!(journal.after_crash(false).folded()?.open().is_none());
    Ok(())
}
