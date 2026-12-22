//! Process-group ownership for one response-local ACP connection.
use std::time::Duration;

use anyhow::{Context, Result};
use process_wrap::tokio::{ChildWrapper, CommandWrap, KillOnDrop};
use tokio::process::{ChildStdin, ChildStdout, Command};

pub(super) struct Process {
    child: Box<dyn ChildWrapper>,
    #[cfg(unix)]
    group: rustix::process::Pid,
}

impl Process {
    pub fn spawn(mut command: Command) -> Result<(Self, ChildStdin, ChildStdout)> {
        command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        let mut command = CommandWrap::from(command);
        #[cfg(unix)]
        command.wrap(process_wrap::tokio::ProcessGroup::leader());
        #[cfg(windows)]
        command.wrap(process_wrap::tokio::JobObject);
        command.wrap(KillOnDrop);
        let mut child = command.spawn()?;
        #[cfg(unix)]
        let group = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .and_then(rustix::process::Pid::from_raw)
            .context("ACP process group unavailable")?;
        let stdin = child
            .inner_mut()
            .stdin()
            .take()
            .context("ACP stdin unavailable")?;
        let stdout = child
            .inner_mut()
            .stdout()
            .take()
            .context("ACP stdout unavailable")?;
        Ok((
            Self {
                child,
                #[cfg(unix)]
                group,
            },
            stdin,
            stdout,
        ))
    }

    pub async fn stop(&mut self) -> Result<()> {
        self.signal();
        tokio::time::timeout(Duration::from_secs(3), async {
            self.child.wait().await?;
            #[cfg(unix)]
            loop {
                match rustix::process::test_kill_process_group(self.group) {
                    Err(rustix::io::Errno::SRCH) => break,
                    Ok(()) | Err(rustix::io::Errno::PERM) => {
                        tokio::time::sleep(Duration::from_millis(5)).await
                    }
                    Err(error) => return Err(anyhow::Error::from(error)),
                }
            }
            Ok(())
        })
        .await
        .context("ACP process cleanup timed out")?
    }

    fn signal(&mut self) {
        // Signal the entire retained group even if the adapter parent already exited.
        #[cfg(unix)]
        let _ = rustix::process::kill_process_group(self.group, rustix::process::Signal::KILL);
        let _ = self.child.start_kill();
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        self.signal();
    }
}
