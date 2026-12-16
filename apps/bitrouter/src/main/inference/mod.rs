//! Native inference commands backed by the HTTP SDK.

pub(super) mod command;
pub(super) mod error;
mod execute;
mod target;

#[cfg(test)]
mod tests;

use clap::Args;

use self::command::{ApiCommand, ChatCommand, GenerationCommand};
use self::error::Error;
use self::target::TargetArgs;

const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:4356";

#[derive(Args)]
pub(super) struct GenerationArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    #[command(subcommand)]
    pub command: GenerationCommand,
}

#[derive(Args)]
pub(super) struct ChatArgs {
    #[command(flatten)]
    pub target: TargetArgs,
    #[command(subcommand)]
    pub command: ChatCommand,
}

/// Resolve CLI defaults and dispatch the native request.
pub(super) async fn run(
    target: TargetArgs,
    command: ApiCommand,
    context: Option<&str>,
    administration_format: bool,
) -> Result<(), Error> {
    if context.is_some() {
        return Err(Error::Input(
            "--context selects Control administration, not inference; use --endpoint",
        ));
    }
    if administration_format {
        return Err(Error::Input(
            "--json/--human select administration output; native inference uses --output",
        ));
    }
    let endpoint = if target.endpoint.is_none() {
        Some(environment("BITROUTER_ENDPOINT")?.unwrap_or_else(|| DEFAULT_ENDPOINT.to_owned()))
    } else {
        None
    };
    let credential = if target.api_key.is_none() && !target.anonymous {
        environment("BITROUTER_API_KEY")?
    } else {
        None
    };
    let client = target.client(endpoint.as_deref(), credential.as_deref())?;
    command
        .execute(
            &client,
            &mut std::io::stdin().lock(),
            &mut std::io::stdout().lock(),
        )
        .await
}

fn environment(name: &str) -> Result<Option<String>, Error> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(Error::Input("inference environment values must be UTF-8"))
        }
    }
}
