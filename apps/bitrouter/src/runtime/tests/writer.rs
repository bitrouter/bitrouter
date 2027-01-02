//! How records reach the journal.

use std::future::poll_fn;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use async_trait::async_trait;
use bitrouter_ai::types::{Content, FinishReason};
use futures::future::BoxFuture;
use futures::{FutureExt, StreamExt, poll};
use tokio::task::unconstrained;

use super::TestResult;
use super::journal::{Fault, MemoryJournal};
use super::script::{
    Answer, Host, calls, drain, event_line, finish, live, lock, reply, says, settle, text_content,
    user, whole,
};
use crate::runtime::engine::{Engine, PromptOptions, Seed, Start};
use crate::runtime::error::RuntimeError;
use crate::runtime::journal::{Append, Cursor, Journal, JournalError, Loaded, Mark};
use crate::runtime::model::ModelEvent;
use crate::runtime::record::{Change, OpenTurn, TurnId, decode, encode};

#[tokio::test]
async fn a_transition_is_one_append_and_marks_follow_the_turns() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([calls(&[("a", "write")]), says("done")]);
    let engine = host.engine_on(&journal).await?;
    let options = PromptOptions {
        turn_id: Some(TurnId::new("t1")?),
        yield_at: None,
    };
    let mut turn = engine.prompt(vec![user("go")], options)?;
    assert_eq!(journal.asked(), 0, "nothing happens before the first poll");
    finish(&mut turn).await?;

    assert_eq!(
        journal.batches()?,
        [
            vec!["input_accepted", "turn_progress"],
            vec!["step_ended", "tool_intent"],
            vec!["tool_result"],
            vec!["step_ended", "turn_committed"],
        ]
    );
    let barriers: Vec<bool> = journal
        .appends()
        .iter()
        .map(|append| append.barrier)
        .collect();
    assert_eq!(barriers, [true, true, false, true]);
    assert_eq!(
        journal.marks(),
        [
            Mark::InputAccepted("t1".to_owned()),
            Mark::TurnStarted(TurnId::new("t1")?),
            Mark::TurnEnded,
        ]
    );
    let keys: Vec<String> = journal
        .appends()
        .into_iter()
        .map(|append| append.idempotency_key)
        .collect();
    let writer = keys[0].trim_end_matches(":1").to_owned();
    assert_eq!(
        keys,
        [1, 3, 5, 6].map(|first| format!("{writer}:{first}")),
        "a key names the writer and the first record"
    );
    assert_eq!(engine.shared.lock().log.state.clone(), journal.folded()?);
    Ok(())
}

#[tokio::test]
async fn a_request_waits_until_the_start_of_its_run_is_stored() -> TestResult {
    let mut journal = MemoryJournal::new();
    let host = Host::new([Answer::Hang, Answer::Hang, Answer::Hang]);
    for runs in 0..3 {
        let engine = host.engine_on(&journal).await?;
        journal.hold_after(0);
        let mut turn = match runs {
            0 => engine.prompt(vec![user("go")], PromptOptions::default())?,
            _ => engine.resume(Default::default())?.ok_or("no turn")?,
        };
        settle(&mut turn).await?;
        assert_eq!(host.model.requests().len(), runs);
        journal.release();
        settle(&mut turn).await?;
        assert_eq!(host.model.requests().len(), runs + 1);
        // Only what has to be durable survives.
        journal = journal.after_crash(false);
    }
    Ok(())
}

