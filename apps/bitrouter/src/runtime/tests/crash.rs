//! A process that dies at any append, and the process that takes over.

use std::sync::Arc;

use async_trait::async_trait;
use bitrouter_ai::types::{FinishReason, Message};

use super::TestResult;
use super::journal::{Fault, MemoryJournal};
use super::script::{
    Answer, Host, call_content, calls, delta, drain, outline, reply, says, user, whole,
};
use crate::runtime::engine::{Engine, PromptOptions, ResumeOptions};
use crate::runtime::error::{RuntimeError, SteerError};
use crate::runtime::event::StopReason;
use crate::runtime::history::{HistoryPolicy, HistoryView, Replacement};
use crate::runtime::model::HostError;
use crate::runtime::record::TurnId;
use crate::runtime::tool::INTERRUPTED_RUNNING;

const NOTICE: &str = "user: Resuming after an unexpected interruption.";

/// A conversation with a caller that asks for the turn `t1` until it knows how
/// it ended.
#[derive(Clone, Copy)]
struct Script {
    name: &'static str,
    /// Whether the caller steers the turn and queues the turn `t2` behind it.
    talks: bool,
    /// Whether the caller lets the turn yield after each step.
    yields: bool,
    /// Whether the host replaces the history once.
    replaces: bool,
    /// What the model answers to a step of a turn.
    answers: fn(&str, u32) -> Answer,
}

fn scripts() -> [Script; 6] {
    [
        Script::new("every kind of tool", |_, step| match step {
            1 => calls(&[
                ("a", "read"),
                ("b", "write"),
                ("c", "read"),
                ("d", "put"),
                ("e", "write"),
            ]),
            2 => calls(&[("f", "read"), ("g", "read")]),
            _ => says("done"),
        }),
        Script {
            talks: true,
            ..Script::new("a steer and a follow-up", |turn, step| match (turn, step) {
                ("t1", 1) => calls(&[("a", "write")]),
                ("t2", 1) => calls(&[("b", "write")]),
                _ => says("done"),
            })
        },
        Script {
            yields: true,
            ..Script::new("a turn that yields", |_, step| match step {
                1 => calls(&[("a", "write")]),
                2 => calls(&[("b", "write")]),
                _ => says("done"),
            })
        },
        Script {
            replaces: true,
            ..Script::new("a history that is replaced", |_, step| match step {
                1 => calls(&[("a", "write")]),
                2 => {
                    let content = vec![call_content("b", "write")];
                    let mut compacted = reply(content, FinishReason::ToolCalls);
                    compacted.replaced = Some(summary("shorter"));
                    whole(compacted)
                }
                _ => says("done"),
            })
        },
        Script::new("a reply that is cut", |_, step| match step {
            1 => calls(&[("a", "write")]),
            _ => whole(reply(
                vec![call_content("x", "write")],
                FinishReason::Length,
            )),
        }),
        Script::new("a request that fails", |_, step| match step {
            1 => calls(&[("a", "write")]),
            _ => Answer::Stream(vec![Ok(delta("half")), Err("gone".into())]),
        }),
    ]
}

fn summary(text: &str) -> Replacement {
    Replacement {
        messages: vec![user(text)],
        open_from: 1,
    }
}

/// Replaces the history that ends with the result of the first call.
struct Summarizes;

#[async_trait]
impl HistoryPolicy for Summarizes {
    async fn before_request(&self, view: HistoryView) -> Result<Option<Replacement>, HostError> {
        let history = outline(&view.messages);
        let long = history.iter().any(|line| line == "assistant: call a");
        Ok(long.then(|| summary("short")))
    }
}

impl Script {
    fn new(name: &'static str, answers: fn(&str, u32) -> Answer) -> Self {
        Self {
            name,
            talks: false,
            yields: false,
            replaces: false,
            answers,
        }
    }

    /// Model and tools, which outlive every process.
    fn host(self) -> Host {
        let mut host =
            Host::answering(move |request| (self.answers)(request.turn_id.as_str(), request.step));
        if self.replaces {
            host.history = Some(Arc::new(Summarizes));
        }
        host
    }

