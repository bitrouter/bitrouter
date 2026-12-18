//! The audit trail of what the gateway runs in sandbox containers.
//!
//! See "Sandbox ownership" in `specs/behavior/gateway/hosted-sandbox-tools.md`.
//! An operation is one command of a `shell` call, a command or restart of
//! the persistent `bash` session, a text editor command or an `apply_patch`.
//! Each emits one `tracing` event, `sandbox operation`, in the request's span,
//! which the OpenTelemetry bridge exports as a span event. The event carries
//! the command, the patch or the editor command and path only when telemetry
//! content capture is `full`, cut to the content attribute limit, and never
//! the container's owner. With [`COMMAND_JSONL_ENV`] set, [`CommandRecorder`]
//! also appends one JSON line per operation with its full command. A thread
//! of its own writes the file, so no request waits for it, and a line that
//! cannot be written is logged and dropped without failing the call. Lines
//! past a bounded queue are dropped and counted the same way.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use serde::Serialize;

use super::driver::SandboxError;
use super::edit::{EditCommand, EditOutcome};
use super::exec::{ExecStatus, Executed};
use super::output::OutputSize;
use super::patch::PatchOutcome;
use crate::gateway::pipeline::server_tools::toolset::ToolExecution;
use bitrouter_ai::types::ToolResultOutput;

/// Names the file [`CommandRecorder`] appends to.
pub const COMMAND_JSONL_ENV: &str = "BITROUTER_SANDBOX_COMMAND_JSONL";

/// How long shutdown waits for the recorder to write the lines it holds.
const FLUSH_TIMEOUT: Duration = Duration::from_secs(5);
/// Lines that may wait for the recorder's thread. Each holds a whole
/// command, so the bound caps the memory a stalled file can take.
const QUEUE_CAPACITY: usize = 4096;
/// How often a flush retries a full queue.
const FLUSH_RETRY: Duration = Duration::from_millis(10);

/// Where the operations of sandbox calls are audited.
#[derive(Clone, Default)]
pub struct Audit {
    /// The longest content a span event carries, in bytes, when telemetry
    /// content capture is `full`; `None` keeps content out of span events.
    content_limit: Option<usize>,
    /// The JSONL recorder, when the operator enabled one.
    recorder: Option<Arc<CommandRecorder>>,
}

impl Audit {
    /// Span events carry content up to `content_limit` bytes when it is
    /// set, and `recorder`, when given, records every operation in full.
    pub fn new(content_limit: Option<usize>, recorder: Option<CommandRecorder>) -> Self {
        Self {
            content_limit,
            recorder: recorder.map(Arc::new),
        }
    }

    /// The audit context of the call `call_id` of request `request_id`, in
    /// the container `container_id` with the working directory `cwd`.
    pub(super) fn call<'a>(
        &'a self,
        request_id: &'a str,
        container_id: &'a str,
        call_id: &'a str,
        cwd: &'a str,
    ) -> CallAudit<'a> {
        CallAudit {
            audit: self,
            request_id,
            container_id,
            call_id,
            cwd,
        }
    }

    /// Wait until the recorder has written every operation so far.
    pub async fn flush(&self) {
        if let Some(recorder) = &self.recorder {
            recorder.flush().await;
        }
    }
}

/// The audit context of one sandbox call.
#[derive(Clone, Copy)]
pub(super) struct CallAudit<'a> {
    audit: &'a Audit,
    request_id: &'a str,
    container_id: &'a str,
    call_id: &'a str,
    cwd: &'a str,
}

