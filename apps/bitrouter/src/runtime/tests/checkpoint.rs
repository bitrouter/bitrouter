//! Exporting a conversation and starting from the export.

use bitrouter_ai::types::Tool;

use super::TestResult;
use super::journal::MemoryJournal;
use super::script::{Host, calls, finish, says, settle, user};
use crate::runtime::checkpoint::{Checkpoint, MetadataMember};
use crate::runtime::engine::{Engine, OpenTurnState, PromptOptions, ResumeOptions, Start};
use crate::runtime::error::RuntimeError;
use crate::runtime::record::TurnId;

fn tool(name: &str) -> Tool {
    Tool::Function {
        name: name.to_owned(),
        description: None,
        parameters: serde_json::json!({"type": "object"}),
        strict: None,
        provider_metadata: Default::default(),
    }
}

/// An engine that has ended the turn `t1` and holds a follow-up.
async fn with_follow_up(host: &Host) -> Result<Engine, RuntimeError> {
    let engine = host.engine().await?;
    let options = PromptOptions {
        turn_id: Some(TurnId::new("t1")?),
        yield_at: None,
    };
    let mut turn = engine.prompt(vec![user("go")], options)?;
    settle(&mut turn).await?;
    engine
        .follow_up(TurnId::new("t2")?, vec![user("later")])
        .await?;
    turn.control().cancel();
    finish(&mut turn).await?;
    Ok(engine)
}

#[tokio::test]
async fn a_checkpoint_continues_where_the_engine_was() -> TestResult {
    let host = Host::new([calls(&[("a", "ask")])]);
    let engine = with_follow_up(&host).await?;
    let data = engine.checkpoint()?.to_bytes()?;
    let checkpoint = Checkpoint::from_bytes(&data)?;
    assert_eq!(checkpoint, engine.checkpoint()?);

    let other = Host::new([says("sure")]);
    let (copy, report) = Engine::open(other.config(), Start::Checkpoint(checkpoint)).await?;
    assert_eq!(report.turn, OpenTurnState::FollowUpWaiting);
    assert!(report.differences.is_empty());
    assert_eq!(
        copy.shared.lock().log.state.clone(),
        engine.shared.lock().log.state.clone(),
    );
    let repeated = PromptOptions {
        turn_id: Some(TurnId::new("t1")?),
        yield_at: None,
    };
    let mut stored = copy.prompt(vec![user("go")], repeated)?;
    assert!(finish(&mut stored).await?.is_empty());
    assert!(stored.outcome().is_some());
    let mut turn = copy
        .resume(ResumeOptions::default())?
        .ok_or("no follow-up")?;
    assert_eq!(
        finish(&mut turn).await?,
        ["input t2", "text sure", "step 1"]
    );
    Ok(())
}

#[tokio::test]
async fn a_checkpoint_of_another_engine_is_reported_and_loaded() -> TestResult {
    let mut host = Host::new([]);
    let mut config = host.config();
    config.settings.tools = vec![tool("a"), tool("b")];
    let (engine, _) = Engine::open(config, Start::Messages(Default::default())).await?;
    let checkpoint = engine.checkpoint()?;

    // The order of the declarations means nothing.
    let mut same = host.config();
    same.settings.tools = vec![tool("b"), tool("a")];
    let (_, report) = Engine::open(same, Start::Checkpoint(checkpoint.clone())).await?;
    assert_eq!(report.differences, []);

    host = Host::new([says("hi")]);
    let mut other = host.config();
    other.settings.tools = vec![tool("a")];
    other.settings.model = "another".to_owned();
    let (engine, report) = Engine::open(other, Start::Checkpoint(checkpoint)).await?;
    let members: Vec<MetadataMember> = report
        .differences
        .iter()
        .map(|difference| difference.member)
        .collect();
    assert_eq!(
        members,
        [MetadataMember::ToolSchemaHash, MetadataMember::Model]
    );
    assert_eq!(report.differences[1].stored, "scripted");
    assert_eq!(report.differences[1].current, "another");
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    finish(&mut turn).await?;
    Ok(())
}

#[test]
fn only_a_checkpoint_of_this_version_is_read() -> TestResult {
    let valid = serde_json::json!({
        "spec_version": "1.0.0-beta.1",
        "runtime_version": "x",
        "tool_schema_hash": "x",
        "model": "m",
        "messages": [],
        "follow_ups": [{"turn_id": "t1", "messages": []}],
        "turn": 0,
        "seq": 1,
    });
    Checkpoint::from_bytes(&serde_json::to_vec(&valid)?)?;
    for (member, value) in [
        ("spec_version", serde_json::json!("2.0.0")),
        ("more", serde_json::json!(1)),
        (
            "follow_ups",
            serde_json::json!([{"turn_id": "t 1", "messages": []}]),
        ),
        (
            "last_turn",
            serde_json::json!({"turn_id": "t1", "end": {"kind": "lost"}}),
        ),
    ] {
        let mut changed = valid.clone();
        changed[member] = value;
        let read = Checkpoint::from_bytes(&serde_json::to_vec(&changed)?);
        assert!(
            matches!(read, Err(RuntimeError::InvalidJournal(_))),
            "{member}"
        );
    }
    let large = vec![b' '; 32 * 1024 * 1024 + 1];
    assert!(Checkpoint::from_bytes(&large).is_err());
    Ok(())
}

