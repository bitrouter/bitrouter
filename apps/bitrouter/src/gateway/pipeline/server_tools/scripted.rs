//! A scripted upstream for tool loop tests: it answers each turn from a
//! script and keeps the prompts it received.

use std::collections::{BTreeSet, VecDeque};
use std::sync::Mutex;

use async_trait::async_trait;

use super::loop_controller::UpstreamTurn;
use super::stream::UpstreamStream;
use crate::gateway::error::{BitrouterError, Result};
use crate::gateway::pipeline::executor::StreamPartStream;
use crate::gateway::pipeline::types::ExecutionResult;
use bitrouter_ai::types::{GenerateResult, Prompt, StreamPart};

/// Answers each upstream turn with the next of its `turns`: an execution
/// result, a generation or the parts of a stream.
pub(crate) struct Scripted<T> {
    turns: Mutex<VecDeque<T>>,
    prompts: Mutex<Vec<Prompt>>,
}

impl<T> Scripted<T> {
    pub(crate) fn new(turns: Vec<T>) -> Self {
        Self {
            turns: Mutex::new(turns.into()),
            prompts: Mutex::new(Vec::new()),
        }
    }

    /// The prompts of the turns so far, in order.
    pub(crate) fn prompts(&self) -> Vec<Prompt> {
        self.prompts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Keep `prompt` and take the next turn.
    fn next(&self, prompt: &Prompt) -> Result<T> {
        self.prompts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(prompt.clone());
        self.turns
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front()
            .ok_or_else(|| BitrouterError::internal("no scripted turn left"))
    }
}

#[async_trait]
impl UpstreamTurn for Scripted<ExecutionResult> {
    async fn run(&self, prompt: &Prompt, _: &BTreeSet<String>) -> Result<ExecutionResult> {
        self.next(prompt)
    }
}

#[async_trait]
impl UpstreamTurn for Scripted<GenerateResult> {
    async fn run(&self, prompt: &Prompt, _: &BTreeSet<String>) -> Result<ExecutionResult> {
        Ok(ExecutionResult {
            provider_id: "p".to_owned(),
            model_id: "m".to_owned(),
            account_label: None,
            result: self.next(prompt)?.into(),
            request_duration_ms: 0,
            upstream_duration_ms: None,
            server_tool_calls: Vec::new(),
        })
    }
}

#[async_trait]
impl UpstreamStream for Scripted<Vec<StreamPart>> {
    async fn run(&self, prompt: &Prompt, _: &BTreeSet<String>) -> Result<StreamPartStream> {
        let parts = self.next(prompt)?;
        Ok(Box::pin(futures::stream::iter(parts.into_iter().map(Ok))))
    }
}