impl<'a> CallAudit<'a> {
    /// Start auditing `operation`. Dropping the guard before it records how
    /// the operation ended records the operation as abandoned.
    pub(super) fn start(&self, operation: Operation<'a>) -> Running<'a> {
        Running {
            call: *self,
            operation,
            started_at: Utc::now(),
            started: Instant::now(),
            span: tracing::Span::current(),
            finished: false,
        }
    }
}

/// What an operation runs.
#[derive(Debug, Clone, Copy)]
pub(super) enum Operation<'a> {
    /// One command of a `shell` call.
    Shell {
        /// Its index in the call.
        index: usize,
        /// The command line.
        command: &'a str,
    },
    /// A command in the persistent `bash` session.
    Bash(&'a str),
    /// A restart of the persistent `bash` session.
    BashRestart,
    /// A text editor command.
    Editor(&'a EditCommand),
    /// A V4A patch.
    ApplyPatch(&'a str),
}

impl<'a> Operation<'a> {
    fn kind(self) -> &'static str {
        match self {
            Self::Shell { .. } => "shell",
            Self::Bash(_) => "bash",
            Self::BashRestart => "bash_restart",
            Self::Editor(_) => "text_editor",
            Self::ApplyPatch(_) => "apply_patch",
        }
    }

    fn index(self) -> Option<usize> {
        match self {
            Self::Shell { index, .. } => Some(index),
            _ => None,
        }
    }

    /// The command line of a `shell` or `bash` command.
    fn command(self) -> Option<&'a str> {
        match self {
            Self::Shell { command, .. } | Self::Bash(command) => Some(command),
            _ => None,
        }
    }

    fn patch(self) -> Option<&'a str> {
        match self {
            Self::ApplyPatch(patch) => Some(patch),
            _ => None,
        }
    }

    fn edit(self) -> Option<&'a EditCommand> {
        match self {
            Self::Editor(edit) => Some(edit),
            _ => None,
        }
    }
}

/// How an operation ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(super) enum Outcome {
    /// A command or patch exited with this status.
    Exit {
        /// The exit status.
        exit_code: i32,
    },
    /// A command was killed when its timeout expired.
    Timeout,
    /// An editor command or a restart finished.
    Done,
    /// An editor command failed with this hosted error code.
    Failed {
        /// The hosted error code.
        error_code: &'static str,
    },
    /// The sandbox failed.
    Error {
        /// The kind of failure.
        error_kind: &'static str,
        /// What failed, which can quote the sandbox.
        message: String,
    },
    /// The call stopped waiting before the operation finished, for example
    /// because its client disconnected. A running command is killed.
    Abandoned,
}

impl Outcome {
    fn name(&self) -> &'static str {
        match self {
            Self::Exit { .. } => "exit",
            Self::Timeout => "timeout",
            Self::Done => "done",
            Self::Failed { .. } => "failed",
            Self::Error { .. } => "error",
            Self::Abandoned => "abandoned",
        }
    }

    fn of_error(error: &SandboxError) -> Self {
        let error_kind = match error {
            SandboxError::Unavailable(_) | SandboxError::NotRunning { .. } => "unavailable",
            SandboxError::Refused(_) => "refused",
            SandboxError::Protocol(_) => "protocol",
            SandboxError::Io(_) => "io",
        };
        Self::Error {
            error_kind,
            message: error.to_string(),
        }
    }
}

/// An operation being audited. Dropped before it records its end, it
/// records the operation as abandoned.
pub(super) struct Running<'a> {
    call: CallAudit<'a>,
    operation: Operation<'a>,
    started_at: DateTime<Utc>,
    started: Instant,
    /// The span the operation started in, which its event belongs to even
    /// when the guard is dropped elsewhere.
    span: tracing::Span,
    finished: bool,
}

