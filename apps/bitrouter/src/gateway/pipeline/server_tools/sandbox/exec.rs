//! Command execution in a sandbox, built from shell scripts over a driver.
//!
//! Each command is written to a script file under [`ROOT`] through the
//! wrapper's stdin, so its length is not bound by the kernel's limit on one
//! argument, and runs in a fresh shell (`bash` when the image has it, else
//! `sh`) in its own process group, with stdin from `/dev/null` and its streams
//! written to files under [`ROOT`]. The group is killed when the command ends;
//! processes that detach with `setsid` survive. When the group outlives the
//! command, the kill waits 0.3 s, so a job the command just started can
//! finish detaching (without the wait none survived in testing). The gateway
//! enforces the timeout itself, because stopping the driver's client does not
//! stop the command inside the sandbox; for the same reason a command whose
//! caller stops waiting is killed in the background, and `Sandbox::settle`
//! waits for those kills. A sandbox runs a bounded number of one-shot
//! commands at once; the others wait for a slot. A command still waiting at
//! its call's deadline does not start, and one still running then is killed.
//! Every script's output is read up to a bound, [`REPLY_SLACK`] beyond the
//! bytes it fetches: past it the driver kills its client and the script
//! fails.
//!
//! A script that reads stdin, a command or a file's new contents, also gets
//! its length and acts only when that many bytes arrived. Stopping the
//! driver's client mid-transfer, as when a caller stops waiting, closes the
//! script's stdin early while the script runs on; it then exits with
//! [`TRUNCATED`] without running the command or touching the file.
//!
//! A container's record can say running while the container is suspended or
//! stopped, when a lifecycle operation timed out after the driver acted or
//! its record could not be updated. A script the driver reports the
//! container refused to start never started, so the container is resumed
//! from the state it is actually in and that script runs once more. Nothing
//! that may have run is repeated.

use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use tokio::time::Instant;
use tokio_util::task::TaskTracker;

use super::driver::{Result, SandboxDriver, SandboxError, SandboxHandle, ShellRun};
use super::output::{FetchPlan, Fetched, OutputSize, Stream, render};
use super::session::{Ending, Session};

/// Where the gateway keeps its files inside a sandbox.
pub const ROOT: &str = "/tmp/.bitrouter";

/// Longest a control script (kill, read, file access) may take.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
/// Bytes a script may write to a stream on top of what it fetches, for its
/// header and error messages. A script that fetches nothing, a command
/// wrapper included, may write this much; the driver fails a script that
/// writes more, so code in the sandbox cannot fill the gateway's memory.
const REPLY_SLACK: usize = 64 * 1024;
/// How long a killed command's wrapper gets to record its exit status.
const KILL_GRACE: Duration = Duration::from_secs(5);
/// Exit status of a script whose operation the sandbox refused.
const REFUSED: i32 = 97;
/// Exit status of a script that found no file at the path.
const MISSING: i32 = 96;
/// Exit status of the command wrapper when the image has no `setsid`.
const NO_SETSID: i32 = 95;
/// Exit status of a script whose stdin ended before the length it was given.
const TRUNCATED: i32 = 94;
/// Exit status the shell reports for a command killed by `SIGKILL`.
const KILLED: i32 = 128 + 9;
/// What a time in the future is clamped to, so adding it cannot overflow.
const FAR_FUTURE: Duration = Duration::from_secs(86_400 * 365 * 30);
/// How long resuming a container that refused a script may take.
const REVIVE_TIMEOUT: Duration = Duration::from_secs(60);

/// The stderr of a one-shot command that never started.
const NO_COMMAND_SLOT: &str =
    "[never started: the call ran out of time waiting for a command slot]";
/// The stderr of a session command that never started.
const NO_SESSION: &str = "[never started: the call ran out of time waiting for the bash session]";

/// `$1` root, `$2` name, `$3` working directory, `$4` the command's length in
/// bytes; the command on stdin. The command goes to a script file, so its
/// length is not bound by the kernel's limit on one argument, and runs only
/// when all of it arrived.
const START: &str = r#"r=$1 n=$2
mkdir -p "$r/out" "$r/run" || exit 97
command -v setsid >/dev/null 2>&1 || exit 95
rm -f "$r/run/$n.rc"
cat >"$r/run/$n.sh" || exit 97
z=$(($(wc -c <"$r/run/$n.sh")))
if [ "$z" -ne "$4" ]; then rm -f "$r/run/$n.sh"; echo "received $z of $4 bytes" >&2; exit 94; fi
setsid sh -c 'cd "$1" || exit; if command -v bash >/dev/null 2>&1; then exec bash "$2"; fi; exec sh "$2"' sh "$3" "$r/run/$n.sh" </dev/null >"$r/out/$n.stdout" 2>"$r/out/$n.stderr" &
p=$!
echo "$p" >"$r/run/$n.pid"
wait "$p"
s=$?
if kill -0 -"$p" 2>/dev/null; then sleep 0.3; kill -KILL -"$p" 2>/dev/null; fi
echo "$s" >"$r/run/$n.rc"
rm -f "$r/run/$n.pid" "$r/run/$n.sh"
exit 0
"#;

