//! How a turn runs, stops and is asked for again.

use bitrouter_ai::types::{Content, FinishReason, Role, Usage};
use futures::{StreamExt, poll};
use tokio::time::{Duration, Instant};

use super::TestResult;
use super::journal::MemoryJournal;
use super::script::{
    Answer, Host, call_content, calls, delta, drain, event_line, finish, live, message, outline,
    reply, result_content, says, settle, step_usage, text_content, user, whole,
};
use crate::runtime::engine::{Engine, Limits, PromptOptions, ResumeOptions, Seed, Start};
use crate::runtime::error::RuntimeError;
use crate::runtime::event::{StopReason, TurnEvent};
use crate::runtime::model::ModelEvent;
use crate::runtime::record::TurnId;
use crate::runtime::turn::Turn;

fn named(id: &str) -> Result<PromptOptions, RuntimeError> {
    Ok(PromptOptions {
        turn_id: Some(TurnId::new(id)?),
        yield_at: None,
    })
}

#[test]
fn engines_and_turns_move_between_threads() {
    fn shared<T: Send + Sync>() {}
    fn moved<T: Send>() {}
    shared::<Engine>();
    moved::<Turn>();
}

#[tokio::test]
async fn a_turn_asks_and_answers_until_the_model_is_done() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([calls(&[("a", "read")]), says("done")]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    assert_eq!(
        finish(&mut turn).await?,
        ["step 1", "start a", "end a = ok", "text done", "step 2"]
    );
    let outcome = turn.outcome().ok_or("no outcome")?;
    assert_eq!(outcome.stop, StopReason::EndTurn);
    assert_eq!(outcome.steps, 2);
    assert_eq!(outcome.finish_reason, Some(FinishReason::Stop));
    let usage = outcome.usage.as_ref().ok_or("no usage")?;
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (20, 2));

    let requests = host.model.requests();
    assert_eq!([requests[0].step, requests[1].step], [1, 2]);
    assert_eq!(
        host.model.histories(),
        [
            vec!["user: go"],
            vec!["user: go", "assistant: call a", "tool: a = ok"]
        ]
    );
    assert!(turn.next().await.is_none(), "a stream ends once");
    assert_eq!(engine.shared.lock().log.state.clone(), journal.folded()?);
    Ok(())
}

#[tokio::test]
async fn content_reaches_history_and_host_as_the_model_wrote_it() -> TestResult {
    let thought = Content::Reasoning {
        text: "hm".to_owned(),
        provider_metadata: [("p".to_owned(), serde_json::json!({"signature": "x"}))].into(),
        native: None,
    };
    let content = vec![text_content("a"), thought, text_content("b")];
    let host = Host::new([whole(reply(content.clone(), FinishReason::Stop))]);
    let engine = host.engine().await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    let Some(Ok(TurnEvent::StepEnd {
        content: reported, ..
    })) = turn.next().await
    else {
        return Err("no step".into());
    };
    assert_eq!(&*reported, content);
    assert_eq!(engine.messages()[1].content, content);
    Ok(())
}

#[tokio::test]
async fn unknown_usage_stays_unknown() -> TestResult {
    let mut unmetered = reply(vec![call_content("a", "read")], FinishReason::ToolCalls);
    unmetered.usage = None;
    let host = Host::new([whole(unmetered), says("done")]);
    let engine = host.engine().await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    while let Some(event) = turn.next().await {
        if let TurnEvent::StepEnd { usage, .. } = event? {
            assert_eq!(usage, None);
        }
    }
    assert_eq!(turn.outcome().ok_or("no outcome")?.usage, None);
    Ok(())
}

