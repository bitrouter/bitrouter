//! The Docker driver: drives sandboxes with the `docker` command-line client.
//!
//! A Docker-compatible client such as Podman's also works. Each sandbox is a
//! container named by its handle and kept alive by a small `/bin/sh` loop
//! under `--init`, so the owner's image needs no long-running entrypoint of
//! its own. Suspend maps to `docker pause` (processes frozen, memory kept in
//! RAM, lost on a host restart), archive to `docker stop`, and destroy to
//! `docker rm`.

use std::process::Stdio;

use async_trait::async_trait;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

use super::driver::{
    Dormancy, Result, SandboxDriver, SandboxError, SandboxHandle, ShellProcess, ShellRun,
};

/// Label on every container this driver creates.
pub const LABEL: &str = "bitrouter.sandbox=1";

/// PID 1's child: idles until `docker stop` sends `SIGTERM`.
const KEEPALIVE: &str = r#"trap "exit 0" TERM; while :; do sleep 3600 & wait $!; done"#;

/// Most bytes kept of each output stream of a lifecycle command, such as
/// `docker run` or `docker pause`.
const CLIENT_OUTPUT_LIMIT: usize = 1024 * 1024;

/// Drives sandboxes through a Docker-compatible command-line client.
#[derive(Debug, Clone)]
pub struct DockerDriver {
    cli: String,
    image: String,
    run_args: Vec<String>,
}