/// `$1` pid file. Kills the process group it names, waiting briefly for a
/// command that has not written it yet.
const KILL: &str = r#"i=0
while [ ! -s "$1" ] && [ "$i" -lt 50 ]; do sleep 0.1; i=$((i + 1)); done
[ -s "$1" ] && kill -KILL -"$(cat "$1")" 2>/dev/null
exit 0
"#;

/// `$1` root, `$2` name, `$3` whole-file limit, `$4` bytes per end, `$5`
/// longest file deleted after reading. Prints `STATUS STDOUT_LEN STDERR_LEN`,
/// then each stream's bytes per the fetch plan.
const READ: &str = r#"r=$1 n=$2 w=$3 e=$4 k=$5
s=$(cat "$r/run/$n.rc" 2>/dev/null) || s=-
o="$r/out/$n.stdout" x="$r/out/$n.stderr"
a=0; [ -f "$o" ] && a=$(($(wc -c <"$o")))
b=0; [ -f "$x" ] && b=$(($(wc -c <"$x")))
printf '%s %s %s\n' "${s:--}" "$a" "$b"
emit() {
  if [ "$2" -eq 0 ]; then :
  elif [ "$2" -le "$w" ]; then head -c "$2" "$1"
  else head -c "$e" "$1"; head -c "$2" "$1" | tail -c "$e"; fi
  [ "$2" -le "$k" ] && rm -f "$1"
  return 0
}
emit "$o" "$a"
emit "$x" "$b"
rm -f "$r/run/$n.rc"
exit 0
"#;

/// `$1` root, `$2` path, `$3` the contents' length in bytes; the contents on
/// stdin. They go to a file under the root first and are copied to the path,
/// creating its directory, only when all of them arrived. Copying keeps an
/// existing file's inode, mode, owner and links, and writes through a
/// symbolic link to where it points.
const WRITE_FILE: &str = r#"t="$1/run/write-$$"
mkdir -p "$1/run" || exit 97
cat >"$t" || { rm -f "$t"; exit 97; }
z=$(($(wc -c <"$t")))
if [ "$z" -ne "$3" ]; then rm -f "$t"; echo "received $z of $3 bytes" >&2; exit 94; fi
mkdir -p "$(dirname "$2")" 2>/dev/null
cat "$t" >"$2" || { rm -f "$t"; exit 97; }
rm -f "$t"
exit 0
"#;

/// `$1` path, `$2` limit. Prints the file's length, then its bytes when it
/// is within the limit.
const READ_FILE: &str = r#"[ -e "$1" ] || exit 96
[ -f "$1" ] || { echo "$1 is not a regular file" >&2; exit 97; }
[ -r "$1" ] || { echo "$1 is not readable" >&2; exit 97; }
z=$(($(wc -c <"$1")))
echo "$z"
[ "$z" -le "$2" ] && head -c "$z" "$1"
exit 0
"#;

/// `$1` path. Removes a file; a directory is refused.
const DELETE_FILE: &str = r#"[ -e "$1" ] || [ -L "$1" ] || exit 96
[ -d "$1" ] && { echo "$1 is a directory" >&2; exit 97; }
rm -f "$1" || exit 97
exit 0
"#;

/// `$1` and `$2` paths. Succeeds when both exist and are the same file.
const SAME_FILE: &str = r#"[ "$1" -ef "$2" ]
"#;

/// `$1` path. Prints `file`, `directory`, `other` or `missing`.
const PATH_KIND: &str = r#"if [ -d "$1" ]; then echo directory
elif [ -f "$1" ]; then echo file
elif [ -e "$1" ]; then echo other
else echo missing; fi
"#;

/// `$1` directory, `$2` limit. Lists it two levels deep without hidden
/// entries, as Anthropic's reference text editor does: prints the whole
/// listing's line and byte counts, then its first bytes up to the limit.
const LIST_DIRECTORY: &str = r#"c=$(find "$1" -maxdepth 2 -not -path '*/.*' 2>/dev/null | wc -lc)
echo $c
find "$1" -maxdepth 2 -not -path '*/.*' 2>/dev/null | sort | head -c "$2"
"#;

/// Largest file the edit tools read, in bytes.
pub const EDIT_FILE_LIMIT: u64 = 10 * 1024 * 1024;

/// What a path names inside a sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    /// A regular file.
    File,
    /// A directory.
    Directory,
    /// Something else, such as a device.
    Other,
    /// Nothing.
    Missing,
}

/// One command to run.
#[derive(Debug, Clone)]
pub struct ExecRequest<'a> {
    /// Names the command's output files: the upstream call id, with the
    /// command index when one call carries several commands.
    pub name: &'a str,
    /// The command line.
    pub command: &'a str,
    /// Working directory. For the persistent session it applies only when
    /// the session starts.
    pub cwd: &'a str,
    /// The command is killed after this long.
    pub timeout: Duration,
    /// The command does not start after this, and is killed at it if it
    /// still runs: its call's deadline.
    pub deadline: Instant,
    /// Characters kept of each stream.
    pub output_cap: usize,
}