impl Running<'_> {
    /// Record how a command ended.
    pub(super) fn command(self, result: &Result<Executed, SandboxError>) {
        match result {
            Ok(executed) => {
                let outcome = match executed.outcome.status {
                    ExecStatus::Exited(exit_code) => Outcome::Exit { exit_code },
                    ExecStatus::TimedOut => Outcome::Timeout,
                };
                self.finish(&outcome, Some(executed.size));
            }
            Err(error) => self.error(error),
        }
    }

    /// Record how a patch ended.
    pub(super) fn patch(self, result: &Result<PatchOutcome, SandboxError>) {
        match result {
            Ok(patch) => self.finish(
                &Outcome::Exit {
                    exit_code: patch.exit_code,
                },
                Some(OutputSize {
                    stdout_bytes: patch.stdout.len() as u64,
                    stderr_bytes: patch.stderr.len() as u64,
                    truncated: false,
                }),
            ),
            Err(error) => self.error(error),
        }
    }

    /// Record how an editor command ended, with the size of the text the
    /// model reads: the editor's text, or the failure's message.
    pub(super) fn edit(self, outcome: &EditOutcome, execution: &ToolExecution) {
        let bytes = match &execution.output {
            ToolResultOutput::Text { value } | ToolResultOutput::ErrorText { value } => {
                value.len() as u64
            }
            _ => 0,
        };
        let (outcome, size) = match outcome {
            EditOutcome::Failed(error) => (
                Outcome::Failed {
                    error_code: error.code.as_str(),
                },
                OutputSize {
                    stderr_bytes: bytes,
                    ..OutputSize::default()
                },
            ),
            EditOutcome::View(view) => (
                Outcome::Done,
                OutputSize {
                    stdout_bytes: bytes,
                    truncated: view.truncated(),
                    ..OutputSize::default()
                },
            ),
            EditOutcome::Created { .. } | EditOutcome::Edited(_) => (
                Outcome::Done,
                OutputSize {
                    stdout_bytes: bytes,
                    ..OutputSize::default()
                },
            ),
        };
        self.finish(&outcome, Some(size));
    }

    /// Record how a restart ended.
    pub(super) fn restart(self, result: &Result<(), SandboxError>) {
        match result {
            Ok(()) => self.finish(&Outcome::Done, None),
            Err(error) => self.error(error),
        }
    }

    /// Record a sandbox failure that stopped the operation.
    pub(super) fn error(self, error: &SandboxError) {
        self.finish(&Outcome::of_error(error), None);
    }

    fn finish(mut self, outcome: &Outcome, size: Option<OutputSize>) {
        self.finished = true;
        self.emit(outcome, size);
    }

    fn emit(&self, outcome: &Outcome, size: Option<OutputSize>) {
        let duration_ms = u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX);
        self.span_event(outcome, size, duration_ms);
        if let Some(recorder) = &self.call.audit.recorder {
            recorder.record(&Record {
                started_at: self.started_at.to_rfc3339_opts(SecondsFormat::Millis, true),
                request_id: self.call.request_id,
                container_id: self.call.container_id,
                call_id: self.call.call_id,
                kind: self.operation.kind(),
                index: self.operation.index(),
                command: self.operation.command(),
                patch: self.operation.patch(),
                edit: self.operation.edit(),
                cwd: self.call.cwd,
                outcome,
                duration_ms,
                stdout_bytes: size.map(|size| size.stdout_bytes),
                stderr_bytes: size.map(|size| size.stderr_bytes),
                truncated: size.is_some_and(|size| size.truncated),
            });
        }
    }

    /// One `tracing` event in the operation's span. Content (the command,
    /// the patch, the editor command and path, a failure's message) is
    /// included only when content capture allows it.
    fn span_event(&self, outcome: &Outcome, size: Option<OutputSize>, duration_ms: u64) {
        let limit = self.call.audit.content_limit;
        let content = |text: &str| limit.map(|limit| prefix(text, limit).to_owned());
        let edit = self.operation.edit();
        let command = self.operation.command().and_then(content);
        let patch = self.operation.patch().and_then(content);
        let path = edit.and_then(|edit| content(edit.path()));
        let message = match outcome {
            Outcome::Error { message, .. } => content(message),
            _ => None,
        };
        let (exit_code, error_kind, error_code) = match outcome {
            Outcome::Exit { exit_code } => (Some(*exit_code), None, None),
            Outcome::Error { error_kind, .. } => (None, Some(*error_kind), None),
            Outcome::Failed { error_code } => (None, None, Some(*error_code)),
            _ => (None, None, None),
        };
        tracing::info!(
            parent: &self.span,
            request_id = self.call.request_id,
            container_id = self.call.container_id,
            call_id = self.call.call_id,
            kind = self.operation.kind(),
            index = self.operation.index().map(|index| index as u64),
            outcome = outcome.name(),
            exit_code,
            error_kind,
            error_code,
            duration_ms,
            stdout_bytes = size.map(|size| size.stdout_bytes),
            stderr_bytes = size.map(|size| size.stderr_bytes),
            truncated = size.is_some_and(|size| size.truncated),
            command = command.as_deref(),
            patch = patch.as_deref(),
            edit = limit.and(edit.map(EditCommand::name)),
            path = path.as_deref(),
            error = message.as_deref(),
            "sandbox operation"
        );
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.emit(&Outcome::Abandoned, None);
        }
    }
}