impl DockerDriver {
    /// A driver that runs `cli` (for example `docker` or `podman`) and creates
    /// containers from `image`. `run_args` are the owner's `docker run`
    /// options (user, resources, network and so on), passed through unchanged.
    pub fn new(cli: impl Into<String>, image: impl Into<String>, run_args: Vec<String>) -> Self {
        Self {
            cli: cli.into(),
            image: image.into(),
            run_args,
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(&self.cli);
        command.kill_on_drop(true);
        command
    }

    /// Run the client with `args` and return its trimmed stdout.
    async fn client(&self, args: &[&str]) -> Result<String> {
        let mut command = self.command();
        command.args(args);
        let output = self.output(command, None, CLIENT_OUTPUT_LIMIT).await?;
        if output.status != Some(0) {
            return Err(SandboxError::Unavailable(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    /// Run `command` to completion, writing `stdin` to it and reading at
    /// most `limit` bytes of each output stream.
    async fn output(
        &self,
        mut command: Command,
        stdin: Option<Vec<u8>>,
        limit: usize,
    ) -> Result<ShellRun> {
        command
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|error| self.unreachable(error))?;
        let (writer, stdout, stderr) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take());
        // A failed write is reported once the output is read, with the
        // client's stderr.
        let feed = async move {
            let fed = async {
                if let (Some(mut writer), Some(bytes)) = (writer, stdin) {
                    writer.write_all(&bytes).await?;
                    writer.shutdown().await?;
                }
                Ok::<_, std::io::Error>(())
            };
            Ok::<_, SandboxError>(fed.await)
        };
        // A stream past the limit ends the run at once: returning drops
        // `child`, which kills the client.
        let (fed, stdout, stderr) = tokio::try_join!(
            feed,
            read_bounded(stdout, limit, "stdout"),
            read_bounded(stderr, limit, "stderr"),
        )?;
        let status = child.wait().await?;
        let run = ShellRun {
            status: status.code(),
            stdout,
            stderr,
        };
        // The client refuses to start a script before it reads stdin, so a
        // refusal explains a failed write, and the caller reports it.
        if let Err(error) = fed
            && !refused(&run)
        {
            return Err(SandboxError::Unavailable(format!(
                "failed to write to the sandbox: {error}; {}",
                String::from_utf8_lossy(&run.stderr).trim()
            )));
        }
        Ok(run)
    }

    /// The container's status as `inspect` reports it, such as `running`.
    async fn status(&self, sandbox: &SandboxHandle) -> Result<String> {
        self.client(&["inspect", "--format", "{{.State.Status}}", sandbox.as_str()])
            .await
    }

    fn unreachable(&self, error: std::io::Error) -> SandboxError {
        SandboxError::Unavailable(format!("cannot run {}: {error}", self.cli))
    }

    fn exec_command(
        &self,
        sandbox: &SandboxHandle,
        script: &str,
        args: &[&str],
        stdin: bool,
    ) -> Command {
        let mut command = self.command();
        command.arg("exec");
        if stdin {
            command.arg("-i");
        }
        command
            .arg(sandbox.as_str())
            .args(["sh", "-c", script, "sh"])
            .args(args);
        command
    }
}

#[async_trait]
impl SandboxDriver for DockerDriver {
    /// The handle becomes the container's name, which every later command
    /// uses.
    async fn create(&self, sandbox: &SandboxHandle) -> Result<()> {
        let mut args = vec!["run", "-d", "--init", "--label", LABEL];
        args.extend(["--name", sandbox.as_str()]);
        args.extend(self.run_args.iter().map(String::as_str));
        args.extend(["--entrypoint", "/bin/sh", &self.image, "-c", KEEPALIVE]);
        self.client(&args).await.map(drop)
    }

    async fn run(
        &self,
        sandbox: &SandboxHandle,
        script: &str,
        args: &[&str],
        stdin: Option<Vec<u8>>,
        limit: usize,
    ) -> Result<ShellRun> {
        let command = self.exec_command(sandbox, script, args, stdin.is_some());
        let run = self.output(command, stdin, limit).await?;
        if refused(&run) {
            return Err(SandboxError::NotRunning(
                String::from_utf8_lossy(&run.stderr).trim().to_owned(),
            ));
        }
        Ok(run)
    }

    async fn spawn(
        &self,
        sandbox: &SandboxHandle,
        script: &str,
        args: &[&str],
    ) -> Result<ShellProcess> {
        let mut child = self
            .exec_command(sandbox, script, args, true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| self.unreachable(error))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(SandboxError::Unavailable(
                "the sandbox shell has no pipes".into(),
            ));
        };
        Ok(ShellProcess {
            stdin: Box::pin(stdin),
            stdout: Box::pin(stdout),
            owner: Box::new(child),
        })
    }

    async fn suspend(&self, sandbox: &SandboxHandle) -> Result<()> {
        self.client(&["pause", sandbox.as_str()]).await.map(drop)
    }

    async fn archive(&self, sandbox: &SandboxHandle) -> Result<()> {
        self.client(&["stop", sandbox.as_str()]).await.map(drop)
    }

    /// `unpause` a suspended container and `start` an archived one. When
    /// that fails, the recorded state is out of date: a host or daemon
    /// restart stops paused containers, and an interrupted operation can
    /// leave one running or paused. The container is then brought to running
    /// from the status the client reports: Podman's `configured` and
    /// `stopped` start like Docker's `created` and `exited`.
    async fn resume(&self, sandbox: &SandboxHandle, from: Dormancy) -> Result<()> {
        let Err(error) = self.client(&[verb(from), sandbox.as_str()]).await else {
            return Ok(());
        };
        let Ok(status) = self.status(sandbox).await else {
            return Err(error);
        };
        match revival(&status) {
            Revival::Running => Ok(()),
            Revival::Dormant(state) => self
                .client(&[verb(state), sandbox.as_str()])
                .await
                .map(drop),
            Revival::Impossible => Err(error),
        }
    }

    /// The status `inspect` reports: `paused` is suspended, and the statuses
    /// a `start` brings back are stopped.
    async fn dormancy(&self, sandbox: &SandboxHandle) -> Result<Option<Dormancy>> {
        Ok(match revival(&self.status(sandbox).await?) {
            Revival::Dormant(state) => Some(state),
            Revival::Running | Revival::Impossible => None,
        })
    }

    /// Idempotent: a container that is already gone counts as destroyed, so
    /// one removed by hand does not stay recorded forever.
    async fn destroy(&self, sandbox: &SandboxHandle) -> Result<()> {
        match self.client(&["rm", "-f", sandbox.as_str()]).await {
            Err(SandboxError::Unavailable(message))
                if message.to_ascii_lowercase().contains("no such container") =>
            {
                Ok(())
            }
            result => result.map(drop),
        }
    }
}

/// Whether `run` is the client's refusal to start a script in a paused or
/// stopped container, a refusal that leaves the script unstarted. Docker
/// exits 1 with `Error response from daemon: Container NAME is paused,
/// unpause the container before exec` or `... is not running`; Podman exits
/// 125 with `Error: can only create exec sessions on running containers:
/// container state improper` for either state. Only that one line on
/// stderr, with nothing on stdout, counts. Code in the container can print
/// the same line, so the caller confirms the state (see
/// [`SandboxDriver::dormancy`]).
fn refused(run: &ShellRun) -> bool {
    let stderr = String::from_utf8_lossy(&run.stderr);
    let line = stderr.trim();
    if !run.stdout.is_empty() || line.contains('\n') {
        return false;
    }
    let line = line.to_ascii_lowercase();
    match run.status {
        Some(1) => line
            .strip_prefix("error response from daemon: container ")
            .is_some_and(|named| {
                named.ends_with(" is paused, unpause the container before exec")
                    || named.ends_with(" is not running")
            }),
        Some(125) => {
            line == "error: can only create exec sessions on running containers: container \
                     state improper"
        }
        _ => false,
    }
}

/// The client verb that resumes a container from `state`.
fn verb(state: Dormancy) -> &'static str {
    match state {
        Dormancy::Suspended => "unpause",
        Dormancy::Archived => "start",
    }
}

/// What brings a container to running from a status `inspect` reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Revival {
    /// It runs already.
    Running,
    /// It is dormant in this state, which [`verb`] brings it back from.
    Dormant(Dormancy),
    /// No verb does, as while it is removed or dead.
    Impossible,
}