/// How a command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecStatus {
    /// It exited with this status (`128 + n` for signal `n`).
    Exited(i32),
    /// It was killed when its timeout expired.
    TimedOut,
}

/// A finished command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecOutcome {
    /// How it ended.
    pub status: ExecStatus,
    /// Its rendered stdout (see [`render`]).
    pub stdout: String,
    /// Its rendered stderr.
    pub stderr: String,
}

/// A command that ran, and how much it wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Executed {
    /// How it ended and what the model sees of its output.
    pub outcome: ExecOutcome,
    /// The bytes it wrote to each stream, all kept in the sandbox, and
    /// whether the cap cut either.
    pub size: OutputSize,
}

impl Executed {
    /// A command that did not start before its deadline: a timeout with
    /// `note` on stderr, which wrote nothing in the sandbox.
    fn not_started(note: &str) -> Self {
        Self {
            outcome: ExecOutcome {
                status: ExecStatus::TimedOut,
                stdout: String::new(),
                stderr: note.to_owned(),
            },
            size: OutputSize::default(),
        }
    }
}

/// A directory listing, whole or cut short.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    /// The listing's first bytes: all of it, or as much as was fetched,
    /// which can end inside an entry.
    pub text: String,
    /// Entries in the whole listing.
    pub entries: u64,
    /// Bytes in the whole listing.
    pub bytes: u64,
}

/// A file read from a sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileRead {
    /// The file's bytes.
    Contents(Vec<u8>),
    /// No file exists at the path.
    Missing,
    /// The file is longer than the limit.
    TooLarge {
        /// Its length in bytes.
        size: u64,
    },
}

/// One sandbox and its persistent shell session.
pub struct Sandbox {
    driver: Arc<dyn SandboxDriver>,
    handle: SandboxHandle,
    session: tokio::sync::Mutex<Option<Session>>,
    /// A slot for each one-shot command that may run at once.
    commands: Semaphore,
    /// Kills of the commands and shells whose callers stopped waiting.
    cleanups: TaskTracker,
}

impl Sandbox {
    /// Operate the sandbox `handle` through `driver`, running at most
    /// `max_commands` one-shot commands at once.
    pub fn new(driver: Arc<dyn SandboxDriver>, handle: SandboxHandle, max_commands: usize) -> Self {
        Self {
            driver,
            handle,
            session: tokio::sync::Mutex::new(None),
            commands: Semaphore::new(max_commands.clamp(1, Semaphore::MAX_PERMITS)),
            cleanups: TaskTracker::new(),
        }
    }

    /// Run `request` in a fresh shell in its own process group. It waits for
    /// a command slot first, and its timeout starts once it has one. Without
    /// a slot by the request's deadline it does not start, and reports a
    /// timeout with [`NO_COMMAND_SLOT`] on stderr; still running at the
    /// deadline, it is killed as on its timeout.
    pub async fn exec(&self, request: &ExecRequest<'_>) -> Result<Executed> {
        let _slot = match tokio::time::timeout_at(request.deadline, self.commands.acquire()).await {
            Ok(slot) => slot.map_err(|_| {
                SandboxError::Unavailable("the sandbox runs no more commands".into())
            })?,
            Err(_) => return Ok(Executed::not_started(NO_COMMAND_SLOT)),
        };
        // A slot freed right at the deadline starts nothing either.
        let started = Instant::now();
        if started >= request.deadline {
            return Ok(Executed::not_started(NO_COMMAND_SLOT));
        }
        let stop = later(started, request.timeout).min(request.deadline);
        let name = file_stem(request.name);
        let pid_file = format!("{ROOT}/run/{name}.pid");
        let mut abandoned = KillOnDrop::new(&self.driver, &self.handle, &pid_file, &self.cleanups);
        let length = request.command.len().to_string();
        let args = [ROOT, name.as_str(), request.cwd, length.as_str()];
        let run = run_script(
            self.driver.as_ref(),
            &self.handle,
            START,
            &args,
            Some(request.command.as_bytes()),
            REPLY_SLACK,
            Bound::Command(stop),
        );
        tokio::pin!(run);
        let deadline_passed = tokio::select! {
            finished = &mut run => {
                // When the driver fails, as on output past its limit, the
                // command may still run: `abandoned` stays armed to kill it.
                let finished = finished?;
                abandoned.disarm();
                check_start(finished)?;
                false
            }
            () = tokio::time::sleep_until(stop) => {
                kill(self.driver.as_ref(), &self.handle, &pid_file).await?;
                abandoned.disarm();
                if let Ok(finished) = tokio::time::timeout(KILL_GRACE, &mut run).await {
                    check_start(finished?)?;
                }
                true
            }
        };
        let read = read_outputs(
            self.driver.as_ref(),
            &self.handle,
            &name,
            request.output_cap,
        )
        .await?;
        let status = match read.status {
            Some(status) if !(deadline_passed && status == KILLED) => ExecStatus::Exited(status),
            _ if deadline_passed => ExecStatus::TimedOut,
            _ => {
                return Err(SandboxError::Protocol(
                    "the command reported no exit status".into(),
                ));
            }
        };
        Ok(read.executed(status))
    }