/// The longest prefix of `text` with at most `limit` bytes that ends on a
/// character boundary.
fn prefix(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// One line of the JSONL trail.
#[derive(Serialize)]
struct Record<'a> {
    /// When the call asked for the operation, in RFC 3339 with
    /// milliseconds. A `shell` command may then wait for a command slot.
    started_at: String,
    request_id: &'a str,
    container_id: &'a str,
    call_id: &'a str,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    patch: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    edit: Option<&'a EditCommand>,
    cwd: &'a str,
    outcome: &'a Outcome,
    duration_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    stdout_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stderr_bytes: Option<u64>,
    truncated: bool,
}

/// Appends one JSON line per sandbox operation to a file, with its full
/// command. A thread of its own writes the lines in order, so no request
/// waits for the file; a line it cannot write is logged and dropped. At most
/// 4096 lines wait for the thread: while the queue is full, as
/// when the file's disk stalls, further lines are dropped and counted, so a
/// stalled file cannot fill the gateway's memory with commands.
pub struct CommandRecorder {
    lines: mpsc::SyncSender<Message>,
    /// Lines dropped on a full queue that the thread has not reported yet.
    dropped: Arc<AtomicU64>,
    /// How long a flush waits for the lines already queued.
    flush_timeout: Duration,
}

enum Message {
    /// A JSON line, with its newline.
    Line(Vec<u8>),
    /// Answer once every earlier line is written.
    Flush(tokio::sync::oneshot::Sender<()>),
}

impl CommandRecorder {
    /// A recorder appending to `path`, which is created with its directory,
    /// readable only by its owner on Unix. Fails when the file cannot be
    /// opened for appending.
    pub fn new(path: impl Into<PathBuf>) -> std::io::Result<Self> {
        Self::with_queue(path, QUEUE_CAPACITY, FLUSH_TIMEOUT)
    }

