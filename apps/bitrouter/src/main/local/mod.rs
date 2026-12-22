//! Private tool worker in the service executable. Workspace authority arrives over stdin.
mod harness;
mod tools;
mod workspace;

use std::io::{Read, Write};
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    workspace: PathBuf,
    mode: harness::ToolMode,
    identity: Option<workspace::WorkspaceId>,
    name: Option<String>,
    arguments: Option<String>,
}

pub(super) fn run() -> Result<()> {
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(4 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= 4 * 1024 * 1024,
        "tool input exceeds byte limit"
    );
    let request: Request = serde_json::from_slice(&bytes)?;
    ensure!(
        request.workspace.is_absolute(),
        "absolute workspace grant required"
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let response = runtime.block_on(async {
        let cancel = CancellationToken::new();
        #[cfg(unix)]
        {
            let token = cancel.clone();
            let mut terminate =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
            tokio::spawn(async move {
                tokio::select! { _=terminate.recv()=>{}, _=tokio::signal::ctrl_c()=>{} }
                token.cancel();
            });
        }
        execute(request, cancel).await
    })?;
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, &response)?;
    stdout.write_all(b"\n")?;
    Ok(stdout.flush()?)
}

async fn execute(request: Request, cancel: CancellationToken) -> Result<Value> {
    let tools = match &request.identity {
        Some(identity) => {
            tools::WorkspaceTools::for_grant(&request.workspace, request.mode, identity)?
        }
        None => tools::WorkspaceTools::new(&request.workspace, request.mode)?,
    };
    let Some(name) = request.name else {
        return Ok(
            json!({"identity":workspace::WorkspaceId::read(&request.workspace)?,"tools":tools.declarations()}),
        );
    };
    ensure!(
        request.identity.is_some(),
        "tool execution requires a pinned workspace identity"
    );
    tools.authorize(&name).map_err(anyhow::Error::msg)?;
    let arguments = request.arguments.context("missing tool arguments")?;
    tools::WorkspaceTools::validate(&name, &arguments).map_err(anyhow::Error::msg)?;
    let (output, effect) = tools
        .execute_with_effect(
            &name,
            &arguments,
            &cancel,
            &uuid::Uuid::new_v4().to_string(),
            None,
        )
        .await;
    Ok(json!({"output":output,"effect":effect}))
}
