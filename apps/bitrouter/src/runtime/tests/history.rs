//! Replacing the history while a turn is open.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use bitrouter_ai::types::{Content, FinishReason, Message, Role, ToolResultOutput};
use tokio::sync::Notify;

use super::TestResult;
use super::journal::MemoryJournal;
use super::script::{
    Host, call_content, calls, drain, finish, lock, message, outline, output, reply,
    result_content, says, settle, step_usage, text_content, user, whole,
};
use crate::runtime::engine::{Engine, PromptOptions, Start};
use crate::runtime::error::RuntimeError;
use crate::runtime::event::StopReason;
use crate::runtime::history::{HistoryPolicy, HistoryView, Replacement};
use crate::runtime::model::HostError;
use crate::runtime::tool::{CallContext, Tool, ToolCall, ToolSpec, Toolbox};

/// Gives prepared answers and keeps what it was asked.
#[derive(Default)]
struct Policy {
    answers: Mutex<VecDeque<Result<Option<Replacement>, HostError>>>,
    views: Mutex<Vec<HistoryView>>,
    hangs: bool,
}

impl Policy {
    fn new(answers: impl IntoIterator<Item = Result<Option<Replacement>, HostError>>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers.into_iter().collect()),
            ..Self::default()
        })
    }
}

#[async_trait]
impl HistoryPolicy for Policy {
    async fn before_request(&self, view: HistoryView) -> Result<Option<Replacement>, HostError> {
        lock(&self.views).push(view);
        if self.hangs {
            std::future::pending::<()>().await;
        }
        let answer = lock(&self.answers).pop_front();
        answer.unwrap_or(Ok(None))
    }
}

fn summary() -> Replacement {
    Replacement {
        messages: vec![user("summary")],
        open_from: 1,
    }
}

#[tokio::test]
async fn a_replacement_is_stored_and_comes_before_waiting_steers() -> TestResult {
    let journal = MemoryJournal::new();
    let policy = Policy::new([Ok(None), Ok(Some(summary()))]);
    let mut host = Host::new([calls(&[("a", "slow_read")]), says("done")]);
    host.history = Some(policy.clone());
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    settle(&mut turn).await?;
    turn.control()
        .steer("s1".to_owned(), vec![user("also")])
        .await?;
    host.tools.finish("a", "ok")?;

    // The opening, the reply with its intent, the steer and the result.
    journal.hold_after(4);
    assert_eq!(
        settle(&mut turn).await?,
        ["end a = ok", "replaced by 1"],
        "the request waits until the replacement is stored"
    );
    assert_eq!(host.model.requests().len(), 1);
    journal.release();
    assert_eq!(
        finish(&mut turn).await?,
        ["input s1", "text done", "step 2"]
    );
    assert_eq!(host.model.histories()[1], ["user: summary", "user: also"]);

    let views = lock(&policy.views).clone();
    assert_eq!(views.len(), 2);
    assert_eq!(
        outline(&views[1].messages),
        ["user: go", "assistant: call a", "tool: a = ok"],
        "the policy does not see what waits"
    );
    assert_eq!((views[0].open_from, &views[0].last_usage), (0, &None));
    assert_eq!(views[1].last_usage, Some(step_usage()));
    assert_eq!(engine.shared.lock().log.state.clone(), journal.folded()?);
    Ok(())
}

#[tokio::test]
async fn a_history_that_cannot_continue_is_kept() -> TestResult {
    let call = || message(Role::Assistant, vec![call_content("a", "read")]);
    let result = || message(Role::Tool, vec![result_content("a", "ok")]);
    let from_start = |messages| {
        Ok(Some(Replacement {
            messages,
            open_from: 0,
        }))
    };
    for answer in [
        Err("the summary failed".into()),
        Ok(Some(Replacement {
            messages: vec![user("x")],
            open_from: 2,
        })),
        from_start(vec![call()]),
        from_start(vec![result()]),
        from_start(vec![result(), call()]),
        from_start(vec![call(), call(), result()]),
        from_start(vec![call(), result(), result()]),
        from_start(vec![message(
            Role::User,
            vec![Content::ResponsesItem { item: nested(126)? }],
        )]),
    ] {
        let mut host = Host::new([says("done")]);
        host.history = Some(Policy::new([answer]));
        let engine = host.engine().await?;
        let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
        assert_eq!(finish(&mut turn).await?, ["text done", "step 1"]);
        assert_eq!(host.model.histories()[0], ["user: go"]);
    }

    // Only the open turn has to be whole. What is older was accepted before.
    // An ID can come again once its call has a result.
    let mut host = Host::new([says("done")]);
    host.history = Some(Policy::new([Ok(Some(Replacement {
        messages: vec![result(), call(), result(), call(), result(), user("go")],
        open_from: 1,
    }))]));
    let engine = host.engine().await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    assert_eq!(finish(&mut turn).await?[0], "replaced by 6");
    Ok(())
}

#[tokio::test]
async fn what_comes_while_the_policy_thinks_still_counts() -> TestResult {
    /// Summarizes the history of the second request once the test says so.
    struct Thinks(Notify);

    #[async_trait]
    impl HistoryPolicy for Thinks {
        async fn before_request(
            &self,
            view: HistoryView,
        ) -> Result<Option<Replacement>, HostError> {
            if view.messages.len() == 1 {
                return Ok(None);
            }
            self.0.notified().await;
            Ok(Some(summary()))
        }
    }

    for yields in [false, true] {
        let policy = Arc::new(Thinks(Notify::new()));
        let mut host = Host::new([calls(&[("a", "read")]), says("done")]);
        host.history = Some(policy.clone());
        let engine = host.engine().await?;
        let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
        settle(&mut turn).await?;
        let control = turn.control();
        control.steer("s1".to_owned(), vec![user("also")]).await?;
        if yields {
            control.yield_now();
        }
        policy.0.notify_one();
        let events = finish(&mut turn).await?;
        let outcome = turn.outcome().ok_or("no outcome")?;
        assert_eq!(events[0], "replaced by 1");
        if yields {
            assert_eq!(outcome.stop, StopReason::Yielded);
            assert_eq!(outcome.unplaced.len(), 1);
            assert_eq!(host.model.requests().len(), 1);
        } else {
            assert_eq!(events[1..], ["input s1", "text done", "step 2"]);
        }
    }
    Ok(())
}