    /// Run `request` in the sandbox's persistent shell, which keeps its
    /// working directory, environment and background jobs between commands.
    /// Commands in the session run one at a time. A timeout kills the session
    /// with its jobs; the next command starts a new one in `request.cwd`. So
    /// does a command that ends the shell, as with `exit` or `exec`; it
    /// reports the shell's exit status. A command still waiting for the
    /// session at the request's deadline does not start, and reports a
    /// timeout with [`NO_SESSION`] on stderr; one still running then is
    /// killed as on its timeout.
    ///
    /// A caller that stops waiting drops the session it took, which kills
    /// the shell with its jobs (see [`Session`]): a command cut short never
    /// reaches a shell that lives on.
    pub async fn session_exec(&self, request: &ExecRequest<'_>) -> Result<Executed> {
        let Ok(mut slot) = tokio::time::timeout_at(request.deadline, self.session.lock()).await
        else {
            return Ok(Executed::not_started(NO_SESSION));
        };
        if Instant::now() >= request.deadline {
            return Ok(Executed::not_started(NO_SESSION));
        }
        let name = file_stem(request.name);
        let mut session = match slot.take() {
            Some(session) => session,
            None => self.start_session(request.cwd).await?,
        };
        let (timeout, deadline) = (request.timeout, request.deadline);
        let mut ending = session
            .run(&name, request.command, timeout, deadline)
            .await?;
        if ending == Ending::NotStarted {
            // The shell was gone before the command reached it, so running
            // the command in a new shell does not repeat a side effect.
            session = self.start_session(request.cwd).await?;
            ending = session
                .run(&name, request.command, timeout, deadline)
                .await?;
        }
        let read = read_outputs(
            self.driver.as_ref(),
            &self.handle,
            &name,
            request.output_cap,
        )
        .await?;
        // A command that ended the shell ran: it reports the shell's status.
        let status = match (ending, read.status) {
            (Ending::TimedOut, _) => ExecStatus::TimedOut,
            (_, Some(status)) | (Ending::Ended(status), None) => ExecStatus::Exited(status),
            (_, None) => {
                return Err(SandboxError::Unavailable(
                    "the persistent shell ended without an exit status".into(),
                ));
            }
        };
        if ending == Ending::Done {
            *slot = Some(session);
        }
        Ok(read.executed(status))
    }

    /// Kill the persistent shell and its jobs. The next session command
    /// starts a new shell.
    pub async fn restart_session(&self) -> Result<()> {
        let mut slot = self.session.lock().await;
        match slot.take() {
            Some(mut session) => session.kill().await,
            None => Ok(()),
        }
    }

    /// Wait until every command and shell abandoned so far, for example
    /// when its client disconnected, has been killed.
    pub(super) async fn settle(&self) {
        self.cleanups.close();
        self.cleanups.wait().await;
        self.cleanups.reopen();
    }

    /// Read the file at `path` if it is at most `limit` bytes long.
    pub async fn read_file(&self, path: &str, limit: u64) -> Result<FileRead> {
        let limit_arg = limit.to_string();
        let run = run_control(
            self.driver.as_ref(),
            &self.handle,
            READ_FILE,
            &[path, &limit_arg],
            None,
            reply_limit(limit),
        )
        .await?;
        match run.status {
            Some(0) => {}
            Some(MISSING) => return Ok(FileRead::Missing),
            Some(REFUSED) => return Err(SandboxError::Refused(stderr_text(&run))),
            _ => return Err(SandboxError::Unavailable(stderr_text(&run))),
        }
        let (size, rest) = split_header(&run.stdout)?;
        let size: u64 = parse_field(size, "file length")?;
        if size > limit {
            return Ok(FileRead::TooLarge { size });
        }
        if rest.len() as u64 != size {
            return Err(SandboxError::Protocol(format!(
                "expected {size} file bytes, read {}",
                rest.len()
            )));
        }
        Ok(FileRead::Contents(rest.to_vec()))
    }

    /// Remove the file at `path`. `Ok(false)` when nothing exists there.
    pub async fn delete_file(&self, path: &str) -> Result<bool> {
        let run = run_control(
            self.driver.as_ref(),
            &self.handle,
            DELETE_FILE,
            &[path],
            None,
            REPLY_SLACK,
        )
        .await?;
        match run.status {
            Some(0) => Ok(true),
            Some(MISSING) => Ok(false),
            Some(REFUSED) => Err(SandboxError::Refused(stderr_text(&run))),
            _ => Err(SandboxError::Unavailable(stderr_text(&run))),
        }
    }

