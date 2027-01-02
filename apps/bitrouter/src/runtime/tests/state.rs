//! What the records add up to, and which records are refused.

use std::collections::BTreeSet;

use bitrouter_ai::types::{FinishReason, Role, ToolResultOutput};

use super::TestResult;
use super::script::{call_content, message, outline, output, result_content, text_content, user};
use crate::runtime::event::StopReason;
use crate::runtime::record::{Change, InputKind, OpenTurn, TurnId};
use crate::runtime::state::State;

fn accepted(id: &str, input: InputKind) -> Change {
    Change::InputAccepted {
        id: id.to_owned(),
        input,
        messages: vec![user(id)],
    }
}

fn withdrawn(id: &str) -> Change {
    Change::InputWithdrawn { id: id.to_owned() }
}

fn progress(turn: &str, placed: &[&str]) -> Result<Change, String> {
    Ok(Change::TurnProgress {
        turn_id: TurnId::new(turn).map_err(|error| error.to_string())?,
        messages: Vec::new(),
        placed: placed.iter().map(|id| (*id).to_owned()).collect(),
    })
}

fn replied(content: Vec<bitrouter_ai::types::Content>) -> Change {
    Change::StepEnded {
        content,
        finish_reason: Some(FinishReason::ToolCalls),
        usage: None,
    }
}

fn intent(calls: &[&str]) -> Change {
    Change::ToolIntent {
        calls: calls.iter().map(|id| (*id).to_owned()).collect(),
    }
}

fn answered(call_id: &str) -> Change {
    Change::ToolResult {
        call_id: call_id.to_owned(),
        output: output("ok"),
    }
}

fn committed() -> Change {
    Change::TurnCommitted {
        stop: StopReason::EndTurn,
        finish_reason: None,
        usage: None,
        steps: 1,
    }
}

fn seeded(
    messages: Vec<bitrouter_ai::types::Message>,
    from: usize,
    not_started: &[&str],
) -> Result<Change, String> {
    Ok(Change::ConversationSeeded {
        messages,
        open: Some(OpenTurn {
            turn_id: TurnId::new("t1").map_err(|error| error.to_string())?,
            from,
            not_started: not_started.iter().map(|id| (*id).to_owned()).collect(),
        }),
    })
}

/// Apply the changes in order, each as the next record.
fn apply(state: &mut State, changes: impl IntoIterator<Item = Change>) -> Result<(), String> {
    for change in changes {
        let record = state.next(change);
        state.apply(&record)?;
    }
    Ok(())
}

/// A turn whose model asked for `a`, `b` and `c`.
fn with_calls() -> Result<State, String> {
    let mut state = State::default();
    apply(
        &mut state,
        [
            accepted("t1", InputKind::Prompt),
            progress("t1", &["t1"])?,
            replied(vec![
                text_content("working"),
                call_content("a", "read"),
                call_content("b", "write"),
                call_content("c", "read"),
            ]),
        ],
    )?;
    Ok(state)
}

fn unanswered(state: &State) -> Vec<String> {
    state.unanswered().into_iter().map(|call| call.id).collect()
}

#[test]
fn results_take_the_place_of_their_call_whatever_order_they_come_in() -> TestResult {
    let mut state = with_calls()?;
    assert_eq!(unanswered(&state), ["a", "b", "c"]);

    apply(&mut state, [answered("c")])?;
    assert_eq!(unanswered(&state), ["a", "b"]);
    apply(&mut state, [answered("a"), answered("b")])?;
    assert!(unanswered(&state).is_empty());
    assert_eq!(
        outline(&state.messages()),
        [
            "user: t1",
            "assistant: working, call a, call b, call c",
            "tool: a = ok, b = ok, c = ok",
        ]
    );
    Ok(())
}

#[test]
fn a_late_result_enters_in_front_of_what_already_follows_the_reply() -> TestResult {
    let mut state = State::default();
    let reply = message(
        Role::Assistant,
        vec![
            call_content("a", "read"),
            call_content("b", "read"),
            call_content("c", "read"),
        ],
    );
    let messages = vec![
        user("old"),
        reply,
        message(Role::Tool, vec![result_content("b", "before")]),
        user("new"),
    ];
    apply(
        &mut state,
        [seeded(messages, 0, &[])?, answered("c"), answered("a")],
    )?;
    assert_eq!(
        outline(&state.messages()),
        [
            "user: old",
            "assistant: call a, call b, call c",
            "tool: a = ok, b = before, c = ok",
            "user: new",
        ]
    );
    Ok(())
}

