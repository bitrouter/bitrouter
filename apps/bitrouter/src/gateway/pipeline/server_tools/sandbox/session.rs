//! The persistent shell session behind the Claude `bash` dialect.
//!
//! One long-lived shell per sandbox reads commands on its stdin. Each command
//! is written to a script file and sourced, so its working directory and
//! environment persist. Its streams go to files, like a one-shot command, and
//! the shell reports completion with a marker line on its stdout. A small
//! wrapper runs the shell and, when the shell ends, as on `exit`, `exec` or a
//! failure under `set -e`, prints its exit status on the same stdout. The
//! wrapper is its own process group (drivers start it as a session leader),
//! so a timeout or restart kills it with the shell and every job the shell
//! started, except processes that detached with `setsid`. The gateway reads
//! at most [`PROTOCOL_LIMIT`] bytes of that stdout per command.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::time::Instant;
use tokio_util::task::TaskTracker;

use super::driver::{Result, SandboxDriver, SandboxError, SandboxHandle};
use super::exec::{ROOT, kill, later, write_file};

/// `$1` root, `$2` pid file, `$3` working directory, `$4` the marker that
/// prefixes the shell's exit status when it ends.
const START: &str = r#"mkdir -p "$1/out" "$1/run" || exit 97
cd "$3" 2>/dev/null || cd /
echo "$$" >"$2"
exec 9>&1
if command -v bash >/dev/null 2>&1; then bash --noprofile --norc; else sh; fi
printf '%s %s\n' "$4" "$?"
"#;

/// Most bytes the gateway reads from the shell's stdout while one command
/// runs. The shell writes one marker line of under 64 bytes per command; a
/// command that writes there itself, past this limit, fails, and its shell
/// is killed.
const PROTOCOL_LIMIT: usize = 64 * 1024;

/// How a session command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ending {
    /// It finished and the shell is ready for the next command.
    Done,
    /// The shell ended with this exit status while the command ran, as on
    /// `exit`, `exec` or a failure under `set -e`.
    Ended(i32),
    /// The shell disappeared while the command ran, without a status.
    Lost,
    /// The timeout expired. The shell and its jobs were killed.
    TimedOut,
    /// The shell was gone before the command reached it.
    NotStarted,
}

/// A running persistent shell.
pub(super) struct Session {
    driver: Arc<dyn SandboxDriver>,
    handle: SandboxHandle,
    pid_file: String,
    /// Prefixes the line with the shell's exit status when it ends.
    ended: String,
    stdin: Pin<Box<dyn AsyncWrite + Send>>,
    stdout: BufReader<Pin<Box<dyn AsyncRead + Send>>>,
    _owner: Box<dyn Send>,
    killed: bool,
    /// Where a kill runs when the session is dropped unkilled.
    cleanups: TaskTracker,
}

impl Session {
    /// Start a shell in `cwd`, or in `/` when `cwd` does not exist. Dropping
    /// the session unkilled, as when its caller stops waiting, kills the
    /// shell in the background, tracked in `cleanups`.
    pub(super) async fn start(
        driver: Arc<dyn SandboxDriver>,
        handle: SandboxHandle,
        cwd: &str,
        cleanups: TaskTracker,
    ) -> Result<Self> {
        let pid_file = format!("{ROOT}/run/session-{}.pid", nonce());
        let ended = format!("__bitrouter_{}_ended", nonce());
        let process = driver
            .spawn(&handle, START, &[ROOT, &pid_file, cwd, &ended])
            .await?;
        Ok(Self {
            driver,
            handle,
            pid_file,
            ended,
            stdin: process.stdin,
            stdout: BufReader::new(process.stdout),
            _owner: process.owner,
            killed: false,
            cleanups,
        })
    }