    /// Whether `path` and `other` both exist and are the same file, as when
    /// one is a link to the other. A shell whose `test` cannot compare them
    /// (no `-ef`) is refused rather than read as "not the same", because a
    /// patch move removes its source when they differ.
    pub async fn same_file(&self, path: &str, other: &str) -> Result<bool> {
        let run = run_control(
            self.driver.as_ref(),
            &self.handle,
            SAME_FILE,
            &[path, other],
            None,
            REPLY_SLACK,
        )
        .await?;
        match run.status {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(SandboxError::Refused(format!(
                "the sandbox shell cannot tell whether two paths are the same file \
                 (`test -ef`): {}",
                stderr_text(&run)
            ))),
        }
    }

    /// What `path` names.
    pub async fn path_kind(&self, path: &str) -> Result<PathKind> {
        let run = run_control(
            self.driver.as_ref(),
            &self.handle,
            PATH_KIND,
            &[path],
            None,
            REPLY_SLACK,
        )
        .await?;
        if run.status != Some(0) {
            return Err(SandboxError::Unavailable(stderr_text(&run)));
        }
        match String::from_utf8_lossy(&run.stdout).trim() {
            "file" => Ok(PathKind::File),
            "directory" => Ok(PathKind::Directory),
            "other" => Ok(PathKind::Other),
            "missing" => Ok(PathKind::Missing),
            other => Err(SandboxError::Protocol(format!(
                "unexpected path kind {other:?}"
            ))),
        }
    }

    /// The entries of the directory `path`, two levels deep, without hidden
    /// ones, one per line. At most the bytes that `cap` characters can take
    /// are fetched, as for command output.
    pub async fn list_directory(&self, path: &str, cap: usize) -> Result<Listing> {
        let fetch = FetchPlan::for_cap(cap).whole();
        let run = run_control(
            self.driver.as_ref(),
            &self.handle,
            LIST_DIRECTORY,
            &[path, &fetch.to_string()],
            None,
            reply_limit(fetch),
        )
        .await?;
        if run.status != Some(0) {
            return Err(SandboxError::Unavailable(stderr_text(&run)));
        }
        let (header, fetched) = split_header(&run.stdout)?;
        let mut fields = header.split_whitespace();
        let (Some(entries), Some(bytes), None) = (fields.next(), fields.next(), fields.next())
        else {
            return Err(SandboxError::Protocol(format!(
                "malformed listing header {header:?}"
            )));
        };
        Ok(Listing {
            text: String::from_utf8_lossy(fetched).into_owned(),
            entries: parse_field(entries, "entry count")?,
            bytes: parse_field(bytes, "listing length")?,
        })
    }

    /// Write `contents` to `path`, creating its directory.
    pub async fn write_file(&self, path: &str, contents: Vec<u8>) -> Result<()> {
        write_file(self.driver.as_ref(), &self.handle, path, &contents).await
    }

    async fn start_session(&self, cwd: &str) -> Result<Session> {
        Session::start(
            self.driver.clone(),
            self.handle.clone(),
            cwd,
            self.cleanups.clone(),
        )
        .await
    }
}

#[cfg(test)]
impl Sandbox {
    /// The driver's identity for this sandbox.
    pub fn handle(&self) -> &SandboxHandle {
        &self.handle
    }
}

/// Write `contents` to `path` inside `sandbox`. The file changes only once
/// all of `contents` reached the sandbox.
pub(super) async fn write_file(
    driver: &dyn SandboxDriver,
    sandbox: &SandboxHandle,
    path: &str,
    contents: &[u8],
) -> Result<()> {
    let length = contents.len().to_string();
    let run = run_control(
        driver,
        sandbox,
        WRITE_FILE,
        &[ROOT, path, &length],
        Some(contents),
        REPLY_SLACK,
    )
    .await?;
    match run.status {
        Some(0) => Ok(()),
        Some(REFUSED) => Err(SandboxError::Refused(stderr_text(&run))),
        Some(TRUNCATED) => Err(truncated(&run)),
        _ => Err(SandboxError::Unavailable(stderr_text(&run))),
    }
}

/// `start` plus `duration`, clamped to [`FAR_FUTURE`] so it cannot overflow.
pub(super) fn later(start: Instant, duration: Duration) -> Instant {
    start + duration.min(FAR_FUTURE)
}

/// Kill the process group named by `pid_file` inside `sandbox`.
pub(super) async fn kill(
    driver: &dyn SandboxDriver,
    sandbox: &SandboxHandle,
    pid_file: &str,
) -> Result<()> {
    let run = run_control(driver, sandbox, KILL, &[pid_file], None, REPLY_SLACK).await?;
    match run.status {
        Some(0) => Ok(()),
        _ => Err(SandboxError::Unavailable(stderr_text(&run))),
    }
}

/// The recorded exit status and rendered streams of the command `name`.
#[derive(Debug)]
pub(super) struct Outputs {
    pub(super) status: Option<i32>,
    pub(super) stdout: String,
    pub(super) stderr: String,
    pub(super) size: OutputSize,
}