#[test]
fn an_old_turn_may_have_used_the_same_call_id() -> TestResult {
    let mut state = State::default();
    let call = || message(Role::Assistant, vec![call_content("a", "read")]);
    let messages = vec![
        user("one"),
        call(),
        message(Role::Tool, vec![result_content("a", "first")]),
        user("two"),
        call(),
    ];
    apply(&mut state, [seeded(messages, 3, &[])?])?;
    assert_eq!(unanswered(&state), ["a"]);
    apply(&mut state, [answered("a")])?;
    assert_eq!(
        outline(&state.messages())[3..],
        ["user: two", "assistant: call a", "tool: a = ok"]
    );
    Ok(())
}

#[test]
fn only_calls_of_the_open_turn_are_unanswered() -> TestResult {
    let mut state = State::default();
    let messages = vec![
        message(Role::Assistant, vec![call_content("a", "read")]),
        user("go on"),
    ];
    apply(&mut state, [seeded(messages, 1, &[])?])?;
    assert!(unanswered(&state).is_empty());
    Ok(())
}

#[test]
fn a_starting_turn_says_which_of_its_calls_never_started() -> TestResult {
    let mut state = State::default();
    let reply = message(
        Role::Assistant,
        vec![call_content("a", "write"), call_content("b", "write")],
    );
    apply(&mut state, [seeded(vec![reply], 0, &["b"])?])?;
    let open = state.open().ok_or("no open turn")?;
    assert!(open.may_have_started("a"));
    assert!(!open.may_have_started("b"));
    assert!(!open.owes_notice());
    Ok(())
}

#[test]
fn an_empty_reply_counts_as_a_step_and_adds_no_message() -> TestResult {
    let mut state = State::default();
    apply(
        &mut state,
        [
            accepted("t1", InputKind::Prompt),
            progress("t1", &["t1"])?,
            replied(Vec::new()),
        ],
    )?;
    let open = state.open().ok_or("no open turn")?;
    assert_eq!(open.steps, 1);
    assert!(open.replied);
    assert_eq!(outline(&state.messages()), ["user: t1"]);
    Ok(())
}

#[test]
fn the_model_is_told_once_about_an_interruption() -> TestResult {
    let mut state = with_calls()?;
    apply(&mut state, [Change::TurnResumed { crashes: 1 }])?;
    assert!(state.open().ok_or("no open turn")?.owes_notice());
    let notice = Change::TurnProgress {
        turn_id: TurnId::new("t1")?,
        messages: vec![user("notice")],
        placed: Vec::new(),
    };
    apply(&mut state, [notice, Change::TurnResumed { crashes: 2 }])?;
    assert!(!state.open().ok_or("no open turn")?.owes_notice());
    Ok(())
}

#[test]
fn only_follow_ups_wait_beyond_their_turn() -> TestResult {
    let mut state = with_calls()?;
    apply(
        &mut state,
        [
            accepted("s1", InputKind::Steer),
            accepted("t2", InputKind::FollowUp),
            answered("a"),
            answered("b"),
            answered("c"),
            committed(),
        ],
    )?;
    assert_eq!(state.steers().count(), 0);
    assert_eq!(state.follow_ups().count(), 1);

    // A new turn may use the ID of an old steer again.
    apply(
        &mut state,
        [progress("t2", &["t2"])?, accepted("s1", InputKind::Steer)],
    )?;
    assert_eq!(state.turns(), 2);
    Ok(())
}