#[tokio::test]
async fn a_journal_that_grew_gets_a_checkpoint_at_the_end_of_a_turn() -> TestResult {
    let journal = MemoryJournal::new();
    let mut host = Host::new([says("one"), says("two"), says("three")]);
    host.limits.checkpoint_after_bytes = 1;
    let engine = host.engine_on(&journal).await?;

    // Without a checkpoint nothing is lost, and the next turn tries again.
    journal.refuse_checkpoints(true);
    let mut turn = engine.prompt(vec![user("a")], PromptOptions::default())?;
    finish(&mut turn).await?;
    assert!(journal.checkpoint().is_none());
    journal.refuse_checkpoints(false);
    let mut turn = engine.prompt(vec![user("b")], PromptOptions::default())?;
    finish(&mut turn).await?;
    let data = journal.checkpoint().ok_or("no checkpoint")?;
    assert_eq!(Checkpoint::from_bytes(&data)?, engine.checkpoint()?);

    let reopened = host.engine_on(&journal).await?;
    assert_eq!(
        reopened.shared.lock().log.state.clone(),
        engine.shared.lock().log.state.clone()
    );
    let mut turn = reopened.prompt(vec![user("c")], PromptOptions::default())?;
    finish(&mut turn).await?;
    assert_eq!(reopened.shared.lock().log.state.clone(), journal.folded()?);
    Ok(())
}

#[tokio::test]
async fn a_checkpoint_waits_for_a_follow_up_that_is_being_stored() -> TestResult {
    let journal = MemoryJournal::new();
    let mut host = Host::new([calls(&[("a", "slow_read")]), says("sure")]);
    host.limits.checkpoint_after_bytes = 1;
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    settle(&mut turn).await?;
    let stored = journal.asked();
    journal.hold_after(stored);
    turn.control().cancel();
    settle(&mut turn).await?;
    let mut follow_up = Box::pin(engine.follow_up(TurnId::new("t2")?, vec![user("later")]));
    assert!(futures::poll!(&mut follow_up).is_pending());

    // The end of the turn is stored, the follow-up is not.
    journal.hold_after(stored + 1);
    settle(&mut turn).await?;
    assert_eq!(journal.asked(), stored + 2);
    assert!(turn.outcome().is_none());
    assert!(journal.checkpoint().is_none());

    journal.release();
    finish(&mut turn).await?;
    assert!(follow_up.await?.is_none());
    assert!(journal.checkpoint().is_some());
    let reopened = host.engine_on(&journal).await?;
    assert_eq!(reopened.shared.lock().log.state.clone(), journal.folded()?);
    Ok(())
}

#[tokio::test]
async fn a_closed_engine_saves_no_checkpoint() -> TestResult {
    let journal = MemoryJournal::new();
    let mut host = Host::new([calls(&[("a", "slow_read")])]);
    host.limits.checkpoint_after_bytes = 1;
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    settle(&mut turn).await?;
    engine.close().await?;
    finish(&mut turn).await?;
    assert!(journal.checkpoint().is_none());
    Ok(())
}

#[tokio::test]
async fn only_a_journal_that_grew_enough_gets_a_checkpoint() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([says("one")]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user(&"a".repeat(5000))], PromptOptions::default())?;
    finish(&mut turn).await?;
    assert!(journal.checkpoint().is_none());

    // What an earlier engine appended counts as well, but an open turn has no
    // place in a checkpoint.
    let mut host = Host::new([calls(&[("a", "read")]), says("two"), says("three")]);
    host.limits.checkpoint_after_bytes = 5000;
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("b")], PromptOptions::default())?;
    turn.control().yield_now();
    finish(&mut turn).await?;
    assert!(journal.checkpoint().is_none());
    let mut turn = engine
        .resume(ResumeOptions::default())?
        .ok_or("no turn to resume")?;
    finish(&mut turn).await?;
    let checkpoint = journal.checkpoint().ok_or("no checkpoint")?;

    // The count starts again with each checkpoint.
    let mut turn = engine.prompt(vec![user("c")], PromptOptions::default())?;
    finish(&mut turn).await?;
    assert_eq!(journal.checkpoint(), Some(checkpoint));
    Ok(())
}