impl Outputs {
    /// The command that ended with `status` and wrote these outputs.
    fn executed(self, status: ExecStatus) -> Executed {
        Executed {
            outcome: ExecOutcome {
                status,
                stdout: self.stdout,
                stderr: self.stderr,
            },
            size: self.size,
        }
    }
}

/// Fetch and render the outputs of the command `name`, then remove its
/// status file and any stream file too short to have been truncated.
pub(super) async fn read_outputs(
    driver: &dyn SandboxDriver,
    sandbox: &SandboxHandle,
    name: &str,
    cap: usize,
) -> Result<Outputs> {
    let plan = FetchPlan::for_cap(cap);
    let (whole, end, keep) = (
        plan.whole().to_string(),
        plan.end.to_string(),
        cap.to_string(),
    );
    let run = run_control(
        driver,
        sandbox,
        READ,
        &[ROOT, name, &whole, &end, &keep],
        None,
        reply_limit(plan.whole().saturating_mul(2)),
    )
    .await?;
    if run.status != Some(0) {
        return Err(SandboxError::Unavailable(stderr_text(&run)));
    }
    let frame = parse_outputs(&run.stdout, plan)?;
    let path = |stream: Stream| format!("{ROOT}/out/{name}.{}", stream.name());
    let stdout = render(&frame.stdout.1, frame.stdout.0, cap, &path(Stream::Stdout));
    let stderr = render(&frame.stderr.1, frame.stderr.0, cap, &path(Stream::Stderr));
    Ok(Outputs {
        status: frame.status,
        size: OutputSize {
            stdout_bytes: frame.stdout.0,
            stderr_bytes: frame.stderr.0,
            truncated: stdout.truncated || stderr.truncated,
        },
        stdout: stdout.text,
        stderr: stderr.text,
    })
}

/// The parsed reply of the [`READ`] script: the exit status, then each
/// stream's length and fetched bytes.
#[derive(Debug, PartialEq, Eq)]
struct OutputFrame {
    status: Option<i32>,
    stdout: (u64, Fetched),
    stderr: (u64, Fetched),
}

fn parse_outputs(reply: &[u8], plan: FetchPlan) -> Result<OutputFrame> {
    let (header, mut rest) = split_header(reply)?;
    let mut fields = header.split(' ');
    let (Some(status), Some(stdout_len), Some(stderr_len), None) =
        (fields.next(), fields.next(), fields.next(), fields.next())
    else {
        return Err(SandboxError::Protocol(format!(
            "malformed output header {header:?}"
        )));
    };
    let status = match status {
        "-" => None,
        status => Some(parse_field(status, "exit status")?),
    };
    let stdout_len: u64 = parse_field(stdout_len, "stdout length")?;
    let stderr_len: u64 = parse_field(stderr_len, "stderr length")?;
    let stdout = take_fetched(&mut rest, stdout_len, plan)?;
    let stderr = take_fetched(&mut rest, stderr_len, plan)?;
    if !rest.is_empty() {
        return Err(SandboxError::Protocol(format!(
            "{} unexpected output bytes",
            rest.len()
        )));
    }
    Ok(OutputFrame {
        status,
        stdout: (stdout_len, stdout),
        stderr: (stderr_len, stderr),
    })
}

/// Take one stream's fetched bytes off the front of `rest`.
fn take_fetched(rest: &mut &[u8], len: u64, plan: FetchPlan) -> Result<Fetched> {
    let whole = len <= plan.whole();
    let expected = if whole { len } else { plan.end * 2 };
    let expected = usize::try_from(expected)
        .map_err(|_| SandboxError::Protocol(format!("stream length {len} is too large")))?;
    if rest.len() < expected {
        return Err(SandboxError::Protocol(format!(
            "expected {expected} stream bytes, read {}",
            rest.len()
        )));
    }
    let (bytes, remaining) = rest.split_at(expected);
    *rest = remaining;
    Ok(if whole {
        Fetched::Whole(bytes.to_vec())
    } else {
        let (head, tail) = bytes.split_at(expected / 2);
        Fetched::Ends {
            head: head.to_vec(),
            tail: tail.to_vec(),
        }
    })
}

/// Split a reply at its first newline into the header line and the rest.
fn split_header(reply: &[u8]) -> Result<(&str, &[u8])> {
    let newline = reply
        .iter()
        .position(|&byte| byte == b'\n')
        .ok_or_else(|| SandboxError::Protocol("reply has no header line".into()))?;
    let header = std::str::from_utf8(&reply[..newline])
        .map_err(|_| SandboxError::Protocol("reply header is not UTF-8".into()))?;
    Ok((header, &reply[newline + 1..]))
}

fn parse_field<T: std::str::FromStr>(field: &str, what: &str) -> Result<T> {
    field
        .trim()
        .parse()
        .map_err(|_| SandboxError::Protocol(format!("malformed {what} {field:?}")))
}