    /// A recorder whose queue holds `capacity` lines and whose flush waits
    /// at most `flush_timeout`. Its thread logs where the calling thread
    /// logs.
    fn with_queue(
        path: impl Into<PathBuf>,
        capacity: usize,
        flush_timeout: Duration,
    ) -> std::io::Result<Self> {
        let path = path.into();
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            fs::create_dir_all(parent)?;
        }
        append(&path, &[])?;
        let (lines, received) = mpsc::sync_channel(capacity);
        let dropped = Arc::new(AtomicU64::new(0));
        let counted = dropped.clone();
        // A subscriber set for the calling thread only, as in a test, is the
        // thread's too; otherwise it logs to the global one, even one set
        // later.
        let scoped = tracing::dispatcher::get_default(|current| {
            (!current.is::<tracing::subscriber::NoSubscriber>()).then(|| current.clone())
        });
        std::thread::Builder::new()
            .name("sandbox-audit".to_owned())
            .spawn(move || match scoped {
                Some(dispatch) => tracing::dispatcher::with_default(&dispatch, || {
                    write_lines(&path, &received, &counted);
                }),
                None => write_lines(&path, &received, &counted),
            })?;
        Ok(Self {
            lines,
            dropped,
            flush_timeout,
        })
    }

    /// The recorder [`COMMAND_JSONL_ENV`] names, when it is set and not
    /// empty.
    pub fn from_env() -> std::io::Result<Option<Self>> {
        std::env::var_os(COMMAND_JSONL_ENV)
            .filter(|path| !path.is_empty())
            .map(Self::new)
            .transpose()
    }

    /// Queue `record` for the thread without waiting. On a full queue the
    /// line is dropped and counted: the first drop since the thread last
    /// reported is logged, and the thread reports the count once the queue
    /// drains.
    fn record(&self, record: &Record<'_>) {
        let mut line = match serde_json::to_vec(record) {
            Ok(line) => line,
            Err(error) => {
                tracing::warn!(%error, "failed to serialize a sandbox operation record");
                return;
            }
        };
        line.push(b'\n');
        match self.lines.try_send(Message::Line(line)) {
            Ok(()) => {}
            Err(mpsc::TrySendError::Full(_)) => {
                if self.dropped.fetch_add(1, Ordering::SeqCst) == 0 {
                    tracing::warn!(
                        "the sandbox command recorder's queue is full; operations are not \
                         recorded until it drains"
                    );
                }
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                tracing::warn!(
                    "the sandbox command recorder stopped; an operation was not recorded"
                );
            }
        }
    }

    /// Wait up to the flush timeout until the thread has written every line
    /// queued so far. A full queue is retried, never waited on, so no async
    /// worker blocks.
    async fn flush(&self) {
        let deadline = tokio::time::Instant::now() + self.flush_timeout;
        let (done, written) = tokio::sync::oneshot::channel();
        let mut message = Message::Flush(done);
        loop {
            match self.lines.try_send(message) {
                Ok(()) => break,
                Err(mpsc::TrySendError::Disconnected(_)) => return,
                Err(mpsc::TrySendError::Full(returned)) => {
                    if tokio::time::Instant::now() >= deadline {
                        tracing::warn!(
                            "the sandbox command recorder did not finish writing in time"
                        );
                        return;
                    }
                    message = returned;
                    tokio::time::sleep(FLUSH_RETRY).await;
                }
            }
        }
        if tokio::time::timeout_at(deadline, written).await.is_err() {
            tracing::warn!("the sandbox command recorder did not finish writing in time");
        }
    }
}

/// Write each line as it arrives, opening the file for each one so that a
/// rotated file is followed. Lines dropped on a full queue are reported once
/// the queue drains, and at each flush. Ends when the recorder is dropped.
fn write_lines(path: &Path, messages: &mpsc::Receiver<Message>, dropped: &AtomicU64) {
    loop {
        let message = match messages.try_recv() {
            Ok(message) => message,
            Err(mpsc::TryRecvError::Empty) => {
                report_dropped(dropped);
                match messages.recv() {
                    Ok(message) => message,
                    Err(mpsc::RecvError) => return,
                }
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                report_dropped(dropped);
                return;
            }
        };
        match message {
            Message::Line(line) => {
                if let Err(error) = append(path, &line) {
                    tracing::warn!(
                        path = %path.display(),
                        %error,
                        "failed to record a sandbox operation"
                    );
                }
            }
            Message::Flush(done) => {
                report_dropped(dropped);
                let _ = done.send(());
            }
        }
    }
}

/// Log how many lines were dropped on a full queue since the last report.
fn report_dropped(dropped: &AtomicU64) {
    let count = dropped.swap(0, Ordering::SeqCst);
    if count > 0 {
        tracing::warn!(
            dropped = count,
            "the sandbox command recorder dropped operations while its queue was full"
        );
    }
}

fn append(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?.write_all(bytes)
}

#[cfg(test)]
mod tests;