    /// Run `command`, writing its streams to the files of `name`. It is
    /// killed with the shell after `timeout`, or at `deadline` if that comes
    /// first.
    pub(super) async fn run(
        &mut self,
        name: &str,
        command: &str,
        timeout: Duration,
        deadline: Instant,
    ) -> Result<Ending> {
        // The script file appears only once all of it reached the sandbox.
        let script = format!("{ROOT}/run/{name}.sh");
        write_file(
            self.driver.as_ref(),
            &self.handle,
            &script,
            command.as_bytes().to_vec(),
        )
        .await?;
        let marker = format!("__bitrouter_{}", nonce());
        let (rc, out, err) = (
            format!("{ROOT}/run/{name}.rc"),
            format!("{ROOT}/out/{name}.stdout"),
            format!("{ROOT}/out/{name}.stderr"),
        );
        // `name` is file-name safe and `marker` alphanumeric, so neither
        // needs quoting. The marker goes to fd 9, the wrapper's stdout. A
        // command that ends the shell skips the rest of the line, and the
        // wrapper reports the shell's status instead. The line is one brace
        // group, so a shell that reads only part of it, then the end of its
        // input, finds a syntax error and runs none of it.
        let line = format!(
            "{{ . \"{script}\" </dev/null >\"{out}\" 2>\"{err}\"; echo \"$?\" >\"{rc}\"; \
             rm -f \"{script}\"; printf '%s done\\n' {marker} >&9; }}\n"
        );
        let sent = async {
            self.stdin.write_all(line.as_bytes()).await?;
            self.stdin.flush().await
        }
        .await;
        if sent.is_err() {
            return Ok(Ending::NotStarted);
        }
        let done = format!("{marker} done");
        let stop = later(Instant::now(), timeout).min(deadline);
        match tokio::time::timeout_at(stop, self.ending(&done)).await {
            Ok(ending) => ending,
            Err(_) => {
                self.kill().await?;
                Ok(Ending::TimedOut)
            }
        }
    }

    /// Read the shell's stdout until it reports how the command ended: the
    /// `done` line, or the wrapper's line with the status of an ended shell.
    async fn ending(&mut self, done: &str) -> Result<Ending> {
        let mut budget = PROTOCOL_LIMIT;
        let mut line = Vec::new();
        loop {
            line.clear();
            let Ok(read) = (&mut self.stdout)
                .take(budget as u64)
                .read_until(b'\n', &mut line)
                .await
            else {
                return Ok(Ending::Lost);
            };
            budget = budget.saturating_sub(read);
            if !line.ends_with(b"\n") {
                if budget > 0 {
                    return Ok(Ending::Lost);
                }
                return Err(SandboxError::Protocol(format!(
                    "the persistent shell wrote more than {PROTOCOL_LIMIT} bytes to its stdout"
                )));
            }
            let text = String::from_utf8_lossy(&line);
            let text = text.trim_end();
            if text == done {
                return Ok(Ending::Done);
            }
            let status = text
                .strip_prefix(self.ended.as_str())
                .and_then(|status| status.trim_start().parse().ok());
            if let Some(status) = status {
                return Ok(Ending::Ended(status));
            }
        }
    }

    /// Kill the shell's process group. A kill cut short is retried when the
    /// session is dropped.
    pub(super) async fn kill(&mut self) -> Result<()> {
        let killed = kill(self.driver.as_ref(), &self.handle, &self.pid_file).await;
        self.killed = true;
        killed
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.killed {
            return;
        }
        let (driver, handle, pid_file) = (
            self.driver.clone(),
            self.handle.clone(),
            std::mem::take(&mut self.pid_file),
        );
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            self.cleanups.spawn_on(
                async move {
                    if let Err(error) = kill(driver.as_ref(), &handle, &pid_file).await {
                        tracing::warn!(%error, "failed to kill an abandoned sandbox shell");
                    }
                },
                &runtime,
            );
        }
    }
}

/// A random alphanumeric token.
fn nonce() -> String {
    hex::encode(rand::random::<[u8; 8]>())
}
