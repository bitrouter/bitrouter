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
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

use super::driver::{
    Dormancy, Result, SandboxDriver, SandboxError, SandboxHandle, ShellProcess, ShellRun,
};

/// Label on every container this driver creates.
pub const LABEL: &str = "bitrouter.sandbox=1";

/// PID 1's child: idles until `docker stop` sends `SIGTERM`.
const KEEPALIVE: &str = r#"trap "exit 0" TERM; while :; do sleep 3600 & wait $!; done"#;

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
        let output = self
            .command()
            .args(args)
            .stdin(Stdio::null())
            .output()
            .await
            .map_err(|error| self.unreachable(error))?;
        if !output.status.success() {
            return Err(SandboxError::Unavailable(
                String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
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
    ) -> Result<ShellRun> {
        let mut command = self.exec_command(sandbox, script, args, stdin.is_some());
        command
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|error| self.unreachable(error))?;
        let writer = child.stdin.take();
        let feed = async move {
            if let (Some(mut writer), Some(bytes)) = (writer, stdin) {
                writer.write_all(&bytes).await?;
                writer.shutdown().await?;
            }
            Ok::<_, std::io::Error>(())
        };
        let (fed, output) = tokio::join!(feed, child.wait_with_output());
        let output = output?;
        if let Err(error) = fed {
            return Err(SandboxError::Unavailable(format!(
                "failed to write to the sandbox: {error}; {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        Ok(ShellRun {
            status: output.status.code(),
            stdout: output.stdout,
            stderr: output.stderr,
        })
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
    /// from the status Docker reports.
    async fn resume(&self, sandbox: &SandboxHandle, from: Dormancy) -> Result<()> {
        let verb = match from {
            Dormancy::Suspended => "unpause",
            Dormancy::Archived => "start",
        };
        let Err(error) = self.client(&[verb, sandbox.as_str()]).await else {
            return Ok(());
        };
        let Ok(status) = self
            .client(&["inspect", "--format", "{{.State.Status}}", sandbox.as_str()])
            .await
        else {
            return Err(error);
        };
        let verb = match status.as_str() {
            "running" => return Ok(()),
            "paused" => "unpause",
            "created" | "exited" => "start",
            _ => return Err(error),
        };
        self.client(&[verb, sandbox.as_str()]).await.map(drop)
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