#[tokio::test]
async fn the_provider_can_replace_the_history_its_reply_follows() -> TestResult {
    let journal = MemoryJournal::new();
    let mut compacted = reply(vec![call_content("a", "read")], FinishReason::ToolCalls);
    compacted.replaced = Some(summary());
    let host = Host::new([whole(compacted), says("done")]);
    let engine = host.engine_on(&journal).await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    assert_eq!(
        finish(&mut turn).await?,
        [
            "replaced by 1",
            "step 1",
            "start a",
            "end a = ok",
            "text done",
            "step 2"
        ]
    );
    assert_eq!(
        journal.batches()?[1],
        ["history_replaced", "step_ended", "tool_intent"]
    );
    assert_eq!(
        host.model.histories()[1],
        ["user: summary", "assistant: call a", "tool: a = ok"]
    );
    assert_eq!(
        outline(&host.tools.context("a")?.conversation),
        ["user: summary"]
    );
    Ok(())
}

#[tokio::test]
async fn a_policy_that_takes_long_can_be_cancelled() -> TestResult {
    let policy = Arc::new(Policy {
        hangs: true,
        ..Policy::default()
    });
    let mut host = Host::new([]);
    host.history = Some(policy.clone());
    let engine = host.engine().await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    settle(&mut turn).await?;
    turn.control().cancel();
    assert!(lock(&policy.views)[0].cancel.is_cancelled());
    finish(&mut turn).await?;
    assert_eq!(
        turn.outcome().ok_or("no outcome")?.stop,
        StopReason::Cancelled
    );
    assert!(host.model.requests().is_empty());
    Ok(())
}

#[tokio::test]
async fn a_policy_is_not_asked_when_no_request_follows() -> TestResult {
    let policy = Policy::new([]);
    let mut host = Host::new([whole(reply(vec![text_content("done")], FinishReason::Stop))]);
    host.history = Some(policy.clone());
    let engine = host.engine().await?;
    let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
    finish(&mut turn).await?;
    assert_eq!(lock(&policy.views).len(), 1);
    Ok(())
}

/// Returns JSON that is this deep.
struct Deep(usize);

fn nested(depth: usize) -> Result<serde_json::Value, serde_json::Error> {
    serde_json::from_str(&format!("{}{}", "[".repeat(depth), "]".repeat(depth)))
}

#[async_trait]
impl Tool for Deep {
    fn spec(&self) -> ToolSpec {
        ToolSpec::reader()
    }

    async fn call(&self, _: ToolCall, _: CallContext) -> ToolResultOutput {
        nested(self.0).map_or_else(
            |error| output(&error.to_string()),
            |value| ToolResultOutput::Json { value },
        )
    }
}

impl Toolbox for Deep {
    fn resolve(&self, _: &ToolCall) -> Option<Arc<dyn Tool>> {
        Some(Arc::new(Self(self.0)))
    }
}

/// Replaces every history by itself, with one more message in front.
struct Keeps(Message);

#[async_trait]
impl HistoryPolicy for Keeps {
    async fn before_request(&self, view: HistoryView) -> Result<Option<Replacement>, HostError> {
        let mut messages = vec![self.0.clone()];
        messages.extend_from_slice(&view.messages);
        Ok(Some(Replacement {
            messages,
            open_from: view.open_from + 1,
        }))
    }
}

#[tokio::test]
async fn what_was_stored_once_can_be_stored_wherever_it_goes() -> TestResult {
    let mut stored = Vec::new();
    for depth in 105..127 {
        let item = Content::ResponsesItem {
            item: nested(depth)?,
        };
        for (kind, answer) in [
            ("a result", calls(&[("a", "deep")])),
            ("a reply", whole(reply(vec![item], FinishReason::Stop))),
        ] {
            let journal = MemoryJournal::new();
            let mut host = Host::new([answer, says("done")]);
            host.limits.checkpoint_after_bytes = 0;
            let mut config = host.config();
            config.toolbox = Arc::new(Deep(depth));
            let start = Start::Journal {
                journal: Arc::new(journal.clone()),
                seed: None,
            };
            let (engine, _) = Engine::open(config, start).await?;
            let mut turn = engine.prompt(vec![user("go")], PromptOptions::default())?;
            let (_, error) = drain(&mut turn).await;
            if let Some(error) = error {
                assert!(matches!(error, RuntimeError::Journal(_)), "{error}");
                continue;
            }
            stored.push((kind, depth));
            assert!(journal.checkpoint().is_some(), "{kind} at {depth}");
            engine.checkpoint()?.to_bytes()?;

            let mut host = Host::new([says("more")]);
            host.history = Some(Arc::new(Keeps(user("before"))));
            let engine = host.engine_on(&journal).await?;
            let mut turn = engine.prompt(vec![user("go on")], PromptOptions::default())?;
            let events = finish(&mut turn).await?;
            assert!(events[0].starts_with("replaced"), "{kind} at {depth}");
        }
    }
    for kind in ["a result", "a reply"] {
        assert!(stored.contains(&(kind, 105)), "{stored:?}");
        assert!(!stored.contains(&(kind, 126)), "{stored:?}");
    }
    Ok(())
}
