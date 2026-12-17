//! A test driver that records lifecycle calls and runs no commands.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;

use super::driver::{
    Dormancy, Result, SandboxDriver, SandboxError, SandboxHandle, ShellProcess, ShellRun,
};

/// Records `create`, `suspend`, `resume`, `archive` and `destroy` calls.
#[derive(Default)]
pub(super) struct FakeDriver {
    calls: Mutex<Vec<String>>,
    created: AtomicUsize,
    failing_suspend: AtomicBool,
    failing_archive: AtomicBool,
}

impl FakeDriver {
    /// Every lifecycle call so far, as `verb handle`.
    pub(super) fn calls(&self) -> Vec<String> {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Make every later `suspend` fail.
    pub(super) fn fail_suspend(&self) {
        self.failing_suspend.store(true, Ordering::SeqCst);
    }

    /// Make every later `archive` fail.
    pub(super) fn fail_archive(&self) {
        self.failing_archive.store(true, Ordering::SeqCst);
    }

    fn record(&self, call: String) {
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(call);
    }
}

#[async_trait]
impl SandboxDriver for FakeDriver {
    async fn create(&self) -> Result<SandboxHandle> {
        let handle = format!("fake-{}", self.created.fetch_add(1, Ordering::SeqCst));
        self.record(format!("create {handle}"));
        Ok(SandboxHandle::new(handle))
    }

    async fn run(
        &self,
        _sandbox: &SandboxHandle,
        _script: &str,
        _args: &[&str],
        _stdin: Option<Vec<u8>>,
    ) -> Result<ShellRun> {
        Err(SandboxError::Unavailable(
            "the fake driver runs no commands".into(),
        ))
    }

    async fn spawn(
        &self,
        _sandbox: &SandboxHandle,
        _script: &str,
        _args: &[&str],
    ) -> Result<ShellProcess> {
        Err(SandboxError::Unavailable(
            "the fake driver runs no commands".into(),
        ))
    }

    async fn suspend(&self, sandbox: &SandboxHandle) -> Result<()> {
        self.record(format!("suspend {}", sandbox.as_str()));
        if self.failing_suspend.load(Ordering::SeqCst) {
            return Err(SandboxError::Unavailable("suspend failed".into()));
        }
        Ok(())
    }

    async fn archive(&self, sandbox: &SandboxHandle) -> Result<()> {
        self.record(format!("archive {}", sandbox.as_str()));
        if self.failing_archive.load(Ordering::SeqCst) {
            return Err(SandboxError::Unavailable("archive failed".into()));
        }
        Ok(())
    }

    async fn resume(&self, sandbox: &SandboxHandle, from: Dormancy) -> Result<()> {
        self.record(format!("resume {} {from:?}", sandbox.as_str()));
        Ok(())
    }

    async fn destroy(&self, sandbox: &SandboxHandle) -> Result<()> {
        self.record(format!("destroy {}", sandbox.as_str()));
        Ok(())
    }
}