#[tokio::test]
async fn a_model_that_fails_ends_the_turn_with_its_own_error() -> TestResult {
    #[derive(Debug, thiserror::Error)]
    #[error("upstream said 429")]
    struct Busy;

    let journal = MemoryJournal::new();
    let host = Host::new([
        Answer::Stream(vec![Ok(delta("half")), Err(Box::new(Busy))]),
        says("better"),
    ]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], named("t1")?)?;
    let (events, error) = drain(&mut turn).await;
    assert_eq!(events, ["text half"]);
    let Some(RuntimeError::Model(error)) = error else {
        return Err(format!("unexpected {error:?}").into());
    };
    assert!(error.downcast_ref::<Busy>().is_some());
    assert_eq!(
        journal.batches()?[1],
        ["turn_progress", "turn_failed"],
        "the error is stored before the host learns of it"
    );
    assert!(turn.next().await.is_none());
    assert!(turn.outcome().is_none());

    // The text the host has seen stays, and the conversation goes on.
    let mut next = engine.prompt(vec![user("again")], PromptOptions::default())?;
    finish(&mut next).await?;
    assert_eq!(
        host.model.histories()[1],
        ["user: go", "assistant: half", "user: again"]
    );
    Ok(())
}

#[tokio::test]
async fn a_model_keeps_to_one_reply_at_the_end() -> TestResult {
    let end = || {
        Ok(ModelEvent::Reply(reply(
            vec![text_content("x")],
            FinishReason::Stop,
        )))
    };
    for (items, reason) in [
        (vec![Ok(delta("x"))], "without a reply"),
        (vec![end(), Ok(delta("y"))], "after the reply"),
        (vec![end(), end()], "after the reply"),
    ] {
        let host = Host::new([Answer::Stream(items)]);
        let engine = host.engine().await?;
        let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
        let (_, error) = drain(&mut turn).await;
        assert!(
            matches!(&error, Some(RuntimeError::Protocol(text)) if text.contains(reason)),
            "{error:?}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_failed_start_can_be_told_from_a_failed_turn() -> TestResult {
    let host = Host::new([
        Answer::Refuse("no route"),
        Answer::Stream(vec![Ok(delta("a")), Err("cut".into())]),
        calls(&[("a", "slow_read")]),
    ]);
    let engine = host.engine().await?;
    let mut refused = engine.prompt(vec![user("go")], PromptOptions::default())?;
    let error = refused.opened().await.err().ok_or("no error")?;
    assert_eq!(error.to_string(), "no route");
    assert!(refused.next().await.is_none(), "an error is reported once");

    let mut opens = engine.prompt(vec![user("go")], PromptOptions::default())?;
    opens.opened().await?;
    opens.opened().await?;
    let (events, error) = drain(&mut opens).await;
    assert_eq!(events, ["text a"]);
    assert_eq!(error.map(|error| error.to_string()).as_deref(), Some("cut"));
    opens.opened().await?;

    let mut stops = engine.prompt(vec![user("go")], PromptOptions::default())?;
    stops.control().cancel();
    stops.opened().await?;
    finish(&mut stops).await?;
    assert_eq!(host.model.requests().len(), 2);
    Ok(())
}

#[tokio::test]
async fn opening_waits_for_the_first_tool_if_it_comes_first() -> TestResult {
    let host = Host::new([Answer::Hang]);
    let seed = Seed {
        messages: vec![
            user("go"),
            message(Role::Assistant, vec![call_content("a", "slow_read")]),
        ],
        open: Some(crate::runtime::record::OpenTurn {
            turn_id: TurnId::new("t1")?,
            from: 0,
            not_started: ["a".to_owned()].into(),
        }),
    };
    let engine = host.engine_from(seed).await?;
    let mut turn = engine
        .resume(ResumeOptions::default())?
        .ok_or("no turn to resume")?;
    turn.opened().await?;
    assert!(host.model.requests().is_empty());
    assert_eq!(settle(&mut turn).await?, ["start a"]);
    Ok(())
}

#[tokio::test]
async fn the_step_limit_counts_from_each_prompt_and_resume() -> TestResult {
    let mut host = Host::new([
        calls(&[("a", "read")]),
        calls(&[("b", "read")]),
        calls(&[("c", "read")]),
        calls(&[("d", "read")]),
        says("done"),
    ]);
    host.limits = Limits {
        max_model_turns: 2,
        ..Limits::default()
    };
    let engine = host.engine().await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    assert_eq!(
        finish(&mut turn).await?,
        [
            "step 1",
            "start a",
            "end a = ok",
            "step 2",
            "start b",
            "end b = ok"
        ],
        "the calls of the last reply still run"
    );
    let outcome = turn.outcome().ok_or("no outcome")?;
    assert_eq!(outcome.stop, StopReason::MaxModelTurns);
    assert_eq!(outcome.steps, 2);

    // The next run has all its requests, and a resumed turn counts its steps
    // on.
    let mut turn = engine.prompt(
        Vec::new(),
        PromptOptions {
            turn_id: None,
            yield_at: Some(Instant::now()),
        },
    )?;
    finish(&mut turn).await?;
    assert_eq!(
        turn.outcome().ok_or("no outcome")?.stop,
        StopReason::Yielded
    );
    let mut turn = engine
        .resume(ResumeOptions::default())?
        .ok_or("no turn to resume")?;
    finish(&mut turn).await?;
    let outcome = turn.outcome().ok_or("no outcome")?;
    assert_eq!((outcome.stop, outcome.steps), (StopReason::EndTurn, 3));
    assert_eq!(
        outcome.usage.as_ref().map(|usage| usage.prompt_tokens),
        Some(20)
    );
    assert_eq!(host.model.requests()[4].step, 3);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_turn_yields_only_between_requests() -> TestResult {
    let host = Host::new([
        calls(&[("a", "slow_read")]),
        calls(&[("b", "read")]),
        says("done"),
    ]);
    let engine = host.engine().await?;
    let yield_at = Some(Instant::now() + Duration::from_secs(60));
    let options = PromptOptions {
        turn_id: None,
        yield_at,
    };
    let mut turn = engine.prompt(vec![user("go")], options)?;
    settle(&mut turn).await?;
    tokio::time::advance(Duration::from_secs(61)).await;
    assert!(
        settle(&mut turn).await?.is_empty(),
        "a tool that runs is not stopped"
    );
    host.tools.finish("a", "ok")?;
    assert_eq!(finish(&mut turn).await?, ["end a = ok"]);
    let outcome = turn.outcome().ok_or("no outcome")?;
    assert_eq!(outcome.stop, StopReason::Yielded);
    assert_eq!(outcome.usage, Some(step_usage()));

    // Resuming at a moment that has passed still makes one request.
    let options = ResumeOptions {
        on_ambiguous: None,
        yield_at,
    };
    let mut turn = engine.resume(options)?.ok_or("no turn to resume")?;
    assert_eq!(
        finish(&mut turn).await?,
        ["step 2", "start b", "end b = ok"]
    );
    assert_eq!(
        turn.outcome().ok_or("no outcome")?.stop,
        StopReason::Yielded
    );

    // An answered turn ends, whatever asks it to yield.
    let options = ResumeOptions {
        on_ambiguous: None,
        yield_at,
    };
    let mut turn = engine.resume(options)?.ok_or("no turn to resume")?;
    turn.control().yield_now();
    finish(&mut turn).await?;
    assert_eq!(
        turn.outcome().ok_or("no outcome")?.stop,
        StopReason::EndTurn
    );
    Ok(())
}

#[tokio::test]
async fn one_turn_runs_at_a_time() -> TestResult {
    let (sender, answer) = live();
    let host = Host::new([answer, says("more"), says("new")]);
    let engine = host.engine().await?;
    let mut turn = engine.prompt(vec![user("go")], named("t1")?)?;
    settle(&mut turn).await?;
    for refused in [
        engine.prompt(vec![user("b")], PromptOptions::default()),
        engine.prompt(vec![user("b")], named("t1")?),
    ] {
        assert!(matches!(refused, Err(RuntimeError::TurnRunning)));
    }
    assert!(matches!(
        engine.resume(ResumeOptions::default()),
        Err(RuntimeError::TurnRunning)
    ));
    assert!(matches!(
        engine.checkpoint(),
        Err(RuntimeError::TurnRunning)
    ));

    turn.control().yield_now();
    sender.unbounded_send(Ok(ModelEvent::Reply(reply(
        vec![call_content("a", "read")],
        FinishReason::ToolCalls,
    ))))?;
    drop(sender);
    finish(&mut turn).await?;
    assert!(matches!(
        engine.prompt(vec![user("b")], PromptOptions::default()),
        Err(RuntimeError::TurnOpen)
    ));
    assert!(matches!(engine.checkpoint(), Err(RuntimeError::TurnOpen)));

    // The ID of the open turn resumes it, whatever comes with it.
    let mut again = engine.prompt(vec![user("ignored")], named("t1")?)?;
    assert_eq!(finish(&mut again).await?, ["text more", "step 2"]);
    assert_eq!(
        outline(&engine.messages()),
        [
            "user: go",
            "assistant: call a",
            "tool: a = ok",
            "assistant: more"
        ]
    );
    Ok(())
}

#[tokio::test]
async fn the_last_turn_is_answered_without_running_again() -> TestResult {
    let host = Host::new([says("one"), Answer::Refuse("down"), says("three")]);
    let engine = host.engine().await?;
    let mut first = engine.prompt(vec![user("go")], named("t1")?)?;
    finish(&mut first).await?;

    let mut again = engine.prompt(vec![user("go")], named("t1")?)?;
    assert_eq!(again.id(), first.id());
    again.opened().await?;
    assert!(finish(&mut again).await?.is_empty());
    assert_eq!(again.outcome(), first.outcome());
    again.control().cancel();
    drop(again);

    let mut fails = engine.prompt(vec![user("more")], named("t2")?)?;
    drain(&mut fails).await;
    let refused = engine.prompt(vec![user("more")], named("t2")?);
    assert!(
        matches!(&refused, Err(RuntimeError::TurnFailed(text)) if text == "down"),
        "the error of the first time is known by its text"
    );

    // An ID from before that is a new turn.
    let mut new = engine.prompt(vec![user("go")], named("t1")?)?;
    finish(&mut new).await?;
    assert_eq!(host.model.requests().len(), 3);
    Ok(())
}

#[tokio::test]
async fn input_comes_from_outside_only() -> TestResult {
    let host = Host::new([says("hi"), says("ho")]);
    let engine = host.engine().await?;
    let options = PromptOptions::default;
    for input in [
        Vec::new(),
        vec![message(Role::Assistant, vec![text_content("a")])],
        vec![message(Role::Tool, vec![result_content("a", "b")])],
        vec![message(Role::User, vec![result_content("a", "b")])],
    ] {
        assert!(matches!(
            engine.prompt(input.clone(), options()),
            Err(RuntimeError::InvalidInput(_))
        ));
        assert!(matches!(
            engine.follow_up(TurnId::generate(), input).await,
            Err(RuntimeError::InvalidInput(_))
        ));
    }
    let mut turn = engine.prompt(vec![user("go")], options())?;
    finish(&mut turn).await?;
    let mut turn = engine.prompt(Vec::new(), options())?;
    finish(&mut turn).await?;
    assert_eq!(
        host.model.histories()[1],
        ["user: go", "assistant: hi"],
        "a turn can continue the history as it is"
    );
    Ok(())
}

#[tokio::test]
async fn an_engine_checks_what_it_is_made_of() -> TestResult {
    let host = Host::new([]);
    let mut with_messages = host.config();
    with_messages.settings.messages = vec![user("go")];
    let mut no_requests = host.config();
    no_requests.limits.max_model_turns = 0;
    let mut no_calls = host.config();
    no_calls.limits.max_parallel_calls = 0;
    for config in [with_messages, no_requests, no_calls] {
        let opened = Engine::open(config, Start::Messages(Seed::default())).await;
        assert!(matches!(opened, Err(RuntimeError::InvalidInput(_))));
    }
    let seed = Seed {
        messages: Vec::new(),
        open: Some(crate::runtime::record::OpenTurn {
            turn_id: TurnId::new("t1")?,
            from: 1,
            not_started: Default::default(),
        }),
    };
    assert!(matches!(
        host.engine_from(seed).await,
        Err(RuntimeError::InvalidInput(_))
    ));
    Ok(())
}

#[tokio::test]
async fn follow_ups_start_in_order_after_the_turns_before_them() -> TestResult {
    let journal = MemoryJournal::new();
    let (sender, answer) = live();
    let host = Host::new([
        answer,
        says("two"),
        says("three"),
        says("four"),
        says("five"),
    ]);
    let engine = host.engine_on(&journal).await?;
    let mut first = engine
        .follow_up(TurnId::new("t1")?, vec![user("one")])
        .await?
        .ok_or("an idle engine starts at once")?;
    assert_eq!(settle(&mut first).await?, ["input t1"]);
    for (before, id) in ["t2", "t3"].into_iter().enumerate() {
        let waits = engine.follow_up(TurnId::new(id)?, vec![user(id)]).await?;
        assert!(waits.is_none());
        let stored = journal.folded()?.follow_ups().count();
        assert_eq!(stored, before + 1, "it is stored when the caller is told");
    }
    for id in ["t1", "t2"] {
        assert!(matches!(
            engine
                .follow_up(TurnId::new(id)?, vec![user("again")])
                .await,
            Err(RuntimeError::InvalidInput(_))
        ));
    }
    sender.unbounded_send(Ok(ModelEvent::Reply(reply(Vec::new(), FinishReason::Stop))))?;
    drop(sender);
    finish(&mut first).await?;

    // The engine is idle, but others wait already.
    let waits = engine
        .follow_up(TurnId::new("t4")?, vec![user("t4")])
        .await?;
    assert!(waits.is_none());

    // A prompt runs before what waits.
    let mut prompt = engine.prompt(vec![user("now")], PromptOptions::default())?;
    finish(&mut prompt).await?;
    assert!(matches!(
        engine.prompt(vec![user("x")], named("t2")?),
        Err(RuntimeError::InvalidInput(_))
    ));
    for id in ["t2", "t3", "t4"] {
        let mut turn = engine
            .resume(ResumeOptions::default())?
            .ok_or("no follow-up")?;
        assert_eq!(turn.id().as_str(), id);
        let opening = journal.appends().len();
        assert_eq!(finish(&mut turn).await?[0], format!("input {id}"));
        assert_eq!(journal.batches()?[opening], ["turn_progress"]);
        assert!(
            journal.appends()[opening].barrier,
            "no request starts before the turn is known"
        );
    }
    assert!(engine.resume(ResumeOptions::default())?.is_none());
    assert_eq!(engine.shared.lock().log.state.clone(), journal.folded()?);
    Ok(())
}

#[tokio::test]
async fn polling_a_turn_again_changes_nothing() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([calls(&[("a", "ask")])]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    settle(&mut turn).await?;
    let asked = journal.asked();
    for _ in 0..3 {
        assert!(poll!(turn.next()).is_pending());
    }
    assert_eq!(journal.asked(), asked);
    assert_eq!(host.tools.started(), ["a"]);
    Ok(())
}

#[tokio::test]
async fn a_turn_without_a_request_used_nothing() -> TestResult {
    let host = Host::new([]);
    let engine = host.engine().await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    turn.control().cancel();
    assert!(finish(&mut turn).await?.is_empty());
    let outcome = turn.outcome().ok_or("no outcome")?;
    assert_eq!(outcome.usage, Some(Usage::default()));
    assert_eq!((outcome.stop, outcome.steps), (StopReason::Cancelled, 0));
    assert!(host.model.requests().is_empty());
    Ok(())
}

#[tokio::test]
async fn an_input_is_reported_when_its_request_is_made() -> TestResult {
    let host = Host::new([Answer::Hang]);
    let engine = host.engine().await?;
    let mut turn = engine
        .follow_up(TurnId::new("t1")?, vec![user("go")])
        .await?
        .ok_or("an idle engine starts at once")?;
    let event = turn.next().await.ok_or("no event")??;
    assert_eq!(event_line(&event), "input t1");
    assert_eq!(host.model.requests().len(), 1);

    // A host that stops the turn now has used something.
    turn.control().cancel();
    assert!(finish(&mut turn).await?.is_empty());
    assert_eq!(turn.outcome().ok_or("no outcome")?.usage, None);
    Ok(())
}