/// How to bring back a container in `status`. Docker reports a stopped
/// container as `exited` and one never started as `created`; Podman also
/// reports `stopped`, and `configured` for one never initialized. Each
/// starts like a stopped container.
fn revival(status: &str) -> Revival {
    match status {
        "running" => Revival::Running,
        "paused" => Revival::Dormant(Dormancy::Suspended),
        "created" | "configured" | "exited" | "stopped" => Revival::Dormant(Dormancy::Archived),
        _ => Revival::Impossible,
    }
}

/// Read `stream` (named `name`) to its end, failing as soon as it holds more
/// than `limit` bytes.
async fn read_bounded(
    stream: Option<impl AsyncRead + Unpin>,
    limit: usize,
    name: &str,
) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    if let Some(stream) = stream {
        stream
            .take((limit as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .await?;
    }
    if bytes.len() > limit {
        return Err(SandboxError::Protocol(format!(
            "the sandbox wrote more than {limit} bytes to {name}"
        )));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn reads_stop_one_byte_past_the_limit() -> Result<()> {
        let within = read_bounded(Some(&b"abcd"[..]), 4, "stdout").await?;
        assert_eq!(within, b"abcd");
        let past = read_bounded(Some(tokio::io::repeat(b'x')), 4, "stdout").await;
        assert!(
            matches!(&past, Err(SandboxError::Protocol(message)) if message.contains("more than 4 bytes to stdout")),
            "{past:?}"
        );
        assert_eq!(
            read_bounded(None::<&[u8]>, 4, "stderr").await?,
            Vec::<u8>::new()
        );
        Ok(())
    }

    fn client_run(status: i32, stdout: &str, stderr: &str) -> ShellRun {
        ShellRun {
            status: Some(status),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn only_the_clients_refusal_to_start_a_script_counts() {
        let paused = "Error response from daemon: Container bitrouter-cntr_br1 is paused, \
                      unpause the container before exec\n";
        let stopped = "Error response from daemon: container 0f1e2d is not running\n";
        let podman = "Error: can only create exec sessions on running containers: container \
                      state improper\n";
        for (status, line) in [(1, paused), (1, stopped), (125, podman)] {
            assert!(refused(&client_run(status, "", line)), "{line}");
        }
        // A script's own failure, output beside the line, another status or
        // another line is not a refusal.
        for run in [
            client_run(1, "", "cat: /x: No such file or directory\n"),
            client_run(1, "partial", paused),
            client_run(2, "", paused),
            client_run(1, "", podman),
            client_run(1, "", &format!("first\n{paused}")),
            client_run(1, "", "Error response from daemon: No such container: x\n"),
            client_run(0, "", ""),
        ] {
            assert!(!refused(&run), "{run:?}");
        }
    }

    #[test]
    fn every_stopped_status_starts_and_a_paused_one_unpauses() {
        assert_eq!(revival("running"), Revival::Running);
        assert_eq!(revival("paused"), Revival::Dormant(Dormancy::Suspended));
        assert_eq!(verb(Dormancy::Suspended), "unpause");
        for stopped in ["created", "configured", "exited", "stopped"] {
            assert_eq!(
                revival(stopped),
                Revival::Dormant(Dormancy::Archived),
                "{stopped}"
            );
        }
        assert_eq!(verb(Dormancy::Archived), "start");
        for stuck in ["removing", "dead", "restarting", "unknown", ""] {
            assert_eq!(revival(stuck), Revival::Impossible, "{stuck}");
        }
    }
}
