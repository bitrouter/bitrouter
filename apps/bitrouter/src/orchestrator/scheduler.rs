//! Request-owned admission for model work and conservatively classified tool effects.
#[cfg(feature = "server-tools")]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
#[cfg(feature = "server-tools")]
use anyhow::ensure;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

/// Only explicitly known reads may overlap. Commands, writes and unknown effects are exclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    ReadOnly,
    Exclusive,
}

pub(crate) struct Scheduler {
    models: Arc<Semaphore>,
    tools: Arc<Semaphore>,
    effects: Mutex<EffectQueue>,
    #[cfg(feature = "server-tools")]
    model_calls: AtomicUsize,
    #[cfg(feature = "server-tools")]
    tool_calls: AtomicUsize,
    #[cfg(feature = "server-tools")]
    max_model_calls: usize,
    #[cfg(feature = "server-tools")]
    max_tool_calls: usize,
}

#[derive(Default)]
struct EffectQueue {
    exclusive: Option<watch::Receiver<bool>>,
    reads: Vec<watch::Receiver<bool>>,
}

/// Created synchronously in model call order, before futures can be polled in any order.
pub(crate) struct PlannedTool {
    tools: Arc<Semaphore>,
    dependencies: Vec<watch::Receiver<bool>>,
    completed: watch::Sender<bool>,
}

pub(crate) struct ToolPermit {
    _slot: OwnedSemaphorePermit,
    _plan: PlannedTool,
}

impl Drop for PlannedTool {
    fn drop(&mut self) {
        let _ = self.completed.send(true);
    }
}

impl PlannedTool {
    pub(crate) async fn acquire(mut self) -> Result<ToolPermit> {
        for dependency in &mut self.dependencies {
            loop {
                let completed = *dependency.borrow_and_update();
                if completed {
                    break;
                }
                if dependency.changed().await.is_err() {
                    break;
                }
            }
        }
        let slot = self.tools.clone().acquire_owned().await?;
        Ok(ToolPermit {
            _slot: slot,
            _plan: self,
        })
    }
}

impl Scheduler {
    pub(crate) fn new(config: &crate::config::orchestrator::OrchestratorConfig) -> Self {
        Self {
            models: Arc::new(Semaphore::new(config.max_concurrent_models)),
            tools: Arc::new(Semaphore::new(config.max_concurrent_tools)),
            effects: Mutex::new(EffectQueue::default()),
            #[cfg(feature = "server-tools")]
            model_calls: AtomicUsize::new(0),
            #[cfg(feature = "server-tools")]
            tool_calls: AtomicUsize::new(0),
            #[cfg(feature = "server-tools")]
            max_model_calls: config.max_model_calls,
            #[cfg(feature = "server-tools")]
            max_tool_calls: config.max_tool_calls,
        }
    }

    pub(crate) async fn model_slot(&self) -> Result<OwnedSemaphorePermit> {
        Ok(self.models.clone().acquire_owned().await?)
    }

    pub(crate) fn plan_tool(&self, effect: Effect) -> Result<PlannedTool> {
        let mut queue = self
            .effects
            .lock()
            .map_err(|_| anyhow::anyhow!("tool admission unavailable"))?;
        queue.reads.retain(|read| !*read.borrow());
        let mut dependencies = queue.exclusive.iter().cloned().collect::<Vec<_>>();
        let (completed, receiver) = watch::channel(false);
        match effect {
            Effect::ReadOnly => queue.reads.push(receiver),
            Effect::Exclusive => {
                dependencies.append(&mut queue.reads);
                queue.exclusive = Some(receiver);
            }
        }
        Ok(PlannedTool {
            tools: self.tools.clone(),
            dependencies,
            completed,
        })
    }

    #[cfg(test)]
    pub(crate) async fn tool_slot(&self, effect: Effect) -> Result<ToolPermit> {
        self.plan_tool(effect)?.acquire().await
    }

    #[cfg(feature = "server-tools")]
    pub(crate) fn reserve_model(&self) -> Result<()> {
        Self::reserve(&self.model_calls, self.max_model_calls, "model")
    }

    #[cfg(feature = "server-tools")]
    pub(crate) fn reserve_tool(&self) -> Result<()> {
        Self::reserve(&self.tool_calls, self.max_tool_calls, "tool")
    }

    #[cfg(feature = "server-tools")]
    fn reserve(counter: &AtomicUsize, limit: usize, kind: &str) -> Result<()> {
        let mut used = counter.load(Ordering::Acquire);
        loop {
            ensure!(used < limit, "task {kind}-call budget exhausted");
            match counter.compare_exchange_weak(used, used + 1, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => return Ok(()),
                Err(current) => used = current,
            }
        }
    }
}
