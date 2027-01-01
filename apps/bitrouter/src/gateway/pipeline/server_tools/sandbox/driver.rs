//! The [`SandboxDriver`] seam: sandbox lifecycle plus two shell primitives.

use std::pin::Pin;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncWrite};

/// A sandbox operation failure.
#[derive(Debug, thiserror::Error)]
pub enum SandboxError {
    /// The driver could not reach the sandbox: its client is missing, its
    /// daemon is down, or the sandbox is gone or not running.
    #[error("sandbox unavailable: {0}")]
    Unavailable(String),
    /// The sandbox refused to start a script because it is suspended or
    /// stopped, so the script never started (see [`SandboxDriver::run`]).
    /// The message is the refusal.
    #[error("sandbox not running: {0}")]
    NotRunning(String),
    /// The sandbox refused a file operation, for example on a permission
    /// error. The message comes from inside the sandbox.
    #[error("sandbox refused the operation: {0}")]
    Refused(String),
    /// The sandbox answered in a shape the gateway does not expect.
    #[error("sandbox protocol error: {0}")]
    Protocol(String),
    /// Talking to the driver's client failed.
    #[error("sandbox I/O failed: {0}")]
    Io(#[from] std::io::Error),
}

/// Result of a sandbox operation.
pub type Result<T> = std::result::Result<T, SandboxError>;

/// The driver's identity for one sandbox, for example a Docker container id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SandboxHandle(String);

impl SandboxHandle {
    /// Wrap a driver-assigned identity.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// The driver-assigned identity.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// The dormant state a sandbox resumes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dormancy {
    /// Processes and files were kept ([`SandboxDriver::suspend`]).
    Suspended,
    /// Only files were kept ([`SandboxDriver::archive`]).
    Archived,
}

/// A finished shell script run inside a sandbox.
#[derive(Debug)]
pub struct ShellRun {
    /// Exit status of the driver's client. `None` when it was killed by a
    /// signal. A client error and the script's own exit status share this
    /// value, so scripts report outcomes on stdout or with reserved codes.
    pub status: Option<i32>,
    /// What the script wrote to stdout, at most the run's limit.
    pub stdout: Vec<u8>,
    /// What the script (or the driver's client) wrote to stderr, at most
    /// the run's limit.
    pub stderr: Vec<u8>,
}

/// A shell script kept running inside a sandbox, with its stdin and stdout.
/// Dropping it stops the driver's client; the sandbox side may outlive that.
pub struct ShellProcess {
    /// Writes to the script's stdin.
    pub stdin: Pin<Box<dyn AsyncWrite + Send>>,
    /// Reads the script's stdout.
    pub stdout: Pin<Box<dyn AsyncRead + Send>>,
    /// Keeps the driver's client alive for as long as the process is used.
    pub owner: Box<dyn Send>,
}

/// A sandbox provider: Docker today, a cloud sandbox later.
///
/// Scripts run as `sh -c SCRIPT sh ARGS…`, so arguments arrive as `$1`, `$2`
/// and so on and are never interpolated into the script text.
#[async_trait]
pub trait SandboxDriver: Send + Sync {
    /// Create and start a new sandbox that `sandbox` names. The registry
    /// chooses and records the handle first, so a sandbox whose creation
    /// failed or never returned can still be destroyed by it.
    async fn create(&self, sandbox: &SandboxHandle) -> Result<()>;

    /// Run `script` with `args` to completion. `stdin`, when given, is
    /// written to the script's stdin and then closed. At most `limit` bytes
    /// of each output stream are read: when the script writes more, the
    /// driver stops its client at once and fails with
    /// [`SandboxError::Protocol`], so code inside the sandbox cannot fill
    /// the gateway's memory. When the sandbox refuses to start the script
    /// because it is suspended or stopped, the run fails with
    /// [`SandboxError::NotRunning`]; the driver reports that only for a
    /// refusal that proves the script never started. Code inside the sandbox
    /// can imitate the refusal, so the gateway checks it with
    /// [`Self::dormancy`] before it runs the script again.
    async fn run(
        &self,
        sandbox: &SandboxHandle,
        script: &str,
        args: &[&str],
        stdin: Option<Vec<u8>>,
        limit: usize,
    ) -> Result<ShellRun>;

    /// Start `script` with `args` and keep it running with piped stdin and
    /// stdout. Its stderr is discarded. The caller bounds what it reads.
    async fn spawn(
        &self,
        sandbox: &SandboxHandle,
        script: &str,
        args: &[&str],
    ) -> Result<ShellProcess>;

    /// Freeze the sandbox, keeping its processes and files.
    async fn suspend(&self, sandbox: &SandboxHandle) -> Result<()>;

    /// Stop the sandbox, keeping only its files.
    async fn archive(&self, sandbox: &SandboxHandle) -> Result<()>;

    /// Make a dormant sandbox runnable again. `from` is the state the
    /// registry recorded, which can be out of date: a host restart stops a
    /// suspended sandbox, and an interrupted operation can leave one
    /// running. Resume from the state the sandbox is actually in, and
    /// succeed if it already runs.
    async fn resume(&self, sandbox: &SandboxHandle, from: Dormancy) -> Result<()>;

    /// The dormant state the sandbox is actually in, as the provider reports
    /// it from outside the sandbox (Docker's `inspect`): `None` while it runs,
    /// and in a state no resume brings it back from.
    async fn dormancy(&self, sandbox: &SandboxHandle) -> Result<Option<Dormancy>>;

    /// Remove the sandbox and everything in it. A sandbox that does not
    /// exist counts as removed.
    async fn destroy(&self, sandbox: &SandboxHandle) -> Result<()>;
}
