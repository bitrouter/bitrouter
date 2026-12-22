//! The service supervises its private worker; model arguments never select a workspace.
use std::process::Stdio;

use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;
use tokio::sync::OnceCell;
use tokio_util::sync::CancellationToken;

use crate::config::orchestrator::LocalToolsConfig;

const PREFIX: &str = "local__";

pub(super) struct LocalTools {
    settings: LocalToolsConfig,
    grant: OnceCell<Value>,
}

impl LocalTools {
    pub fn new(settings: LocalToolsConfig) -> Self {
        Self {
            settings,
            grant: OnceCell::new(),
        }
    }

    fn permits(&self, owner: &str) -> bool {
        let caller = super::caller(owner);
        caller.is_local()
            || self
                .settings
                .api_key_ids
                .iter()
                .any(|id| id == caller.api_key_id())
    }

    fn request(&self) -> Value {
        json!({"workspace":self.settings.workspace,
            "mode":if self.settings.allow_write {"coding"} else {"read_only"}})
    }

    async fn grant(&self) -> Result<&Value> {
        self.grant
            .get_or_try_init(|| async { worker(self.request(), &CancellationToken::new()).await })
            .await
    }

    pub async fn declarations(&self, owner: &str) -> Result<Vec<Value>> {
        if !self.permits(owner) {
            return Ok(Vec::new());
        }
        let grant = self.grant().await?;
        let declarations = grant["tools"]
            .as_array()
            .context("invalid tool worker declarations")?;
        let mut tools = Vec::new();
        for declaration in declarations {
            let name = declaration["name"]
                .as_str()
                .context("invalid tool declaration")?;
            if name == "shell" && !self.settings.allow_shell {
                continue;
            }
            let mut declaration = declaration.clone();
            declaration["name"] = json!(format!("{PREFIX}{name}"));
            tools.push(declaration);
        }
        Ok(tools)
    }

    pub fn owns(name: &str) -> bool {
        name.starts_with(PREFIX)
    }

    pub fn effect(name: &str) -> super::scheduler::Effect {
        match name.strip_prefix(PREFIX) {
            Some("read" | "glob" | "grep") => super::scheduler::Effect::ReadOnly,
            _ => super::scheduler::Effect::Exclusive,
        }
    }

    pub async fn execute(
        &self,
        owner: &str,
        name: &str,
        arguments: &str,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        ensure!(self.permits(owner), "local tool permission denied");
        let name = name.strip_prefix(PREFIX).context("unknown local tool")?;
        ensure!(
            name != "shell" || self.settings.allow_shell,
            "shell permission denied"
        );
        let grant = self.grant().await?;
        let mut request = self.request();
        request["identity"] = grant["identity"].clone();
        request["name"] = json!(name);
        request["arguments"] = json!(arguments);
        let response = worker(request, cancel).await?;
        ensure!(
            response["effect"] != "unknown",
            "local tool effect requires recovery"
        );
        Ok(response["output"].clone())
    }
}

async fn worker(request: Value, cancel: &CancellationToken) -> Result<Value> {
    let mut child = Command::new(std::env::current_exe()?)
        .arg("--internal-local-tool")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut input = child
        .stdin
        .take()
        .context("tool worker stdin unavailable")?;
    input.write_all(&serde_json::to_vec(&request)?).await?;
    input.shutdown().await?;
    drop(input);
    #[cfg(unix)]
    let pid = child
        .id()
        .and_then(|id| i32::try_from(id).ok())
        .and_then(rustix::process::Pid::from_raw);
    let completion = child.wait_with_output();
    tokio::pin!(completion);
    let output = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            #[cfg(unix)]
            if let Some(pid)=pid {
                let _ = rustix::process::kill_process(pid,rustix::process::Signal::TERM);
                let _ = tokio::time::timeout(std::time::Duration::from_secs(3), &mut completion).await;
            }
            anyhow::bail!("cancelled local tool; effect requires reconciliation")
        },
        result = &mut completion => result?,
    };
    ensure!(
        output.status.success(),
        "local worker stopped; effect requires reconciliation"
    );
    ensure!(
        output.stdout.len() <= 4 * 1024 * 1024,
        "tool worker output exceeds byte limit"
    );
    serde_json::from_slice(&output.stdout).context("invalid local worker result")
}
