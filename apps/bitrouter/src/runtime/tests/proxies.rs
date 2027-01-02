//! A turn that waits for results from outside is put down and goes on where
//! they arrive.

use bitrouter_ai::types::{Message, Role};

use super::TestResult;
use super::journal::MemoryJournal;
use super::script::{
    Host, call_content, calls, finish, message, outline, result_content, says, settle, user,
};
use crate::runtime::engine::{Engine, PromptOptions, ResumeOptions, Seed};
use crate::runtime::error::RuntimeError;
use crate::runtime::record::{OpenTurn, TurnId};
use crate::runtime::turn::Turn;

fn resume(engine: &Engine) -> Result<Turn, RuntimeError> {
    engine
        .resume(ResumeOptions::default())?
        .ok_or(RuntimeError::TurnOpen)
}

/// Poll the turn until it only waits, and put it down. Returns its events.
async fn put_down(turn: &mut Turn) -> Result<Vec<String>, RuntimeError> {
    let events = settle(turn).await?;
    assert!(turn.control().is_waiting());
    turn.control().hand_off();
    assert!(!turn.control().is_waiting());
    assert!(finish(turn).await?.is_empty());
    assert!(turn.outcome().is_some_and(|outcome| outcome.handed_off));
    Ok(events)
}

/// The conversation as somebody who stores messages gives it back.
fn given_back(messages: Vec<Message>, not_started: &[&str]) -> Result<Seed, RuntimeError> {
    let open = OpenTurn {
        turn_id: TurnId::new("t1")?,
        from: 0,
        not_started: not_started.iter().map(|id| (*id).to_owned()).collect(),
    };
    Ok(Seed {
        messages,
        open: Some(open),
    })
}

#[tokio::test]
async fn a_turn_that_was_put_down_goes_on_from_its_messages() -> TestResult {
    let host = Host::new([
        calls(&[("a", "ask"), ("b", "read"), ("c", "write"), ("d", "read")]),
        says("done"),
    ]);
    let engine = host.engine().await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    assert_eq!(
        put_down(&mut turn).await?,
        ["step 1", "start a", "start b", "end b = ok"]
    );
    let messages = engine.messages();
    assert_eq!(
        outline(&messages),
        [
            "user: go",
            "assistant: call a, call b, call c, call d",
            "tool: b = ok"
        ]
    );

    // It comes back without the result. The call waits again under its ID,
    // and whatever stands behind it still does not start.
    let engine = host
        .engine_from(given_back(messages.clone(), &["c", "d"])?)
        .await?;
    let mut turn = resume(&engine)?;
    assert_eq!(put_down(&mut turn).await?, ["start a again"]);
    assert_eq!(engine.messages(), messages);

    let mut messages = messages;
    messages[2].content.insert(0, result_content("a", "42"));
    let engine = host.engine_from(given_back(messages, &["c", "d"])?).await?;
    let mut turn = resume(&engine)?;
    assert_eq!(
        finish(&mut turn).await?,
        [
            "start c",
            "end c = ok",
            "start d",
            "end d = ok",
            "text done",
            "step 1"
        ]
    );
    assert_eq!(
        host.model.histories()[1],
        [
            "user: go",
            "assistant: call a, call b, call c, call d",
            "tool: a = 42, b = ok, c = ok, d = ok"
        ]
    );
    assert_eq!(host.tools.started(), ["a", "b", "a", "c", "d"]);
    Ok(())
}

#[tokio::test]
async fn a_turn_that_was_put_down_goes_on_from_its_journal() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([
        calls(&[("a", "ask"), ("b", "ask"), ("c", "write")]),
        says("done"),
    ]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    assert_eq!(put_down(&mut turn).await?, ["step 1", "start a", "start b"]);

    // One of two results arrives. It is stored, so only the other call waits
    // for the next time.
    let engine = host.engine_on(&journal).await?;
    let mut turn = resume(&engine)?;
    assert_eq!(settle(&mut turn).await?, ["start a again", "start b again"]);
    host.tools.finish("b", "second")?;
    assert_eq!(put_down(&mut turn).await?, ["end b = second"]);

    let engine = host.engine_on(&journal).await?;
    let mut turn = resume(&engine)?;
    assert_eq!(settle(&mut turn).await?, ["start a again"]);
    host.tools.finish("a", "first")?;
    assert_eq!(
        finish(&mut turn).await?,
        [
            "end a = first",
            "start c",
            "end c = ok",
            "text done",
            "step 2"
        ]
    );
    assert_eq!(
        host.model.histories()[1],
        [
            "user: go",
            "assistant: call a, call b, call c",
            "tool: a = first, b = second, c = ok"
        ],
        "nobody was interrupted"
    );
    assert_eq!(host.tools.started(), ["a", "b", "a", "b", "a", "c"]);
    assert_eq!(engine.shared.lock().log.state.clone(), journal.folded()?);
    Ok(())
}

#[tokio::test]
async fn a_steer_reaches_a_turn_that_waits_and_comes_back_if_it_is_put_down() -> TestResult {
    let host = Host::new([calls(&[("a", "ask")]), says("done")]);
    let engine = host.engine().await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    settle(&mut turn).await?;
    let control = turn.control();
    control.steer("s1".to_owned(), vec![user("also")]).await?;
    control.yield_now();
    assert!(settle(&mut turn).await?.is_empty());
    assert!(control.is_waiting(), "a yield does not end the wait");
    put_down(&mut turn).await?;
    let outcome = turn.outcome().ok_or("no outcome")?;
    assert_eq!(outcome.unplaced, [("s1".to_owned(), vec![user("also")])]);
    assert_eq!(engine.messages().len(), 2);
    Ok(())
}

#[tokio::test]
async fn a_result_enters_in_front_of_what_came_back_behind_it() -> TestResult {
    let host = Host::new([says("done")]);
    let messages = vec![
        user("go"),
        message(
            Role::Assistant,
            vec![call_content("a", "read"), call_content("b", "ask")],
        ),
        message(Role::Tool, vec![result_content("b", "42")]),
        user("and hurry"),
    ];
    let engine = host.engine_from(given_back(messages, &["a"])?).await?;
    let mut turn = resume(&engine)?;
    finish(&mut turn).await?;
    assert_eq!(
        host.model.histories()[0],
        [
            "user: go",
            "assistant: call a, call b",
            "tool: a = ok, b = 42",
            "user: and hurry"
        ]
    );
    Ok(())
}