/// The wrapper exits 0 once it recorded the command's status; anything else
/// is a failure to run it at all.
fn check_start(run: ShellRun) -> Result<()> {
    match run.status {
        Some(0) => Ok(()),
        Some(NO_SETSID) => Err(SandboxError::Unavailable(
            "the sandbox image has no setsid".into(),
        )),
        Some(TRUNCATED) => Err(truncated(&run)),
        _ => Err(SandboxError::Unavailable(stderr_text(&run))),
    }
}

/// The failure of a script whose stdin arrived cut short, which did nothing.
fn truncated(run: &ShellRun) -> SandboxError {
    SandboxError::Unavailable(format!(
        "the input reached the sandbox cut short: {}",
        stderr_text(run)
    ))
}

/// Run a short control script, bounded by [`CONTROL_TIMEOUT`], reading at
/// most `limit` bytes of each of its streams.
async fn run_control(
    driver: &dyn SandboxDriver,
    sandbox: &SandboxHandle,
    script: &str,
    args: &[&str],
    stdin: Option<&[u8]>,
    limit: usize,
) -> Result<ShellRun> {
    run_script(driver, sandbox, script, args, stdin, limit, Bound::Control).await
}

/// How long a script may run.
#[derive(Debug, Clone, Copy)]
enum Bound {
    /// A control script: each attempt for at most [`CONTROL_TIMEOUT`].
    Control,
    /// A command's wrapper, which its caller stops at the command's stop
    /// time: no attempt starts after it.
    Command(Instant),
}

/// Run `script` with `args` and `stdin` within `bound`. When the driver
/// reports that the container refused to start the script because it is
/// suspended or stopped, the script never started: resume the container
/// from the state it is actually in and run the script once more.
async fn run_script(
    driver: &dyn SandboxDriver,
    sandbox: &SandboxHandle,
    script: &str,
    args: &[&str],
    stdin: Option<&[u8]>,
    limit: usize,
    bound: Bound,
) -> Result<ShellRun> {
    let attempt = || async {
        let run = driver.run(sandbox, script, args, stdin.map(<[u8]>::to_vec), limit);
        match bound {
            Bound::Control => tokio::time::timeout(CONTROL_TIMEOUT, run)
                .await
                .map_err(|_| {
                    SandboxError::Unavailable("sandbox control script timed out".into())
                })?,
            Bound::Command(_) => run.await,
        }
    };
    match attempt().await {
        Err(SandboxError::NotRunning { state, message }) => {
            tracing::warn!(
                %message,
                "resuming a sandbox container that refused to start a script"
            );
            tokio::time::timeout(REVIVE_TIMEOUT, driver.resume(sandbox, state))
                .await
                .map_err(|_| {
                    SandboxError::Unavailable(format!(
                        "the sandbox driver did not resume the container within {} s",
                        REVIVE_TIMEOUT.as_secs()
                    ))
                })??;
            if let Bound::Command(stop) = bound
                && Instant::now() >= stop
            {
                return Err(SandboxError::Unavailable(
                    "the container was resumed after the command's stop time; the command \
                     did not start"
                        .into(),
                ));
            }
            attempt().await
        }
        other => other,
    }
}

/// The output limit of a script that fetches up to `fetched` bytes.
fn reply_limit(fetched: u64) -> usize {
    usize::try_from(fetched).map_or(usize::MAX, |fetched| fetched.saturating_add(REPLY_SLACK))
}

fn stderr_text(run: &ShellRun) -> String {
    let text = String::from_utf8_lossy(&run.stderr).trim().to_owned();
    match (text.is_empty(), run.status) {
        (false, _) => text,
        (true, Some(status)) => format!("exited with status {status}"),
        (true, None) => "killed by a signal".into(),
    }
}

/// A file-name-safe form of `name`: kept when it is short and uses only
/// ASCII letters, digits, `_` and `-`, otherwise hashed.
pub(super) fn file_stem(name: &str) -> String {
    let safe = !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    if safe {
        name.to_owned()
    } else {
        hex::encode(&Sha256::digest(name.as_bytes())[..16])
    }
}

/// Kills a started command's process group if its caller stops waiting,
/// for example when the client disconnects. The kill runs in the
/// background, tracked in `cleanups` so the container is not suspended
/// before it finishes (see [`Sandbox::settle`]).
struct KillOnDrop {
    target: Option<(Arc<dyn SandboxDriver>, SandboxHandle, String)>,
    cleanups: TaskTracker,
}

impl KillOnDrop {
    fn new(
        driver: &Arc<dyn SandboxDriver>,
        sandbox: &SandboxHandle,
        pid_file: &str,
        cleanups: &TaskTracker,
    ) -> Self {
        Self {
            target: Some((driver.clone(), sandbox.clone(), pid_file.to_owned())),
            cleanups: cleanups.clone(),
        }
    }

