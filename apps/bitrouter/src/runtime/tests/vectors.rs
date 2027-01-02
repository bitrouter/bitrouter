//! Stored conversations, what they add up to and how they continue.
//!
//! The cases are data, so that another implementation of the format can use
//! them, too. An absent member of an expected value means null or empty.

use serde::Deserialize;
use serde_json::{Value, json};

use super::TestResult;
use super::journal::MemoryJournal;
use super::script::{Answer, Host, until_it_waits};
use crate::runtime::engine::{Ambiguous, ResumeOptions};
use crate::runtime::error::RuntimeError;
use crate::runtime::event::TurnEvent;
use crate::runtime::model::HostError;
use crate::runtime::record::{Change, decode};
use crate::runtime::state::{Standing, State};
use crate::runtime::tool::ToolCall;

/// A conversation that can be read.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Recovery {
    name: String,
    checkpoint: Option<Value>,
    payloads: Vec<Value>,
    /// What the host says about a call that may have run.
    #[serde(default)]
    ambiguous: Answered,
    /// What the records add up to.
    state: Value,
    /// What a process that resumes the conversation does, up to where it waits
    /// for a model or a tool.
    next: Value,
}

#[derive(Default, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Answered {
    #[default]
    Fail,
    Rerun,
}

/// A conversation that is refused.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Refusal {
    name: String,
    payloads: Vec<Value>,
    /// A part of the reason.
    reason: String,
}

fn bytes(values: &[Value]) -> Result<Vec<Vec<u8>>, serde_json::Error> {
    values.iter().map(serde_json::to_vec).collect()
}

/// An object without its empty members.
fn compact(mut value: Value) -> Value {
    if let Some(members) = value.as_object_mut() {
        members.retain(|_, member| !member.is_null() && *member != json!([]));
    }
    value
}

fn describe(state: &State) -> Value {
    let open = state.open().map(|open| {
        let unanswered: Vec<Value> = state
            .unanswered()
            .iter()
            .map(|call| json!({"call": call.id, "started": open.may_have_started(&call.id)}))
            .collect();
        compact(json!({
            "turn_id": open.turn_id,
            "from": open.from,
            "steps": open.steps,
            "crashes": open.crashes,
            "put_down": open.standing == Standing::PutDown,
            "unanswered": unanswered,
        }))
    });
    compact(json!({
        "messages": *state.messages(),
        "open": open,
        "steers": state.steers().map(|input| &input.id).collect::<Vec<_>>(),
        "follow_ups": state.follow_ups().map(|input| &input.id).collect::<Vec<_>>(),
        "last_turn": state.last_turn(),
        "last_usage": state.last_usage(),
        "turn": state.turns(),
        "seq": state.seq(),
    }))
}

/// Resume the conversation until it waits, and describe what it did.
async fn resume(journal: &MemoryJournal, answer: Answered) -> Result<Value, HostError> {
    let host = Host::answering(|_| Answer::Hang);
    let engine = host.engine_on(journal).await?;
    let found = journal.records()?.len();
    let stored = engine.messages();
    let mut asks = Vec::new();
    let mut ask = |call: &ToolCall| {
        asks.push(call.id.clone());
        match answer {
            Answered::Fail => Ambiguous::Fail,
            Answered::Rerun => Ambiguous::Rerun,
        }
    };
    let turn = engine.resume(ResumeOptions {
        on_ambiguous: Some(&mut ask),
        yield_at: None,
    })?;
    let Some(mut turn) = turn else {
        return Ok(json!({}));
    };
    let mut starts = Vec::new();
    let mut results = Vec::new();
    let mut error = None;
    for item in until_it_waits(&mut turn).await {
        match item {
            Ok(TurnEvent::ToolStart { call, rerun, .. }) => {
                starts.push(json!({"call": call.id, "rerun": rerun}));
            }
            Ok(TurnEvent::ToolEnd { call_id, output }) => {
                results.push(json!({"call": call_id, "output": output}));
            }
            Ok(_) => {}
            Err(RuntimeError::CrashLoop) => error = Some("crash_loop"),
            Err(other) => return Err(other.into()),
        }
    }
    let crashes = journal
        .records()?
        .into_iter()
        .skip(found)
        .find_map(|record| match record.change {
            Change::TurnResumed { crashes } => Some(crashes),
            _ => None,
        });
    let request = host.model.requests().pop().map(|request| {
        let messages = request.prompt.messages;
        let known = messages
            .iter()
            .zip(&stored)
            .take_while(|(message, stored)| message == stored)
            .count();
        json!({"step": request.step, "messages": messages[known..]})
    });
    Ok(compact(json!({
        "turn": turn.id(),
        "crashes": crashes,
        "asks": asks,
        "results": results,
        "starts": starts,
        "request": request,
        "error": error,
    })))
}

#[tokio::test]
async fn a_stored_conversation_is_read_and_continued_by_the_rules() -> TestResult {
    let cases: Vec<Recovery> = serde_json::from_str(include_str!("vectors/recovery.json"))?;
    for case in cases {
        let name = &case.name;
        let checkpoint = case.checkpoint.as_ref().map(serde_json::to_vec);
        let journal =
            MemoryJournal::with_payloads(checkpoint.transpose()?, bytes(&case.payloads)?)?;
        // What is written is what was read, member by member.
        for payload in &case.payloads {
            let records = decode(&serde_json::to_vec(payload)?)?;
            assert_eq!(json!({ "records": records }), *payload, "{name}");
        }
        let engine = Host::new([]).engine_on(&journal).await?;
        let state = describe(&engine.shared.lock().log.state);
        assert_eq!(state, case.state, "{name}");
        assert_eq!(resume(&journal, case.ambiguous).await?, case.next, "{name}");
    }
    Ok(())
}

#[tokio::test]
async fn a_conversation_that_breaks_a_rule_is_refused() -> TestResult {
    let cases: Vec<Refusal> = serde_json::from_str(include_str!("vectors/refusals.json"))?;
    for case in cases {
        let journal = MemoryJournal::with_payloads(None, bytes(&case.payloads)?)?;
        let opened = Host::new([]).engine_on(&journal).await.err();
        assert!(
            matches!(&opened, Some(RuntimeError::InvalidJournal(text)) if text.contains(&case.reason)),
            "{}: {opened:?}",
            case.name
        );
    }
    Ok(())
}