#[tokio::test]
async fn records_made_during_an_append_share_the_next_one() -> TestResult {
    let journal = MemoryJournal::new();
    let (sender, answer) = live();
    let host = Host::new([answer]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    settle(&mut turn).await?;
    assert_eq!(journal.asked(), 1);

    journal.hold_after(1);
    let control = turn.control();
    let mut steers: Vec<_> = ["s1", "s2", "s3"]
        .map(|id| Box::pin(control.steer(id.to_owned(), vec![user(id)])))
        .into();
    for steer in &mut steers {
        assert!(poll!(steer).is_pending());
    }
    assert_eq!(journal.asked(), 2);
    journal.release();
    for steer in steers {
        steer.await?;
    }
    assert_eq!(
        journal.batches()?[1..],
        [
            vec!["input_accepted"],
            vec!["input_accepted", "input_accepted"]
        ]
    );
    drop(sender);
    Ok(())
}

#[tokio::test]
async fn a_waiter_that_gives_up_does_not_stop_the_others() -> TestResult {
    let journal = MemoryJournal::new();
    let (_sender, answer) = live();
    let host = Host::new([answer]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    settle(&mut turn).await?;
    journal.hold_after(1);

    // Both wait for the same append. One of them stops waiting.
    let control = turn.control();
    let waits = tokio::spawn({
        let control = control.clone();
        async move { control.steer("s1".to_owned(), vec![user("s1")]).await }
    });
    tokio::task::yield_now().await;
    let gives_up =
        tokio::spawn(async move { control.steer("s2".to_owned(), vec![user("s2")]).await });
    tokio::task::yield_now().await;
    assert_eq!(journal.asked(), 2);
    journal.release();
    gives_up.abort();
    waits.await??;

    // The record of the dropped waiter is stored with the next one.
    engine.close().await?;
    let state = journal.folded()?;
    assert!(state.open().is_none());
    assert_eq!(engine.shared.lock().log.state.clone(), state);
    Ok(())
}

/// A store whose second append is woken while its first waiter polls it, and
/// which lets another waiter join in that moment.
#[derive(Default)]
struct Crowded {
    appends: AtomicUsize,
    joins: Mutex<Option<BoxFuture<'static, bool>>>,
    woken: Arc<Flag>,
}

#[derive(Default)]
struct Flag(AtomicBool);

impl Wake for Flag {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[async_trait]
impl Journal for Crowded {
    async fn load(&self) -> Result<Loaded, JournalError> {
        Ok(Loaded::default())
    }

    async fn append(&self, _: Append) -> Result<Cursor, JournalError> {
        let number = self.appends.fetch_add(1, Ordering::SeqCst);
        let mut polled = number != 1;
        poll_fn(|cx| {
            if polled {
                return Poll::Ready(());
            }
            polled = true;
            cx.waker().wake_by_ref();
            if let Some(joins) = &mut *lock(&self.joins) {
                let waker = Waker::from(Arc::clone(&self.woken));
                assert!(
                    joins
                        .poll_unpin(&mut Context::from_waker(&waker))
                        .is_pending()
                );
            }
            Poll::Pending
        })
        .await;
        Ok(Cursor(number.to_string()))
    }

    async fn save_checkpoint(&self, _: Cursor, _: Vec<u8>) -> Result<(), JournalError> {
        Ok(())
    }
}

#[tokio::test]
async fn whoever_waits_for_the_journal_does_not_need_the_turn() -> TestResult {
    for closes in [false, true] {
        let journal = Arc::new(Crowded::default());
        let host = Host::new([calls(&[("a", "slow_read")])]);
        let start = Start::Journal {
            journal: journal.clone(),
            seed: None,
        };
        let (engine, _) = Engine::open(host.config(), start).await?;
        let engine = Arc::new(engine);
        let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
        let (control, closing) = (turn.control(), Arc::clone(&engine));
        *lock(&journal.joins) = Some(if closes {
            async move { closing.close().await.is_ok() }.boxed()
        } else {
            async move {
                let steer = control.steer("s1".to_owned(), vec![user("s1")]);
                steer.await.is_ok()
            }
            .boxed()
        });

        // The turn is the one whose poll was woken, and its host does
        // something else now.
        let event = turn.next().await.ok_or("no event")??;
        assert_eq!(event_line(&event), "step 1");
        assert!(journal.woken.0.load(Ordering::SeqCst));
        let joined = lock(&journal.joins).take().ok_or("nobody joined")?;
        assert!(joined.await);
    }
    Ok(())
}

/// A store with a bug.
struct Panics;

#[async_trait]
impl Journal for Panics {
    async fn load(&self) -> Result<Loaded, JournalError> {
        Ok(Loaded::default())
    }

    async fn append(&self, _: Append) -> Result<Cursor, JournalError> {
        std::panic::resume_unwind(Box::new("a bug"))
    }

    async fn save_checkpoint(&self, _: Cursor, _: Vec<u8>) -> Result<(), JournalError> {
        Ok(())
    }
}

#[tokio::test]
async fn a_store_that_panics_has_failed() -> TestResult {
    let host = Host::new([says("never asked")]);
    let start = Start::Journal {
        journal: Arc::new(Panics),
        seed: None,
    };
    let (engine, _) = Engine::open(host.config(), start).await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    let (_, error) = drain(&mut turn).await;
    assert!(matches!(error, Some(RuntimeError::Journal(_))), "{error:?}");
    assert!(matches!(
        engine.close().await,
        Err(RuntimeError::Journal(_))
    ));
    assert!(host.model.requests().is_empty());
    Ok(())
}

#[tokio::test]
async fn a_failed_append_is_final_and_stops_the_turn() -> TestResult {
    let journal = MemoryJournal::new();
    journal.break_at(1, Fault::Fail);
    let host = Host::new([calls(&[("a", "write")])]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    let (events, error) = drain(&mut turn).await;

    assert_eq!(events, ["step 1"], "the call never starts");
    assert!(matches!(error, Some(RuntimeError::Journal(_))), "{error:?}");
    assert!(host.tools.started().is_empty());
    assert_eq!(journal.asked(), 2, "a failed append is not repeated");
    assert!(matches!(
        engine.prompt(vec![user("again")], PromptOptions::default()),
        Err(RuntimeError::Journal(_))
    ));
    assert!(matches!(engine.checkpoint(), Err(RuntimeError::Journal(_))));
    assert!(matches!(
        engine.close().await,
        Err(RuntimeError::Journal(_))
    ));
    assert_eq!(journal.asked(), 2);
    Ok(())
}

#[tokio::test]
async fn a_journal_that_fails_while_a_request_is_open_stops_the_request() -> TestResult {
    let journal = MemoryJournal::new();
    journal.break_at(1, Fault::Fail);
    let (_sender, answer) = live();
    let host = Host::new([answer]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    settle(&mut turn).await?;

    // The second record waits behind the append that fails.
    journal.hold_after(1);
    let control = turn.control();
    let mut first = Box::pin(control.steer("s1".to_owned(), vec![user("s1")]));
    let mut second = Box::pin(control.steer("s2".to_owned(), vec![user("s2")]));
    assert!(poll!(&mut first).is_pending());
    assert!(poll!(&mut second).is_pending());
    journal.release();
    assert!(first.await.is_err());
    assert!(second.await.is_err());
    assert!(
        host.model.requests()[0].cancel.is_cancelled(),
        "the request is told at once, although nobody polls the turn"
    );
    let (events, error) = drain(&mut turn).await;
    assert!(events.is_empty());
    assert!(matches!(error, Some(RuntimeError::Journal(_))), "{error:?}");
    assert_eq!(journal.asked(), 2);
    Ok(())
}

#[tokio::test]
async fn an_engine_that_another_one_has_replaced_starts_nothing_more() -> TestResult {
    let journal = MemoryJournal::new();
    let (sender, answer) = live();
    let host = Host::new([answer]);
    let old = host.engine_on(&journal).await?;
    let mut old_turn = old.prompt(vec![user("go")], PromptOptions::default())?;
    settle(&mut old_turn).await?;

    let other = Host::new([says("taken over")]);
    let new = other.engine_on(&journal).await?;
    let mut new_turn = new.resume(Default::default())?.ok_or("no turn to resume")?;
    finish(&mut new_turn).await?;

    sender.unbounded_send(Ok(ModelEvent::Reply(reply(
        vec![text_content("late")],
        FinishReason::Stop,
    ))))?;
    drop(sender);
    let (_, error) = drain(&mut old_turn).await;
    assert!(
        matches!(&error, Some(RuntimeError::Journal(error)) if matches!(**error, JournalError::Fenced)),
        "{error:?}"
    );
    assert_eq!(new.shared.lock().log.state.clone(), journal.folded()?);
    Ok(())
}

#[tokio::test]
async fn a_starting_conversation_is_stored_before_the_engine_exists() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([says("hello")]);
    let seed = Seed {
        messages: vec![user("go")],
        open: Some(OpenTurn {
            turn_id: TurnId::new("t1")?,
            from: 0,
            not_started: Default::default(),
        }),
    };
    let start = |seed| Start::Journal {
        journal: Arc::new(journal.clone()),
        seed: Some(seed),
    };
    let (engine, _) = Engine::open(host.config(), start(seed.clone())).await?;
    assert_eq!(journal.batches()?, [vec!["conversation_seeded"]]);
    assert!(journal.appends()[0].barrier);
    assert_eq!(
        journal.marks(),
        [Mark::TurnStarted(TurnId::new("t1")?), Mark::HandedOff]
    );

    let again = Engine::open(host.config(), start(seed)).await;
    assert!(matches!(again, Err(RuntimeError::InvalidInput(_))));

    let mut turn = engine
        .resume(Default::default())?
        .ok_or("no turn to resume")?;
    assert_eq!(finish(&mut turn).await?, ["text hello", "step 1"]);
    Ok(())
}

#[tokio::test]
async fn closing_stores_what_a_dropped_turn_left() -> TestResult {
    let journal = MemoryJournal::new();
    let (_sender, answer) = live();
    let host = Host::new([answer]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    settle(&mut turn).await?;
    drop(turn);
    assert_eq!(journal.asked(), 1);

    let mut close = Box::pin(unconstrained(engine.close()));
    assert!(matches!(poll!(&mut close), Poll::Ready(Ok(()))));
    assert_eq!(journal.batches()?[1], ["turn_committed"]);
    engine.close().await?;
    assert!(matches!(
        engine.prompt(vec![user("more")], PromptOptions::default()),
        Err(RuntimeError::Closed)
    ));
    Ok(())
}

#[test]
fn unknown_kinds_and_members_make_a_batch_unreadable() -> TestResult {
    let record = |change: serde_json::Value| {
        serde_json::to_vec(&serde_json::json!({
            "records": [{"spec_version": "1.0.0-beta.1", "seq": 1, "turn": 0, "change": change}]
        }))
    };
    let yielded = serde_json::json!({"kind": "turn_yielded"});
    let records = decode(&record(yielded)?)?;
    assert!(matches!(records[0].change, Change::TurnYielded {}));
    assert_eq!(decode(&encode(records.clone())?)?, records);

    for change in [
        serde_json::json!({"kind": "turn_forgotten"}),
        serde_json::json!({"kind": "turn_yielded", "until": 3}),
        serde_json::json!({"kind": "input_withdrawn", "id": "s1", "why": "late"}),
        serde_json::json!({"kind": "conversation_seeded", "messages": [],
            "open": {"turn_id": "t1", "from": 0, "not_started": [], "steps": 2}}),
        serde_json::json!({"kind": "conversation_seeded", "messages": [],
            "open": {"turn_id": "t 1", "from": 0, "not_started": []}}),
    ] {
        assert!(decode(&record(change.clone())?).is_err(), "{change}");
    }
    for batch in [
        r#"{"records": [], "more": 1}"#,
        r#"{"records": [{"spec_version": "1.0.0-beta.1", "seq": 1, "turn": 0,
            "change": {"kind": "turn_yielded"}, "extra": true}]}"#,
    ] {
        assert!(decode(batch.as_bytes()).is_err(), "{batch}");
    }
    Ok(())
}

#[tokio::test]
async fn what_could_not_be_read_again_is_not_stored() -> TestResult {
    // As deep as a reader of JSON goes, and a record wraps it once more.
    let deep = format!("{}{}", "[".repeat(125), "]".repeat(125));
    let item = Content::ResponsesItem {
        item: serde_json::from_str(&deep)?,
    };
    let host = || Host::new([whole(reply(vec![item.clone()], FinishReason::Stop))]);
    let journal = MemoryJournal::new();
    let engine = host().engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    let (_, error) = drain(&mut turn).await;
    assert!(matches!(error, Some(RuntimeError::Journal(_))), "{error:?}");
    host().engine_on(&journal).await?;

    let engine = host().engine().await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    finish(&mut turn).await?;
    assert!(engine.checkpoint()?.to_bytes().is_err());
    Ok(())
}

#[test]
fn a_turn_id_is_short_and_plain() -> TestResult {
    for id in ["a", "turn_0.A-9", "x".repeat(128).as_str()] {
        assert_eq!(TurnId::new(id)?.as_str(), id);
    }
    for id in ["", "a b", "ä", "a/b", "x".repeat(129).as_str()] {
        assert!(TurnId::new(id).is_err(), "{id:?}");
    }
    let generated = TurnId::generate();
    assert!(generated.as_str().starts_with("turn_"));
    assert_ne!(generated, TurnId::generate());
    TurnId::new(generated.as_str())?;
    Ok(())
}
