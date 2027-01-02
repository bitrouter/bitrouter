//! Continuing a turn whose process died.

use bitrouter_ai::types::ToolResultOutput;

use super::TestResult;
use super::journal::{Fault, MemoryJournal};
use super::script::{Host, calls, drain, finish, outline, says, settle, user};
use crate::runtime::engine::{
    Ambiguous, Engine, OpenTurnState, PromptOptions, ResumeOptions, Start,
};
use crate::runtime::error::RuntimeError;
use crate::runtime::event::StopReason;
use crate::runtime::record::{Change, InputKind, Record, TurnId};
use crate::runtime::state::State;
use crate::runtime::tool::{INTERRUPTED_RUNNING, NOT_RUN_CANCELLED, ToolCall};

const NOTICE: &str = "user: Resuming after an unexpected interruption.";

/// Run a prompt until its turn waits, then lose the process.
async fn interrupted(host: &Host, landed: bool) -> Result<MemoryJournal, RuntimeError> {
    let journal = MemoryJournal::new();
    let engine = host.engine_on(&journal).await?;
    let options = PromptOptions {
        turn_id: Some(TurnId::new("t1")?),
        yield_at: None,
    };
    let mut turn = engine.prompt(vec![user("go")], options)?;
    settle(&mut turn).await?;
    Ok(journal.after_crash(landed))
}

#[tokio::test]
async fn a_lost_request_is_made_again_and_the_model_is_told_once() -> TestResult {
    let journal = interrupted(&Host::new([super::script::Answer::Hang]), true).await?;
    let host = Host::new([calls(&[("a", "read")]), says("done")]);
    let start = Start::Journal {
        journal: std::sync::Arc::new(journal.clone()),
        seed: None,
    };
    let (engine, report) = Engine::open(host.config(), start).await?;
    assert_eq!(report.turn, OpenTurnState::Open);
    let mut turn = engine
        .resume(ResumeOptions::default())?
        .ok_or("no turn to resume")?;
    assert_eq!(turn.id().as_str(), "t1");
    finish(&mut turn).await?;
    assert_eq!(
        host.model.histories(),
        [
            vec!["user: go", NOTICE],
            vec!["user: go", NOTICE, "assistant: call a", "tool: a = ok"]
        ]
    );
    assert_eq!(
        journal.batches()?[1..3],
        [vec!["turn_resumed"], vec!["turn_progress"]]
    );
    assert_eq!(engine.shared.lock().log.state.clone(), journal.folded()?);
    Ok(())
}

