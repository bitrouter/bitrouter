//! The persistent shell session behind the Claude `bash` dialect.
//!
//! One long-lived shell per sandbox reads commands on its stdin. Each command
//! is written to a script file and sourced, so its working directory and
//! environment persist. Its streams go to files, like a one-shot command, and
//! the shell reports completion with a marker line on its stdout. The shell
//! is its own process group (drivers start it as a session leader), so a
//! timeout or restart kills it together with every job it started, except
//! processes that detached with `setsid`.

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio_util::task::TaskTracker;

use super::driver::{Result, SandboxDriver, SandboxHandle};
use super::exec::{ROOT, kill, write_file};

/// `$1` root, `$2` pid file, `$3` working directory.
const START: &str = r#"mkdir -p "$1/out" "$1/run" || exit 97
cd "$3" 2>/dev/null || cd /
echo "$$" >"$2"
exec 9>&1
if command -v bash >/dev/null 2>&1; then exec bash --noprofile --norc; fi
exec sh
"#;

/// How a session command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Ending {
    /// It finished and the shell is ready for the next command.
    Done,
    /// It ran `exit`; the shell recorded the status and is gone.
    Exited,
    /// The shell disappeared while the command ran.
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
        let process = driver
            .spawn(&handle, START, &[ROOT, &pid_file, cwd])
            .await?;
        Ok(Self {
            driver,
            handle,
            pid_file,
            stdin: process.stdin,
            stdout: BufReader::new(process.stdout),
            _owner: process.owner,
            killed: false,
            cleanups,
        })
    }

    /// Run `command`, writing its streams to the files of `name`.
    pub(super) async fn run(
        &mut self,
        name: &str,
        command: &str,
        timeout: Duration,
    ) -> Result<Ending> {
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
        // needs quoting inside the single-quoted trap. Markers go to fd 9,
        // the shell's own stdout: an `exit` runs the trap while the
        // command's redirections are still in place.
        let line = format!(
            "trap 'echo \"$?\" >\"{rc}\"; printf \"%s exit\\n\" {marker} >&9' EXIT; \
             . \"{script}\" </dev/null >\"{out}\" 2>\"{err}\"; echo \"$?\" >\"{rc}\"; \
             trap - EXIT; rm -f \"{script}\"; printf '%s done\\n' {marker} >&9\n"
        );
        let sent = async {
            self.stdin.write_all(line.as_bytes()).await?;
            self.stdin.flush().await
        }
        .await;
        if sent.is_err() {
            return Ok(Ending::NotStarted);
        }
        let (done, exited) = (format!("{marker} done"), format!("{marker} exit"));
        let waited = tokio::time::timeout(timeout, async {
            let mut reply = String::new();
            loop {
                reply.clear();
                if self.stdout.read_line(&mut reply).await? == 0 {
                    return Ok::<_, std::io::Error>(Ending::Lost);
                }
                match reply.trim_end() {
                    line if line == done => return Ok(Ending::Done),
                    line if line == exited => return Ok(Ending::Exited),
                    _ => {}
                }
            }
        })
        .await;
        match waited {
            Ok(ending) => Ok(ending.unwrap_or(Ending::Lost)),
            Err(_) => {
                self.kill().await?;
                Ok(Ending::TimedOut)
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
