//! A test driver that records lifecycle calls. By default it runs no
//! commands; [`Commands`] selects other answers to scripts. Also the targets
//! the tests route to ([`target`]).

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::AsyncReadExt;

use super::driver::{
    Dormancy, Result, SandboxDriver, SandboxError, SandboxHandle, ShellProcess, ShellRun,
};
use super::exec::ROOT;
use crate::gateway::pipeline::types::RoutingTarget;
use bitrouter_ai::types::{
    ApiProtocol, MessagesCompatibility, ModelCompatibility, ResponsesCompatibility,
};

/// How the fake answers the scripts it is asked to run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Commands {
    /// Every script fails.
    #[default]
    Refused,
    /// A command takes a moment and exits 0 without output; every other
    /// script succeeds.
    Quick,
    /// A command, and a persistent shell, never finish. A kill takes a
    /// moment, then is recorded as `kill`.
    Stalled,
    /// Scripts run as under [`Commands::Quick`], but a persistent shell
    /// writes [`FLOOD`] bytes without a line break, then ends.
    Flooding,
    /// A command runs for [`SLOW`] and exits 0, unless the kill of its
    /// process group comes first; the outputs of a killed command report
    /// the kill's status. A persistent shell never answers.
    Slow,
}

/// How long a [`Commands::Quick`] command runs.
const QUICK: Duration = Duration::from_millis(20);
/// How long a kill takes under [`Commands::Stalled`].
const KILL_TIME: Duration = Duration::from_millis(100);
/// What a [`Commands::Flooding`] shell writes.
const FLOOD: u64 = 64 * 1024 * 1024;
/// How long a [`Commands::Slow`] command runs.
const SLOW: Duration = Duration::from_secs(25);
/// How often a [`Commands::Slow`] command checks for its kill.
const POLL: Duration = Duration::from_millis(50);

/// Records `create`, `suspend`, `resume`, `archive` and `destroy` calls.
/// Each handle appears as `fake-N`, numbered in the order the fake first
/// saw it.
#[derive(Default)]
pub(crate) struct FakeDriver {
    calls: Mutex<Vec<String>>,
    /// The command lines run under [`Commands::Quick`], in order.
    ran: Mutex<Vec<String>>,
    aliases: Mutex<HashMap<String, String>>,
    failing_suspend: AtomicBool,
    failing_archive: AtomicBool,
    failing_create: AtomicBool,
    failing_destroy: AtomicBool,
    wedged_suspend: AtomicBool,
    /// Scripts are refused, as by a paused container, until a resume.
    paused: AtomicBool,
    /// Pause once the next command under [`Commands::Quick`] starts.
    pausing: AtomicBool,
    /// The next command under [`Commands::Quick`] runs, then reports the
    /// refusal of a paused container while the fake keeps running.
    forging: AtomicBool,
    create_delay: Mutex<Duration>,
    suspend_delay: Mutex<Duration>,
    resume_delay: Mutex<Duration>,
    commands: Commands,
    running: AtomicUsize,
    most_running: AtomicUsize,
    /// The pid files of the process groups killed under [`Commands::Slow`].
    killed: Mutex<HashSet<String>>,
}

impl FakeDriver {
    /// A fake that answers scripts as `commands` says.
    pub(crate) fn with_commands(commands: Commands) -> Self {
        Self {
            commands,
            ..Self::default()
        }
    }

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

    /// Make the next `create` fail after it made the container, as a client
    /// that is killed mid-way can.
    pub(super) fn fail_next_create(&self) {
        self.failing_create.store(true, Ordering::SeqCst);
    }

    /// Make the next `destroy` fail without removing the container.
    pub(super) fn fail_next_destroy(&self) {
        self.failing_destroy.store(true, Ordering::SeqCst);
    }

    /// Pause the sandbox behind the registry's back: every script is refused
    /// as by a paused container, and never starts, until a `resume`.
    pub(super) fn pause_behind_the_registry(&self) {
        self.paused.store(true, Ordering::SeqCst);
    }

    /// Pause the sandbox behind the registry's back once the next command
    /// under [`Commands::Quick`] has started.
    pub(super) fn pause_once_a_command_starts(&self) {
        self.pausing.store(true, Ordering::SeqCst);
    }

    /// Make the next command under [`Commands::Quick`] run, then report the
    /// refusal of a paused container, as code inside the sandbox that
    /// prints the refusal can, while the fake keeps running.
    pub(super) fn forge_a_refusal(&self) {
        self.forging.store(true, Ordering::SeqCst);
    }

