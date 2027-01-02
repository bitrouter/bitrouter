//! How the calls of a reply are ordered, started and answered.

use bitrouter_ai::types::{Content, FinishReason, Role};

use super::TestResult;
use super::journal::MemoryJournal;
use super::script::{
    Host, call_content, calls, finish, message, outline, reply, result_content, says, settle,
    text_content, user, whole,
};
use crate::runtime::engine::{Limits, PromptOptions};
use crate::runtime::event::StopReason;
use crate::runtime::tool::NOT_RUN_CUT;

#[tokio::test]
async fn results_come_as_they_finish_and_enter_the_history_in_order() -> TestResult {
    let host = Host::new([
        calls(&[("a", "slow_read"), ("b", "slow_read")]),
        says("done"),
    ]);
    let engine = host.engine().await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    assert_eq!(settle(&mut turn).await?, ["step 1", "start a", "start b"]);

    host.tools.finish("b", "second")?;
    assert_eq!(settle(&mut turn).await?, ["end b = second"]);
    host.tools.finish("a", "first")?;
    assert_eq!(
        finish(&mut turn).await?,
        ["end a = first", "text done", "step 2"]
    );
    assert_eq!(
        outline(&engine.messages()),
        [
            "user: go",
            "assistant: call a, call b",
            "tool: a = first, b = second",
            "assistant: done",
        ]
    );
    Ok(())
}

#[tokio::test]
async fn an_effect_sees_everything_before_it_and_nothing_after() -> TestResult {
    let host = Host::new([
        calls(&[
            ("a", "slow_read"),
            ("b", "slow_write"),
            ("c", "slow_write"),
            ("d", "read"),
        ]),
        says("done"),
    ]);
    let engine = host.engine().await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    assert_eq!(settle(&mut turn).await?, ["step 1", "start a"]);
    host.tools.finish("a", "ok")?;
    assert_eq!(settle(&mut turn).await?, ["end a = ok", "start b"]);
    host.tools.finish("b", "ok")?;
    assert_eq!(settle(&mut turn).await?, ["end b = ok", "start c"]);
    host.tools.finish("c", "ok")?;
    assert_eq!(
        finish(&mut turn).await?,
        ["end c = ok", "start d", "end d = ok", "text done", "step 2"]
    );
    Ok(())
}