#[tokio::test]
async fn calls_continue_by_what_is_known_about_them() -> TestResult {
    // The process died while `a` and then `b` ran. `c` had not started.
    let batch = [("a", "slow_read"), ("b", "slow_write"), ("c", "write")];
    let first = Host::new([calls(&batch)]);
    let journal = MemoryJournal::new();
    let engine = first.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    settle(&mut turn).await?;

    // A reader that was running runs again. Nothing else had started.
    let second = Host::new([says("done")]);
    let engine = second.engine_on(&journal.after_crash(true)).await?;
    let mut asks = |_: &ToolCall| Ambiguous::Rerun;
    let mut resumed = engine
        .resume(ResumeOptions {
            on_ambiguous: Some(&mut asks),
            yield_at: None,
        })?
        .ok_or("no turn to resume")?;
    assert_eq!(settle(&mut resumed).await?, ["start a again"]);
    assert!(second.tools.context("a")?.rerun);
    second.tools.finish("a", "ok")?;
    assert_eq!(settle(&mut resumed).await?, ["end a = ok", "start b"]);

    // An effect that may have run is the host's decision.
    first.tools.finish("a", "ok")?;
    settle(&mut turn).await?;
    let journal = journal.after_crash(true);
    for rerun in [false, true] {
        let host = Host::new([says("done")]);
        let engine = host.engine_on(&journal.after_crash(true)).await?;
        let mut asked = Vec::new();
        let mut asks = |call: &ToolCall| {
            asked.push(call.id.clone());
            if rerun {
                Ambiguous::Rerun
            } else {
                Ambiguous::Fail
            }
        };
        let mut turn = engine
            .resume(ResumeOptions {
                on_ambiguous: Some(&mut asks),
                yield_at: None,
            })?
            .ok_or("no turn to resume")?;
        if rerun {
            assert_eq!(settle(&mut turn).await?, ["start b again"]);
            host.tools.finish("b", "ok")?;
            finish(&mut turn).await?;
            assert_eq!(host.tools.started(), ["b", "c"]);
        } else {
            assert_eq!(
                finish(&mut turn).await?[..2],
                [
                    format!("end b = error: {INTERRUPTED_RUNNING}"),
                    "start c".to_owned()
                ]
            );
            assert_eq!(host.tools.started(), ["c"]);
        }
        assert_eq!(asked, ["b"]);
    }

    // Without an answer of the host it does not run again.
    let host = Host::new([says("done")]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine
        .resume(ResumeOptions::default())?
        .ok_or("no turn to resume")?;
    finish(&mut turn).await?;
    assert_eq!(host.tools.started(), ["c"]);
    assert_eq!(engine.shared.lock().log.state.clone(), journal.folded()?);
    Ok(())
}

#[tokio::test]
async fn a_resume_notices_what_happened_while_the_host_was_asked() -> TestResult {
    let journal = interrupted(&Host::new([calls(&[("a", "slow_write")])]), true).await?;
    let host = Host::new([says("done")]);
    let engine = host.engine_on(&journal).await?;
    let mut ended = false;
    let mut asks = |_: &ToolCall| {
        // The host runs the turn from elsewhere, and it is over already.
        ended = matches!(engine.resume(ResumeOptions::default()), Ok(Some(_)));
        Ambiguous::Rerun
    };
    let resumed = engine.resume(ResumeOptions {
        on_ambiguous: Some(&mut asks),
        yield_at: None,
    });
    assert!(matches!(resumed, Err(RuntimeError::TurnRunning)));
    drop(resumed);
    assert!(ended);
    assert!(engine.resume(ResumeOptions::default())?.is_none());
    engine.close().await?;
    assert_eq!(engine.shared.lock().log.state.clone(), journal.folded()?);
    Ok(())
}

#[tokio::test]
async fn an_effect_is_known_before_it_runs() -> TestResult {
    for fault in [Fault::Lose, Fault::Land] {
        let journal = MemoryJournal::new();
        journal.break_at(1, fault);
        let host = Host::new([calls(&[("a", "write")])]);
        let engine = host.engine_on(&journal).await?;
        let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
        settle(&mut turn).await?;
        assert!(host.tools.started().is_empty());

        // The reply shares the fate of its intent. Without both, the model is
        // asked again. With both, nobody can tell that the call did not run.
        let (script, first) = match fault {
            Fault::Land => (
                vec![says("done")],
                format!("end a = error: {INTERRUPTED_RUNNING}"),
            ),
            _ => (
                vec![calls(&[("a", "write")]), says("done")],
                "step 1".to_owned(),
            ),
        };
        let host = Host::new(script);
        let engine = host.engine_on(&journal.after_crash(true)).await?;
        let mut turn = engine
            .resume(ResumeOptions::default())?
            .ok_or("no turn to resume")?;
        assert_eq!(finish(&mut turn).await?[0], first);
    }
    Ok(())
}

#[tokio::test]
async fn a_lost_result_of_a_reader_is_read_again() -> TestResult {
    let host = Host::new([calls(&[("a", "read"), ("b", "slow_read")])]);
    let journal = interrupted(&host, false).await?;
    assert_eq!(
        journal.batches()?.len(),
        1,
        "only the opening was confirmed as durable"
    );
    let host = Host::new([calls(&[("a", "read")]), says("done")]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine
        .resume(ResumeOptions::default())?
        .ok_or("no turn to resume")?;
    finish(&mut turn).await?;
    assert_eq!(turn.outcome().ok_or("no outcome")?.steps, 2);
    Ok(())
}

#[tokio::test]
async fn a_turn_that_kills_three_processes_is_given_up() -> TestResult {
    let host = Host::new([calls(&[("a", "slow_write"), ("b", "read")])]);
    let mut journal = interrupted(&host, true).await?;
    for _ in 0..2 {
        let host = Host::new([]);
        let engine = host.engine_on(&journal).await?;
        let mut asks = |_: &ToolCall| Ambiguous::Rerun;
        let mut turn = engine
            .resume(ResumeOptions {
                on_ambiguous: Some(&mut asks),
                yield_at: None,
            })?
            .ok_or("no turn to resume")?;
        assert_eq!(settle(&mut turn).await?, ["start a again"]);
        journal = journal.after_crash(true);
    }

    let host = Host::new([says("better")]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine
        .resume(ResumeOptions::default())?
        .ok_or("no turn to resume")?;
    let (events, error) = drain(&mut turn).await;
    assert_eq!(
        events,
        [
            format!("end a = error: {INTERRUPTED_RUNNING}"),
            format!("end b = error: {NOT_RUN_CANCELLED}"),
        ]
    );
    assert!(matches!(error, Some(RuntimeError::CrashLoop)), "{error:?}");
    assert!(host.model.requests().is_empty());
    assert!(host.tools.started().is_empty());
    let last = journal.batches()?.pop().ok_or("no batch")?;
    assert_eq!(
        last,
        ["turn_resumed", "tool_result", "tool_result", "turn_failed"]
    );

    // The conversation itself goes on.
    assert!(engine.resume(ResumeOptions::default())?.is_none());
    let mut turn = engine.prompt(vec![user("next")], PromptOptions::default())?;
    finish(&mut turn).await?;
    assert_eq!(outline(&engine.messages()).len(), 5);
    Ok(())
}

#[tokio::test]
async fn a_turn_that_was_put_down_was_not_interrupted() -> TestResult {
    let journal = MemoryJournal::new();
    let host = Host::new([calls(&[("a", "read")]), says("done")]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    turn.control().yield_now();
    finish(&mut turn).await?;
    let mut turn = engine
        .resume(ResumeOptions::default())?
        .ok_or("no turn to resume")?;
    finish(&mut turn).await?;
    assert_eq!(
        host.model.histories()[1],
        ["user: go", "assistant: call a", "tool: a = ok"]
    );
    Ok(())
}

#[tokio::test]
async fn a_follow_up_is_reported_until_the_model_has_answered_it() -> TestResult {
    let journal = MemoryJournal::new();
    let engine = Host::new([]).engine_on(&journal).await?;
    let mut turn = engine
        .follow_up(TurnId::new("t1")?, vec![user("go")])
        .await?
        .ok_or("an idle engine starts at once")?;
    // The process dies with the start of the turn stored and nothing else.
    journal.break_at(0, Fault::Land);
    assert!(settle(&mut turn).await?.is_empty());

    for landed in [true, false] {
        let journal = journal.after_crash(true);
        let engine = Host::new([super::script::Answer::Hang])
            .engine_on(&journal)
            .await?;
        let mut turn = engine
            .resume(ResumeOptions::default())?
            .ok_or("no turn to resume")?;
        assert_eq!(settle(&mut turn).await?, ["input t1"]);

        let host = Host::new([calls(&[("a", "read")]), says("done")]);
        let engine = host.engine_on(&journal.after_crash(landed)).await?;
        let mut turn = engine
            .resume(ResumeOptions::default())?
            .ok_or("no turn to resume")?;
        turn.control().yield_now();
        assert_eq!(
            finish(&mut turn).await?,
            ["input t1", "step 1", "start a", "end a = ok"]
        );
        let mut turn = engine
            .resume(ResumeOptions::default())?
            .ok_or("no turn to resume")?;
        assert_eq!(finish(&mut turn).await?, ["text done", "step 2"]);
    }
    Ok(())
}

#[tokio::test]
async fn an_answered_turn_with_a_waiting_steer_goes_on() -> TestResult {
    let mut state = State::default();
    let mut records: Vec<Record> = Vec::new();
    let turn_id = TurnId::new("t1")?;
    for change in [
        Change::InputAccepted {
            id: "t1".to_owned(),
            input: InputKind::Prompt,
            messages: vec![user("go")],
        },
        Change::TurnProgress {
            turn_id: turn_id.clone(),
            messages: Vec::new(),
            placed: vec!["t1".to_owned()],
        },
        Change::InputAccepted {
            id: "s1".to_owned(),
            input: InputKind::Steer,
            messages: vec![user("also")],
        },
        Change::StepEnded {
            content: vec![super::script::text_content("yes")],
            finish_reason: None,
            usage: None,
        },
    ] {
        let record = state.next(change);
        state.apply(&record)?;
        records.push(record);
    }

    let host = Host::new([says("done")]);
    let engine = host
        .engine_on(&MemoryJournal::with_records(records.clone())?)
        .await?;
    let mut turn = engine
        .resume(ResumeOptions::default())?
        .ok_or("no turn to resume")?;
    assert_eq!(
        finish(&mut turn).await?,
        ["input s1", "text done", "step 2"]
    );
    assert_eq!(
        host.model.histories()[0],
        ["user: go", "assistant: yes", NOTICE, "user: also"]
    );

    // Once the steer is gone, nothing is left to ask the model.
    records.push(state.next(Change::InputWithdrawn {
        id: "s1".to_owned(),
    }));
    let host = Host::new([]);
    let engine = host
        .engine_on(&MemoryJournal::with_records(records)?)
        .await?;
    let mut turn = engine
        .resume(ResumeOptions::default())?
        .ok_or("no turn to resume")?;
    assert!(finish(&mut turn).await?.is_empty());
    assert_eq!(
        turn.outcome().ok_or("no outcome")?.stop,
        StopReason::EndTurn
    );
    Ok(())
}

#[tokio::test]
async fn an_invalid_journal_is_refused_as_a_whole() -> TestResult {
    let state = State::default();
    let orphan = Change::ToolResult {
        call_id: "a".to_owned(),
        output: ToolResultOutput::Text {
            value: "ok".to_owned(),
        },
    };
    let journal = MemoryJournal::with_records(vec![state.next(orphan)])?;
    let opened = Host::new([]).engine_on(&journal).await;
    assert!(matches!(opened, Err(RuntimeError::InvalidJournal(_))));
    Ok(())
}