    fn disarm(&mut self) {
        self.target = None;
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some((driver, sandbox, pid_file)) = self.target.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            self.cleanups.spawn_on(
                async move {
                    if let Err(error) = kill(driver.as_ref(), &sandbox, &pid_file).await {
                        tracing::warn!(%error, "failed to kill an abandoned sandbox command");
                    }
                },
                &runtime,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::fake::{Commands, FakeDriver};
    use super::*;

    #[tokio::test]
    async fn a_shell_flooding_its_protocol_stream_fails_the_command() {
        let sandbox = Sandbox::new(
            Arc::new(FakeDriver::with_commands(Commands::Flooding)),
            SandboxHandle::new("flooded"),
            1,
        );
        let outcome = sandbox
            .session_exec(&ExecRequest {
                name: "call_1",
                command: "cat /dev/zero >&9",
                cwd: "/",
                timeout: Duration::from_secs(60),
                deadline: later(Instant::now(), Duration::from_secs(120)),
                output_cap: 100,
            })
            .await;
        assert!(
            matches!(&outcome, Err(SandboxError::Protocol(message)) if message.contains("persistent shell")),
            "{outcome:?}"
        );
    }

    #[test]
    fn safe_names_are_kept_and_others_hashed() {
        assert_eq!(file_stem("call_Ab-9"), "call_Ab-9");
        let hashed = file_stem("call/../x");
        assert_eq!(hashed.len(), 32);
        assert!(hashed.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(file_stem(""), file_stem(""));
        assert_ne!(file_stem(""), "");
        assert_eq!(file_stem(&"a".repeat(129)).len(), 32);
    }

    #[test]
    fn output_frames_parse_whole_and_end_fetches() -> Result<()> {
        let plan = FetchPlan { end: 2 };
        let mut reply = b"3 4 9\n".to_vec();
        reply.extend_from_slice(b"abcd");
        reply.extend_from_slice(b"12yz");
        let frame = parse_outputs(&reply, plan)?;
        assert_eq!(
            frame,
            OutputFrame {
                status: Some(3),
                stdout: (4, Fetched::Whole(b"abcd".to_vec())),
                stderr: (
                    9,
                    Fetched::Ends {
                        head: b"12".to_vec(),
                        tail: b"yz".to_vec()
                    }
                ),
            }
        );
        Ok(())
    }

    #[test]
    fn output_frames_without_a_status_or_with_short_bytes_are_detected() -> Result<()> {
        let plan = FetchPlan { end: 2 };
        let frame = parse_outputs(b"- 0 0\n", plan)?;
        assert_eq!(frame.status, None);
        assert_eq!(frame.stdout, (0, Fetched::Whole(Vec::new())));
        assert!(matches!(
            parse_outputs(b"0 3 0\nab", plan),
            Err(SandboxError::Protocol(_))
        ));
        assert!(matches!(
            parse_outputs(b"0 1 0\nab", plan),
            Err(SandboxError::Protocol(_))
        ));
        assert!(matches!(
            parse_outputs(b"0 1\n", plan),
            Err(SandboxError::Protocol(_))
        ));
        Ok(())
    }

    /// A sandbox whose every script exits with one status, as a shell
    /// whose `test` lacks `-ef` exits 2.
    struct Exits(i32);

    #[async_trait::async_trait]
    impl SandboxDriver for Exits {
        async fn create(&self, _: &SandboxHandle) -> Result<()> {
            Ok(())
        }

        async fn run(
            &self,
            _: &SandboxHandle,
            _: &str,
            _: &[&str],
            _: Option<Vec<u8>>,
            _: usize,
        ) -> Result<ShellRun> {
            Ok(ShellRun {
                status: Some(self.0),
                stdout: Vec::new(),
                stderr: b"sh: -ef: unknown operand".to_vec(),
            })
        }

        async fn spawn(
            &self,
            _: &SandboxHandle,
            _: &str,
            _: &[&str],
        ) -> Result<super::super::driver::ShellProcess> {
            Err(SandboxError::Unavailable("no shell".into()))
        }

        async fn suspend(&self, _: &SandboxHandle) -> Result<()> {
            Ok(())
        }

        async fn archive(&self, _: &SandboxHandle) -> Result<()> {
            Ok(())
        }

        async fn resume(&self, _: &SandboxHandle, _: super::super::driver::Dormancy) -> Result<()> {
            Ok(())
        }

        async fn destroy(&self, _: &SandboxHandle) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_shell_that_cannot_compare_files_is_refused_not_read_as_different() {
        let answer = |status| async move {
            Sandbox::new(Arc::new(Exits(status)), SandboxHandle::new("exits"), 1)
                .same_file("/mnt/data/a.txt", "/mnt/data/sub/../a.txt")
                .await
        };
        assert!(matches!(answer(0).await, Ok(true)));
        assert!(matches!(answer(1).await, Ok(false)));
        let unknown = answer(2).await;
        assert!(
            matches!(&unknown, Err(SandboxError::Refused(message)) if message.contains("-ef")),
            "{unknown:?}"
        );
    }
}