    /// Hold the conversation in one process. `answered` is what the caller
    /// remembers when that process dies: it knows how `t1` ended.
    async fn run(
        self,
        host: &Host,
        journal: &MemoryJournal,
        answered: &mut bool,
    ) -> Result<Engine, RuntimeError> {
        let engine = host.engine_on(journal).await?;
        while !*answered {
            let options = PromptOptions {
                turn_id: Some(TurnId::new("t1")?),
                yield_at: None,
            };
            let mut turn = match engine.prompt(vec![user("go")], options) {
                Err(RuntimeError::TurnFailed(_)) => {
                    *answered = true;
                    break;
                }
                turn => turn?,
            };
            if self.yields {
                turn.control().yield_now();
            }
            if self.talks {
                // The caller cannot know what an earlier process accepted.
                let control = turn.control();
                match control.steer("s1".to_owned(), vec![user("also")]).await {
                    Ok(()) | Err(SteerError::DuplicateId | SteerError::TurnStopped) => {}
                    Err(SteerError::Runtime(error)) => return Err(error),
                    Err(error) => return Err(RuntimeError::InvalidInput(error.to_string())),
                }
                match engine
                    .follow_up(TurnId::new("t2")?, vec![user("then")])
                    .await
                {
                    Ok(None) | Err(RuntimeError::InvalidInput(_)) => {}
                    Ok(Some(_)) => return Err(RuntimeError::TurnOpen),
                    Err(error) => return Err(error),
                }
            }
            *answered = match drain(&mut turn).await.1 {
                None => turn.outcome().map(|outcome| outcome.stop) != Some(StopReason::Yielded),
                Some(RuntimeError::Model(_)) => true,
                Some(error) => return Err(error),
            };
        }
        while let Some(mut turn) = engine.resume(ResumeOptions::default())? {
            if let Some(error) = drain(&mut turn).await.1 {
                return Err(error);
            }
        }
        Ok(engine)
    }

    /// Hold the conversation while one process after the other dies. Returns
    /// the final history, or nothing if it ended before the last crash.
    async fn survive(
        self,
        host: &Host,
        crashes: &[Crash],
    ) -> Result<Option<Vec<Message>>, HostError> {
        let mut journal = MemoryJournal::new();
        let mut answered = false;
        for crash in crashes {
            journal.break_at(crash.append, crash.fault);
            tokio::select! {
                biased;
                ended = self.run(host, &journal, &mut answered) => {
                    ended?;
                    return Ok(None);
                }
                () = journal.stuck() => {}
            }
            // Neither the turn nor the engine could say goodbye.
            journal = journal.after_crash(crash.keeps);
        }
        let engine = self.run(host, &journal, &mut answered).await?;
        assert_eq!(engine.shared.lock().log.state.clone(), journal.folded()?);
        Ok(Some(engine.messages()))
    }
}

/// When a process dies, and what the next one finds.
#[derive(Debug, Clone, Copy)]
struct Crash {
    append: usize,
    fault: Fault,
    /// Whether the store kept what it had confirmed without a barrier.
    keeps: bool,
}

impl Crash {
    /// Every crash at this append: lost with everything since the last
    /// barrier, lost alone, and stored without a confirmation.
    fn at(append: usize) -> [Self; 3] {
        [
            (Fault::Lose, false),
            (Fault::Lose, true),
            (Fault::Land, true),
        ]
        .map(|(fault, keeps)| Self {
            append,
            fault,
            keeps,
        })
    }
}

/// The history without what only an interruption adds: the notices, and the
/// results of calls that may have run.
fn without_interruptions(messages: &[Message]) -> Vec<String> {
    let doubt = format!("error: {INTERRUPTED_RUNNING}");
    outline(messages)
        .into_iter()
        .filter(|line| line != NOTICE)
        .map(|line| line.replace(&doubt, "ok"))
        .collect()
}

#[tokio::test]
async fn a_conversation_survives_a_crash_at_any_append() -> TestResult {
    for script in scripts() {
        let whole = script
            .survive(&script.host(), &[])
            .await?
            .ok_or("no history")?;
        let whole = outline(&whole);

        let mut runs = 0;
        for first in (0..).map(Crash::at) {
            let before = runs;
            for first in first {
                // One process dies, and then the one that took over, too.
                let second = (0..).map(|append| vec![first, Crash { append, ..first }]);
                for crashes in std::iter::once(vec![first]).chain(second) {
                    let host = script.host();
                    let Some(messages) = script.survive(&host, &crashes).await? else {
                        break;
                    };
                    runs += 1;
                    let case = format!("{}, {crashes:?}", script.name);
                    assert_eq!(without_interruptions(&messages), whole, "{case}");
                    let lines = outline(&messages);
                    let notices = lines.iter().filter(|line| *line == NOTICE).count();
                    assert!(notices <= 1 + usize::from(script.talks), "{case}");
                    assert!(host.tools.repeated_effects().is_empty(), "{case}");
                }
            }
            if runs == before {
                break;
            }
        }
        assert!(runs > 40, "{}: only {runs} runs crashed", script.name);
    }
    Ok(())
}