#[test]
fn records_that_do_not_fit_the_conversation_are_refused() -> TestResult {
    let none = || Ok(State::default());
    let open = || {
        let mut state = State::default();
        apply(
            &mut state,
            [accepted("t1", InputKind::Prompt), progress("t1", &["t1"])?],
        )?;
        Ok(state)
    };
    let half = || {
        let mut state = with_calls()?;
        apply(&mut state, [intent(&["a"]), answered("a")])?;
        Ok(state)
    };
    type Case<'a> = (&'a str, &'a dyn Fn() -> Result<State, String>, Change);
    let replaced = |open_from| Change::HistoryReplaced {
        messages: vec![user("summary")],
        open_from,
    };
    let failed = Change::TurnFailed {
        message: "broken".to_owned(),
        crash_loop: false,
    };
    let cases: Vec<Case<'_>> = vec![
        ("no turn is open", &none, accepted("s1", InputKind::Steer)),
        ("no turn is open", &none, replied(Vec::new())),
        ("no turn is open", &none, committed()),
        ("no turn is open", &none, failed),
        ("no turn is open", &none, Change::TurnYielded {}),
        ("no turn is open", &none, Change::TurnHandedOff {}),
        ("no turn is open", &none, Change::TurnResumed { crashes: 0 }),
        ("no turn is open", &none, replaced(0)),
        ("is still open", &open, progress("t2", &[])?),
        ("starts after the last message", &open, replaced(2)),
        ("unanswered call \"x\"", &half, intent(&["x"])),
        ("unanswered call \"a\"", &half, intent(&["b", "a"])),
        ("unanswered call \"x\"", &half, answered("x")),
        ("unanswered call \"a\"", &half, answered("a")),
        ("without a result for call \"b\"", &half, committed()),
        ("no input \"s1\"", &open, withdrawn("s1")),
        ("no input \"s1\"", &open, progress("t1", &["s1"])?),
        ("no input \"t1\"", &open, progress("t1", &["t1"])?),
        ("a turn ID has", &none, accepted("a b", InputKind::FollowUp)),
        ("only the first record", &open, seeded(Vec::new(), 0, &[])?),
        ("after the last message", &none, seeded(Vec::new(), 1, &[])?),
        (
            "not waiting for a result",
            &none,
            seeded(Vec::new(), 0, &["a"])?,
        ),
    ];
    for (reason, state, change) in cases {
        let refused = apply(&mut state()?, [change.clone()]);
        assert!(
            refused.as_ref().is_err_and(|text| text.contains(reason)),
            "{change:?} gave {refused:?} instead of {reason:?}"
        );
    }

    let mut state = open()?;
    apply(&mut state, [accepted("s1", InputKind::Steer)])?;
    assert!(apply(&mut state, [accepted("s1", InputKind::Steer)]).is_err());
    let mut state = open()?;
    apply(
        &mut state,
        [accepted("s1", InputKind::Steer), withdrawn("s1")],
    )?;
    assert!(apply(&mut state, [accepted("s1", InputKind::Steer)]).is_err());
    Ok(())
}

#[test]
fn records_follow_each_other_without_gaps() -> TestResult {
    let mut state = State::default();
    let first = state.next(accepted("t1", InputKind::Prompt));
    assert_eq!((first.seq, first.turn), (1, 0));
    state.apply(&first)?;
    assert!(state.apply(&first).is_err());

    let opens = state.next(progress("t1", &["t1"])?);
    assert_eq!((opens.seq, opens.turn), (2, 1));
    let mut gap = opens.clone();
    gap.seq = 3;
    let mut miscounted = opens.clone();
    miscounted.turn = 2;
    let mut foreign = opens.clone();
    foreign.spec_version = "1.0.0".to_owned();
    for record in [gap, miscounted, foreign] {
        assert!(state.clone().apply(&record).is_err(), "{record:?}");
    }
    state.apply(&opens)?;
    Ok(())
}

#[test]
fn an_intent_says_nothing_about_a_later_call_with_the_same_id() -> TestResult {
    let mut state = State::default();
    let call = || replied(vec![call_content("a", "write")]);
    apply(
        &mut state,
        [
            accepted("t1", InputKind::Prompt),
            progress("t1", &["t1"])?,
            call(),
            intent(&["a"]),
            answered("a"),
            call(),
        ],
    )?;
    assert_eq!(unanswered(&state), ["a"]);
    assert!(!state.open().ok_or("no open turn")?.may_have_started("a"));
    Ok(())
}

#[test]
fn an_intent_ends_with_its_result() -> TestResult {
    let mut state = with_calls()?;
    apply(&mut state, [intent(&["a", "b"]), intent(&["b"])])?;
    let started = |state: &State| -> BTreeSet<String> {
        state.open().map_or_else(BTreeSet::new, |open| {
            state
                .unanswered()
                .into_iter()
                .filter(|call| open.may_have_started(&call.id))
                .map(|call| call.id)
                .collect()
        })
    };
    assert_eq!(started(&state), BTreeSet::from(["a".into(), "b".into()]));
    apply(
        &mut state,
        [Change::ToolResult {
            call_id: "a".to_owned(),
            output: ToolResultOutput::ErrorText {
                value: "no".to_owned(),
            },
        }],
    )?;
    assert_eq!(started(&state), BTreeSet::from(["b".into()]));
    Ok(())
}
