mod cli;

use std::process::ExitCode;

use bitrouter_cli::error::Error;
use clap::Parser;

fn optional_env(name: &str) -> Result<Option<String>, Error> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            Err(Error::Input("host environment value is not valid Unicode"))
        }
    }
}

async fn run(cli: cli::Cli) -> Result<(), Error> {
    // This fixture host explicitly adopts these OSS conventions. The shared
    // library knows neither variable names nor a default endpoint.
    let endpoint = optional_env("BITROUTER_ENDPOINT")?;
    let credential = optional_env("BITROUTER_API_KEY")?;
    cli.execute(
        endpoint.as_deref(),
        credential.as_deref(),
        &mut std::io::stdin().lock(),
        &mut std::io::stdout().lock(),
    )
    .await
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = cli::Cli::parse();
    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = error.write_json(&mut std::io::stderr().lock());
            ExitCode::FAILURE
        }
    }
}