    /// Make every later `suspend` never return, like a wedged daemon.
    pub(super) fn wedge_suspend(&self) {
        self.wedged_suspend.store(true, Ordering::SeqCst);
    }

    /// Make every later `create` return `delay` after it made the container.
    pub(super) fn slow_create(&self, delay: Duration) {
        *self
            .create_delay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = delay;
    }

    /// Make every later `suspend` take `delay`.
    pub(super) fn slow_suspend(&self, delay: Duration) {
        *self
            .suspend_delay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = delay;
    }

    /// Make every later `resume` take `delay`.
    pub(super) fn slow_resume(&self, delay: Duration) {
        *self
            .resume_delay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = delay;
    }

    /// The most [`Commands::Quick`] commands that ran at once.
    pub(super) fn most_running(&self) -> usize {
        self.most_running.load(Ordering::SeqCst)
    }

    /// Every command line run under [`Commands::Quick`] so far, in order.
    pub(crate) fn ran(&self) -> Vec<String> {
        self.ran
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Record `verb` on `sandbox`, by its alias, with `detail` after it.
    fn record(&self, verb: &str, sandbox: &SandboxHandle, detail: &str) {
        let alias = {
            let mut aliases = self
                .aliases
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let next = format!("fake-{}", aliases.len());
            aliases
                .entry(sandbox.as_str().to_owned())
                .or_insert(next)
                .clone()
        };
        self.calls
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(format!("{verb} {alias}{detail}"));
    }

    fn delay(slot: &Mutex<Duration>) -> Duration {
        *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    async fn quick(&self, args: &[&str], stdin: Option<&[u8]>) -> Result<ShellRun> {
        match args.len() {
            // A command: `$1` root, `$2` name, `$3` cwd, `$4` length; the
            // command line on stdin.
            4 => {
                self.ran
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(String::from_utf8_lossy(stdin.unwrap_or_default()).into_owned());
                if self.pausing.swap(false, Ordering::SeqCst) {
                    self.paused.store(true, Ordering::SeqCst);
                }
                let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
                self.most_running.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(QUICK).await;
                self.running.fetch_sub(1, Ordering::SeqCst);
                if self.forging.swap(false, Ordering::SeqCst) {
                    return Err(paused());
                }
                Ok(succeeded(Vec::new()))
            }
            // Reading a command's outputs: status 0 and two empty streams.
            5 => Ok(succeeded(b"0 0 0\n".to_vec())),
            _ => Ok(succeeded(Vec::new())),
        }
    }

    async fn stalled(&self, sandbox: &SandboxHandle, args: &[&str], stdin: bool) -> ShellRun {
        match args {
            [_, _, _, _] => std::future::pending().await,
            [pid_file] if !stdin && pid_file.ends_with(".pid") => {
                tokio::time::sleep(KILL_TIME).await;
                self.record("kill", sandbox, "");
                succeeded(Vec::new())
            }
            _ => succeeded(Vec::new()),
        }
    }

    async fn slow(&self, args: &[&str]) -> ShellRun {
        let killed = |name: &str| {
            self.killed
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .contains(&format!("{ROOT}/run/{name}.pid"))
        };
        match args {
            [_, name, _, _] => {
                let started = tokio::time::Instant::now();
                while started.elapsed() < SLOW && !killed(name) {
                    tokio::time::sleep(POLL).await;
                }
                succeeded(Vec::new())
            }
            [pid_file] => {
                self.killed
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert((*pid_file).to_owned());
                succeeded(Vec::new())
            }
            // Reading a command's outputs: its status and two empty streams.
            [_, name, _, _, _] => {
                let status = if killed(name) { 128 + 9 } else { 0 };
                succeeded(format!("{status} 0 0\n").into_bytes())
            }
            _ => succeeded(Vec::new()),
        }
    }
}

/// The refusal of a paused container.
fn paused() -> SandboxError {
    SandboxError::NotRunning("the fake sandbox is paused".into())
}

fn succeeded(stdout: Vec<u8>) -> ShellRun {
    ShellRun {
        status: Some(0),
        stdout,
        stderr: Vec::new(),
    }
}

#[async_trait]
impl SandboxDriver for FakeDriver {
    async fn create(&self, sandbox: &SandboxHandle) -> Result<()> {
        self.record("create", sandbox, "");
        tokio::time::sleep(Self::delay(&self.create_delay)).await;
        if self.failing_create.swap(false, Ordering::SeqCst) {
            return Err(SandboxError::Unavailable("create failed".into()));
        }
        Ok(())
    }

    async fn run(
        &self,
        sandbox: &SandboxHandle,
        _script: &str,
        args: &[&str],
        stdin: Option<Vec<u8>>,
        _limit: usize,
    ) -> Result<ShellRun> {
        if self.paused.load(Ordering::SeqCst) {
            return Err(paused());
        }
        match self.commands {
            Commands::Refused => Err(SandboxError::Unavailable(
                "the fake driver runs no commands".into(),
            )),
            Commands::Quick | Commands::Flooding => self.quick(args, stdin.as_deref()).await,
            Commands::Stalled => Ok(self.stalled(sandbox, args, stdin.is_some()).await),
            Commands::Slow => Ok(self.slow(args).await),
        }
    }

    async fn spawn(
        &self,
        _sandbox: &SandboxHandle,
        _script: &str,
        _args: &[&str],
    ) -> Result<ShellProcess> {
        match self.commands {
            // A shell that reads its commands and never answers.
            Commands::Stalled | Commands::Slow => {
                let (stdin, shell_in) = tokio::io::duplex(1 << 16);
                let (shell_out, stdout) = tokio::io::duplex(1 << 16);
                Ok(ShellProcess {
                    stdin: Box::pin(stdin),
                    stdout: Box::pin(stdout),
                    owner: Box::new((shell_in, shell_out)),
                })
            }
            Commands::Flooding => Ok(ShellProcess {
                stdin: Box::pin(tokio::io::sink()),
                stdout: Box::pin(tokio::io::repeat(b'x').take(FLOOD)),
                owner: Box::new(()),
            }),
            Commands::Refused | Commands::Quick => Err(SandboxError::Unavailable(
                "the fake driver runs no commands".into(),
            )),
        }
    }

    async fn suspend(&self, sandbox: &SandboxHandle) -> Result<()> {
        self.record("suspend", sandbox, "");
        if self.wedged_suspend.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(Self::delay(&self.suspend_delay)).await;
        if self.failing_suspend.load(Ordering::SeqCst) {
            return Err(SandboxError::Unavailable("suspend failed".into()));
        }
        Ok(())
    }

    async fn archive(&self, sandbox: &SandboxHandle) -> Result<()> {
        self.record("archive", sandbox, "");
        if self.failing_archive.load(Ordering::SeqCst) {
            return Err(SandboxError::Unavailable("archive failed".into()));
        }
        Ok(())
    }

    async fn resume(&self, sandbox: &SandboxHandle, from: Dormancy) -> Result<()> {
        self.record("resume", sandbox, &format!(" {from:?}"));
        tokio::time::sleep(Self::delay(&self.resume_delay)).await;
        self.paused.store(false, Ordering::SeqCst);
        Ok(())
    }

    async fn dormancy(&self, _sandbox: &SandboxHandle) -> Result<Option<Dormancy>> {
        Ok(self
            .paused
            .load(Ordering::SeqCst)
            .then_some(Dormancy::Suspended))
    }

    async fn destroy(&self, sandbox: &SandboxHandle) -> Result<()> {
        self.record("destroy", sandbox, "");
        if self.failing_destroy.swap(false, Ordering::SeqCst) {
            return Err(SandboxError::Unavailable("destroy failed".into()));
        }
        Ok(())
    }
}

/// A target speaking `protocol`, with the native client tools of OpenAI
/// (`client_shell`) and of Anthropic (`client_bash_editor`) as given.
pub(crate) fn target(
    protocol: ApiProtocol,
    client_shell: bool,
    client_bash_editor: bool,
) -> RoutingTarget {
    RoutingTarget {
        executions: None,
        registry: None,
        provider_name: format!("{protocol:?}"),
        service_id: "m".to_owned(),
        api_base: "https://example.invalid".to_owned(),
        api_key: "k".to_owned(),
        api_protocol: protocol,
        compatibility: ModelCompatibility {
            responses: ResponsesCompatibility {
                client_shell,
                ..Default::default()
            },
            messages: MessagesCompatibility {
                client_bash_editor,
                ..Default::default()
            },
            ..Default::default()
        },
        chat_token_limit_field: None,
        chat_supports_store: None,
        chat_supports_stream_options: None,
        chat_google_extensions: false,
        reasoning_effort: None,
        model_constraints: Default::default(),
        account_label: None,
        api_key_override: None,
        api_base_override: None,
        auth_scheme: Default::default(),
        headers: Vec::new(),
    }
}