#[tokio::test]
async fn twenty_readers_share_sixteen_places() -> TestResult {
    let ids: Vec<String> = (0..20).map(|index| format!("c{index}")).collect();
    let batch: Vec<(&str, &str)> = ids.iter().map(|id| (id.as_str(), "slow_read")).collect();
    let journal = MemoryJournal::new();
    let host = Host::new([calls(&batch), says("done")]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    settle(&mut turn).await?;
    assert_eq!(host.tools.started(), ids[..16]);

    host.tools.finish("c9", "ok")?;
    assert_eq!(settle(&mut turn).await?, ["end c9 = ok", "start c16"]);
    for id in &ids {
        if id != "c9" {
            host.tools.finish(id, "ok")?;
            settle(&mut turn).await?;
        }
    }
    finish(&mut turn).await?;
    assert_eq!(host.tools.started(), ids);
    let intents: Vec<usize> = journal
        .batches()?
        .iter()
        .flatten()
        .enumerate()
        .filter(|(_, kind)| **kind == "tool_intent")
        .map(|(index, _)| index)
        .collect();
    assert_eq!(intents.len(), 5, "a call that starts later has its own");
    Ok(())
}

#[tokio::test]
async fn calls_that_wait_take_no_place() -> TestResult {
    let mut host = Host::new([
        calls(&[("a", "ask"), ("b", "slow_read"), ("c", "slow_read")]),
        says("done"),
    ]);
    host.limits = Limits {
        max_parallel_calls: 1,
        ..Limits::default()
    };
    let engine = host.engine().await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    assert_eq!(settle(&mut turn).await?, ["step 1", "start a", "start b"]);
    host.tools.finish("b", "ok")?;
    assert_eq!(settle(&mut turn).await?, ["end b = ok", "start c"]);
    Ok(())
}

#[tokio::test]
async fn only_readers_run_ahead_of_their_record() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([
        calls(&[("a", "read"), ("b", "put"), ("c", "write")]),
        says("done"),
    ]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    // The first append opens the turn. Everything after it waits.
    journal.hold_after(1);
    assert_eq!(
        settle(&mut turn).await?,
        ["step 1", "start a", "end a = ok"],
        "a tool that changes something waits for its record"
    );
    assert_eq!(host.tools.started(), ["a"]);

    journal.hold_after(2);
    assert!(settle(&mut turn).await?.is_empty());
    journal.hold_after(3);
    assert_eq!(settle(&mut turn).await?, ["start b", "end b = ok"]);
    journal.release();
    finish(&mut turn).await?;
    assert_eq!(host.tools.started(), ["a", "b", "c"]);
    Ok(())
}

#[tokio::test]
async fn a_call_without_a_tool_gets_an_error_result() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([calls(&[("a", "fly"), ("b", "read")]), says("done")]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    assert_eq!(
        finish(&mut turn).await?[..4],
        [
            "step 1",
            "start a",
            "start b",
            "end a = error: unknown tool: fly"
        ]
    );
    assert_eq!(
        journal.batches()?[1],
        ["step_ended", "tool_intent"],
        "it is recorded like any reader"
    );
    Ok(())
}

#[tokio::test]
async fn calls_of_a_reply_that_did_not_end_properly_never_start() -> TestResult {
    let content = || {
        vec![
            text_content("so"),
            call_content("a", "read"),
            call_content("b", "write"),
        ]
    };
    let mut broken = reply(content(), FinishReason::ToolCalls);
    broken.complete = false;
    let mut silent = reply(content(), FinishReason::Stop);
    silent.finish_reason = None;
    for (cut, stop) in [
        (broken, StopReason::EndTurn),
        (silent, StopReason::EndTurn),
        (
            reply(content(), FinishReason::Length),
            StopReason::MaxOutputTokens,
        ),
        (
            reply(content(), FinishReason::ContentFilter),
            StopReason::Refused,
        ),
        (
            reply(content(), FinishReason::Other("odd".to_owned())),
            StopReason::EndTurn,
        ),
        (
            reply(content(), FinishReason::Error("bad".to_owned())),
            StopReason::EndTurn,
        ),
    ] {
        let finish_reason = cut.finish_reason.clone();
        let journal = MemoryJournal::new();
        let host = Host::new([whole(cut)]);
        let engine = host.engine_on(&journal).await?;
        let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
        assert_eq!(
            finish(&mut turn).await?,
            [
                "step 1".to_owned(),
                format!("end a = error: {NOT_RUN_CUT}"),
                format!("end b = error: {NOT_RUN_CUT}"),
            ]
        );
        let outcome = turn.outcome().ok_or("no outcome")?;
        assert_eq!(outcome.stop, stop);
        assert_eq!(outcome.finish_reason, finish_reason);
        assert!(host.tools.started().is_empty());
        assert_eq!(
            journal.batches()?[1],
            ["step_ended", "tool_result", "tool_result", "turn_committed"]
        );
        assert_eq!(
            outline(&engine.messages())[1],
            "assistant: so, call a, call b"
        );
    }
    Ok(())
}

#[tokio::test]
async fn a_call_that_the_provider_ran_is_left_alone() -> TestResult {
    let hosted = Content::ToolCall {
        id: "h".to_owned(),
        name: "read".to_owned(),
        arguments: "{}".to_owned(),
        provider_executed: true,
        dynamic: false,
        provider_metadata: Default::default(),
    };
    let host = Host::new([whole(reply(
        vec![hosted, text_content("found")],
        FinishReason::Stop,
    ))]);
    let engine = host.engine().await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    assert_eq!(finish(&mut turn).await?, ["step 1"]);
    assert!(host.tools.started().is_empty());
    Ok(())
}

#[tokio::test]
async fn two_calls_with_one_id_fail_the_turn() -> TestResult {
    let host = Host::new([calls(&[("a", "read"), ("a", "write")])]);
    let engine = host.engine().await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    let error = finish(&mut turn).await.err().ok_or("no error")?;
    assert!(error.to_string().contains("the same ID"), "{error}");
    assert!(host.tools.started().is_empty());
    assert_eq!(outline(&engine.messages()), ["user: go"]);
    Ok(())
}

#[tokio::test]
async fn a_tool_knows_the_conversation_before_its_call() -> TestResult {
    let host = Host::new([
        calls(&[("a", "read")]),
        calls(&[("b", "read")]),
        says("done"),
    ]);
    let seed = crate::runtime::engine::Seed {
        messages: vec![
            user("old"),
            message(Role::Assistant, vec![text_content("yes")]),
        ],
        open: None,
    };
    let engine = host.engine_from(seed).await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    finish(&mut turn).await?;

    let first = host.tools.context("a")?;
    assert_eq!(
        outline(&first.conversation),
        ["user: old", "assistant: yes", "user: go"]
    );
    assert_eq!((first.step, first.rerun), (1, false));
    assert_eq!(&*first.conversation_id, "conversation");
    assert_eq!(&first.turn_id, turn.id());
    let second = host.tools.context("b")?;
    assert_eq!(second.step, 2);
    assert_eq!(
        outline(&second.conversation)[3..],
        ["assistant: call a", "tool: a = ok"]
    );
    Ok(())
}

#[tokio::test]
async fn a_result_that_was_there_already_is_not_asked_for_again() -> TestResult {
    let host = Host::new([says("done")]);
    let seed = crate::runtime::engine::Seed {
        messages: vec![
            user("go"),
            message(
                Role::Assistant,
                vec![call_content("a", "ask"), call_content("b", "ask")],
            ),
            message(Role::Tool, vec![result_content("b", "given")]),
        ],
        open: Some(crate::runtime::record::OpenTurn {
            turn_id: crate::runtime::record::TurnId::new("t1")?,
            from: 0,
            not_started: Default::default(),
        }),
    };
    let engine = host.engine_from(seed).await?;
    let mut turn = engine
        .resume(Default::default())?
        .ok_or("no turn to resume")?;
    assert_eq!(settle(&mut turn).await?, ["start a again"]);
    assert!(turn.control().is_waiting());
    host.tools.finish("a", "now")?;
    finish(&mut turn).await?;
    assert_eq!(host.model.histories()[0][2], "tool: a = now, b = given");
    Ok(())
}
